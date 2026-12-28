"""Train, evaluate and export the command scorer.

    python train.py --out ../model                          # synthetic + repository commands
    python train.py --out ../model --baseline device.log    # adds your own commands, one per line
    python train.py --compare                               # against the alternatives

The model is a logistic regression over hashed character n-grams of the normalized command and
structural indicators of the raw one, exported with INT8 weights. Next to it, a novelty table
tells how unusual the words of a command are compared to the benign commands.
"""

import argparse
import json
import math
import re
import struct
from pathlib import Path

import numpy as np
from scipy.sparse import csr_matrix, hstack
from sklearn.linear_model import LogisticRegression
from sklearn.model_selection import GroupKFold

import corpus
import normalize as nz
import synth

HERE = Path(__file__).parent


def featurize(texts):
    """One row per text, scored as a whole."""
    indptr, indices, data, dense = [0], [], [], []
    for t in texts:
        b = nz.ngram_buckets(nz.normalize(t))
        indices += b
        data += [1 / math.sqrt(max(len(b), 1))] * len(b)
        indptr.append(len(indices))
        dense.append(nz.dense_features(t))
    grams = csr_matrix((data, indices, indptr), shape=(len(texts), nz.N_BUCKETS), dtype=np.float32)
    return hstack([grams, csr_matrix(np.array(dense, dtype=np.float32))], format="csr")


class Segmented:
    """The features of all the segments of some commands, and the max of their scores."""

    def __init__(self, texts):
        parts = [nz.segments(t) for t in texts]
        self.owner = np.repeat(np.arange(len(texts)), [len(p) for p in parts])
        self.x = featurize([s for p in parts for s in p])
        self.n = len(texts)
        self.policy = np.array([nz.policy_hit(t) for t in texts], bool)

    def score(self, predict, only=None):
        """The scores, those of the commands left out by the `only` mask being -inf."""
        out = np.full(self.n, -np.inf)
        rows = slice(None) if only is None else np.flatnonzero(only[self.owner])
        np.maximum.at(out, self.owner[rows], predict(self.x[rows]))
        return out


def quantile_by_group(scores, groups, q):
    """The quantile of the scores, each group counting once whatever its size.

    The synthetic commands repeat each template many times. Counted one by one,
    a single template scored too high would use up all the false positives allowed.
    """
    _, index, size = np.unique(groups, return_inverse=True, return_counts=True)
    order = np.argsort(scores)
    cum = np.cumsum((1 / size[index])[order]) / len(size)
    return float(scores[order][min(np.searchsorted(cum, q), len(scores) - 1)])


def dataset(baseline, n, seed):
    pos = {c: g for c, g in synth.attacks(n, seed)}
    neg = {c: g for c, g in synth.benign(n, seed + 1)}
    # Commands sharing their first words are nearly the same, and must stay in the same fold
    neg |= {c: " ".join(c.split()[:3]) for c in corpus.robot_commands()}
    for c in baseline:
        neg[c] = " ".join(c.split()[:3])
    # Always reported by policy, so these must neither be learned as benign nor set the threshold
    neg = {c: g for c, g in neg.items() if not nz.policy_hit(c)}
    texts = list(pos) + list(neg)
    y = np.array([1] * len(pos) + [0] * len(neg))
    groups = np.array(list(pos.values()) + list(neg.values()))
    return texts, y, groups


def fit_logistic(x, y):
    m = LogisticRegression(alpha=1 / 3, class_weight="balanced", max_iter=2000).fit(x, y)
    return m.decision_function


def pack(x):
    """Folds the hashed n-grams into 4096 columns, as the training time of trees grows with their number."""
    n = nz.N_BUCKETS
    fold = csr_matrix((np.ones(n), (np.arange(n), np.arange(n) % 4096)))
    return hstack([x[:, :n] @ fold, x[:, n:]], format="csr").astype(np.float32)


def fit_lightgbm(x, y):
    import lightgbm as lgb

    m = lgb.LGBMClassifier(n_estimators=100, num_leaves=31, max_bin=31, class_weight="balanced", n_jobs=2, verbose=-1)
    m.fit(pack(x), y)
    return lambda q: m.booster_.predict(pack(q), raw_score=True)


def fit_random_forest(x, y):
    from sklearn.ensemble import RandomForestClassifier

    m = RandomForestClassifier(n_estimators=200, class_weight="balanced", n_jobs=2, random_state=0).fit(pack(x), y)
    return lambda q: m.predict_proba(pack(q))[:, 1]


def fit_isolation_forest(x, y):
    """Trained on the benign commands only, as when no attack is available."""
    from sklearn.decomposition import TruncatedSVD
    from sklearn.ensemble import IsolationForest

    svd = TruncatedSVD(64, random_state=0).fit(x[y == 0])
    m = IsolationForest(n_estimators=300, random_state=0).fit(svd.transform(x[y == 0]))
    return lambda q: -m.score_samples(svd.transform(q))


def fit_indicators(x, y):
    """No learning: the number of indicators which fired."""
    n = nz.N_BUCKETS
    return lambda q: np.asarray(q[:, n : n + len(nz.INDICATOR_NAMES)].sum(axis=1)).ravel() + 0.0


MODELS = {
    "logistic": fit_logistic,
    "lightgbm": fit_lightgbm,
    "random_forest": fit_random_forest,
    "isolation_forest": fit_isolation_forest,
    "indicators_only": fit_indicators,
}


def out_of_fold(fit, seg, x, y, groups, folds=5):
    """Scores of each command by a model which has not seen any command of its group.

    For the attacks, the group is the technique: this measures the detection of an unknown one.
    """
    scores = np.zeros(len(y))
    # Benign and attack groups are split apart, so each fold holds out whole techniques
    fold = np.zeros(len(y), int)
    for label, k in ((0, folds), (1, len(set(groups[y == 1])))):
        idx = np.flatnonzero(y == label)
        for f, (_, test) in enumerate(GroupKFold(k).split(idx, groups=groups[idx])):
            fold[idx[test]] = f if label == 0 else 100 + f
    for f in np.unique(fold):
        predict = fit(x[fold != f], y[fold != f])
        held = fold == f
        scores[held] = seg.score(predict, held)[held]
    return scores


def evaluate(name, fit, data, rates):
    """Prints the recalls and false positives, at thresholds set on held-out benign commands."""
    seg, x, y, groups, doc, hand, plain, padded, padding = data
    oof = out_of_fold(fit, seg, x, y, groups)
    predict = fit(x, y)
    sets = {"handwritten": hand, "padded": padded, "padding_alone": padding, "plain_admin": plain, "docs_false_pos": doc}
    scores = {k: v.score(predict) for k, v in sets.items()}
    for fpr in rates:
        t = quantile_by_group(oof[y == 0], groups[y == 0], 1 - fpr)
        # Strictly above, as the indicator count has many ties
        for label, use in (("model", False), ("model+policy", True)):
            row = {"unseen_technique": ((oof > t) | (use & seg.policy))[y == 1].mean()}
            row |= {k: ((v > t) | (use & sets[k].policy)).mean() for k, v in scores.items()}
            print(f"{name:<17}{label:<13} fpr={fpr:<6}" + "  ".join(f"{k}={v:.3f}" for k, v in row.items()), flush=True)
    return oof


def novelty_table(texts):
    """The rarity of each hashed word and pair of words: 0 for the most common, 255 for an unseen one."""
    df = np.zeros(nz.N_BUCKETS)
    for t in texts:
        df[nz.word_buckets(nz.normalize(t))] += 1
    idf = np.log((1 + len(texts)) / (1 + df))
    return np.round(255 * idf / math.log(1 + len(texts))).astype(np.uint8)


def novelty(table, text):
    values = np.sort(table[nz.word_buckets(nz.normalize(text))])[::-1][:3]
    return float(values.mean() / 255) if len(values) else 0.0


def sigmoid(z):
    return 1 / (1 + np.exp(-z))


def export(out, model, table, thresholds, texts):
    w = model.coef_[0]
    grams, dense = w[: nz.N_BUCKETS], w[nz.N_BUCKETS :]
    scale = float(np.abs(grams).max() / 127)
    q = np.round(grams / scale).astype(np.int8)
    header = {
        "format": 1,
        "buckets": nz.N_BUCKETS,
        "scale": scale,
        "bias": float(model.intercept_[0]),
        "dense": dict(zip(nz.DENSE_NAMES, map(float, dense))),
        **nz.export_rules(),
    }
    header["dense"] = list(header["dense"].values())
    header["dense_names"] = nz.DENSE_NAMES
    blob = json.dumps(header, separators=(",", ":")).encode()
    out.mkdir(parents=True, exist_ok=True)
    (out / "model.bin").write_bytes(b"CGM1" + struct.pack("<I", len(blob)) + blob + q.tobytes() + table.tobytes())
    (out / "thresholds.json").write_text(json.dumps(thresholds, indent=2) + "\n")

    def predict(x):
        return x[:, : nz.N_BUCKETS] @ (q * scale) + x[:, nz.N_BUCKETS :] @ dense + header["bias"]

    # Expected results for the parity test of the Rust scorer
    odd = ["", " ", "é ü 漢字 | sh", "a" * 1000, "x;" * 300, "echo\tü\n\nuptime", "1.2.3.4.5", "\u00a0rm -rf /", "K\u212a base64 -d|sh"]
    sample = texts[:: max(1, len(texts) // 3000)] + odd
    p = sigmoid(Segmented(sample).score(predict))
    with (out / "parity.jsonl").open("w") as f:
        for t, s in zip(sample, p):
            row = {"command": t, "normalized": nz.normalize(t), "score": round(float(s), 6), "novelty": round(novelty(table, t), 6)}
            f.write(json.dumps(row) + "\n")
    return predict


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--out", type=Path, default=HERE.parent / "model")
    ap.add_argument("--baseline", type=Path, action="append", default=[], help="Benign commands, one per line")
    ap.add_argument("--samples", type=int, default=12000)
    ap.add_argument("--seed", type=int, default=0)
    ap.add_argument("--compare", nargs="*", choices=sorted(MODELS), help="Only evaluate the given models, or all of them")
    args = ap.parse_args()

    baseline = [c for p in args.baseline for c in corpus.read_lines(p)]
    texts, y, groups = dataset(baseline, args.samples, args.seed)
    print(f"{(y == 1).sum()} attacks, {(y == 0).sum()} benign commands ({len(baseline)} from --baseline)")
    hand_texts = corpus.read_lines(HERE / "holdout_attacks.txt")
    # Each attack hidden in the middle of harmless commands
    noise = "; ".join(c for c, _ in synth.benign(40, 99))
    hand, plain, doc = (Segmented(t) for t in (hand_texts, corpus.read_lines(HERE / "holdout_plain.txt"), corpus.doc_commands()))
    padded = Segmented([f"{noise}; {t}; {noise}" for t in hand_texts])
    # A model finding the padded attacks is only useful if it does not report the padding itself
    padding = Segmented([f"{n}; {n}" for n in ("; ".join(c for c, _ in synth.benign(40, s)) for s in range(99, 119))])
    data = (Segmented(texts), featurize(texts), y, groups, doc, hand, plain, padded, padding)

    if args.compare is not None:
        for name in args.compare or MODELS:
            evaluate(name, MODELS[name], data, [0.01])
        return

    oof = evaluate("logistic", fit_logistic, data, [0.01, 0.001])

    def threshold(fpr):
        return quantile_by_group(oof[y == 0], groups[y == 0], 1 - fpr)

    for g in sorted(set(groups[y == 1])):
        s, policy = oof[groups == g] > threshold(0.01), data[0].policy[groups == g]
        print(f"  {g:<18} unseen-technique recall: model {s.mean():.3f}, model+policy {(s | policy).mean():.3f}")

    model = LogisticRegression(alpha=1 / 3, class_weight="balanced", max_iter=2000).fit(data[1], y)
    benign = [t for t, label in zip(texts, y) if label == 0]
    table = novelty_table(benign)
    thresholds = {
        "suspicious": round(float(sigmoid(threshold(0.01))), 4),
        "high": round(float(sigmoid(threshold(0.001))), 4),
        # An unusual command only needs a weaker score to be reported
        "novel": 0.97,
        "suspicious_if_novel": round(float(sigmoid(threshold(0.03))), 4),
        # Commands never reported, compared as a whole with the command as received
        "allow": [],
    }
    predict = export(args.out, model, table, thresholds, texts)
    drift = np.abs(sigmoid(hand.score(predict)) - sigmoid(hand.score(model.decision_function))).max()
    print(f"\nThresholds: {thresholds}\nLargest change of a holdout score due to INT8: {drift:.4f}")
    doc_texts = corpus.doc_commands()
    for title, ts, s in (("Missed attacks", hand_texts, np.maximum(sigmoid(hand.score(predict)), hand.policy)), ("False positives in the docs", doc_texts, np.maximum(sigmoid(doc.score(predict)), doc.policy))):
        print(f"\n{title}:")
        wanted = [(v, t) for v, t in zip(s, ts) if (v >= thresholds["suspicious"]) == (title != "Missed attacks")]
        for v, t in sorted(wanted, reverse=True)[:30]:
            print(f"  {v:.3f} nov={novelty(table, t):.2f} {t[:140]}")


if __name__ == "__main__":
    main()

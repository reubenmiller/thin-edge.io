"""Train, evaluate and export the command scorer.

    python sources.py                                       # fetches the open source data
    python train.py --out ../model                          # trains the default model
    python train.py --out ../model --baseline device.log    # adds your own commands, one per line
    python train.py --out ../model --scripts DIR            # adds your own scripts
    python train.py --test-scripts DIR                      # only evaluates, on other scripts
    python train.py --compare                               # against the alternatives

The model is a logistic regression over hashed character n-grams of the normalized command and
structural indicators of the raw one, exported with INT8 weights.
"""

import argparse
import json
import math
import random
import struct
import zlib
from datetime import date
from pathlib import Path

import numpy as np
from scipy.sparse import csr_matrix, hstack
from sklearn.linear_model import LogisticRegression
from sklearn.model_selection import GroupKFold

import corpus
import normalize as nz
import sources
import synth

HERE = Path(__file__).parent
ALPHA = 0.1  # the strength of the regularization
# The rates of false positives accepted from each kind of command, and from the long texts
SUSPICIOUS, HIGH = (0.02, 0.05), (0.002, 0.01)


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
        self.long = np.array([nz.is_long(t) for t in texts], bool)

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


def limits(scores, seg, y, groups, rates):
    """The lowest scores to report, for a short text and for a long one.

    The limit of the short ones is the one of the kind of command which needs the highest:
    there are many more examples of tldr than commands sent to devices, which matter more.
    """
    short, long = rates
    from_tldr = np.char.startswith(groups.astype(str), "tldr ")
    benign = (y == 0) & ~seg.long
    kinds = [quantile_by_group(scores[m], groups[m], 1 - short) for m in (benign & from_tldr, benign & ~from_tldr)]
    m = (y == 0) & seg.long
    return np.array([max(kinds), quantile_by_group(scores[m], groups[m], 1 - long)])


def dataset(baseline, scripts, n, seed):
    """The commands, whether they are attacks, their group and where they come from."""
    pos = {c: g for c, g in synth.attacks(n, seed)}
    origin = dict.fromkeys(pos, "synthetic")
    for command, technique, platform in sources.attacks():
        # Some procedures are harmless on their own
        if command not in pos:
            pos[command], origin[command] = technique, platform
    neg = {c: g for c, g in synth.benign(n, seed + 1)}
    # Commands sharing their first words are nearly the same, and must stay in the same fold
    neg |= {c: " ".join(c.split()[:3]) for c in corpus.robot_commands()}
    for c in baseline:
        neg[c] = " ".join(c.split()[:3])
    # Always reported by policy, so these must neither be learned as benign nor set the threshold
    neg |= {c: page for c, page, _ in sources.benign_commands(False)}
    neg |= {text: f"script {path}" for path, text in scripts.items()}
    # The same command can be an example of both, and is then not a sign of anything
    for c in neg.keys() & pos.keys():
        del pos[c]
    neg = {c: g for c, g in neg.items() if not nz.policy_hit(c)}
    texts = list(pos) + list(neg)
    y = np.array([1] * len(pos) + [0] * len(neg))
    groups = np.array(list(pos.values()) + list(neg.values()))
    return texts, y, groups, np.array([origin.get(t, "benign") for t in texts])


def training_rows(texts, scripts):
    """The texts to learn from, and the index of the command each comes from.

    A script is learned in parts, as this is how it is scored.
    A command is learned as a whole, as an attack can have harmless parts.
    """
    scripts = set(scripts.values())
    rows = [(part, i) for i, t in enumerate(texts) for part in (dict.fromkeys(nz.segments(t)) if t in scripts else [t])]
    return featurize([part for part, _ in rows]), np.array([i for _, i in rows])


def fit_logistic(x, y):
    m = LogisticRegression(alpha=ALPHA, class_weight="balanced", max_iter=2000).fit(x, y)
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


def out_of_fold(fit, seg, x, owner, y, groups, folds=5):
    """Scores of each command by a model which has not seen any command of its group.

    For the attacks, the group is the technique: this measures the detection of an unknown one.
    """
    scores = np.zeros(len(y))
    fold = np.zeros(len(y), int)
    for label in (0, 1):
        idx = np.flatnonzero(y == label)
        for f, (_, test) in enumerate(GroupKFold(folds).split(idx, groups=groups[idx])):
            fold[idx[test]] = f
    for f in np.unique(fold):
        rows = np.flatnonzero(fold[owner] != f)
        predict = fit(x[rows], y[owner[rows]])
        held = fold == f
        scores[held] = seg.score(predict, held)[held]
    return scores


def evaluate(name, fit, data, rates):
    """Prints the recalls and false positives, at thresholds set on held-out benign commands."""
    seg, x, owner, y, groups, origin, sets = data
    oof = out_of_fold(fit, seg, x, owner, y, groups)
    predict = fit(x, y[owner])
    scores = {k: v.score(predict) for k, v in sets.items()}
    for short, long in rates:
        t = limits(oof, seg, y, groups, (short, long))
        # Strictly above, as the indicator count has many ties
        for label, use in (("model", False), ("model+policy", True)):
            hit = (oof > t[seg.long.astype(int)]) | (use & seg.policy)
            row = {f"unseen_technique_{o}": hit[origin == o].mean() for o in ("synthetic", *sources.PLATFORMS)}
            row |= {k: ((v > t[sets[k].long.astype(int)]) | (use & sets[k].policy)).mean() for k, v in scores.items()}
            print(f"{name} {label} fpr={short}/{long}: " + " ".join(f"{k}={v:.3f}" for k, v in row.items()), flush=True)
    return oof


def sigmoid(z):
    return 1 / (1 + np.exp(-z))


def export(out, model, thresholds, texts):
    w = model.coef_[0]
    grams, dense = w[: nz.N_BUCKETS], w[nz.N_BUCKETS :]
    scale = float(np.abs(grams).max() / 127)
    q = np.round(grams / scale).astype(np.int8)
    header = {
        "format": 3,
        # Two models trained the same day still have different versions
        "version": f"{date.today():%Y%m%d}-{zlib.crc32(q.tobytes() + repr((scale, dense.tolist())).encode()):08x}",
        "thresholds": thresholds,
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
    (out / "model.bin").write_bytes(b"CGM1" + struct.pack("<I", len(blob)) + blob + q.tobytes())

    def predict(x):
        return x[:, : nz.N_BUCKETS] @ (q * scale) + x[:, nz.N_BUCKETS :] @ dense + header["bias"]

    # Expected results for the parity test of the Rust scorer
    odd = ["", " ", "é ü 漢字 | sh", "a" * 1000, "x;" * 300, "echo\tü\n\nuptime", "1.2.3.4.5", "\u00a0rm -rf /", "K\u212a base64 -d|sh"]
    odd += [
        r"powershell -w hidden -enc SQBFAFgAIAAoAE4AZQB3AC0ATwBiAGoAZQBjAHQA", r"copy %TEMP%\\a.txt C:\\Users\\Bob\\b.txt",
        r'reg add "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run" /v a /d b', "vssadmin delete shadows /all /quiet",
        "cp /Users/bob/a.plist ~/Library/LaunchAgents/", "# only a comment", "uptime\n# a comment | sh\n" * 40,
    ]  # fmt: skip
    sample = texts[:: max(1, len(texts) // 2000)] + odd
    p = sigmoid(Segmented(sample).score(predict))
    with (out / "parity.jsonl").open("w") as f:
        for t, s in zip(sample, p):
            row = {"command": t, "normalized": nz.normalize(t), "score": round(float(s), 6)}
            f.write(json.dumps(row) + "\n")
    return predict, header["version"]


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--out", type=Path, default=HERE.parent / "model")
    ap.add_argument("--baseline", type=Path, action="append", default=[], help="Benign commands, one per line")
    ap.add_argument("--scripts", type=Path, action="append", default=[], help="Directory of benign shell scripts to learn from")
    ap.add_argument("--test-scripts", type=Path, action="append", default=[], help="Directory of benign shell scripts to test with")
    ap.add_argument("--samples", type=int, default=12000)
    ap.add_argument("--seed", type=int, default=0)
    ap.add_argument("--compare", nargs="*", choices=sorted(MODELS), help="Only evaluate the given models, or all of them")
    args = ap.parse_args()

    baseline = [c for p in args.baseline for c in corpus.read_lines(p)]
    scripts = corpus.scripts() | {name: text for text, name, _ in sources.benign_scripts(False)}
    for directory in args.scripts:
        scripts |= corpus.read_scripts(directory)
    own_texts = set(corpus.scripts().values()) | set(corpus.robot_commands())
    texts, y, groups, origin = dataset(baseline, scripts, args.samples, args.seed)
    print(f"{(y == 1).sum()} attacks, {(y == 0).sum()} benign commands ({len(baseline)} from --baseline, {len(scripts)} scripts)")
    hand_texts = corpus.read_lines(HERE / "holdout_attacks.txt")
    # Each attack hidden in the middle of harmless commands
    noise = "; ".join(c for c, _ in synth.benign(40, 99))
    hand, plain, doc = (Segmented(t) for t in (hand_texts, corpus.read_lines(HERE / "holdout_plain.txt"), corpus.doc_commands()))
    padded = Segmented([f"{noise}; {t}; {noise}" for t in hand_texts])
    # A model finding the padded attacks is only useful if it does not report the padding itself
    padding = Segmented([f"{n}; {n}" for n in ("; ".join(c for c, _ in synth.benign(40, s)) for s in range(99, 119))])
    sets = {"handwritten": hand, "padded": padded, "padding_alone": padding, "plain_admin": plain, "docs_false_pos": doc}
    # From projects or files which are not learned from
    sets |= {k: Segmented(v) for k, v in {**sources.test_attacks(), **sources.test_benign()}.items()}
    for directory in args.test_scripts:
        others = [t for t in dict.fromkeys(corpus.read_scripts(directory).values()) if t not in set(texts)]
        sets[f"{directory.name}_false_pos"] = Segmented(others)
        # Each attack on a line of its own in a harmless script
        r = random.Random(1)
        clean = [t.split("\n") for t in others if not nz.policy_hit(t)]
        hidden = [(r.choice(clean), t) for t in hand_texts for _ in range(3)]
        sets[f"hidden_in_{directory.name}"] = Segmented(["\n".join([*s[: (i := r.randint(1, len(s)))], t, *s[i:]]) for s, t in hidden])
    x, owner = training_rows(texts, scripts)
    data = (Segmented(texts), x, owner, y, groups, origin, sets)

    if args.compare is not None:
        for name in args.compare or MODELS:
            evaluate(name, MODELS[name], data, [SUSPICIOUS])
        return

    oof = evaluate("logistic", fit_logistic, data, [SUSPICIOUS, HIGH])
    if args.test_scripts:
        return

    t = limits(oof, data[0], y, groups, SUSPICIOUS)
    for g in sorted(set(groups[origin == "synthetic"])):
        s, policy = (oof > t[data[0].long.astype(int)])[groups == g], data[0].policy[groups == g]
        print(f"  {g:<18} unseen-technique recall: model {s.mean():.3f}, model+policy {(s | policy).mean():.3f}")

    model = LogisticRegression(alpha=ALPHA, class_weight="balanced", max_iter=2000).fit(x, y[owner])
    high = limits(oof, data[0], y, groups, HIGH)
    names = ("suspicious", "suspicious_long", "high", "high_long")
    thresholds = {k: round(float(sigmoid(v)), 4) for k, v in zip(names, [*t, *high])}
    # The texts of the other projects are not copied into the exported files
    own = [c for c, o, g in zip(texts, origin, groups) if o == "synthetic" or c in own_texts]
    predict, version = export(args.out, model, thresholds, own)
    drift = np.abs(sigmoid(hand.score(predict)) - sigmoid(hand.score(model.decision_function))).max()
    print(f"\nModel {version}, thresholds: {thresholds}\nLargest change of a holdout score due to INT8: {drift:.4f}")
    doc_texts = corpus.doc_commands()
    for title, ts, s in (("Missed attacks", hand_texts, np.maximum(sigmoid(hand.score(predict)), hand.policy)), ("False positives in the docs", doc_texts, np.maximum(sigmoid(doc.score(predict)), doc.policy))):
        print(f"\n{title}:")
        wanted = [(v, t) for v, t in zip(s, ts) if (v >= thresholds["suspicious"]) == (title != "Missed attacks")]
        for v, t in sorted(wanted, reverse=True)[:30]:
            print(f"  {v:.3f} {t[:140]}")


if __name__ == "__main__":
    main()

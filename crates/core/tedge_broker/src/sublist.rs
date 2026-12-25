//! Subscription index: a trie of subject tokens with `*` and `>` wildcard branches.

use bytes::Bytes;
use std::collections::HashMap;
use std::hash::BuildHasher;
use std::hash::Hasher;
use std::sync::Arc;

/// Most tokens matched without allocating; longer subjects use the heap
const STACK_TOKENS: usize = 16;

/// Tokens of the deepest subject the index takes. Matching, removing and
/// dropping subscriptions recurse once per token, so without a limit one
/// subscription could overflow the stack, which ends the process.
///
/// The limits on what clients may send ([crate::protocol::MAX_TOKENS] and
/// [crate::mqtt] topics) are lower; this one holds whoever calls.
pub(crate) const MAX_DEPTH: usize = 512;

/// FNV-1a with a per-process random seed
///
/// Subject tokens are short, and SipHash (the std default) was a fifth of the
/// cost of routing a message. The random seed keeps clients from choosing
/// colliding subjects in advance.
#[derive(Clone, Copy)]
struct TokenHasherBuilder {
    seed: u64,
}

impl Default for TokenHasherBuilder {
    fn default() -> Self {
        TokenHasherBuilder {
            seed: fastrand::u64(..),
        }
    }
}

impl BuildHasher for TokenHasherBuilder {
    type Hasher = TokenHasher;

    fn build_hasher(&self) -> TokenHasher {
        TokenHasher(0xcbf2_9ce4_8422_2325 ^ self.seed)
    }
}

struct TokenHasher(u64);

impl Hasher for TokenHasher {
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 ^= u64::from(*b);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

pub(crate) struct Sublist<T> {
    root: Level<T>,
    count: usize,
}

struct Level<T> {
    literals: HashMap<Bytes, Node<T>, TokenHasherBuilder>,
    /// `*`: matches exactly one token
    single: Option<Box<Node<T>>>,
    /// `>`: matches one or more trailing tokens
    rest: Option<Box<Node<T>>>,
}

struct Node<T> {
    next: Option<Box<Level<T>>>,
    subs: Vec<Arc<T>>,
}

impl<T> Default for Level<T> {
    fn default() -> Self {
        Level {
            literals: HashMap::default(),
            single: None,
            rest: None,
        }
    }
}

impl<T> Default for Node<T> {
    fn default() -> Self {
        Node {
            next: None,
            subs: Vec::new(),
        }
    }
}

impl<T> Default for Sublist<T> {
    fn default() -> Self {
        Sublist {
            root: Level::default(),
            count: 0,
        }
    }
}

impl<T> Sublist<T> {
    /// Adds a subscription for `subject`, which must be a valid subscribe
    /// subject. One of more than [MAX_DEPTH] tokens is not added.
    pub fn insert(&mut self, subject: &Bytes, sub: Arc<T>) {
        if subject.iter().filter(|b| **b == b'.').count() >= MAX_DEPTH {
            tracing::warn!("Ignoring a subscription to a subject of more than {MAX_DEPTH} tokens");
            return;
        }
        let mut level = &mut self.root;
        let mut tokens = split(subject).peekable();
        while let Some(token) = tokens.next() {
            let node = match token.as_ref() {
                b"*" => level.single.get_or_insert_with(Box::default).as_mut(),
                b">" => level.rest.get_or_insert_with(Box::default).as_mut(),
                _ => level.literals.entry(token).or_default(),
            };
            if tokens.peek().is_none() {
                node.subs.push(sub);
                self.count += 1;
                return;
            }
            level = node.next.get_or_insert_with(Box::default);
        }
    }

    /// Removes the subscription (compared by pointer) and prunes empty branches
    ///
    /// Returns `false` if it was not in the index.
    pub fn remove(&mut self, subject: &Bytes, sub: &Arc<T>) -> bool {
        let tokens: Vec<Bytes> = split(subject).collect();
        let removed = remove_from(&mut self.root, &tokens, sub);
        if removed {
            self.count -= 1;
        }
        removed
    }

    /// Returns every subscription whose subject matches the literal `subject`
    pub fn matches(&self, subject: &[u8]) -> Vec<Arc<T>> {
        let mut out = Vec::new();
        self.matches_into(subject, &mut out);
        out
    }

    /// Appends every subscription whose subject matches the literal `subject`
    /// to `out`, which callers reuse to save an allocation per message
    pub fn matches_into(&self, subject: &[u8], out: &mut Vec<Arc<T>>) {
        with_tokens(subject, |tokens| {
            collect(&self.root, tokens, &mut |subs| {
                out.extend(subs.iter().cloned())
            })
        });
    }

    /// Whether any subscription matches the literal `subject`
    pub fn has_match(&self, subject: &[u8]) -> bool {
        let mut found = false;
        with_tokens(subject, |tokens| {
            collect(&self.root, tokens, &mut |subs| found |= !subs.is_empty())
        });
        found
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.count
    }
}

fn split(subject: &Bytes) -> impl Iterator<Item = Bytes> + '_ {
    let mut start = 0;
    let mut done = false;
    std::iter::from_fn(move || {
        if done {
            return None;
        }
        match subject[start..].iter().position(|b| *b == b'.') {
            Some(pos) => {
                let token = subject.slice(start..start + pos);
                start += pos + 1;
                Some(token)
            }
            None => {
                done = true;
                Some(subject.slice(start..))
            }
        }
    })
}

/// Calls `f` with the tokens of `subject`, split without allocating for most subjects
fn with_tokens(subject: &[u8], f: impl FnOnce(&[&[u8]])) {
    let mut stack: [&[u8]; STACK_TOKENS] = [&[]; STACK_TOKENS];
    let mut n = 0;
    for token in subject.split(|b| *b == b'.') {
        if n == STACK_TOKENS {
            let tokens: Vec<&[u8]> = subject.split(|b| *b == b'.').collect();
            return f(&tokens);
        }
        stack[n] = token;
        n += 1;
    }
    f(&stack[..n])
}

/// Calls `found` with each set of subscriptions matching `tokens`
fn collect<T>(level: &Level<T>, tokens: &[&[u8]], found: &mut impl FnMut(&[Arc<T>])) {
    let Some((first, rest)) = tokens.split_first() else {
        return;
    };
    if let Some(node) = &level.rest {
        found(&node.subs);
    }
    let candidates = [level.literals.get(*first), level.single.as_deref()];
    for node in candidates.into_iter().flatten() {
        if rest.is_empty() {
            found(&node.subs);
        } else if let Some(next) = &node.next {
            collect(next, rest, found);
        }
    }
}

/// Removes `sub` below `level`; returns whether it was found
fn remove_from<T>(level: &mut Level<T>, tokens: &[Bytes], sub: &Arc<T>) -> bool {
    let Some((first, rest)) = tokens.split_first() else {
        return false;
    };
    let removed = match first.as_ref() {
        b"*" => level
            .single
            .as_deref_mut()
            .is_some_and(|node| remove_from_node(node, rest, sub)),
        b">" => level
            .rest
            .as_deref_mut()
            .is_some_and(|node| remove_from_node(node, rest, sub)),
        _ => level
            .literals
            .get_mut(first)
            .is_some_and(|node| remove_from_node(node, rest, sub)),
    };
    if removed {
        // Prune the branch we came through if nothing is left in it, so the
        // index does not grow with every short-lived subject (e.g. reply inboxes).
        match first.as_ref() {
            b"*" if level.single.as_deref().is_some_and(Node::is_empty) => level.single = None,
            b">" if level.rest.as_deref().is_some_and(Node::is_empty) => level.rest = None,
            _ => {
                if level.literals.get(first).is_some_and(Node::is_empty) {
                    level.literals.remove(first);
                }
            }
        }
    }
    removed
}

fn remove_from_node<T>(node: &mut Node<T>, rest: &[Bytes], sub: &Arc<T>) -> bool {
    if rest.is_empty() {
        let before = node.subs.len();
        node.subs.retain(|s| !Arc::ptr_eq(s, sub));
        return node.subs.len() < before;
    }
    let Some(next) = node.next.as_deref_mut() else {
        return false;
    };
    let removed = remove_from(next, rest, sub);
    if removed && next.is_empty() {
        node.next = None;
    }
    removed
}

impl<T> Level<T> {
    fn is_empty(&self) -> bool {
        self.literals.is_empty() && self.single.is_none() && self.rest.is_none()
    }
}

impl<T> Node<T> {
    fn is_empty(&self) -> bool {
        self.subs.is_empty() && self.next.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn matches_literal_and_wildcard_subscriptions() {
        let mut list = Sublist::default();
        for (subject, id) in [
            ("a.b.c", 1),
            ("a.*.c", 2),
            ("a.>", 3),
            ("*.b.*", 4),
            ("a.b", 5),
            (">", 6),
        ] {
            list.insert(&Bytes::from(subject), Arc::new(id));
        }
        assert_eq!(ids(&list, "a.b.c"), vec![1, 2, 3, 4, 6]);
        assert_eq!(ids(&list, "a.b"), vec![3, 5, 6]);
        assert_eq!(ids(&list, "a"), vec![6]);
        assert_eq!(ids(&list, "x.y"), vec![6]);
    }

    #[test]
    fn has_match_agrees_with_matches() {
        let mut list = Sublist::default();
        for (subject, id) in [("a.b.c", 1), ("a.*.d", 2), ("x.>", 3)] {
            list.insert(&Bytes::from(subject), Arc::new(id));
        }
        let long = (0..40).map(|i| i.to_string()).collect::<Vec<_>>().join(".");
        list.insert(&Bytes::from(format!("{long}.>")), Arc::new(4));
        for subject in [
            "a.b.c",
            "a.q.d",
            "a.b",
            "x",
            "x.y.z",
            "q",
            &format!("{long}.end"),
            &long,
        ] {
            assert_eq!(
                list.has_match(subject.as_bytes()),
                !list.matches(subject.as_bytes()).is_empty(),
                "{subject}"
            );
        }
    }

    #[test]
    fn matches_into_appends_to_what_is_there() {
        let mut list = Sublist::default();
        list.insert(&Bytes::from("a.>"), Arc::new(1));
        let mut out = vec![Arc::new(0)];
        list.matches_into(b"a.b", &mut out);
        assert_eq!(out.iter().map(|s| **s).collect::<Vec<_>>(), vec![0, 1]);
    }

    #[test]
    fn full_wildcard_needs_at_least_one_token() {
        let mut list = Sublist::default();
        list.insert(&Bytes::from("a.>"), Arc::new(1));
        assert!(list.matches(b"a").is_empty());
        assert_eq!(list.matches(b"a.b.c.d").len(), 1);
    }

    #[test]
    fn removing_the_last_subscription_leaves_an_empty_index() {
        let mut list = Sublist::default();
        let subs: Vec<(Bytes, Arc<i32>)> = ["_INBOX.1.*", "a.b.c", "a.>"]
            .iter()
            .enumerate()
            .map(|(i, s)| (Bytes::from(*s), Arc::new(i as i32)))
            .collect();
        for (subject, sub) in &subs {
            list.insert(subject, sub.clone());
        }
        for (subject, sub) in &subs {
            assert!(list.remove(subject, sub));
        }
        assert_eq!(list.len(), 0);
        assert!(list.root.is_empty());
    }

    #[test]
    fn removes_only_the_given_subscription() {
        let mut list = Sublist::default();
        let subject = Bytes::from("a.b");
        let (one, two) = (Arc::new(1), Arc::new(2));
        list.insert(&subject, one.clone());
        list.insert(&subject, two.clone());
        assert!(list.remove(&subject, &one));
        assert!(!list.remove(&subject, &one));
        assert_eq!(ids(&list, "a.b"), vec![2]);
    }

    #[test]
    fn a_subject_of_many_tokens_cannot_overflow_the_stack() {
        let subject = |tokens: usize| Bytes::from(vec!["a"; tokens].join("."));
        // A quarter of the stack of a tokio worker, also in a debug build (half of
        // it on Windows, where the calls of a debug build take more)
        let kib = if cfg!(windows) { 1024 } else { 512 };
        std::thread::Builder::new()
            .stack_size(kib * 1024)
            .spawn(move || {
                let deepest = subject(MAX_DEPTH);
                let mut list = Sublist::default();
                let sub = Arc::new(1);
                list.insert(&deepest, sub.clone());
                assert_eq!(list.matches(&deepest).len(), 1);
                assert!(list.remove(&deepest, &sub));
                list.insert(&deepest, sub.clone());
                drop(list);

                let mut list = Sublist::default();
                for tokens in [MAX_DEPTH + 1, 200_000] {
                    list.insert(&subject(tokens), sub.clone());
                    assert_eq!(list.len(), 0);
                    assert!(!list.remove(&subject(tokens), &sub));
                }
                list.insert(&deepest, sub);
                assert!(list.matches(&subject(200_000)).is_empty());
            })
            .unwrap()
            .join()
            .unwrap();
    }

    fn ids(list: &Sublist<i32>, subject: &str) -> Vec<i32> {
        let mut ids: Vec<i32> = list
            .matches(subject.as_bytes())
            .iter()
            .map(|s| **s)
            .collect();
        ids.sort();
        ids
    }
}

//! CPZed: which collector sessions a thread's view covers. Pure (no gpui), so the
//! descendant walk and the exact `tree --session ...` argv are unit tests.

use std::collections::{BTreeMap, BTreeSet};

use cpzed_hierarchy::RowKey;

/// `root` followed by every descendant, depth first, children in key order.
/// Walks the `child -> parent` map backwards, so a descendant whose middle parent
/// has no row any more (a closed thread) is still found. Cycle-safe.
pub fn with_descendants(parents: &BTreeMap<RowKey, RowKey>, root: &RowKey) -> Vec<RowKey> {
    let mut children: BTreeMap<&RowKey, Vec<&RowKey>> = BTreeMap::new();
    for (child, parent) in parents {
        children.entry(parent).or_default().push(child);
    }
    let mut seen: BTreeSet<&RowKey> = BTreeSet::new();
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(key) = stack.pop() {
        if !seen.insert(key) {
            continue;
        }
        out.push(key.clone());
        if let Some(kids) = children.get(key) {
            // Reversed so the smallest key is visited first.
            stack.extend(kids.iter().rev());
        }
    }
    out
}

/// A collector session id is a short token; anything else never reaches the
/// shell command line.
pub fn is_valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The session ids of `root` and all its descendants, in walk order, deduplicated.
/// `resolve` gives a row's session reference (`id`, or `ssh:host:id` for a thread
/// wrapped in ssh, see `remote::qualify`); rows without one (plain
/// terminals, agent threads, closed rows) are skipped, their children are not.
pub fn session_ids(
    parents: &BTreeMap<RowKey, RowKey>,
    root: &RowKey,
    resolve: impl Fn(&RowKey) -> Option<String>,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for key in with_descendants(parents, root) {
        if let Some(id) = resolve(&key).filter(|id| crate::remote::is_valid_ref(id))
            && !out.contains(&id)
        {
            out.push(id);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::ProviderSpec;

    fn t(id: &str) -> RowKey {
        RowKey::Terminal(id.to_string())
    }

    /// root -> (a -> (a1, a2), b); a1 -> a1x. Rows resolve to their own name.
    fn parents() -> BTreeMap<RowKey, RowKey> {
        [
            ("a", "root"),
            ("b", "root"),
            ("a1", "a"),
            ("a2", "a"),
            ("a1x", "a1"),
        ]
        .into_iter()
        .map(|(c, p)| (t(c), t(p)))
        .collect()
    }

    fn name(key: &RowKey) -> Option<String> {
        match key {
            RowKey::Terminal(id) => Some(format!("sess-{id}")),
            RowKey::Thread(_) => None,
        }
    }

    #[test]
    fn a_three_level_hierarchy_sends_self_and_every_descendant() {
        let ids = session_ids(&parents(), &t("root"), name);
        assert_eq!(
            ids,
            [
                "sess-root",
                "sess-a",
                "sess-a1",
                "sess-a1x",
                "sess-a2",
                "sess-b"
            ]
        );
        let spec = ProviderSpec::thread("cpzed", &ids);
        assert_eq!(spec.program, "zsh");
        assert_eq!(
            spec.args[1],
            "cpzed-deliverables tree --project cpzed --session sess-root --session sess-a \
             --session sess-a1 --session sess-a1x --session sess-a2 --session sess-b --json"
        );
        // The middle thread's own subtree only.
        assert_eq!(
            session_ids(&parents(), &t("a"), name),
            ["sess-a", "sess-a1", "sess-a1x", "sess-a2"]
        );
    }

    #[test]
    fn a_closed_middle_parent_keeps_its_children() {
        // `a` has no row / session any more but a1, a2 still point at it.
        let ids = session_ids(&parents(), &t("root"), |key| {
            (key != &t("a")).then(|| name(key)).flatten()
        });
        assert_eq!(
            ids,
            ["sess-root", "sess-a1", "sess-a1x", "sess-a2", "sess-b"]
        );
    }

    #[test]
    fn plain_terminals_and_agent_threads_are_skipped() {
        let mut parents = parents();
        parents.insert(RowKey::Thread("agent".into()), t("root"));
        let ids = session_ids(&parents, &t("root"), |key| match key {
            RowKey::Terminal(id) if id == "b" || id == "a2" => None,
            other => name(other),
        });
        assert_eq!(ids, ["sess-root", "sess-a", "sess-a1", "sess-a1x"]);
    }

    #[test]
    fn duplicate_ids_cycles_and_unsafe_ids_are_handled() {
        // Two rows attached to one session count once.
        let ids = session_ids(&parents(), &t("root"), |key| match key {
            RowKey::Terminal(id) if id == "a" || id == "b" => Some("same".into()),
            _ => None,
        });
        assert_eq!(ids, ["same"]);
        // A cycle in a corrupt map terminates.
        let cyclic: BTreeMap<_, _> = [(t("x"), t("y")), (t("y"), t("x"))].into_iter().collect();
        assert_eq!(with_descendants(&cyclic, &t("x")), [t("x"), t("y")]);
        // Shell metacharacters never reach the command line.
        let bad = session_ids(&BTreeMap::new(), &t("r"), |_| Some("a; rm -rf ~".into()));
        assert!(bad.is_empty());
        assert!(!is_valid_session_id(""));
        assert!(is_valid_session_id("ab12-CD_9"));
    }
}

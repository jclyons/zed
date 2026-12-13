//! CPZed: the flat list of rows the panel draws, derived from the tree and the
//! set of expanded nodes. Pure, so the three-level done/total rendering is a unit test.

use std::collections::HashSet;

use crate::model::{Deliverable, Node, NodeState, Progress, StepState, Tree};

/// Header notes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeaderNotes {
    /// `install_tracking` is false: "Installed" is not tracked.
    pub install_not_tracked: bool,
    /// The collector's data is stale (or the last refresh failed).
    pub stale: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Row {
    Node {
        /// Unique path (`ws/task/item` ids) used for expansion and element ids.
        key: String,
        depth: usize,
        level: String,
        title: String,
        state: NodeState,
        progress: Progress,
        /// Jira link text, e.g. `CPZED-40`, when a link exists.
        link: Option<String>,
        owners: Vec<String>,
        mismatch: Option<String>,
        partial: bool,
        expandable: bool,
        expanded: bool,
    },
    Deliverable {
        key: String,
        /// Key of the node that holds this PR (`UNFILED_KEY` for an unfiled one).
        parent_key: String,
        owners: Vec<String>,
        depth: usize,
        number: String,
        title: String,
        state: StepState,
        step: Option<String>,
        progress: Progress,
        url: Option<String>,
        error: Option<String>,
    },
    UnfiledHeader {
        count: usize,
        expanded: bool,
    },
    Error {
        text: String,
    },
    Empty,
}

/// Owner chips collapse to the first owner plus a `+N` count.
pub fn collapse_owners(owners: &[String]) -> (Option<String>, usize) {
    (owners.first().cloned(), owners.len().saturating_sub(1))
}

pub const UNFILED_KEY: &str = "\u{0}unfiled";

pub fn header_notes(tree: &Tree, last_refresh_failed: bool) -> HeaderNotes {
    HeaderNotes {
        install_not_tracked: !tree.install_tracking,
        stale: tree.stale || last_refresh_failed,
    }
}

fn deliverable_row(key: String, parent_key: &str, depth: usize, d: &Deliverable) -> Row {
    Row::Deliverable {
        key,
        parent_key: parent_key.to_string(),
        owners: d.owners.clone(),
        depth,
        number: d.number_label().to_string(),
        title: d.title.clone(),
        state: d.state,
        step: d.current_step().map(|step| step.label.clone()),
        progress: d.progress.clone(),
        url: d.url.clone(),
        error: d.error.clone(),
    }
}

fn push_node(
    node: &Node,
    parent: &str,
    depth: usize,
    expanded: &HashSet<String>,
    out: &mut Vec<Row>,
) {
    let key = if parent.is_empty() {
        node.id.clone()
    } else {
        format!("{parent}/{}", node.id)
    };
    let expandable = !node.children.is_empty() || !node.deliverables.is_empty();
    let is_open = expandable && expanded.contains(&key);
    out.push(Row::Node {
        key: key.clone(),
        depth,
        level: node.level.clone(),
        title: node.title.clone(),
        state: node.state,
        progress: node.progress.clone(),
        link: node.link.as_ref().map(|link| link.r#ref.clone()),
        owners: node.owners.clone(),
        mismatch: node.mismatch.then(|| {
            node.mismatch_reason
                .clone()
                .filter(|reason| !reason.is_empty())
                .unwrap_or_else(|| "state does not match its deliverables".into())
        }),
        partial: node.partial,
        expandable,
        expanded: is_open,
    });
    if !is_open {
        return;
    }
    for deliverable in &node.deliverables {
        deliverable_row(
            format!("{key}/{}", deliverable.r#ref),
            &key,
            depth + 1,
            deliverable,
        )
        .push_to(out);
    }
    for child in &node.children {
        push_node(child, &key, depth + 1, expanded, out);
    }
}

impl Row {
    fn push_to(self, out: &mut Vec<Row>) {
        out.push(self);
    }
}

/// Rows of the Workstreams view.
pub fn flatten(tree: &Tree, expanded: &HashSet<String>) -> Vec<Row> {
    let mut out = Vec::new();
    for workstream in &tree.workstreams {
        push_node(workstream, "", 0, expanded, &mut out);
    }
    if !tree.unfiled.is_empty() {
        let open = expanded.contains(UNFILED_KEY);
        out.push(Row::UnfiledHeader {
            count: tree.unfiled.len(),
            expanded: open,
        });
        if open {
            for deliverable in &tree.unfiled {
                out.push(deliverable_row(
                    format!("{UNFILED_KEY}/{}", deliverable.r#ref),
                    UNFILED_KEY,
                    1,
                    deliverable,
                ));
            }
        }
    }
    if out.is_empty() {
        out.push(Row::Empty);
    }
    out
}

/// The keys to expand so that the node at `key` (`ws/task/item`) is visible and open.
pub fn path_keys(key: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut at = 0;
    for part in key.split('/') {
        at += part.len();
        out.push(key[..at].to_string());
        at += 1;
    }
    out
}

/// Every key (the thread view starts fully open).
pub fn all_keys(tree: &Tree) -> HashSet<String> {
    fn walk(node: &Node, parent: &str, out: &mut HashSet<String>) {
        let key = if parent.is_empty() {
            node.id.clone()
        } else {
            format!("{parent}/{}", node.id)
        };
        for child in &node.children {
            walk(child, &key, out);
        }
        out.insert(key);
    }
    let mut out = HashSet::new();
    for workstream in &tree.workstreams {
        walk(workstream, "", &mut out);
    }
    out.insert(UNFILED_KEY.to_string());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../tests/fixtures/tree_v2.json");

    fn tree() -> Tree {
        Tree::parse(FIXTURE).expect("fixture")
    }

    fn node_labels(rows: &[Row]) -> Vec<(usize, String, String)> {
        rows.iter()
            .filter_map(|row| match row {
                Row::Node {
                    depth,
                    title,
                    progress,
                    ..
                } => Some((*depth, title.clone(), progress.label())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn collapsed_tree_shows_only_workstreams_and_the_unfiled_header() {
        let rows = flatten(&tree(), &HashSet::new());
        assert_eq!(
            node_labels(&rows),
            [
                (0, "Deliverables pane".into(), "2/5".into()),
                (0, "Parked ideas".into(), "0/0".into()),
            ]
        );
        assert_eq!(
            rows.last(),
            Some(&Row::UnfiledHeader {
                count: 1,
                expanded: false
            })
        );
    }

    #[test]
    fn expanding_all_shows_three_levels_with_done_over_total_at_each() {
        let tree = tree();
        let rows = flatten(&tree, &all_keys(&tree));
        assert_eq!(
            node_labels(&rows),
            [
                (0, "Deliverables pane".into(), "2/5".into()),
                (1, "Panel".into(), "1/3".into()),
                (2, "Tree view".into(), "0/2".into()),
                (1, "Thread view".into(), "1/2".into()),
                (0, "Parked ideas".into(), "0/0".into()),
            ]
        );
        let deliverables: Vec<_> = rows
            .iter()
            .filter_map(|row| match row {
                Row::Deliverable {
                    key,
                    number,
                    progress,
                    step,
                    depth,
                    ..
                } => Some((
                    key.clone(),
                    *depth,
                    number.clone(),
                    progress.label(),
                    step.clone(),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            deliverables,
            [
                (
                    "deliv/d2a/jclyons/zed#40".into(),
                    2,
                    "40".into(),
                    "3/6".into(),
                    Some("Reviewer".into())
                ),
                (
                    "deliv/d2a/jclyons/zed#41".into(),
                    2,
                    "41".into(),
                    "6/6".into(),
                    None
                ),
                (
                    format!("{UNFILED_KEY}/jclyons/zed#99"),
                    1,
                    "99".into(),
                    "1/6".into(),
                    None
                ),
            ]
        );
    }

    #[test]
    fn link_chip_owners_and_mismatch_text_ride_on_the_row() {
        let tree = tree();
        let rows = flatten(&tree, &all_keys(&tree));
        let Some(Row::Node {
            link,
            owners,
            mismatch,
            partial,
            ..
        }) = rows.get(1)
        else {
            panic!("task row: {rows:?}");
        };
        assert_eq!(link.as_deref(), Some("CPZED-D2a"));
        assert_eq!(owners, &["cpzed-d2a"]);
        assert_eq!(mismatch.as_deref(), Some("task done but PR open"));
        assert!(!partial);
        let Some(Row::Node {
            link,
            partial,
            mismatch,
            ..
        }) = rows
            .iter()
            .find(|row| matches!(row, Row::Node { title, .. } if title == "Thread view"))
        else {
            panic!("thread row");
        };
        assert!(link.is_none() && mismatch.is_none());
        assert!(*partial);
    }

    #[test]
    fn a_mismatch_without_a_reason_still_has_text() {
        let tree = Tree::parse(r#"{"version":2,"workstreams":[{"id":"a","mismatch":true}]}"#)
            .expect("parse");
        let rows = flatten(&tree, &HashSet::new());
        let Some(Row::Node { mismatch, .. }) = rows.first() else {
            panic!()
        };
        assert!(mismatch.as_deref().is_some_and(|text| !text.is_empty()));
    }

    #[test]
    fn owners_collapse_to_the_first_plus_a_count() {
        let owners = |n: usize| (0..n).map(|i| format!("o{i}")).collect::<Vec<_>>();
        assert_eq!(collapse_owners(&owners(0)), (None, 0));
        assert_eq!(collapse_owners(&owners(1)), (Some("o0".into()), 0));
        assert_eq!(collapse_owners(&owners(3)), (Some("o0".into()), 2));
    }

    #[test]
    fn an_empty_tree_has_an_empty_row() {
        let tree = Tree::parse(r#"{"version":2}"#).expect("parse");
        assert_eq!(flatten(&tree, &HashSet::new()), [Row::Empty]);
    }

    #[test]
    fn header_notes_follow_install_tracking_and_staleness() {
        let tree = tree();
        assert_eq!(
            header_notes(&tree, false),
            HeaderNotes {
                install_not_tracked: true,
                stale: true
            }
        );
        let fresh = Tree::parse(r#"{"version":2,"install_tracking":true}"#).expect("parse");
        assert_eq!(header_notes(&fresh, false), HeaderNotes::default());
        assert!(header_notes(&fresh, true).stale);
    }

    #[test]
    fn path_keys_lists_every_prefix_of_a_node_key() {
        assert_eq!(path_keys("a"), ["a"]);
        assert_eq!(path_keys("a/b/c"), ["a", "a/b", "a/b/c"]);
    }

    #[test]
    fn deliverable_rows_carry_their_holder_and_owners() {
        let tree = Tree::parse(
            r#"{"version":2,"workstreams":[{"id":"w","children":[],"deliverables":[
              {"ref":"o/r#5","owners":["s1","s2"]}]}]}"#,
        )
        .expect("parse");
        let rows = flatten(&tree, &all_keys(&tree));
        assert!(matches!(
            rows.get(1),
            Some(Row::Deliverable { parent_key, owners, .. })
                if parent_key == "w" && owners == &["s1".to_string(), "s2".to_string()]
        ));
    }
}

//! CPZed: the flat list of rows the panel draws, derived from the tree and the
//! set of expanded nodes. Pure, so the three-level done/total rendering is a unit test.

use std::collections::HashSet;

use crate::model::{Deliverable, Node, NodeState, Progress, StepState, Tree};

/// Where a click on a row goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenTarget {
    /// A PR or ticket: opened in the browser.
    Url(String),
    /// A doc: opened in the workspace.
    File(String),
}

/// The Jira site the ticket chips open on (the fork's own).
pub const JIRA_BROWSE: &str = "https://lyons-software.atlassian.net/browse/";

/// `https://.../browse/KEY` for a Jira-shaped ref (`ABC-12`), else none (a link to
/// anything else is not clickable).
pub fn ticket_url(reference: &str) -> Option<String> {
    let (project, number) = reference.split_once('-')?;
    let project_ok = project
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_uppercase())
        && project
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
    let number_ok = !number.is_empty() && number.chars().all(|c| c.is_ascii_digit());
    (project_ok && number_ok).then(|| format!("{JIRA_BROWSE}{reference}"))
}

/// Only http(s) links are ever handed to the system opener (a collector or a hand-edited file
/// must not be able to open `file:`, `javascript:` or app-scheme URLs).
pub fn is_web_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    (lower.starts_with("https://") || lower.starts_with("http://"))
        && !url.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// A doc path the workspace may open: absolute, no leading `-` or control characters, and the
/// file exists. Anything else is shown as not openable.
pub fn is_openable_doc(path: &str) -> bool {
    path.starts_with('/')
        && !path.starts_with('-')
        && !path.chars().any(char::is_control)
        && std::path::Path::new(path).is_file()
}

/// What a click on a deliverable row opens: a doc its file, a PR its URL.
pub fn deliverable_target(d: &Deliverable) -> Option<OpenTarget> {
    if d.is_doc() {
        return (d.error.is_none() && d.openable).then(|| OpenTarget::File(d.r#ref.clone()));
    }
    d.url
        .as_ref()
        .filter(|url| is_web_url(url))
        .map(|url| OpenTarget::Url(url.clone()))
}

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
        /// Where the link chip goes (a Jira-shaped ref only).
        link_url: Option<String>,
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
        /// What a click opens (PR URL or doc file).
        target: Option<OpenTarget>,
        error: Option<String>,
        /// The step list can be opened (the PR has steps).
        expandable: bool,
        expanded: bool,
        doc: bool,
    },
    /// One step of an expanded deliverable.
    Step {
        depth: usize,
        label: String,
        state: StepState,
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

fn deliverable_rows(
    key: String,
    parent_key: &str,
    depth: usize,
    d: &Deliverable,
    steps_open: &HashSet<String>,
    out: &mut Vec<Row>,
) {
    let expandable = !d.steps.is_empty();
    let expanded = expandable && steps_open.contains(&key);
    let step_rows: Vec<Row> = if expanded {
        d.steps
            .iter()
            .map(|step| Row::Step {
                depth: depth + 1,
                label: step.label.clone(),
                state: step.state,
            })
            .collect()
    } else {
        vec![]
    };
    out.push(Row::Deliverable {
        key,
        parent_key: parent_key.to_string(),
        owners: d.owners.clone(),
        depth,
        number: d.number_label().to_string(),
        title: d.title.clone(),
        state: d.display_state(),
        step: d.current_step().map(|step| step.label.clone()),
        progress: d.progress.clone(),
        target: deliverable_target(d),
        error: d.error.clone(),
        expandable,
        expanded,
        doc: d.is_doc(),
    });
    out.extend(step_rows);
}

fn push_node(
    node: &Node,
    parent: &str,
    depth: usize,
    expanded: &HashSet<String>,
    steps_open: &HashSet<String>,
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
        link_url: node.link.as_ref().and_then(|link| ticket_url(&link.r#ref)),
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
        deliverable_rows(
            format!("{key}/{}", deliverable.r#ref),
            &key,
            depth + 1,
            deliverable,
            steps_open,
            out,
        );
    }
    for child in &node.children {
        push_node(child, &key, depth + 1, expanded, steps_open, out);
    }
}

/// Rows of the Workstreams view (every step list closed).
pub fn flatten(tree: &Tree, expanded: &HashSet<String>) -> Vec<Row> {
    flatten_with_steps(tree, expanded, &HashSet::new())
}

/// Rows with the step lists of the deliverables in `steps_open` (their row keys) open.
pub fn flatten_with_steps(
    tree: &Tree,
    expanded: &HashSet<String>,
    steps_open: &HashSet<String>,
) -> Vec<Row> {
    let mut out = Vec::new();
    for workstream in &tree.workstreams {
        push_node(workstream, "", 0, expanded, steps_open, &mut out);
    }
    if !tree.unfiled.is_empty() {
        let open = expanded.contains(UNFILED_KEY);
        out.push(Row::UnfiledHeader {
            count: tree.unfiled.len(),
            expanded: open,
        });
        if open {
            for deliverable in &tree.unfiled {
                deliverable_rows(
                    format!("{UNFILED_KEY}/{}", deliverable.r#ref),
                    UNFILED_KEY,
                    1,
                    deliverable,
                    steps_open,
                    &mut out,
                );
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

/// A doc file in its own directory under the system temp dir, removed on drop (tests never
/// touch the home directory and leave nothing behind).
#[cfg(test)]
pub(crate) struct TempDoc {
    dir: std::path::PathBuf,
    path: String,
}

#[cfg(test)]
impl TempDoc {
    pub(crate) fn new(name: &str) -> Self {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "cpzed-d5-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join(name);
        std::fs::write(&path, "# doc\n").expect("temp file");
        Self {
            path: path.to_string_lossy().into_owned(),
            dir,
        }
    }

    pub(crate) fn path(&self) -> &str {
        &self.path
    }
}

#[cfg(test)]
impl Drop for TempDoc {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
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

    fn doc(kind: &str, reference: &str, url: Option<&str>, error: Option<&str>) -> Deliverable {
        let mut json = serde_json::json!({"kind": kind, "ref": reference, "title": "t"});
        if let Some(url) = url {
            json["url"] = url.into();
        }
        if let Some(error) = error {
            json["error"] = error.into();
        }
        let mut d: Deliverable = serde_json::from_value(json).expect("deliverable");
        d.check_doc(); // what `Tree::parse` does once per refresh
        d
    }

    #[test]
    fn click_targets_pr_url_doc_file_and_ticket() {
        let pr = doc("pr", "o/r#1", Some("https://github.com/o/r/pull/1"), None);
        assert_eq!(
            deliverable_target(&pr),
            Some(OpenTarget::Url("https://github.com/o/r/pull/1".into()))
        );
        assert_eq!(deliverable_target(&doc("pr", "o/r#2", None, None)), None);
        assert_eq!(
            deliverable_target(&doc("pr", "o/r#2", Some(""), None)),
            None
        );
        for bad in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "zed://settings",
            "ssh://host",
            "ftp://x/y",
            "https:// x",
            "//evil.example/x",
            "https://x/y\nz",
            "https://x/\u{7}y",
            " https://x/y",
        ] {
            assert_eq!(
                deliverable_target(&doc("pr", "o/r#2", Some(bad), None)),
                None,
                "{bad}"
            );
        }
        assert!(deliverable_target(&doc("pr", "o/r#2", Some("HTTP://x/y"), None)).is_some());
        let temp = TempDoc::new("design.md");
        let path = temp.path().to_string();
        let file = doc("doc", &path, None, None);
        assert_eq!(deliverable_target(&file), Some(OpenTarget::File(path)));
        // The disk was looked at once (at parse): drawing never stats the file again.
        drop(temp);
        assert!(deliverable_target(&file).is_some());
        // Not openable: missing file, relative path, leading "-", control characters, a directory.
        let dir = std::env::temp_dir().to_string_lossy().into_owned();
        for bad in [
            "/definitely/not/here.md".to_string(),
            "design.md".to_string(),
            "-rf".to_string(),
            "/tmp/a\nb.md".to_string(),
            "./x.md".to_string(),
            dir,
        ] {
            assert_eq!(
                deliverable_target(&doc("doc", &bad, None, None)),
                None,
                "{bad:?}"
            );
        }
        // A missing doc has nothing to open.
        assert_eq!(
            deliverable_target(&doc("doc", "/tmp/x.md", None, Some("file missing"))),
            None
        );
        assert_eq!(
            ticket_url("CPZED-68").as_deref(),
            Some("https://lyons-software.atlassian.net/browse/CPZED-68")
        );
        for bad in [
            "",
            "CPZED",
            "cpzed-68",
            "CPZED-",
            "CPZED-6x",
            "-5",
            "a b-1",
            "CPZED-1/../x",
        ] {
            assert_eq!(ticket_url(bad), None, "{bad:?}");
        }
    }

    // The "not openable" cases only count when the FILE EXISTS: the path rules alone must refuse.
    // Everything lives in a temp dir (nothing touches HOME).
    #[test]
    fn an_existing_file_is_still_refused_for_a_relative_path_a_control_char_or_a_collector_error() {
        // Relative path to a file that exists (cargo runs tests in the crate dir).
        assert!(std::path::Path::new("Cargo.toml").is_file());
        assert_eq!(
            deliverable_target(&doc("doc", "Cargo.toml", None, None)),
            None
        );
        // Control character in the name of a file that exists.
        let dir = std::env::temp_dir().join(format!("cpzed-d5b-ctl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let weird = dir.join("a\u{7}b.md");
        std::fs::write(&weird, "x").expect("temp file");
        let weird = weird.to_string_lossy().into_owned();
        assert!(std::path::Path::new(&weird).is_file());
        assert_eq!(deliverable_target(&doc("doc", &weird, None, None)), None);
        assert!(!is_openable_doc(&weird));
        // A doc the collector reports an error for is not opened, even though the file exists.
        let temp = TempDoc::new("e.md");
        let ok = doc("doc", temp.path(), None, None);
        assert!(deliverable_target(&ok).is_some());
        let with_error = doc("doc", temp.path(), None, Some("unreadable"));
        assert_eq!(deliverable_target(&with_error), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rows_carry_the_click_targets() {
        let temp = TempDoc::new("a.md");
        let doc_path = temp.path().to_string();
        let tree = Tree::parse(
            &r#"{"version":2,"workstreams":[{"id":"w","level":"workstream","link":{"kind":"epic","ref":"CPZED-40"},
              "children":[{"id":"t","level":"task","link":{"kind":"ticket","ref":"not a key"},
                "deliverables":[
                  {"kind":"pr","ref":"o/r#5","url":"https://x/5","steps":[{"label":"Opened","state":"done"}]},
                  {"kind":"doc","ref":"DOCPATH","title":"a.md"}],"children":[]}],"deliverables":[]}]}"#
                .replace("DOCPATH", &doc_path),
        )
        .expect("parse");
        let rows = flatten(&tree, &all_keys(&tree));
        assert!(matches!(&rows[0], Row::Node { link_url: Some(u), .. }
            if u == "https://lyons-software.atlassian.net/browse/CPZED-40"));
        assert!(matches!(
            &rows[1],
            Row::Node {
                link: Some(_),
                link_url: None,
                ..
            }
        ));
        assert!(
            matches!(&rows[2], Row::Deliverable { doc: false, target: Some(OpenTarget::Url(u)), .. } if u == "https://x/5")
        );
        assert!(
            matches!(&rows[3], Row::Deliverable { doc: true, target: Some(OpenTarget::File(p)), number, .. }
            if *p == doc_path && number == "a.md")
        );
    }

    #[test]
    fn step_lists_open_and_close_per_deliverable() {
        let tree = tree();
        let all = all_keys(&tree);
        let key = "deliv/d2a/jclyons/zed#40".to_string();
        let kinds = |rows: &[Row]| {
            rows.iter()
                .filter(|row| matches!(row, Row::Step { .. }))
                .count()
        };
        let closed = flatten_with_steps(&tree, &all, &HashSet::new());
        assert_eq!(kinds(&closed), 0);
        assert!(closed.iter().any(|row| matches!(row, Row::Deliverable { key: k, expandable: true, expanded: false, .. } if *k == key)));
        let open = flatten_with_steps(&tree, &all, &HashSet::from([key.clone()]));
        let labels: Vec<_> = open
            .iter()
            .filter_map(|row| match row {
                Row::Step {
                    label,
                    state,
                    depth,
                } => Some((label.clone(), *state, *depth)),
                _ => None,
            })
            .collect();
        assert_eq!(
            labels,
            [
                ("Opened".to_string(), StepState::Done, 3),
                ("Reviewer".to_string(), StepState::Todo, 3)
            ]
        );
        assert!(open.iter().any(
            |row| matches!(row, Row::Deliverable { key: k, expanded: true, .. } if *k == key)
        ));
        // A deliverable without steps has nothing to expand, even when asked.
        let other = "deliv/d2a/jclyons/zed#41".to_string();
        let rows = flatten_with_steps(&tree, &all, &HashSet::from([other.clone()]));
        assert_eq!(kinds(&rows), 0);
        assert!(rows.iter().any(|row| matches!(row, Row::Deliverable { key: k, expandable: false, expanded: false, .. } if *k == other)));
    }

    #[test]
    fn an_unknown_install_step_is_not_in_progress() {
        let merged: Deliverable = serde_json::from_str(
            r#"{"ref":"o/r#1","state":"active","steps":[
              {"label":"Opened","state":"done"},{"label":"Merged","state":"done"},
              {"label":"Installed ?","state":"unknown"}]}"#,
        )
        .expect("parse");
        assert_eq!(merged.display_state(), StepState::Unknown);
        assert_eq!(
            merged.current_step().map(|s| s.label.as_str()),
            Some("Merged")
        );
        // A real in-progress step still wins, and a blocked/todo PR is unchanged.
        let ci: Deliverable = serde_json::from_str(
            r#"{"ref":"o/r#2","state":"active","steps":[
              {"label":"Opened","state":"done"},{"label":"CI 1/3","state":"active"},
              {"label":"Installed ?","state":"unknown"}]}"#,
        )
        .expect("parse");
        assert_eq!(ci.display_state(), StepState::Active);
        assert_eq!(ci.current_step().map(|s| s.label.as_str()), Some("CI 1/3"));
        let todo: Deliverable = serde_json::from_str(
            r#"{"ref":"o/r#3","state":"active","steps":[
              {"label":"Reviewer","state":"todo"},{"label":"Installed ?","state":"unknown"}]}"#,
        )
        .expect("parse");
        assert_eq!(todo.display_state(), StepState::Active);
        // Rendered through the rows too.
        let tree = Tree::parse(
            r#"{"version":2,"workstreams":[],"unfiled":[{"ref":"o/r#1","state":"active","steps":[
              {"label":"Merged","state":"done"},{"label":"Installed ?","state":"unknown"}]}]}"#,
        )
        .expect("parse");
        let rows = flatten(&tree, &all_keys(&tree));
        assert!(rows.iter().any(|row| matches!(row, Row::Deliverable { state: StepState::Unknown, step: Some(s), .. } if s == "Merged")));
    }
}

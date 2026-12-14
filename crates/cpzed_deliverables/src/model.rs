//! CPZed: the `tree-v2` JSON the collector prints (`cpzed-deliverables tree --json`).
//! Unknown fields are ignored (the schema is append-only); a different `version`
//! or garbage is an error the panel shows as a row, never a panic.

use serde::Deserialize;

pub const SUPPORTED_VERSION: u32 = 2;

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct Progress {
    #[serde(default)]
    pub done: u32,
    #[serde(default)]
    pub total: u32,
}

impl Progress {
    /// Fill of the bar, 0.0 to 1.0. An empty total is an empty bar.
    pub fn fraction(&self) -> f32 {
        if self.total == 0 {
            0.0
        } else {
            (self.done as f32 / self.total as f32).clamp(0.0, 1.0)
        }
    }

    pub fn label(&self) -> String {
        format!("{}/{}", self.done, self.total)
    }
}

/// Step and deliverable state (`todo|active|blocked|done|unknown`); anything
/// else reads as `Unknown`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StepState {
    Todo,
    Active,
    Blocked,
    Done,
    #[default]
    Unknown,
}

impl<'de> Deserialize<'de> for StepState {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Ok(match text.as_str() {
            "todo" => Self::Todo,
            "active" => Self::Active,
            "blocked" => Self::Blocked,
            "done" => Self::Done,
            _ => Self::Unknown,
        })
    }
}

impl StepState {
    pub fn text(self) -> &'static str {
        match self {
            Self::Todo => "to do",
            Self::Active => "active",
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::Unknown => "unknown",
        }
    }
}

/// Manager state of a node (`queued|building|review|done|parked`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NodeState {
    Queued,
    Building,
    Review,
    Done,
    Parked,
    #[default]
    Other,
}

impl<'de> Deserialize<'de> for NodeState {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Ok(match text.as_str() {
            "queued" => Self::Queued,
            "building" => Self::Building,
            "review" => Self::Review,
            "done" => Self::Done,
            "parked" => Self::Parked,
            _ => Self::Other,
        })
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Link {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub r#ref: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Step {
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub state: StepState,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Deliverable {
    /// `pr` (default) or `doc`.
    #[serde(default = "default_kind")]
    pub kind: String,
    /// `owner/repo#N` for a PR, the absolute file path for a doc.
    pub r#ref: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub progress: Progress,
    #[serde(default)]
    pub state: StepState,
    #[serde(default)]
    pub steps: Vec<Step>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub owners: Vec<String>,
    /// Why an unfiled PR is unfiled.
    #[serde(default)]
    pub reason: Option<String>,
    /// A doc whose file exists and may be opened. Checked once when a refresh is parsed
    /// (`Tree::parse`), never while drawing.
    #[serde(skip)]
    pub openable: bool,
}

impl Deliverable {
    pub(crate) fn check_doc(&mut self) {
        self.openable = self.is_doc() && crate::rows::is_openable_doc(&self.r#ref);
    }

    pub fn is_doc(&self) -> bool {
        self.kind == "doc"
    }

    /// `#N` of the ref (the whole ref when it has no `#`); a doc shows its file name.
    pub fn number_label(&self) -> &str {
        if self.is_doc() {
            return self.r#ref.rsplit('/').next().unwrap_or(&self.r#ref);
        }
        match self.r#ref.rsplit_once('#') {
            Some((_, number)) => number,
            None => &self.r#ref,
        }
    }

    /// The step that explains the state: the first one that is not done. A step whose
    /// state is unknown (e.g. "Installed ?" while installs are not tracked) never
    /// explains anything: it is not work in progress.
    pub fn current_step(&self) -> Option<&Step> {
        self.steps
            .iter()
            .find(|step| !matches!(step.state, StepState::Done | StepState::Unknown))
            .or_else(|| {
                self.steps
                    .iter()
                    .rev()
                    .find(|step| step.state == StepState::Done)
            })
            .or(self.steps.last())
    }

    /// The state to draw. The collector calls a PR "active" while its last step is
    /// unknown; when nothing is in progress or blocked and the only open steps are
    /// unknown, it is shown as unknown, not as in progress.
    pub fn display_state(&self) -> StepState {
        let open = |state| self.steps.iter().any(|step| step.state == state);
        if self.state == StepState::Active
            && open(StepState::Unknown)
            && !open(StepState::Active)
            && !open(StepState::Blocked)
            && !open(StepState::Todo)
        {
            StepState::Unknown
        } else {
            self.state
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Node {
    pub id: String,
    /// `workstream|task|item`.
    #[serde(default)]
    pub level: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub state: NodeState,
    #[serde(default)]
    pub owners: Vec<String>,
    #[serde(default)]
    pub link: Option<Link>,
    /// Ticket keys and aliases of the node (the first is its Jira-style key).
    #[serde(default)]
    pub keys: Vec<String>,
    #[serde(default)]
    pub progress: Progress,
    #[serde(default)]
    pub mismatch: bool,
    #[serde(default)]
    pub mismatch_reason: Option<String>,
    #[serde(default)]
    pub partial: bool,
    #[serde(default)]
    pub deliverables: Vec<Deliverable>,
    #[serde(default)]
    pub children: Vec<Node>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Tree {
    pub version: u32,
    #[serde(default)]
    pub project: String,
    #[serde(default)]
    pub as_of: String,
    #[serde(default)]
    pub stale: bool,
    /// False when no `deployed.json` exists, so "Installed" is not tracked.
    #[serde(default = "default_true")]
    pub install_tracking: bool,
    #[serde(default)]
    pub workstreams: Vec<Node>,
    #[serde(default)]
    pub unfiled: Vec<Deliverable>,
    #[serde(default)]
    pub scope: Option<ScopeInfo>,
}

/// The collector's `scope` block: for each `--session` input, every identity
/// (session name, id, attach id) a node's `owners` may name it by.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct ScopeInfo {
    #[serde(default)]
    pub resolved: std::collections::BTreeMap<String, Vec<String>>,
}

fn default_kind() -> String {
    "pr".into()
}

fn default_true() -> bool {
    true
}

/// Why the provider output was not usable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseError {
    Garbage(String),
    Version(u32),
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Garbage(why) => write!(f, "provider output is not a deliverables tree: {why}"),
            Self::Version(version) => write!(
                f,
                "provider speaks tree v{version}; this CPZed reads v{SUPPORTED_VERSION} (update one of them)"
            ),
        }
    }
}

impl Tree {
    /// A tree with nothing in it (a thread with no collector sessions).
    pub fn empty() -> Self {
        Self {
            version: SUPPORTED_VERSION,
            project: String::new(),
            as_of: String::new(),
            stale: false,
            install_tracking: true,
            workstreams: Vec::new(),
            unfiled: Vec::new(),
            scope: None,
        }
    }

    pub fn parse(text: &str) -> Result<Self, ParseError> {
        // Version first, so an old/new schema reports a version error instead of
        // whatever field happens to differ.
        let value: serde_json::Value =
            serde_json::from_str(text).map_err(|error| ParseError::Garbage(error.to_string()))?;
        match value.get("version").and_then(|v| v.as_u64()) {
            Some(version) if version == u64::from(SUPPORTED_VERSION) => {}
            Some(version) => {
                return Err(ParseError::Version(version.min(u64::from(u32::MAX)) as u32));
            }
            None => return Err(ParseError::Garbage("no version field".into())),
        }
        let mut tree: Self = serde_json::from_value(value)
            .map_err(|error| ParseError::Garbage(error.to_string()))?;
        tree.check_docs();
        Ok(tree)
    }

    /// Looks at the disk once per parsed refresh: which doc deliverables can be opened.
    fn check_docs(&mut self) {
        fn node(n: &mut Node) {
            for d in &mut n.deliverables {
                d.check_doc();
            }
            n.children.iter_mut().for_each(node);
        }
        self.workstreams.iter_mut().for_each(node);
        self.unfiled.iter_mut().for_each(Deliverable::check_doc);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../tests/fixtures/tree_v2.json");

    #[test]
    fn fixture_parses_with_done_over_total_at_every_level() {
        let tree = Tree::parse(FIXTURE).expect("fixture");
        assert!(tree.stale);
        assert!(!tree.install_tracking);
        let ws = &tree.workstreams[0];
        assert_eq!(ws.progress.label(), "2/5");
        let task = &ws.children[0];
        assert_eq!(task.progress.label(), "1/3");
        assert_eq!(task.children[0].progress.label(), "0/2");
        assert_eq!(task.deliverables[0].progress.label(), "3/6");
        assert_eq!(tree.workstreams[1].progress.label(), "0/0");
        assert_eq!(tree.workstreams[1].progress.fraction(), 0.0);
        assert_eq!(tree.unfiled[0].number_label(), "99");
    }

    #[test]
    fn link_mismatch_and_owners_survive() {
        let tree = Tree::parse(FIXTURE).expect("fixture");
        let task = &tree.workstreams[0].children[0];
        assert_eq!(
            task.link.as_ref().map(|l| l.r#ref.as_str()),
            Some("CPZED-D2a")
        );
        assert!(task.mismatch);
        assert_eq!(
            task.mismatch_reason.as_deref(),
            Some("task done but PR open")
        );
        assert_eq!(task.owners, ["cpzed-d2a"]);
        assert_eq!(
            tree.workstreams[0].link.as_ref().map(|l| l.kind.as_str()),
            Some("epic")
        );
    }

    #[test]
    fn missing_install_tracking_defaults_to_tracked() {
        let tree = Tree::parse(r#"{"version":2}"#).expect("minimal");
        assert!(tree.install_tracking);
        assert!(!tree.stale);
    }

    #[test]
    fn old_new_or_garbage_json_is_an_error_not_a_panic() {
        assert_eq!(Tree::parse(r#"{"version":1}"#), Err(ParseError::Version(1)));
        assert_eq!(Tree::parse(r#"{"version":3}"#), Err(ParseError::Version(3)));
        assert_eq!(
            Tree::parse(r#"{"version":99999999999}"#),
            Err(ParseError::Version(u32::MAX))
        );
        for bad in [
            "",
            "not json",
            "[]",
            "null",
            "{}",
            r#"{"version":"2"}"#,
            r#"{"version":2,"workstreams":"x"}"#,
            r#"{"version":2,"workstreams":[{"title":"no id"}]}"#,
            "\u{0}\u{1}",
        ] {
            let error = Tree::parse(bad).expect_err(bad);
            assert!(!error.to_string().is_empty());
        }
    }

    #[test]
    fn unknown_states_read_as_unknown() {
        let tree = Tree::parse(
            r#"{"version":2,"workstreams":[{"id":"a","state":"weird","progress":{"done":9,"total":2}}]}"#,
        )
        .expect("parse");
        assert_eq!(tree.workstreams[0].state, NodeState::Other);
        // Over-complete progress never overflows the bar.
        assert_eq!(tree.workstreams[0].progress.fraction(), 1.0);
    }

    #[test]
    fn current_step_is_the_first_unfinished_one() {
        let tree = Tree::parse(FIXTURE).expect("fixture");
        let pr = &tree.workstreams[0].children[0].deliverables[0];
        assert_eq!(
            pr.current_step().map(|s| s.label.as_str()),
            Some("Reviewer")
        );
        let done = &tree.workstreams[0].children[0].deliverables[1];
        assert!(done.current_step().is_none());
    }
}

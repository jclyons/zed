//! CPZed: reader for `~/.claude/jobs/<8hex>/state.json`, the per-session file
//! the claude daemon keeps (same 8-hex id as `claude attach <id>`). Unknown
//! fields are ignored, every known one is optional, so a newer claude never
//! breaks the parse. Reused by the attention poller (needs-input) and later by
//! badge derivation (`template`, `respawnFlags`).

use std::path::Path;

use serde::Deserialize;

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct JobState {
    /// `working` | `done` | `blocked` | ... (free text, kept as is).
    #[serde(default)]
    pub state: Option<String>,
    /// What the session waits for; set only while it truly needs the user.
    #[serde(default)]
    pub needs: Option<String>,
    #[serde(default)]
    pub template: Option<String>,
    /// The claude session UUID (survives a restart of the job; used to
    /// follow a session whose 8-hex id changed).
    #[serde(default, rename = "sessionId")]
    pub session_id: Option<String>,
    #[serde(default, rename = "respawnFlags")]
    pub respawn_flags: Vec<String>,
    /// The session name (`glider-manager`, or `glider-manager (2)` for a copy).
    #[serde(default)]
    pub name: Option<String>,
    /// Set on a job that resumed another session.
    #[serde(default, rename = "resumeSessionId")]
    pub resume_session_id: Option<String>,
    /// ISO-8601 UTC text (fixed width, so it sorts as text).
    #[serde(default, rename = "updatedAt")]
    pub updated_at: Option<String>,
}

impl JobState {
    pub fn parse(json: &str) -> Option<Self> {
        serde_json::from_str(json).ok()
    }

    /// `needs` is a non-blank string.
    pub fn has_needs(&self) -> bool {
        self.needs
            .as_deref()
            .is_some_and(|needs| !needs.trim().is_empty())
    }

    /// The value following `flag` in `respawnFlags` (e.g. `--model`).
    /// Also reads the `--flag=value` form.
    pub fn respawn_flag_value(&self, flag: &str) -> Option<&str> {
        if let Some(value) = self
            .respawn_flags
            .iter()
            .find_map(|f| f.strip_prefix(flag)?.strip_prefix('='))
        {
            return Some(value);
        }
        let index = self.respawn_flags.iter().position(|f| f == flag)?;
        self.respawn_flags.get(index + 1).map(String::as_str)
    }

    /// Reads `<jobs_dir>/<id>/state.json` (blocking: call off the UI thread).
    /// `None`: missing, unreadable, or an `id` that could leave the jobs dir.
    #[allow(clippy::disallowed_methods)] // background thread only, one small file
    pub fn read(jobs_dir: &Path, id: &str) -> Option<Self> {
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return None;
        }
        let text = std::fs::read_to_string(jobs_dir.join(id).join("state.json")).ok()?;
        Self::parse(&text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_known_fields_and_ignores_the_rest() {
        let job = JobState::parse(
            r#"{"state":"blocked","needs":"go","template":"bg","extra":{"a":1},
                "respawnFlags":["--name","x","--model","sonnet","--remote-control"]}"#,
        )
        .unwrap();
        assert_eq!(job.state.as_deref(), Some("blocked"));
        assert!(job.has_needs());
        assert_eq!(job.template.as_deref(), Some("bg"));
        assert_eq!(job.respawn_flag_value("--model"), Some("sonnet"));
        assert_eq!(job.respawn_flag_value("--remote-control"), None);
        let eq =
            JobState::parse(r#"{"respawnFlags":["--model=opus","--remote-control=x"]}"#).unwrap();
        assert_eq!(eq.respawn_flag_value("--model"), Some("opus"));
        assert!(JobState::parse("garbage").is_none());
        assert!(!JobState::parse(r#"{"needs":" "}"#).unwrap().has_needs());
    }

    /// An id that would leave the jobs dir is refused even when the file it
    /// points at exists. Temp dir only.
    #[test]
    fn read_refuses_ids_that_escape_the_jobs_dir() {
        let root = tempfile::tempdir().unwrap();
        let jobs = root.path().join("jobs");
        std::fs::create_dir_all(jobs.join("aaaa0001")).unwrap();
        std::fs::write(
            jobs.join("aaaa0001").join("state.json"),
            r#"{"state":"done"}"#,
        )
        .unwrap();
        // Outside the jobs dir: <root>/x/state.json.
        std::fs::create_dir_all(root.path().join("x")).unwrap();
        std::fs::write(
            root.path().join("x").join("state.json"),
            r#"{"state":"done"}"#,
        )
        .unwrap();
        assert!(JobState::read(&jobs, "aaaa0001").is_some());
        assert!(JobState::read(&jobs, "../x").is_none());
        assert!(JobState::read(&jobs, "a/b").is_none());
        assert!(JobState::read(&jobs, "").is_none());
    }
}

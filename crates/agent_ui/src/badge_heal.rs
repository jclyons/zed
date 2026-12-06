//! CPZed: badges follow a resumed session.
//!
//! A thread's badges come from `~/.claude/jobs/<id>/state.json`, `<id>` being
//! the one in its `claude attach <id>`. After a stop and resume the live
//! session is a NEW job, so the saved id points at a dead job. This finds the
//! successor job (read-only; the thread's stored command is not touched, L2
//! owns reattach) so the badges keep following the live session.
//!
//! Successor order: (L2) a live agents row carrying the dead job's sessionId;
//! else a non-ended job whose `resumeSessionId` is the dead job's `sessionId`;
//! else a non-ended job with the same name (a trailing ` (N)` copy suffix
//! ignored). The newest `updatedAt` wins; a tie for newest means no heal.

use std::path::Path;

use crate::job_state::JobState;

/// A job that will not come back: `stopped`, `failed`, `exited`, `dead`.
/// NOT `done`: that is the normal state of a live, idle session.
pub fn is_ended(job: &JobState) -> bool {
    matches!(
        job.state.as_deref().map(str::to_lowercase).as_deref(),
        Some("stopped" | "failed" | "exited" | "dead")
    )
}

/// A live job whose badges can be trusted: has a state and has not ended.
pub fn is_usable(job: &JobState) -> bool {
    job.state.is_some() && !is_ended(job)
}

/// `glider-manager (2)` -> `glider-manager`.
pub fn base_name(name: &str) -> &str {
    let name = name.trim();
    if let Some(open) = name.rfind(" (") {
        let inner = &name[open + 2..];
        if let Some(digits) = inner.strip_suffix(')') {
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                return name[..open].trim_end();
            }
        }
    }
    name
}

/// The newest of `candidates` by `updatedAt`; `None` when empty or when the
/// newest is not unique.
fn newest(candidates: Vec<(String, JobState)>) -> Option<(String, JobState)> {
    let best = candidates
        .iter()
        .map(|(_, job)| job.updated_at.clone())
        .max()?;
    let mut top = candidates
        .into_iter()
        .filter(|(_, job)| job.updated_at == best);
    let first = top.next()?;
    top.next().is_none().then_some(first)
}

/// Blocking: reads every `jobs_dir/*/state.json` (call off the UI thread).
#[allow(clippy::disallowed_methods)] // background thread only, small files
fn live_jobs(jobs_dir: &Path, except: &str) -> Vec<(String, JobState)> {
    let Ok(entries) = std::fs::read_dir(jobs_dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| {
            let id = entry.ok()?.file_name().to_str()?.to_string();
            if id == except {
                return None;
            }
            let job = JobState::read(jobs_dir, &id)?;
            is_usable(&job).then_some((id, job))
        })
        .collect()
}

/// The successor of the dead job `dead_id` (`dead`: its state.json, when it
/// still exists). `agents_json` feeds the L2 id resolution first.
pub fn resolve_successor(
    jobs_dir: &Path,
    agents_json: Option<&str>,
    dead_id: &str,
    dead: Option<&JobState>,
) -> Option<(String, JobState)> {
    if let Some(moved) = agents_json
        .and_then(|json| crate::terminal_reattach::resolve_moved(json, jobs_dir, dead_id))
    {
        if let Some(job) = JobState::read(jobs_dir, &moved).filter(is_usable) {
            return Some((moved, job));
        }
    }
    let dead = dead?;
    let jobs = live_jobs(jobs_dir, dead_id);
    if let Some(session) = dead.session_id.as_deref() {
        let resumed: Vec<_> = jobs
            .iter()
            .filter(|(_, job)| job.resume_session_id.as_deref() == Some(session))
            .cloned()
            .collect();
        if !resumed.is_empty() {
            return newest(resumed);
        }
    }
    let name = base_name(dead.name.as_deref()?);
    if name.is_empty() {
        return None;
    }
    let same: Vec<_> = jobs
        .into_iter()
        .filter(|(_, job)| job.name.as_deref().is_some_and(|n| base_name(n) == name))
        .collect();
    newest(same)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// All tests use a temp jobs dir, never the real ~/.claude.
    fn job(dir: &Path, id: &str, json: &str) {
        std::fs::create_dir_all(dir.join(id)).unwrap();
        std::fs::write(dir.join(id).join("state.json"), json).unwrap();
    }

    fn dead(dir: &Path) -> JobState {
        job(
            dir,
            "dead0001",
            r#"{"state":"stopped","name":"mgr","sessionId":"S1"}"#,
        );
        JobState::read(dir, "dead0001").unwrap()
    }

    fn pick(dir: &Path, dead: &JobState) -> Option<String> {
        resolve_successor(dir, None, "dead0001", Some(dead)).map(|(id, _)| id)
    }

    #[test]
    fn base_name_strips_only_a_numeric_copy_suffix() {
        assert_eq!(base_name("mgr (2)"), "mgr");
        assert_eq!(base_name("mgr (12)"), "mgr");
        assert_eq!(base_name("mgr (x)"), "mgr (x)");
        assert_eq!(base_name("mgr"), "mgr");
        assert_eq!(base_name("(2)"), "(2)");
    }

    #[test]
    fn resume_session_link_wins_over_name() {
        let root = tempfile::tempdir().unwrap();
        let d = dead(root.path());
        job(
            root.path(),
            "name0001",
            r#"{"state":"working","name":"mgr","updatedAt":"2026-12-06T10:00:00Z"}"#,
        );
        job(
            root.path(),
            "link0001",
            r#"{"state":"working","name":"other","resumeSessionId":"S1","updatedAt":"2026-12-06T09:00:00Z"}"#,
        );
        assert_eq!(pick(root.path(), &d).as_deref(), Some("link0001"));
    }

    #[test]
    fn same_name_and_copy_suffix_heal_newest_wins() {
        let root = tempfile::tempdir().unwrap();
        let d = dead(root.path());
        assert_eq!(pick(root.path(), &d), None);
        job(
            root.path(),
            "copy0002",
            r#"{"state":"working","name":"mgr (2)","updatedAt":"2026-12-06T10:00:00Z"}"#,
        );
        assert_eq!(pick(root.path(), &d).as_deref(), Some("copy0002"));
        job(
            root.path(),
            "same0003",
            r#"{"state":"working","name":"mgr","updatedAt":"2026-12-06T11:00:00Z"}"#,
        );
        assert_eq!(pick(root.path(), &d).as_deref(), Some("same0003"));
        // An ended job never counts, even when newest.
        job(
            root.path(),
            "stop0004",
            r#"{"state":"stopped","name":"mgr","updatedAt":"2026-12-06T12:00:00Z"}"#,
        );
        assert_eq!(pick(root.path(), &d).as_deref(), Some("same0003"));
    }

    /// Real shape: every job has resumeSessionId == its own sessionId, so the
    /// link rule never matches and the same-name rule does the work. An idle
    /// (`done`) successor is a valid candidate.
    #[test]
    fn same_name_heals_with_real_resume_ids_and_a_done_successor() {
        let root = tempfile::tempdir().unwrap();
        job(
            root.path(),
            "dead0001",
            r#"{"state":"stopped","name":"mgr","sessionId":"S1","resumeSessionId":"S1"}"#,
        );
        let d = JobState::read(root.path(), "dead0001").unwrap();
        job(
            root.path(),
            "new00002",
            r#"{"state":"done","name":"mgr (2)","sessionId":"S2","resumeSessionId":"S2","updatedAt":"2026-12-06T10:00:00Z"}"#,
        );
        assert_eq!(pick(root.path(), &d).as_deref(), Some("new00002"));
        assert!(is_usable(&JobState::read(root.path(), "new00002").unwrap()));
        assert!(!is_usable(&d));
    }

    #[test]
    fn a_tie_for_newest_is_no_heal() {
        let root = tempfile::tempdir().unwrap();
        let d = dead(root.path());
        for id in ["tie00001", "tie00002"] {
            job(
                root.path(),
                id,
                r#"{"state":"working","name":"mgr","updatedAt":"2026-12-06T10:00:00Z"}"#,
            );
        }
        assert_eq!(pick(root.path(), &d), None);
    }

    #[test]
    fn missing_dead_job_heals_only_through_l2() {
        let root = tempfile::tempdir().unwrap();
        job(
            root.path(),
            "new00001",
            r#"{"state":"working","name":"mgr"}"#,
        );
        assert!(resolve_successor(root.path(), None, "gone0000", None).is_none());
    }
}

//! CPZed (CPZED-WINDDOWN W1): durable record of a deliberate session stop.
//!
//! `claude stop <id>` leaves no marker (L0 spike: state.json is unchanged and
//! the row just leaves `claude agents --json`), so without this file a
//! stopped session looks Dead to L1 and the L3 supervisor would restart it.
//! `--agent-stop` (W3) writes `~/.claude/cpzed-lifecycle/stopped/<8hex>.json`
//! BEFORE it runs `claude stop`; L1 reads it in `terminal_lifecycle::classify`.
//!
//! A record is void once the session's live row has a `startedAt` newer than
//! its `stopped_at` (a deliberate respawn or an attach-revive afterwards).
//! A missing, unreadable or garbage record is treated as absent, silently.
//! L1 clears a record once it is void (the session is listed again with a
//! newer `startedAt`); otherwise records stay until `clear` (W2/W3 callers).

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

/// Who wrote a record from `--agent-stop`.
pub const BY_AGENT_STOP: &str = "agent-stop";

/// `<home>/.claude/cpzed-lifecycle/stopped`.
pub fn dir(home: &Path) -> PathBuf {
    home.join(".claude").join("cpzed-lifecycle").join("stopped")
}

/// The stopped dir next to a `<home>/.claude/jobs` dir. `None` for any other
/// jobs dir (tests that pass a bare temp dir never read outside it).
pub fn dir_for_jobs(jobs_dir: &Path) -> Option<PathBuf> {
    if jobs_dir.file_name()? != "jobs" {
        return None;
    }
    let claude = jobs_dir.parent()?;
    if claude.file_name()? != ".claude" {
        return None;
    }
    Some(claude.join("cpzed-lifecycle").join("stopped"))
}

/// A record file name is exactly 8 lowercase hex characters (a job id).
pub fn is_record_id(id: &str) -> bool {
    id.len() == 8 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopRecord {
    /// The 8-hex job id (also the file name).
    pub id: String,
    #[serde(rename = "sessionId", default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    /// Milliseconds since the epoch (same unit as the agents row `startedAt`).
    pub stopped_at: u64,
    #[serde(default)]
    pub by: Option<String>,
}

impl StopRecord {
    pub fn new(id: &str, session_id: Option<String>, name: Option<String>, by: &str) -> Self {
        Self {
            id: id.to_string(),
            session_id,
            name,
            stopped_at: now_ms(),
            by: Some(by.to_string()),
        }
    }

    /// Void when the live row started after the stop. No live row: valid.
    pub fn is_void(&self, started_at_ms: Option<u64>) -> bool {
        started_at_ms.is_some_and(|started| started > self.stopped_at)
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

fn path(dir: &Path, id: &str) -> Option<PathBuf> {
    is_record_id(id).then(|| dir.join(format!("{id}.json")))
}

/// Writes `record` atomically (temp file in the same dir, then rename).
pub fn write(dir: &Path, record: &StopRecord) -> Result<PathBuf> {
    let path =
        path(dir, &record.id).with_context(|| format!("not an 8-hex job id: {:?}", record.id))?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let text = serde_json::to_string_pretty(record)?;
    let temp = dir.join(format!(".{}.json.tmp-{}", record.id, std::process::id()));
    std::fs::write(&temp, text).with_context(|| format!("writing {}", temp.display()))?;
    if let Err(error) = std::fs::rename(&temp, &path) {
        std::fs::remove_file(&temp).ok();
        return Err(error).with_context(|| format!("renaming to {}", path.display()));
    }
    Ok(path)
}

/// The record for `id`, or `None` when it is missing, unreadable, garbage or
/// names another id (blocking: call off the UI thread).
pub fn read(dir: &Path, id: &str) -> Option<StopRecord> {
    let text = std::fs::read_to_string(path(dir, id)?).ok()?;
    let record: StopRecord = serde_json::from_str(&text).ok()?;
    (record.id == id).then_some(record)
}

/// Removes the record for `id`; `Ok(false)` when there was none.
pub fn clear(dir: &Path, id: &str) -> Result<bool> {
    let Some(path) = path(dir, id) else {
        return Ok(false);
    };
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("removing {}", path.display())),
    }
}

/// `startedAt` of the row whose `id` is exactly `id`. Never a `sessionId`
/// prefix or a name, so this agrees with the supervisor's record matching: a
/// resumed job whose `sessionId` starts with a stopped id must not void it.
fn row_started_at_ms(agents_json: &str, id: &str) -> Option<u64> {
    let agents: serde_json::Value = serde_json::from_str(agents_json).ok()?;
    let value = agents
        .as_array()?
        .iter()
        .find(|row| row.get("id").and_then(|value| value.as_str()) == Some(id))?
        .get("startedAt")?;
    value
        .as_u64()
        .or_else(|| value.as_f64().map(|ms| ms as u64))
}

/// The record for `id` if it is not void against `agents_json` (the plain
/// `claude agents --json`; `None` = no live row known, so not void).
pub fn valid(dir: &Path, id: &str, agents_json: Option<&str>) -> Option<StopRecord> {
    let record = read(dir, id)?;
    let started = agents_json.and_then(|json| row_started_at_ms(json, id));
    (!record.is_void(started)).then_some(record)
}

/// Clears the record for `id` when the live row in `agents_json` started
/// after it (respawned or attach-revived since the stop). Errors are ignored:
/// the next poll retries. Returns whether a record was removed.
pub fn clear_if_void(dir: &Path, id: &str, agents_json: &str) -> bool {
    let Some(record) = read(dir, id) else {
        return false;
    };
    let started = row_started_at_ms(agents_json, id);
    record.is_void(started) && clear(dir, id).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    //! Temp dirs only: never the real `~/.claude`.
    use super::*;

    #[test]
    fn write_read_clear_round_trip() {
        let home = tempfile::tempdir().unwrap();
        let dir = dir(home.path());
        let record = StopRecord::new(
            "39112c2d",
            Some("sess-1".into()),
            Some("cpzed-l3".into()),
            BY_AGENT_STOP,
        );
        let path = write(&dir, &record).unwrap();
        assert_eq!(path, dir.join("39112c2d.json"));
        assert_eq!(read(&dir, "39112c2d"), Some(record.clone()));
        // Field names on disk follow the design (`sessionId`, `stopped_at`).
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"sessionId\"") && text.contains("\"stopped_at\""));
        // No temp file left behind.
        let names: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(names.len(), 1);
        // Overwrite is atomic and replaces.
        let later = StopRecord {
            stopped_at: record.stopped_at + 1,
            ..record
        };
        write(&dir, &later).unwrap();
        assert_eq!(read(&dir, "39112c2d"), Some(later));
        assert!(clear(&dir, "39112c2d").unwrap());
        assert!(!clear(&dir, "39112c2d").unwrap());
        assert_eq!(read(&dir, "39112c2d"), None);
    }

    #[test]
    fn garbage_or_foreign_records_are_absent() {
        let home = tempfile::tempdir().unwrap();
        let dir = dir(home.path());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("aaaa1111.json"), "{{garbage").unwrap();
        assert_eq!(read(&dir, "aaaa1111"), None);
        std::fs::write(dir.join("aaaa1111.json"), r#"{"id":"aaaa1111"}"#).unwrap();
        assert_eq!(read(&dir, "aaaa1111"), None, "no stopped_at");
        std::fs::write(
            dir.join("aaaa1111.json"),
            r#"{"id":"bbbb2222","stopped_at":5}"#,
        )
        .unwrap();
        assert_eq!(read(&dir, "aaaa1111"), None, "names another id");
        // Ids that are not 8 lowercase hex never touch the filesystem.
        assert_eq!(read(&dir, "../etc"), None);
        assert_eq!(read(&dir, "AAAA1111"), None);
        assert!(write(&dir, &StopRecord::new("nope", None, None, "x")).is_err());
        assert!(!clear(&dir, "../x").unwrap());
        // Missing dir: absent.
        assert_eq!(read(&home.path().join("none"), "aaaa1111"), None);
    }

    #[test]
    fn void_when_the_live_row_started_later() {
        let home = tempfile::tempdir().unwrap();
        let dir = dir(home.path());
        let record = StopRecord {
            id: "aaaa1111".into(),
            session_id: None,
            name: None,
            stopped_at: 1_000,
            by: Some(BY_AGENT_STOP.into()),
        };
        write(&dir, &record).unwrap();
        assert!(!record.is_void(None));
        assert!(!record.is_void(Some(1_000)));
        assert!(record.is_void(Some(1_001)));
        let older =
            r#"[{"id":"aaaa1111","sessionId":"s","name":"x","state":"done","startedAt":500}]"#;
        let newer =
            r#"[{"id":"aaaa1111","sessionId":"s","name":"x","state":"done","startedAt":2000}]"#;
        assert!(valid(&dir, "aaaa1111", Some("[]")).is_some());
        assert!(valid(&dir, "aaaa1111", None).is_some());
        assert!(valid(&dir, "aaaa1111", Some(older)).is_some());
        assert!(valid(&dir, "aaaa1111", Some(newer)).is_none());
        // Only a void record is cleared.
        assert!(!clear_if_void(&dir, "aaaa1111", older));
        assert!(!clear_if_void(&dir, "aaaa1111", "[]"));
        assert!(read(&dir, "aaaa1111").is_some());
        assert!(clear_if_void(&dir, "aaaa1111", newer));
        assert_eq!(read(&dir, "aaaa1111"), None);
    }

    /// Same matching as the Python supervisor: only the row's exact `id`.
    #[test]
    fn another_rows_session_id_or_name_does_not_void_a_record() {
        let home = tempfile::tempdir().unwrap();
        let dir = dir(home.path());
        let record = StopRecord {
            id: "aaaa1111".into(),
            session_id: None,
            name: None,
            stopped_at: 1_000,
            by: None,
        };
        write(&dir, &record).unwrap();
        for other in [
            r#"[{"id":"bbbb2222","sessionId":"aaaa1111-0000","name":"x","startedAt":2000}]"#,
            r#"[{"id":"bbbb2222","sessionId":"s","name":"aaaa1111","startedAt":2000}]"#,
        ] {
            assert!(valid(&dir, "aaaa1111", Some(other)).is_some(), "{other}");
            assert!(!clear_if_void(&dir, "aaaa1111", other), "{other}");
        }
    }

    #[test]
    fn stopped_dir_only_next_to_a_real_jobs_dir() {
        let home = Path::new("/h");
        assert_eq!(
            dir_for_jobs(&home.join(".claude").join("jobs")),
            Some(dir(home))
        );
        assert_eq!(dir_for_jobs(Path::new("/tmp/xyz")), None);
        assert_eq!(dir_for_jobs(Path::new("/tmp/jobs")), None);
    }
}

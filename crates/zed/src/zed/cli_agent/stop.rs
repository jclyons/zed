//! `zed --agent-stop <session-8hex | thread-id>` (CPZED-WINDDOWN W3): stop a
//! background claude session and close its terminal thread(s) in one call.
//!
//! Design: `designs/agent-winddown.md` §4.2 (fork-private). The order matters:
//! the stop record is written BEFORE `claude stop`, so L1 and the supervisor
//! never see an unexplained disappearance, and threads are closed only after
//! the session is confirmed gone from `claude agents --json`.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use agent_ui::job_state::JobState;
use agent_ui::stop_record::{self, StopRecord};
use agent_ui::terminal_restore::{agents_json_with_env, attach_command};
use agent_ui::terminal_restore_store::TerminalRestoreStore;
use cli::{CliResponse, CliResponseSink};
use gpui::{App, AppContext as _, AsyncApp};
use project::DisableAiSettings;
use serde_json::{Value, json};
use settings::Settings as _;
use util::ResultExt as _;

use super::{
    EXIT_NO_MATCH, EXIT_UNSUPPORTED, Failure, KnownTerminal, SPAWN_LOCK, Timeouts, close_known,
    is_agent_panel_thread, known_terminals, parse_terminal_id, refuse_non_terminal,
    wait_for_terminal_store,
};

/// The session runs on another machine.
const EXIT_REMOTE: i32 = 8;
/// Liveness cannot be told (`claude agents --json` failed, listed nothing or
/// was not understood, or the session moved); nothing was done.
pub(super) const EXIT_LIVENESS_UNKNOWN: i32 = 9;
/// `claude stop` failed or the session is still listed; nothing was closed.
const EXIT_STOP_FAILED: i32 = 10;

const VERIFY_INTERVAL: Duration = Duration::from_millis(200);

/// Serializes stops, so a second call for the same session cannot remove the
/// record the first one is relying on.
pub(super) static STOP_LOCK: smol::lock::Mutex<()> = smol::lock::Mutex::new(());

/// How `claude` is run and where its files live. Tests substitute a fake
/// `claude` on a temp PATH and a temp home.
#[derive(Clone)]
pub struct StopEnv {
    /// A login shell in the app, whose minimal GUI PATH would miss `claude`.
    pub shell: String,
    pub login: bool,
    pub vars: Vec<(String, String)>,
    pub home: PathBuf,
    /// Limit for one `claude agents --json`.
    pub agents_timeout: Duration,
    /// Host uptime; `None` asks the system (`--agent-close-stale`).
    pub uptime: Option<Duration>,
}

impl Default for StopEnv {
    fn default() -> Self {
        Self {
            shell: std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into()),
            login: true,
            vars: Vec::new(),
            home: paths::home_dir().clone(),
            agents_timeout: Duration::from_secs(5),
            uptime: None,
        }
    }
}

struct ClaudeOutput {
    success: bool,
    stderr: String,
}

impl StopEnv {
    /// Runs `claude <args>`; `args` is shell text, so callers pass only
    /// literals and validated ids. Real time (not the executor's clock): call
    /// off the foreground thread.
    #[allow(clippy::disallowed_methods)]
    async fn claude(&self, args: &str, timeout: Duration) -> Result<ClaudeOutput, String> {
        let mut command = util::command::new_command(&self.shell);
        if self.login {
            command.arg("-l");
        }
        // `exec` so that killing the shell on timeout kills claude itself.
        command
            .arg("-c")
            .arg(format!("exec claude {args}"))
            .kill_on_drop(true);
        for (key, value) in &self.vars {
            command.env(key, value);
        }
        let run = async {
            let output = command.output().await.map_err(|error| error.to_string())?;
            Ok(ClaudeOutput {
                success: output.status.success(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            })
        };
        smol::future::or(run, async {
            smol::Timer::after(timeout).await;
            Err(format!("`claude {args}` timed out after {timeout:?}"))
        })
        .await
    }

    /// `claude agents --json` and its rows (possibly none), or `None` when it
    /// cannot be told. Blocking: call off the foreground thread.
    fn agents(&self) -> Option<(String, Vec<Value>)> {
        let json = agents_json_with_env(&self.shell, self.login, &self.vars, self.agents_timeout)?;
        let rows = serde_json::from_str::<Value>(&json)
            .ok()?
            .as_array()
            .filter(|rows| rows.iter().all(Value::is_object))?
            .clone();
        Some((json, rows))
    }

    /// [`Self::agents`] with at least one row. An empty list is what a
    /// restarting daemon or a fresh boot shows, so it says nothing about any
    /// session.
    pub(super) fn known_agents(&self) -> Result<(String, Vec<Value>), Failure> {
        self.agents()
            .filter(|(_, rows)| !rows.is_empty())
            .ok_or_else(|| {
                Failure::new(
                    EXIT_LIVENESS_UNKNOWN,
                    "`claude agents --json` failed, listed no session or was not understood; \
                     nothing done",
                )
            })
    }

    /// `claude stop <id>`, then waits for the row to leave the list.
    async fn stop_and_verify(
        &self,
        id: &str,
        stop_timeout: Duration,
        verify: Duration,
    ) -> Result<(), StopError> {
        let output = self
            .claude(&format!("stop {id}"), stop_timeout)
            .await
            .map_err(StopError::Failed)?;
        if !output.success {
            return Err(StopError::Failed(if output.stderr.is_empty() {
                format!("`claude stop {id}` failed")
            } else {
                output.stderr
            }));
        }
        let deadline = Instant::now() + verify;
        loop {
            // At least one full-length look, even with `verify_s: 0`. An empty
            // list counts here: `claude stop` has just reported success.
            let rows = self.agents().map(|(_, rows)| rows);
            if rows
                .as_ref()
                .is_some_and(|rows| find_row(rows, id).is_none())
            {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(match rows {
                    Some(_) => StopError::Failed(format!(
                        "session {id} is still listed after `claude stop`"
                    )),
                    None => StopError::Unconfirmed(format!(
                        "could not confirm that session {id} stopped"
                    )),
                });
            }
            #[allow(clippy::disallowed_methods)]
            smol::Timer::after(VERIFY_INTERVAL).await;
        }
    }
}

enum StopError {
    /// The session was not stopped: the record is removed.
    Failed(String),
    /// `claude stop` succeeded but the list could not be read afterwards: the
    /// session is probably gone, so the record stays and nothing restarts it.
    Unconfirmed(String),
}

/// The id of another listed job that carries the session of the job `id`: the
/// session moved (same `sessionId`, new id) and may still be running. Blocking.
pub(super) fn moved_to(rows: &[Value], jobs: &Path, id: &str) -> Option<String> {
    if !stop_record::is_record_id(id) || find_row(rows, id).is_some() {
        return None;
    }
    let session_id = JobState::read(jobs, id).and_then(|job| job.session_id);
    rows.iter().find_map(|row| {
        let listed = row.get("sessionId").and_then(Value::as_str)?;
        // A job id is the head of the sessionId it started with, which covers
        // a job dir that is already gone.
        let same = session_id.as_deref() == Some(listed) || listed.starts_with(id);
        let other = row.get("id").and_then(Value::as_str)?;
        same.then(|| other.to_string())
    })
}

/// The row whose `id` is exactly `id` (never a sessionId prefix or a name,
/// which could name a different job).
fn find_row<'a>(rows: &'a [Value], id: &str) -> Option<&'a Value> {
    rows.iter()
        .find(|row| row.get("id").and_then(Value::as_str) == Some(id))
}

/// The host argument of an `ssh ...` command line.
fn ssh_host(command: &str) -> Option<&str> {
    // ssh options that take a separate value.
    const WITH_VALUE: &str = "BbcDEeFIiJLlmOoPpQRSWw";
    let mut words = command.split_whitespace().skip(1);
    while let Some(word) = words.next() {
        match word.strip_prefix('-') {
            None => return Some(word.trim_matches(|c| c == '"' || c == '\'')),
            Some(flags) => {
                // `-p 22` takes the next word; `-p22` carries its own value.
                if flags.len() == 1 && WITH_VALUE.contains(flags) {
                    words.next();
                }
            }
        }
    }
    None
}

fn remote_failure(command: &str, id: &str) -> Failure {
    let host = ssh_host(command).unwrap_or("<host>");
    Failure::new(
        EXIT_REMOTE,
        format!(
            "session {id} runs on another machine; nothing done. Run it there: \
             ssh {host} zed --agent-stop {id}"
        ),
    )
}

/// A terminal thread and the `claude attach` command saved for it.
fn attach_threads(cx: &mut App) -> Vec<(KnownTerminal, String, bool, String)> {
    let restore = TerminalRestoreStore::init(cx);
    known_terminals(cx)
        .into_iter()
        .filter_map(|known| {
            let command = restore
                .read(cx)
                .state(&known.id.to_key_string())
                .init_command?;
            let (target, remote) = attach_command(&command)?;
            Some((known, target, remote, command))
        })
        .collect()
}

/// The session id `--agent-stop <target>` means.
fn resolve_target(target: &str, cx: &mut App) -> Result<String, Failure> {
    if stop_record::is_record_id(target) {
        return Ok(target.to_string());
    }
    let unknown = || {
        Failure::new(
            EXIT_NO_MATCH,
            format!("{target:?} is not an 8-hex session id or a terminal thread id"),
        )
    };
    let wanted = parse_terminal_id(target).map_err(|_| unknown())?;
    let Some((_, session, remote, command)) = attach_threads(cx)
        .into_iter()
        .find(|(known, ..)| known.id == wanted)
    else {
        if known_terminals(cx).iter().any(|known| known.id == wanted) {
            return Err(Failure::new(
                EXIT_NO_MATCH,
                format!("thread {target} does not run `claude attach`"),
            ));
        }
        if is_agent_panel_thread(target, cx) {
            return Err(refuse_non_terminal(target));
        }
        return Err(unknown());
    };
    // The id goes into a shell command and names the record file.
    if !stop_record::is_record_id(&session) {
        return Err(Failure::new(
            EXIT_NO_MATCH,
            format!("thread {target} attaches to {session:?}, not an 8-hex session id"),
        ));
    }
    if remote {
        return Err(remote_failure(&command, &session));
    }
    Ok(session)
}

/// A successful reply, or a failure that still carries its JSON.
pub(super) struct Reply {
    pub(super) json: String,
    pub(super) failure: Option<Failure>,
}

pub(super) fn send_reply(outcome: Result<Reply, Failure>, responses: &dyn CliResponseSink) {
    let (stdout, failure) = match outcome {
        Ok(reply) => (Some(reply.json), reply.failure),
        Err(failure) => (None, Some(failure)),
    };
    if let Some(message) = stdout {
        responses.send(CliResponse::Stdout { message }).log_err();
    }
    let status = failure.map_or(0, |failure| {
        responses
            .send(CliResponse::Stderr {
                message: failure.message,
            })
            .log_err();
        failure.status
    });
    responses.send(CliResponse::Exit { status }).log_err();
}

pub async fn handle_stop_agent_session(
    target: String,
    dry_run: bool,
    responses: &dyn CliResponseSink,
    cx: &mut AsyncApp,
) {
    handle_stop_agent_session_with_env(
        target,
        dry_run,
        StopEnv::default(),
        Timeouts::default(),
        responses,
        cx,
    )
    .await
}

pub async fn handle_stop_agent_session_with_env(
    target: String,
    dry_run: bool,
    env: StopEnv,
    timeouts: Timeouts,
    responses: &dyn CliResponseSink,
    cx: &mut AsyncApp,
) {
    let outcome = stop_agent_session(target, dry_run, env, timeouts, cx).await;
    send_reply(outcome, responses);
}

async fn stop_agent_session(
    target: String,
    dry_run: bool,
    env: StopEnv,
    timeouts: Timeouts,
    cx: &mut AsyncApp,
) -> Result<Reply, Failure> {
    if cx.update(|cx| DisableAiSettings::get_global(cx).disable_ai) {
        return Err(Failure::new(
            EXIT_UNSUPPORTED,
            "AI features are disabled (disable_ai); there are no agent terminals",
        ));
    }
    // Loaded before anything is stopped: an unloaded store must not read as
    // "no threads to close".
    let store = wait_for_terminal_store(timeouts, cx).await?;
    let id = cx.update(|cx| resolve_target(&target, cx))?;
    let settings = agent_ui::lifecycle_config::refresh(cx).await;
    let _stopping = STOP_LOCK.lock().await;

    let jobs = env.home.join(".claude").join("jobs");
    let (rows, job, moved) = {
        let (env, jobs, id) = (env.clone(), jobs.clone(), id.clone());
        cx.background_spawn(async move {
            let (_, rows) = env.known_agents()?;
            let job = JobState::read(&jobs, &id);
            let moved = moved_to(&rows, &jobs, &id);
            Ok::<_, Failure>((rows, job, moved))
        })
        .await?
    };
    if let Some(moved) = moved {
        return Err(Failure::new(
            EXIT_LIVENESS_UNKNOWN,
            format!(
                "the session of {id} is listed as {moved} and may still be running; nothing \
                 done. Stop that one: zed --agent-stop {moved}"
            ),
        ));
    }
    let row = find_row(&rows, &id);

    let records = stop_record::dir(&env.home);
    // A session this machine knows nothing about (not listed, no job, never
    // stopped here), attached only over ssh.
    if row.is_none() && !jobs.join(&id).exists() && stop_record::read(&records, &id).is_none() {
        let threads = cx.update(|cx| attach_threads(cx));
        let mut matching = threads.iter().filter(|(_, session, ..)| *session == id);
        if let Some((_, _, true, command)) = matching.clone().next()
            && matching.all(|(_, _, remote, _)| *remote)
        {
            return Err(remote_failure(command, &id));
        }
    }

    let text = |value: Option<&Value>| value.and_then(Value::as_str).map(str::to_string);
    let name = text(row.and_then(|row| row.get("name")))
        .or_else(|| job.as_ref().and_then(|job| job.name.clone()));
    let session_id = text(row.and_then(|row| row.get("sessionId")))
        .or_else(|| job.as_ref().and_then(|job| job.session_id.clone()));
    let live = row.is_some();

    if dry_run {
        let threads: Vec<Value> = cx
            .update(|cx| attach_threads(cx))
            .into_iter()
            .filter(|(_, session, remote, _)| !remote && *session == id)
            .map(|(known, ..)| thread_json(&known, false))
            .collect();
        let result = if live { "would_stop" } else { "already_gone" };
        let session = json!({ "id": id, "name": name, "result": result, "record": null });
        return Ok(Reply {
            json: reply_json(&target, true, session, threads),
            failure: None,
        });
    }

    // The record goes first (and is written for a session that is already
    // gone too), so nothing restarts it. A still-valid earlier record is kept.
    let record_path = records.join(format!("{id}.json"));
    if live || stop_record::valid(&records, &id, None).is_none() {
        let record = StopRecord::new(&id, session_id, name.clone(), stop_record::BY_AGENT_STOP);
        stop_record::write(&records, &record)
            .map_err(|error| Failure::internal(format!("writing the stop record: {error:#}")))?;
    }

    if live {
        let stopped = {
            let (env, id) = (env.clone(), id.clone());
            let (timeout, verify) = (settings.stop_timeout, settings.stop_verify);
            cx.background_spawn(async move { env.stop_and_verify(&id, timeout, verify).await })
                .await
        };
        if let Err(error) = stopped {
            let (result, stderr, record) = match error {
                StopError::Failed(stderr) => {
                    stop_record::clear(&records, &id).log_err();
                    ("stop_failed", stderr, None)
                }
                StopError::Unconfirmed(stderr) => ("stop_unconfirmed", stderr, Some(record_path)),
            };
            let session = json!({
                "id": id, "name": name, "result": result, "stderr": stderr, "record": record,
            });
            return Ok(Reply {
                json: reply_json(&target, false, session, Vec::new()),
                failure: Some(Failure::new(
                    EXIT_STOP_FAILED,
                    format!("stopping {id} failed; no thread was closed: {stderr}"),
                )),
            });
        }
    }

    let _guard = SPAWN_LOCK.lock().await;
    let mut threads = Vec::new();
    let mut errors = Vec::new();
    for (known, session, remote, _) in cx.update(|cx| attach_threads(cx)) {
        if remote || session != id {
            continue;
        }
        let closed = close_known(&known, &store, cx);
        threads.push(thread_json(&known, closed.is_ok()));
        if let Err(failure) = closed {
            errors.push(failure.message);
        }
    }
    let result = if live { "stopped" } else { "already_gone" };
    let session = json!({ "id": id, "name": name, "result": result, "record": record_path });
    Ok(Reply {
        json: reply_json(&target, false, session, threads),
        failure: (!errors.is_empty()).then(|| Failure::internal(errors.join("; "))),
    })
}

fn thread_json(known: &KnownTerminal, closed: bool) -> Value {
    json!({ "id": known.id.to_string(), "title": known.title, "closed": closed })
}

fn reply_json(target: &str, dry_run: bool, session: Value, threads: Vec<Value>) -> String {
    json!({
        "target": target,
        "dry_run": dry_run,
        "session": session,
        "threads": threads,
        // The MBP twin is closed by its own CPZed (or the L10 mirror later).
        "mirror": "not_synced",
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_host_skips_options_and_their_values() {
        let remote = r#"'zsh -lc "claude attach abc"'"#;
        for (options, host) in [
            ("-t mbp", "mbp"),
            ("-p 22 -o BatchMode=yes me@mbp", "me@mbp"),
            ("-p22 -tt mbp", "mbp"),
            (
                "-i /k -J jump Jonathans-MacBook-Pro.local",
                "Jonathans-MacBook-Pro.local",
            ),
        ] {
            assert_eq!(ssh_host(&format!("ssh {options} {remote}")), Some(host));
        }
        assert_eq!(ssh_host("ssh -t"), None);
    }

    #[test]
    fn rows_match_by_exact_id_only() {
        let rows = vec![json!({"id": "bbbb2222", "sessionId": "aaaa1111-0", "name": "aaaa1111"})];
        assert!(find_row(&rows, "aaaa1111").is_none());
        assert!(find_row(&rows, "bbbb2222").is_some());
    }
}

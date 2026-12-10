//! `zed --agent-close-stale` (CPZED-WINDDOWN W4): close every terminal thread
//! whose `claude attach` session is gone or stopped. It stops nothing.
//!
//! Design: `designs/agent-winddown.md` §4.3 (fork-private). It acts by default,
//! so the guards are what prevent a mass close: nothing happens soon after
//! boot or without a non-empty `claude agents --json`, a thread must have been
//! marked stale by the poller for a while, and a keep-listed session without a
//! stop record is left for the supervisor to bring back.

use std::path::Path;
use std::time::Duration;

use agent_ui::job_state::JobState;
use agent_ui::stop_record;
use agent_ui::terminal_attention::{TerminalAttention, find_session};
use agent_ui::terminal_lifecycle::{Class, classify, strip_marker};
use agent_ui::terminal_restore::attach_command;
use agent_ui::terminal_restore_store::TerminalRestoreStore;
use cli::CliResponseSink;
use cpzed_hierarchy::{Hierarchy, HierarchyStore, RowKey};
use gpui::{App, AppContext as _, AsyncApp};
use project::DisableAiSettings;
use serde_json::{Value, json};
use settings::Settings as _;

use super::stop::{EXIT_LIVENESS_UNKNOWN, Reply, STOP_LOCK, StopEnv, moved_to, send_reply};
use super::{
    EXIT_NO_MATCH, EXIT_UNSUPPORTED, Failure, KnownTerminal, SPAWN_LOCK, Timeouts, close_known,
    find_terminal, is_agent_panel_thread, known_terminals, wait_for_terminal_store,
};

/// A thread that passed the filters.
struct Candidate {
    known: KnownTerminal,
    /// The attach target and whether it runs on another machine.
    attach: Option<(String, bool)>,
}

/// What the files and the agents list say about one candidate.
enum Verdict {
    Skip(&'static str),
    Gone { class: Class, keep_listed: bool },
}

pub async fn handle_close_stale_agent_threads(
    parent: Option<String>,
    title_prefix: Option<String>,
    dry_run: bool,
    responses: &dyn CliResponseSink,
    cx: &mut AsyncApp,
) {
    handle_close_stale_agent_threads_with_env(
        parent,
        title_prefix,
        dry_run,
        StopEnv::default(),
        Timeouts::default(),
        responses,
        cx,
    )
    .await
}

pub async fn handle_close_stale_agent_threads_with_env(
    parent: Option<String>,
    title_prefix: Option<String>,
    dry_run: bool,
    env: StopEnv,
    timeouts: Timeouts,
    responses: &dyn CliResponseSink,
    cx: &mut AsyncApp,
) {
    let outcome = close_stale(parent, title_prefix, dry_run, env, timeouts, cx).await;
    send_reply(outcome, responses);
}

async fn close_stale(
    parent: Option<String>,
    title_prefix: Option<String>,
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
    // Most likely an unset variable in a script: it would match everything.
    if title_prefix.as_deref() == Some("") {
        return Err(Failure::internal("--title-prefix must not be empty"));
    }
    let store = wait_for_terminal_store(timeouts, cx).await?;
    if let Some(parent) = &parent
        && find_terminal(Some(&store), parent, timeouts, cx)
            .await?
            .is_none()
        && !cx.update(|cx| is_agent_panel_thread(parent, cx))
    {
        return Err(Failure::new(
            EXIT_NO_MATCH,
            format!("unknown parent thread id: {parent}"),
        ));
    }
    let settings = agent_ui::lifecycle_config::refresh(cx).await;
    let _stopping = STOP_LOCK.lock().await;

    let uptime = env
        .uptime
        .unwrap_or_else(|| Duration::from_secs(sysinfo::System::uptime()));
    if uptime < settings.close_stale_boot_grace {
        return Err(Failure::new(
            EXIT_LIVENESS_UNKNOWN,
            format!(
                "boot_grace: this machine has been up {} s, less than {} s; nothing done",
                uptime.as_secs(),
                settings.close_stale_boot_grace.as_secs()
            ),
        ));
    }
    let (agents_json, rows) = {
        let env = env.clone();
        cx.background_spawn(async move { env.known_agents() })
            .await?
    };

    let _guard = SPAWN_LOCK.lock().await;
    let candidates = cx.update(|cx| candidates(parent.as_deref(), title_prefix.as_deref(), cx));
    let skip_keep_list = settings.close_stale_skip_keep_list;
    let agents_rows = rows.len();
    let judged = cx
        .background_spawn(async move {
            let keep = if skip_keep_list {
                read_keep_list(&env.home)?
            } else {
                Vec::new()
            };
            let judged: Vec<(Candidate, Verdict)> = candidates
                .into_iter()
                .map(|candidate| {
                    let verdict = judge(&candidate, &agents_json, &rows, &env.home, &keep);
                    (candidate, verdict)
                })
                .collect();
            Ok::<_, Failure>(judged)
        })
        .await?;

    let mut closed = Vec::new();
    let mut skipped = Vec::new();
    let mut errors = Vec::new();
    for (candidate, verdict) in judged {
        let known = &candidate.known;
        let session = candidate.attach.as_ref().map(|(target, _)| target.as_str());
        let mut skip = |reason: &str| {
            skipped.push(json!({
                "id": known.id.to_string(),
                "title": known.title,
                "session": session,
                "reason": reason,
            }));
        };
        let (class, keep_listed) = match verdict {
            Verdict::Skip(reason) => {
                skip(reason);
                continue;
            }
            Verdict::Gone { class, keep_listed } => (class, keep_listed),
        };
        // Read at the last moment: the poller may have just cleared the mark.
        let Some(stale_for) = cx
            .update(|cx| marked_for(&known.id.to_key_string(), cx))
            .filter(|marked| *marked >= settings.close_stale_min_stale)
        else {
            skip("too_recent");
            continue;
        };
        if keep_listed {
            skip("keep_list");
            continue;
        }
        if !dry_run && let Err(failure) = close_known(known, &store, cx) {
            skip("close_failed");
            errors.push(failure.message);
            continue;
        }
        closed.push(json!({
            "id": known.id.to_string(),
            "title": known.title,
            "session": session,
            "class": if class == Class::Stopped { "stopped" } else { "dead" },
            "stale_for_s": stale_for.as_secs(),
        }));
    }

    let mut reply = json!({
        "dry_run": dry_run,
        "agents_rows": agents_rows,
        "closed": [],
        "skipped": skipped,
    });
    // A dry run never puts anything under `closed`.
    reply[if dry_run { "would_close" } else { "closed" }] = Value::Array(closed);
    Ok(Reply {
        json: reply.to_string(),
        failure: (!errors.is_empty()).then(|| Failure::internal(errors.join("; "))),
    })
}

/// The terminal threads that pass `--parent` and `--title-prefix`.
fn candidates(parent: Option<&str>, title_prefix: Option<&str>, cx: &mut App) -> Vec<Candidate> {
    let restore = TerminalRestoreStore::init(cx);
    let hierarchy = parent.map(|_| HierarchyStore::init(cx));
    known_terminals(cx)
        .into_iter()
        .filter(|known| {
            title_prefix.is_none_or(|prefix| strip_marker(&known.title).starts_with(prefix))
        })
        .filter(|known| match (parent, &hierarchy) {
            (Some(parent), Some(hierarchy)) => is_under(
                hierarchy.read(cx).hierarchy(),
                &known.id.to_string(),
                parent,
            ),
            _ => true,
        })
        .map(|known| {
            let attach = restore
                .read(cx)
                .state(&known.id.to_key_string())
                .init_command
                .as_deref()
                .and_then(attach_command);
            Candidate { known, attach }
        })
        .collect()
}

/// Whether the terminal thread `id` is below `parent` (never `parent` itself).
fn is_under(hierarchy: &Hierarchy, id: &str, parent: &str) -> bool {
    let start = RowKey::Terminal(id.to_string());
    let mut seen = std::collections::BTreeSet::new();
    let mut cursor = &start;
    while let Some(above) = hierarchy.parents.get(cursor) {
        if !seen.insert(above) {
            return false;
        }
        let (RowKey::Terminal(above_id) | RowKey::Thread(above_id)) = above;
        if above_id == parent {
            return id != parent;
        }
        cursor = above;
    }
    false
}

/// How long the poller has had `thread` marked stale or stopped.
fn marked_for(thread: &str, cx: &App) -> Option<Duration> {
    if !TerminalRestoreStore::try_global(cx)?
        .read(cx)
        .state(thread)
        .stale
    {
        return None;
    }
    TerminalAttention::try_global(cx)?
        .read(cx)
        .lifecycle()
        .marked_for(thread, cx.background_executor().now())
}

struct KeepEntry {
    id: Option<String>,
    name: Option<String>,
    session_id: Option<String>,
}

/// The supervisor's `keep.json`; missing means empty. One that cannot be read
/// refuses the whole call, since nobody can be told apart from a kept session.
#[allow(clippy::disallowed_methods)] // background thread only, one small file
fn read_keep_list(home: &Path) -> Result<Vec<KeepEntry>, Failure> {
    let path = home
        .join(".claude")
        .join("cpzed-lifecycle")
        .join("keep.json");
    let unreadable = || {
        Failure::new(
            EXIT_LIVENESS_UNKNOWN,
            format!("keep_list_unreadable: {}; nothing done", path.display()),
        )
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(unreadable()),
    };
    let entries: Vec<Value> = serde_json::from_str(&text).map_err(|_| unreadable())?;
    let field = |entry: &Value, key: &str| entry.get(key)?.as_str().map(str::to_string);
    Ok(entries
        .iter()
        .map(|entry| KeepEntry {
            id: field(entry, "id"),
            name: field(entry, "name"),
            session_id: field(entry, "sessionId"),
        })
        .collect())
}

/// Everything about a candidate except how long it has been marked. Blocking.
fn judge(
    candidate: &Candidate,
    agents_json: &str,
    rows: &[Value],
    home: &Path,
    keep: &[KeepEntry],
) -> Verdict {
    let Some((target, remote)) = &candidate.attach else {
        return Verdict::Skip("not_attach");
    };
    if *remote {
        return Verdict::Skip("remote");
    }
    let jobs = home.join(".claude").join("jobs");
    match find_session(agents_json, target) {
        None => return Verdict::Skip("unknown"),
        Some(Some(_)) => return Verdict::Skip("live"),
        Some(None) => {}
    }
    if moved_to(rows, &jobs, target).is_some() {
        return Verdict::Skip("live");
    }
    let class = classify(Some(agents_json), Some(&jobs), target);
    match class {
        Class::Live => return Verdict::Skip("live"),
        Class::Unknown => return Verdict::Skip("unknown"),
        Class::Dead | Class::Stopped => {}
    }
    Verdict::Gone {
        class,
        keep_listed: is_kept(target, agents_json, home, keep),
    }
}

/// On the keep-list with no valid stop record.
fn is_kept(target: &str, agents_json: &str, home: &Path, keep: &[KeepEntry]) -> bool {
    let session_id = stop_record::is_record_id(target)
        .then(|| JobState::read(&home.join(".claude").join("jobs"), target))
        .flatten()
        .and_then(|job| job.session_id);
    let records = stop_record::dir(home);
    let stopped = |id: &str| stop_record::valid(&records, id, Some(agents_json)).is_some();
    keep.iter()
        .filter(|entry| {
            let target = Some(target);
            entry.id.as_deref() == target
                || entry.name.as_deref() == target
                || entry.session_id.as_deref() == target
                || entry.session_id.as_deref().is_some_and(|kept| {
                    session_id.as_deref() == Some(kept)
                        || target.is_some_and(|target| {
                            stop_record::is_record_id(target) && kept.starts_with(target)
                        })
                })
        })
        .any(|entry| !stopped(target) && !entry.id.as_deref().is_some_and(stopped))
}

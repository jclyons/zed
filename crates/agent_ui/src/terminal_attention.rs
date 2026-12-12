//! CPZed: which `claude attach` terminal threads are waiting for the user.
//!
//! `claude agents --json` reports a `state` per background session
//! (`working` | `done` | `blocked`). A thread whose saved command is
//! `claude attach <id>` is mapped to its session through that id. Polling is
//! slow (5 s), only while at least one such thread exists, one subprocess at
//! a time, killed after 3 s, always on a background thread, and quiet on any
//! failure (the badge just disappears).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::time::{Duration, Instant};

use gpui::{App, AppContext as _, Context, Entity, Global};

use crate::agent_panel::{AgentPanel, ForegroundProbe};
use crate::job_state::JobState;
use crate::terminal_restore::{
    agents_json_fetcher_with_timeout, attach_command, attach_target_in_words,
};
use crate::terminal_restore_store::TerminalRestoreStore;
use crate::terminal_thread_metadata_store::TerminalThreadMetadataStore;

pub const POLL_INTERVAL: Duration = Duration::from_secs(5);
pub const POLL_TIMEOUT: Duration = Duration::from_secs(3);
/// Consecutive failed polls (CLI error, timeout, garbage) before the last
/// known state is dropped: a transient failure keeps the badges, a dead CLI
/// does not leave a red badge up forever.
pub const MAX_FAILURES: u8 = 3;
/// A poll "in flight" for longer than this is presumed lost (its task was
/// dropped) and no longer blocks the next one.
const IN_FLIGHT_STALE: Duration = Duration::from_secs(15);

/// A session's state as `claude agents --json` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    Working,
    Done,
    /// Waiting for the user's input (permission prompt, question).
    Blocked,
    /// Any other / missing value: shown as nothing.
    Other,
}

impl SessionState {
    fn parse(value: Option<&str>) -> Self {
        match value {
            Some("working") => Self::Working,
            Some("done") => Self::Done,
            Some("blocked") => Self::Blocked,
            _ => Self::Other,
        }
    }
}

/// The live session `target` names in `agents_json`, using the same matching
/// as [`crate::terminal_restore::target_is_alive`] (exact `id` / `sessionId` /
/// `name`, or an id prefix of 6+ characters). Outer `None`: the output is not
/// the expected JSON (unknown). `Some(None)`: no such session.
pub fn find_session(agents_json: &str, target: &str) -> Option<Option<SessionState>> {
    let agents: serde_json::Value = serde_json::from_str(agents_json).ok()?;
    let agents = agents.as_array()?;
    let target = target.to_lowercase();
    let found = agents.iter().find(|agent| {
        ["id", "sessionId", "name"].iter().any(|key| {
            agent
                .get(key)
                .and_then(|value| value.as_str())
                .is_some_and(|value| {
                    let value = value.to_lowercase();
                    value == target
                        || (*key != "name" && target.len() >= 6 && value.starts_with(&target))
                })
        })
    });
    Some(found.map(|agent| SessionState::parse(agent.get("state").and_then(|s| s.as_str()))))
}

/// The `id` (the 8-hex job id, also the `~/.claude/jobs/<id>` dir) of the
/// session `target` names in `agents_json`.
pub fn find_session_id(agents_json: &str, target: &str) -> Option<String> {
    let agents: serde_json::Value = serde_json::from_str(agents_json).ok()?;
    let target = target.to_lowercase();
    agents.as_array()?.iter().find_map(|agent| {
        let matches = ["id", "sessionId", "name"].iter().any(|key| {
            agent
                .get(key)
                .and_then(|value| value.as_str())
                .is_some_and(|value| {
                    let value = value.to_lowercase();
                    value == target
                        || (*key != "name" && target.len() >= 6 && value.starts_with(&target))
                })
        });
        matches
            .then(|| agent.get("id")?.as_str().map(str::to_string))
            .flatten()
    })
}

/// What `~/.claude/jobs/<id>/state.json` says: more reliable than `claude
/// agents --json`, which keeps reporting `blocked` for a session that was
/// resumed after a restart and has finished. A session needs the user only
/// when its state is `blocked` AND `needs` is a non-empty string.
pub fn job_session_state(job: &JobState) -> Option<SessionState> {
    let state = job.state.as_deref()?;
    Some(match SessionState::parse(Some(state)) {
        SessionState::Blocked if job.has_needs() => SessionState::Blocked,
        // Blocked with nothing pending: not waiting.
        SessionState::Blocked => SessionState::Done,
        _ if state == "idle" => SessionState::Done,
        other => other,
    })
}

/// Reads `<jobs_dir>/<id>/state.json`. `None`: missing or unreadable.
pub fn read_job_state(jobs_dir: &std::path::Path, id: &str) -> Option<SessionState> {
    job_session_state(&JobState::read(jobs_dir, id)?)
}

/// Most chips a thread shows (same cap as `cli::MAX_BADGES`).
const MAX_BADGES: usize = 4;

/// CPZed: the badges a session's `state.json` implies, in the order model,
/// `bg`|`fg`, `rc`. Computed on every poll, never stored: a session restarted
/// on another model changes its chip by itself.
pub fn derive_badges(job: &JobState) -> Vec<String> {
    let mut badges = Vec::new();
    if let Some(model) = job.respawn_flag_value("--model").and_then(model_badge) {
        badges.push(model);
    }
    // No template: unknown, so neither chip (never guessed as `fg`).
    if let Some(template) = job.template.as_deref() {
        badges.push(if template == "bg" { "bg" } else { "fg" }.to_string());
    }
    if job
        .respawn_flags
        .iter()
        .any(|flag| flag == "--remote-control" || flag.starts_with("--remote-control="))
    {
        badges.push("rc".to_string());
    }
    badges
}

/// A `--model` value as a chip: the model family when it names one
/// (`claude-opus-5-5`, `sonnet[1m]`), else the value cut to chip rules.
fn model_badge(model: &str) -> Option<String> {
    let model = model.to_lowercase();
    for family in ["opus", "sonnet", "haiku", "fable"] {
        if model.contains(family) {
            return Some(family.to_string());
        }
    }
    let chip: String = model
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
        .take(12)
        .collect();
    (!chip.is_empty()).then_some(chip)
}

/// What the sidebar and `--agent-list` know about one attach thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreadAttention {
    /// The terminal is still running `claude attach <target>` (or an ssh
    /// wrapper of it) AND, for a local target, the session appears in
    /// `claude agents --json`. Otherwise the thread is a plain terminal.
    pub attached: bool,
    pub state: SessionState,
}

struct GlobalTerminalAttention(Entity<TerminalAttention>);
impl Global for GlobalTerminalAttention {}

#[derive(Default)]
pub struct TerminalAttention {
    threads: BTreeMap<String, ThreadAttention>,
    /// When the running poll started: the single in-flight guard shared by the
    /// 5 s loop and `--agent-list`, so at most one subprocess runs at a time.
    in_flight: Option<Instant>,
    failures: u8,
    /// Badges derived from each attached local thread's `state.json`. A poll
    /// that cannot read the file keeps the last value; an unattached or
    /// vanished thread drops it.
    derived: BTreeMap<String, Vec<String>>,
    /// Consecutive polls a thread's badge source (job) was dead with no
    /// successor (`badges.grace_polls`).
    orphan_polls: BTreeMap<String, u32>,
    /// Threads whose badge source is a successor job or a grace period this
    /// poll: their badges survive the target session not being live (the
    /// saved id is dead, which is exactly the case being healed).
    heal_hold: BTreeSet<String>,
    /// Debounce state of the live stale marking (`terminal_lifecycle`).
    lifecycle: crate::terminal_lifecycle::Tracker,
    /// Session names last seen per thread (`titles.follow_session_name`).
    titles: crate::title_follow::Follower,
}

impl TerminalAttention {
    pub fn lifecycle(&self) -> &crate::terminal_lifecycle::Tracker {
        &self.lifecycle
    }

    pub fn titles_mut(&mut self) -> &mut crate::title_follow::Follower {
        &mut self.titles
    }

    pub fn lifecycle_mut(&mut self) -> &mut crate::terminal_lifecycle::Tracker {
        &mut self.lifecycle
    }

    pub fn init(cx: &mut App) -> Entity<Self> {
        if let Some(existing) = Self::try_global(cx) {
            return existing;
        }
        let store = cx.new(|_| Self::default());
        cx.set_global(GlobalTerminalAttention(store.clone()));
        store
    }

    pub fn try_global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalTerminalAttention>()
            .map(|global| global.0.clone())
    }

    pub fn thread(&self, terminal_id: &str) -> Option<ThreadAttention> {
        self.threads.get(terminal_id).copied()
    }

    /// The derived badges of an attached thread (empty otherwise).
    pub fn derived_badges(&self, terminal_id: &str) -> Vec<String> {
        self.derived.get(terminal_id).cloned().unwrap_or_default()
    }

    /// Records freshly derived badges (only for threads that read fine).
    pub fn apply_derived(
        &mut self,
        derived: BTreeMap<String, Vec<String>>,
        cx: &mut Context<Self>,
    ) {
        let mut changed = false;
        for (id, badges) in derived {
            let attached = self.threads.get(&id).is_some_and(|thread| thread.attached)
                || self.heal_hold.contains(&id);
            if attached {
                self.orphan_polls.remove(&id);
                if self.derived.get(&id) != Some(&badges) {
                    self.derived.insert(id, badges);
                    changed = true;
                }
            }
        }
        if changed {
            cx.notify();
        }
    }

    /// Threads whose badge source is dead with no successor this poll: their
    /// last badges stay for `grace_polls` polls, then clear (the L1 stale
    /// marking says the thread is detached).
    /// Set before [`Self::apply_with_running`] each poll (see `heal_hold`).
    pub fn set_heal_hold(&mut self, hold: BTreeSet<String>) {
        self.heal_hold = hold;
    }

    pub fn apply_orphans(
        &mut self,
        orphans: &BTreeSet<String>,
        grace_polls: u32,
        cx: &mut Context<Self>,
    ) {
        self.orphan_polls.retain(|id, _| orphans.contains(id));
        let mut changed = false;
        for id in orphans {
            let count = self.orphan_polls.entry(id.clone()).or_insert(0);
            *count = count.saturating_add(1);
            if *count > grace_polls && self.derived.remove(id).is_some() {
                changed = true;
            }
        }
        if changed {
            cx.notify();
        }
    }

    /// 1 per blocked session, 0 otherwise (the CLI exposes no request count).
    pub fn pending_count(&self, terminal_id: &str) -> usize {
        usize::from(
            self.threads
                .get(terminal_id)
                .is_some_and(|thread| thread.state == SessionState::Blocked),
        )
    }

    /// Sum over all threads: the sidebar header total.
    pub fn total_pending(&self) -> usize {
        self.threads.keys().map(|id| self.pending_count(id)).sum()
    }

    /// Claims the single poll slot. `false`: a poll is already running, so the
    /// caller reuses the last result instead of spawning another subprocess.
    pub fn try_begin_poll(&mut self) -> bool {
        match self.in_flight {
            Some(started) if started.elapsed() < IN_FLIGHT_STALE => false,
            _ => {
                self.in_flight = Some(Instant::now());
                true
            }
        }
    }

    /// Applies one poll result and releases the poll slot. `targets` maps
    /// terminal id to its attach target. `agents_json` is `None` (CLI failed or
    /// timed out) or not a JSON array: a failure. A failure keeps the previous
    /// state, until [`MAX_FAILURES`] in a row drop it (fail quiet).
    pub fn apply(
        &mut self,
        targets: &BTreeMap<String, String>,
        agents_json: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        self.apply_with_running(
            targets,
            &BTreeSet::new(),
            &BTreeMap::new(),
            None,
            agents_json,
            cx,
        );
    }

    /// [`Self::apply`] plus what the terminals themselves are doing. `remote`:
    /// thread ids whose saved command is an ssh-wrapped attach (their session
    /// is not in the local `agents --json`, so only the process counts).
    /// `running`: thread id to "its terminal's foreground process is still the
    /// attach"; an id missing from it is unknown (no open terminal) and
    /// changes nothing. `jobs`: thread id to the state its `state.json` gives;
    /// it overrides the `agents --json` state, and a thread without one (file
    /// missing) never counts as waiting (a `blocked` falls back to Other).
    /// `None` (tests only) trusts `agents --json` as is.
    pub fn apply_with_running(
        &mut self,
        targets: &BTreeMap<String, String>,
        remote: &BTreeSet<String>,
        running: &BTreeMap<String, bool>,
        jobs: Option<&BTreeMap<String, SessionState>>,
        agents_json: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        self.in_flight = None;
        let targets_empty = targets.is_empty() && remote.is_empty();
        let json = agents_json.filter(|json| {
            serde_json::from_str::<serde_json::Value>(json).is_ok_and(|value| value.is_array())
        });
        let next = match json {
            _ if targets_empty => {
                self.failures = 0;
                BTreeMap::new()
            }
            None => {
                self.failures = self.failures.saturating_add(1);
                if self.failures < MAX_FAILURES {
                    return;
                }
                BTreeMap::new()
            }
            Some(json) => {
                self.failures = 0;
                let mut next = BTreeMap::new();
                for (id, target) in targets {
                    match find_session(json, target) {
                        Some(Some(state)) => {
                            // The session lives; the thread is only attached
                            // while its terminal still runs the attach.
                            let attached = running.get(id).copied().unwrap_or(true);
                            let state = match jobs {
                                None => state,
                                Some(jobs) => match jobs.get(id) {
                                    Some(job) => *job,
                                    None if state == SessionState::Blocked => SessionState::Other,
                                    None => state,
                                },
                            };
                            next.insert(
                                id.clone(),
                                ThreadAttention {
                                    attached,
                                    state: if attached { state } else { SessionState::Other },
                                },
                            );
                        }
                        Some(None) => {
                            next.insert(
                                id.clone(),
                                ThreadAttention {
                                    attached: false,
                                    state: SessionState::Other,
                                },
                            );
                        }
                        None => {}
                    }
                }
                for id in remote {
                    if let Some(&attached) = running.get(id) {
                        next.insert(
                            id.clone(),
                            ThreadAttention {
                                attached,
                                state: SessionState::Other,
                            },
                        );
                    }
                }
                next
            }
        };
        let before = self.derived.len();
        self.derived.retain(|id, _| {
            self.heal_hold.contains(id) || next.get(id).is_some_and(|thread| thread.attached)
        });
        if next != self.threads || self.derived.len() != before {
            self.threads = next;
            cx.notify();
        }
    }
}

/// CPZed: the chips of a terminal thread, see [`compose_badges`].
pub fn thread_badges(terminal_id: &str, cx: &App) -> Vec<String> {
    let attention = TerminalAttention::try_global(cx);
    let derived = attention
        .as_ref()
        .map(|attention| attention.read(cx).derived_badges(terminal_id))
        .unwrap_or_default();
    let attached = attention
        .and_then(|attention| attention.read(cx).thread(terminal_id))
        .map(|thread| thread.attached);
    let manual = TerminalRestoreStore::try_global(cx)
        .map(|store| store.read(cx).badges(terminal_id))
        .unwrap_or_default();
    compose_badges(derived, manual, attached)
}

#[derive(PartialEq)]
enum ChipKind {
    Model,
    Mode,
    Rc,
}

/// The agent-chip kind of a stored chip (`None`: a free-form label).
fn manual_kind(badge: &str) -> Option<ChipKind> {
    match badge {
        "bg" | "fg" => Some(ChipKind::Mode),
        "rc" => Some(ChipKind::Rc),
        _ => ["opus", "sonnet", "haiku", "fable"]
            .iter()
            .any(|family| badge.contains(family))
            .then_some(ChipKind::Model),
    }
}

/// Derived chips first, then the stored (manual) ones, at most [`MAX_BADGES`].
/// A stored chip of the same kind as a derived one (model, bg/fg, rc) is
/// dropped: the derived value wins. `attached`: `Some(false)` is a detached
/// thread, which shows no agent chips at all, stored ones included (free-form
/// labels stay); `None` is unknown (no poll yet) and changes nothing.
pub fn compose_badges(
    derived: Vec<String>,
    manual: Vec<String>,
    attached: Option<bool>,
) -> Vec<String> {
    let detached = attached == Some(false);
    let mut out = if detached { Vec::new() } else { derived };
    let kinds: Vec<ChipKind> = out
        .iter()
        .map(|badge| match badge.as_str() {
            "bg" | "fg" => ChipKind::Mode,
            "rc" => ChipKind::Rc,
            _ => ChipKind::Model,
        })
        .collect();
    for badge in manual {
        let kind = manual_kind(&badge);
        let skip = out.contains(&badge)
            || kind
                .as_ref()
                .is_some_and(|kind| detached || kinds.contains(kind));
        if !skip {
            out.push(badge);
        }
    }
    out.truncate(MAX_BADGES);
    out
}

/// `false` when there is no `claude attach` thread: then no subprocess at all.
pub fn should_poll(targets: &BTreeMap<String, String>) -> bool {
    !targets.is_empty()
}

/// The attach threads of this app: local targets, ssh-wrapped (remote) thread
/// ids, and the targets every one of them runs (to match the live process).
#[derive(Default)]
pub struct AttachThreads {
    pub local: BTreeMap<String, String>,
    pub remote: BTreeSet<String>,
    /// thread id -> attach target typed into its terminal (local and remote).
    pub typed: BTreeMap<String, String>,
}

/// Whether a terminal's foreground argv is the attach its thread typed.
pub fn attach_running(target: &str, argv: &[String]) -> bool {
    attach_target_in_words(&argv.join(" ")).as_deref() == Some(target)
}

/// Whether the thread's terminal still runs its attach. `None` probe (no
/// process, exited child): not running. A probe that could not read any argv
/// (a transient process-table failure) is unknown: `None`, so the thread keeps
/// its last look instead of flickering to plain for one poll.
pub fn probe_running(target: &str, probe: ForegroundProbe) -> Option<bool> {
    match probe {
        None => Some(false),
        Some(probe) => probe().map(|argv| attach_running(target, &argv)),
    }
}

/// Terminal ids (of threads that still exist) whose saved command is
/// `claude attach <target>`, or an ssh wrapper of it.
pub fn attach_threads(cx: &App) -> AttachThreads {
    let mut threads = AttachThreads::default();
    let Some(restore) = TerminalRestoreStore::try_global(cx) else {
        return threads;
    };
    let existing: HashSet<String> = TerminalThreadMetadataStore::try_global(cx)
        .map(|store| {
            store
                .read(cx)
                .entries()
                .map(|metadata| metadata.terminal_id.to_key_string())
                .collect()
        })
        .unwrap_or_default();
    for (id, state) in restore.read(cx).states() {
        if !existing.contains(id) {
            continue;
        }
        let Some((target, remote)) = state.init_command.as_deref().and_then(attach_command) else {
            continue;
        };
        threads.typed.insert(id.clone(), target.clone());
        if remote {
            threads.remote.insert(id.clone());
        } else {
            threads.local.insert(id.clone(), target);
        }
    }
    threads
}

/// Foreground-process probes of every open terminal thread, over all windows.
fn collect_probes(cx: &App) -> Vec<(String, ForegroundProbe)> {
    let workspaces: Vec<_> = workspace::AppState::try_global(cx)
        .map(|state| {
            state
                .workspace_store
                .read(cx)
                .workspaces()
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    workspaces
        .into_iter()
        .filter_map(|workspace| {
            let workspace = workspace.upgrade()?;
            let panel = workspace.read(cx).panel::<AgentPanel>(cx)?;
            Some(panel.read(cx).foreground_probes(cx))
        })
        .flatten()
        .collect()
}

/// One poll: no subprocess at all when there is no attach thread, and never
/// two at once (a caller that finds one running returns and reuses its result).
pub async fn poll_once(this: &Entity<TerminalAttention>, cx: &mut gpui::AsyncApp) {
    let (threads, probes) = cx.update(|cx| {
        let threads = attach_threads(cx);
        let probes: Vec<_> = collect_probes(cx)
            .into_iter()
            .filter(|(id, _)| threads.typed.contains_key(id))
            .collect();
        (threads, probes)
    });
    let fetch = agents_json_fetcher_with_timeout(POLL_TIMEOUT);
    poll_threads(this, threads, probes, Some(jobs_dir()), fetch, cx).await;
}

/// `~/.claude/jobs`.
fn jobs_dir() -> std::path::PathBuf {
    paths::home_dir().join(".claude").join("jobs")
}

/// [`poll_once`] with the targets and the fetch injected (the tests count fetches).
#[cfg(test)]
async fn poll_targets(
    this: &Entity<TerminalAttention>,
    targets: BTreeMap<String, String>,
    fetch: impl FnOnce() -> Option<String> + Send + 'static,
    cx: &mut gpui::AsyncApp,
) {
    let threads = AttachThreads {
        typed: targets.clone(),
        local: targets,
        ..Default::default()
    };
    poll_threads(this, threads, Vec::new(), None, fetch, cx).await;
}

pub(crate) async fn poll_threads(
    this: &Entity<TerminalAttention>,
    threads: AttachThreads,
    probes: Vec<(String, ForegroundProbe)>,
    jobs_dir: Option<std::path::PathBuf>,
    fetch: impl FnOnce() -> Option<String> + Send + 'static,
    cx: &mut gpui::AsyncApp,
) {
    let AttachThreads {
        local: targets,
        remote,
        typed,
    } = threads;
    if !should_poll(&targets) && remote.is_empty() {
        cx.update(|cx| this.update(cx, |this, cx| this.apply(&targets, None, cx)));
        return;
    }
    if !cx.update(|cx| this.update(cx, |this, _| this.try_begin_poll())) {
        return;
    }
    let need_fetch = should_poll(&targets);
    let lifecycle = cx.update(|cx| crate::lifecycle_config::settings(cx));
    let (heal, grace_polls) = (lifecycle.badges_heal, lifecycle.badges_grace_polls);
    let local_targets = targets.clone();
    let lifecycle_dir = jobs_dir.clone();
    let reattach_targets = targets.clone();
    let follow_titles = lifecycle.titles_follow_session_name;
    let (json, running, foreground, jobs, derived, orphans, healed, classes, facts, names) = cx
        .background_executor()
        .spawn(async move {
            let json = if need_fetch {
                fetch()
            } else {
                Some("[]".to_string())
            };
            // One probe per thread (it is FnOnce): the foreground argv feeds
            // both the attach check and the L2 "shell is in front" gate.
            let foreground: BTreeMap<String, crate::terminal_reattach::Foreground> = probes
                .into_iter()
                .filter(|(id, _)| typed.contains_key(id))
                .map(|(id, probe)| (id, crate::terminal_reattach::Foreground::of(probe)))
                .collect();
            let running: BTreeMap<String, bool> = foreground
                .iter()
                .filter_map(|(id, foreground)| {
                    Some((id.clone(), foreground.running(typed.get(id)?)?))
                })
                .collect();
            let mut derived = BTreeMap::new();
            let mut orphans = BTreeSet::new();
            let mut healed = BTreeSet::new();
            let mut names: BTreeMap<String, String> = BTreeMap::new();
            let jobs = jobs_dir.map(|dir| {
                let mut jobs = BTreeMap::new();
                for (thread, target) in &local_targets {
                    let id = json
                        .as_deref()
                        .and_then(|json| find_session_id(json, target));
                    let job = id.as_deref().and_then(|id| JobState::read(&dir, id));
                    if let Some(job) = job.as_ref() {
                        if let Some(name) = job.name.as_deref().filter(|n| !n.trim().is_empty()) {
                            names.insert(thread.clone(), name.to_string());
                        }
                        if let Some(state) = job_session_state(job) {
                            jobs.insert(thread.clone(), state);
                        }
                    }
                    if !heal {
                        if let Some(job) = &job {
                            derived.insert(thread.clone(), derive_badges(job));
                        }
                        continue;
                    }
                    // A live target is untouched; a dead one (missing,
                    // ended, no state) follows its successor job.
                    if let Some(job) = job.as_ref().filter(|job| crate::badge_heal::is_usable(job))
                    {
                        derived.insert(thread.clone(), derive_badges(job));
                        continue;
                    }
                    // CLI failed: nothing is known, so nothing is cleared.
                    let Some(json) = json.as_deref() else {
                        continue;
                    };
                    let dead_id = id.unwrap_or_else(|| target.clone());
                    let dead = job.or_else(|| JobState::read(&dir, &dead_id));
                    match crate::badge_heal::resolve_successor(
                        &dir,
                        Some(json),
                        &dead_id,
                        dead.as_ref(),
                    ) {
                        Some((_, successor)) => {
                            healed.insert(thread.clone());
                            derived.insert(thread.clone(), derive_badges(&successor));
                        }
                        None => {
                            orphans.insert(thread.clone());
                        }
                    }
                }
                jobs
            });
            let classes: BTreeMap<String, crate::terminal_lifecycle::Class> = local_targets
                .iter()
                .map(|(thread, target)| {
                    (
                        thread.clone(),
                        crate::terminal_lifecycle::classify(
                            json.as_deref(),
                            lifecycle_dir.as_deref(),
                            target,
                        ),
                    )
                })
                .collect();
            // CPZed L2: a saved id that moved (same sessionId, new id) is live.
            let mut classes = classes;
            let facts = crate::terminal_reattach::gather(
                json.as_deref(),
                lifecycle_dir.as_deref(),
                &local_targets,
                &mut classes,
            );
            (
                json, running, foreground, jobs, derived, orphans, healed, classes, facts, names,
            )
        })
        .await;
    cx.update(|cx| {
        this.update(cx, |this, cx| {
            this.set_heal_hold(healed.union(&orphans).cloned().collect());
            this.apply_with_running(
                &targets,
                &remote,
                &running,
                jobs.as_ref(),
                json.as_deref(),
                cx,
            );
            this.apply_derived(derived, cx);
            this.apply_orphans(&orphans, grace_polls, cx);
        });
        if follow_titles {
            let mut titles = this.update(cx, |this, _| std::mem::take(this.titles_mut()));
            crate::title_follow::apply(&mut titles, &names, |t| targets.contains_key(t), cx);
            this.update(cx, |this, _| *this.titles_mut() = titles);
        }
        let revived = crate::terminal_lifecycle::apply(this, &classes, cx);
        // After `apply`, so that marking itself is unaffected.
        if !crate::terminal_lifecycle::is_usable_agents_list(json.as_deref()) {
            this.update(cx, |this, _| this.lifecycle_mut().restart_mark_ages());
        }
        crate::terminal_reattach::apply(
            &crate::terminal_reattach::Poll {
                classes: &classes,
                facts: &facts,
                foreground: &foreground,
                targets: &reattach_targets,
                revived: &revived,
            },
            cx,
        );
    });
}

/// Starts the 5 s loop (sequential, so one subprocess at a time).
pub fn start_polling(cx: &mut App) {
    let this = TerminalAttention::init(cx);
    cx.spawn(async move |cx| {
        let mut interval = POLL_INTERVAL;
        loop {
            cx.background_executor().timer(interval).await;
            // CPZed LC: `thread.poll_s`; also the mtime re-stat of lifecycle.json.
            interval = crate::lifecycle_config::refresh(cx).await.poll;
            poll_once(&this, cx).await;
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    const JSON: &str = r#"[
      {"id":"aaaa1111","sessionId":"aaaa1111-0000","name":"w1","state":"blocked"},
      {"id":"bbbb2222","sessionId":"bbbb2222-0000","name":"w2","state":"working"},
      {"id":"cccc3333","sessionId":"cccc3333-0000","name":"w3","state":"done"},
      {"id":"dddd4444","sessionId":"dddd4444-0000","name":"w4","state":"weird"}
    ]"#;

    #[test]
    fn find_session_maps_states_and_missing() {
        assert_eq!(
            find_session(JSON, "aaaa1111"),
            Some(Some(SessionState::Blocked))
        );
        assert_eq!(
            find_session(JSON, "BBBB2222"),
            Some(Some(SessionState::Working))
        );
        assert_eq!(
            find_session(JSON, "cccc3333"),
            Some(Some(SessionState::Done))
        );
        assert_eq!(
            find_session(JSON, "dddd4444"),
            Some(Some(SessionState::Other))
        );
        assert_eq!(find_session(JSON, "w1"), Some(Some(SessionState::Blocked)));
        assert_eq!(find_session(JSON, "gone0000"), Some(None));
        // A short prefix never matches by id prefix.
        assert_eq!(find_session(JSON, "aaaa"), Some(None));
        // Unparseable output is unknown, not "missing".
        assert_eq!(find_session("not json", "aaaa1111"), None);
        assert_eq!(find_session("{}", "aaaa1111"), None);
    }

    fn write_job(dir: &std::path::Path, id: &str, state_json: &str) {
        std::fs::create_dir_all(dir.join(id)).unwrap();
        std::fs::write(dir.join(id).join("state.json"), state_json).unwrap();
    }

    /// state.json decides needs-input; temp jobs dir, never the real ~/.claude.
    #[test]
    fn job_state_json_decides_needs_input() {
        let dir = tempfile::tempdir().unwrap();
        let jobs = dir.path();
        write_job(
            jobs,
            "063c1e11",
            r#"{"state":"blocked","needs":"go on X","needsAsk":{"id":"1","text":"go on X"}}"#,
        );
        write_job(
            jobs,
            "35354140",
            r#"{"state":"blocked","needs":null,"tempo":"idle"}"#,
        );
        write_job(jobs, "aaaa0001", r#"{"state":"done","tempo":"idle"}"#);
        write_job(jobs, "aaaa0002", r#"{"state":"working"}"#);
        write_job(jobs, "aaaa0003", r#"{"state":"blocked","needs":"  "}"#);
        write_job(jobs, "aaaa0004", "garbage");
        write_job(jobs, "aaaa0005", r#"{"state":"idle"}"#);
        assert_eq!(
            read_job_state(jobs, "063c1e11"),
            Some(SessionState::Blocked)
        );
        assert_eq!(read_job_state(jobs, "35354140"), Some(SessionState::Done));
        assert_eq!(read_job_state(jobs, "aaaa0001"), Some(SessionState::Done));
        assert_eq!(
            read_job_state(jobs, "aaaa0002"),
            Some(SessionState::Working)
        );
        assert_eq!(read_job_state(jobs, "aaaa0003"), Some(SessionState::Done));
        // `idle` is not waiting: shown as done.
        assert_eq!(read_job_state(jobs, "aaaa0005"), Some(SessionState::Done));
        // Missing or unreadable file: unknown (fallback), as is a path escape.
        assert_eq!(read_job_state(jobs, "aaaa0004"), None);
        assert_eq!(read_job_state(jobs, "ffffffff"), None);
        assert_eq!(read_job_state(jobs, "../x"), None);
    }

    #[test]
    fn session_id_lookup_for_the_jobs_dir() {
        assert_eq!(find_session_id(JSON, "w2"), Some("bbbb2222".into()));
        assert_eq!(
            find_session_id(JSON, "cccc3333-0000"),
            Some("cccc3333".into())
        );
        assert_eq!(find_session_id(JSON, "gone0000"), None);
    }

    /// Job state overrides a stale `blocked` from `agents --json`; with no
    /// state.json a `blocked` is never counted.
    #[gpui::test]
    fn job_state_overrides_and_fallback_never_counts(cx: &mut gpui::TestAppContext) {
        let store = cx.update(|cx| TerminalAttention::init(cx));
        let jobs: BTreeMap<String, SessionState> =
            [("t2".to_string(), SessionState::Blocked)].into();
        store.update(cx, |store, cx| {
            store.apply_with_running(
                &targets(),
                &BTreeSet::new(),
                &BTreeMap::new(),
                Some(&jobs),
                Some(JSON),
                cx,
            )
        });
        store.read_with(cx, |store, _| {
            // t1: agents says blocked, no state.json: not counted.
            assert_eq!(store.pending_count("t1"), 0);
            assert_eq!(
                store.thread("t1").map(|t| t.state),
                Some(SessionState::Other)
            );
            // t2: state.json says blocked with needs: counted.
            assert_eq!(store.pending_count("t2"), 1);
            assert_eq!(store.total_pending(), 1);
        });
    }

    fn targets() -> BTreeMap<String, String> {
        [("t1", "aaaa1111"), ("t2", "bbbb2222"), ("t3", "gone0000")]
            .into_iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    #[gpui::test]
    fn apply_counts_only_blocked_and_fails_quiet(cx: &mut gpui::TestAppContext) {
        let store = cx.update(|cx| TerminalAttention::init(cx));
        store.update(cx, |store, cx| store.apply(&targets(), Some(JSON), cx));
        store.read_with(cx, |store, _| {
            assert_eq!(store.pending_count("t1"), 1);
            assert_eq!(store.pending_count("t2"), 0);
            assert_eq!(store.pending_count("t3"), 0);
            assert_eq!(store.pending_count("unknown"), 0);
            assert_eq!(store.total_pending(), 1);
            assert_eq!(
                store.thread("t2"),
                Some(ThreadAttention {
                    attached: true,
                    state: SessionState::Working
                })
            );
            assert_eq!(
                store.thread("t3"),
                Some(ThreadAttention {
                    attached: false,
                    state: SessionState::Other
                })
            );
        });
        // Two blocked sessions: the header total is the sum.
        let two = JSON.replace(r#""working""#, r#""blocked""#);
        store.update(cx, |store, cx| store.apply(&targets(), Some(&two), cx));
        store.read_with(cx, |store, _| assert_eq!(store.total_pending(), 2));
        // A transient failure (None or garbage) KEEPS the last known state ...
        store.update(cx, |store, cx| store.apply(&targets(), None, cx));
        store.update(cx, |store, cx| store.apply(&targets(), Some("garbage"), cx));
        store.read_with(cx, |store, _| assert_eq!(store.total_pending(), 2));
        // ... a good poll resets the failure count ...
        store.update(cx, |store, cx| store.apply(&targets(), Some(JSON), cx));
        store.update(cx, |store, cx| store.apply(&targets(), None, cx));
        store.update(cx, |store, cx| store.apply(&targets(), None, cx));
        store.read_with(cx, |store, _| assert_eq!(store.total_pending(), 1));
        // ... and MAX_FAILURES in a row drop it (fail quiet).
        store.update(cx, |store, cx| store.apply(&targets(), None, cx));
        store.read_with(cx, |store, _| {
            assert_eq!(store.total_pending(), 0);
            assert!(store.thread("t1").is_none());
        });
        // No attach thread at all clears immediately.
        store.update(cx, |store, cx| store.apply(&targets(), Some(JSON), cx));
        store.update(cx, |store, cx| store.apply(&BTreeMap::new(), None, cx));
        store.read_with(cx, |store, _| assert_eq!(store.total_pending(), 0));
    }

    /// One subprocess at a time: the poll slot is single, released by `apply`,
    /// and a lost poll does not block forever.
    #[gpui::test]
    fn poll_slot_is_single_and_released_by_apply(cx: &mut gpui::TestAppContext) {
        let store = cx.update(|cx| TerminalAttention::init(cx));
        store.update(cx, |store, _| {
            assert!(store.try_begin_poll());
            assert!(!store.try_begin_poll(), "a second poll must not start");
        });
        store.update(cx, |store, cx| store.apply(&targets(), Some(JSON), cx));
        store.update(cx, |store, _| {
            assert!(store.try_begin_poll(), "apply releases the slot");
            store.in_flight = Some(Instant::now() - IN_FLIGHT_STALE - Duration::from_secs(1));
            assert!(store.try_begin_poll(), "a lost poll is presumed dead");
        });
    }

    #[test]
    fn no_attach_thread_means_no_subprocess() {
        assert!(!should_poll(&BTreeMap::new()));
        assert!(should_poll(&targets()));
    }

    #[test]
    fn poll_timeout_is_three_seconds() {
        assert_eq!(POLL_TIMEOUT, Duration::from_secs(3));
        assert_eq!(POLL_INTERVAL, Duration::from_secs(5));
    }

    /// Valid JSON that is not an array is a FAILED poll (state kept), not a
    /// good poll that finds every session missing.
    #[gpui::test]
    fn non_array_json_is_a_failure_not_a_good_poll(cx: &mut gpui::TestAppContext) {
        let store = cx.update(|cx| TerminalAttention::init(cx));
        store.update(cx, |store, cx| store.apply(&targets(), Some(JSON), cx));
        for bad in ["{}", "5", "null", r#"{"agents":[]}"#] {
            store.update(cx, |store, cx| store.apply(&targets(), Some(bad), cx));
            store.read_with(cx, |store, _| {
                assert_eq!(store.total_pending(), 1, "{bad} must keep the state");
                assert!(store.thread("t1").is_some());
            });
            // A good poll resets the failure count between the bad ones.
            store.update(cx, |store, cx| store.apply(&targets(), Some(JSON), cx));
        }
        // Three non-array results in a row drop the state like any failure.
        for _ in 0..MAX_FAILURES {
            store.update(cx, |store, cx| store.apply(&targets(), Some("{}"), cx));
        }
        store.read_with(cx, |store, _| assert_eq!(store.total_pending(), 0));
    }

    /// The header total is exactly the number of Blocked threads: not the thread
    /// count, not the attached count, not the working count.
    #[gpui::test]
    fn total_pending_is_exactly_the_blocked_count(cx: &mut gpui::TestAppContext) {
        let store = cx.update(|cx| TerminalAttention::init(cx));
        let ids: BTreeMap<String, String> = [
            ("t1", "aaaa1111"),
            ("t2", "bbbb2222"),
            ("t3", "cccc3333"),
            ("t4", "dddd4444"),
            ("t5", "gone0000"),
        ]
        .into_iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect();
        let json = |states: [&str; 4]| {
            let ids = ["aaaa1111", "bbbb2222", "cccc3333", "dddd4444"];
            let rows: Vec<String> = ids
                .iter()
                .zip(states)
                .map(|(id, state)| format!(r#"{{"id":"{id}","state":"{state}"}}"#))
                .collect();
            format!("[{}]", rows.join(","))
        };
        let total = |cx: &mut gpui::TestAppContext, json: String| {
            store.update(cx, |store, cx| store.apply(&ids, Some(&json), cx));
            store.read_with(cx, |store, _| store.total_pending())
        };
        assert_eq!(total(cx, json(["working", "done", "weird", "working"])), 0);
        assert_eq!(total(cx, json(["blocked", "working", "done", "weird"])), 1);
        assert_eq!(
            total(cx, json(["blocked", "blocked", "blocked", "done"])),
            3
        );
        assert_eq!(
            total(cx, json(["blocked", "blocked", "blocked", "blocked"])),
            4
        );
    }

    /// A second poll while one is in flight spawns nothing; once the first
    /// result is applied the next poll fetches again.
    #[gpui::test]
    async fn poll_while_one_is_in_flight_spawns_no_fetch(cx: &mut gpui::TestAppContext) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let store = cx.update(|cx| TerminalAttention::init(cx));
        let fetches = Arc::new(AtomicUsize::new(0));
        let fetch = |fetches: &Arc<AtomicUsize>| {
            let fetches = fetches.clone();
            move || {
                fetches.fetch_add(1, Ordering::SeqCst);
                Some(JSON.to_string())
            }
        };
        let mut async_cx = cx.to_async();
        // Someone else holds the slot: no fetch.
        assert!(store.update(cx, |store, _| store.try_begin_poll()));
        poll_targets(&store, targets(), fetch(&fetches), &mut async_cx).await;
        assert_eq!(fetches.load(Ordering::SeqCst), 0);
        // Their result lands and frees the slot: the next poll fetches once ...
        store.update(cx, |store, cx| store.apply(&targets(), Some(JSON), cx));
        poll_targets(&store, targets(), fetch(&fetches), &mut async_cx).await;
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
        store.read_with(cx, |store, _| assert_eq!(store.total_pending(), 1));
        // ... and no attach thread means no fetch at all.
        poll_targets(&store, BTreeMap::new(), fetch(&fetches), &mut async_cx).await;
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
    }

    fn argv(text: &str) -> Vec<String> {
        text.split(' ').map(str::to_string).collect()
    }

    #[test]
    fn attach_running_matches_the_typed_target_only() {
        assert!(attach_running("aaaa1111", &argv("claude attach aaaa1111")));
        // Node-wrapped claude.
        assert!(attach_running(
            "aaaa1111",
            &argv("node /x/claude attach aaaa1111")
        ));
        // ssh wrapper (MBP form): the remote command is one argv element.
        let ssh = vec![
            "ssh".to_string(),
            "-t".to_string(),
            "Jonathans-MacBook-Pro.local".to_string(),
            r#"zsh -lc "claude attach aaaa1111""#.to_string(),
        ];
        assert!(attach_running("aaaa1111", &ssh));
        // Bare shell (detached, or restored as a shell) and another target.
        assert!(!attach_running("aaaa1111", &argv("-zsh")));
        assert!(!attach_running("aaaa1111", &argv("claude attach bbbb2222")));
    }

    #[test]
    fn probe_running_distinguishes_gone_from_unreadable() {
        // No process / exited child: not running.
        assert_eq!(probe_running("aaaa1111", None), Some(false));
        // Process readable.
        let alive = argv("claude attach aaaa1111");
        assert_eq!(
            probe_running("aaaa1111", Some(Box::new(move || Some(alive)))),
            Some(true)
        );
        let shell = argv("-zsh");
        assert_eq!(
            probe_running("aaaa1111", Some(Box::new(move || Some(shell)))),
            Some(false)
        );
        // Transient read failure: unknown, not "detached".
        assert_eq!(probe_running("aaaa1111", Some(Box::new(|| None))), None);
    }

    fn running(pairs: &[(&str, bool)]) -> BTreeMap<String, bool> {
        pairs.iter().map(|(id, v)| (id.to_string(), *v)).collect()
    }

    /// The session exists but the terminal no longer runs the attach: plain
    /// terminal look (not attached, no state, no blocked count).
    #[gpui::test]
    fn dead_attach_process_with_live_session_is_plain(cx: &mut gpui::TestAppContext) {
        let store = cx.update(|cx| TerminalAttention::init(cx));
        let run = running(&[("t1", false), ("t2", true)]);
        store.update(cx, |store, cx| {
            store.apply_with_running(&targets(), &BTreeSet::new(), &run, None, Some(JSON), cx)
        });
        store.read_with(cx, |store, _| {
            // t1: blocked session, but its terminal quit the attach.
            assert_eq!(
                store.thread("t1"),
                Some(ThreadAttention {
                    attached: false,
                    state: SessionState::Other
                })
            );
            assert_eq!(store.pending_count("t1"), 0);
            assert_eq!(store.total_pending(), 0);
            // t2: still attached.
            assert_eq!(
                store.thread("t2"),
                Some(ThreadAttention {
                    attached: true,
                    state: SessionState::Working
                })
            );
        });
        // The attach comes back (re-attached): attached again with the state.
        let run = running(&[("t1", true), ("t2", true)]);
        store.update(cx, |store, cx| {
            store.apply_with_running(&targets(), &BTreeSet::new(), &run, None, Some(JSON), cx)
        });
        store.read_with(cx, |store, _| assert_eq!(store.total_pending(), 1));
        // Unknown terminal (not open): the session lookup alone decides.
        store.update(cx, |store, cx| {
            store.apply_with_running(
                &targets(),
                &BTreeSet::new(),
                &BTreeMap::new(),
                None,
                Some(JSON),
                cx,
            )
        });
        store.read_with(cx, |store, _| assert_eq!(store.total_pending(), 1));
    }

    /// ssh-wrapped attach: only the terminal process counts (the session is on
    /// another machine and not in the local `agents --json`).
    #[gpui::test]
    fn ssh_wrapped_attach_follows_the_process(cx: &mut gpui::TestAppContext) {
        let store = cx.update(|cx| TerminalAttention::init(cx));
        let remote: BTreeSet<String> = ["r1".to_string(), "r2".to_string()].into();
        let run = running(&[("r1", true), ("r2", false)]);
        store.update(cx, |store, cx| {
            store.apply_with_running(&BTreeMap::new(), &remote, &run, None, Some("[]"), cx)
        });
        store.read_with(cx, |store, _| {
            assert_eq!(
                store.thread("r1"),
                Some(ThreadAttention {
                    attached: true,
                    state: SessionState::Other
                })
            );
            assert_eq!(store.thread("r2").map(|t| t.attached), Some(false));
            assert!(store.thread("r3").is_none());
        });
    }

    /// The glue: probes (fake argv closures), a temp jobs dir and a canned
    /// `agents --json` flow through `poll_threads` into the store. Temp dir
    /// only; no process, shell or real home is touched.
    #[gpui::test]
    async fn poll_threads_combines_probes_job_state_and_remote(cx: &mut gpui::TestAppContext) {
        let store = cx.update(|cx| TerminalAttention::init(cx));
        let dir = tempfile::tempdir().unwrap();
        write_job(
            dir.path(),
            "aaaa1111",
            r#"{"state":"blocked","needs":"go"}"#,
        );
        write_job(
            dir.path(),
            "bbbb2222",
            r#"{"state":"blocked","needs":"go"}"#,
        );
        let probe = |argv: Option<&str>| -> ForegroundProbe {
            let argv = argv.map(|a| a.split(' ').map(str::to_string).collect::<Vec<_>>());
            Some(Box::new(move || argv))
        };
        let threads = AttachThreads {
            // t1 still attached, t2 detached to a bare shell, t3 has no terminal,
            // r1 is an ssh-wrapped attach that is running, r2 has no process.
            local: [
                ("t1", "aaaa1111"),
                ("t2", "bbbb2222"),
                ("t3", "cccc3333"),
                ("t4", "dddd4444"),
            ]
            .into_iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect(),
            remote: ["r1".to_string(), "r2".to_string()].into(),
            typed: [
                ("t1", "aaaa1111"),
                ("t2", "bbbb2222"),
                ("t3", "cccc3333"),
                ("t4", "dddd4444"),
                ("r1", "rrrr0001"),
                ("r2", "rrrr0002"),
            ]
            .into_iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect(),
        };
        let probes = vec![
            ("t1".to_string(), probe(Some("claude attach aaaa1111"))),
            ("t2".to_string(), probe(Some("-zsh"))),
            // t4: the process table read failed this poll: unknown, keeps the look.
            ("t4".to_string(), probe(None)),
            (
                "r1".to_string(),
                probe(Some("ssh -t host zsh -lc claude attach rrrr0001")),
            ),
            ("r2".to_string(), None),
        ];
        let mut async_cx = cx.to_async();
        poll_threads(
            &store,
            threads,
            probes,
            Some(dir.path().to_path_buf()),
            || Some(JSON.to_string()),
            &mut async_cx,
        )
        .await;
        store.read_with(cx, |store, _| {
            let t1 = store.thread("t1").unwrap();
            assert!(t1.attached);
            assert_eq!(t1.state, SessionState::Blocked);
            let t2 = store.thread("t2").unwrap();
            assert!(!t2.attached, "bare shell is plain");
            assert_eq!(t2.state, SessionState::Other);
            // t3: live session, no open terminal (unknown): session lookup decides.
            assert_eq!(store.thread("t3").map(|t| t.attached), Some(true));
            assert_eq!(store.thread("t4").map(|t| t.attached), Some(true));
            assert_eq!(store.thread("r1").map(|t| t.attached), Some(true));
            assert_eq!(store.thread("r2").map(|t| t.attached), Some(false));
            assert_eq!(store.total_pending(), 1);
        });
    }

    fn badges_of(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    /// Badges come from state.json, in the order model, bg|fg, rc. Temp jobs
    /// dir only, never the real ~/.claude.
    #[test]
    fn badges_derive_from_state_json() {
        let dir = tempfile::tempdir().unwrap();
        let jobs = dir.path();
        write_job(
            jobs,
            "aaaa0001",
            r#"{"template":"bg","respawnFlags":["--name","x","--model","claude-opus-5-5","--remote-control","x"]}"#,
        );
        write_job(
            jobs,
            "aaaa0002",
            r#"{"respawnFlags":["--model","sonnet[1m]"]}"#,
        );
        write_job(jobs, "aaaa0003", r#"{"template":"bg","respawnFlags":[]}"#);
        write_job(
            jobs,
            "aaaa0005",
            r#"{"respawnFlags":["--model=opus","--remote-control=x"]}"#,
        );
        write_job(
            jobs,
            "aaaa0004",
            r#"{"respawnFlags":["--model","Mystery_Model-9-long-name"]}"#,
        );
        write_job(jobs, "aaaa0006", r#"{"template":"interactive"}"#);
        write_job(jobs, "aaaa0007", r#"{"template":"fg"}"#);
        let derive = |id| derive_badges(&JobState::read(jobs, id).unwrap());
        // Any template other than `bg` is a foreground session.
        assert_eq!(derive("aaaa0006"), badges_of(&["fg"]));
        assert_eq!(derive("aaaa0007"), badges_of(&["fg"]));
        assert_eq!(derive("aaaa0001"), badges_of(&["opus", "bg", "rc"]));
        // No template: neither bg nor fg.
        assert_eq!(derive("aaaa0002"), badges_of(&["sonnet"]));
        assert_eq!(derive("aaaa0005"), badges_of(&["opus", "rc"]));
        assert_eq!(derive("aaaa0003"), badges_of(&["bg"]));
        assert_eq!(derive("aaaa0004"), badges_of(&["mysterymodel"]));
    }

    /// Derived badges follow a model change, survive an unreadable poll, and
    /// vanish when the thread is no longer attached; manual chips trail them.
    #[gpui::test]
    fn derived_badges_follow_state_and_attachment(cx: &mut gpui::TestAppContext) {
        let store = cx.update(|cx| TerminalAttention::init(cx));
        let apply = |cx: &mut gpui::TestAppContext, running: bool, derived: &[(&str, &[&str])]| {
            let running: BTreeMap<String, bool> = [("t1".to_string(), running)].into();
            let derived: BTreeMap<String, Vec<String>> = derived
                .iter()
                .map(|(id, b)| (id.to_string(), badges_of(b)))
                .collect();
            store.update(cx, |store, cx| {
                store.apply_with_running(
                    &targets(),
                    &BTreeSet::new(),
                    &running,
                    None,
                    Some(JSON),
                    cx,
                );
                store.apply_derived(derived, cx);
            });
        };
        let read =
            |cx: &mut gpui::TestAppContext| store.read_with(cx, |s, _| s.derived_badges("t1"));
        apply(cx, true, &[("t1", &["sonnet", "bg", "rc"])]);
        assert_eq!(read(cx), badges_of(&["sonnet", "bg", "rc"]));
        // Restarted on another model.
        apply(cx, true, &[("t1", &["opus", "bg", "rc"])]);
        assert_eq!(read(cx), badges_of(&["opus", "bg", "rc"]));
        // state.json unreadable this poll: keeps the last.
        apply(cx, true, &[]);
        assert_eq!(read(cx), badges_of(&["opus", "bg", "rc"]));
        // Terminal no longer runs the attach: none, even if a read succeeded.
        apply(cx, false, &[("t1", &["opus", "bg", "rc"])]);
        assert!(read(cx).is_empty());
    }

    #[test]
    fn manual_badges_follow_derived_with_same_kind_dropped() {
        // Restarted on sonnet: the stored opus chip does not linger.
        assert_eq!(
            compose_badges(
                badges_of(&["sonnet", "bg", "rc"]),
                badges_of(&["bg", "opus", "mine"]),
                Some(true)
            ),
            badges_of(&["sonnet", "bg", "rc", "mine"])
        );
        // No derived value for a kind: the stored chip stays.
        assert_eq!(
            compose_badges(
                badges_of(&["opus"]),
                badges_of(&["fg", "rc", "a", "b"]),
                Some(true)
            ),
            badges_of(&["opus", "fg", "rc", "a"])
        );
        // Detached: no agent chips, stored ones included; labels stay.
        assert_eq!(
            compose_badges(
                badges_of(&["opus", "bg"]),
                badges_of(&["bg", "sonnet", "rc", "mine"]),
                Some(false)
            ),
            badges_of(&["mine"])
        );
        // Unknown (no poll yet): stored chips untouched.
        assert_eq!(
            compose_badges(Vec::new(), badges_of(&["bg", "opus"]), None),
            badges_of(&["bg", "opus"])
        );
    }

    /// `thread_badges` over the real stores (in-memory test db).
    #[gpui::test]
    async fn thread_badges_merge_stored_and_derived(cx: &mut gpui::TestAppContext) {
        let db = db::kvp::KeyValueStore::open_test_db("autobadge_thread_badges").await;
        let (restore, attention) = cx.update(|cx| {
            let restore = TerminalRestoreStore::init_with_db(db, cx);
            (restore, TerminalAttention::init(cx))
        });
        restore.update(cx, |store, cx| {
            store.set_badges("t1", badges_of(&["bg", "opus", "mine"]), cx)
        });
        let derived: BTreeMap<String, Vec<String>> =
            [("t1".to_string(), badges_of(&["sonnet", "bg", "rc"]))].into();
        let apply = |cx: &mut gpui::TestAppContext, running: bool| {
            let running: BTreeMap<String, bool> = [("t1".to_string(), running)].into();
            let derived = derived.clone();
            attention.update(cx, |store, cx| {
                store.apply_with_running(
                    &targets(),
                    &BTreeSet::new(),
                    &running,
                    None,
                    Some(JSON),
                    cx,
                );
                store.apply_derived(derived, cx);
            });
        };
        apply(cx, true);
        assert_eq!(
            cx.update(|cx| thread_badges("t1", cx)),
            badges_of(&["sonnet", "bg", "rc", "mine"])
        );
        apply(cx, false);
        assert_eq!(
            cx.update(|cx| thread_badges("t1", cx)),
            badges_of(&["mine"])
        );
    }

    /// One poll of the single attached thread `t1` (session aaaa1111).
    async fn poll_t1(
        store: &Entity<TerminalAttention>,
        jobs: &std::path::Path,
        cx: &mut gpui::AsyncApp,
    ) {
        let threads = AttachThreads {
            local: [("t1".to_string(), "aaaa1111".to_string())].into(),
            remote: BTreeSet::new(),
            typed: [("t1".to_string(), "aaaa1111".to_string())].into(),
        };
        let probe: ForegroundProbe = Some(Box::new(|| {
            Some(vec!["claude".into(), "attach".into(), "aaaa1111".into()])
        }));
        poll_threads(
            store,
            threads,
            vec![("t1".to_string(), probe)],
            Some(jobs.to_path_buf()),
            || Some(JSON.to_string()),
            cx,
        )
        .await
    }

    /// A poll whose state.json vanished (or is garbage) keeps the last derived
    /// badges, through the real `poll_threads` path. Temp dir only.
    #[gpui::test]
    async fn poll_threads_keeps_last_badges_when_state_json_goes_missing(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = cx.update(|cx| TerminalAttention::init(cx));
        let dir = tempfile::tempdir().unwrap();
        let mut async_cx = cx.to_async();
        let read =
            |cx: &mut gpui::TestAppContext| store.read_with(cx, |s, _| s.derived_badges("t1"));
        write_job(
            dir.path(),
            "aaaa1111",
            r#"{"state":"working","template":"bg","respawnFlags":["--model","opus"]}"#,
        );
        poll_t1(&store, dir.path(), &mut async_cx).await;
        assert_eq!(read(cx), badges_of(&["opus", "bg"]));
        // The file goes missing: the last value stays.
        std::fs::remove_file(dir.path().join("aaaa1111").join("state.json")).unwrap();
        poll_t1(&store, dir.path(), &mut async_cx).await;
        assert_eq!(read(cx), badges_of(&["opus", "bg"]));
        // Garbage content: same.
        write_job(dir.path(), "aaaa1111", "garbage");
        poll_t1(&store, dir.path(), &mut async_cx).await;
        assert_eq!(read(cx), badges_of(&["opus", "bg"]));
        // A readable file with a new model updates it.
        write_job(
            dir.path(),
            "aaaa1111",
            r#"{"state":"working","template":"bg","respawnFlags":["--model","sonnet"]}"#,
        );
        poll_t1(&store, dir.path(), &mut async_cx).await;
        assert_eq!(read(cx), badges_of(&["sonnet", "bg"]));
    }

    /// Before any poll has run there is no attach verdict: stored chips show
    /// unchanged (no derived ones, nothing hidden).
    #[gpui::test]
    async fn thread_badges_before_any_poll_show_stored_chips(cx: &mut gpui::TestAppContext) {
        let db = db::kvp::KeyValueStore::open_test_db("autobadge_before_poll").await;
        let restore = cx.update(|cx| {
            let restore = TerminalRestoreStore::init_with_db(db, cx);
            TerminalAttention::init(cx);
            restore
        });
        restore.update(cx, |store, cx| {
            store.set_badges("t1", badges_of(&["bg", "opus", "mine"]), cx)
        });
        assert_eq!(
            cx.update(|cx| thread_badges("t1", cx)),
            badges_of(&["bg", "opus", "mine"])
        );
        assert!(cx.update(|cx| thread_badges("other", cx)).is_empty());
    }

    // ---- CPZED-BADGE-HEAL: badges follow the resumed session. All of these
    // use a temp HOME (lifecycle config) and a temp jobs dir, never ~/.claude.

    fn install_config(cx: &mut gpui::TestAppContext, json: &str) -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        let path = crate::lifecycle_config::config_path(home.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, json).unwrap();
        cx.update(|cx| crate::lifecycle_config::install_for_test(home.path(), cx));
        home
    }

    /// One poll of thread `t1` (attach target `dead0001`) against `agents`.
    async fn poll_heal(
        store: &Entity<TerminalAttention>,
        jobs: &std::path::Path,
        agents: &'static str,
        cx: &mut gpui::AsyncApp,
    ) {
        let threads = AttachThreads {
            local: [("t1".to_string(), "dead0001".to_string())].into(),
            remote: BTreeSet::new(),
            typed: [("t1".to_string(), "dead0001".to_string())].into(),
        };
        let probe: ForegroundProbe = Some(Box::new(|| {
            Some(vec!["claude".into(), "attach".into(), "dead0001".into()])
        }));
        poll_threads(
            store,
            threads,
            vec![("t1".to_string(), probe)],
            Some(jobs.to_path_buf()),
            move || Some(agents.to_string()),
            cx,
        )
        .await
    }

    /// `--agent-close-stale` closes on the age of a mark: an empty, failed or
    /// garbled agents list restarts it (the mark stays), so a partial list
    /// after a daemon restart starts from zero. Temp HOME, temp jobs dir,
    /// fake `claude agents --json`.
    #[gpui::test]
    async fn mark_age_only_accumulates_while_the_agents_list_is_usable(
        cx: &mut gpui::TestAppContext,
    ) {
        const OTHERS: &str = r#"[{"id":"aaaa1111","state":"working"}]"#;
        let _home = install_config(cx, r#"{"version":1}"#);
        let db = db::kvp::KeyValueStore::open_test_db("w4b_mark_age").await;
        let (restore, store) = cx.update(|cx| {
            (
                TerminalRestoreStore::init_with_db(db, cx),
                TerminalAttention::init(cx),
            )
        });
        let jobs = tempfile::tempdir().unwrap();
        write_job(jobs.path(), "dead0001", r#"{"state":"done"}"#);

        async fn poll(
            store: &Entity<TerminalAttention>,
            jobs: &std::path::Path,
            agents: Option<&'static str>,
            cx: &mut gpui::TestAppContext,
        ) -> Option<std::time::Duration> {
            let threads = AttachThreads {
                local: [("t1".to_string(), "dead0001".to_string())].into(),
                ..Default::default()
            };
            poll_threads(
                store,
                threads,
                Vec::new(),
                Some(jobs.to_path_buf()),
                move || agents.map(str::to_string),
                &mut cx.to_async(),
            )
            .await;
            cx.run_until_parked();
            let now = cx.executor().now();
            store.read_with(cx, |store, _| store.lifecycle().marked_for("t1", now))
        }
        let wait = |cx: &mut gpui::TestAppContext, seconds| {
            cx.executor()
                .advance_clock(std::time::Duration::from_secs(seconds));
        };
        let jobs = jobs.path();
        let limit = std::time::Duration::from_secs(120);

        // Steady usable lists: the age accumulates once the mark is shown.
        for _ in 0..2 {
            poll(&store, jobs, Some(OTHERS), cx).await;
        }
        wait(cx, 100);
        assert!(poll(&store, jobs, Some(OTHERS), cx).await >= Some(limit * 5 / 6));

        for outage in [Some("[]"), None, Some("{}")] {
            assert_eq!(poll(&store, jobs, outage, cx).await, None, "{outage:?}");
            assert!(restore.read_with(cx, |store, _| store.state("t1").stale));
            wait(cx, 300);
            assert_eq!(poll(&store, jobs, outage, cx).await, None, "{outage:?}");

            // Back with a partial list: nothing of the outage counts.
            assert!(poll(&store, jobs, Some(OTHERS), cx).await < Some(limit / 2));
            wait(cx, 121);
            assert!(poll(&store, jobs, Some(OTHERS), cx).await >= Some(limit));
        }
    }

    const DEAD_JOB: &str = r#"{"state":"stopped","name":"mgr","sessionId":"S1","template":"bg","respawnFlags":["--model","opus"]}"#;

    fn badges_now(store: &Entity<TerminalAttention>, cx: &mut gpui::TestAppContext) -> Vec<String> {
        store.read_with(cx, |s, _| s.derived_badges("t1"))
    }

    #[gpui::test]
    async fn heal_follows_resume_link_then_name_and_updates_on_id_change(
        cx: &mut gpui::TestAppContext,
    ) {
        let _home = install_config(cx, r#"{"version":1}"#);
        let store = cx.update(|cx| TerminalAttention::init(cx));
        let jobs = tempfile::tempdir().unwrap();
        let mut async_cx = cx.to_async();
        write_job(jobs.path(), "dead0001", DEAD_JOB);
        // Resumed copy, linked by resumeSessionId.
        write_job(
            jobs.path(),
            "link0002",
            r#"{"state":"working","name":"other","resumeSessionId":"S1","template":"bg","respawnFlags":["--model","sonnet"],"updatedAt":"2026-12-06T10:00:00Z"}"#,
        );
        poll_heal(&store, jobs.path(), "[]", &mut async_cx).await;
        assert_eq!(badges_now(&store, cx), badges_of(&["sonnet", "bg"]));
        // The user resumes again: a newer copy by name suffix wins the next
        // poll only when no link exists; remove the link, add " (2)".
        std::fs::remove_dir_all(jobs.path().join("link0002")).unwrap();
        write_job(
            jobs.path(),
            "copy0003",
            r#"{"state":"working","name":"mgr (2)","template":"fg","respawnFlags":["--model","haiku"],"updatedAt":"2026-12-06T11:00:00Z"}"#,
        );
        poll_heal(&store, jobs.path(), "[]", &mut async_cx).await;
        assert_eq!(badges_now(&store, cx), badges_of(&["haiku", "fg"]));
        // Two same-name candidates: newest wins.
        write_job(
            jobs.path(),
            "same0004",
            r#"{"state":"working","name":"mgr","template":"bg","respawnFlags":["--model","fable"],"updatedAt":"2026-12-06T12:00:00Z"}"#,
        );
        poll_heal(&store, jobs.path(), "[]", &mut async_cx).await;
        assert_eq!(badges_now(&store, cx), badges_of(&["fable", "bg"]));
    }

    #[gpui::test]
    async fn heal_keeps_last_badges_for_grace_polls_then_clears(cx: &mut gpui::TestAppContext) {
        let _home = install_config(cx, r#"{"version":1,"badges":{"grace_polls":2}}"#);
        let store = cx.update(|cx| TerminalAttention::init(cx));
        let jobs = tempfile::tempdir().unwrap();
        let mut async_cx = cx.to_async();
        // Live target first.
        write_job(
            jobs.path(),
            "dead0001",
            r#"{"state":"working","name":"mgr","template":"bg","respawnFlags":["--model","opus"]}"#,
        );
        const LIVE: &str = r#"[{"id":"dead0001","sessionId":"x","name":"mgr","state":"working"}]"#;
        poll_heal(&store, jobs.path(), LIVE, &mut async_cx).await;
        assert_eq!(badges_now(&store, cx), badges_of(&["opus", "bg"]));
        // The session becomes interactive: no job, nothing live, no successor.
        std::fs::remove_dir_all(jobs.path().join("dead0001")).unwrap();
        poll_heal(&store, jobs.path(), "[]", &mut async_cx).await;
        assert_eq!(badges_now(&store, cx), badges_of(&["opus", "bg"]));
        poll_heal(&store, jobs.path(), "[]", &mut async_cx).await;
        assert_eq!(badges_now(&store, cx), badges_of(&["opus", "bg"]));
        poll_heal(&store, jobs.path(), "[]", &mut async_cx).await;
        assert!(badges_now(&store, cx).is_empty());
    }

    #[gpui::test]
    async fn heal_leaves_a_live_target_alone(cx: &mut gpui::TestAppContext) {
        let _home = install_config(cx, r#"{"version":1}"#);
        let store = cx.update(|cx| TerminalAttention::init(cx));
        let jobs = tempfile::tempdir().unwrap();
        let mut async_cx = cx.to_async();
        write_job(
            jobs.path(),
            "dead0001",
            r#"{"state":"working","name":"mgr","template":"bg","respawnFlags":["--model","opus"]}"#,
        );
        write_job(
            jobs.path(),
            "newer002",
            r#"{"state":"working","name":"mgr (2)","template":"fg","respawnFlags":["--model","haiku"],"updatedAt":"2099-01-01T00:00:00Z"}"#,
        );
        const LIVE: &str = r#"[{"id":"dead0001","sessionId":"x","name":"mgr","state":"working"}]"#;
        poll_heal(&store, jobs.path(), LIVE, &mut async_cx).await;
        assert_eq!(badges_now(&store, cx), badges_of(&["opus", "bg"]));
    }

    #[gpui::test]
    async fn heal_false_keeps_the_old_behaviour(cx: &mut gpui::TestAppContext) {
        let _home = install_config(
            cx,
            r#"{"version":1,"badges":{"heal":false,"grace_polls":0}}"#,
        );
        let store = cx.update(|cx| TerminalAttention::init(cx));
        let jobs = tempfile::tempdir().unwrap();
        let mut async_cx = cx.to_async();
        write_job(jobs.path(), "dead0001", DEAD_JOB);
        write_job(
            jobs.path(),
            "link0002",
            r#"{"state":"working","name":"mgr (2)","resumeSessionId":"S1","template":"fg"}"#,
        );
        const LIVE: &str = r#"[{"id":"dead0001","sessionId":"x","name":"mgr","state":"working"}]"#;
        poll_heal(&store, jobs.path(), LIVE, &mut async_cx).await;
        // The target's own file (even though stopped) is used, no successor.
        assert_eq!(badges_now(&store, cx), badges_of(&["opus", "bg"]));
        // File gone: kept forever, never cleared.
        std::fs::remove_dir_all(jobs.path().join("dead0001")).unwrap();
        for _ in 0..3 {
            poll_heal(&store, jobs.path(), LIVE, &mut async_cx).await;
        }
        assert_eq!(badges_now(&store, cx), badges_of(&["opus", "bg"]));
    }

    /// `done` is a live idle session: a done target with an intact job file
    /// keeps its own badges, even with a newer same-name job around.
    #[gpui::test]
    async fn heal_leaves_a_done_target_alone(cx: &mut gpui::TestAppContext) {
        let _home = install_config(cx, r#"{"version":1,"badges":{"grace_polls":0}}"#);
        let store = cx.update(|cx| TerminalAttention::init(cx));
        let jobs = tempfile::tempdir().unwrap();
        let mut async_cx = cx.to_async();
        write_job(
            jobs.path(),
            "dead0001",
            r#"{"state":"done","name":"mgr","sessionId":"S1","resumeSessionId":"S1","template":"bg","respawnFlags":["--model","opus"]}"#,
        );
        write_job(
            jobs.path(),
            "newer002",
            r#"{"state":"done","name":"mgr (2)","sessionId":"S2","resumeSessionId":"S2","template":"fg","respawnFlags":["--model","haiku"],"updatedAt":"2099-01-01T00:00:00Z"}"#,
        );
        const LIVE: &str = r#"[{"id":"dead0001","sessionId":"S1","name":"mgr","state":"done"}]"#;
        for _ in 0..3 {
            poll_heal(&store, jobs.path(), LIVE, &mut async_cx).await;
            assert_eq!(badges_now(&store, cx), badges_of(&["opus", "bg"]));
        }
    }

    // ---- titles.follow_session_name. Temp HOME, temp jobs dir, in-memory store.

    fn titled_thread(
        title: &str,
        custom: Option<&str>,
        cx: &mut gpui::TestAppContext,
    ) -> (String, crate::agent_panel::TerminalId) {
        use crate::terminal_thread_metadata_store::{
            TerminalThreadMetadata, TerminalThreadMetadataStore,
        };
        cx.update(|cx| TerminalThreadMetadataStore::init_global(cx));
        cx.run_until_parked();
        let metadata = TerminalThreadMetadata {
            terminal_id: crate::agent_panel::TerminalId::new(),
            title: title.to_string().into(),
            custom_title: custom.map(|c| c.to_string().into()),
            created_at: chrono::Utc::now(),
            worktree_paths: Default::default(),
            remote_connection: None,
            working_directory: None,
        };
        let id = metadata.terminal_id;
        cx.update(|cx| {
            TerminalThreadMetadataStore::global(cx).update(cx, |store, cx| store.save(metadata, cx))
        });
        (id.to_key_string(), id)
    }

    fn custom_title_of(
        id: crate::agent_panel::TerminalId,
        cx: &mut gpui::TestAppContext,
    ) -> Option<String> {
        cx.update(|cx| {
            crate::terminal_thread_metadata_store::TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(id)
                .and_then(|m| m.custom_title.as_ref().map(|t| t.to_string()))
        })
    }

    async fn poll_name(
        store: &Entity<TerminalAttention>,
        thread: &str,
        jobs: &std::path::Path,
        cx: &mut gpui::AsyncApp,
    ) {
        const LIVE: &str = r#"[{"id":"mgr00001","sessionId":"S1","name":"x","state":"working"}]"#;
        let threads = AttachThreads {
            local: [(thread.to_string(), "mgr00001".to_string())].into(),
            remote: BTreeSet::new(),
            typed: [(thread.to_string(), "mgr00001".to_string())].into(),
        };
        let probe: ForegroundProbe = Some(Box::new(|| {
            Some(vec!["claude".into(), "attach".into(), "mgr00001".into()])
        }));
        poll_threads(
            store,
            threads,
            vec![(thread.to_string(), probe)],
            Some(jobs.to_path_buf()),
            move || Some(LIVE.to_string()),
            cx,
        )
        .await
    }

    fn name_job(name: &str) -> String {
        format!(r#"{{"state":"working","name":"{name}","sessionId":"S1"}}"#)
    }

    #[gpui::test]
    async fn session_rename_moves_an_uncustomised_thread_title(cx: &mut gpui::TestAppContext) {
        let _home = install_config(cx, r#"{"version":1,"titles":{"follow_session_name":true}}"#);
        let store = cx.update(|cx| TerminalAttention::init(cx));
        let jobs = tempfile::tempdir().unwrap();
        let mut async_cx = cx.to_async();
        let (thread, id) = titled_thread("claude", Some("mgr"), cx);
        write_job(jobs.path(), "mgr00001", &name_job("mgr"));
        // First poll only records the name.
        poll_name(&store, &thread, jobs.path(), &mut async_cx).await;
        assert_eq!(custom_title_of(id, cx).as_deref(), Some("mgr"));
        // Rename: followed within one poll.
        write_job(jobs.path(), "mgr00001", &name_job("mgr-core"));
        poll_name(&store, &thread, jobs.path(), &mut async_cx).await;
        assert_eq!(custom_title_of(id, cx).as_deref(), Some("mgr-core"));
        // Garbled and missing state.json: no change.
        write_job(jobs.path(), "mgr00001", "{garbage");
        poll_name(&store, &thread, jobs.path(), &mut async_cx).await;
        assert_eq!(custom_title_of(id, cx).as_deref(), Some("mgr-core"));
        std::fs::remove_dir_all(jobs.path().join("mgr00001")).unwrap();
        poll_name(&store, &thread, jobs.path(), &mut async_cx).await;
        assert_eq!(custom_title_of(id, cx).as_deref(), Some("mgr-core"));
    }

    /// A poll that reads no name (missing, then torn state.json) must not make
    /// the next read look like first sight.
    #[gpui::test]
    async fn rename_across_unreadable_polls_is_still_followed(cx: &mut gpui::TestAppContext) {
        let _home = install_config(cx, r#"{"version":1}"#);
        let store = cx.update(|cx| TerminalAttention::init(cx));
        let jobs = tempfile::tempdir().unwrap();
        let mut async_cx = cx.to_async();
        let (thread, id) = titled_thread("claude", Some("mgr"), cx);
        write_job(jobs.path(), "mgr00001", &name_job("mgr"));
        poll_name(&store, &thread, jobs.path(), &mut async_cx).await;
        std::fs::remove_dir_all(jobs.path().join("mgr00001")).unwrap();
        poll_name(&store, &thread, jobs.path(), &mut async_cx).await;
        write_job(jobs.path(), "mgr00001", "{torn");
        poll_name(&store, &thread, jobs.path(), &mut async_cx).await;
        write_job(jobs.path(), "mgr00001", &name_job("mgr-core"));
        poll_name(&store, &thread, jobs.path(), &mut async_cx).await;
        assert_eq!(custom_title_of(id, cx).as_deref(), Some("mgr-core"));
    }

    #[gpui::test]
    async fn a_user_customised_thread_title_stays(cx: &mut gpui::TestAppContext) {
        let _home = install_config(cx, r#"{"version":1}"#);
        let store = cx.update(|cx| TerminalAttention::init(cx));
        let jobs = tempfile::tempdir().unwrap();
        let mut async_cx = cx.to_async();
        let (thread, id) = titled_thread("claude", Some("my own title"), cx);
        write_job(jobs.path(), "mgr00001", &name_job("mgr"));
        poll_name(&store, &thread, jobs.path(), &mut async_cx).await;
        write_job(jobs.path(), "mgr00001", &name_job("mgr-core"));
        poll_name(&store, &thread, jobs.path(), &mut async_cx).await;
        assert_eq!(custom_title_of(id, cx).as_deref(), Some("my own title"));
    }

    #[gpui::test]
    async fn follow_false_keeps_the_old_behaviour(cx: &mut gpui::TestAppContext) {
        let _home = install_config(
            cx,
            r#"{"version":1,"titles":{"follow_session_name":false}}"#,
        );
        let store = cx.update(|cx| TerminalAttention::init(cx));
        let jobs = tempfile::tempdir().unwrap();
        let mut async_cx = cx.to_async();
        let (thread, id) = titled_thread("claude", Some("mgr"), cx);
        write_job(jobs.path(), "mgr00001", &name_job("mgr"));
        poll_name(&store, &thread, jobs.path(), &mut async_cx).await;
        write_job(jobs.path(), "mgr00001", &name_job("mgr-core"));
        poll_name(&store, &thread, jobs.path(), &mut async_cx).await;
        assert_eq!(custom_title_of(id, cx).as_deref(), Some("mgr"));
    }
}

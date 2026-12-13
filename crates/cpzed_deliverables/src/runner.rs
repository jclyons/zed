//! CPZed: the provider runner. Runs the collector through the login shell in the
//! background, one run at a time, killed after a timeout, with its output capped.
//! The policy (`RefreshGate`) decides WHEN a run may start; nothing here runs
//! while the panel is hidden.

use std::time::{Duration, Instant};

use futures::{AsyncReadExt as _, FutureExt as _, select_biased};

pub const RUN_TIMEOUT: Duration = Duration::from_secs(10);
pub const OUTPUT_CAP: usize = 1024 * 1024;
pub const AUTO_REFRESH: Duration = Duration::from_secs(60);
pub const REFRESH_FLOOR: Duration = Duration::from_secs(30);

/// What to run: a program and its arguments (never a shell string we build from data).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderSpec {
    pub program: String,
    pub args: Vec<String>,
}

impl ProviderSpec {
    /// The real provider: the installed collector through a login shell, so PATH
    /// has `~/.local/bin` (the same way `terminal_restore` finds `claude`).
    pub fn collector(project: &str) -> Self {
        Self {
            program: "zsh".into(),
            args: vec![
                "-lc".into(),
                format!("cpzed-deliverables tree --project {project} --all --json"),
            ],
        }
    }
}

impl ProviderSpec {
    /// The collector scoped to `sessions` (union, deduped by the collector). Ids are
    /// validated by `scope::session_ids`; any that is not is dropped here too, so no
    /// caller can put anything but a plain token on the shell line.
    pub fn thread(project: &str, sessions: &[String]) -> Self {
        let sessions: String = sessions
            .iter()
            .filter(|id| crate::scope::is_valid_session_id(id))
            .map(|id| format!(" --session {id}"))
            .collect();
        Self {
            program: "zsh".into(),
            args: vec![
                "-lc".into(),
                format!("cpzed-deliverables tree --project {project}{sessions} --json"),
            ],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunError {
    Spawn(String),
    TimedOut,
    TooLarge,
    Failed(String),
    NotUtf8,
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(why) => write!(f, "could not start the collector: {why}"),
            Self::TimedOut => write!(
                f,
                "the collector took longer than {}s",
                RUN_TIMEOUT.as_secs()
            ),
            Self::TooLarge => write!(f, "the collector printed more than {} bytes", OUTPUT_CAP),
            Self::Failed(why) => write!(f, "the collector failed: {why}"),
            Self::NotUtf8 => write!(f, "the collector output is not UTF-8"),
        }
    }
}

/// Runs `spec` once: stdout read up to `cap` bytes, the process killed when it
/// outlives `timeout` or prints more than `cap`.
#[allow(
    clippy::disallowed_methods,
    reason = "the deadline is real wall time for a real subprocess, not test-scheduler time"
)]
pub async fn run_provider(
    spec: &ProviderSpec,
    timeout: Duration,
    cap: usize,
) -> Result<String, RunError> {
    let mut command = util::command::new_command(&spec.program);
    command
        .args(&spec.args)
        .stdin(util::command::Stdio::null())
        .stdout(util::command::Stdio::piped())
        .stderr(util::command::Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|error| RunError::Spawn(error.to_string()))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| RunError::Spawn("no stdout".into()))?;
    let mut stderr = child.stderr.take();

    let mut bytes = Vec::new();
    let read = async {
        let mut limited = (&mut stdout).take(cap as u64 + 1);
        limited.read_to_end(&mut bytes).await
    }
    .fuse();
    let mut timer = smol::Timer::after(timeout).fuse();
    futures::pin_mut!(read);
    let outcome = select_biased! {
        result = read => Some(result),
        _ = timer => None,
    };
    match outcome {
        None => {
            child.kill().ok();
            return Err(RunError::TimedOut);
        }
        Some(Err(error)) => {
            child.kill().ok();
            return Err(RunError::Failed(error.to_string()));
        }
        Some(Ok(_)) => {}
    }
    if bytes.len() > cap {
        child.kill().ok();
        return Err(RunError::TooLarge);
    }
    // stdout is closed: the child is done or about to be. Bound the wait for the status too.
    let waited = {
        let mut timer = smol::Timer::after(timeout).fuse();
        let mut status = std::pin::pin!(child.status().fuse());
        select_biased! {
            status = status => Some(status),
            _ = timer => None,
        }
    };
    let status = match waited {
        Some(status) => status.map_err(|error| RunError::Failed(error.to_string()))?,
        None => {
            child.kill().ok();
            return Err(RunError::TimedOut);
        }
    };
    if !status.success() {
        let mut why = String::new();
        if let Some(stderr) = stderr.as_mut() {
            let mut limited = stderr.take(512);
            let mut raw = Vec::new();
            limited.read_to_end(&mut raw).await.ok();
            why = String::from_utf8_lossy(&raw).trim().to_string();
        }
        if why.is_empty() {
            why = format!("exit {status}");
        }
        return Err(RunError::Failed(why));
    }
    String::from_utf8(bytes).map_err(|_| RunError::NotUtf8)
}

/// Decides when a provider run may start. Pure, so the "nothing while hidden",
/// "one at a time" and "floor" rules are unit tests. The floor is kept per scope:
/// a thread view's fetch never delays or stands in for the global tree's.
#[derive(Debug)]
pub struct RefreshGate<K = ()> {
    visible: bool,
    running: bool,
    last_started: std::collections::HashMap<K, Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    /// The panel became visible, or switched to a view.
    Shown,
    /// The 60 s tick.
    Tick,
    /// The Refresh button.
    Manual,
}

impl<K> Default for RefreshGate<K> {
    fn default() -> Self {
        Self {
            visible: false,
            running: false,
            last_started: Default::default(),
        }
    }
}

impl<K: std::hash::Hash + Eq + Clone> RefreshGate<K> {
    pub fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    /// Would a run of `scope` be allowed now? (Does not record anything.)
    pub fn allows(&self, trigger: Trigger, scope: &K, now: Instant) -> bool {
        if !self.visible || self.running {
            return false;
        }
        let since = self
            .last_started
            .get(scope)
            .map(|started| now.saturating_duration_since(*started));
        match trigger {
            Trigger::Shown | Trigger::Manual => since.is_none_or(|since| since >= REFRESH_FLOOR),
            Trigger::Tick => since.is_none_or(|since| since >= AUTO_REFRESH),
        }
    }

    /// Begins one run that covers `scopes` (the caller checked `allows` for each).
    pub fn start(&mut self, scopes: &[K], now: Instant) {
        self.running = true;
        for scope in scopes {
            self.last_started.insert(scope.clone(), now);
        }
    }

    /// True (and the run is recorded) when a run of `scope` may start now.
    #[cfg(test)]
    pub fn try_start(&mut self, trigger: Trigger, scope: &K, now: Instant) -> bool {
        let allowed = self.allows(trigger, scope, now);
        if allowed {
            self.start(std::slice::from_ref(scope), now);
        }
        allowed
    }

    pub fn finish(&mut self) {
        self.running = false;
    }

    /// Forget a scope nobody shows any more.
    pub fn forget(&mut self, scope: &K) {
        self.last_started.remove(scope);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    // Every test below runs `/bin/sh` scripts written inside a fresh temp dir:
    // no home directory, keychain or real CPZed data is touched.
    fn script(body: &str) -> (std::path::PathBuf, ProviderSpec) {
        let dir = std::env::temp_dir().join(format!(
            "cpzed-deliv-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("provider.sh");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let spec = ProviderSpec {
            program: path.display().to_string(),
            args: vec![],
        };
        (dir, spec)
    }

    #[test]
    fn collector_spec_goes_through_the_login_shell() {
        let spec = ProviderSpec::collector("cpzed");
        assert_eq!(spec.program, "zsh");
        assert_eq!(spec.args[0], "-lc");
        assert_eq!(
            spec.args[1],
            "cpzed-deliverables tree --project cpzed --all --json"
        );
    }

    #[test]
    fn a_normal_run_returns_stdout() {
        let (dir, spec) = script("printf '{\"version\":2}'");
        let out = smol::block_on(run_provider(&spec, Duration::from_secs(5), 1000));
        std::fs::remove_dir_all(dir).ok();
        assert_eq!(out.as_deref(), Ok("{\"version\":2}"));
    }

    #[test]
    fn a_hung_provider_is_killed_at_the_timeout() {
        let (dir, spec) = script("sleep 30");
        let started = Instant::now();
        let out = smol::block_on(run_provider(&spec, Duration::from_millis(300), 1000));
        std::fs::remove_dir_all(dir).ok();
        assert_eq!(out, Err(RunError::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn output_over_the_cap_is_rejected() {
        let (dir, spec) = script("yes x | head -c 5000");
        let out = smol::block_on(run_provider(&spec, Duration::from_secs(5), 100));
        std::fs::remove_dir_all(dir).ok();
        assert_eq!(out, Err(RunError::TooLarge));
    }

    #[test]
    fn a_failing_provider_reports_its_stderr() {
        let (dir, spec) = script("echo boom >&2; exit 3");
        let out = smol::block_on(run_provider(&spec, Duration::from_secs(5), 1000));
        std::fs::remove_dir_all(dir).ok();
        assert_eq!(out, Err(RunError::Failed("boom".into())));
    }

    #[test]
    fn a_missing_program_is_a_spawn_error() {
        let spec = ProviderSpec {
            program: "/nonexistent/cpzed-deliverables-test".into(),
            args: vec![],
        };
        let out = smol::block_on(run_provider(&spec, Duration::from_secs(1), 10));
        assert!(matches!(out, Err(RunError::Spawn(_))), "{out:?}");
    }

    #[test]
    fn nothing_starts_while_hidden() {
        let mut gate = RefreshGate::<()>::default();
        let now = Instant::now();
        for trigger in [Trigger::Shown, Trigger::Tick, Trigger::Manual] {
            assert!(!gate.try_start(trigger, &(), now));
        }
        assert!(!gate.is_running());
    }

    #[test]
    fn shown_starts_one_run_and_only_one_at_a_time() {
        let mut gate = RefreshGate::<()>::default();
        gate.set_visible(true);
        let now = Instant::now();
        assert!(gate.try_start(Trigger::Shown, &(), now));
        assert!(!gate.try_start(Trigger::Manual, &(), now + Duration::from_secs(100)));
        gate.finish();
        assert!(gate.try_start(Trigger::Manual, &(), now + Duration::from_secs(100)));
    }

    #[test]
    fn manual_refresh_has_a_floor_and_the_tick_waits_sixty_seconds() {
        let mut gate = RefreshGate::<()>::default();
        gate.set_visible(true);
        let t0 = Instant::now();
        assert!(gate.try_start(Trigger::Shown, &(), t0));
        gate.finish();
        assert!(!gate.try_start(Trigger::Manual, &(), t0 + Duration::from_secs(29)));
        assert!(gate.try_start(Trigger::Manual, &(), t0 + Duration::from_secs(30)));
        gate.finish();
        assert!(!gate.try_start(Trigger::Tick, &(), t0 + Duration::from_secs(89)));
        assert!(gate.try_start(Trigger::Tick, &(), t0 + Duration::from_secs(90)));
    }

    #[test]
    fn the_floor_is_per_scope() {
        let mut gate = RefreshGate::<&str>::default();
        gate.set_visible(true);
        let t0 = Instant::now();
        assert!(gate.try_start(Trigger::Shown, &"global", t0));
        gate.finish();
        // A different scope is not held back by the global fetch...
        assert!(gate.try_start(Trigger::Shown, &"thread", t0 + Duration::from_secs(1)));
        gate.finish();
        // ...but each keeps its own floor.
        assert!(!gate.try_start(Trigger::Manual, &"global", t0 + Duration::from_secs(10)));
        assert!(!gate.try_start(Trigger::Manual, &"thread", t0 + Duration::from_secs(10)));
        assert!(gate.try_start(Trigger::Manual, &"global", t0 + Duration::from_secs(31)));
    }

    #[test]
    fn hiding_and_showing_again_within_the_floor_does_not_respawn() {
        let mut gate = RefreshGate::<()>::default();
        gate.set_visible(true);
        let t0 = Instant::now();
        assert!(gate.try_start(Trigger::Shown, &(), t0));
        gate.finish();
        gate.set_visible(false);
        gate.set_visible(true);
        assert!(!gate.try_start(Trigger::Shown, &(), t0 + Duration::from_secs(5)));
        assert!(gate.try_start(Trigger::Shown, &(), t0 + Duration::from_secs(31)));
    }
}

//! CPZed: the provider runner. Runs the collector through the login shell in the
//! background, one run at a time, killed after a timeout, with its output capped.
//! The policy (`RefreshGate`) decides WHEN a run may start; nothing here runs
//! while the panel is hidden.

use std::time::{Duration, Instant};

use futures::{AsyncReadExt as _, FutureExt as _, select_biased};

pub const RUN_TIMEOUT: Duration = Duration::from_secs(10);
/// A remote run ends by itself below the panel's 10 s kill, so a hanging ssh is a
/// clean `Slow` result rather than a killed run.
pub const REMOTE_BUDGET: Duration = Duration::from_secs(8);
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

impl ProviderSpec {
    /// The collector on `host` over ssh (D4): never prompts (`BatchMode`), gives up
    /// connecting after 3 s, and runs through a login shell there so
    /// `~/.local/bin` is on PATH. `sessions` empty means the whole tree (`--all`).
    /// `host` and every id are validated; anything else is dropped.
    pub fn remote(host: &str, project: &str, sessions: &[String]) -> Self {
        Self::remote_via("ssh", host, project, sessions)
    }

    /// Like [`Self::remote`] with the ssh program named (a fake in tests).
    pub fn remote_via(ssh: &str, host: &str, project: &str, sessions: &[String]) -> Self {
        let scope: String = if sessions.is_empty() {
            " --all".into()
        } else {
            sessions
                .iter()
                .filter(|id| crate::scope::is_valid_session_id(id))
                .map(|id| format!(" --session {id}"))
                .collect()
        };
        // The project goes into a remote shell string: a plain token only.
        let project = if !project.is_empty()
            && project
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            project
        } else {
            "invalid-project"
        };
        // `host` is a target key: the host plus the thread's connection options.
        let (host, options) = if crate::remote::is_valid_host(host) {
            (
                crate::remote::target_host(host),
                crate::remote::target_options(host),
            )
        } else {
            // Never reaches ssh as an option or a shell word.
            ("invalid-host.invalid", Vec::new())
        };
        // BatchMode and ConnectTimeout come first: ssh keeps the first value it sees.
        let mut args: Vec<String> = vec![
            "-o".into(),
            "BatchMode=yes".into(),
            "-o".into(),
            "ConnectTimeout=3".into(),
        ];
        args.extend(options);
        args.push(host.into());
        args.push(format!(
            "zsh -lc 'cpzed-deliverables tree --project {project}{scope} --json'"
        ));
        Self {
            program: ssh.into(),
            args,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunError {
    /// ssh reached nothing in time: `host` is slow or the network is (no answer within
    /// the run limit), as opposed to refusing or failing the connection.
    Slow(String),
    /// ssh could not reach `host` (connect/auth failure, exit 255, or no answer in time).
    Unreachable(String),
    Spawn(String),
    TimedOut,
    TooLarge,
    Failed(String),
    NotUtf8,
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Slow(host) => write!(
                f,
                "Studio slow ({} did not answer in {}s)",
                crate::remote::target_host(host),
                REMOTE_BUDGET.as_secs()
            ),
            Self::Unreachable(host) => write!(
                f,
                "Studio unreachable ({})",
                crate::remote::target_host(host)
            ),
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
pub async fn run_provider(
    spec: &ProviderSpec,
    timeout: Duration,
    cap: usize,
) -> Result<String, RunError> {
    run_coded(spec, timeout, cap)
        .await
        .map_err(|(error, _)| error)
}

/// Runs the collector on `host` over ssh. A connection failure (ssh's exit 255), a
/// missing ssh, or no answer in time is `Unreachable(host)`; any other failure is the
/// collector's own and reported as such; no answer in time is `Slow(host)`.
pub async fn run_remote(
    host: &str,
    spec: &ProviderSpec,
    timeout: Duration,
    cap: usize,
) -> Result<String, RunError> {
    match run_coded(spec, timeout.min(REMOTE_BUDGET), cap).await {
        Ok(text) => Ok(text),
        Err((RunError::TimedOut, _)) => Err(RunError::Slow(host.to_string())),
        Err((RunError::Spawn(_), _)) | Err((_, Some(255))) => {
            Err(RunError::Unreachable(host.to_string()))
        }
        Err((error, _)) => Err(error),
    }
}

/// One collector run per host group, concurrently (so the whole set finishes within
/// one `timeout`), their trees merged. Any group failing fails the set (the caller
/// then keeps its cached copy and shows the banner); a remote failure is reported in
/// preference to a local one.
pub async fn run_groups(
    groups: Vec<(Option<String>, ProviderSpec)>,
    timeout: Duration,
    cap: usize,
) -> Result<String, RunError> {
    let runs = groups.into_iter().map(|(host, spec)| async move {
        match host {
            Some(host) => run_remote(&host, &spec, timeout, cap).await,
            None => run_provider(&spec, timeout, cap).await,
        }
    });
    let results = futures::future::join_all(runs).await;
    let mut texts = Vec::new();
    let mut failure: Option<RunError> = None;
    for result in results {
        match result {
            Ok(text) => texts.push(text),
            Err(error) => {
                let remote = matches!(error, RunError::Unreachable(_) | RunError::Slow(_));
                if failure.is_none() || remote {
                    failure = Some(error);
                }
            }
        }
    }
    if let Some(error) = failure {
        return Err(error);
    }
    match texts.len() {
        0 => Err(RunError::Failed("nothing to run".into())),
        1 => Ok(texts.remove(0)),
        _ => crate::remote::merge_trees(&texts).map_err(RunError::Failed),
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "the deadline is real wall time for a real subprocess, not test-scheduler time"
)]
async fn run_coded(
    spec: &ProviderSpec,
    timeout: Duration,
    cap: usize,
) -> Result<String, (RunError, Option<i32>)> {
    let mut command = util::command::new_command(&spec.program);
    command
        .args(&spec.args)
        .stdin(util::command::Stdio::null())
        .stdout(util::command::Stdio::piped())
        .stderr(util::command::Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|error| (RunError::Spawn(error.to_string()), None))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| (RunError::Spawn("no stdout".into()), None))?;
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
            return Err((RunError::TimedOut, None));
        }
        Some(Err(error)) => {
            child.kill().ok();
            return Err((RunError::Failed(error.to_string()), None));
        }
        Some(Ok(_)) => {}
    }
    if bytes.len() > cap {
        child.kill().ok();
        return Err((RunError::TooLarge, None));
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
        Some(status) => status.map_err(|error| (RunError::Failed(error.to_string()), None))?,
        None => {
            child.kill().ok();
            return Err((RunError::TimedOut, None));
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
        return Err((RunError::Failed(why), status.code()));
    }
    String::from_utf8(bytes).map_err(|_| (RunError::NotUtf8, None))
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
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "cpzed-deliv-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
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

    /// A fake `ssh` (a /bin/sh script in a temp dir) that records its argv, one per
    /// line, then runs `body`.
    fn fake_ssh(body: &str) -> (std::path::PathBuf, String, std::path::PathBuf) {
        let (dir, spec) = script("");
        let argv = dir.join("argv.txt");
        let ssh = dir.join("ssh");
        std::fs::write(
            &ssh,
            format!(
                "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> '{}'; done\n{body}\n",
                argv.display()
            ),
        )
        .expect("write");
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let program = ssh.display().to_string();
        drop(spec);
        (dir, program, argv)
    }

    #[test]
    fn the_remote_collector_gets_the_exact_ssh_argv_with_every_session_flag() {
        let (dir, ssh, argv) = fake_ssh("printf '{\"version\":2}'");
        let ids: Vec<String> = ["aa11", "bb22", "cc33"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let spec = ProviderSpec::remote_via(&ssh, "studio.local", "cpzed", &ids);
        let out = smol::block_on(run_remote(
            "studio.local",
            &spec,
            Duration::from_secs(5),
            1000,
        ));
        let seen = std::fs::read_to_string(&argv).expect("argv");
        std::fs::remove_dir_all(dir).ok();
        assert_eq!(out.as_deref(), Ok("{\"version\":2}"));
        assert_eq!(
            seen,
            "-o\nBatchMode=yes\n-o\nConnectTimeout=3\nstudio.local\n\
             zsh -lc 'cpzed-deliverables tree --project cpzed --session aa11 --session bb22 \
             --session cc33 --json'\n"
        );
    }

    #[test]
    fn the_threads_connection_options_reach_ssh_after_the_forced_ones() {
        let target = "jclyons@studio\u{1f}-p\u{1f}2222\u{1f}-J\u{1f}jump.example\u{1f}-i\u{1f}~/.ssh/id_x\u{1f}-o\u{1f}User=bob";
        let spec = ProviderSpec::remote_via("ssh", target, "cpzed", &["a1".to_string()]);
        assert_eq!(
            spec.args,
            [
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=3",
                "-p",
                "2222",
                "-J",
                "jump.example",
                "-i",
                "~/.ssh/id_x",
                "-o",
                "User=bob",
                "jclyons@studio",
                "zsh -lc 'cpzed-deliverables tree --project cpzed --session a1 --json'"
            ]
        );
    }

    #[test]
    fn an_unsafe_project_never_reaches_the_remote_shell() {
        let spec = ProviderSpec::remote_via("ssh", "studio", "cpzed; rm -rf ~", &[]);
        assert!(spec.args[5].contains("--project invalid-project --all"));
        assert!(!spec.args[5].contains("rm"));
    }

    #[test]
    fn an_unsafe_host_or_id_never_reaches_ssh() {
        let ids = vec!["ok1".to_string(), "x'; rm -rf ~; '".to_string()];
        let spec = ProviderSpec::remote_via("ssh", "-oProxyCommand=evil", "cpzed", &ids);
        assert_eq!(spec.args[4], "invalid-host.invalid");
        assert!(spec.args[5].contains("--session ok1 --json"));
        assert!(!spec.args[5].contains("rm"));
    }

    #[test]
    fn a_failing_ssh_is_unreachable_and_a_collector_failure_is_not() {
        let (dir, ssh, _) = fake_ssh("echo 'ssh: could not resolve hostname' >&2; exit 255");
        let spec = ProviderSpec::remote_via(&ssh, "studio", "cpzed", &[]);
        let out = smol::block_on(run_remote("studio", &spec, Duration::from_secs(5), 1000));
        std::fs::remove_dir_all(dir).ok();
        assert_eq!(out, Err(RunError::Unreachable("studio".into())));

        let (dir, ssh, _) = fake_ssh("echo 'zsh: command not found' >&2; exit 127");
        let spec = ProviderSpec::remote_via(&ssh, "studio", "cpzed", &[]);
        let out = smol::block_on(run_remote("studio", &spec, Duration::from_secs(5), 1000));
        std::fs::remove_dir_all(dir).ok();
        assert!(matches!(out, Err(RunError::Failed(_))), "{out:?}");
    }

    #[test]
    fn remote_runs_end_below_the_panels_kill() {
        assert!(REMOTE_BUDGET < RUN_TIMEOUT);
    }

    #[test]
    fn a_hanging_ssh_is_slow_within_the_limit() {
        let (dir, ssh, _) = fake_ssh("sleep 30");
        let spec = ProviderSpec::remote_via(&ssh, "studio", "cpzed", &[]);
        let started = Instant::now();
        let out = smol::block_on(run_remote(
            "studio",
            &spec,
            Duration::from_millis(300),
            1000,
        ));
        std::fs::remove_dir_all(dir).ok();
        assert_eq!(out, Err(RunError::Slow("studio".into())));
        assert!(started.elapsed() < RUN_TIMEOUT);
        assert_eq!(
            RunError::Unreachable("studio".into()).to_string(),
            "Studio unreachable (studio)"
        );
        assert!(
            RunError::Slow("studio".into())
                .to_string()
                .starts_with("Studio slow (studio")
        );
    }

    #[test]
    fn a_mixed_run_merges_both_hosts_and_one_failure_fails_the_set() {
        let (dir, local) = script(r#"printf '{"version":2,"workstreams":[{"id":"l"}]}'"#);
        let (dir2, ssh, _) = fake_ssh(r#"printf '{"version":2,"workstreams":[{"id":"r"}]}'"#);
        let remote = ProviderSpec::remote_via(&ssh, "studio", "cpzed", &["a1".to_string()]);
        let groups = vec![(None, local.clone()), (Some("studio".to_string()), remote)];
        let out = smol::block_on(run_groups(groups, Duration::from_secs(5), 10_000)).expect("ok");
        let tree = crate::model::Tree::parse(&out).expect("tree");
        assert_eq!(
            tree.workstreams
                .iter()
                .map(|n| n.id.as_str())
                .collect::<Vec<_>>(),
            ["l", "r"]
        );
        let (dir3, bad, _) = fake_ssh("exit 255");
        let failing = ProviderSpec::remote_via(&bad, "studio", "cpzed", &[]);
        let groups = vec![(None, local), (Some("studio".to_string()), failing)];
        let out = smol::block_on(run_groups(groups, Duration::from_secs(5), 10_000));
        for d in [dir, dir2, dir3] {
            std::fs::remove_dir_all(d).ok();
        }
        assert_eq!(out, Err(RunError::Unreachable("studio".into())));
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

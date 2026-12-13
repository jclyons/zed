//! CPZed: the ONE app-global store behind every Deliverables panel. Panels in
//! background workspaces of a multi-workspace window can stay "active" while
//! hidden, so polling is gated on the set of panels that are actually visible,
//! and the one-at-a-time rule applies to the whole app, not to each panel.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use gpui::{App, AppContext as _, Context, Entity, EntityId, Global, Task};

use crate::model::Tree;
use crate::runner::{
    AUTO_REFRESH, OUTPUT_CAP, ProviderSpec, RUN_TIMEOUT, RefreshGate, RunError, Trigger, run_groups,
};

/// Monotonic clock for the refresh gate (a fake in tests, so the floor is testable).
pub type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// Produces the collector's output (the real one runs a subprocess; tests count calls).
/// The slice is the thread scope: empty means the whole tree (`--all`), otherwise
/// exactly those collector sessions.
pub type Provider =
    Arc<dyn Fn(&[String]) -> BoxFuture<'static, Result<String, RunError>> + Send + Sync>;

pub const PROJECT: &str = "cpzed";

/// The host the whole-tree (`--all`) view runs its collector on: the one machine every
/// ssh-wrapped thread points to (set by the sidebar), `None` on the Studio itself.
static COLLECTOR_HOST: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Sets (or clears) the host of the whole-tree collector run.
pub fn set_collector_host(host: Option<String>) {
    let host = host.filter(|host| crate::remote::is_valid_host(host));
    if let Ok(mut slot) = COLLECTOR_HOST.lock() {
        *slot = host;
    }
}

fn collector_host() -> Option<String> {
    COLLECTOR_HOST.lock().ok().and_then(|slot| slot.clone())
}

/// The collector calls one provider run makes: nothing scoped means the whole tree
/// (on `all_host`, or here); otherwise one call per host the sessions live on.
pub(crate) fn collector_groups(
    project: &str,
    refs: &[String],
    all_host: Option<&str>,
) -> Vec<(Option<String>, ProviderSpec)> {
    if refs.is_empty() {
        return vec![match all_host {
            Some(host) => (
                Some(host.to_string()),
                ProviderSpec::remote(host, project, &[]),
            ),
            None => (None, ProviderSpec::collector(project)),
        }];
    }
    crate::remote::group_by_host(refs)
        .into_iter()
        .map(|(host, ids)| match host {
            Some(host) => {
                let spec = ProviderSpec::remote(&host, project, &ids);
                (Some(host), spec)
            }
            None => (None, ProviderSpec::thread(project, &ids)),
        })
        .collect()
}

pub enum Data {
    Loading,
    Ready(Tree),
    Failed(String),
}

/// What a panel shows: the whole project tree, or the sessions of one thread
/// (its own and its descendants').
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Scope {
    Global,
    Thread(Vec<String>),
}

impl Scope {
    fn sessions(&self) -> &[String] {
        match self {
            Self::Global => &[],
            Self::Thread(ids) => ids,
        }
    }

    /// A thread with no collector sessions has nothing to fetch.
    fn is_empty_thread(&self) -> bool {
        matches!(self, Self::Thread(ids) if ids.is_empty())
    }
}

/// One scope's tree and its own refresh state.
pub struct ScopeData {
    pub data: Data,
    /// The last refresh of THIS scope failed but an older tree is still shown.
    pub refresh_failed: Option<String>,
}

impl Default for ScopeData {
    fn default() -> Self {
        Self {
            data: Data::Loading,
            refresh_failed: None,
        }
    }
}

static LOADING: ScopeData = ScopeData {
    data: Data::Loading,
    refresh_failed: None,
};

pub struct DeliverablesStore {
    provider: Provider,
    clock: Clock,
    gate: RefreshGate<Scope>,
    /// Data per scope, so two panels on two threads (or a thread and the global
    /// view) never render each other's tree.
    scopes: HashMap<Scope, ScopeData>,
    /// Panels that are visible right now.
    visible: HashSet<EntityId>,
    /// The scope each registered panel shows (a panel not listed shows `Global`).
    panel_scope: HashMap<EntityId, Scope>,
    /// A visible panel has drawn since the last run started. Panels in background
    /// workspaces stay `set_active` but never draw, so they cannot keep the poll going.
    rendered: bool,
    run: Option<Task<()>>,
    ticker: Option<Task<()>>,
    /// Starts deferred because a row-chip run was in flight (coalesced, none dropped).
    deferred: Vec<(Trigger, Option<Scope>)>,
    retry: Option<Task<()>>,
}

struct GlobalStore(Entity<DeliverablesStore>);

impl Global for GlobalStore {}

impl DeliverablesStore {
    pub fn collector_provider() -> Provider {
        Arc::new(move |sessions: &[String]| {
            let groups = collector_groups(PROJECT, sessions, collector_host().as_deref());
            Box::pin(async move { run_groups(groups, RUN_TIMEOUT, OUTPUT_CAP).await })
        })
    }

    /// The app-wide store, created on first use with the real collector.
    pub fn global(cx: &mut App) -> Entity<Self> {
        if let Some(store) = cx.try_global::<GlobalStore>() {
            return store.0.clone();
        }
        Self::install(Self::collector_provider(), Arc::new(Instant::now), cx)
    }

    /// Installs the global store (tests install fakes before any panel exists).
    pub fn install(provider: Provider, clock: Clock, cx: &mut App) -> Entity<Self> {
        let store = cx.new(|_| Self {
            provider,
            clock,
            gate: RefreshGate::default(),
            scopes: HashMap::new(),
            visible: HashSet::new(),
            panel_scope: HashMap::new(),
            rendered: false,
            run: None,
            ticker: None,
            deferred: Vec::new(),
            retry: None,
        });
        cx.set_global(GlobalStore(store.clone()));
        store
    }

    pub fn is_running(&self) -> bool {
        self.gate.is_running()
    }

    pub fn try_global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalStore>().map(|g| g.0.clone())
    }

    fn scope_of(&self, panel: EntityId) -> Scope {
        self.panel_scope
            .get(&panel)
            .cloned()
            .unwrap_or(Scope::Global)
    }

    pub fn scope_data(&self, scope: &Scope) -> &ScopeData {
        self.scopes.get(scope).unwrap_or(&LOADING)
    }

    /// A panel switched view (`Global` or one thread's sessions). Each scope keeps its
    /// own data; a scope never fetched is fetched once (ahead of the tick, behind its
    /// own floor), only while a panel is visible and still one run at a time app-wide.
    pub fn set_panel_scope(&mut self, panel: EntityId, scope: Scope, cx: &mut Context<Self>) {
        self.panel_scope.insert(panel, scope.clone());
        self.scopes.entry(scope.clone()).or_default();
        if scope.is_empty_thread() {
            self.scopes.insert(
                scope.clone(),
                ScopeData {
                    data: Data::Ready(Tree::empty()),
                    refresh_failed: None,
                },
            );
        }
        self.drop_unused_scopes();
        if self.visible.contains(&panel)
            && !scope.is_empty_thread()
            && matches!(self.scope_data(&scope).data, Data::Loading)
        {
            self.start_run(Trigger::Shown, Some(scope), cx);
        }
        cx.notify();
    }

    /// A panel was closed: forget its scope.
    pub fn forget_panel(&mut self, panel: EntityId, cx: &mut Context<Self>) {
        self.set_panel_visible(panel, false, cx);
        self.panel_scope.remove(&panel);
        self.drop_unused_scopes();
    }

    fn drop_unused_scopes(&mut self) {
        let used: HashSet<Scope> = self.panel_scope.values().cloned().collect();
        let gate = &mut self.gate;
        self.scopes.retain(|scope, _| {
            let keep = *scope == Scope::Global || used.contains(scope);
            if !keep {
                gate.forget(scope);
            }
            keep
        });
    }

    /// Every scope a visible panel shows now (each once; empty threads need no fetch).
    fn wanted(&self) -> Vec<Scope> {
        let mut out: Vec<Scope> = Vec::new();
        let mut panels: Vec<_> = self.visible.iter().copied().collect();
        panels.sort();
        for panel in panels {
            let scope = self.scope_of(panel);
            if !scope.is_empty_thread() && !out.contains(&scope) {
                out.push(scope);
            }
        }
        out
    }

    /// A panel became visible or hidden. The store polls only while at least one
    /// panel is visible; the last one hiding stops the ticker.
    pub fn set_panel_visible(&mut self, panel: EntityId, visible: bool, cx: &mut Context<Self>) {
        let was_visible = !self.visible.is_empty();
        if visible {
            self.visible.insert(panel);
        } else {
            self.visible.remove(&panel);
        }
        let now_visible = !self.visible.is_empty();
        self.gate.set_visible(now_visible);
        if visible {
            let scope = self.scope_of(panel);
            self.scopes.entry(scope.clone()).or_default();
            if !scope.is_empty_thread() {
                self.start_run(Trigger::Shown, Some(scope), cx);
            }
        }
        match (was_visible, now_visible) {
            (false, true) => {
                self.ticker = Some(cx.spawn(async move |this, cx| {
                    loop {
                        cx.background_executor().timer(AUTO_REFRESH).await;
                        if this
                            .update(cx, |this, cx| this.start_run(Trigger::Tick, None, cx))
                            .is_err()
                        {
                            break;
                        }
                    }
                }));
            }
            (true, false) => self.ticker = None,
            _ => {}
        }
    }

    /// Called by a panel's `render`: proof that it is on screen.
    pub fn mark_rendered(&mut self) {
        self.rendered = true;
    }

    /// The Refresh button: refreshes the pressing panel's own scope.
    pub fn refresh(&mut self, scope: Scope, cx: &mut Context<Self>) {
        if !scope.is_empty_thread() {
            self.start_run(Trigger::Manual, Some(scope), cx);
        }
    }

    /// One run covers `only`, or every scope a visible panel shows, one subprocess at
    /// a time; each scope keeps its own refresh floor.
    fn start_run(&mut self, trigger: Trigger, only: Option<Scope>, cx: &mut Context<Self>) {
        // The timer only keeps polling while a panel is really drawn.
        if trigger == Trigger::Tick && !self.rendered {
            return;
        }
        // One collector run at a time app-wide: a row-chip run in flight goes first.
        if crate::row_chips::chips_running(cx) {
            let entry = (trigger, only);
            if !self.deferred.contains(&entry) {
                self.deferred.push(entry);
            }
            if self.retry.is_none() {
                self.retry = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    this.update(cx, |this, cx| {
                        this.retry = None;
                        for (trigger, only) in std::mem::take(&mut this.deferred) {
                            this.start_run(trigger, only, cx);
                        }
                    })
                    .ok();
                }));
            }
            return;
        }
        let now = (self.clock)();
        let candidates: Vec<Scope> = match only {
            Some(scope) => vec![scope],
            None => self.wanted(),
        }
        .into_iter()
        .filter(|scope| self.gate.allows(trigger, scope, now))
        .collect();
        if candidates.is_empty() {
            return;
        }
        self.gate.start(&candidates, now);
        self.rendered = false;
        let provider = self.provider.clone();
        self.run = Some(cx.spawn(async move |this, cx| {
            for scope in candidates {
                // The subprocess and the (up to 1 MB) JSON parse both run on the
                // background executor; only the result comes back to the foreground.
                let future = provider(scope.sessions());
                let parsed = cx
                    .background_executor()
                    .spawn(async move {
                        match future.await {
                            Ok(text) => Tree::parse(&text).map_err(|error| error.to_string()),
                            Err(error) => Err(error.to_string()),
                        }
                    })
                    .await;
                if this
                    .update(cx, |this, cx| {
                        this.apply(scope, parsed);
                        cx.notify();
                    })
                    .is_err()
                {
                    return;
                }
            }
            this.update(cx, |this, cx| {
                this.gate.finish();
                // A panel switched to a scope while this ran: fetch what is still missing.
                for scope in this.wanted() {
                    if matches!(this.scope_data(&scope).data, Data::Loading) {
                        this.start_run(Trigger::Shown, Some(scope), cx);
                        break;
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn apply(&mut self, scope: Scope, result: Result<Tree, String>) {
        // A scope nobody shows any more is dropped, not resurrected.
        let Some(entry) = self.scopes.get_mut(&scope) else {
            return;
        };
        match result {
            Ok(tree) => {
                entry.data = Data::Ready(tree);
                entry.refresh_failed = None;
            }
            Err(why) => match entry.data {
                Data::Ready(_) => entry.refresh_failed = Some(why),
                _ => entry.data = Data::Failed(why),
            },
        }
    }
}

#[cfg(test)]
mod group_tests {
    use super::*;

    fn refs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn nothing_scoped_is_the_whole_tree_here_or_on_the_collector_host() {
        let local = collector_groups("cpzed", &[], None);
        assert_eq!(local, vec![(None, ProviderSpec::collector("cpzed"))]);
        let remote = collector_groups("cpzed", &[], Some("studio.local"));
        assert_eq!(remote.len(), 1);
        assert_eq!(remote[0].0.as_deref(), Some("studio.local"));
        assert_eq!(remote[0].1.program, "ssh");
        assert!(remote[0].1.args[5].contains("tree --project cpzed --all --json"));
    }

    #[test]
    fn only_ssh_wrapped_threads_make_the_first_global_run_go_over_ssh() {
        // What the sidebar does at load: saved commands -> sole host -> collector host.
        let commands = [
            "ssh -t studio.local 'zsh -lc \"claude attach aa11\"'",
            "ssh studio.local 'zsh -lc \"claude attach bb22\"'",
            "bash",
        ];
        set_collector_host(crate::remote::sole_host(commands, |c| {
            c.starts_with("claude attach")
        }));
        let groups = collector_groups(PROJECT, &[], collector_host().as_deref());
        set_collector_host(None);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].0.as_deref(), Some("studio.local"));
        assert_eq!(groups[0].1.program, "ssh");
        assert!(groups[0].1.args[5].contains("tree --project cpzed --all --json"));
        // Nothing saved over ssh: the local collector.
        let groups = collector_groups(PROJECT, &[], collector_host().as_deref());
        assert_eq!(groups[0].0, None);
    }

    #[test]
    fn the_collector_host_follows_the_thread_set_and_clears_when_no_ssh_thread_remains() {
        let local = |c: &str| c.starts_with("claude attach");
        let ssh_a = "ssh -t -p 2222 studio 'claude attach aa11'";
        let ssh_b = "ssh -t -p 2222 studio 'claude attach bb22'";
        let sync = |commands: &[&str]| {
            set_collector_host(crate::remote::sole_host(commands.iter().copied(), local));
            collector_host()
        };
        let both = sync(&[ssh_a, ssh_b]).expect("one host");
        assert_eq!(crate::remote::target_host(&both), "studio");
        assert_eq!(crate::remote::target_options(&both), ["-p", "2222"]);
        // A thread closes: still ssh, still the same host.
        assert!(sync(&[ssh_a]).is_some());
        // A local attach joins: no single host any more.
        assert_eq!(sync(&[ssh_a, "claude attach cc33"]), None);
        // Back to ssh, then every ssh thread goes away: cleared.
        assert!(sync(&[ssh_a]).is_some());
        assert_eq!(sync(&["bash"]), None);
        assert_eq!(sync(&[]), None);
        // The target's options reach the whole-tree call.
        set_collector_host(Some(both));
        let groups = collector_groups(PROJECT, &[], collector_host().as_deref());
        set_collector_host(None);
        assert_eq!(&groups[0].1.args[4..6], ["-p", "2222"]);
        assert_eq!(groups[0].1.args[6], "studio");
    }

    #[test]
    fn a_mixed_set_is_one_call_per_host_with_every_session_flag() {
        let groups = collector_groups(
            "cpzed",
            &refs(&["l1", "ssh:studio:s1", "ssh:studio:s2", "l2"]),
            None,
        );
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0, None);
        assert_eq!(
            groups[0].1,
            ProviderSpec::thread("cpzed", &refs(&["l1", "l2"]))
        );
        assert_eq!(groups[1].0.as_deref(), Some("studio"));
        assert_eq!(
            groups[1].1.args,
            [
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=3",
                "studio",
                "zsh -lc 'cpzed-deliverables tree --project cpzed --session s1 --session s2 --json'"
            ]
        );
    }
}

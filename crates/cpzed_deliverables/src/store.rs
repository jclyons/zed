//! CPZed: the ONE app-global store behind every Deliverables panel. Panels in
//! background workspaces of a multi-workspace window can stay "active" while
//! hidden, so polling is gated on the set of panels that are actually visible,
//! and the one-at-a-time rule applies to the whole app, not to each panel.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use futures::future::BoxFuture;
use gpui::{App, AppContext as _, Context, Entity, EntityId, Global, Task};

use crate::model::Tree;
use crate::runner::{
    AUTO_REFRESH, OUTPUT_CAP, ProviderSpec, RUN_TIMEOUT, RefreshGate, RunError, Trigger,
    run_provider,
};

/// Monotonic clock for the refresh gate (a fake in tests, so the floor is testable).
pub type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// Produces the collector's output (the real one runs a subprocess; tests count calls).
pub type Provider = Arc<dyn Fn() -> BoxFuture<'static, Result<String, RunError>> + Send + Sync>;

pub const PROJECT: &str = "cpzed";

pub enum Data {
    Loading,
    Ready(Tree),
    Failed(String),
}

pub struct DeliverablesStore {
    provider: Provider,
    clock: Clock,
    gate: RefreshGate,
    pub data: Data,
    /// The last refresh failed but an older tree is still shown.
    pub refresh_failed: Option<String>,
    /// Panels that are visible right now.
    visible: HashSet<EntityId>,
    /// A visible panel has drawn since the last run started. Panels in background
    /// workspaces stay `set_active` but never draw, so they cannot keep the poll going.
    rendered: bool,
    run: Option<Task<()>>,
    ticker: Option<Task<()>>,
}

struct GlobalStore(Entity<DeliverablesStore>);

impl Global for GlobalStore {}

impl DeliverablesStore {
    pub fn collector_provider() -> Provider {
        let spec = ProviderSpec::collector(PROJECT);
        Arc::new(move || {
            let spec = spec.clone();
            Box::pin(async move { run_provider(&spec, RUN_TIMEOUT, OUTPUT_CAP).await })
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
            data: Data::Loading,
            refresh_failed: None,
            visible: HashSet::new(),
            rendered: false,
            run: None,
            ticker: None,
        });
        cx.set_global(GlobalStore(store.clone()));
        store
    }

    pub fn is_running(&self) -> bool {
        self.gate.is_running()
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
        match (was_visible, now_visible) {
            (false, true) => {
                self.start_run(Trigger::Shown, cx);
                self.ticker = Some(cx.spawn(async move |this, cx| {
                    loop {
                        cx.background_executor().timer(AUTO_REFRESH).await;
                        if this
                            .update(cx, |this, cx| this.start_run(Trigger::Tick, cx))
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

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.start_run(Trigger::Manual, cx);
    }

    fn start_run(&mut self, trigger: Trigger, cx: &mut Context<Self>) {
        // The timer only keeps polling while a panel is really drawn.
        if trigger == Trigger::Tick && !self.rendered {
            return;
        }
        if !self.gate.try_start(trigger, (self.clock)()) {
            return;
        }
        self.rendered = false;
        // The subprocess and the (up to 1 MB) JSON parse both run on the
        // background executor; only the result comes back to the foreground.
        let future = (self.provider)();
        let parsed = cx.background_spawn(async move {
            match future.await {
                Ok(text) => Tree::parse(&text).map_err(|error| error.to_string()),
                Err(error) => Err(error.to_string()),
            }
        });
        self.run = Some(cx.spawn(async move |this, cx| {
            let result = parsed.await;
            this.update(cx, |this, cx| {
                this.gate.finish();
                match result {
                    Ok(tree) => {
                        this.data = Data::Ready(tree);
                        this.refresh_failed = None;
                    }
                    Err(why) => match this.data {
                        Data::Ready(_) => this.refresh_failed = Some(why),
                        _ => this.data = Data::Failed(why),
                    },
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }
}

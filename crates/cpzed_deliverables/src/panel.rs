//! CPZed: the Deliverables dock panel (Workstreams view).

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use futures::future::BoxFuture;
use gpui::{
    Action, App, AsyncWindowContext, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement, Pixels, Render, SharedString,
    StatefulInteractiveElement as _, Styled, Task, WeakEntity, Window, actions, div, px,
};
use theme::ActiveTheme as _;
use ui::{
    ButtonCommon as _, Clickable as _, Color, Icon, IconButton, IconName, IconSize, Label,
    LabelCommon as _, LabelSize, Tooltip, prelude::*,
};
use workspace::Workspace;
use workspace::dock::{DockPosition, Panel, PanelEvent};

use crate::model::{NodeState, ParseError, Progress, StepState, Tree};
use crate::rows::{self, Row, UNFILED_KEY};
use crate::runner::{
    AUTO_REFRESH, OUTPUT_CAP, ProviderSpec, RUN_TIMEOUT, RefreshGate, RunError, Trigger,
    run_provider,
};
use crate::style;

actions!(
    cpzed_deliverables,
    [
        /// Toggles focus on the Deliverables panel.
        ToggleFocus
    ]
);

const PANEL_KEY: &str = "DeliverablesPanel";
const PROJECT: &str = "cpzed";

/// Produces the collector's output (the real one runs a subprocess; tests count calls).
/// Monotonic clock for the refresh gate (a fake in tests, so the floor is testable).
type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

type Provider = Arc<dyn Fn() -> BoxFuture<'static, Result<String, RunError>> + Send + Sync>;

enum Data {
    Loading,
    Ready(Tree),
    Failed(String),
}

pub struct DeliverablesPanel {
    focus_handle: FocusHandle,
    provider: Provider,
    clock: Clock,
    gate: RefreshGate,
    data: Data,
    /// The last refresh failed but an older tree is still shown.
    refresh_failed: Option<String>,
    expanded: HashSet<String>,
    position: DockPosition,
    run: Option<Task<()>>,
    ticker: Option<Task<()>>,
}

impl DeliverablesPanel {
    pub async fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: AsyncWindowContext,
    ) -> anyhow::Result<Entity<Self>> {
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
                workspace.toggle_panel_focus::<DeliverablesPanel>(window, cx);
            });
            let panel = cx.new(|cx| {
                Self::new(
                    Self::collector_provider(),
                    Arc::new(Instant::now),
                    window,
                    cx,
                )
            });
            panel
        })
    }

    fn collector_provider() -> Provider {
        let spec = ProviderSpec::collector(PROJECT);
        Arc::new(move || {
            let spec = spec.clone();
            Box::pin(async move { run_provider(&spec, RUN_TIMEOUT, OUTPUT_CAP).await })
        })
    }

    fn new(provider: Provider, clock: Clock, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            provider,
            clock,
            gate: RefreshGate::default(),
            data: Data::Loading,
            refresh_failed: None,
            expanded: HashSet::new(),
            position: DockPosition::Right,
            run: None,
            ticker: None,
        }
    }

    /// The panel became visible or hidden. Hidden: no ticker, no new runs.
    fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.gate.set_visible(visible);
        if !visible {
            self.ticker = None;
            return;
        }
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

    fn start_run(&mut self, trigger: Trigger, cx: &mut Context<Self>) {
        if !self.gate.try_start(trigger, (self.clock)()) {
            return;
        }
        let future = (self.provider)();
        self.run = Some(cx.spawn(async move |this, cx| {
            let result = match future.await {
                Ok(text) => Tree::parse(&text).map_err(|error: ParseError| error.to_string()),
                Err(error) => Err(error.to_string()),
            };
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

    fn toggle(&mut self, key: &str, cx: &mut Context<Self>) {
        if !self.expanded.remove(key) {
            self.expanded.insert(key.to_string());
        }
        cx.notify();
    }

    fn rows(&self) -> Vec<Row> {
        match &self.data {
            Data::Loading => vec![],
            Data::Failed(why) => vec![Row::Error { text: why.clone() }],
            Data::Ready(tree) => rows::flatten(tree, &self.expanded),
        }
    }

    fn notes(&self) -> rows::HeaderNotes {
        match &self.data {
            Data::Ready(tree) => rows::header_notes(tree, self.refresh_failed.is_some()),
            _ => rows::HeaderNotes::default(),
        }
    }
}

impl Focusable for DeliverablesPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for DeliverablesPanel {}

impl Panel for DeliverablesPanel {
    fn persistent_name() -> &'static str {
        "Deliverables Panel"
    }

    fn panel_key() -> &'static str {
        PANEL_KEY
    }

    fn position(&self, _window: &Window, _cx: &App) -> DockPosition {
        self.position
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        matches!(position, DockPosition::Left | DockPosition::Right)
    }

    fn set_position(
        &mut self,
        position: DockPosition,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.position = position;
        cx.notify();
    }

    fn default_size(&self, _window: &Window, _cx: &App) -> Pixels {
        px(360.)
    }

    fn icon(&self, _window: &Window, _cx: &App) -> Option<IconName> {
        Some(IconName::ListTodo)
    }

    fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
        Some("Deliverables")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn set_active(&mut self, active: bool, _window: &mut Window, cx: &mut Context<Self>) {
        self.set_visible(active, cx);
    }

    fn activation_priority(&self) -> u32 {
        7
    }
}

fn progress_text(progress: &Progress) -> SharedString {
    progress.label().into()
}

fn node_glyph(state: NodeState) -> (IconName, &'static str) {
    match state {
        NodeState::Done => (IconName::Check, "done"),
        NodeState::Building => (IconName::PlayFilled, "building"),
        NodeState::Review => (IconName::Eye, "review"),
        NodeState::Parked => (IconName::Circle, "parked"),
        NodeState::Queued => (IconName::Circle, "queued"),
        NodeState::Other => (IconName::Circle, "unknown"),
    }
}

fn step_glyph(state: StepState) -> IconName {
    match state {
        StepState::Done => IconName::Check,
        StepState::Active => IconName::PlayFilled,
        StepState::Blocked => IconName::Warning,
        StepState::Todo | StepState::Unknown => IconName::Circle,
    }
}

fn chip(text: impl Into<SharedString>, cx: &App) -> gpui::Div {
    let colors = cx.theme().colors();
    div()
        .px_1()
        .rounded_sm()
        .border_1()
        .border_color(colors.border)
        .bg(style::chip_fill(colors))
        .child(
            Label::new(text.into())
                .size(LabelSize::XSmall)
                .color(Color::Custom(style::chip_text(colors))),
        )
}

fn bar(progress: &Progress, color: gpui::Hsla, cx: &App) -> gpui::Div {
    let colors = cx.theme().colors();
    div()
        .w(px(48.))
        .h(px(6.))
        .rounded_full()
        .bg(colors.element_background)
        .border_1()
        .border_color(colors.border)
        .child(
            div()
                .h_full()
                .rounded_full()
                .bg(color)
                .w(gpui::relative(progress.fraction())),
        )
}

impl DeliverablesPanel {
    fn render_row(&self, index: usize, row: Row, cx: &mut Context<Self>) -> gpui::AnyElement {
        let theme = cx.theme().clone();
        let colors = theme.colors();
        let status = theme.status();
        match row {
            Row::Node {
                key,
                depth,
                title,
                state,
                progress,
                link,
                owners,
                mismatch,
                partial,
                expandable,
                expanded,
                ..
            } => {
                let (glyph, state_text) = node_glyph(state);
                let color = style::node_state_color(state, status, colors);
                h_flex()
                    .id(SharedString::from(format!("node-{index}")))
                    .w_full()
                    .gap_1p5()
                    .py_0p5()
                    .pl(px(8. + depth as f32 * 14.))
                    .pr_2()
                    .when(expandable, |this| this.cursor_pointer())
                    .hover(|style| style.bg(colors.element_hover))
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle(&key, cx)))
                    .child(
                        Icon::new(if expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(IconSize::XSmall)
                        .color(if expandable {
                            Color::Muted
                        } else {
                            Color::Custom(gpui::transparent_black())
                        }),
                    )
                    .child(
                        Icon::new(glyph)
                            .size(IconSize::XSmall)
                            .color(Color::Custom(color)),
                    )
                    .child(Label::new(title).size(LabelSize::Small).truncate().flex_1())
                    .child(
                        Label::new(state_text)
                            .size(LabelSize::XSmall)
                            .color(Color::Custom(color)),
                    )
                    .when_some(link, |this, link| this.child(chip(link, cx)))
                    .children(owners.into_iter().map(|owner| chip(owner, cx)))
                    .when(partial, |this| this.child(chip("partial", cx)))
                    .when_some(mismatch, |this, reason| {
                        this.child(
                            h_flex()
                                .gap_0p5()
                                .child(
                                    Icon::new(IconName::Warning).size(IconSize::XSmall).color(
                                        Color::Custom(style::mismatch_color(status, colors)),
                                    ),
                                )
                                .child(
                                    Label::new(reason).size(LabelSize::XSmall).color(
                                        Color::Custom(style::mismatch_color(status, colors)),
                                    ),
                                ),
                        )
                    })
                    .child(bar(&progress, color, cx))
                    .child(Label::new(progress_text(&progress)).size(LabelSize::XSmall))
                    .into_any_element()
            }
            Row::Deliverable {
                depth,
                number,
                title,
                state,
                step,
                progress,
                url,
                error,
                ..
            } => {
                let color = style::step_state_color(state, status, colors);
                h_flex()
                    .id(SharedString::from(format!("pr-{index}")))
                    .w_full()
                    .gap_1p5()
                    .py_0p5()
                    .pl(px(8. + depth as f32 * 14. + 14.))
                    .pr_2()
                    .when(url.is_some(), |this| this.cursor_pointer())
                    .hover(|style| style.bg(colors.element_hover))
                    .when_some(url, |this, url| {
                        this.on_click(move |_, _, cx| cx.open_url(&url))
                    })
                    .child(
                        Icon::new(step_glyph(state))
                            .size(IconSize::XSmall)
                            .color(Color::Custom(color)),
                    )
                    .child(
                        Label::new(format!("#{number}"))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(Label::new(title).size(LabelSize::Small).truncate().flex_1())
                    .child(
                        Label::new(error.or(step).unwrap_or_else(|| state.text().to_string()))
                            .size(LabelSize::XSmall)
                            .color(Color::Custom(color)),
                    )
                    .child(Label::new(progress_text(&progress)).size(LabelSize::XSmall))
                    .into_any_element()
            }
            Row::UnfiledHeader { count, expanded } => h_flex()
                .id("unfiled")
                .w_full()
                .gap_1p5()
                .py_0p5()
                .px_2()
                .cursor_pointer()
                .hover(|style| style.bg(colors.element_hover))
                .on_click(cx.listener(|this, _, _, cx| this.toggle(UNFILED_KEY, cx)))
                .child(
                    Icon::new(if expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .size(IconSize::XSmall)
                    .color(Color::Muted),
                )
                .child(Label::new(format!("Unfiled ({count})")).size(LabelSize::Small))
                .into_any_element(),
            Row::Error { text } => h_flex()
                .id("error")
                .w_full()
                .gap_1p5()
                .p_2()
                .child(
                    Icon::new(IconName::Warning)
                        .size(IconSize::Small)
                        .color(Color::Custom(style::error_color(status, colors))),
                )
                .child(
                    Label::new(text)
                        .size(LabelSize::Small)
                        .color(Color::Custom(style::error_color(status, colors))),
                )
                .into_any_element(),
            Row::Empty => div()
                .p_2()
                .child(
                    Label::new("No workstreams yet.")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element(),
        }
    }
}

impl Render for DeliverablesPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let colors = theme.colors();
        let status = theme.status();
        let notes = self.notes();
        let rows = self.rows();
        let loading = matches!(self.data, Data::Loading);
        let refresh_failed = self.refresh_failed.clone();
        let running = self.gate.is_running();

        let rendered: Vec<_> = rows
            .into_iter()
            .enumerate()
            .map(|(index, row)| self.render_row(index, row, cx))
            .collect();

        v_flex()
            .id("deliverables-panel")
            .key_context("DeliverablesPanel")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(colors.panel_background)
            .child(
                h_flex()
                    .w_full()
                    .gap_1p5()
                    .px_2()
                    .py_1()
                    .border_b_1()
                    .border_color(colors.border)
                    .child(Label::new("Deliverables").size(LabelSize::Small).flex_1())
                    .when(notes.install_not_tracked, |this| {
                        this.child(chip("install not tracked", cx))
                    })
                    .when(notes.stale, |this| {
                        this.child(
                            Label::new("stale")
                                .size(LabelSize::XSmall)
                                .color(Color::Custom(style::error_color(status, colors))),
                        )
                    })
                    .child(
                        IconButton::new("deliverables-refresh", IconName::RotateCw)
                            .icon_size(IconSize::Small)
                            .disabled(running)
                            .tooltip(Tooltip::text("Refresh"))
                            .on_click(
                                cx.listener(|this, _, _, cx| this.start_run(Trigger::Manual, cx)),
                            ),
                    ),
            )
            .when_some(refresh_failed, |this, why| {
                this.child(
                    div().px_2().py_0p5().child(
                        Label::new(format!("refresh failed: {why}"))
                            .size(LabelSize::XSmall)
                            .color(Color::Custom(style::error_color(status, colors))),
                    ),
                )
            })
            .when(loading, |this| {
                this.child(
                    div().p_2().child(
                        Label::new("Loading...")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
                )
            })
            .child(
                v_flex()
                    .id("deliverables-rows")
                    .flex_1()
                    .overflow_y_scroll()
                    .children(rendered),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    const FIXTURE: &str = include_str!("../tests/fixtures/tree_v2.json");

    struct FakeClock(Clock, Arc<std::sync::Mutex<Instant>>);

    impl FakeClock {
        fn new() -> Self {
            let now = Arc::new(std::sync::Mutex::new(Instant::now()));
            let reader = now.clone();
            Self(Arc::new(move || *reader.lock().unwrap()), now)
        }

        /// Moves both the fake monotonic clock and gpui's test timers.
        fn advance(&self, cx: &mut gpui::VisualTestContext, secs: u64) {
            *self.1.lock().unwrap() += Duration::from_secs(secs);
            cx.executor().advance_clock(Duration::from_secs(secs));
        }
    }

    fn init_theme(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = settings::SettingsStore::test(cx);
            cx.set_global(store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
    }

    /// A provider that counts its invocations and returns `reply` (no subprocess,
    /// no home directory, nothing real touched).
    fn counting(reply: Result<&'static str, RunError>) -> (Provider, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let provider: Provider = Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            let reply = reply.clone().map(str::to_string);
            Box::pin(async move { reply })
        });
        (provider, calls)
    }

    #[gpui::test]
    async fn no_provider_runs_while_hidden_and_the_tree_renders_once_shown(
        cx: &mut TestAppContext,
    ) {
        init_theme(cx);
        let (provider, calls) = counting(Ok(FIXTURE));
        let clock = FakeClock::new();
        let (panel, cx) = cx.add_window_view(|window, cx| {
            DeliverablesPanel::new(provider, clock.0.clone(), window, cx)
        });
        clock.advance(cx, 600);
        cx.run_until_parked();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "hidden panel spawned the provider"
        );
        assert!(panel.read_with(cx, |panel, _| panel.rows().is_empty()));

        panel.update_in(cx, |panel, window, cx| panel.set_active(true, window, cx));
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let rows = panel.read_with(cx, |panel, _| panel.rows());
        assert!(
            rows.iter()
                .any(|row| matches!(row, Row::Node { title, .. } if title == "Deliverables pane"))
        );
        let notes = panel.read_with(cx, |panel, _| panel.notes());
        assert!(notes.install_not_tracked && notes.stale);
    }

    #[gpui::test]
    async fn it_refreshes_every_sixty_seconds_only_while_visible(cx: &mut TestAppContext) {
        init_theme(cx);
        let (provider, calls) = counting(Ok(FIXTURE));
        let clock = FakeClock::new();
        let (panel, cx) = cx.add_window_view(|window, cx| {
            DeliverablesPanel::new(provider, clock.0.clone(), window, cx)
        });
        panel.update_in(cx, |panel, window, cx| panel.set_active(true, window, cx));
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        clock.advance(cx, 61);
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        panel.update_in(cx, |panel, window, cx| panel.set_active(false, window, cx));
        clock.advance(cx, 600);
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 2, "ticked while hidden");
    }

    #[gpui::test]
    async fn garbage_and_old_version_output_is_an_error_row_not_a_panic(cx: &mut TestAppContext) {
        init_theme(cx);
        for reply in ["not json at all", r#"{"version":1}"#, ""] {
            let (provider, _) = counting(Ok(reply));
            let clock = FakeClock::new();
            let (panel, cx) = cx.add_window_view(|window, cx| {
                DeliverablesPanel::new(provider, clock.0.clone(), window, cx)
            });
            panel.update_in(cx, |panel, window, cx| panel.set_active(true, window, cx));
            cx.run_until_parked();
            let rows = panel.read_with(cx, |panel, _| panel.rows());
            assert!(
                matches!(rows.as_slice(), [Row::Error { text }] if !text.is_empty()),
                "{reply:?}: {rows:?}"
            );
        }
    }

    #[gpui::test]
    async fn a_failed_refresh_keeps_the_last_tree_and_says_stale(cx: &mut TestAppContext) {
        init_theme(cx);
        let clock = FakeClock::new();
        let counter = Arc::new(AtomicUsize::new(0));
        let provider: Provider = Arc::new(move || {
            let n = counter.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if n == 0 {
                    Ok(r#"{"version":2,"install_tracking":true,"workstreams":[{"id":"a","title":"A"}]}"#.to_string())
                } else {
                    Err(RunError::TimedOut)
                }
            })
        });
        let (panel, cx) = cx.add_window_view(|window, cx| {
            DeliverablesPanel::new(provider, clock.0.clone(), window, cx)
        });
        panel.update_in(cx, |panel, window, cx| panel.set_active(true, window, cx));
        cx.run_until_parked();
        assert!(!panel.read_with(cx, |panel, _| panel.notes().stale));
        clock.advance(cx, 61);
        cx.run_until_parked();
        let (rows, notes) = panel.read_with(cx, |panel, _| (panel.rows(), panel.notes()));
        assert!(notes.stale);
        assert!(matches!(rows.first(), Some(Row::Node { title, .. }) if title == "A"));
    }
}

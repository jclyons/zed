//! CPZed: the Deliverables dock panel (Workstreams view).

use std::collections::HashSet;

use gpui::{
    Action, App, AsyncWindowContext, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement, Pixels, Render, ScrollHandle,
    SharedString, StatefulInteractiveElement as _, Styled, Subscription, WeakEntity, Window,
    actions, div, px,
};
use theme::ActiveTheme as _;
use ui::{
    Button, ButtonCommon as _, ButtonStyle, Clickable as _, Color, Icon, IconButton, IconName,
    IconSize, Label, LabelCommon as _, LabelSize, Toggleable as _, Tooltip, prelude::*,
};
use workspace::Workspace;
use workspace::dock::{DockPosition, Panel, PanelEvent};

use crate::model::{NodeState, Progress, StepState};
use crate::rows::{self, OpenTarget, Row, UNFILED_KEY};
use crate::store::{Data, DeliverablesStore, Scope, ScopeData};
use crate::style;

actions!(
    cpzed_deliverables,
    [
        /// Toggles focus on the Deliverables panel.
        ToggleFocus
    ]
);

/// How long the jump's selection highlight stays.
const SELECTION_SHOWN: std::time::Duration = std::time::Duration::from_secs(4);

fn tab_underline(active: bool, colors: &theme::ThemeColors) -> gpui::Hsla {
    if active {
        colors.text_accent
    } else {
        gpui::transparent_black()
    }
}

const PANEL_KEY: &str = "DeliverablesPanel";

/// Which tree the panel shows.
#[derive(Clone, Debug, PartialEq, Eq)]
enum View {
    /// The whole project tree.
    Workstreams,
    /// The sessions of one thread and its sub-threads.
    Thread,
}

pub struct DeliverablesPanel {
    focus_handle: FocusHandle,
    store: Entity<DeliverablesStore>,
    expanded: HashSet<String>,
    view: View,
    /// Title of the thread the Thread view is about (None until one was chosen).
    thread_title: Option<String>,
    /// Sessions of that thread, so the Thread button can come back to it.
    thread_ids: Option<Vec<String>>,
    /// The thread view starts fully open; these keys were closed by the user.
    thread_collapsed: HashSet<String>,
    /// Keys of the deliverable rows whose step list is open.
    steps_open: HashSet<String>,
    /// Thread view: false = pinned to the chosen thread; true = follows the sidebar
    /// selection (`follow_thread`).
    follow: bool,
    /// The workspace that opens doc rows (None in tests).
    workspace: Option<WeakEntity<Workspace>>,
    /// Test seam: replaces the real URL/file opener.
    #[cfg(test)]
    opened: Option<std::rc::Rc<dyn Fn(&OpenTarget)>>,
    /// Row key to highlight (set by the jump from the thread view).
    selected: Option<String>,
    scroll: ScrollHandle,
    scroll_to_selected: bool,
    position: DockPosition,
    _subscriptions: Vec<Subscription>,
}

/// The sidebar selection moved to the thread `sessions` belong to: a Deliverables panel
/// that is set to follow the selection switches to it (never opens or focuses the panel).
pub fn follow_thread(
    workspace: &Entity<Workspace>,
    title: String,
    sessions: Vec<String>,
    cx: &mut App,
) {
    workspace.update(cx, |workspace, cx| {
        if let Some(panel) = workspace.panel::<DeliverablesPanel>(cx) {
            panel.update(cx, |panel, cx| panel.follow_thread(title, sessions, cx));
        }
    });
}

/// Opens the Deliverables panel on a thread's view (the thread right-click menu).
/// `sessions` are the thread's own collector session id and every descendant's
/// (`session_ids`); `title` names the thread in the panel.
pub fn show_thread(
    workspace: &Entity<Workspace>,
    title: String,
    sessions: Vec<String>,
    window: &mut Window,
    cx: &mut App,
) {
    workspace.update(cx, |workspace, cx| {
        if let Some(panel) = workspace.focus_panel::<DeliverablesPanel>(window, cx) {
            panel.update(cx, |panel, cx| panel.show_thread(title, sessions, cx));
        }
    });
}

/// Dock ordering key. Docks assert (debug builds) that two panels in one dock
/// never share a value; 0-3, 5-7 and 200 are taken by Zed's own panels.
pub const ACTIVATION_PRIORITY: u32 = 40;

impl DeliverablesPanel {
    pub async fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: AsyncWindowContext,
    ) -> anyhow::Result<Entity<Self>> {
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
                workspace.toggle_panel_focus::<DeliverablesPanel>(window, cx);
            });
            let store = DeliverablesStore::global(cx);
            let weak = cx.weak_entity();
            cx.new(|cx| {
                let mut panel = Self::new(store, window, cx);
                panel.workspace = Some(weak);
                panel
            })
        })
    }

    fn new(store: Entity<DeliverablesStore>, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let id = cx.entity_id();
        let subscriptions = vec![
            cx.observe(&store, |_, _, cx| cx.notify()),
            // A closed panel must not keep the store polling.
            cx.on_release({
                let store = store.clone();
                move |_, cx| {
                    store.update(cx, |store, cx| store.forget_panel(id, cx));
                }
            }),
        ];
        Self {
            focus_handle: cx.focus_handle(),
            store,
            expanded: HashSet::new(),
            view: View::Workstreams,
            thread_title: None,
            thread_ids: None,
            thread_collapsed: HashSet::new(),
            steps_open: HashSet::new(),
            follow: false,
            workspace: None,
            #[cfg(test)]
            opened: None,
            selected: None,
            scroll: ScrollHandle::new(),
            scroll_to_selected: false,
            position: DockPosition::Right,
            _subscriptions: subscriptions,
        }
    }

    /// The panel became visible or hidden (reported to the shared store).
    fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        let id = cx.entity_id();
        self.store
            .update(cx, |store, cx| store.set_panel_visible(id, visible, cx));
    }

    fn toggle(&mut self, key: &str, cx: &mut Context<Self>) {
        self.selected = None;
        let set = match self.view {
            View::Workstreams => &mut self.expanded,
            View::Thread => &mut self.thread_collapsed,
        };
        if !set.remove(key) {
            set.insert(key.to_string());
        }
        cx.notify();
    }

    fn toggle_steps(&mut self, key: &str, cx: &mut Context<Self>) {
        if !self.steps_open.remove(key) {
            self.steps_open.insert(key.to_string());
        }
        cx.notify();
    }

    /// Pin the Thread view to its thread, or let it follow the sidebar selection.
    fn set_follow(&mut self, follow: bool, cx: &mut Context<Self>) {
        self.follow = follow;
        cx.notify();
    }

    /// The sidebar selection moved to another thread. Switches the Thread view only while
    /// following; a pinned panel (and the Workstreams view) stays where it is.
    pub fn follow_thread(&mut self, title: String, sessions: Vec<String>, cx: &mut Context<Self>) {
        if !self.follow || self.view != View::Thread {
            return;
        }
        if self.thread_ids.as_ref() == Some(&sessions) && self.thread_title.as_ref() == Some(&title)
        {
            return;
        }
        self.show_thread(title, sessions, cx);
    }

    /// Opens what a row points at: a URL in the browser, a doc in the workspace.
    fn open_target(&self, target: &OpenTarget, window: &mut Window, cx: &mut App) {
        #[cfg(test)]
        if let Some(opened) = &self.opened {
            opened(target);
            return;
        }
        match target {
            OpenTarget::Url(url) if rows::is_web_url(url) => cx.open_url(url),
            OpenTarget::Url(_) => {}
            OpenTarget::File(path) if rows::is_openable_doc(path) => {
                if let Some(workspace) = self.workspace.as_ref().and_then(|w| w.upgrade()) {
                    let path = std::path::PathBuf::from(path);
                    workspace.update(cx, |workspace, cx| {
                        workspace
                            .open_abs_path(path, workspace::OpenOptions::default(), window, cx)
                            .detach_and_log_err(cx);
                    });
                }
            }
            OpenTarget::File(_) => {}
        }
    }

    /// Show the thread view over `sessions` (the thread's own session id and every
    /// descendant's). The collector runs once for them, never while hidden.
    pub fn show_thread(&mut self, title: String, sessions: Vec<String>, cx: &mut Context<Self>) {
        self.view = View::Thread;
        self.thread_title = Some(title);
        self.steps_open.clear();
        self.thread_ids = Some(sessions.clone());
        self.thread_collapsed.clear();
        self.selected = None;
        let id = cx.entity_id();
        self.store.update(cx, |store, cx| {
            store.set_panel_scope(id, Scope::Thread(sessions), cx)
        });
        cx.notify();
    }

    fn show_workstreams(&mut self, cx: &mut Context<Self>) {
        self.view = View::Workstreams;
        let id = cx.entity_id();
        self.store
            .update(cx, |store, cx| store.set_panel_scope(id, Scope::Global, cx));
        cx.notify();
    }

    /// What this panel shows; the store keeps one tree per scope.
    fn scope(&self) -> Scope {
        match (&self.view, &self.thread_ids) {
            (View::Thread, Some(ids)) => Scope::Thread(ids.clone()),
            _ => Scope::Global,
        }
    }

    /// From a thread-view row to the global view, with that row's node open and the row
    /// selected.
    fn jump_to(&mut self, row_key: &str, node_key: &str, cx: &mut Context<Self>) {
        self.expanded.extend(rows::path_keys(node_key));
        self.selected = Some(row_key.to_string());
        self.scroll_to_selected = true;
        self.show_workstreams(cx);
        // The highlight only says where the jump landed: it fades after a moment.
        let landed = row_key.to_string();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SELECTION_SHOWN).await;
            this.update(cx, |this, cx| {
                if this.selected.as_deref() == Some(landed.as_str()) {
                    this.selected = None;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn active<'a>(&self, store: &'a DeliverablesStore) -> &'a ScopeData {
        store.scope_data(&self.scope())
    }

    fn rows(&self, cx: &App) -> Vec<Row> {
        match &self.active(self.store.read(cx)).data {
            Data::Loading => vec![],
            Data::Failed(why) => vec![Row::Error { text: why.clone() }],
            Data::Ready(tree) => match self.view {
                View::Workstreams => {
                    rows::flatten_with_steps(tree, &self.expanded, &self.steps_open)
                }
                View::Thread => {
                    let mut open = rows::all_keys(tree);
                    open.retain(|key| !self.thread_collapsed.contains(key));
                    rows::flatten_with_steps(tree, &open, &self.steps_open)
                }
            },
        }
    }

    fn notes(&self, cx: &App) -> rows::HeaderNotes {
        let store = self.store.read(cx);
        let active = self.active(store);
        match &active.data {
            Data::Ready(tree) => rows::header_notes(tree, active.refresh_failed.is_some()),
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
        ACTIVATION_PRIORITY
    }
}

/// Fixed widths of the always-visible right side of a node row, and the title floor.
const STATE_WIDTH: f32 = 52.;
const COUNT_WIDTH: f32 = 30.;
/// PR rows carry more on the left (chevron, glyph), so their step column is narrower.
const PR_STEP_WIDTH: f32 = 40.;
/// About 10 characters of title at the small label size, even at 240 px: the state word gives way first.
const TITLE_MIN_WIDTH: f32 = 80.;
const LINK_MAX_WIDTH: f32 = 96.;
const OWNER_MAX_WIDTH: f32 = 110.;
const CHIP_MIN_WIDTH: f32 = 28.;

fn progress_text(progress: &Progress) -> SharedString {
    progress.label().into()
}

/// Tooltip of a node row's right side: the state word and the n/m count in full.
fn node_state_tip(state_text: &str, progress: &Progress) -> SharedString {
    format!("{state_text}: {}", progress.label()).into()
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

/// A chip. Too long text ends in an ellipsis (never wraps or clips mid-letter): the
/// chip may shrink down to `CHIP_MIN_WIDTH` and callers cap it with `max_w`.
fn chip(text: impl Into<SharedString>, cx: &App) -> gpui::Div {
    let colors = cx.theme().colors();
    div()
        .px_1()
        .min_w(px(CHIP_MIN_WIDTH))
        .flex_shrink(1.)
        .overflow_hidden()
        .rounded_sm()
        .border_1()
        .border_color(colors.border)
        .bg(style::chip_fill(colors))
        .child(
            Label::new(text.into())
                .size(LabelSize::XSmall)
                .color(Color::Custom(style::chip_text(colors)))
                .truncate(),
        )
}

/// A chip that opens `url` on click (the click does not toggle the row under it).
fn link_chip(
    id: impl Into<SharedString>,
    text: impl Into<SharedString>,
    url: Option<String>,
    cx: &mut Context<DeliverablesPanel>,
) -> gpui::AnyElement {
    let chip = chip(text, cx);
    let id: SharedString = id.into();
    let selector = id.to_string();
    let Some(url) = url else {
        return chip.debug_selector(move || selector).into_any_element();
    };
    let tip = url.clone();
    chip.debug_selector(move || selector)
        .id(id)
        .cursor_pointer()
        // A press on the chip must not reach the row under it (it would toggle it).
        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .tooltip(Tooltip::text(tip))
        .on_click(cx.listener(move |this, _, window, cx| {
            cx.stop_propagation();
            this.open_target(&OpenTarget::Url(url.clone()), window, cx);
        }))
        .into_any_element()
}

fn bar(progress: &Progress, color: gpui::Hsla, cx: &App) -> gpui::Div {
    let colors = cx.theme().colors();
    div()
        .w(px(36.))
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
    fn render_row(
        &self,
        index: usize,
        row: Row,
        thread_view: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let jump_button =
            |id: String, row_key: String, node_key: String, cx: &mut Context<Self>| {
                IconButton::new(SharedString::from(id), IconName::ArrowUpRight)
                    .icon_size(IconSize::XSmall)
                    .tooltip(Tooltip::text("Show in Workstreams"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.jump_to(&row_key, &node_key, cx);
                    }))
            };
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
                link_url,
                owners,
                mismatch,
                partial,
                expandable,
                expanded,
                ..
            } => {
                let (glyph, state_text) = node_glyph(state);
                let color = style::node_state_color(state, status, colors);
                let warn = style::mismatch_color(status, colors);
                // The thread view names every owner (which sub-thread owns the row).
                let (first_owner, more_owners) = if thread_view {
                    (None, 0)
                } else {
                    rows::collapse_owners(&owners)
                };
                let all_owners = if thread_view { owners } else { vec![] };
                let selected = self.selected.as_deref() == Some(key.as_str());
                let jump_key = key.clone();
                let has_chips =
                    link.is_some() || first_owner.is_some() || !all_owners.is_empty() || partial;
                let has_second_line = has_chips || mismatch.is_some();
                let indent = px(8. + depth as f32 * 14.);
                v_flex()
                    .id(SharedString::from(format!("node-{index}")))
                    .w_full()
                    .min_w_0()
                    .flex_none()
                    .debug_selector(|| format!("row-{index}"))
                    .py_0p5()
                    .pl(indent)
                    .pr_2()
                    .overflow_hidden()
                    .when(expandable, |this| this.cursor_pointer())
                    .when(selected, |this| this.bg(colors.element_selected))
                    .hover(|style| style.bg(colors.element_hover))
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle(&key, cx)))
                    .child(
                        // Line 1: [chevron][glyph] title ........ [state][bar][n/m].
                        // The right side is fixed width and never shrinks; the title
                        // keeps a minimum width and truncates with an ellipsis.
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .gap_1p5()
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
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(TITLE_MIN_WIDTH))
                                    .debug_selector(|| format!("title-{index}"))
                                    .overflow_hidden()
                                    .child(Label::new(title).size(LabelSize::Small).truncate()),
                            )
                            .child(
                                h_flex()
                                    .id(SharedString::from(format!("node-state-{index}")))
                                    .debug_selector(|| format!("node-state-{index}"))
                                    .flex_shrink(1.)
                                    .min_w_0()
                                    .gap_1()
                                    // The state text collapses first when narrow: say it in full here.
                                    .tooltip(Tooltip::text(node_state_tip(&state_text, &progress)))
                                    .child(
                                        // Gives way first (down to nothing) when the panel is narrow.
                                        div()
                                            .w(px(STATE_WIDTH))
                                            .flex_shrink(1.)
                                            .min_w_0()
                                            .overflow_hidden()
                                            .child(
                                                Label::new(state_text)
                                                    .size(LabelSize::XSmall)
                                                    .color(Color::Custom(color))
                                                    .truncate(),
                                            ),
                                    )
                                    .child(bar(&progress, color, cx).flex_none())
                                    .child(
                                        div()
                                            .w(px(COUNT_WIDTH))
                                            .flex_none()
                                            .debug_selector(|| format!("count-{index}"))
                                            .child(
                                                Label::new(progress_text(&progress))
                                                    .size(LabelSize::XSmall),
                                            ),
                                    )
                                    .when(thread_view, |this| {
                                        this.child(jump_button(
                                            format!("jump-{index}"),
                                            jump_key.clone(),
                                            jump_key.clone(),
                                            cx,
                                        ))
                                    }),
                            ),
                    )
                    .when(has_second_line, |this| {
                        // Line 2: chips and the mismatch (glyph + text, full text in a tooltip).
                        this.child(
                            h_flex()
                                .w_full()
                                .min_w_0()
                                .overflow_hidden()
                                .gap_1()
                                .pl(px(28.))
                                .when_some(link, |this, link| {
                                    this.child(
                                        div()
                                            .max_w(px(LINK_MAX_WIDTH))
                                            .min_w_0()
                                            .flex_shrink(1.)
                                            .overflow_hidden()
                                            .child(link_chip(
                                                format!("link-{index}"),
                                                link,
                                                link_url,
                                                cx,
                                            )),
                                    )
                                })
                                .when_some(first_owner, |this, owner| {
                                    this.child(
                                        chip(owner, cx)
                                            .max_w(px(OWNER_MAX_WIDTH))
                                            .overflow_hidden(),
                                    )
                                })
                                .when(more_owners > 0, |this| {
                                    this.child(chip(format!("+{more_owners}"), cx))
                                })
                                .children(
                                    all_owners
                                        .into_iter()
                                        .map(|owner| {
                                            chip(owner, cx)
                                                .max_w(px(OWNER_MAX_WIDTH))
                                                .overflow_hidden()
                                        })
                                        .collect::<Vec<_>>(),
                                )
                                .when(partial, |this| this.child(chip("partial", cx)))
                                .when_some(mismatch, |this, reason| {
                                    let tip = reason.clone();
                                    this.child(
                                        h_flex()
                                            .id(SharedString::from(format!("mismatch-{index}")))
                                            .min_w_0()
                                            .flex_1()
                                            .gap_0p5()
                                            .overflow_hidden()
                                            .tooltip(Tooltip::text(tip))
                                            .child(
                                                Icon::new(IconName::Warning)
                                                    .size(IconSize::XSmall)
                                                    .color(Color::Custom(warn)),
                                            )
                                            .child(
                                                Label::new(reason)
                                                    .size(LabelSize::XSmall)
                                                    .truncate()
                                                    .color(Color::Custom(warn)),
                                            ),
                                    )
                                }),
                        )
                    })
                    .into_any_element()
            }
            Row::Deliverable {
                key,
                parent_key,
                owners,
                depth,
                number,
                title,
                state,
                step,
                progress,
                target,
                error,
                expandable,
                expanded,
                doc,
            } => {
                let color = style::step_state_color(state, status, colors);
                let selected = self.selected.as_deref() == Some(key.as_str());
                let owner_chips: Vec<String> = if thread_view { owners } else { vec![] };
                let jump_id = format!("jump-pr-{index}");
                // Same fixed right side as a node row: the step text, the bar, n/m.
                let step_text = error.or(step).unwrap_or_else(|| state.text().to_string());
                let step_tip = step_text.clone();
                let chevron_key = key.clone();
                let click_key = key.clone();
                let click_target = target.clone();
                let line = h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_1()
                    .child(if expandable {
                        div()
                            .w(px(16.))
                            .flex_none()
                            .debug_selector(|| format!("steps-{index}"))
                            .child(
                                IconButton::new(
                                    SharedString::from(format!("steps-{index}")),
                                    if expanded {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    },
                                )
                                .icon_size(IconSize::XSmall)
                                .tooltip(Tooltip::text(if expanded {
                                    "Hide steps"
                                } else {
                                    "Show steps"
                                }))
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_steps(&chevron_key, cx);
                                    },
                                )),
                            )
                            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation()
                            })
                            .into_any_element()
                    } else {
                        div().w(px(16.)).flex_none().into_any_element()
                    })
                    .child(
                        Icon::new(if doc {
                            IconName::FileTextOutlined
                        } else {
                            step_glyph(state)
                        })
                        .size(IconSize::XSmall)
                        .color(Color::Custom(color)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(TITLE_MIN_WIDTH))
                            .overflow_hidden()
                            .debug_selector(|| format!("title-{index}"))
                            .child(
                                Label::new(match (doc, title.is_empty()) {
                                    (true, true) => number,
                                    (true, false) => title,
                                    (false, _) => format!("#{number} {title}"),
                                })
                                .size(LabelSize::Small)
                                .truncate(),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_shrink(1.)
                            .min_w_0()
                            .gap_1()
                            .child(
                                div()
                                    .id(SharedString::from(format!("step-text-{index}")))
                                    .w(px(PR_STEP_WIDTH))
                                    .flex_shrink(1.)
                                    .min_w_0()
                                    .overflow_hidden()
                                    .tooltip(Tooltip::text(step_tip))
                                    .child(
                                        Label::new(step_text)
                                            .size(LabelSize::XSmall)
                                            .color(Color::Custom(color))
                                            .truncate(),
                                    ),
                            )
                            .child(bar(&progress, color, cx).flex_none())
                            .child(
                                div()
                                    .w(px(COUNT_WIDTH))
                                    .flex_none()
                                    .debug_selector(|| format!("count-{index}"))
                                    .child(
                                        Label::new(progress_text(&progress))
                                            .size(LabelSize::XSmall),
                                    ),
                            )
                            .when(thread_view, |this| {
                                this.child(jump_button(
                                    jump_id,
                                    key.clone(),
                                    parent_key.clone(),
                                    cx,
                                ))
                            }),
                    );
                v_flex()
                    .id(SharedString::from(format!("pr-{index}")))
                    .w_full()
                    .min_w_0()
                    .flex_none()
                    .debug_selector(|| format!("row-{index}"))
                    .py_0p5()
                    .pl(px(8. + depth as f32 * 14.))
                    .pr_2()
                    .overflow_hidden()
                    .when(target.is_some() || expandable, |this| this.cursor_pointer())
                    .when(selected, |this| this.bg(colors.element_selected))
                    .hover(|style| style.bg(colors.element_hover))
                    .on_click(cx.listener(move |this, _, window, cx| match &click_target {
                        Some(target) => this.open_target(target, window, cx),
                        None => this.toggle_steps(&click_key, cx),
                    }))
                    .child(line)
                    .when(!owner_chips.is_empty(), |this| {
                        this.child(
                            h_flex()
                                .w_full()
                                .min_w_0()
                                .overflow_hidden()
                                .gap_1()
                                .pl(px(28.))
                                .children(
                                    owner_chips
                                        .into_iter()
                                        .map(|owner| {
                                            chip(owner, cx)
                                                .max_w(px(OWNER_MAX_WIDTH))
                                                .overflow_hidden()
                                        })
                                        .collect::<Vec<_>>(),
                                ),
                        )
                    })
                    .into_any_element()
            }
            Row::Step {
                depth,
                label,
                state,
            } => {
                let color = style::step_state_color(state, status, colors);
                h_flex()
                    .id(SharedString::from(format!("step-{index}")))
                    .w_full()
                    .min_w_0()
                    .flex_none()
                    .gap_1p5()
                    .py_0p5()
                    .pl(px(8. + depth as f32 * 14. + 18.))
                    .pr_2()
                    .overflow_hidden()
                    .child(
                        Icon::new(step_glyph(state))
                            .size(IconSize::XSmall)
                            .color(Color::Custom(color)),
                    )
                    .child(
                        Label::new(label)
                            .size(LabelSize::XSmall)
                            .color(Color::Custom(color))
                            .truncate(),
                    )
                    .into_any_element()
            }
            Row::UnfiledHeader { count, expanded } => h_flex()
                .id("unfiled")
                .w_full()
                .flex_none()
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
                .flex_none()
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
        self.store.update(cx, |store, _| store.mark_rendered());
        let notes = self.notes(cx);
        let rows = self.rows(cx);
        let store = self.store.read(cx);
        let active = self.active(store);
        let loading = matches!(active.data, Data::Loading);
        let refresh_failed = active.refresh_failed.clone();
        let running = store.is_running();
        let thread_view = self.view == View::Thread;
        let follow = self.follow;
        let thread_title = self.thread_title.clone();
        let no_sessions = thread_view
            && self.thread_ids.as_ref().is_some_and(|ids| ids.is_empty())
            && matches!(rows.as_slice(), [Row::Empty]);

        if self.scroll_to_selected {
            let selected_ix = rows.iter().position(|row| match row {
                Row::Node { key, .. } | Row::Deliverable { key, .. } => {
                    self.selected.as_deref() == Some(key.as_str())
                }
                _ => false,
            });
            if let Some(ix) = selected_ix {
                self.scroll.scroll_to_item(ix);
                self.scroll_to_selected = false;
            }
        }

        let rendered: Vec<_> = rows
            .into_iter()
            .enumerate()
            .map(|(index, row)| self.render_row(index, row, thread_view, cx))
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
                    .child(
                        // The active view has a filled button and an accent underline.
                        div()
                            .border_b_2()
                            .border_color(tab_underline(!thread_view, colors))
                            .child(
                                Button::new("deliverables-view-workstreams", "Workstreams")
                                    .style(ButtonStyle::Subtle)
                                    .toggle_state(!thread_view)
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.show_workstreams(cx)),
                                    ),
                            ),
                    )
                    .when_some(thread_title.clone(), |this, title| {
                        this.child(
                            div()
                                .border_b_2()
                                .border_color(tab_underline(thread_view, colors))
                                .child(
                                    Button::new("deliverables-view-thread", "Thread")
                                        .style(ButtonStyle::Subtle)
                                        .toggle_state(thread_view)
                                        .tooltip(Tooltip::text(title))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(ids) = this.thread_ids.clone() {
                                                let title =
                                                    this.thread_title.clone().unwrap_or_default();
                                                this.show_thread(title, ids, cx);
                                            }
                                        })),
                                ),
                        )
                    })
                    .child(div().flex_1())
                    .when(thread_view, |this| {
                        // Pin (stay on this thread) or follow the sidebar selection.
                        this.child(
                            IconButton::new(
                                "deliverables-follow",
                                if follow {
                                    IconName::Crosshair
                                } else {
                                    IconName::Pin
                                },
                            )
                            .icon_size(IconSize::Small)
                            .toggle_state(follow)
                            .tooltip(Tooltip::text(if follow {
                                "Following the selected thread (click to pin)"
                            } else {
                                "Pinned to this thread (click to follow the selection)"
                            }))
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.set_follow(!follow, cx)),
                            ),
                        )
                    })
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
                            .on_click(cx.listener(|this, _, _, cx| {
                                let scope = this.scope();
                                this.store.update(cx, |store, cx| store.refresh(scope, cx))
                            })),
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
            .when(thread_view, |this| {
                this.when_some(thread_title, |this, title| {
                    this.child(
                        div().px_2().py_0p5().child(
                            Label::new(title)
                                .size(LabelSize::XSmall)
                                .color(Color::Muted)
                                .truncate(),
                        ),
                    )
                })
            })
            .when(no_sessions, |this| {
                this.child(
                    div().p_2().child(
                        Label::new("No collector sessions under this thread.")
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
                    .track_scroll(&self.scroll)
                    .children(rendered),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::RunError;
    use crate::store::{Clock, Provider};
    use gpui::TestAppContext;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    const FIXTURE: &str = include_str!("../tests/fixtures/tree_v2.json");

    struct FakeClock(Clock, Arc<std::sync::Mutex<Instant>>);

    impl FakeClock {
        fn new() -> Self {
            let now = Arc::new(std::sync::Mutex::new(Instant::now()));
            let reader = now.clone();
            Self(Arc::new(move || *reader.lock().unwrap()), now)
        }

        /// Moves both the fake monotonic clock and gpui's test timers.
        fn advance(&self, cx: &TestAppContext, secs: u64) {
            *self.1.lock().unwrap() += Duration::from_secs(secs);
            cx.executor().advance_clock(Duration::from_secs(secs));
            cx.run_until_parked();
        }
    }

    /// Installs the global store with a counting fake provider (no subprocess, no
    /// home directory, nothing real touched).
    fn setup(
        cx: &mut TestAppContext,
        reply: impl Fn(usize) -> Result<String, RunError> + Send + Sync + 'static,
    ) -> (Entity<DeliverablesStore>, Arc<AtomicUsize>, FakeClock) {
        let (store, calls, clock, _) = setup_logged(cx, reply);
        (store, calls, clock)
    }

    type Log = Arc<std::sync::Mutex<Vec<Vec<String>>>>;

    /// `setup` plus the session list of every provider call (empty = the whole tree).
    fn setup_logged(
        cx: &mut TestAppContext,
        reply: impl Fn(usize) -> Result<String, RunError> + Send + Sync + 'static,
    ) -> (Entity<DeliverablesStore>, Arc<AtomicUsize>, FakeClock, Log) {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let log: Log = Default::default();
        let seen = log.clone();
        let provider: Provider = Arc::new(move |sessions: &[String]| {
            seen.lock().unwrap().push(sessions.to_vec());
            let n = counter.fetch_add(1, Ordering::SeqCst);
            let reply = reply(n);
            Box::pin(async move { reply })
        });
        let clock = FakeClock::new();
        let store = cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            DeliverablesStore::install(provider, clock.0.clone(), cx)
        });
        (store, calls, clock, log)
    }

    fn fixture(_: usize) -> Result<String, RunError> {
        Ok(FIXTURE.to_string())
    }

    #[gpui::test]
    async fn no_provider_runs_while_hidden_and_the_tree_renders_once_shown(
        cx: &mut TestAppContext,
    ) {
        let (store, calls, clock) = setup(cx, fixture);
        let (panel, cx) =
            cx.add_window_view(|window, cx| DeliverablesPanel::new(store.clone(), window, cx));
        clock.advance(cx, 600);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "hidden panel spawned the provider"
        );
        assert!(panel.read_with(cx, |panel, cx| panel.rows(cx).is_empty()));

        panel.update_in(cx, |panel, window, cx| panel.set_active(true, window, cx));
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let rows = panel.read_with(cx, |panel, cx| panel.rows(cx));
        assert!(
            rows.iter()
                .any(|row| matches!(row, Row::Node { title, .. } if title == "Deliverables pane"))
        );
        let notes = panel.read_with(cx, |panel, cx| panel.notes(cx));
        assert!(notes.install_not_tracked && notes.stale);
    }

    #[gpui::test]
    async fn a_drawn_panel_refreshes_every_sixty_seconds_until_hidden(cx: &mut TestAppContext) {
        let (store, calls, clock) = setup(cx, fixture);
        let (panel, cx) =
            cx.add_window_view(|window, cx| DeliverablesPanel::new(store.clone(), window, cx));
        panel.update_in(cx, |panel, window, cx| panel.set_active(true, window, cx));
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        clock.advance(cx, 61);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "drawn panel stopped refreshing"
        );

        panel.update_in(cx, |panel, window, cx| panel.set_active(false, window, cx));
        clock.advance(cx, 600);
        assert_eq!(calls.load(Ordering::SeqCst), 2, "ticked while hidden");
    }

    #[gpui::test]
    async fn many_panels_share_one_store_one_run_and_one_ticker(cx: &mut TestAppContext) {
        let (store, calls, clock) = setup(cx, fixture);
        let (a, cx_a) =
            cx.add_window_view(|window, cx| DeliverablesPanel::new(store.clone(), window, cx));
        let b =
            cx_a.new_window_entity(|window, cx| DeliverablesPanel::new(store.clone(), window, cx));
        a.update_in(cx_a, |panel, window, cx| panel.set_active(true, window, cx));
        b.update_in(cx_a, |panel, window, cx| panel.set_active(true, window, cx));
        cx_a.run_until_parked();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "two panels ran the provider twice"
        );
        clock.advance(cx_a, 61);
        assert_eq!(calls.load(Ordering::SeqCst), 2, "two panels double-polled");

        // One hides, one stays visible: polling continues. Both hide: it stops.
        a.update_in(cx_a, |panel, window, cx| {
            panel.set_active(false, window, cx)
        });
        clock.advance(cx_a, 61);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        b.update_in(cx_a, |panel, window, cx| {
            panel.set_active(false, window, cx)
        });
        clock.advance(cx_a, 600);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[gpui::test]
    async fn an_active_panel_that_never_draws_cannot_keep_polling(cx: &mut TestAppContext) {
        // A panel of a background workspace stays `set_active` but is never drawn.
        let (store, calls, clock) = setup(cx, fixture);
        let id = gpui::EntityId::from(1u64);
        store.update(cx, |store, cx| store.set_panel_visible(id, true, cx));
        cx.run_until_parked();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the first fetch is allowed"
        );
        clock.advance(cx, 600);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "undrawn panel kept polling"
        );
        store.update(cx, |store, cx| store.set_panel_visible(id, false, cx));
    }

    /// The right side (state, bar, n/m) stays on screen and the title keeps a
    /// readable width at the default 360 px and at narrower widths, with a link
    /// chip, three owners, a partial chip and a long mismatch.
    #[gpui::test]
    async fn node_rows_keep_their_right_side_and_a_title_at_narrow_widths(cx: &mut TestAppContext) {
        let (store, _, _) = setup(cx, |_| {
            Ok(include_str!("../tests/fixtures/tree_stress.json").to_string())
        });
        let (panel, cx) =
            cx.add_window_view(|window, cx| DeliverablesPanel::new(store.clone(), window, cx));
        panel.update_in(cx, |panel, window, cx| panel.set_active(true, window, cx));
        cx.run_until_parked();
        for width in [360., 300., 240.] {
            cx.simulate_resize(gpui::size(px(width), px(400.)));
            cx.run_until_parked();
            let count = cx.debug_bounds("count-0").expect("count drawn");
            // CPZED-68: the tooltip's hover target (state + bar + count) is drawn at every width,
            // even when the state text itself has collapsed.
            let target = cx
                .debug_bounds("node-state-0")
                .expect("state tooltip target");
            assert!(target.size.width > px(0.) && target.right() <= px(width));
            let title = cx.debug_bounds("title-0").expect("title drawn");
            assert!(
                count.right() <= px(width),
                "{width}px: done/total is off screen: {count:?}"
            );
            assert!(
                title.size.width >= px(TITLE_MIN_WIDTH) - px(1.),
                "{width}px: title squeezed to {:?}",
                title.size.width
            );
            assert!(
                title.right() <= count.left(),
                "{width}px: title overlaps the right side"
            );
        }
    }

    /// More rows than fit: the list scrolls, and no row is squashed (every row
    /// keeps the height it has when the tree is short).
    #[gpui::test]
    async fn rows_keep_their_full_height_when_the_tree_is_taller_than_the_panel(
        cx: &mut TestAppContext,
    ) {
        let workstreams: Vec<String> = (0..60)
            .map(|i| {
                format!(
                    r#"{{"id":"w{i}","title":"Workstream {i}","state":"building","owners":["a","b"],"link":{{"kind":"epic","ref":"CPZED-{i}"}},"progress":{{"done":1,"total":3}},"mismatch":{},"deliverables":[],"children":[]}}"#,
                    i % 2 == 0
                )
            })
            .collect();
        let tree = format!(
            r#"{{"version":2,"workstreams":[{}]}}"#,
            workstreams.join(",")
        );
        let (store, _, _) = setup(cx, move |_| Ok(tree.clone()));
        let (panel, cx) =
            cx.add_window_view(|window, cx| DeliverablesPanel::new(store.clone(), window, cx));
        panel.update_in(cx, |panel, window, cx| panel.set_active(true, window, cx));
        cx.run_until_parked();
        cx.simulate_resize(gpui::size(px(360.), px(240.)));
        cx.run_until_parked();
        const ROWS: [&str; 8] = [
            "row-0", "row-1", "row-2", "row-3", "row-4", "row-5", "row-6", "row-7",
        ];
        let mut height = |i: usize| cx.debug_bounds(ROWS[i]).map(|b| b.size.height);
        // Rows alternate between "with a mismatch line" and "chips only"; compare like with like.
        let (even, odd) = (height(0).expect("row 0"), height(1).expect("row 1"));
        assert!(
            even >= px(30.) && odd >= px(30.),
            "rows squashed: {even:?} {odd:?}"
        );
        for i in 0..8 {
            let got = height(i);
            let want = if i % 2 == 0 { even } else { odd };
            if let Some(got) = got {
                assert_eq!(got, want, "row {i} has a different height");
            }
        }
    }

    #[test]
    fn activation_priority_is_unused_by_zeds_own_panels() {
        // project 1, terminal 2, git 3, collab 5, outline 6, debug 7, agent 0,
        // test dock 200: a duplicate panics debug builds when both share a dock.
        for taken in [0, 1, 2, 3, 5, 6, 7, 200] {
            assert_ne!(ACTIVATION_PRIORITY, taken);
        }
    }

    #[gpui::test]
    async fn garbage_and_old_version_output_is_an_error_row_not_a_panic(cx: &mut TestAppContext) {
        for reply in ["not json at all", r#"{"version":1}"#, ""] {
            let (store, _, _) = setup(cx, move |_| Ok(reply.to_string()));
            let (panel, cx) =
                cx.add_window_view(|window, cx| DeliverablesPanel::new(store.clone(), window, cx));
            panel.update_in(cx, |panel, window, cx| panel.set_active(true, window, cx));
            cx.run_until_parked();
            let rows = panel.read_with(cx, |panel, cx| panel.rows(cx));
            assert!(
                matches!(rows.as_slice(), [Row::Error { text }] if !text.is_empty()),
                "{reply:?}: {rows:?}"
            );
        }
    }

    #[gpui::test]
    async fn a_failed_refresh_keeps_the_last_tree_and_says_stale(cx: &mut TestAppContext) {
        let (store, _, clock) = setup(cx, |n| {
            if n == 0 {
                Ok(r#"{"version":2,"install_tracking":true,"workstreams":[{"id":"a","title":"A"}]}"#
                    .to_string())
            } else {
                Err(RunError::TimedOut)
            }
        });
        let (panel, cx) =
            cx.add_window_view(|window, cx| DeliverablesPanel::new(store.clone(), window, cx));
        panel.update_in(cx, |panel, window, cx| panel.set_active(true, window, cx));
        cx.run_until_parked();
        assert!(!panel.read_with(cx, |panel, cx| panel.notes(cx).stale));
        clock.advance(cx, 61);
        let (rows, notes) = panel.read_with(cx, |panel, cx| (panel.rows(cx), panel.notes(cx)));
        assert!(notes.stale);
        assert!(matches!(rows.first(), Some(Row::Node { title, .. }) if title == "A"));
    }

    #[gpui::test]
    async fn an_unreachable_host_keeps_the_cache_and_names_the_host(cx: &mut TestAppContext) {
        let (store, _, clock) = setup(cx, |n| {
            if n == 0 {
                Ok(r#"{"version":2,"install_tracking":true,"workstreams":[{"id":"a","title":"A"}]}"#
                    .to_string())
            } else {
                Err(RunError::Unreachable("studio.local".into()))
            }
        });
        let (panel, cx) =
            cx.add_window_view(|window, cx| DeliverablesPanel::new(store.clone(), window, cx));
        panel.update_in(cx, |panel, window, cx| panel.set_active(true, window, cx));
        cx.run_until_parked();
        clock.advance(cx, 61);
        let (rows, notes) = panel.read_with(cx, |panel, cx| (panel.rows(cx), panel.notes(cx)));
        assert!(notes.stale);
        assert!(matches!(rows.first(), Some(Row::Node { title, .. }) if title == "A"));
        let why = store.read_with(cx, |store, _| {
            store
                .scope_data(&crate::store::Scope::Global)
                .refresh_failed
                .clone()
        });
        assert_eq!(why.as_deref(), Some("Studio unreachable (studio.local)"));
    }

    const THREAD_FIXTURE: &str = r#"{"version":2,"workstreams":[
      {"id":"ws","title":"WS","level":"workstream","state":"building","owners":["sub-a","sub-b"],
       "progress":{"done":0,"total":1},"deliverables":[],"children":[
        {"id":"task","title":"Task","level":"task","state":"building","owners":["sub-a","sub-b"],
         "progress":{"done":0,"total":1},"children":[],"deliverables":[
          {"ref":"jclyons/zed#7","title":"Shared PR","owners":["sub-a","sub-b"],
           "progress":{"done":1,"total":6}}]}]}]}"#;

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|id| id.to_string()).collect()
    }

    #[gpui::test]
    async fn the_thread_view_asks_for_exactly_its_sessions_and_never_while_hidden(
        cx: &mut TestAppContext,
    ) {
        let (store, calls, _clock, log) = setup_logged(cx, |_| Ok(THREAD_FIXTURE.to_string()));
        let (panel, cx) =
            cx.add_window_view(|window, cx| DeliverablesPanel::new(store.clone(), window, cx));
        // Hidden: choosing a thread spawns nothing.
        panel.update(cx, |panel, cx| {
            panel.show_thread("root".into(), ids(&["s-root", "s-a", "s-b"]), cx)
        });
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 0, "spawned while hidden");

        // Shown: one run, with exactly those sessions (not --all).
        panel.update_in(cx, |panel, window, cx| panel.set_active(true, window, cx));
        cx.run_until_parked();
        assert_eq!(*log.lock().unwrap(), [ids(&["s-root", "s-a", "s-b"])]);
        let rows = panel.read_with(cx, |panel, cx| panel.rows(cx));
        assert!(
            rows.iter()
                .any(|row| matches!(row, Row::Node { title, .. } if title == "Task"))
        );
    }

    #[gpui::test]
    async fn starts_deferred_by_a_chip_run_are_all_kept_and_run_afterwards(
        cx: &mut TestAppContext,
    ) {
        let (store, calls, clock, log) = setup_logged(cx, |_| Ok(THREAD_FIXTURE.to_string()));
        let (one, cx) =
            cx.add_window_view(|window, cx| DeliverablesPanel::new(store.clone(), window, cx));
        one.update(cx, |panel, cx| {
            panel.show_thread("A".into(), ids(&["a"]), cx)
        });
        let two =
            cx.new_window_entity(|window, cx| DeliverablesPanel::new(store.clone(), window, cx));
        two.update(cx, |panel, cx| {
            panel.show_thread("B".into(), ids(&["b"]), cx)
        });
        // Both panels become visible while a row-chip run is in flight.
        cx.update(|_, cx| crate::row_chips::hold_chips_running(cx, true));
        one.update_in(cx, |panel, window, cx| panel.set_active(true, window, cx));
        two.update_in(cx, |panel, window, cx| panel.set_active(true, window, cx));
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 0, "ran during a chip run");
        cx.update(|_, cx| crate::row_chips::hold_chips_running(cx, false));
        clock.advance(cx, 2);
        let asked: Vec<Vec<String>> = log.lock().unwrap().clone();
        assert!(
            asked.contains(&ids(&["a"])),
            "first deferred start lost: {asked:?}"
        );
        assert!(
            asked.contains(&ids(&["b"])),
            "second deferred start lost: {asked:?}"
        );
    }

    #[gpui::test]
    async fn a_row_shared_by_two_sub_threads_shows_once_with_both_owners(cx: &mut TestAppContext) {
        let (store, _, _) = setup(cx, |_| Ok(THREAD_FIXTURE.to_string()));
        let (panel, cx) =
            cx.add_window_view(|window, cx| DeliverablesPanel::new(store.clone(), window, cx));
        panel.update_in(cx, |panel, window, cx| panel.set_active(true, window, cx));
        panel.update(cx, |panel, cx| {
            panel.show_thread("root".into(), ids(&["sub-a", "sub-b"]), cx)
        });
        cx.run_until_parked();
        let rows = panel.read_with(cx, |panel, cx| panel.rows(cx));
        let shared: Vec<_> = rows
            .iter()
            .filter_map(|row| match row {
                Row::Deliverable { number, owners, .. } => Some((number.clone(), owners.clone())),
                _ => None,
            })
            .collect();
        // The thread view opens fully: the PR is listed without any click, once.
        assert_eq!(shared, [("7".to_string(), ids(&["sub-a", "sub-b"]))]);
    }

    #[gpui::test]
    async fn a_thread_without_sessions_runs_nothing_and_says_so(cx: &mut TestAppContext) {
        let (store, calls, _) = setup(cx, fixture);
        let (panel, cx) =
            cx.add_window_view(|window, cx| DeliverablesPanel::new(store.clone(), window, cx));
        panel.update_in(cx, |panel, window, cx| panel.set_active(true, window, cx));
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 1, "the global tree");
        panel.update(cx, |panel, cx| {
            panel.show_thread("plain terminal".into(), vec![], cx)
        });
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 1, "an empty scope spawned");
        assert_eq!(
            panel.read_with(cx, |panel, cx| panel.rows(cx)),
            [Row::Empty]
        );
    }

    #[gpui::test]
    async fn the_jump_expands_and_selects_the_row_in_the_global_view(cx: &mut TestAppContext) {
        let (store, calls, _) = setup(cx, fixture);
        let (panel, cx) =
            cx.add_window_view(|window, cx| DeliverablesPanel::new(store.clone(), window, cx));
        panel.update_in(cx, |panel, window, cx| panel.set_active(true, window, cx));
        cx.run_until_parked();
        panel.update(cx, |panel, cx| {
            panel.show_thread("t".into(), ids(&["x"]), cx)
        });
        cx.run_until_parked();
        let runs = calls.load(Ordering::SeqCst);

        // Jump from the PR row (its holder is `deliv/d2a`).
        panel.update(cx, |panel, cx| {
            panel.jump_to("deliv/d2a/jclyons/zed#40", "deliv/d2a", cx)
        });
        cx.run_until_parked();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            runs,
            "the global tree was already loaded"
        );
        let (view_is_global, selected, rows) = panel.read_with(cx, |panel, cx| {
            (
                panel.view == View::Workstreams,
                panel.selected.clone(),
                panel.rows(cx),
            )
        });
        assert!(view_is_global);
        assert_eq!(selected.as_deref(), Some("deliv/d2a/jclyons/zed#40"));
        // Every ancestor and the holder are open, so the selected PR row exists.
        assert!(rows.iter().any(|row| matches!(
            row, Row::Deliverable { key, .. } if key == "deliv/d2a/jclyons/zed#40")));
        assert!(rows.iter().any(|row| matches!(
            row, Row::Node { key, expanded: true, .. } if key == "deliv/d2a")));

        // Jumping from a node row selects that node and opens it.
        panel.update(cx, |panel, cx| {
            panel.jump_to("deliv/d2a/d2a-view", "deliv/d2a/d2a-view", cx)
        });
        let expanded = panel.read_with(cx, |panel, _| panel.expanded.clone());
        for key in ["deliv", "deliv/d2a", "deliv/d2a/d2a-view"] {
            assert!(expanded.contains(key), "{key} not open: {expanded:?}");
        }
    }

    /// A fake collector whose tree names the scope it was asked for, so a panel that
    /// renders another scope's tree is caught. `fail` makes those scopes error.
    fn setup_scoped(
        cx: &mut TestAppContext,
        fail: impl Fn(&[String]) -> bool + Send + Sync + 'static,
    ) -> (Entity<DeliverablesStore>, Log, FakeClock) {
        let log: Log = Default::default();
        let seen = log.clone();
        let provider: Provider = Arc::new(move |sessions: &[String]| {
            seen.lock().unwrap().push(sessions.to_vec());
            let title = if sessions.is_empty() {
                "GLOBAL".to_string()
            } else {
                sessions.join("+")
            };
            let reply = if fail(sessions) {
                Err(RunError::TimedOut)
            } else {
                Ok(format!(
                    r#"{{"version":2,"install_tracking":true,"workstreams":[{{"id":"w","title":"{title}"}}]}}"#
                ))
            };
            Box::pin(async move { reply })
        });
        let clock = FakeClock::new();
        let store = cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            DeliverablesStore::install(provider, clock.0.clone(), cx)
        });
        (store, log, clock)
    }

    fn first_title(panel: &Entity<DeliverablesPanel>, cx: &mut gpui::VisualTestContext) -> String {
        panel.read_with(cx, |panel, cx| {
            panel
                .rows(cx)
                .iter()
                .find_map(|row| match row {
                    Row::Node { title, .. } => Some(title.clone()),
                    _ => None,
                })
                .unwrap_or_default()
        })
    }

    #[gpui::test]
    async fn two_panels_on_two_threads_and_a_global_panel_keep_their_own_data(
        cx: &mut TestAppContext,
    ) {
        let (store, log, clock) = setup_scoped(cx, |_| false);
        let (one, cx) =
            cx.add_window_view(|window, cx| DeliverablesPanel::new(store.clone(), window, cx));
        let two =
            cx.new_window_entity(|window, cx| DeliverablesPanel::new(store.clone(), window, cx));
        let global =
            cx.new_window_entity(|window, cx| DeliverablesPanel::new(store.clone(), window, cx));
        for panel in [&one, &two, &global] {
            panel.update_in(cx, |panel, window, cx| panel.set_active(true, window, cx));
        }
        one.update(cx, |panel, cx| {
            panel.show_thread("ONE".into(), ids(&["one"]), cx)
        });
        clock.advance(cx, 1);
        two.update(cx, |panel, cx| {
            panel.show_thread("TWO".into(), ids(&["two", "2b"]), cx)
        });
        clock.advance(cx, 1);
        // Each panel renders only its own scope's tree.
        assert_eq!(first_title(&one, cx), "one");
        assert_eq!(first_title(&two, cx), "two+2b");
        assert_eq!(first_title(&global, cx), "GLOBAL");

        // The tick refreshes every shown scope once, serially; nothing crosses over.
        let before = log.lock().unwrap().len();
        clock.advance(cx, 61);
        let ran: Vec<_> = log.lock().unwrap()[before..].to_vec();
        assert_eq!(ran.len(), 3, "{ran:?}");
        for scope in [ids(&[]), ids(&["one"]), ids(&["two", "2b"])] {
            assert!(ran.contains(&scope), "{scope:?} not refreshed: {ran:?}");
        }
        assert_eq!(first_title(&one, cx), "one");
        assert_eq!(first_title(&two, cx), "two+2b");
        assert_eq!(first_title(&global, cx), "GLOBAL");
    }

    #[gpui::test]
    async fn refresh_and_staleness_belong_to_the_panels_own_scope(cx: &mut TestAppContext) {
        // Only the thread scope fails; the global panel must not look stale.
        let (store, log, clock) = setup_scoped(cx, |sessions| sessions == ["bad"]);
        let (thread, cx) =
            cx.add_window_view(|window, cx| DeliverablesPanel::new(store.clone(), window, cx));
        let global =
            cx.new_window_entity(|window, cx| DeliverablesPanel::new(store.clone(), window, cx));
        for panel in [&thread, &global] {
            panel.update_in(cx, |panel, window, cx| panel.set_active(true, window, cx));
        }
        thread.update(cx, |panel, cx| {
            panel.show_thread("T".into(), ids(&["bad"]), cx)
        });
        clock.advance(cx, 1);
        assert_eq!(first_title(&global, cx), "GLOBAL");
        let thread_rows = thread.read_with(cx, |panel, cx| panel.rows(cx));
        assert!(
            matches!(thread_rows.as_slice(), [Row::Error { .. }]),
            "{thread_rows:?}"
        );

        // Refresh from the global panel fetches the global scope, not the thread's,
        // and it is still gated by the global scope's own floor.
        let before = log.lock().unwrap().len();
        clock.advance(cx, 31);
        global.update(cx, |panel, cx| {
            let scope = panel.scope();
            panel.store.update(cx, |store, cx| store.refresh(scope, cx))
        });
        cx.run_until_parked();
        assert_eq!(log.lock().unwrap()[before..], [ids(&[])]);
        assert!(!global.read_with(cx, |panel, cx| panel.notes(cx).stale));
    }

    #[gpui::test]
    async fn a_failed_thread_refresh_marks_only_that_thread_stale(cx: &mut TestAppContext) {
        let failing = Arc::new(AtomicUsize::new(0));
        let flag = failing.clone();
        let (store, _, clock) = setup_scoped(cx, move |sessions| {
            sessions == ["t"] && flag.load(Ordering::SeqCst) > 0
        });
        let (thread, cx) =
            cx.add_window_view(|window, cx| DeliverablesPanel::new(store.clone(), window, cx));
        let global =
            cx.new_window_entity(|window, cx| DeliverablesPanel::new(store.clone(), window, cx));
        for panel in [&thread, &global] {
            panel.update_in(cx, |panel, window, cx| panel.set_active(true, window, cx));
        }
        thread.update(cx, |panel, cx| {
            panel.show_thread("T".into(), ids(&["t"]), cx)
        });
        clock.advance(cx, 1);
        failing.store(1, Ordering::SeqCst);
        clock.advance(cx, 61);
        assert!(thread.read_with(cx, |panel, cx| panel.notes(cx).stale));
        assert_eq!(first_title(&thread, cx), "t", "the older tree stays");
        assert!(!global.read_with(cx, |panel, cx| panel.notes(cx).stale));
    }

    #[gpui::test]
    async fn the_jump_highlight_fades(cx: &mut TestAppContext) {
        let (store, _, clock) = setup(cx, fixture);
        let (panel, cx) =
            cx.add_window_view(|window, cx| DeliverablesPanel::new(store.clone(), window, cx));
        panel.update_in(cx, |panel, window, cx| panel.set_active(true, window, cx));
        cx.run_until_parked();
        panel.update(cx, |panel, cx| panel.jump_to("deliv/d2a", "deliv/d2a", cx));
        assert!(panel.read_with(cx, |panel, _| panel.selected.is_some()));
        clock.advance(cx, 5);
        assert!(panel.read_with(cx, |panel, _| panel.selected.is_none()));
    }

    const D5_TREE: &str = r#"{"version":2,"install_tracking":false,"workstreams":[
      {"id":"w","level":"workstream","title":"Workstream","state":"building",
       "link":{"kind":"epic","ref":"not-a-jira-key-just-long-text"},
       "progress":{"done":1,"total":3},"children":[
        {"id":"t","level":"task","title":"Task","state":"building","progress":{"done":1,"total":2},
         "deliverables":[
          {"kind":"pr","ref":"jclyons/zed#7","title":"CPZED-D5: a very long pull request title that cannot fit",
           "url":"https://github.com/jclyons/zed/pull/7","progress":{"done":5,"total":6},"state":"active",
           "steps":[{"label":"Opened","state":"done"},{"label":"Merged","state":"done"},
                    {"label":"Installed ?","state":"unknown"}]},
          {"kind":"doc","ref":"DOCPATH","title":"d5-doc.md","progress":{"done":1,"total":2},"state":"active","steps":[]}],
         "children":[]}]}],"unfiled":[]}"#;

    fn d5_tree(doc: &crate::rows::TempDoc) -> String {
        D5_TREE.replace("DOCPATH", doc.path())
    }

    /// Opens everything and records what a click opens (no browser, no workspace).
    fn d5_panel<'a>(
        cx: &'a mut TestAppContext,
        doc: &crate::rows::TempDoc,
    ) -> (
        Entity<DeliverablesPanel>,
        Arc<std::sync::Mutex<Vec<OpenTarget>>>,
        &'a mut gpui::VisualTestContext,
    ) {
        let tree = d5_tree(doc);
        let (store, _, _) = setup(cx, move |_| Ok(tree.clone()));
        let (panel, cx) =
            cx.add_window_view(|window, cx| DeliverablesPanel::new(store.clone(), window, cx));
        let opened: Arc<std::sync::Mutex<Vec<OpenTarget>>> = Default::default();
        let sink = opened.clone();
        panel.update_in(cx, |panel, window, cx| {
            panel.opened = Some(std::rc::Rc::new(move |target| {
                sink.lock().unwrap().push(target.clone())
            }));
            panel.expanded.extend(["w".to_string(), "w/t".to_string()]);
            panel.set_active(true, window, cx);
        });
        cx.run_until_parked();
        (panel, opened, cx)
    }

    fn leak(text: String) -> &'static str {
        Box::leak(text.into_boxed_str())
    }

    /// The index of the first row matching `f`.
    fn row_index(
        panel: &Entity<DeliverablesPanel>,
        cx: &mut gpui::VisualTestContext,
        f: impl Fn(&Row) -> bool,
    ) -> usize {
        panel.read_with(cx, |panel, cx| {
            panel.rows(cx).iter().position(|r| f(r)).expect("row")
        })
    }

    #[gpui::test]
    async fn a_click_on_a_pr_row_opens_its_url_a_doc_row_its_file_and_a_chip_its_ticket(
        cx: &mut TestAppContext,
    ) {
        let temp = crate::rows::TempDoc::new("d5-doc.md");
        let (panel, opened, cx) = d5_panel(cx, &temp);
        cx.simulate_resize(gpui::size(px(360.), px(400.)));
        cx.run_until_parked();
        let pr = row_index(&panel, cx, |r| {
            matches!(r, Row::Deliverable { doc: false, .. })
        });
        let doc = row_index(&panel, cx, |r| {
            matches!(r, Row::Deliverable { doc: true, .. })
        });
        let center = |cx: &mut gpui::VisualTestContext, name: String| {
            cx.debug_bounds(leak(name)).expect("drawn").center()
        };
        let at = center(cx, format!("row-{pr}"));
        cx.simulate_click(at, gpui::Modifiers::none());
        let at = center(cx, format!("row-{doc}"));
        cx.simulate_click(at, gpui::Modifiers::none());
        // The workstream's link chip (row 0) opens its ticket, and does not toggle the row.
        let at = center(cx, "link-0".to_string());
        cx.simulate_click(at, gpui::Modifiers::none());
        assert_eq!(
            *opened.lock().unwrap(),
            [
                OpenTarget::Url("https://github.com/jclyons/zed/pull/7".into()),
                OpenTarget::File(temp.path().to_string()),
            ],
            "the chip's ref is not a Jira key, so it has no target"
        );
    }

    #[gpui::test]
    async fn a_jira_chip_click_opens_the_ticket_and_the_chevron_toggles_the_step_list(
        cx: &mut TestAppContext,
    ) {
        let temp = crate::rows::TempDoc::new("d5-doc.md");
        let tree = d5_tree(&temp).replace("not-a-jira-key-just-long-text", "CPZED-40");
        let (store, _, _) = setup(cx, move |_| Ok(tree.clone()));
        let (panel, cx) =
            cx.add_window_view(|window, cx| DeliverablesPanel::new(store.clone(), window, cx));
        let opened: Arc<std::sync::Mutex<Vec<OpenTarget>>> = Default::default();
        let sink = opened.clone();
        panel.update_in(cx, |panel, window, cx| {
            panel.opened = Some(std::rc::Rc::new(move |t| {
                sink.lock().unwrap().push(t.clone())
            }));
            panel.expanded.extend(["w".to_string(), "w/t".to_string()]);
            panel.set_active(true, window, cx);
        });
        cx.run_until_parked();
        cx.simulate_resize(gpui::size(px(360.), px(400.)));
        cx.run_until_parked();
        let at = cx.debug_bounds("link-0").expect("chip").center();
        cx.simulate_click(at, gpui::Modifiers::none());
        assert_eq!(
            *opened.lock().unwrap(),
            [OpenTarget::Url(
                "https://lyons-software.atlassian.net/browse/CPZED-40".into()
            )]
        );
        assert!(
            panel.read_with(cx, |p, _| p.expanded.contains("w")),
            "the chip click toggled the row under it"
        );
        // Expand / collapse: the chevron opens the step list without opening the PR.
        let pr = row_index(&panel, cx, |r| {
            matches!(r, Row::Deliverable { doc: false, .. })
        });
        let steps = |panel: &Entity<DeliverablesPanel>, cx: &mut gpui::VisualTestContext| {
            panel.read_with(cx, |p, cx| {
                p.rows(cx)
                    .iter()
                    .filter(|r| matches!(r, Row::Step { .. }))
                    .count()
            })
        };
        assert_eq!(steps(&panel, cx), 0);
        let _ = pr;
        let click = |cx: &mut gpui::VisualTestContext| {
            let at = cx
                .debug_bounds(leak(format!("steps-{pr}")))
                .expect("chevron")
                .center();
            cx.simulate_click(at, gpui::Modifiers::none());
        };
        click(cx);
        assert_eq!(steps(&panel, cx), 3);
        click(cx);
        assert_eq!(steps(&panel, cx), 0);
        assert_eq!(
            opened.lock().unwrap().len(),
            1,
            "toggling steps opened something"
        );
    }

    #[gpui::test]
    async fn pr_rows_keep_a_fixed_right_side_and_chips_stay_capped_at_narrow_widths(
        cx: &mut TestAppContext,
    ) {
        let temp = crate::rows::TempDoc::new("d5-doc.md");
        let (panel, _, cx) = d5_panel(cx, &temp);
        let pr = row_index(&panel, cx, |r| {
            matches!(r, Row::Deliverable { doc: false, .. })
        });
        let node = 1; // the task row
        for width in [360., 300., 240.] {
            cx.simulate_resize(gpui::size(px(width), px(400.)));
            cx.run_until_parked();
            let count = cx
                .debug_bounds(leak(format!("count-{pr}")))
                .expect("pr count");
            let node_count = cx
                .debug_bounds(leak(format!("count-{node}")))
                .expect("node count");
            let title = cx
                .debug_bounds(leak(format!("title-{pr}")))
                .expect("pr title");
            assert!(
                count.right() <= px(width),
                "{width}px: PR n/m off screen {count:?}"
            );
            assert!(
                title.size.width >= px(TITLE_MIN_WIDTH) - px(1.),
                "{width}px: PR title squeezed"
            );
            assert!(
                title.right() <= count.left(),
                "{width}px: PR title overlaps the right side"
            );
            // Same columns as a node row: the n/m column ends at the same x.
            assert_eq!(
                count.right(),
                node_count.right(),
                "{width}px: right sides differ"
            );
            assert_eq!(count.size.width, node_count.size.width);
            let chip = cx.debug_bounds("link-0").expect("link chip");
            assert!(
                chip.size.width <= px(LINK_MAX_WIDTH) + px(1.),
                "{width}px: chip {chip:?}"
            );
            assert!(chip.right() <= px(width), "{width}px: chip off screen");
            // A chip never wraps onto a second line (the row keeps its single-chip height).
            let row = cx.debug_bounds("row-0").expect("row");
            assert!(row.size.height < px(60.), "{width}px: row wrapped {row:?}");
        }
    }

    #[test]
    fn the_node_tooltip_says_the_state_and_the_count_in_full() {
        let progress = Progress { done: 3, total: 5 };
        assert_eq!(
            node_state_tip("building", &progress).as_ref(),
            "building: 3/5"
        );
    }

    #[gpui::test]
    async fn pinned_stays_on_its_thread_and_following_switches_with_the_selection(
        cx: &mut TestAppContext,
    ) {
        let temp = crate::rows::TempDoc::new("d5-doc.md");
        let tree = d5_tree(&temp);
        let (store, _, _, log) = setup_logged(cx, move |_| Ok(tree.clone()));
        let (panel, cx) =
            cx.add_window_view(|window, cx| DeliverablesPanel::new(store.clone(), window, cx));
        panel.update_in(cx, |panel, window, cx| {
            panel.set_active(true, window, cx);
            panel.show_thread("A".into(), ids(&["a"]), cx);
        });
        cx.run_until_parked();
        let thread = |panel: &Entity<DeliverablesPanel>, cx: &mut gpui::VisualTestContext| {
            panel.read_with(cx, |p, _| {
                (p.thread_title.clone(), p.thread_ids.clone(), p.follow)
            })
        };
        // Pinned (the default): a selection change is ignored.
        panel.update(cx, |p, cx| p.follow_thread("B".into(), ids(&["b"]), cx));
        assert_eq!(
            thread(&panel, cx),
            (Some("A".into()), Some(ids(&["a"])), false)
        );
        // Following: the next selection switches the thread and its collector scope.
        panel.update(cx, |p, cx| p.set_follow(true, cx));
        panel.update(cx, |p, cx| p.follow_thread("B".into(), ids(&["b"]), cx));
        cx.run_until_parked();
        assert_eq!(
            thread(&panel, cx),
            (Some("B".into()), Some(ids(&["b"])), true)
        );
        assert!(
            log.lock().unwrap().contains(&ids(&["b"])),
            "the new thread was never fetched"
        );
        // Pinning again freezes it on B.
        panel.update(cx, |p, cx| p.set_follow(false, cx));
        panel.update(cx, |p, cx| p.follow_thread("C".into(), ids(&["c"]), cx));
        assert_eq!(thread(&panel, cx).0, Some("B".into()));
        // The Workstreams view never follows, even with follow on.
        panel.update(cx, |p, cx| {
            p.set_follow(true, cx);
            p.show_workstreams(cx);
            p.follow_thread("D".into(), ids(&["d"]), cx);
        });
        assert_eq!(thread(&panel, cx).0, Some("B".into()));
        assert!(panel.read_with(cx, |p, _| p.view == View::Workstreams));
    }
}

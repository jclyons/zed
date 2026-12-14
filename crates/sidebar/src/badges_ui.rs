//! CPZed: badge chips, the right-side status glyph and the child-count chip of a
//! terminal thread row. All colors come from theme tokens (never hex); every
//! chip keeps its text so nothing is conveyed by color alone.

use agent_ui::terminal_attention::SessionState;
use gpui::{AnyElement, App, Hsla, IntoElement, ParentElement, SharedString, Styled, div, px};
use theme::{ActiveTheme as _, StatusColors, ThemeColors};
use ui::{Tooltip, prelude::*};

/// D7: this sidebar wants task chips while it is open and `deliverables.row_chip`
/// is on; repaints `cx`'s entity when the chips change.
pub(crate) fn init_task_chips<T: 'static>(
    multi_workspace: &gpui::Entity<workspace::MultiWorkspace>,
    cx: &mut gpui::Context<T>,
) {
    let chips = cpzed_deliverables::RowChipStore::global(cx);
    let weak = multi_workspace.downgrade();
    chips.update(cx, |store, _| {
        store.add_source(Box::new(move |cx| {
            let multi_workspace = weak.upgrade()?;
            Some(
                multi_workspace.read(cx).sidebar_open()
                    && agent_ui::lifecycle_config::settings(cx).deliverables_row_chip,
            )
        }));
    });
    cx.observe(&chips, |_, _, cx| cx.notify()).detach();
    // D4: from the first draw (and after every restart) the collector host follows the
    // saved attach commands, so on the MBP the global view and the chips go over ssh
    // without anyone opening a thread's Deliverables first.
    sync_collector_host(cx);
    if let Some(restore) = agent_ui::terminal_restore_store::TerminalRestoreStore::try_global(cx) {
        cx.observe(&restore, |_, _, cx| sync_collector_host(cx))
            .detach();
    }
    // CPZED-D4b: a thread opening or closing changes which saved states are live.
    if let Some(metadata) =
        agent_ui::terminal_thread_metadata_store::TerminalThreadMetadataStore::try_global(cx)
    {
        cx.observe(&metadata, |_, _, cx| sync_collector_host(cx))
            .detach();
    }
}

/// D4: points the whole-tree collector at the one ssh host every saved attach
/// command of an OPEN terminal uses (none when any attach is local, or the hosts
/// differ). Closed or orphaned saved restore states are ignored (CPZED-D4b), so a
/// leftover local `claude attach` no longer turns the host off.
pub(crate) fn sync_collector_host(cx: &App) {
    if let Some(host) = desired_collector_host(cx) {
        cpzed_deliverables::set_collector_host(host);
    }
}

/// What `sync_collector_host` sets: `None` = leave the host as it is (a store is missing),
/// `Some(host)` = set it (`Some(None)` clears it).
pub(crate) fn desired_collector_host(cx: &App) -> Option<Option<String>> {
    let restore = agent_ui::terminal_restore_store::TerminalRestoreStore::try_global(cx)?;
    // Open terminals are exactly the ones the metadata store still lists. Without the
    // store (nothing is known to be open) leave the host as it is.
    let metadata =
        agent_ui::terminal_thread_metadata_store::TerminalThreadMetadataStore::try_global(cx)?;
    let open: std::collections::HashSet<String> = metadata
        .read(cx)
        .entries()
        .map(|terminal| terminal.terminal_id.to_string())
        .collect();
    let states: Vec<(String, String)> = restore
        .read(cx)
        .states()
        .filter_map(|(id, state)| Some((id.clone(), state.init_command.clone()?)))
        .collect();
    Some(cpzed_deliverables::sole_open_host(
        states
            .iter()
            .map(|(id, command)| (id.as_str(), command.as_str())),
        |id| open.contains(id),
        |command| agent_ui::terminal_restore::attach_target(command).is_some(),
    ))
}

/// D7: the task chip of a terminal row, from the row's saved `claude attach <id>`.
/// Plain terminals and a turned-off setting have none. The setting is
/// read by the store's own poll (not per row per render). Drawing a row also tells
/// the store its id is on screen.
pub(crate) fn task_chip(id: agent_ui::TerminalId, cx: &App) -> Option<cpzed_deliverables::RowChip> {
    let store = cpzed_deliverables::RowChipStore::try_global(cx)?;
    let store = store.read(cx);
    if !store.is_enabled() {
        return None;
    }
    let command = agent_ui::terminal_restore_store::TerminalRestoreStore::try_global(cx)?
        .read(cx)
        .state(&id.to_key_string())
        .init_command?;
    let attach = cpzed_deliverables::reference_of_command(
        &command,
        agent_ui::terminal_restore::attach_target(&command),
    )?;
    store.chip_for(&attach)
}

/// Same cap as `cli::MAX_BADGES` (the CLI validates; this guards a hand-edited store).
pub(crate) const MAX_CHIPS: usize = 4;

/// What a chip's text means (drives its color).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChipKind {
    Bg,
    Fg,
    Opus,
    Sonnet,
    Fable,
    Haiku,
    Rc,
    /// The task chip of a row (D7).
    Task,
    Other,
}

impl ChipKind {
    pub(crate) fn of(text: &str) -> Self {
        match text {
            "bg" => Self::Bg,
            "fg" => Self::Fg,
            "opus" => Self::Opus,
            "sonnet" => Self::Sonnet,
            "fable" => Self::Fable,
            "haiku" => Self::Haiku,
            "rc" => Self::Rc,
            _ => Self::Other,
        }
    }
}

/// Text/border color of a chip kind, from theme tokens.
pub(crate) fn chip_accent(kind: ChipKind, colors: &ThemeColors) -> Hsla {
    match kind {
        ChipKind::Bg | ChipKind::Other => colors.text_muted,
        ChipKind::Fg => colors.text_accent,
        ChipKind::Opus => colors.terminal_ansi_magenta,
        ChipKind::Sonnet => colors.terminal_ansi_blue,
        ChipKind::Fable => colors.terminal_ansi_cyan,
        ChipKind::Haiku => colors.terminal_ansi_green,
        ChipKind::Rc => colors.terminal_ansi_yellow,
        ChipKind::Task => colors.text_accent,
    }
}

/// Minimum contrast of chip text over its own fill (WCAG AA, normal text).
pub(crate) const CHIP_TEXT_CONTRAST: f32 = 4.5;
/// Minimum contrast of a chip border (and the status glyph) over the panel.
pub(crate) const CHIP_EDGE_CONTRAST: f32 = 3.0;

/// Moves `fg` toward `toward` (the theme's text color) in 5% steps until its
/// contrast over `bg` (composited on `base`) reaches `min`. A color that is
/// already readable is returned unchanged, so a theme that passes today does
/// not change.
pub(crate) fn readable(fg: Hsla, bg: Hsla, base: Hsla, toward: Hsla, min: f32) -> Hsla {
    let mut color = fg;
    for step in 1..=20 {
        if contrast(color, bg, base) >= min {
            break;
        }
        color = fg.blend(toward.opacity(step as f32 * 0.05));
    }
    color
}

/// Text color of a chip: its accent, brightened toward the theme text color
/// until it reads at 4.5:1 over the chip's own fill.
pub(crate) fn chip_text(kind: ChipKind, colors: &ThemeColors) -> Hsla {
    readable(
        chip_accent(kind, colors),
        chip_fill(kind, colors),
        colors.panel_background,
        colors.text,
        CHIP_TEXT_CONTRAST,
    )
}

/// Border color of a chip: the accent at 60% (as before) over the panel, raised
/// until the edge reads at 3:1 against the panel.
pub(crate) fn chip_border(kind: ChipKind, colors: &ThemeColors) -> Hsla {
    let panel = colors.panel_background;
    let soft = chip_accent(kind, colors).opacity(0.6);
    if contrast(panel.blend(soft), panel, panel) >= CHIP_EDGE_CONTRAST {
        return soft;
    }
    readable(
        chip_accent(kind, colors),
        panel,
        panel,
        colors.text,
        CHIP_EDGE_CONTRAST,
    )
}

/// Fill of a chip: the accent tinted at 15% over the panel background.
pub(crate) fn chip_fill(kind: ChipKind, colors: &ThemeColors) -> Hsla {
    match kind {
        ChipKind::Bg | ChipKind::Other => colors.element_background,
        _ => chip_accent(kind, colors).opacity(0.15),
    }
}

/// Status color of a session state: working = info, blocked = warning,
/// done = success, anything else muted.
pub(crate) fn state_color(
    state: Option<SessionState>,
    status: &StatusColors,
    colors: &ThemeColors,
) -> Hsla {
    let color = match state {
        Some(SessionState::Working) => status.info,
        Some(SessionState::Blocked) => status.warning,
        Some(SessionState::Done) => status.success,
        _ => colors.text_muted,
    };
    // The glyph sits on the row (panel) background: keep it at 3:1 there.
    readable(
        color,
        gpui::transparent_black(),
        colors.panel_background,
        colors.text,
        CHIP_EDGE_CONTRAST,
    )
}

fn channel(value: f32) -> f32 {
    if value <= 0.03928 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

fn luminance(color: Hsla) -> f32 {
    let rgb = color.to_rgb();
    0.2126 * channel(rgb.r) + 0.7152 * channel(rgb.g) + 0.0722 * channel(rgb.b)
}

/// WCAG contrast ratio of `fg` over `bg` (alpha of `bg` composited on `base`).
pub(crate) fn contrast(fg: Hsla, bg: Hsla, base: Hsla) -> f32 {
    let bg = base.blend(bg);
    let (a, b) = (luminance(fg), luminance(bg));
    let (hi, lo) = if a > b { (a, b) } else { (b, a) };
    (hi + 0.05) / (lo + 0.05)
}

/// The text of the chips to draw: validated badge strings, in order.
pub(crate) fn visible_badges(badges: &[String]) -> Vec<String> {
    badges
        .iter()
        .filter(|badge| !badge.is_empty())
        .take(MAX_CHIPS)
        .cloned()
        .collect()
}

/// Tooltip of the child-count chip.
pub(crate) fn child_tooltip(count: usize) -> String {
    format!("{count} child thread{}", if count == 1 { "" } else { "s" })
}

fn chip(text: SharedString, kind: ChipKind, cx: &App) -> AnyElement {
    let colors = cx.theme().colors();
    div()
        .px_1()
        .rounded_sm()
        .border_1()
        .border_color(chip_border(kind, colors))
        .bg(chip_fill(kind, colors))
        .child(
            Label::new(text)
                .size(LabelSize::XSmall)
                .color(Color::Custom(chip_text(kind, colors))),
        )
        .into_any_element()
}

/// The task chip: a normal chip with a tooltip naming the nodes.
fn task_chip_element(text: String, tooltip: String, cx: &App) -> AnyElement {
    let colors = cx.theme().colors();
    div()
        .id("task-chip")
        .px_1()
        .rounded_sm()
        .border_1()
        .border_color(chip_border(ChipKind::Task, colors))
        .bg(chip_fill(ChipKind::Task, colors))
        .child(
            Label::new(SharedString::from(text))
                .size(LabelSize::XSmall)
                .color(Color::Custom(chip_text(ChipKind::Task, colors))),
        )
        .tooltip(Tooltip::text(tooltip))
        .into_any_element()
}

/// Solid square-cornered chip: element_selected fill, border, text.
fn child_count_chip(count: usize, cx: &App) -> AnyElement {
    let colors = cx.theme().colors();
    div()
        .id("child-count")
        .px_1()
        .border_1()
        .border_color(colors.border)
        .bg(colors.element_selected)
        .child(
            Label::new(count.to_string())
                .size(LabelSize::XSmall)
                .color(Color::Default),
        )
        .tooltip(Tooltip::text(child_tooltip(count)))
        .into_any_element()
}

/// Text and fill of the red pending badge.
/// The number keeps the editor foreground when it reads (3:1) over the red
/// fill; otherwise white or black, whichever reads better (One Dark's red
/// fill under its light foreground was 1.5:1).
pub(crate) fn pending_colors(colors: &ThemeColors, status: &StatusColors) -> (Hsla, Hsla) {
    let fill = status.error;
    let ratio = |text: Hsla| contrast(text, fill, colors.panel_background);
    let preferred = colors.editor_foreground;
    if ratio(preferred) >= CHIP_EDGE_CONTRAST {
        return (preferred, fill);
    }
    let (white, black) = (gpui::white(), gpui::black());
    (
        if ratio(white) >= ratio(black) {
            white
        } else {
            black
        },
        fill,
    )
}

/// Red numeric badge (hidden at 0).
pub(crate) fn pending_badge(count: usize, cx: &App) -> Option<AnyElement> {
    if count == 0 {
        return None;
    }
    let (text, fill) = pending_colors(cx.theme().colors(), cx.theme().status());
    Some(
        div()
            .id("pending-input")
            .px_1p5()
            .rounded_full()
            .min_w(px(16.))
            .bg(fill)
            .child(
                Label::new(count.to_string())
                    .size(LabelSize::XSmall)
                    .color(Color::Custom(text)),
            )
            .tooltip(Tooltip::text("waiting for your input"))
            .into_any_element(),
    )
}

/// Sum of blocked sessions over every attach thread: the sidebar header number.
pub(crate) fn header_total(cx: &App) -> usize {
    agent_ui::terminal_attention::TerminalAttention::try_global(cx)
        .map_or(0, |attention| attention.read(cx).total_pending())
}

/// The sidebar header's red badge: [`header_total`], hidden at 0.
pub(crate) fn header_pending(cx: &App) -> Option<AnyElement> {
    pending_badge(header_total(cx), cx).map(|badge| {
        div()
            .debug_selector(|| "sidebar-header-pending".into())
            .child(badge)
            .into_any_element()
    })
}

pub(crate) struct TrailingRow<'a> {
    pub badges: &'a [String],
    pub pending: usize,
    pub child_count: usize,
    pub glyph: Option<SharedString>,
    pub state: Option<SessionState>,
    /// The task chip (D7), dropped first when the four badge slots are taken.
    pub task: Option<&'a cpzed_deliverables::RowChip>,
}

/// One piece of the trailing area, left to right.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Part {
    Chip(String),
    /// The task chip: text and tooltip.
    Task(String, String),
    ChildCount(usize),
    Pending(usize),
    /// The status glyph: always last, i.e. at the right edge of the tile.
    Glyph(SharedString),
}

impl TrailingRow<'_> {
    pub(crate) fn parts(&self) -> Vec<Part> {
        let mut parts: Vec<Part> = visible_badges(self.badges)
            .into_iter()
            .map(Part::Chip)
            .collect();
        // The max-4 chip rule counts this chip too, and it is dropped first.
        if let Some(task) = self.task
            && parts.len() < MAX_CHIPS
        {
            parts.push(Part::Task(task.text.clone(), task.tooltip.clone()));
        }
        if self.child_count > 0 {
            parts.push(Part::ChildCount(self.child_count));
        }
        if self.pending > 0 {
            parts.push(Part::Pending(self.pending));
        }
        if let Some(glyph) = &self.glyph {
            parts.push(Part::Glyph(glyph.clone()));
        }
        parts
    }
}

/// The trailing element of a terminal row, or `None` when there is nothing.
pub(crate) fn render_trailing(row: &TrailingRow<'_>, cx: &App) -> Option<AnyElement> {
    let parts = row.parts();
    if parts.is_empty() {
        return None;
    }
    let colors = cx.theme().colors();
    let status = cx.theme().status();
    Some(
        h_flex()
            .gap_1()
            .children(parts.into_iter().filter_map(|part| {
                match part {
                    Part::Chip(text) => Some(chip(text.clone().into(), ChipKind::of(&text), cx)),
                    Part::Task(text, tooltip) => Some(task_chip_element(text, tooltip, cx)),
                    Part::ChildCount(count) => Some(child_count_chip(count, cx)),
                    Part::Pending(count) => pending_badge(count, cx),
                    Part::Glyph(glyph) => Some(
                        Label::new(glyph)
                            .size(LabelSize::Small)
                            .color(Color::Custom(state_color(row.state, status, colors)))
                            .into_any_element(),
                    ),
                }
            }))
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use theme::{StatusColors, ThemeColors};

    fn themes() -> Vec<(String, ThemeColors, StatusColors)> {
        vec![
            ("light".into(), ThemeColors::light(), StatusColors::light()),
            ("dark".into(), ThemeColors::dark(), StatusColors::dark()),
        ]
    }

    /// Every bundled theme (read-only, from `assets/themes` in the repo; no
    /// home directory, keychain or app data is touched).
    fn bundled_themes() -> Vec<(String, ThemeColors, StatusColors)> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/themes");
        let mut out = Vec::new();
        for family in std::fs::read_dir(&root).expect("assets/themes") {
            let dir = family.expect("entry").path();
            if !dir.is_dir() {
                continue;
            }
            for file in std::fs::read_dir(&dir).expect("family dir") {
                let path = file.expect("entry").path();
                if path.extension().is_none_or(|ext| ext != "json") {
                    continue;
                }
                let bytes = std::fs::read(&path).expect("read theme");
                let content = theme_settings::deserialize_user_theme(&bytes).expect("parse theme");
                for theme in theme_settings::refine_theme_family(content).themes {
                    out.push((
                        theme.name.to_string(),
                        theme.styles.colors.clone(),
                        theme.styles.status.clone(),
                    ));
                }
            }
        }
        out
    }

    fn every_theme() -> Vec<(String, ThemeColors, StatusColors)> {
        let mut all = themes();
        all.extend(bundled_themes());
        all
    }

    const KINDS: [ChipKind; 9] = [
        ChipKind::Bg,
        ChipKind::Fg,
        ChipKind::Opus,
        ChipKind::Sonnet,
        ChipKind::Fable,
        ChipKind::Haiku,
        ChipKind::Rc,
        ChipKind::Task,
        ChipKind::Other,
    ];

    #[test]
    fn bundled_themes_include_gruvbox_dark_and_light_and_dark_variants() {
        let names: Vec<String> = bundled_themes()
            .into_iter()
            .map(|(name, ..)| name)
            .collect();
        for expected in [
            "Gruvbox Dark",
            "Gruvbox Dark Hard",
            "Gruvbox Dark Soft",
            "One Dark",
        ] {
            assert!(
                names.iter().any(|name| name == expected),
                "{expected} in {names:?}"
            );
        }
        assert!(names.len() >= 10, "{names:?}");
    }

    #[test]
    fn chip_text_border_and_glyph_meet_contrast_in_every_bundled_theme() {
        for (name, colors, status) in every_theme() {
            let colors = &colors;
            for kind in KINDS {
                let text = contrast(
                    chip_text(kind, colors),
                    chip_fill(kind, colors),
                    colors.panel_background,
                );
                assert!(text >= CHIP_TEXT_CONTRAST, "{name} {kind:?} text {text}");
                let border = contrast(
                    colors.panel_background.blend(chip_border(kind, colors)),
                    colors.panel_background,
                    colors.panel_background,
                );
                assert!(
                    border >= CHIP_EDGE_CONTRAST,
                    "{name} {kind:?} border {border}"
                );
            }
            for state in [
                None,
                Some(SessionState::Working),
                Some(SessionState::Blocked),
                Some(SessionState::Done),
                Some(SessionState::Other),
            ] {
                let glyph = contrast(
                    state_color(state, &status, colors),
                    gpui::transparent_black(),
                    colors.panel_background,
                );
                assert!(
                    glyph >= CHIP_EDGE_CONTRAST,
                    "{name} {state:?} glyph {glyph}"
                );
            }
        }
    }

    #[test]
    fn readable_colors_never_get_worse_than_the_raw_accent() {
        // A theme that already passes keeps its color exactly (light themes
        // do not regress): `readable` only moves a failing color.
        for (name, colors, _) in every_theme() {
            let colors = &colors;
            for kind in KINDS {
                let accent = chip_accent(kind, colors);
                let fill = chip_fill(kind, colors);
                let before = contrast(accent, fill, colors.panel_background);
                let after = contrast(chip_text(kind, colors), fill, colors.panel_background);
                assert!(
                    after + 0.001 >= before,
                    "{name} {kind:?} {before} -> {after}"
                );
                if before >= CHIP_TEXT_CONTRAST {
                    assert_eq!(chip_text(kind, colors), accent, "{name} {kind:?}");
                }
            }
        }
    }

    #[test]
    fn kinds_map_from_text() {
        assert_eq!(ChipKind::of("bg"), ChipKind::Bg);
        assert_eq!(ChipKind::of("rc"), ChipKind::Rc);
        assert_eq!(ChipKind::of("opus"), ChipKind::Opus);
        assert_eq!(ChipKind::of("whatever"), ChipKind::Other);
        assert_eq!(ChipKind::of("Opus"), ChipKind::Other);
    }

    #[test]
    fn model_chips_differ_in_both_themes() {
        for (_name, colors, _) in themes() {
            let colors = &colors;
            let all = [
                ChipKind::Opus,
                ChipKind::Sonnet,
                ChipKind::Fable,
                ChipKind::Haiku,
            ];
            for (i, a) in all.iter().enumerate() {
                for b in &all[i + 1..] {
                    assert_ne!(
                        chip_accent(*a, colors),
                        chip_accent(*b, colors),
                        "{a:?} vs {b:?}"
                    );
                }
            }
            assert_ne!(
                chip_accent(ChipKind::Bg, colors),
                chip_accent(ChipKind::Fg, colors)
            );
        }
    }

    #[test]
    fn chip_text_is_readable_in_light_and_dark() {
        for (name, colors, status) in every_theme() {
            let colors = &colors;
            for kind in KINDS {
                let ratio = contrast(
                    chip_text(kind, colors),
                    chip_fill(kind, colors),
                    colors.panel_background,
                );
                assert!(ratio >= 3.0, "{name} {kind:?} contrast {ratio}");
            }
            // Red pending badge: its number over status.error.
            let (text, fill) = pending_colors(colors, &status);
            let ratio = contrast(text, fill, colors.panel_background);
            assert!(ratio >= 3.0, "{name} pending badge contrast {ratio}");
            // Child-count chip: text over element_selected.
            let ratio = contrast(
                colors.text,
                colors.element_selected,
                colors.panel_background,
            );
            assert!(ratio >= 3.0, "{name} child count contrast {ratio}");
        }
    }

    #[test]
    fn state_colors_follow_the_status_mapping() {
        // The raw status color is used unchanged when it already reads at 3:1
        // on the panel; otherwise it is moved toward the theme text color.
        for (name, colors, status) in every_theme() {
            let (colors, status) = (&colors, &status);
            for (state, raw) in [
                (Some(SessionState::Working), status.info),
                (Some(SessionState::Blocked), status.warning),
                (Some(SessionState::Done), status.success),
                (Some(SessionState::Other), colors.text_muted),
                (None, colors.text_muted),
            ] {
                let got = state_color(state, status, colors);
                let raw_ratio = contrast(raw, gpui::transparent_black(), colors.panel_background);
                if raw_ratio >= CHIP_EDGE_CONTRAST {
                    assert_eq!(got, raw, "{name} {state:?}");
                } else {
                    assert_ne!(got, raw, "{name} {state:?}");
                }
            }
        }
    }

    #[test]
    fn badges_are_capped_and_blanks_dropped() {
        let many: Vec<String> = ["a", "", "b", "c", "d", "e"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(visible_badges(&many), ["a", "b", "c", "d"]);
        assert!(visible_badges(&[]).is_empty());
    }

    fn task(text: &str) -> cpzed_deliverables::RowChip {
        cpzed_deliverables::RowChip {
            text: text.into(),
            tooltip: format!("{text}: a task"),
        }
    }

    #[test]
    fn task_chip_follows_the_badges_and_is_dropped_first_at_four() {
        let chip = task("d7");
        let few: Vec<String> = vec!["bg".into(), "opus".into()];
        let mut with_task = row(&few, 1, 0, Some("✳"));
        with_task.task = Some(&chip);
        assert_eq!(
            with_task.parts(),
            [
                Part::Chip("bg".into()),
                Part::Chip("opus".into()),
                Part::Task("d7".into(), "d7: a task".into()),
                Part::ChildCount(1),
                Part::Glyph("✳".into()),
            ]
        );
        // Four badges fill the max-4 chip slots: the task chip is the one dropped.
        let full: Vec<String> = ["a", "b", "c", "d", "e"].map(String::from).to_vec();
        let mut crowded = row(&full, 0, 0, None);
        crowded.task = Some(&chip);
        let parts = crowded.parts();
        assert_eq!(parts.len(), 4);
        assert!(!parts.iter().any(|part| matches!(part, Part::Task(..))));
        // Three badges leave one slot for it.
        let three: Vec<String> = ["a", "b", "c"].map(String::from).to_vec();
        let mut room = row(&three, 0, 0, None);
        room.task = Some(&chip);
        assert_eq!(room.parts().len(), 4);
    }

    #[test]
    fn task_chip_alone_is_a_row_with_one_part() {
        let chip = task("d7");
        let mut only = row(&[], 0, 0, None);
        only.task = Some(&chip);
        assert_eq!(only.parts(), [Part::Task("d7".into(), "d7: a task".into())]);
    }

    #[test]
    fn child_tooltip_pluralizes() {
        assert_eq!(child_tooltip(1), "1 child thread");
        assert_eq!(child_tooltip(3), "3 child threads");
    }

    #[test]
    fn contrast_is_symmetric_and_bounded() {
        let black = gpui::black();
        let white = gpui::white();
        let r = contrast(black, white, white);
        assert!(r > 20.0 && r <= 21.1);
        assert!((contrast(white, black, white) - r).abs() < 0.01);
    }

    fn row<'a>(
        badges: &'a [String],
        child_count: usize,
        pending: usize,
        glyph: Option<&str>,
    ) -> TrailingRow<'a> {
        TrailingRow {
            badges,
            pending,
            child_count,
            glyph: glyph.map(|g| g.to_string().into()),
            state: None,
            task: None,
        }
    }

    #[test]
    fn glyph_is_the_rightmost_part() {
        let badges = vec!["bg".to_string(), "opus".to_string()];
        let parts = row(&badges, 2, 1, Some("✳")).parts();
        assert_eq!(
            parts,
            [
                Part::Chip("bg".into()),
                Part::Chip("opus".into()),
                Part::ChildCount(2),
                Part::Pending(1),
                Part::Glyph("✳".into()),
            ]
        );
        assert!(matches!(parts.last(), Some(Part::Glyph(_))));
    }

    #[test]
    fn child_count_is_hidden_at_zero_and_exact_for_one_and_many() {
        for (count, expected) in [(0, false), (1, true), (7, true)] {
            let parts = row(&[], count, 0, None).parts();
            assert_eq!(
                parts.contains(&Part::ChildCount(count)),
                expected,
                "{count}"
            );
            assert_eq!(parts.is_empty(), !expected);
        }
    }

    #[test]
    fn pending_is_hidden_at_zero_and_nothing_means_no_parts() {
        assert!(row(&[], 0, 0, None).parts().is_empty());
        assert_eq!(row(&[], 0, 3, None).parts(), [Part::Pending(3)]);
    }

    #[test]
    fn worst_case_trailing_row_is_bounded_and_keeps_every_part() {
        // The title area truncates before the trailing row (the row is
        // `flex_none` and the fades never cover it), so the widest row must
        // stay bounded: 4 chips + child count + pending + glyph.
        let badges: Vec<String> = (0..9).map(|i| format!("chip{i}-12chars")).collect();
        let parts = row(&badges, 3, 2, Some("✳")).parts();
        assert_eq!(parts.len(), 7);
        assert_eq!(
            parts
                .iter()
                .filter(|part| matches!(part, Part::Chip(_)))
                .count(),
            4
        );
        assert!(matches!(parts.last(), Some(Part::Glyph(_))));
    }
}

//! CPZed: colors of the Deliverables panel. All from theme tokens (never hex).
//! Every state also has text or a glyph, so nothing is conveyed by color alone.
//! The contrast helpers mirror `sidebar::badges_ui` (WCAG ratio, `readable`
//! nudging toward the text color); they are copied because that crate is
//! `pub(crate)` and heavy to depend on.

use gpui::Hsla;
use theme::{StatusColors, ThemeColors};

use crate::model::{NodeState, StepState};

/// Minimum contrast of chip text over its own fill (WCAG AA, normal text).
pub const TEXT_CONTRAST: f32 = 4.5;
/// Minimum contrast of a glyph or bar fill over the panel (WCAG non-text).
pub const EDGE_CONTRAST: f32 = 3.0;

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
pub fn contrast(fg: Hsla, bg: Hsla, base: Hsla) -> f32 {
    let bg = base.blend(bg);
    let (a, b) = (luminance(fg), luminance(bg));
    let (hi, lo) = if a > b { (a, b) } else { (b, a) };
    (hi + 0.05) / (lo + 0.05)
}

/// Moves `fg` toward `toward` in 5% steps until it reads at `min` over `bg`.
pub fn readable(fg: Hsla, bg: Hsla, base: Hsla, toward: Hsla, min: f32) -> Hsla {
    let mut color = fg;
    for step in 1..=20 {
        if contrast(color, bg, base) >= min {
            break;
        }
        color = fg.blend(toward.opacity(step as f32 * 0.05));
    }
    color
}

/// Glyph / bar color of a node state, readable on the panel background.
pub fn node_state_color(state: NodeState, status: &StatusColors, colors: &ThemeColors) -> Hsla {
    let raw = match state {
        NodeState::Done => status.success,
        NodeState::Building => status.info,
        NodeState::Review => status.warning,
        NodeState::Queued | NodeState::Parked | NodeState::Other => colors.text_muted,
    };
    on_panel(raw, colors)
}

/// Glyph color of a deliverable step state.
pub fn step_state_color(state: StepState, status: &StatusColors, colors: &ThemeColors) -> Hsla {
    let raw = match state {
        StepState::Done => status.success,
        StepState::Active => status.info,
        StepState::Blocked => status.error,
        StepState::Todo | StepState::Unknown => colors.text_muted,
    };
    on_panel(raw, colors)
}

/// The mismatch glyph.
pub fn mismatch_color(status: &StatusColors, colors: &ThemeColors) -> Hsla {
    on_panel(status.warning, colors)
}

/// Error rows and the "stale" banner.
pub fn error_color(status: &StatusColors, colors: &ThemeColors) -> Hsla {
    on_panel(status.error, colors)
}

fn on_panel(raw: Hsla, colors: &ThemeColors) -> Hsla {
    readable(
        raw,
        gpui::transparent_black(),
        colors.panel_background,
        colors.text,
        EDGE_CONTRAST,
    )
}

/// Chip fill: the accent tinted at 15% over the panel.
pub fn chip_fill(colors: &ThemeColors) -> Hsla {
    colors.element_background
}

/// Chip text (owners, link, header notes): muted text brightened until it
/// reads at 4.5:1 over the chip fill.
pub fn chip_text(colors: &ThemeColors) -> Hsla {
    readable(
        colors.text_muted,
        chip_fill(colors),
        colors.panel_background,
        colors.text,
        TEXT_CONTRAST,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use theme::{StatusColors, ThemeColors};

    /// Every bundled theme, read-only from `assets/themes` in the repo (no home
    /// directory, keychain or app data is touched).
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

    const NODE_STATES: [NodeState; 6] = [
        NodeState::Queued,
        NodeState::Building,
        NodeState::Review,
        NodeState::Done,
        NodeState::Parked,
        NodeState::Other,
    ];
    const STEP_STATES: [StepState; 5] = [
        StepState::Todo,
        StepState::Active,
        StepState::Blocked,
        StepState::Done,
        StepState::Unknown,
    ];

    #[test]
    fn bundled_themes_cover_light_and_dark() {
        let themes = bundled_themes();
        assert!(themes.len() >= 10, "{}", themes.len());
        let panel_lum = |colors: &ThemeColors| luminance(colors.panel_background);
        assert!(
            themes.iter().any(|(_, colors, _)| panel_lum(colors) > 0.5),
            "no light theme"
        );
        assert!(
            themes.iter().any(|(_, colors, _)| panel_lum(colors) < 0.1),
            "no dark theme"
        );
    }

    #[test]
    fn glyphs_chips_and_notes_meet_contrast_in_every_bundled_theme() {
        for (name, colors, status) in bundled_themes() {
            let colors = &colors;
            let panel = colors.panel_background;
            for state in NODE_STATES {
                let c = contrast(
                    node_state_color(state, &status, colors),
                    gpui::transparent_black(),
                    panel,
                );
                assert!(c >= EDGE_CONTRAST, "{name} node {state:?} {c}");
            }
            for state in STEP_STATES {
                let c = contrast(
                    step_state_color(state, &status, colors),
                    gpui::transparent_black(),
                    panel,
                );
                assert!(c >= EDGE_CONTRAST, "{name} step {state:?} {c}");
            }
            for (what, color) in [
                ("mismatch", mismatch_color(&status, colors)),
                ("error", error_color(&status, colors)),
            ] {
                let c = contrast(color, gpui::transparent_black(), panel);
                assert!(c >= EDGE_CONTRAST, "{name} {what} {c}");
            }
            let text = contrast(chip_text(colors), chip_fill(colors), panel);
            assert!(text >= TEXT_CONTRAST, "{name} chip text {text}");
        }
    }

    #[test]
    fn a_readable_color_is_returned_unchanged() {
        for (name, colors, status) in bundled_themes() {
            let raw = status.success;
            let c = contrast(raw, gpui::transparent_black(), colors.panel_background);
            if c >= EDGE_CONTRAST {
                assert_eq!(
                    node_state_color(NodeState::Done, &status, &colors),
                    raw,
                    "{name}"
                );
            }
        }
    }
}

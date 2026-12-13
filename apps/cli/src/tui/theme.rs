//! Semantic color theme for the terminal UI.
//!
//! Every renderer asks for a role (`muted`, `error`, `code`, …) instead of a
//! concrete color, so one place decides how Ronin looks on dark, light, and
//! colorless (`NO_COLOR`) terminals.

use crate::config::{PermissionMode, ThemeMode};
use ratatui::style::{Color, Modifier, Style};

/// Semantic tone for transcript notes and status messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tone {
    Muted,
    Success,
    Warning,
    Error,
}

/// Resolved styles for each semantic role in the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Theme {
    /// Primary prose.
    pub text: Style,
    /// Emphasized prose (user prompts, titles).
    pub strong: Style,
    /// Secondary details, hints, and metadata.
    pub muted: Style,
    /// Brand accent: markers, selection, headings.
    pub accent: Style,
    pub success: Style,
    pub warning: Style,
    pub error: Style,
    pub info: Style,
    /// Rare highlights such as plan mode and diff hunk headers.
    pub special: Style,
    /// Inline code spans and fenced code bodies.
    pub code: Style,
    /// Panel borders and code-block rails.
    pub border: Style,
}

struct Palette {
    text: Color,
    strong: Color,
    muted: Color,
    accent: Color,
    success: Color,
    warning: Color,
    error: Color,
    info: Color,
    special: Color,
    code: Color,
}

impl Theme {
    /// Resolves the theme for `mode`, honoring the `NO_COLOR` convention:
    /// when `NO_COLOR` is set to a non-empty value only text modifiers are used.
    pub(crate) fn resolve(mode: ThemeMode) -> Self {
        let no_color = match std::env::var_os("NO_COLOR") {
            Some(value) => !value.is_empty(),
            None => false,
        };
        Self::build(mode, no_color)
    }

    pub(crate) fn build(mode: ThemeMode, no_color: bool) -> Self {
        if no_color {
            return Self::monochrome();
        }
        let palette = match mode {
            // ANSI colors follow the user's terminal palette, and `Reset`
            // keeps prose in the terminal's own foreground, so Auto stays
            // legible on both dark and light backgrounds.
            ThemeMode::Auto => Palette {
                text: Color::Reset,
                strong: Color::Reset,
                muted: Color::DarkGray,
                accent: Color::Cyan,
                success: Color::Green,
                warning: Color::Yellow,
                error: Color::Red,
                info: Color::Blue,
                special: Color::Magenta,
                code: Color::Magenta,
            },
            // One Dark inspired, approximated with 256-color indexes so it
            // renders consistently without truecolor support.
            ThemeMode::Dark => Palette {
                text: Color::Indexed(249),
                strong: Color::Indexed(253),
                muted: Color::Indexed(242),
                accent: Color::Indexed(75),
                success: Color::Indexed(114),
                warning: Color::Indexed(180),
                error: Color::Indexed(168),
                info: Color::Indexed(73),
                special: Color::Indexed(176),
                code: Color::Indexed(180),
            },
            ThemeMode::Light => Palette {
                text: Color::Indexed(237),
                strong: Color::Indexed(232),
                muted: Color::Indexed(245),
                accent: Color::Indexed(25),
                success: Color::Indexed(28),
                warning: Color::Indexed(130),
                error: Color::Indexed(160),
                info: Color::Indexed(31),
                special: Color::Indexed(91),
                code: Color::Indexed(94),
            },
        };
        Self::from_palette(&palette)
    }

    fn from_palette(palette: &Palette) -> Self {
        Self {
            text: Style::default().fg(palette.text),
            strong: Style::default()
                .fg(palette.strong)
                .add_modifier(Modifier::BOLD),
            muted: Style::default().fg(palette.muted),
            accent: Style::default().fg(palette.accent),
            success: Style::default().fg(palette.success),
            warning: Style::default().fg(palette.warning),
            error: Style::default().fg(palette.error),
            info: Style::default().fg(palette.info),
            special: Style::default().fg(palette.special),
            code: Style::default().fg(palette.code),
            border: Style::default().fg(palette.muted),
        }
    }

    fn monochrome() -> Self {
        let plain = Style::default();
        Self {
            text: plain,
            strong: plain.add_modifier(Modifier::BOLD),
            muted: plain.add_modifier(Modifier::DIM),
            accent: plain.add_modifier(Modifier::BOLD),
            success: plain,
            warning: plain.add_modifier(Modifier::BOLD),
            error: plain.add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            info: plain,
            special: plain.add_modifier(Modifier::ITALIC),
            code: plain,
            border: plain.add_modifier(Modifier::DIM),
        }
    }

    pub(crate) fn tone(&self, tone: Tone) -> Style {
        match tone {
            Tone::Muted => self.muted,
            Tone::Success => self.success,
            Tone::Warning => self.warning,
            Tone::Error => self.error,
        }
    }

    /// Style for a permission mode label; bypass mode is always alarming.
    pub(crate) fn mode(&self, mode: PermissionMode) -> Style {
        match mode {
            PermissionMode::Default => self.text,
            PermissionMode::AcceptEdits => self.warning,
            PermissionMode::Plan => self.special,
            PermissionMode::Auto => self.success,
            PermissionMode::Yolo => self.error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_color_never_sets_a_foreground() {
        for mode in [ThemeMode::Auto, ThemeMode::Dark, ThemeMode::Light] {
            let theme = Theme::build(mode, true);
            for style in [
                theme.text,
                theme.strong,
                theme.muted,
                theme.accent,
                theme.error,
                theme.code,
                theme.border,
            ] {
                assert_eq!(style.fg, None);
                assert_eq!(style.bg, None);
            }
        }
    }

    #[test]
    fn auto_uses_terminal_foreground_for_prose() {
        let theme = Theme::build(ThemeMode::Auto, false);
        assert_eq!(theme.text.fg, Some(Color::Reset));
        assert_eq!(theme.error.fg, Some(Color::Red));
        assert_ne!(
            Theme::build(ThemeMode::Dark, false),
            Theme::build(ThemeMode::Light, false)
        );
    }
}

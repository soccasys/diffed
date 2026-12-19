use diffed_core::{ChangeStatus, RgbColor, ThemeKind};
use gpui::{Hsla, Rgba, rgb, rgba};

/// Colorblind-safe, high-contrast theme palette for Dark and Light modes.
#[derive(Debug, Clone, Copy)]
pub struct UiTheme {
    pub kind: ThemeKind,
    pub window_bg: Rgba,
    pub titlebar_bg: Rgba,
    pub toolbar_bg: Rgba,
    pub sidebar_bg: Rgba,
    pub panel_bg: Rgba,
    pub elevated_bg: Rgba,
    pub border: Rgba,
    pub border_strong: Rgba,

    pub text: Rgba,
    pub text_muted: Rgba,
    pub text_dim: Rgba,
    pub accent: Rgba,
    pub accent_bg: Rgba,

    pub hover_bg: Rgba,
    pub active_bg: Rgba,
    pub close_hover_bg: Rgba,

    // Diff row tints
    pub row_added_bg: Rgba,
    pub row_deleted_bg: Rgba,
    pub row_modified_left_bg: Rgba,
    pub row_modified_right_bg: Rgba,
    pub row_filler_bg: Rgba,

    // Torn-paper fold separator
    pub fold_bg: Rgba,
    pub fold_edge: Rgba,

    // Stronger intraline tints
    pub intra_added_bg: Rgba,
    pub intra_deleted_bg: Rgba,

    // Search highlights
    pub search_match_bg: Rgba,
    pub search_active_bg: Rgba,

    // Gutter & badges
    pub gutter_added: Rgba,
    pub gutter_deleted: Rgba,
    pub gutter_modified: Rgba,
    pub badge_renamed: Rgba,
    pub badge_untracked: Rgba,
    pub reviewed_fg: Rgba,
    pub stale_fg: Rgba,
    pub warning_bg: Rgba,
    pub warning_fg: Rgba,
    pub error_bg: Rgba,
    pub error_fg: Rgba,
}

impl UiTheme {
    pub fn for_kind(kind: ThemeKind) -> Self {
        match kind {
            ThemeKind::Dark => Self::dark(),
            ThemeKind::Light => Self::light(),
        }
    }

    pub fn dark() -> Self {
        Self {
            kind: ThemeKind::Dark,
            window_bg: rgb(0x14171d),
            titlebar_bg: rgb(0x101318),
            toolbar_bg: rgb(0x191d25),
            sidebar_bg: rgb(0x161a21),
            panel_bg: rgb(0x1a1e26),
            elevated_bg: rgb(0x212631),
            border: rgb(0x2a3140),
            border_strong: rgb(0x3a4458),

            text: rgb(0xe4e8f0),
            text_muted: rgb(0xa3aec2),
            text_dim: rgb(0x6d778c),
            accent: rgb(0x68a4ff),
            accent_bg: rgba(0x3b82f633),

            hover_bg: rgb(0x232936),
            active_bg: rgb(0x2a3345),
            close_hover_bg: rgb(0xd94848),

            row_added_bg: rgba(0x22c55e22),
            row_deleted_bg: rgba(0xef444424),
            row_modified_left_bg: rgba(0xef44441c),
            row_modified_right_bg: rgba(0x22c55e1c),
            row_filler_bg: rgb(0x111419),

            fold_bg: rgb(0x222938),
            fold_edge: rgb(0x3f4c68),

            intra_added_bg: rgba(0x22c55e55),
            intra_deleted_bg: rgba(0xef444458),

            search_match_bg: rgba(0xf59e0b48),
            search_active_bg: rgba(0xf9731699),

            gutter_added: rgb(0x4ade80),
            gutter_deleted: rgb(0xf87171),
            gutter_modified: rgb(0xfbbf24),
            badge_renamed: rgb(0x60a5fa),
            badge_untracked: rgb(0xc084fc),
            reviewed_fg: rgb(0x4ade80),
            stale_fg: rgb(0xf59e0b),
            warning_bg: rgba(0xf59e0b22),
            warning_fg: rgb(0xfcd34d),
            error_bg: rgba(0xef444426),
            error_fg: rgb(0xfca5a5),
        }
    }

    pub fn light() -> Self {
        Self {
            kind: ThemeKind::Light,
            window_bg: rgb(0xf8f9fb),
            titlebar_bg: rgb(0xeceff4),
            toolbar_bg: rgb(0xf1f3f7),
            sidebar_bg: rgb(0xf3f5f8),
            panel_bg: rgb(0xffffff),
            elevated_bg: rgb(0xffffff),
            border: rgb(0xd8dee9),
            border_strong: rgb(0xb8c2d4),

            text: rgb(0x1f2430),
            text_muted: rgb(0x4c566a),
            text_dim: rgb(0x7c869a),
            accent: rgb(0x2563eb),
            accent_bg: rgba(0x2563eb1e),

            hover_bg: rgb(0xe7ebf2),
            active_bg: rgb(0xdce5f5),
            close_hover_bg: rgb(0xdc2626),

            row_added_bg: rgba(0x16a34a20),
            row_deleted_bg: rgba(0xdc262620),
            row_modified_left_bg: rgba(0xdc262618),
            row_modified_right_bg: rgba(0x16a34a18),
            row_filler_bg: rgb(0xeef1f6),

            fold_bg: rgb(0xe2e8f3),
            fold_edge: rgb(0xb0bdd4),

            intra_added_bg: rgba(0x16a34a4d),
            intra_deleted_bg: rgba(0xdc26264d),

            search_match_bg: rgba(0xf59e0b55),
            search_active_bg: rgba(0xea580c99),

            gutter_added: rgb(0x15803d),
            gutter_deleted: rgb(0xb91c1c),
            gutter_modified: rgb(0xb45309),
            badge_renamed: rgb(0x1d4ed8),
            badge_untracked: rgb(0x7e22ce),
            reviewed_fg: rgb(0x15803d),
            stale_fg: rgb(0xb45309),
            warning_bg: rgba(0xf59e0b22),
            warning_fg: rgb(0x92400e),
            error_bg: rgba(0xdc26261e),
            error_fg: rgb(0x991b1b),
        }
    }

    pub fn status_color(&self, status: ChangeStatus) -> Rgba {
        match status {
            ChangeStatus::Added => self.gutter_added,
            ChangeStatus::Deleted => self.gutter_deleted,
            ChangeStatus::Modified | ChangeStatus::TypeChanged => self.gutter_modified,
            ChangeStatus::Renamed | ChangeStatus::Copied => self.badge_renamed,
            ChangeStatus::Untracked => self.badge_untracked,
            ChangeStatus::Identical => self.text_dim,
        }
    }
}

/// Syntax color intensity mode so diff highlights remain the primary visual signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SyntaxIntensity {
    /// Toned-down syntax tint blended toward base text (default: keeps diff highlights dominant).
    #[default]
    Muted,
    /// Full `syntect` palette saturation.
    Full,
    /// Monochrome diff-first text (no syntax coloring).
    Off,
}

impl SyntaxIntensity {
    pub fn next(self) -> Self {
        match self {
            Self::Muted => Self::Full,
            Self::Full => Self::Off,
            Self::Off => Self::Muted,
        }
    }
}

/// Blends a `syntect` RGB foreground color toward the theme's base text color by `strength`
/// (`0.0` = pure base text, `1.0` = raw `syntect` color).
pub fn blend_syntax_color(c: RgbColor, base: Rgba, strength: f32) -> Hsla {
    let s = strength.clamp(0.0, 1.0);
    let r = (f32::from(c.r) / 255.0) * s + base.r * (1.0 - s);
    let g = (f32::from(c.g) / 255.0) * s + base.g * (1.0 - s);
    let b = (f32::from(c.b) / 255.0) * s + base.b * (1.0 - s);
    Rgba { r, g, b, a: 1.0 }.into()
}

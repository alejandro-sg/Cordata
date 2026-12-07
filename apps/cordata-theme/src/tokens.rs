//! The light theme's tokens: what the terminal draws on a light background (`DAY`, "Paper": cool off-white, every
//! accent held to WCAG AA on it). The terminal reads them through [`Tokens::palette`]. The field names (`amber`,
//! `teal`) are the slots' historical names, not their colours.

use crate::{Palette, Rgb};

/// The colours of one theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tokens {
    /// The conversation column.
    pub bg_main: Rgb,
    /// Side panels and the status bar.
    pub bg_panel: Rgb,
    /// Inputs and popovers.
    pub bg_input: Rgb,
    /// Titles, active items.
    pub text_primary: Rgb,
    /// Secondary values.
    pub text_secondary: Rgb,
    /// Hints, inactive tabs.
    pub text_muted: Rgb,
    /// Primary accent, focus.
    pub amber: Rgb,
    /// Healthy / done / trusted / connected.
    pub teal: Rgb,
    /// Something needs the person: an approval, a blocked agent. Used for nothing else.
    pub attention: Rgb,
    /// Destructive actions.
    pub danger: Rgb,
    /// The steel of HUD line-work.
    pub info: Rgb,
    /// What hairlines are drawn in.
    pub ink: Rgb,
}

/// Warm paper and charcoal ink for daylight. Every accent is darkened to hold WCAG AA (4.5:1) on every ground; the
/// tests below compute it.
pub const DAY: Tokens = Tokens {
    // "Paper": bone off-white, one ground for every column; hairlines separate them.
    bg_main: Rgb::hex(0xF6F4EF),
    bg_panel: Rgb::hex(0xEDEAE4),
    bg_input: Rgb::hex(0xFFFFFF),
    text_primary: Rgb::hex(0x111418),
    text_secondary: Rgb::hex(0x454B54),
    text_muted: Rgb::hex(0x565C65),
    amber: Rgb::hex(0x0A6553),
    teal: Rgb::hex(0x5B4BA8),
    attention: Rgb::hex(0x8A5100),
    danger: Rgb::hex(0xA8231B),
    info: Rgb::hex(0x3B5878),
    ink: Rgb::hex(0x111418),
};

/// What an opaque hairline is mixed at (the role palette has no alpha).
pub const LINE_HAIRLINE_OPAQUE: f64 = 0.13;

impl Tokens {
    /// The role palette, from these tokens.
    pub fn palette(&self) -> Palette {
        Palette {
            accent: self.amber,
            agent: self.teal,
            attention: self.attention,
            ok: self.teal,
            danger: self.danger,
            info: self.info,
            text: self.text_primary,
            text_secondary: self.text_secondary,
            text_dim: self.text_muted,
            ground: self.bg_main,
            surface: self.bg_panel,
            raised: self.bg_input,
            hairline: self.ink.over(self.bg_panel, LINE_HAIRLINE_OPAQUE),
            selection: self.amber.over(self.bg_main, 0.22),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grounds(t: &Tokens) -> [Rgb; 3] {
        [t.bg_main, t.bg_panel, t.bg_input]
    }

    #[test]
    fn body_text_is_aa_on_every_ground() {
        for ground in grounds(&DAY) {
            for (name, ink) in [("primary", DAY.text_primary), ("secondary", DAY.text_secondary), ("muted", DAY.text_muted)] {
                let ratio = ink.contrast(ground);
                assert!(ratio >= 4.5, "{name} on {ground:?}: {ratio:.2}");
            }
        }
    }

    #[test]
    fn accents_are_aa_on_every_ground() {
        for ground in grounds(&DAY) {
            for (name, accent) in [("amber", DAY.amber), ("teal", DAY.teal), ("attention", DAY.attention), ("danger", DAY.danger), ("info", DAY.info)] {
                let ratio = accent.contrast(ground);
                assert!(ratio >= 4.5, "{name} on {ground:?}: {ratio:.2}");
            }
        }
        assert_ne!(DAY.attention, DAY.amber, "needing you never looks like the accent");
    }

    #[test]
    fn the_derived_palette_follows_the_tokens() {
        let p = DAY.palette();
        assert_eq!(p.accent, DAY.amber);
        assert_eq!(p.ground, DAY.bg_main);
        assert!(p.text.contrast(p.selection) >= 4.5);
    }
}

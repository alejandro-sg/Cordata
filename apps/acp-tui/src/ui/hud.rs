//! HUD primitives: the small pieces of the Cordata look that more than one widget draws.
//!
//! The vocabulary is thin rules, corner brackets and segmented gauges, rather than boxes and emoji, and nothing loops.
//! Everything here is a pure function of its arguments, draws only characters present in every terminal font that has
//! box drawing, and degrades by plain truncation, so a narrow terminal loses decoration before it loses information.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

/// `⌜ text ⌝` corner brackets around a name, the way the title cards frame theirs.
pub fn bracketed(text: &str, color: Color) -> Vec<Span<'static>> {
    vec![
        Span::styled("⌜ ", Style::new().fg(Color::DarkGray)),
        Span::styled(text.to_owned(), Style::new().fg(color).add_modifier(Modifier::BOLD)),
        Span::styled(" ⌝", Style::new().fg(Color::DarkGray)),
    ]
}

/// Letter-spaced capitals, `C O R D A T A`: the wide tracking of the film's titles.
pub fn tracked(text: &str) -> String {
    text.chars().map(|c| c.to_ascii_uppercase().to_string()).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wordmark_is_letter_spaced() {
        assert_eq!(tracked("cordata"), "C O R D A T A");
    }
}

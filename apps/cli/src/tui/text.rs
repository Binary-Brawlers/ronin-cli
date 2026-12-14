//! Terminal-safe text helpers: escape-sequence sanitization, display-width
//! measurement, and grapheme-aware wrapping/truncation.
//!
//! Ratatui cells assume one printable grapheme per cell. Raw tool output can
//! carry ANSI escapes, carriage returns, and control characters that corrupt
//! the inline viewport, so every external string passes through
//! [`sanitize_terminal_text`] before rendering.

use std::{borrow::Cow, iter::Peekable, str::Chars};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Removes ANSI/VT escape sequences (CSI, OSC, DCS, and two-byte escapes),
/// carriage returns, bidi overrides, and C0/C1 control characters.
///
/// `\n` is preserved and `\t` becomes two spaces so indentation survives.
/// Printable ASCII and newlines pass through without allocation.
pub(crate) fn sanitize_terminal_text(input: &str) -> Cow<'_, str> {
    if input
        .bytes()
        .all(|byte| matches!(byte, b' '..=b'~' | b'\n'))
    {
        return Cow::Borrowed(input);
    }
    let mut output = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '\n' => output.push('\n'),
            '\t' => output.push_str("  "),
            '\x1b' => skip_escape(&mut chars),
            // C1 single-character CSI / OSC / DCS introducers.
            '\u{9b}' => skip_csi(&mut chars),
            '\u{9d}' | '\u{90}' | '\u{98}' | '\u{9e}' | '\u{9f}' => skip_string(&mut chars),
            // Bidirectional overrides can visually reorder code ("Trojan Source").
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {}
            other if other.is_control() => {}
            other => output.push(other),
        }
    }
    Cow::Owned(output)
}

fn skip_escape(chars: &mut Peekable<Chars<'_>>) {
    match chars.peek().copied() {
        Some('[') => {
            chars.next();
            skip_csi(chars);
        }
        Some(']' | 'P' | 'X' | '^' | '_') => {
            chars.next();
            skip_string(chars);
        }
        Some(_) => {
            // nF escapes carry intermediate bytes (e.g. `ESC ( B`) before
            // their final byte; plain two-byte escapes have none.
            while let Some(next) = chars.peek().copied() {
                if (' '..='/').contains(&next) {
                    chars.next();
                } else {
                    break;
                }
            }
            chars.next();
        }
        None => {}
    }
}

fn skip_csi(chars: &mut Peekable<Chars<'_>>) {
    for character in chars.by_ref() {
        if ('\x40'..='\x7e').contains(&character) {
            break;
        }
    }
}

/// Skips an OSC/DCS-style string terminated by BEL, ST (`ESC \`), or C1 ST.
fn skip_string(chars: &mut Peekable<Chars<'_>>) {
    while let Some(character) = chars.next() {
        match character {
            '\x07' | '\u{9c}' => break,
            '\x1b' => {
                if chars.peek() == Some(&'\\') {
                    chars.next();
                }
                break;
            }
            _ => {}
        }
    }
}

/// Terminal display width (CJK and emoji count as two cells).
pub(crate) fn display_width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

/// Wraps `text` to `max_width` terminal cells.
///
/// Explicit `\n` always starts a new line, words break on spaces, and words
/// longer than a line are split on grapheme boundaries. A width of zero is
/// treated as one cell so the function never loops or panics; a single
/// grapheme wider than the line still gets its own line.
pub(crate) fn wrap_display(text: &str, max_width: usize) -> Vec<String> {
    let width = max_width.max(1);
    let mut lines = Vec::new();
    for raw_line in text.split('\n') {
        wrap_line(raw_line, width, &mut lines);
    }
    lines
}

fn wrap_line(line: &str, width: usize, lines: &mut Vec<String>) {
    let mut current = String::new();
    let mut current_width = 0usize;
    let mut first_word = true;
    for word in line.split(' ') {
        let word_width = display_width(word);
        let separator = usize::from(!first_word);
        first_word = false;
        if current_width + separator + word_width <= width {
            if separator == 1 {
                current.push(' ');
            }
            current.push_str(word);
            current_width += separator + word_width;
            continue;
        }
        if !current.is_empty() {
            lines.push(std::mem::take(&mut current));
            current_width = 0;
        }
        if word_width <= width {
            current.push_str(word);
            current_width = word_width;
            continue;
        }
        for grapheme in word.graphemes(true) {
            let grapheme_width = display_width(grapheme);
            if current_width > 0 && current_width + grapheme_width > width {
                lines.push(std::mem::take(&mut current));
                current_width = 0;
            }
            current.push_str(grapheme);
            current_width += grapheme_width;
        }
    }
    lines.push(current);
}

/// Truncates `text` to at most `max_width` cells on a grapheme boundary,
/// borrowing text that fits and appending `…` on truncation when space allows.
pub(crate) fn truncate_display(text: &str, max_width: usize) -> Cow<'_, str> {
    if display_width(text) <= max_width {
        return Cow::Borrowed(text);
    }
    if max_width == 0 {
        return Cow::Borrowed("");
    }
    let budget = max_width - 1;
    let mut output = String::new();
    let mut used = 0usize;
    for grapheme in text.graphemes(true) {
        let grapheme_width = display_width(grapheme);
        if used + grapheme_width > budget {
            break;
        }
        output.push_str(grapheme);
        used += grapheme_width;
    }
    output.push('…');
    Cow::Owned(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borrows_safe_ascii_and_text_that_fits() {
        let input = " ~\nplain text";
        assert!(matches!(sanitize_terminal_text(input), Cow::Borrowed(text) if text == input));
        assert!(matches!(truncate_display("日本", 4), Cow::Borrowed("日本")));
        assert!(matches!(truncate_display("abc", 5), Cow::Borrowed("abc")));
        assert_eq!(truncate_display("abc", 0), "");
    }

    #[test]
    fn strips_ansi_osc_and_control_characters() {
        let raw = "\x1b[31mred\x1b[0m \x1b]0;title\x07ok\x1b]8;;http://x\x1b\\link\r\n\tnext\x00\x7f\u{202e}!";
        assert_eq!(sanitize_terminal_text(raw), "red oklink\n  next!");
        assert_eq!(sanitize_terminal_text("a\x1b(Bb\x1bcc"), "abc");
        assert_eq!(
            sanitize_terminal_text("unterminated \x1b["),
            "unterminated "
        );
    }

    #[test]
    fn wraps_by_display_width_and_respects_newlines() {
        assert_eq!(wrap_display("hello world", 5), ["hello", "world"]);
        assert_eq!(wrap_display("a\nb c", 80), ["a", "b c"]);
        // Each CJK character is two cells wide.
        assert_eq!(
            wrap_display("日本語テキスト", 6),
            ["日本語", "テキス", "ト"]
        );
        for line in wrap_display("https://example.com/a/very/long/url/that/never/ends", 10) {
            assert!(display_width(&line) <= 10);
        }
    }

    #[test]
    fn narrow_widths_never_panic_or_loop() {
        for width in 0..=4 {
            let lines = wrap_display("wide 日本 👨‍👩‍👧 words here", width);
            assert!(!lines.is_empty());
            for line in &lines {
                // A lone wide grapheme may exceed a 1-cell line; nothing else does.
                assert!(display_width(line) <= width.max(2));
            }
            let truncated = truncate_display("日本語テキスト", width);
            assert!(display_width(&truncated) <= width);
        }
    }

    #[test]
    fn truncates_on_grapheme_boundaries() {
        assert_eq!(truncate_display("short", 10), "short");
        assert_eq!(truncate_display("abcdef", 4), "abc…");
        assert_eq!(truncate_display("日本語", 4), "日…");
        // The family emoji is one grapheme and must never be split.
        assert_eq!(truncate_display("👨‍👩‍👧👨‍👩‍👧", 3), "👨‍👩‍👧…");
    }
}

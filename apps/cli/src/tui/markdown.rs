//! Lightweight streaming Markdown renderer for assistant answers.
//!
//! Answers arrive as a token stream and are committed to scrollback one
//! complete line at a time, so the renderer is line-oriented: it keeps only
//! the state that spans lines (whether a fenced code block is open) and turns
//! each line into wrapped, styled Ratatui lines.

use super::{
    text::{display_width, sanitize_terminal_text, wrap_display},
    theme::Theme,
};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use std::borrow::Cow;
use unicode_segmentation::UnicodeSegmentation;

/// Incremental Markdown renderer; feed it complete lines in order.
#[derive(Debug, Default)]
pub(crate) struct MarkdownStream {
    in_code_block: bool,
}

impl MarkdownStream {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Renders one source line wrapped to `width` cells.
    pub(crate) fn push_line(
        &mut self,
        raw: &str,
        width: usize,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        let width = width.max(1);
        let line = sanitize_terminal_text(raw);
        let trimmed = line.trim_start();
        if self.in_code_block {
            if trimmed.starts_with("```") {
                return self.finish(theme);
            }
            return code_lines(&line, width, theme);
        }
        if let Some(language) = trimmed.strip_prefix("```") {
            let language = language.trim();
            let header = if language.is_empty() {
                Line::from(Span::styled("╭─", theme.border))
            } else {
                Line::from(vec![
                    Span::styled("╭─ ", theme.border),
                    Span::styled(
                        language.to_owned(),
                        theme.muted.add_modifier(Modifier::BOLD),
                    ),
                ])
            };
            self.in_code_block = true;
            return vec![header];
        }
        if trimmed.is_empty() {
            return vec![Line::default()];
        }
        if is_horizontal_rule(trimmed) {
            return vec![Line::styled("─".repeat(width.min(60)), theme.border)];
        }
        if let Some((level, heading)) = parse_heading(trimmed) {
            let style = match level {
                1 => theme
                    .accent
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                2 => theme.accent.add_modifier(Modifier::BOLD),
                _ => theme.strong,
            };
            return wrap_styled(&parse_inline(heading, style, theme), width, &[], theme);
        }
        if let Some(quote) = trimmed
            .strip_prefix("> ")
            .or_else(|| (trimmed == ">").then_some(""))
        {
            let prefix = [Span::styled("│ ", theme.border)];
            let style = theme.muted.add_modifier(Modifier::ITALIC);
            return wrap_styled(&parse_inline(quote, style, theme), width, &prefix, theme);
        }
        // Cap nesting so deep indentation cannot starve the text column.
        let indent = (line.len() - trimmed.len()).min(width / 3);
        if let Some((marker, item)) = list_item(trimmed) {
            let prefix = [
                Span::raw(" ".repeat(indent)),
                Span::styled(format!("{marker} "), theme.accent),
            ];
            return wrap_styled(
                &parse_inline(item, theme.text, theme),
                width,
                &prefix,
                theme,
            );
        }
        wrap_styled(&parse_inline(&line, theme.text, theme), width, &[], theme)
    }

    /// Closes a code block the model never terminated.
    pub(crate) fn finish(&mut self, theme: &Theme) -> Vec<Line<'static>> {
        if std::mem::take(&mut self.in_code_block) {
            vec![Line::from(Span::styled("╰─", theme.border))]
        } else {
            Vec::new()
        }
    }
}

fn code_lines(line: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    wrap_display(line, width.saturating_sub(2))
        .into_iter()
        .map(|piece| {
            Line::from(vec![
                Span::styled("│ ", theme.border),
                Span::styled(piece, theme.code),
            ])
        })
        .collect()
}

fn is_horizontal_rule(line: &str) -> bool {
    let mut markers = line.chars().filter(|c| !c.is_whitespace());
    let Some(marker @ ('-' | '*' | '_')) = markers.next() else {
        return false;
    };
    markers.next() == Some(marker) && markers.next() == Some(marker) && markers.all(|c| c == marker)
}

fn parse_heading(line: &str) -> Option<(usize, &str)> {
    let level = line.chars().take_while(|c| *c == '#').count();
    if level == 0 || level > 6 {
        return None;
    }
    match line.get(level..) {
        Some(rest) if rest.starts_with(' ') => Some((level, rest.trim())),
        _ => None,
    }
}

fn list_item(line: &str) -> Option<(&str, &str)> {
    for bullet in ["- ", "* ", "+ "] {
        if let Some(item) = line.strip_prefix(bullet) {
            return Some(("•", item));
        }
    }
    let digits = line.bytes().take(10).take_while(u8::is_ascii_digit).count();
    if (1..=9).contains(&digits)
        && (line[digits..].starts_with(". ") || line[digits..].starts_with(") "))
    {
        return Some((&line[..=digits], &line[digits + 2..]));
    }
    None
}

/// Splits inline `**bold**`, `*italic*`, and `` `code` `` spans into styled
/// segments. Unmatched markers are kept literally.
pub(crate) fn parse_inline<'a>(text: &'a str, base: Style, theme: &Theme) -> Vec<(&'a str, Style)> {
    let mut segments = Vec::new();
    append_inline(text, base, theme, &mut segments);
    segments
}

/// Append nested styles directly into the same list, retaining unmatched markers in the literal.
fn append_inline<'a>(
    mut text: &'a str,
    base: Style,
    theme: &Theme,
    segments: &mut Vec<(&'a str, Style)>,
) {
    let mut offset = 0;
    while let Some(next) = text[offset..].find(['*', '`']) {
        let start = offset + next;
        // Even a rejected double marker can start another match at its second byte.
        offset = start + 1;
        let rest = &text[offset..];
        let (marker, modifier) = if text[start..].starts_with('`') {
            ("`", Modifier::empty())
        } else if rest.starts_with('*') {
            ("**", Modifier::BOLD)
        } else if rest.starts_with(char::is_whitespace) {
            continue;
        } else {
            ("*", Modifier::ITALIC)
        };
        let body = &text[start + marker.len()..];
        let closing = if marker == "*" {
            body.match_indices('*').map(|(at, _)| at).find(|&at| {
                !body[at + 1..].starts_with('*') && !body[..at].ends_with(char::is_whitespace)
            })
        } else {
            body.find(marker)
        };
        let Some(end) = closing.filter(|&end| end > 0) else {
            continue;
        };
        if start > 0 {
            segments.push((&text[..start], base));
        }
        let inner = &body[..end];
        if marker == "`" {
            segments.push((inner, base.patch(theme.code)));
        } else {
            append_inline(inner, base.add_modifier(modifier), theme, segments);
        }
        text = &body[end + marker.len()..];
        offset = 0;
    }
    if !text.is_empty() {
        segments.push((text, base));
    }
}

/// Appends `text` to `spans`, merging with the previous span when styles match.
fn push_span(spans: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if let Some(last) = spans.last_mut() {
        if last.style == style {
            last.content.to_mut().push_str(text);
            return;
        }
    }
    spans.push(Span::styled(text.to_string(), style));
}

/// Reuse one piece buffer and emit empty words for leading, repeated and trailing spaces.
fn split_words(segments: &[(&str, Style)], mut emit: impl FnMut(&[(Cow<'_, str>, Style)])) {
    let mut pieces: Vec<(Cow<'_, str>, Style)> = Vec::new();
    for &(text, style) in segments {
        for (index, piece) in text.split(' ').enumerate() {
            if index > 0 {
                emit(&pieces);
                pieces.clear();
            }
            if piece.is_empty() {
                continue;
            }
            // A grapheme can cross adjacent runs with the same style.
            match pieces.last_mut() {
                Some((previous, last_style)) if *last_style == style => {
                    previous.to_mut().push_str(piece)
                }
                _ => pieces.push((Cow::Borrowed(piece), style)),
            }
        }
    }
    emit(&pieces);
}

/// Word-wraps styled segments to `width` cells. Continuation lines get a
/// hanging indent as wide as `prefix`, and styles survive line breaks.
pub(crate) fn wrap_styled(
    segments: &[(&str, Style)],
    width: usize,
    prefix: &[Span<'static>],
    theme: &Theme,
) -> Vec<Line<'static>> {
    let prefix_width: usize = prefix.iter().map(|span| display_width(&span.content)).sum();
    let available = width.saturating_sub(prefix_width).max(1);
    let mut rows: Vec<Vec<Span<'static>>> = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut current_width = 0usize;
    let mut first_word = true;
    split_words(segments, |pieces| {
        let word_width: usize = pieces.iter().map(|(text, _)| display_width(text)).sum();
        let separator = usize::from(!first_word);
        first_word = false;
        if current_width + separator + word_width > available {
            if !current.is_empty() {
                rows.push(std::mem::take(&mut current));
                current_width = 0;
            }
        } else if separator == 1 {
            push_span(&mut current, " ", theme.text);
            current_width += 1;
        }
        if word_width <= available {
            for (text, style) in pieces {
                push_span(&mut current, text, *style);
            }
            current_width += word_width;
            return;
        }
        for (text, style) in pieces {
            for grapheme in text.graphemes(true) {
                let grapheme_width = display_width(grapheme);
                if current_width > 0 && current_width + grapheme_width > available {
                    rows.push(std::mem::take(&mut current));
                    current_width = 0;
                }
                push_span(&mut current, grapheme, *style);
                current_width += grapheme_width;
            }
        }
    });
    rows.push(current);
    let hanging = Span::raw(" ".repeat(prefix_width));
    rows.into_iter()
        .enumerate()
        .map(|(index, row)| {
            let mut spans: Vec<Span<'static>> = if index == 0 {
                prefix.to_vec()
            } else if prefix_width > 0 {
                vec![hanging.clone()]
            } else {
                Vec::new()
            };
            spans.extend(row);
            Line::from(spans)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ThemeMode;

    fn theme() -> Theme {
        Theme::build(ThemeMode::Dark, false)
    }

    fn text_of(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn fenced_code_blocks_span_multiple_lines() {
        let theme = theme();
        let mut stream = MarkdownStream::new();
        let mut rendered = Vec::new();
        for line in ["```rust", "fn main() {}", "", "```", "after"] {
            rendered.extend(stream.push_line(line, 40, &theme));
        }
        let texts: Vec<String> = rendered.iter().map(text_of).collect();
        assert_eq!(texts, ["╭─ rust", "│ fn main() {}", "│ ", "╰─", "after"]);
        assert_eq!(rendered[1].spans[1].style, theme.code);
    }

    #[test]
    fn unterminated_code_block_is_closed_on_finish() {
        let theme = theme();
        let mut stream = MarkdownStream::new();
        stream.push_line("```", 40, &theme);
        assert_eq!(stream.push_line("# not a heading", 40, &theme).len(), 1);
        assert_eq!(stream.finish(&theme).len(), 1);
        assert!(stream.finish(&theme).is_empty());
    }

    #[test]
    fn headings_lists_quotes_and_rules() {
        let theme = theme();
        let mut stream = MarkdownStream::new();
        let heading = stream.push_line("## Title", 40, &theme);
        assert_eq!(text_of(&heading[0]), "Title");
        assert!(heading[0].spans[0]
            .style
            .add_modifier
            .contains(Modifier::BOLD));
        let bullet = stream.push_line("- alpha beta gamma", 10, &theme);
        let texts: Vec<String> = bullet.iter().map(text_of).collect();
        assert_eq!(texts, ["• alpha", "  beta", "  gamma"]);
        let numbered = stream.push_line("12. first second", 12, &theme);
        assert_eq!(text_of(&numbered[0]), "12. first");
        assert_eq!(text_of(&numbered[1]), "    second");
        assert_eq!(
            text_of(&stream.push_line("> quoted", 40, &theme)[0]),
            "│ quoted"
        );
        assert_eq!(text_of(&stream.push_line("---", 5, &theme)[0]), "─────");
    }

    #[test]
    fn rules_require_three_or_more_identical_markers() {
        for rule in ["- - -", "***  *", "_\u{2003}__"] {
            assert!(is_horizontal_rule(rule));
        }
        for literal in ["", "  ", "--", "* - *", "___x", "==="] {
            assert!(!is_horizontal_rule(literal));
        }
    }

    #[test]
    fn inline_slices_preserve_nested_styles_and_literal_code() {
        let theme = theme();
        let bold = theme.text.add_modifier(Modifier::BOLD);
        assert_eq!(
            parse_inline("é**日 *本* `*x*`**!", theme.text, &theme),
            [
                ("é", theme.text),
                ("日 ", bold),
                ("本", bold.add_modifier(Modifier::ITALIC)),
                (" ", bold),
                ("*x*", bold.patch(theme.code)),
                ("!", theme.text),
            ]
        );
    }

    #[test]
    fn wraps_mixed_styles_as_one_word_and_preserves_spaces() {
        let theme = theme();
        let segments = parse_inline(" a  b**日**c ", theme.text, &theme);
        let lines = wrap_styled(&segments, 5, &[], &theme);
        assert_eq!(
            lines.iter().map(text_of).collect::<Vec<_>>(),
            [" a ", "b日c "]
        );
        let segments = parse_inline("`👨‍``👩‍👧x`", theme.text, &theme);
        let lines = wrap_styled(&segments, 2, &[], &theme);
        assert_eq!(lines.iter().map(text_of).collect::<Vec<_>>(), ["👨‍👩‍👧", "x"]);
    }

    #[test]
    fn inline_spans_keep_styles_across_wraps() {
        let theme = theme();
        let segments = parse_inline(
            "plain **bold words here** and `code` *it*",
            theme.text,
            &theme,
        );
        let bold: Vec<&(&str, Style)> = segments
            .iter()
            .filter(|(_, style)| style.add_modifier.contains(Modifier::BOLD))
            .collect();
        assert_eq!(bold.len(), 1);
        assert_eq!(bold[0].0, "bold words here");
        assert!(segments
            .iter()
            .any(|(text, style)| *text == "code" && style.fg == theme.code.fg));
        assert!(segments
            .iter()
            .any(|(text, style)| *text == "it" && style.add_modifier.contains(Modifier::ITALIC)));
        let lines = wrap_styled(&segments, 12, &[], &theme);
        assert!(lines.len() > 1);
        let bold_spans = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .filter(|span| span.style.add_modifier.contains(Modifier::BOLD))
            .count();
        assert!(bold_spans >= 2, "bold styling must survive the line break");
        for line in &lines {
            assert!(line.width() <= 12);
        }
    }

    #[test]
    fn unmatched_markers_and_arithmetic_stay_literal() {
        let theme = theme();
        let segments = parse_inline("2 * 3 * 4 and **open", theme.text, &theme);
        let joined: String = segments.iter().map(|(text, _)| *text).collect();
        assert_eq!(joined, "2 * 3 * 4 and **open");
    }
}

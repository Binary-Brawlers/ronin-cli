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
use unicode_segmentation::UnicodeSegmentation;

/// Incremental Markdown renderer; feed it complete lines in order.
#[derive(Debug, Default)]
pub(crate) struct MarkdownStream {
    /// Language of the currently open fenced code block, if any.
    code_language: Option<String>,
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
        if self.code_language.is_some() {
            if trimmed.starts_with("```") {
                self.code_language = None;
                return vec![Line::from(Span::styled("╰─", theme.border))];
            }
            return code_lines(&line, width, theme);
        }
        if let Some(language) = trimmed.strip_prefix("```") {
            let language = language.trim().to_string();
            let header = if language.is_empty() {
                Line::from(Span::styled("╭─", theme.border))
            } else {
                Line::from(vec![
                    Span::styled("╭─ ", theme.border),
                    Span::styled(language.clone(), theme.muted.add_modifier(Modifier::BOLD)),
                ])
            };
            self.code_language = Some(language);
            return vec![header];
        }
        if trimmed.is_empty() {
            return vec![Line::default()];
        }
        if is_horizontal_rule(trimmed) {
            return vec![Line::from(Span::styled(
                "─".repeat(width.min(60)),
                theme.border,
            ))];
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
        if let Some(item) = strip_bullet(trimmed) {
            let prefix = [
                Span::raw(" ".repeat(indent)),
                Span::styled("• ", theme.accent),
            ];
            return wrap_styled(
                &parse_inline(item, theme.text, theme),
                width,
                &prefix,
                theme,
            );
        }
        if let Some((marker, item)) = strip_number(trimmed) {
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
        if self.code_language.take().is_some() {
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
    let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
    compact.len() >= 3
        && ["-", "*", "_"]
            .iter()
            .any(|marker| compact.chars().all(|c| c.to_string() == *marker))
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

fn strip_bullet(line: &str) -> Option<&str> {
    ["- ", "* ", "+ "]
        .iter()
        .find_map(|marker| line.strip_prefix(marker))
}

fn strip_number(line: &str) -> Option<(&str, &str)> {
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 || digits > 9 {
        return None;
    }
    let rest = match line.get(digits..) {
        Some(rest) => rest,
        None => return None,
    };
    let marker = match line.get(..=digits) {
        Some(marker) => marker,
        None => return None,
    };
    if rest.starts_with(". ") || rest.starts_with(") ") {
        match rest.get(2..) {
            Some(item) => Some((marker, item)),
            None => None,
        }
    } else {
        None
    }
}

/// Splits inline `**bold**`, `*italic*`, and `` `code` `` spans into styled
/// segments. Unmatched markers are kept literally.
pub(crate) fn parse_inline(text: &str, base: Style, theme: &Theme) -> Vec<(String, Style)> {
    let chars: Vec<char> = text.chars().collect();
    let mut segments = Vec::new();
    let mut literal = String::new();
    let mut index = 0usize;
    while let Some(&character) = chars.get(index) {
        let next = chars.get(index + 1).copied();
        if character == '`' {
            if let Some(end) = find_from(&chars, index + 1, |c, _| c == '`') {
                if end > index + 1 {
                    flush_literal(&mut literal, base, &mut segments);
                    segments.push((collect(&chars, index + 1, end), base.patch(theme.code)));
                    index = end + 1;
                    continue;
                }
            }
        } else if character == '*' && next == Some('*') {
            let closing = find_from(&chars, index + 2, |c, at| {
                c == '*' && chars.get(at + 1) == Some(&'*')
            });
            if let Some(end) = closing {
                if end > index + 2 {
                    flush_literal(&mut literal, base, &mut segments);
                    let inner = collect(&chars, index + 2, end);
                    segments.extend(parse_inline(
                        &inner,
                        base.add_modifier(Modifier::BOLD),
                        theme,
                    ));
                    index = end + 2;
                    continue;
                }
            }
        } else if character == '*' && next.is_some_and(|c| !c.is_whitespace() && c != '*') {
            let closing = find_from(&chars, index + 1, |c, at| {
                c == '*'
                    && chars.get(at + 1) != Some(&'*')
                    && chars
                        .get(at.wrapping_sub(1))
                        .is_some_and(|p| !p.is_whitespace())
            });
            if let Some(end) = closing {
                flush_literal(&mut literal, base, &mut segments);
                let inner = collect(&chars, index + 1, end);
                segments.extend(parse_inline(
                    &inner,
                    base.add_modifier(Modifier::ITALIC),
                    theme,
                ));
                index = end + 1;
                continue;
            }
        }
        literal.push(character);
        index += 1;
    }
    flush_literal(&mut literal, base, &mut segments);
    segments
}

fn find_from(chars: &[char], start: usize, matches: impl Fn(char, usize) -> bool) -> Option<usize> {
    (start..chars.len()).find(|&at| match chars.get(at) {
        Some(&c) => matches(c, at),
        None => false,
    })
}

fn collect(chars: &[char], start: usize, end: usize) -> String {
    match chars.get(start..end) {
        Some(slice) => slice.iter().collect(),
        None => String::new(),
    }
}

fn flush_literal(literal: &mut String, style: Style, segments: &mut Vec<(String, Style)>) {
    if !literal.is_empty() {
        segments.push((std::mem::take(literal), style));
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

#[derive(Default)]
struct Word {
    pieces: Vec<(String, Style)>,
    width: usize,
}

fn split_words(segments: &[(String, Style)]) -> Vec<Word> {
    let mut words = vec![Word::default()];
    for (text, style) in segments {
        for character in text.chars() {
            if character == ' ' {
                words.push(Word::default());
                continue;
            }
            let Some(word) = words.last_mut() else {
                continue;
            };
            match word.pieces.last_mut() {
                Some((piece, piece_style)) if piece_style == style => piece.push(character),
                _ => word.pieces.push((character.to_string(), *style)),
            }
        }
    }
    for word in &mut words {
        word.width = word
            .pieces
            .iter()
            .map(|(text, _)| display_width(text))
            .sum();
    }
    words
}

/// Word-wraps styled segments to `width` cells. Continuation lines get a
/// hanging indent as wide as `prefix`, and styles survive line breaks.
pub(crate) fn wrap_styled(
    segments: &[(String, Style)],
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
    for word in split_words(segments) {
        let separator = usize::from(!first_word);
        first_word = false;
        if current_width + separator + word.width <= available {
            if separator == 1 {
                push_span(&mut current, " ", theme.text);
            }
            for (text, style) in &word.pieces {
                push_span(&mut current, text, *style);
            }
            current_width += separator + word.width;
            continue;
        }
        if current_width > 0 || !current.is_empty() {
            rows.push(std::mem::take(&mut current));
            current_width = 0;
        }
        if word.width <= available {
            for (text, style) in &word.pieces {
                push_span(&mut current, text, *style);
            }
            current_width = word.width;
            continue;
        }
        for (text, style) in &word.pieces {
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
    }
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
    fn inline_spans_keep_styles_across_wraps() {
        let theme = theme();
        let segments = parse_inline(
            "plain **bold words here** and `code` *it*",
            theme.text,
            &theme,
        );
        let bold: Vec<&(String, Style)> = segments
            .iter()
            .filter(|(_, style)| style.add_modifier.contains(Modifier::BOLD))
            .collect();
        assert_eq!(bold.len(), 1);
        assert_eq!(bold[0].0, "bold words here");
        assert!(segments
            .iter()
            .any(|(text, style)| text == "code" && style.fg == theme.code.fg));
        assert!(segments
            .iter()
            .any(|(text, style)| text == "it" && style.add_modifier.contains(Modifier::ITALIC)));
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
        let joined: String = segments.iter().map(|(text, _)| text.as_str()).collect();
        assert_eq!(joined, "2 * 3 * 4 and **open");
    }
}

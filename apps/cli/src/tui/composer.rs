//! Auto-growing multiline prompt composer with live slash-command completion.
//!
//! The draft is a list of lines plus a cursor stored as a byte offset that is
//! always kept on a grapheme-cluster boundary, so editing never splits CJK
//! characters, combining marks, or ZWJ emoji, and the on-screen cursor is
//! placed by terminal display width.

use super::{
    render::{mode_pill, status_line, Screen, StatusInfo},
    text::{display_width, sanitize_terminal_text, truncate_display},
    theme::Theme,
};
use crate::config::PermissionMode;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures::StreamExt;
use ratatui::{
    layout::{Position, Rect},
    style::Modifier,
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Paragraph},
    Frame,
};
use std::time::Duration;
use tokio::time::Instant;
use unicode_segmentation::UnicodeSegmentation;

/// Slash commands offered by the autocomplete menu, with one-line help.
pub(crate) const SLASH_COMMANDS: [(&str, &str); 12] = [
    ("/help", "Show commands and shortcuts"),
    ("/model", "Pick a model, or /model <id> to switch"),
    ("/models", "Browse every available model"),
    ("/sessions", "Switch to another session in this workspace"),
    ("/diff", "Show file changes from the latest turn"),
    ("/undo", "Undo file changes from the latest turn"),
    ("/compact", "Summarize the context to free space"),
    ("/clear", "Clear the conversation history"),
    ("/cost", "Show credits spent in this session"),
    ("/web", "Show or toggle web search (/web on|off)"),
    ("/init", "Generate RONIN.md for this workspace"),
    ("/exit", "Quit Ronin"),
];
const MAX_VISIBLE_LINES: usize = 6;
const MAX_MENU_ROWS: usize = 6;
const PROMPT_WIDTH: u16 = 2;
const FLASH_DURATION: Duration = Duration::from_millis(2500);
const CLEARED_FLASH: &str = "input cleared — ctrl+z to undo, ctrl+c again to quit";

/// What the caller should do after a key press.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ComposerAction {
    Continue,
    Submit(String),
    Exit,
    CycleMode,
    Flash(String),
}

/// One on-screen row of the draft: a byte range of one logical line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VisualRow {
    line: usize,
    start: usize,
    end: usize,
}

/// Prompt draft, cursor, prompt history, and slash-menu state.
#[derive(Debug)]
pub(crate) struct Composer {
    lines: Vec<String>,
    row: usize,
    /// Byte offset into `lines[row]`, always on a grapheme boundary.
    col: usize,
    history: Vec<String>,
    history_index: Option<usize>,
    /// Draft saved when the user starts browsing history.
    stashed_draft: String,
    /// Draft removed by ctrl+c, restorable with ctrl+z.
    last_cleared: Option<String>,
    menu_selected: usize,
    menu_dismissed: bool,
    /// First visual row shown in the composer box.
    scroll: usize,
}

impl Composer {
    pub(crate) fn new() -> Self {
        Self {
            lines: vec![String::new()],
            row: 0,
            col: 0,
            history: Vec::new(),
            history_index: None,
            stashed_draft: String::new(),
            last_cleared: None,
            menu_selected: 0,
            menu_dismissed: false,
            scroll: 0,
        }
    }

    pub(crate) fn text(&self) -> String {
        self.lines.join("\n")
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.lines.len() <= 1 && self.lines.iter().all(String::is_empty)
    }

    fn line(&self) -> &str {
        match self.lines.get(self.row) {
            Some(line) => line,
            None => "",
        }
    }

    /// Re-establishes the cursor invariants after any structural change.
    fn clamp_cursor(&mut self) {
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.row = self.row.min(self.lines.len() - 1);
        self.col = snap_to_boundary(self.line(), self.col);
    }

    fn set_text(&mut self, text: &str) {
        self.lines = text.split('\n').map(str::to_string).collect();
        self.row = self.lines.len().saturating_sub(1);
        self.col = usize::MAX;
        self.clamp_cursor();
    }

    fn clear(&mut self) {
        self.lines = vec![String::new()];
        self.row = 0;
        self.col = 0;
        self.scroll = 0;
        self.history_index = None;
        self.menu_selected = 0;
        self.menu_dismissed = false;
    }

    /// Any edit leaves history browsing and re-opens the slash menu.
    fn edited(&mut self) {
        self.history_index = None;
        self.menu_dismissed = false;
        self.menu_selected = 0;
    }

    /// Inserts text at the cursor; `\n` splits lines.
    pub(crate) fn insert_str(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.clamp_cursor();
        let current = self.line().to_string();
        let (before, after) = match (current.get(..self.col), current.get(self.col..)) {
            (Some(before), Some(after)) => (before.to_string(), after.to_string()),
            _ => (current.clone(), String::new()),
        };
        let mut parts = text.split('\n');
        let first = match parts.next() {
            Some(part) => part,
            None => "",
        };
        let rest: Vec<&str> = parts.collect();
        match rest.split_last() {
            None => {
                let column = before.len() + first.len();
                if let Some(line) = self.lines.get_mut(self.row) {
                    *line = format!("{before}{first}{after}");
                }
                self.col = column;
            }
            Some((last, middle)) => {
                let mut replacement = vec![format!("{before}{first}")];
                replacement.extend(middle.iter().map(|part| part.to_string()));
                replacement.push(format!("{last}{after}"));
                let added = replacement.len() - 1;
                self.lines.splice(self.row..=self.row, replacement);
                self.row += added;
                self.col = last.len();
            }
        }
        self.clamp_cursor();
        self.edited();
    }

    /// Inserts pasted text, keeping real newlines (`\r\n`/`\r` become `\n`)
    /// and dropping escape sequences and control characters.
    pub(crate) fn handle_paste(&mut self, text: &str) {
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        self.insert_str(&sanitize_terminal_text(&normalized));
    }

    fn delete_back(&mut self) {
        self.clamp_cursor();
        if self.col > 0 {
            let start = prev_boundary(self.line(), self.col);
            self.remove_range(start, self.col);
            self.col = start;
        } else if self.row > 0 {
            let current = self.lines.remove(self.row);
            self.row -= 1;
            if let Some(previous) = self.lines.get_mut(self.row) {
                self.col = previous.len();
                previous.push_str(&current);
            }
        } else {
            return;
        }
        self.edited();
    }

    fn delete_forward(&mut self) {
        self.clamp_cursor();
        let length = self.line().len();
        if self.col < length {
            let end = next_boundary(self.line(), self.col);
            self.remove_range(self.col, end);
        } else if self.row + 1 < self.lines.len() {
            let next = self.lines.remove(self.row + 1);
            if let Some(line) = self.lines.get_mut(self.row) {
                line.push_str(&next);
            }
        } else {
            return;
        }
        self.edited();
    }

    fn delete_word_back(&mut self) {
        self.clamp_cursor();
        if self.col == 0 {
            self.delete_back();
            return;
        }
        let start = word_left_index(self.line(), self.col);
        self.remove_range(start, self.col);
        self.col = start;
        self.edited();
    }

    fn kill_to_start(&mut self) {
        self.clamp_cursor();
        if self.col == 0 {
            return;
        }
        self.remove_range(0, self.col);
        self.col = 0;
        self.edited();
    }

    fn kill_to_end(&mut self) {
        self.clamp_cursor();
        if self.col >= self.line().len() {
            self.delete_forward();
            return;
        }
        let end = self.line().len();
        self.remove_range(self.col, end);
        self.edited();
    }

    fn remove_range(&mut self, start: usize, end: usize) {
        if let Some(line) = self.lines.get_mut(self.row) {
            if start < end
                && end <= line.len()
                && line.is_char_boundary(start)
                && line.is_char_boundary(end)
            {
                line.replace_range(start..end, "");
            }
        }
    }

    fn move_left(&mut self) {
        if self.col > 0 {
            self.col = prev_boundary(self.line(), self.col);
        } else if self.row > 0 {
            self.row -= 1;
            self.col = self.line().len();
        }
    }

    fn move_right(&mut self) {
        if self.col < self.line().len() {
            self.col = next_boundary(self.line(), self.col);
        } else if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = 0;
        }
    }

    fn word_left(&mut self) {
        if self.col == 0 {
            self.move_left();
        } else {
            self.col = word_left_index(self.line(), self.col);
        }
    }

    fn word_right(&mut self) {
        if self.col >= self.line().len() {
            self.move_right();
        } else {
            self.col = word_right_index(self.line(), self.col);
        }
    }

    /// Moves to the line above, keeping the visual column. Returns false on
    /// the first line so the caller can fall through to history.
    fn move_up(&mut self) -> bool {
        if self.row == 0 {
            return false;
        }
        let column = self.cursor_column();
        self.row -= 1;
        self.col = column_to_offset(self.line(), column);
        true
    }

    fn move_down(&mut self) -> bool {
        if self.row + 1 >= self.lines.len() {
            return false;
        }
        let column = self.cursor_column();
        self.row += 1;
        self.col = column_to_offset(self.line(), column);
        true
    }

    fn cursor_column(&self) -> usize {
        match self.line().get(..self.col) {
            Some(prefix) => display_width(prefix),
            None => 0,
        }
    }

    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next = match self.history_index {
            None => {
                self.stashed_draft = self.text();
                self.history.len() - 1
            }
            Some(index) => index.saturating_sub(1),
        };
        if let Some(entry) = self.history.get(next).cloned() {
            self.set_text(&entry);
            self.history_index = Some(next);
        }
    }

    fn history_next(&mut self) {
        let Some(index) = self.history_index else {
            return;
        };
        match self.history.get(index + 1).cloned() {
            Some(entry) => {
                self.set_text(&entry);
                self.history_index = Some(index + 1);
            }
            None => {
                let draft = std::mem::take(&mut self.stashed_draft);
                self.set_text(&draft);
                self.history_index = None;
            }
        }
    }

    /// Commands matching a single-line draft that starts with `/` and has no
    /// arguments yet. Empty when the menu is dismissed or not applicable.
    pub(crate) fn menu_matches(&self) -> Vec<(&'static str, &'static str)> {
        if self.menu_dismissed || self.lines.len() != 1 {
            return Vec::new();
        }
        let text = self.line();
        if !text.starts_with('/') || text.contains(char::is_whitespace) {
            return Vec::new();
        }
        SLASH_COMMANDS
            .iter()
            .filter(|(name, _)| name.starts_with(text))
            .copied()
            .collect()
    }

    fn selected_command(&self) -> Option<&'static str> {
        let matches = self.menu_matches();
        let index = self.menu_selected.min(matches.len().saturating_sub(1));
        matches.get(index).map(|(name, _)| *name)
    }

    fn submit(&mut self) -> ComposerAction {
        let value = self.text();
        if value.trim().is_empty() {
            return ComposerAction::Continue;
        }
        if self.history.last() != Some(&value) {
            self.history.push(value.clone());
        }
        self.clear();
        ComposerAction::Submit(value)
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> ComposerAction {
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return ComposerAction::Continue;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let command_key = key.modifiers.contains(KeyModifiers::SUPER);
        let menu_len = self.menu_matches().len();
        let menu_open = menu_len > 0;
        match key.code {
            KeyCode::BackTab => return ComposerAction::CycleMode,
            KeyCode::Tab if shift => return ComposerAction::CycleMode,
            KeyCode::Tab => {
                if let Some(command) = self.selected_command() {
                    // The trailing space closes the menu and invites arguments.
                    self.set_text(&format!("{command} "));
                    self.edited();
                }
            }
            KeyCode::Enter if shift || alt || ctrl => self.insert_str("\n"),
            KeyCode::Enter => {
                if let Some(command) = self.selected_command() {
                    self.set_text(command);
                }
                return self.submit();
            }
            // Raw-mode terminals deliver ctrl+j (line feed) as a ctrl key.
            KeyCode::Char('j') if ctrl => self.insert_str("\n"),
            KeyCode::Char('c') if ctrl => {
                if self.is_empty() {
                    return ComposerAction::Exit;
                }
                self.last_cleared = Some(self.text());
                self.clear();
                return ComposerAction::Flash(CLEARED_FLASH.into());
            }
            KeyCode::Char('d') if ctrl => {
                if self.is_empty() {
                    return ComposerAction::Exit;
                }
                self.delete_forward();
            }
            KeyCode::Char('z') if ctrl => {
                if let Some(draft) = self.last_cleared.take() {
                    self.set_text(&draft);
                    self.edited();
                }
            }
            KeyCode::Char('u') if ctrl => self.kill_to_start(),
            KeyCode::Char('k') if ctrl => self.kill_to_end(),
            KeyCode::Char('a') if ctrl => self.col = 0,
            KeyCode::Char('e') if ctrl => self.col = self.line().len(),
            KeyCode::Char('w') if ctrl => self.delete_word_back(),
            KeyCode::Char('b') if alt => self.word_left(),
            KeyCode::Char('f') if alt => self.word_right(),
            KeyCode::Backspace if alt || ctrl => self.delete_word_back(),
            KeyCode::Backspace => self.delete_back(),
            KeyCode::Delete => self.delete_forward(),
            KeyCode::Left if alt || ctrl => self.word_left(),
            KeyCode::Right if alt || ctrl => self.word_right(),
            KeyCode::Left => self.move_left(),
            KeyCode::Right => self.move_right(),
            KeyCode::Home => self.col = 0,
            KeyCode::End => self.col = self.line().len(),
            KeyCode::Esc => {
                if menu_open {
                    self.menu_dismissed = true;
                }
            }
            KeyCode::Up => {
                if menu_open {
                    self.menu_selected = self.menu_selected.min(menu_len - 1).saturating_sub(1);
                } else if !self.move_up() {
                    self.history_prev();
                }
            }
            KeyCode::Down => {
                if menu_open {
                    self.menu_selected = (self.menu_selected + 1).min(menu_len - 1);
                } else if !self.move_down() {
                    self.history_next();
                }
            }
            KeyCode::Char(character) if !ctrl && !alt && !command_key => {
                let mut buffer = [0u8; 4];
                self.insert_str(character.encode_utf8(&mut buffer));
            }
            _ => {}
        }
        ComposerAction::Continue
    }

    /// Splits the draft into rows of at most `width` cells.
    fn visual_rows(&self, width: usize) -> Vec<VisualRow> {
        let width = width.max(1);
        let mut rows = Vec::new();
        for (index, line) in self.lines.iter().enumerate() {
            let mut start = 0usize;
            let mut used = 0usize;
            for (offset, grapheme) in line.grapheme_indices(true) {
                let grapheme_width = display_width(grapheme);
                if used > 0 && used + grapheme_width > width {
                    rows.push(VisualRow {
                        line: index,
                        start,
                        end: offset,
                    });
                    start = offset;
                    used = 0;
                }
                used += grapheme_width;
            }
            rows.push(VisualRow {
                line: index,
                start,
                end: line.len(),
            });
            // A cursor after a completely full row would sit outside the box;
            // give it its own empty row instead.
            if index == self.row && self.col >= line.len() && !line.is_empty() && used >= width {
                rows.push(VisualRow {
                    line: index,
                    start: line.len(),
                    end: line.len(),
                });
            }
        }
        rows
    }

    /// Visual row index and cell column of the cursor.
    fn cursor_visual(&self, rows: &[VisualRow]) -> (usize, usize) {
        let mut fallback = (0usize, 0usize);
        for (index, row) in rows.iter().enumerate() {
            if row.line != self.row {
                continue;
            }
            let column = match self.line().get(row.start..self.col.max(row.start)) {
                Some(prefix) => display_width(prefix),
                None => 0,
            };
            if row.start <= self.col && self.col < row.end {
                return (index, column);
            }
            fallback = (index, column);
        }
        fallback
    }
}

fn snap_to_boundary(line: &str, col: usize) -> usize {
    if col >= line.len() {
        return line.len();
    }
    for (start, grapheme) in line.grapheme_indices(true) {
        if start >= col {
            return start;
        }
        let end = start + grapheme.len();
        if end >= col {
            return end;
        }
    }
    line.len()
}

fn prev_boundary(line: &str, col: usize) -> usize {
    match line
        .grapheme_indices(true)
        .map(|(start, _)| start)
        .take_while(|start| *start < col)
        .last()
    {
        Some(start) => start,
        None => 0,
    }
}

fn next_boundary(line: &str, col: usize) -> usize {
    match line
        .grapheme_indices(true)
        .map(|(start, grapheme)| start + grapheme.len())
        .find(|end| *end > col)
    {
        Some(end) => end,
        None => line.len(),
    }
}

fn is_blank(grapheme: &str) -> bool {
    grapheme.chars().all(char::is_whitespace)
}

fn word_left_index(line: &str, col: usize) -> usize {
    let graphemes: Vec<(usize, &str)> = line
        .grapheme_indices(true)
        .take_while(|(start, _)| *start < col)
        .collect();
    let mut index = graphemes.len();
    while index > 0 && graphemes.get(index - 1).is_some_and(|(_, g)| is_blank(g)) {
        index -= 1;
    }
    while index > 0 && graphemes.get(index - 1).is_some_and(|(_, g)| !is_blank(g)) {
        index -= 1;
    }
    match graphemes.get(index) {
        Some((start, _)) => *start,
        None => col,
    }
}

fn word_right_index(line: &str, col: usize) -> usize {
    let mut graphemes = line
        .grapheme_indices(true)
        .filter(|(start, _)| *start >= col)
        .peekable();
    while graphemes.peek().is_some_and(|(_, g)| is_blank(g)) {
        graphemes.next();
    }
    let mut end = col;
    for (start, grapheme) in graphemes {
        if is_blank(grapheme) {
            return start;
        }
        end = start + grapheme.len();
    }
    end.max(col)
}

/// Byte offset of the grapheme boundary closest to `column` cells.
fn column_to_offset(line: &str, column: usize) -> usize {
    let mut used = 0usize;
    for (start, grapheme) in line.grapheme_indices(true) {
        let width = display_width(grapheme);
        if used + width > column {
            return start;
        }
        used += width;
    }
    line.len()
}

/// Everything around the draft that the composer draws.
pub(crate) struct ComposerChrome<'a> {
    pub(crate) status: &'a StatusInfo,
    pub(crate) mode: PermissionMode,
    pub(crate) flash: Option<&'a str>,
    pub(crate) theme: &'a Theme,
}

/// Draws the status line, the auto-growing composer box, the slash menu, and
/// the hint line into the live area.
pub(crate) fn draw_composer(
    frame: &mut Frame,
    composer: &mut Composer,
    chrome: &ComposerChrome<'_>,
) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = chrome.theme;
    let bottom = area.bottom();
    let mut y = area.y;

    let pill = mode_pill(chrome.mode, theme);
    let pill_width = (display_width(&pill.content) as u16).min(area.width);
    let status_width = area.width.saturating_sub(pill_width.saturating_add(1));
    frame.render_widget(
        Paragraph::new(status_line(chrome.status, theme)),
        Rect::new(area.x, y, status_width, 1),
    );
    frame.render_widget(
        Paragraph::new(Line::from(pill)),
        Rect::new(area.right().saturating_sub(pill_width), y, pill_width, 1),
    );
    y = y.saturating_add(1);

    // Keep one row for the hint line below the box and menu.
    let available = bottom.saturating_sub(y).saturating_sub(1);
    let inner_width = area.width.saturating_sub(2);
    let text_width = usize::from(inner_width.saturating_sub(PROMPT_WIDTH)).max(1);
    let rows = composer.visual_rows(text_width);
    let (cursor_row, cursor_column) = composer.cursor_visual(&rows);
    let wanted = rows.len().clamp(1, MAX_VISIBLE_LINES) as u16;
    let box_height = wanted.saturating_add(2).min(available);
    let visible = usize::from(box_height.saturating_sub(2));
    if visible > 0 {
        if cursor_row < composer.scroll {
            composer.scroll = cursor_row;
        } else if cursor_row >= composer.scroll + visible {
            composer.scroll = cursor_row + 1 - visible;
        }
        composer.scroll = composer.scroll.min(rows.len().saturating_sub(visible));
    }
    let box_area = Rect::new(area.x, y, area.width, box_height);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.border);
    let inner = block.inner(box_area);
    frame.render_widget(block, box_area);
    let mut lines = Vec::with_capacity(visible);
    if composer.is_empty() {
        lines.push(Line::from(vec![
            Span::styled("❯ ", theme.success.add_modifier(Modifier::BOLD)),
            Span::styled(
                "Describe a task, or type / for commands",
                theme.muted.add_modifier(Modifier::ITALIC),
            ),
        ]));
    } else {
        for row in rows.iter().skip(composer.scroll).take(visible) {
            let text = match composer
                .lines
                .get(row.line)
                .and_then(|line| line.get(row.start..row.end))
            {
                Some(text) => text.to_string(),
                None => String::new(),
            };
            let prefix = if row.line == 0 && row.start == 0 {
                Span::styled("❯ ", theme.success.add_modifier(Modifier::BOLD))
            } else {
                Span::raw("  ")
            };
            lines.push(Line::from(vec![prefix, Span::styled(text, theme.strong)]));
        }
    }
    frame.render_widget(Paragraph::new(lines), inner);
    if visible > 0 && inner.width > 0 && inner.height > 0 {
        let column = match u16::try_from(cursor_column) {
            Ok(column) => column,
            Err(_) => u16::MAX,
        };
        let x = inner
            .x
            .saturating_add(PROMPT_WIDTH)
            .saturating_add(column)
            .min(inner.right().saturating_sub(1));
        let row_offset = match u16::try_from(cursor_row.saturating_sub(composer.scroll)) {
            Ok(offset) => offset,
            Err(_) => 0,
        };
        let cursor_y = inner
            .y
            .saturating_add(row_offset)
            .min(inner.bottom().saturating_sub(1));
        frame.set_cursor_position(Position::new(x, cursor_y));
    }
    y = y.saturating_add(box_height);

    let matches = composer.menu_matches();
    if !matches.is_empty() {
        let menu_rows = matches
            .len()
            .min(MAX_MENU_ROWS)
            .min(usize::from(bottom.saturating_sub(y).saturating_sub(1)));
        let selected = composer.menu_selected.min(matches.len() - 1);
        let offset = (selected + 1).saturating_sub(menu_rows);
        let description_width = usize::from(area.width).saturating_sub(16);
        let menu: Vec<Line<'static>> = matches
            .iter()
            .enumerate()
            .skip(offset)
            .take(menu_rows)
            .map(|(index, (name, description))| {
                let active = index == selected;
                Line::from(vec![
                    Span::styled(if active { "  ❯ " } else { "    " }, theme.accent),
                    Span::styled(
                        format!("{name:<11}"),
                        if active {
                            theme.accent.add_modifier(Modifier::BOLD)
                        } else {
                            theme.text
                        },
                    ),
                    Span::styled(
                        truncate_display(description, description_width),
                        theme.muted,
                    ),
                ])
            })
            .collect();
        let menu_height = menu_rows as u16;
        frame.render_widget(
            Paragraph::new(menu),
            Rect::new(area.x, y, area.width, menu_height),
        );
        y = y.saturating_add(menu_height);
    }

    if y < bottom {
        let hint = match chrome.flash {
            Some(text) => Line::from(Span::styled(format!("  {text}"), theme.warning)),
            None if !matches.is_empty() => Line::from(Span::styled(
                "  ↑↓ select · tab complete · enter run · esc dismiss",
                theme.muted,
            )),
            None => Line::from(Span::styled(
                "  enter send · alt+enter newline · shift+tab mode · / commands · ctrl+c quit",
                theme.muted,
            )),
        };
        frame.render_widget(Paragraph::new(hint), Rect::new(area.x, y, area.width, 1));
    }
}

/// Reads one prompt from the user. Returns `Ok(None)` when the user quits or
/// the input stream ends (EOF never busy-loops).
///
/// Idle waiting blocks directly on terminal events; a timer exists only while
/// a flash message is visible, to clear it on expiry.
pub(crate) async fn read_input(
    screen: &mut Screen,
    composer: &mut Composer,
    status: &StatusInfo,
    mode: &mut PermissionMode,
) -> Result<Option<String>, String> {
    let mut flash: Option<(String, Instant)> = None;
    loop {
        let theme = screen.theme;
        let current_mode = *mode;
        let flash_text = flash.as_ref().map(|(text, _)| text.as_str());
        let drawn = screen.draw(|frame| {
            draw_composer(
                frame,
                composer,
                &ComposerChrome {
                    status,
                    mode: current_mode,
                    flash: flash_text,
                    theme: &theme,
                },
            );
        });
        if let Err(error) = drawn {
            return Err(error);
        }
        let expiry = flash.as_ref().map(|(_, expiry)| *expiry);
        let event = match expiry {
            Some(expiry) => {
                tokio::select! {
                    event = screen.events.next() => Some(event),
                    _ = tokio::time::sleep_until(expiry) => None,
                }
            }
            None => Some(screen.events.next().await),
        };
        let event = match event {
            // The flash expired: clear it and redraw.
            None => {
                flash = None;
                continue;
            }
            Some(Some(Ok(event))) => event,
            Some(Some(Err(_)) | None) => return Ok(None),
        };
        match event {
            Event::Paste(text) => composer.handle_paste(&text),
            Event::Key(key) => match composer.handle_key(key) {
                ComposerAction::Continue => {}
                ComposerAction::Submit(value) => return Ok(Some(value)),
                ComposerAction::Exit => return Ok(None),
                ComposerAction::CycleMode => {
                    *mode = mode.next_interactive();
                    flash = Some((
                        format!("{} mode — {}", mode.label(), mode.description()),
                        Instant::now() + FLASH_DURATION,
                    ));
                }
                ComposerAction::Flash(text) => {
                    flash = Some((text, Instant::now() + FLASH_DURATION));
                }
            },
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ThemeMode;
    use ratatui::{backend::TestBackend, Terminal};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn with(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn typed(text: &str) -> Composer {
        let mut composer = Composer::new();
        for character in text.chars() {
            composer.handle_key(key(KeyCode::Char(character)));
        }
        composer
    }

    #[test]
    fn multiline_paste_keeps_newlines() {
        let mut composer = Composer::new();
        composer.handle_paste("one\r\ntwo\rthree\n\x1b[31mfour");
        assert_eq!(composer.text(), "one\ntwo\nthree\nfour");
        assert_eq!(composer.row, 3);
    }

    #[test]
    fn newline_shortcuts_insert_line_breaks() {
        let mut composer = typed("a");
        composer.handle_key(with(KeyCode::Enter, KeyModifiers::SHIFT));
        composer.handle_key(key(KeyCode::Char('b')));
        composer.handle_key(with(KeyCode::Enter, KeyModifiers::ALT));
        composer.handle_key(key(KeyCode::Char('c')));
        composer.handle_key(with(KeyCode::Char('j'), KeyModifiers::CONTROL));
        assert_eq!(composer.text(), "a\nb\nc\n");
        assert_eq!(
            composer.handle_key(key(KeyCode::Enter)),
            ComposerAction::Submit("a\nb\nc\n".into())
        );
        assert!(composer.is_empty());
    }

    #[test]
    fn up_and_down_move_inside_a_draft_before_history() {
        let mut composer = typed("first");
        assert_eq!(
            composer.handle_key(key(KeyCode::Enter)),
            ComposerAction::Submit("first".into())
        );
        composer.handle_paste("line one\nline two");
        composer.handle_key(key(KeyCode::Up));
        assert_eq!(composer.row, 0);
        assert_eq!(composer.text(), "line one\nline two");
        composer.handle_key(key(KeyCode::Up));
        assert_eq!(composer.text(), "first");
        composer.handle_key(key(KeyCode::Down));
        assert_eq!(composer.text(), "line one\nline two");
    }

    #[test]
    fn ctrl_c_clears_then_ctrl_z_restores_then_ctrl_c_exits() {
        let mut composer = typed("draft");
        assert!(matches!(
            composer.handle_key(with(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            ComposerAction::Flash(_)
        ));
        assert!(composer.is_empty());
        composer.handle_key(with(KeyCode::Char('z'), KeyModifiers::CONTROL));
        assert_eq!(composer.text(), "draft");
        composer.handle_key(with(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(
            composer.handle_key(with(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            ComposerAction::Exit
        );
    }

    #[test]
    fn alt_shortcuts_never_insert_characters() {
        let mut composer = typed("hello brave world");
        composer.handle_key(with(KeyCode::Char('b'), KeyModifiers::ALT));
        assert_eq!(composer.col, "hello brave ".len());
        composer.handle_key(with(KeyCode::Char('b'), KeyModifiers::ALT));
        assert_eq!(composer.col, "hello ".len());
        composer.handle_key(with(KeyCode::Char('f'), KeyModifiers::ALT));
        assert_eq!(composer.col, "hello brave".len());
        composer.handle_key(with(KeyCode::Char('x'), KeyModifiers::ALT));
        assert_eq!(composer.text(), "hello brave world");
        composer.handle_key(with(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(composer.text(), "hello  world");
        composer.handle_key(with(KeyCode::Char('e'), KeyModifiers::CONTROL));
        composer.handle_key(with(KeyCode::Backspace, KeyModifiers::ALT));
        assert_eq!(composer.text(), "hello  ");
    }

    #[test]
    fn graphemes_are_edited_as_units() {
        let mut composer = typed("a👨‍👩‍👧日");
        composer.handle_key(key(KeyCode::Left));
        composer.handle_key(key(KeyCode::Backspace));
        assert_eq!(composer.text(), "a日");
        composer.handle_key(key(KeyCode::Char('é')));
        assert_eq!(composer.text(), "aé日");
    }

    #[test]
    fn slash_menu_filters_completes_and_dismisses() {
        let mut composer = typed("/mo");
        let names: Vec<&str> = composer
            .menu_matches()
            .iter()
            .map(|(name, _)| *name)
            .collect();
        assert_eq!(names, ["/model", "/models"]);
        composer.handle_key(key(KeyCode::Down));
        composer.handle_key(key(KeyCode::Tab));
        assert_eq!(composer.text(), "/models ");
        assert!(composer.menu_matches().is_empty());

        let mut composer = typed("/he");
        assert_eq!(
            composer.handle_key(key(KeyCode::Enter)),
            ComposerAction::Submit("/help".into())
        );

        let mut composer = typed("/c");
        composer.handle_key(key(KeyCode::Esc));
        assert!(composer.menu_matches().is_empty());
        assert_eq!(composer.text(), "/c", "esc must not discard the draft");
        composer.handle_key(key(KeyCode::Char('o')));
        assert!(!composer.menu_matches().is_empty());
    }

    fn draw(composer: &mut Composer, width: u16, height: u16) -> (Position, String) {
        let mut terminal = match Terminal::new(TestBackend::new(width, height)) {
            Ok(terminal) => terminal,
            Err(error) => panic!("terminal: {error}"),
        };
        let theme = Theme::build(ThemeMode::Auto, false);
        let status = StatusInfo {
            model: "codex/gpt".into(),
            branch: Some("main".into()),
            session_id: None,
            cost_micro: 0,
            context_percent: Some(0.4),
        };
        let chrome = ComposerChrome {
            status: &status,
            mode: PermissionMode::Default,
            flash: None,
            theme: &theme,
        };
        if let Err(error) = terminal.draw(|frame| draw_composer(frame, composer, &chrome)) {
            panic!("draw: {error}");
        }
        let position = match terminal.get_cursor_position() {
            Ok(position) => position,
            Err(error) => panic!("cursor: {error}"),
        };
        let content: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        (position, content)
    }

    #[test]
    fn wide_characters_keep_the_cursor_inside_the_box() {
        let mut composer = typed("日本語日本語日本語日本語");
        for width in [6u16, 9, 12, 20] {
            let (cursor, _) = draw(&mut composer, width, 14);
            assert!(
                cursor.x < width - 1,
                "cursor {cursor:?} escaped width {width}"
            );
        }
        // Narrow terminals must not panic.
        for width in 0u16..4 {
            draw(&mut composer, width, 3);
        }
    }

    #[test]
    fn composer_grows_to_six_lines_then_scrolls() {
        let mut composer = Composer::new();
        composer.handle_paste("1\n2\n3\n4\n5\n6\n7\n8\n9");
        let (cursor, content) = draw(&mut composer, 30, 14);
        assert!(content.contains('9'));
        assert!(!content.contains("❯ 1"));
        // Status (1) + top border (1) + six rows: the cursor is on the last visible row.
        assert_eq!(cursor.y, 7);
        assert_eq!(composer.scroll, 3);
    }

    #[test]
    fn slash_menu_renders_below_the_composer() {
        let mut composer = typed("/");
        let (_, content) = draw(&mut composer, 60, 14);
        assert!(content.contains("/help"));
        assert!(content.contains("esc dismiss"));
    }
}

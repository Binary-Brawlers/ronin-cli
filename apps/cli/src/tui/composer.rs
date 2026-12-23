//! Auto-growing multiline prompt composer with live slash-command completion.
//!
//! The draft is a list of lines plus a cursor stored as a byte offset that is
//! always kept on a grapheme-cluster boundary, so editing never splits CJK
//! characters, combining marks, or ZWJ emoji, and the on-screen cursor is
//! placed by terminal display width.

use super::{
    render::{mode_pill, Screen},
    text::{display_width, sanitize_terminal_text, truncate_display},
    theme::Theme,
};
use crate::config::PermissionMode;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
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
pub(crate) const SLASH_COMMANDS: [(&str, &str); 16] = [
    ("/help", "Show commands and shortcuts"),
    ("/model", "Pick a model, or /model <id> to switch"),
    ("/models", "Browse every available model"),
    ("/sessions", "Switch to another session in this workspace"),
    ("/diff", "Show file changes from the latest turn"),
    ("/undo", "Undo file changes from the latest turn"),
    ("/mcp", "List MCP servers"),
    ("/skills", "List skills to run with /<skill>"),
    ("/agents", "List available agents"),
    ("/effort", "Choose a reasoning effort level"),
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
    Ignored,
    Submit(String),
    Exit,
    CycleMode,
    Flash(String),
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
        &self.lines[self.row]
    }

    fn set_text(&mut self, text: &str) {
        // split always yields at least one line, even for an empty draft.
        self.lines = text.split('\n').map(String::from).collect();
        self.row = self.lines.len() - 1;
        self.col = self.line().len();
    }

    fn clear(&mut self) {
        self.set_text("");
        self.scroll = 0;
        self.edited();
    }

    /// Any edit leaves history browsing and re-opens the slash menu.
    fn edited(&mut self) {
        // A splice can join graphemes on either side of the edit.
        self.col = snap_to_boundary(self.line(), self.col);
        self.history_index = None;
        self.menu_dismissed = false;
        self.menu_selected = 0;
    }

    /// Inserts text at the cursor; `\n` splits lines.
    pub(crate) fn insert_str(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let line = &mut self.lines[self.row];
        if let Some((first, rest)) = text.split_once('\n') {
            let suffix = line.split_off(self.col);
            line.push_str(first);
            let next = self.row + 1;
            let previous_len = self.lines.len();
            self.lines
                .splice(next..next, rest.split('\n').map(String::from));
            self.row += self.lines.len() - previous_len;
            let last = &mut self.lines[self.row];
            self.col = last.len();
            last.push_str(&suffix);
        } else {
            line.insert_str(self.col, text);
            self.col += text.len();
        }
        self.edited();
    }

    /// Inserts pasted text, keeping real newlines (`\r\n`/`\r` become `\n`)
    /// and dropping escape sequences and control characters.
    pub(crate) fn handle_paste(&mut self, text: &str) -> bool {
        let normalized;
        let text = if text.contains('\r') {
            normalized = text.replace("\r\n", "\n").replace('\r', "\n");
            &normalized
        } else {
            text
        };
        let clean = sanitize_terminal_text(text);
        self.insert_str(&clean);
        !clean.is_empty()
    }

    fn move_left(&mut self, by_word: bool) {
        if self.col > 0 {
            self.col = if by_word {
                word_left_index(self.line(), self.col)
            } else {
                prev_boundary(self.line(), self.col)
            };
        } else if self.row > 0 {
            self.row -= 1;
            self.col = self.line().len();
        }
    }

    fn move_right(&mut self, by_word: bool) {
        if self.col < self.line().len() {
            self.col = if by_word {
                word_right_index(self.line(), self.col)
            } else {
                next_boundary(self.line(), self.col)
            };
        } else if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = 0;
        }
    }

    /// Both deletion directions can join adjacent logical lines.
    fn delete_back(&mut self, by_word: bool) {
        let (row, end) = (self.row, self.col);
        self.move_left(by_word);
        if self.row != row {
            self.delete_forward(false);
        } else if self.col < end {
            self.lines[row].replace_range(self.col..end, "");
            self.edited();
        }
    }

    fn delete_forward(&mut self, to_end: bool) {
        if self.col < self.line().len() {
            let end = if to_end {
                self.line().len()
            } else {
                next_boundary(self.line(), self.col)
            };
            self.lines[self.row].replace_range(self.col..end, "");
        } else if self.row + 1 < self.lines.len() {
            let next = self.lines.remove(self.row + 1);
            self.lines[self.row].push_str(&next);
        } else {
            return;
        }
        self.edited();
    }

    /// Preserve the display column within a draft, then browse history at its edges.
    fn move_vertical(&mut self, up: bool) {
        if (up && self.row > 0) || (!up && self.row + 1 < self.lines.len()) {
            let column = display_width(&self.line()[..self.col]);
            self.row = if up { self.row - 1 } else { self.row + 1 };
            self.col = column_to_offset(self.line(), column);
            return;
        }
        let next = match (up, self.history_index) {
            (true, None) if !self.history.is_empty() => {
                self.stashed_draft = self.text();
                self.history.len() - 1
            }
            (true, Some(index)) => index.saturating_sub(1),
            (false, Some(index)) => index + 1,
            (_, None) => return,
        };
        if let Some(entry) = self.history.get(next).cloned() {
            self.set_text(&entry);
            self.history_index = Some(next);
        } else {
            let draft = std::mem::take(&mut self.stashed_draft);
            self.set_text(&draft);
            self.history_index = None;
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

    fn submit(&mut self) -> ComposerAction {
        let value = self.text();
        if value.trim().is_empty() {
            return ComposerAction::Ignored;
        }
        if self.history.last() != Some(&value) {
            self.history.push(value.clone());
        }
        self.clear();
        ComposerAction::Submit(value)
    }

    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> ComposerAction {
        if !super::is_press(&key) {
            return ComposerAction::Ignored;
        }
        // Edits change the cursor or line length. History and undo can also
        // replace a draft with another of the same size.
        let state = |draft: &Self| {
            (
                draft.row,
                draft.col,
                draft.line().len(),
                draft.lines.len(),
                draft.menu_selected,
                draft.menu_dismissed,
                draft.history_index,
                draft.last_cleared.is_some(),
            )
        };
        let before = state(self);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let command_key = key.modifiers.contains(KeyModifiers::SUPER);
        let menu = self.menu_matches();
        let last = menu.len().saturating_sub(1);
        let selected = menu.get(self.menu_selected.min(last)).map(|entry| entry.0);
        match key.code {
            KeyCode::BackTab => return ComposerAction::CycleMode,
            KeyCode::Tab if shift => return ComposerAction::CycleMode,
            KeyCode::Tab => {
                if let Some(command) = selected {
                    // The trailing space closes the menu and invites arguments.
                    self.set_text(&format!("{command} "));
                    self.edited();
                }
            }
            KeyCode::Enter if shift || alt || ctrl => self.insert_str("\n"),
            KeyCode::Enter => {
                if let Some(command) = selected {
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
                self.delete_forward(false);
            }
            KeyCode::Char('z') if ctrl => {
                if let Some(draft) = self.last_cleared.take() {
                    self.set_text(&draft);
                    self.edited();
                }
            }
            KeyCode::Char('u') if ctrl && self.col > 0 => {
                self.lines[self.row].replace_range(..self.col, "");
                self.col = 0;
                self.edited();
            }
            KeyCode::Char('k') if ctrl => self.delete_forward(true),
            KeyCode::Char('a') if ctrl => self.col = 0,
            KeyCode::Char('e') if ctrl => self.col = self.line().len(),
            KeyCode::Char('w') if ctrl => self.delete_back(true),
            KeyCode::Char('b') if alt => self.move_left(true),
            KeyCode::Char('f') if alt => self.move_right(true),
            KeyCode::Backspace => self.delete_back(alt || ctrl),
            KeyCode::Delete => self.delete_forward(false),
            KeyCode::Left => self.move_left(alt || ctrl),
            KeyCode::Right => self.move_right(alt || ctrl),
            KeyCode::Home => self.col = 0,
            KeyCode::End => self.col = self.line().len(),
            KeyCode::Esc if !menu.is_empty() => self.menu_dismissed = true,
            KeyCode::Up if !menu.is_empty() => {
                self.menu_selected = self.menu_selected.min(last).saturating_sub(1)
            }
            KeyCode::Down if !menu.is_empty() => {
                self.menu_selected = (self.menu_selected + 1).min(last)
            }
            KeyCode::Up => self.move_vertical(true),
            KeyCode::Down => self.move_vertical(false),
            KeyCode::Char(character) if !ctrl && !alt && !command_key => {
                let mut buffer = [0u8; 4];
                self.insert_str(character.encode_utf8(&mut buffer));
            }
            _ => {}
        }
        if state(self) == before {
            ComposerAction::Ignored
        } else {
            ComposerAction::Continue
        }
    }

    /// Wrap the draft and locate the cursor in the same grapheme pass.
    fn visual_rows(&self, width: usize) -> (Vec<&str>, usize, usize) {
        let mut rows = Vec::new();
        let mut cursor = (0, 0);
        for (index, line) in self.lines.iter().enumerate() {
            let mut start = 0;
            let mut used = 0;
            for (offset, grapheme) in line.grapheme_indices(true) {
                let cells = display_width(grapheme);
                if used > 0 && used + cells > width {
                    rows.push(&line[start..offset]);
                    start = offset;
                    used = 0;
                }
                if index == self.row && offset == self.col {
                    cursor = (rows.len(), used);
                }
                used += cells;
            }
            rows.push(&line[start..]);
            if index == self.row && self.col == line.len() {
                // A full row leaves no cell for the cursor.
                if used >= width {
                    rows.push("");
                    used = 0;
                }
                cursor = (rows.len() - 1, used);
            }
        }
        (rows, cursor.0, cursor.1)
    }
}

fn snap_to_boundary(line: &str, col: usize) -> usize {
    if col < line.len() {
        for (start, _) in line.grapheme_indices(true) {
            if start >= col {
                return start;
            }
        }
    }
    line.len()
}

fn prev_boundary(line: &str, col: usize) -> usize {
    match line[..col].grapheme_indices(true).next_back() {
        Some((start, _)) => start,
        None => 0,
    }
}

fn next_boundary(line: &str, col: usize) -> usize {
    match line[col..].graphemes(true).next() {
        Some(grapheme) => col + grapheme.len(),
        None => col,
    }
}

fn is_blank(grapheme: &str) -> bool {
    grapheme.chars().all(char::is_whitespace)
}

fn word_left_index(line: &str, col: usize) -> usize {
    let mut start = col;
    let mut in_word = false;
    for (index, grapheme) in line[..col].grapheme_indices(true).rev() {
        if is_blank(grapheme) {
            if in_word {
                break;
            }
        } else {
            in_word = true;
        }
        start = index;
    }
    start
}

fn word_right_index(line: &str, col: usize) -> usize {
    let mut graphemes = line[col..].grapheme_indices(true).peekable();
    while graphemes.peek().is_some_and(|(_, g)| is_blank(g)) {
        graphemes.next();
    }
    let mut end = col;
    for (start, grapheme) in graphemes {
        if is_blank(grapheme) {
            return col + start;
        }
        end = col + start + grapheme.len();
    }
    end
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
    pub(crate) status: &'a Line<'a>,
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
    frame.render_widget(chrome.status, Rect::new(area.x, y, status_width, 1));
    frame.render_widget(
        pill,
        Rect::new(area.right().saturating_sub(pill_width), y, pill_width, 1),
    );
    y = y.saturating_add(1);

    // Keep one row for the hint line below the box and menu.
    let available = bottom.saturating_sub(y).saturating_sub(1);
    let inner_width = area.width.saturating_sub(2);
    let text_width = usize::from(inner_width.saturating_sub(PROMPT_WIDTH)).max(1);
    let (rows, cursor_row, cursor_column) = composer.visual_rows(text_width);
    let wanted = rows.len().clamp(1, MAX_VISIBLE_LINES) as u16;
    let box_height = wanted.saturating_add(2).min(available);
    let visible = usize::from(box_height.saturating_sub(2));
    let scroll = super::scroll_offset(composer.scroll, cursor_row, rows.len(), visible.max(1));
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
        for (index, text) in rows.into_iter().enumerate().skip(scroll).take(visible) {
            let prefix = if index == 0 {
                Span::styled("❯ ", theme.success.add_modifier(Modifier::BOLD))
            } else {
                Span::raw("  ")
            };
            lines.push(Line::from(vec![prefix, Span::styled(text, theme.strong)]));
        }
    }
    frame.render_widget(Paragraph::new(lines), inner);
    if visible > 0 && inner.width > 0 && inner.height > 0 {
        composer.scroll = scroll;
        // The cursor is in a visible row and at most one grapheme past the edge.
        let column = cursor_column.min(usize::from(inner.width)) as u16;
        let x = inner
            .x
            .saturating_add(PROMPT_WIDTH)
            .saturating_add(column)
            .min(inner.right() - 1);
        let cursor_y = inner.y + (cursor_row - composer.scroll) as u16;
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
    status: &Line<'_>,
    mode: &mut PermissionMode,
) -> Result<Option<String>, String> {
    let mut flash: Option<(String, Instant)> = None;
    let theme = screen.theme;
    let mut dirty = true;
    loop {
        if dirty {
            let chrome = ComposerChrome {
                status,
                mode: *mode,
                flash: flash.as_ref().map(|(text, _)| text.as_str()),
                theme: &theme,
            };
            if let Err(error) = screen.draw(|frame| draw_composer(frame, composer, &chrome)) {
                return Err(error);
            }
            dirty = false;
        }
        let input = super::next_input(&mut screen.events);
        let event = if let Some((_, expiry)) = &flash {
            tokio::select! {
                event = input => event,
                _ = tokio::time::sleep_until(*expiry) => {
                    flash = None;
                    dirty = true;
                    continue;
                }
            }
        } else {
            input.await
        };
        let action = match event {
            Err(_) => return Ok(None),
            Ok(Event::Paste(text)) => {
                dirty = composer.handle_paste(&text);
                continue;
            }
            Ok(Event::Resize(..)) => ComposerAction::Continue,
            Ok(Event::Key(key)) => composer.handle_key(key),
            _ => continue,
        };
        let message = match action {
            ComposerAction::Ignored => continue,
            ComposerAction::Continue => {
                dirty = true;
                continue;
            }
            ComposerAction::Submit(value) => return Ok(Some(value)),
            ComposerAction::Exit => return Ok(None),
            ComposerAction::CycleMode => {
                *mode = mode.next_interactive();
                format!("{} mode — {}", mode.label(), mode.description())
            }
            ComposerAction::Flash(text) => text,
        };
        flash = Some((message, Instant::now() + FLASH_DURATION));
        dirty = true;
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
    fn ignored_keys_do_not_request_a_redraw() {
        let mut composer = typed("hello");
        for code in [KeyCode::F(1), KeyCode::Right, KeyCode::Tab, KeyCode::Delete] {
            assert_eq!(composer.handle_key(key(code)), ComposerAction::Ignored);
        }
        assert_eq!(
            composer.handle_key(key(KeyCode::Left)),
            ComposerAction::Continue
        );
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
        let status = crate::tui::render::status_line("codex/gpt", Some("main"), None, &theme);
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

//! Scrollable modals and pickers drawn in the inline live area: the model
//! and session pickers, the permission prompt, and the question prompt.
//!
//! Every layout computation saturates so terminals only a few cells wide
//! render a clipped panel instead of panicking.

use super::{
    render::{credits, diff_line_style, provider_label, short_id, Screen, SPINNER},
    text::{display_width, sanitize_terminal_text, truncate_display, wrap_display},
    theme::Theme,
};
use crate::{client::RoninApiClient, permissions::PermissionController, storage::LocalSession};
use async_trait::async_trait;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures::StreamExt;
use ratatui::{
    layout::{Position, Rect},
    style::Modifier,
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Paragraph},
    Frame,
};
use ronin_agent_core::{
    AgentTool, ModelSummary, PermissionAuthorizer, ToolPermissionDescription, UserAnswer,
    UserQuestion, UserQuestioner,
};
use serde_json::Value;
use std::{collections::HashSet, io, sync::Arc, time::Duration};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

fn is_press(key: &KeyEvent) -> bool {
    matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
}

fn is_ctrl(key: &KeyEvent, character: char) -> bool {
    key.code == KeyCode::Char(character) && key.modifiers.contains(KeyModifiers::CONTROL)
}

// ---------------------------------------------------------------------------
// Permission prompt
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PermissionDecision {
    No,
    Yes,
    Always,
}

pub(crate) struct PermissionRequest {
    pub(crate) description: ToolPermissionDescription,
    pub(crate) response: oneshot::Sender<PermissionDecision>,
}

/// Routes permission prompts from the agent task to the TUI.
pub(crate) struct TuiAuthorizer {
    pub(crate) tx: mpsc::UnboundedSender<PermissionRequest>,
    pub(crate) policy: Arc<PermissionController>,
    /// The turn's cancellation token; an interrupted turn denies immediately
    /// instead of waiting for a prompt nobody will answer.
    pub(crate) cancel: CancellationToken,
}

#[async_trait]
impl PermissionAuthorizer for TuiAuthorizer {
    async fn authorize(
        &self,
        tool: &dyn AgentTool,
        _: &Value,
        description: Option<&ToolPermissionDescription>,
    ) -> bool {
        if let Some(decision) = self.policy.preauthorize(tool, description) {
            return decision;
        }
        let Some(description) = description.cloned() else {
            return false;
        };
        if self.cancel.is_cancelled() {
            return false;
        }
        let (response, answer) = oneshot::channel();
        let request = PermissionRequest {
            description: description.clone(),
            response,
        };
        if self.tx.send(request).is_err() {
            return false;
        }
        let decision = tokio::select! {
            _ = self.cancel.cancelled() => PermissionDecision::No,
            answer = answer => match answer {
                Ok(decision) => decision,
                Err(_) => PermissionDecision::No,
            },
        };
        match decision {
            PermissionDecision::No => false,
            PermissionDecision::Yes => true,
            PermissionDecision::Always => self.policy.persist_grant(tool, &description).is_ok(),
        }
    }
}

/// Scroll state for one permission prompt.
pub(crate) struct PermissionView {
    pub(crate) description: ToolPermissionDescription,
    preview: Vec<String>,
    rows: usize,
    scroll: usize,
    /// Preview rows visible in the last draw (the PgUp/PgDn step).
    page: usize,
}

impl PermissionView {
    pub(crate) fn new(description: ToolPermissionDescription) -> Self {
        let preview = match &description.preview {
            Some(preview) => sanitize_terminal_text(preview)
                .lines()
                .map(str::to_string)
                .collect(),
            None => Vec::new(),
        };
        Self {
            description,
            rows: 0,
            preview,
            scroll: 0,
            page: 1,
        }
    }

    fn max_scroll(&self) -> usize {
        self.rows.saturating_sub(self.page.max(1))
    }
}

/// Result of one key press in a permission prompt.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PermissionKey {
    Decide(PermissionDecision),
    Cancel,
    Ignored,
}

pub(crate) fn handle_permission_key(view: &mut PermissionView, key: KeyEvent) -> PermissionKey {
    if !is_press(&key) {
        return PermissionKey::Ignored;
    }
    if is_ctrl(&key, 'c') {
        return PermissionKey::Cancel;
    }
    let page = view.page.max(1);
    match key.code {
        KeyCode::Char('y' | 'Y') => return PermissionKey::Decide(PermissionDecision::Yes),
        KeyCode::Char('a' | 'A') => return PermissionKey::Decide(PermissionDecision::Always),
        KeyCode::Char('n' | 'N') => return PermissionKey::Decide(PermissionDecision::No),
        KeyCode::Esc => return PermissionKey::Cancel,
        KeyCode::Up | KeyCode::Char('k') => view.scroll = view.scroll.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => view.scroll += 1,
        KeyCode::PageUp => view.scroll = view.scroll.saturating_sub(page),
        KeyCode::PageDown => view.scroll += page,
        KeyCode::Home => view.scroll = 0,
        KeyCode::End => view.scroll = view.max_scroll(),
        _ => {}
    }
    view.scroll = view.scroll.min(view.max_scroll());
    PermissionKey::Ignored
}

fn bordered(title: String, style: ratatui::style::Style) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(style)
        .title(Span::styled(title, style.add_modifier(Modifier::BOLD)))
}

/// Scroll the full summary and preview together above the pinned action bar.
pub(crate) fn draw_permission_panel(
    frame: &mut Frame,
    area: Rect,
    view: &mut PermissionView,
    theme: &Theme,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let block = bordered(" Permission required ".into(), theme.warning);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let width = usize::from(inner.width);
    let mut rows = Vec::new();
    if let Some(warning) = &view.description.warning {
        rows.push(Line::styled(
            truncate_display(&sanitize_terminal_text(warning), width),
            theme.error,
        ));
    }
    rows.extend(
        wrap_display(&sanitize_terminal_text(&view.description.summary), width)
            .into_iter()
            .map(|piece| Line::styled(piece, theme.strong)),
    );
    for line in &view.preview {
        let style = diff_line_style(line, theme);
        rows.extend(
            wrap_display(line, width)
                .into_iter()
                .map(|piece| Line::styled(piece, style)),
        );
    }
    let preview_height = inner.height.saturating_sub(1);
    view.rows = rows.len();
    view.page = usize::from(preview_height).max(1);
    view.scroll = view.scroll.min(view.max_scroll());
    let visible = rows
        .into_iter()
        .skip(view.scroll)
        .take(view.page)
        .collect::<Vec<_>>();
    frame.render_widget(
        Paragraph::new(visible),
        Rect::new(inner.x, inner.y, inner.width, preview_height),
    );
    let mut actions = vec![
        Span::styled("y", theme.success.add_modifier(Modifier::BOLD)),
        Span::styled(" allow · ", theme.muted),
        Span::styled("a", theme.info.add_modifier(Modifier::BOLD)),
        Span::styled(" always · ", theme.muted),
        Span::styled("n", theme.error.add_modifier(Modifier::BOLD)),
        Span::styled(" deny", theme.muted),
    ];
    let scrollable = view.rows > usize::from(preview_height);
    if scrollable {
        actions.push(Span::styled(" · ↑↓ scroll", theme.muted));
    }
    actions.push(Span::styled(" · esc cancel", theme.muted));
    if scrollable {
        let last = (view.scroll + usize::from(preview_height)).min(view.rows);
        actions.push(Span::styled(
            format!("  {}–{} of {}", view.scroll + 1, last, view.rows),
            theme.muted,
        ));
    }
    frame.render_widget(
        Paragraph::new(Line::from(actions)),
        Rect::new(inner.x, inner.bottom().saturating_sub(1), inner.width, 1),
    );
}

/// Asks for permission outside of a turn (used by `/init`). Esc, ctrl+c, and
/// a closed input stream all deny.
pub(crate) async fn prompt_permission(
    screen: &mut Screen,
    description: ToolPermissionDescription,
) -> Result<PermissionDecision, String> {
    let mut view = PermissionView::new(description);
    loop {
        let theme = screen.theme;
        let drawn = screen.draw(|frame| {
            let area = frame.area();
            draw_permission_panel(frame, area, &mut view, &theme);
        });
        if let Err(error) = drawn {
            return Err(error);
        }
        let key = match screen.events.next().await {
            Some(Ok(Event::Key(key))) => key,
            Some(Ok(_)) => continue,
            Some(Err(_)) | None => return Ok(PermissionDecision::No),
        };
        match handle_permission_key(&mut view, key) {
            PermissionKey::Decide(decision) => return Ok(decision),
            PermissionKey::Cancel => return Ok(PermissionDecision::No),
            PermissionKey::Ignored => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Question prompt
// ---------------------------------------------------------------------------

pub(crate) struct QuestionRequest {
    pub(crate) questions: Vec<UserQuestion>,
    pub(crate) response: oneshot::Sender<Result<Vec<UserAnswer>, String>>,
}

pub(crate) struct TuiQuestioner {
    pub(crate) tx: mpsc::UnboundedSender<QuestionRequest>,
}

#[async_trait]
impl UserQuestioner for TuiQuestioner {
    async fn ask(
        &self,
        questions: Vec<UserQuestion>,
        cancel: &CancellationToken,
    ) -> Result<Vec<UserAnswer>, String> {
        let (response, answer) = oneshot::channel();
        let request = QuestionRequest {
            questions,
            response,
        };
        if self.tx.send(request).is_err() {
            return Err("The question UI is unavailable.".into());
        }
        tokio::select! {
            _ = cancel.cancelled() => Err("The user cancelled the question.".into()),
            value = answer => match value {
                Ok(result) => result,
                Err(_) => Err("The question UI closed unexpectedly.".into()),
            },
        }
    }
}

#[derive(Default)]
struct AnswerDraft {
    selected: HashSet<String>,
    other: String,
}

/// Selection state for an open question request.
pub(crate) struct QuestionPrompt {
    request: QuestionRequest,
    index: usize,
    cursor: usize,
    pub(crate) editing_other: bool,
    drafts: Vec<AnswerDraft>,
}

/// Result of one key press in a question prompt.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum QuestionKey {
    Pending,
    Complete,
    Cancel,
}

impl QuestionPrompt {
    /// Opens a prompt for `request`. A request without questions is answered
    /// with an error right away and `None` is returned.
    pub(crate) fn open(request: QuestionRequest) -> Option<Self> {
        if request.questions.is_empty() {
            let _ = request
                .response
                .send(Err("The question request contained no questions.".into()));
            return None;
        }
        let drafts = request
            .questions
            .iter()
            .map(|_| AnswerDraft::default())
            .collect();
        Some(Self {
            request,
            index: 0,
            cursor: 0,
            editing_other: false,
            drafts,
        })
    }

    fn question(&self) -> Option<&UserQuestion> {
        self.request.questions.get(self.index)
    }

    fn draft(&self) -> Option<&AnswerDraft> {
        self.drafts.get(self.index)
    }

    fn draft_mut(&mut self) -> Option<&mut AnswerDraft> {
        self.drafts.get_mut(self.index)
    }

    fn option_count(&self) -> usize {
        match self.question() {
            Some(question) => question.options.len() + usize::from(question.allow_other),
            None => 0,
        }
    }

    fn has_answer(&self) -> bool {
        match self.draft() {
            Some(draft) => !draft.selected.is_empty() || !draft.other.trim().is_empty(),
            None => false,
        }
    }

    fn other_is_empty(&self) -> bool {
        match self.draft() {
            Some(draft) => draft.other.trim().is_empty(),
            None => true,
        }
    }

    pub(crate) fn answers(&self) -> Vec<UserAnswer> {
        self.request
            .questions
            .iter()
            .zip(&self.drafts)
            .map(|(question, draft)| UserAnswer {
                question_id: question.id.clone(),
                selected_option_ids: question
                    .options
                    .iter()
                    .filter(|option| draft.selected.contains(&option.id))
                    .map(|option| option.id.clone())
                    .collect(),
                other_text: (!draft.other.trim().is_empty()).then(|| draft.other.trim().into()),
            })
            .collect()
    }

    /// Appends pasted text to the free-form answer while it is being edited.
    pub(crate) fn paste(&mut self, text: &str) {
        if !self.editing_other {
            return;
        }
        let clean = sanitize_terminal_text(text).replace('\n', " ");
        if let Some(draft) = self.draft_mut() {
            draft.other.push_str(&clean);
        }
    }

    pub(crate) fn complete(self) {
        let answers = self.answers();
        let _ = self.request.response.send(Ok(answers));
    }

    pub(crate) fn cancel(self) {
        let _ = self
            .request
            .response
            .send(Err("The user cancelled the question.".into()));
    }

    fn choose_option(&mut self, index: usize) {
        if index >= self.option_count() {
            return;
        }
        let (options_len, multi_select, option_id) = match self.question() {
            Some(question) => (
                question.options.len(),
                question.multi_select,
                question.options.get(index).map(|option| option.id.clone()),
            ),
            None => return,
        };
        self.cursor = index;
        let Some(draft) = self.drafts.get_mut(self.index) else {
            return;
        };
        if index == options_len {
            if !multi_select {
                draft.selected.clear();
            }
            self.editing_other = true;
            return;
        }
        let Some(option_id) = option_id else {
            return;
        };
        if multi_select {
            if !draft.selected.insert(option_id.clone()) {
                draft.selected.remove(&option_id);
            }
        } else {
            draft.selected.clear();
            draft.selected.insert(option_id);
            draft.other.clear();
        }
    }
}

pub(crate) fn handle_question_key(prompt: &mut QuestionPrompt, key: KeyEvent) -> QuestionKey {
    if !is_press(&key) {
        return QuestionKey::Pending;
    }
    if is_ctrl(&key, 'c') {
        return QuestionKey::Cancel;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    if prompt.editing_other {
        match key.code {
            // Esc leaves the text field; it does not abandon the whole turn.
            KeyCode::Esc => {
                prompt.editing_other = false;
                return QuestionKey::Pending;
            }
            KeyCode::Enter => {
                if prompt.other_is_empty() {
                    return QuestionKey::Pending;
                }
                prompt.editing_other = false;
            }
            KeyCode::Backspace => {
                if let Some(draft) = prompt.draft_mut() {
                    draft.other.pop();
                }
                return QuestionKey::Pending;
            }
            KeyCode::Char(character) if !ctrl && !alt => {
                if let Some(draft) = prompt.draft_mut() {
                    draft.other.push(character);
                }
                return QuestionKey::Pending;
            }
            _ => return QuestionKey::Pending,
        }
    } else {
        match key.code {
            KeyCode::Esc => return QuestionKey::Cancel,
            KeyCode::Up | KeyCode::Char('k') => {
                prompt.cursor = prompt.cursor.saturating_sub(1);
                return QuestionKey::Pending;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                prompt.cursor = (prompt.cursor + 1).min(prompt.option_count().saturating_sub(1));
                return QuestionKey::Pending;
            }
            KeyCode::Char(character @ '1'..='9') => {
                let index = character as usize - '1' as usize;
                prompt.choose_option(index);
                return QuestionKey::Pending;
            }
            KeyCode::Char(' ') => {
                prompt.choose_option(prompt.cursor);
                return QuestionKey::Pending;
            }
            KeyCode::Enter => {
                let on_other = match prompt.question() {
                    Some(question) => {
                        question.allow_other && prompt.cursor == question.options.len()
                    }
                    None => false,
                };
                if on_other && prompt.other_is_empty() {
                    prompt.choose_option(prompt.cursor);
                    return QuestionKey::Pending;
                }
            }
            _ => return QuestionKey::Pending,
        }
    }
    if !prompt.has_answer() {
        return QuestionKey::Pending;
    }
    if prompt.index + 1 >= prompt.request.questions.len() {
        QuestionKey::Complete
    } else {
        prompt.index += 1;
        prompt.cursor = 0;
        prompt.editing_other = false;
        QuestionKey::Pending
    }
}

/// Pinned question header, scrollable options, pinned hint bar.
pub(crate) fn draw_question_panel(
    frame: &mut Frame,
    area: Rect,
    prompt: &QuestionPrompt,
    theme: &Theme,
) {
    let (Some(question), Some(draft)) = (prompt.question(), prompt.draft()) else {
        return;
    };
    if area.width == 0 || area.height == 0 {
        return;
    }
    let block = bordered(
        format!(
            " {} · {}/{} ",
            truncate_display(&sanitize_terminal_text(&question.header), 40),
            prompt.index + 1,
            prompt.request.questions.len()
        ),
        theme.accent,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let width = usize::from(inner.width);
    let header: Vec<Line<'static>> =
        wrap_display(&sanitize_terminal_text(&question.question), width)
            .into_iter()
            .take(2)
            .map(|piece| Line::from(Span::styled(piece, theme.strong)))
            .collect();
    let body_height = inner.height.saturating_sub(1);
    let header_height = (header.len() as u16).min(body_height);
    let list_height = usize::from(body_height.saturating_sub(header_height));
    frame.render_widget(
        Paragraph::new(header),
        Rect::new(inner.x, inner.y, inner.width, header_height),
    );

    let label_width = width.saturating_sub(8);
    let mut rows: Vec<Line<'static>> = Vec::new();
    let mut active_range = (0usize, 0usize);
    for (index, option) in question.options.iter().enumerate() {
        let active = prompt.cursor == index && !prompt.editing_other;
        let selected = draft.selected.contains(&option.id);
        if active {
            active_range.0 = rows.len();
        }
        rows.push(Line::from(vec![
            Span::styled(if active { "❯ " } else { "  " }, theme.accent),
            Span::styled(
                format!("{} {}. ", if selected { "◉" } else { "○" }, index + 1),
                if selected { theme.success } else { theme.muted },
            ),
            Span::styled(
                truncate_display(&sanitize_terminal_text(&option.label), label_width),
                if active { theme.strong } else { theme.text },
            ),
        ]));
        if active && !option.description.is_empty() {
            rows.push(Line::from(Span::styled(
                format!(
                    "      {}",
                    truncate_display(
                        &sanitize_terminal_text(&option.description),
                        width.saturating_sub(6)
                    )
                ),
                theme.muted,
            )));
        }
        if active {
            active_range.1 = rows.len() - 1;
        }
    }
    if question.allow_other {
        let index = question.options.len();
        let active = prompt.cursor == index;
        if active {
            active_range = (rows.len(), rows.len());
        }
        let other = sanitize_terminal_text(&draft.other);
        let filled = !other.trim().is_empty();
        let label = if prompt.editing_other {
            format!("Other: {other}▏")
        } else if filled {
            format!("Other: {other}")
        } else {
            "Other…".into()
        };
        rows.push(Line::from(vec![
            Span::styled(if active { "❯ " } else { "  " }, theme.accent),
            Span::styled(
                format!("{} {}. ", if filled { "◉" } else { "○" }, index + 1),
                if filled { theme.success } else { theme.muted },
            ),
            Span::styled(
                truncate_display(&label, label_width),
                if active { theme.strong } else { theme.text },
            ),
        ]));
    }
    // Keep the active option (and its description) in view.
    let offset = (active_range.1 + 1).saturating_sub(list_height.max(1));
    let offset = offset.min(active_range.0);
    let visible: Vec<Line<'static>> = rows
        .iter()
        .skip(offset)
        .take(list_height)
        .cloned()
        .collect();
    frame.render_widget(
        Paragraph::new(visible),
        Rect::new(
            inner.x,
            inner.y.saturating_add(header_height),
            inner.width,
            list_height as u16,
        ),
    );
    let hint = if prompt.editing_other {
        "type an answer · enter confirm · esc back to options"
    } else if question.multi_select {
        "↑↓ move · space select · enter confirm · esc cancel turn"
    } else {
        "↑↓ move · 1-9 select · enter confirm · esc cancel turn"
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(hint, theme.muted))),
        Rect::new(inner.x, inner.bottom().saturating_sub(1), inner.width, 1),
    );
}

// ---------------------------------------------------------------------------
// Searchable list pickers (models, sessions)
// ---------------------------------------------------------------------------

/// Query, selection, and scroll position of a searchable picker.
#[derive(Debug, Default)]
pub(crate) struct ListState {
    pub(crate) query: String,
    pub(crate) selected: usize,
    pub(crate) offset: usize,
    /// Rows visible in the last draw (the PgUp/PgDn step).
    page: usize,
}

impl ListState {
    /// Keeps the selection in range and scrolled into a `rows`-high window.
    pub(crate) fn clamp(&mut self, len: usize, rows: usize) {
        let rows = rows.max(1);
        self.page = rows;
        if len == 0 {
            self.selected = 0;
            self.offset = 0;
            return;
        }
        self.selected = self.selected.min(len - 1);
        if self.selected < self.offset {
            self.offset = self.selected;
        } else if self.selected >= self.offset + rows {
            self.offset = self.selected + 1 - rows;
        }
        self.offset = self.offset.min(len.saturating_sub(rows));
    }

    fn reset(&mut self) {
        self.selected = 0;
        self.offset = 0;
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ListKey {
    Ignored,
    Select,
    Cancel,
    Refresh,
}

fn handle_list_key(state: &mut ListState, key: KeyEvent, len: usize) -> ListKey {
    if !is_press(&key) {
        return ListKey::Ignored;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let last = len.saturating_sub(1);
    let page = state.page.max(1);
    match key.code {
        KeyCode::Esc => return ListKey::Cancel,
        KeyCode::Char('c') if ctrl => return ListKey::Cancel,
        KeyCode::Char('r') if ctrl => return ListKey::Refresh,
        KeyCode::Enter => return ListKey::Select,
        KeyCode::Up => state.selected = state.selected.saturating_sub(1),
        KeyCode::Down => state.selected = (state.selected + 1).min(last),
        KeyCode::PageUp => state.selected = state.selected.saturating_sub(page),
        KeyCode::PageDown => state.selected = (state.selected + page).min(last),
        KeyCode::Backspace => {
            state.query.pop();
            state.reset();
        }
        KeyCode::Char('u') if ctrl => {
            state.query.clear();
            state.reset();
        }
        KeyCode::Char(character) if !ctrl && !alt => {
            state.query.push(character);
            state.reset();
        }
        _ => {}
    }
    ListKey::Ignored
}

fn matches_query(haystack: &str, query: &str) -> bool {
    let haystack = haystack.to_lowercase();
    query
        .split_whitespace()
        .all(|term| haystack.contains(&term.to_lowercase()))
}

/// Shared chrome for pickers: search line, rows, and a pinned hint line.
/// Returns how many item rows fit.
fn picker_rows(area: Rect) -> usize {
    usize::from(area.height.saturating_sub(2)).max(1)
}

#[allow(clippy::too_many_arguments)]
fn draw_picker_frame(
    frame: &mut Frame,
    theme: &Theme,
    query: &str,
    placeholder: &str,
    counter: String,
    rows: Vec<Line<'static>>,
    empty_message: &str,
    hint: &str,
) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    let mut search = vec![Span::styled(
        "⌕ ",
        theme.accent.add_modifier(Modifier::BOLD),
    )];
    if query.is_empty() {
        search.push(Span::styled(
            placeholder.to_string(),
            theme.muted.add_modifier(Modifier::ITALIC),
        ));
    } else {
        search.push(Span::styled(query.to_string(), theme.strong));
    }
    search.push(Span::styled(format!("  {counter}"), theme.muted));
    frame.render_widget(
        Paragraph::new(Line::from(search)),
        Rect::new(area.x, area.y, area.width, 1),
    );
    let body = if rows.is_empty() {
        vec![Line::from(Span::styled(
            format!("  {empty_message}"),
            theme.muted.add_modifier(Modifier::ITALIC),
        ))]
    } else {
        rows
    };
    let body_height = area.height.saturating_sub(2);
    frame.render_widget(
        Paragraph::new(body),
        Rect::new(area.x, area.y.saturating_add(1), area.width, body_height),
    );
    if area.height >= 2 {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_display(hint, usize::from(area.width)),
                theme.muted,
            ))),
            Rect::new(area.x, area.bottom().saturating_sub(1), area.width, 1),
        );
    }
    let query_width = match u16::try_from(display_width(query)) {
        Ok(width) => width,
        Err(_) => u16::MAX,
    };
    frame.set_cursor_position(Position::new(
        area.x
            .saturating_add(2)
            .saturating_add(query_width)
            .min(area.right().saturating_sub(1)),
        area.y,
    ));
}

fn range_counter(state: &ListState, shown: usize, filtered: usize, total: usize) -> String {
    let range = if filtered == 0 {
        "0".to_string()
    } else {
        format!("{}–{}", state.offset + 1, state.offset + shown)
    };
    if filtered == total {
        format!("{range} of {total}")
    } else {
        format!("{range} of {filtered} (filtered from {total})")
    }
}

fn model_matches(model: &ModelSummary, query: &str) -> bool {
    matches_query(
        &format!(
            "{} {} {}",
            model.model_id, model.display_name, model.category
        ),
        query,
    )
}

fn model_row(
    model: &ModelSummary,
    selected: bool,
    current: &str,
    width: usize,
    theme: &Theme,
) -> Line<'static> {
    let name_style = if selected {
        theme.accent.add_modifier(Modifier::BOLD)
    } else {
        theme.strong
    };
    let mut spans = vec![
        Span::styled(
            if selected { "❯ " } else { "  " },
            theme.success.add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("{:<10}", format!("[{}]", provider_label(&model.model_id))),
            theme.info,
        ),
        Span::styled(
            truncate_display(&sanitize_terminal_text(&model.display_name), width / 3),
            name_style,
        ),
    ];
    if model.model_id == current {
        spans.push(Span::styled(" ● current", theme.success));
    }
    let price = match model.credit_price_micro {
        Some(price) => format!(" · {price} µc/tok"),
        None => String::new(),
    };
    spans.push(Span::styled(
        format!(
            "  {} · {}k ctx{price}",
            sanitize_terminal_text(&model.model_id),
            model.context_window / 1000
        ),
        theme.muted,
    ));
    Line::from(spans)
}

/// Draws the model list, sizing the scroll window from the real viewport.
pub(crate) fn draw_model_picker(
    frame: &mut Frame,
    theme: &Theme,
    state: &mut ListState,
    filtered: &[&ModelSummary],
    total: usize,
    current: &str,
) {
    let area = frame.area();
    let rows = picker_rows(area);
    state.clamp(filtered.len(), rows);
    let width = usize::from(area.width);
    let lines: Vec<Line<'static>> = filtered
        .iter()
        .enumerate()
        .skip(state.offset)
        .take(rows)
        .map(|(index, model)| model_row(model, index == state.selected, current, width, theme))
        .collect();
    let counter = range_counter(state, lines.len(), filtered.len(), total);
    draw_picker_frame(
        frame,
        theme,
        &state.query,
        "type to search models",
        counter,
        lines,
        "no models match",
        "  ↑↓ navigate · pgup/pgdn page · enter select · ctrl+r refresh · esc cancel",
    );
}

enum Loading {
    Done(Result<Vec<ModelSummary>, String>),
    Tick,
    Input(Option<Result<Event, io::Error>>),
}

/// Fetches models with a spinner. Esc, ctrl+c, or a closed input stream
/// cancel (`Ok(None)`). The animation ticker only exists while loading.
async fn load_models(
    screen: &mut Screen,
    client: &RoninApiClient,
    refresh: bool,
) -> Result<Option<Vec<ModelSummary>>, String> {
    let fetch = async {
        let result = if refresh {
            client.refresh_models().await
        } else {
            client.models().await
        };
        match result {
            Ok(models) => Ok(models),
            Err(error) => Err(error.to_string()),
        }
    };
    tokio::pin!(fetch);
    let mut ticker = tokio::time::interval(Duration::from_millis(80));
    let label = if refresh {
        "Refreshing models…"
    } else {
        "Loading models…"
    };
    loop {
        let theme = screen.theme;
        let spin = SPINNER[(screen.tick as usize) % SPINNER.len()];
        let drawn = screen.draw(|frame| {
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(
                        format!("{spin} "),
                        theme.accent.add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(label, theme.text),
                    Span::styled("  esc cancel", theme.muted),
                ])),
                frame.area(),
            );
        });
        if let Err(error) = drawn {
            return Err(error);
        }
        let step = tokio::select! {
            result = &mut fetch => Loading::Done(result),
            _ = ticker.tick() => Loading::Tick,
            input = screen.events.next() => Loading::Input(input),
        };
        match step {
            Loading::Done(Ok(models)) => return Ok(Some(models)),
            Loading::Done(Err(error)) => return Err(error),
            Loading::Tick => screen.tick += 1,
            Loading::Input(Some(Ok(Event::Key(key)))) => {
                if is_press(&key) && (key.code == KeyCode::Esc || is_ctrl(&key, 'c')) {
                    return Ok(None);
                }
            }
            Loading::Input(Some(Ok(_))) => {}
            Loading::Input(Some(Err(_)) | None) => return Ok(None),
        }
    }
}

enum Browse {
    Selected(String),
    Cancelled,
    Refresh,
}

async fn browse_models(
    screen: &mut Screen,
    state: &mut ListState,
    models: &[ModelSummary],
    current: &str,
) -> Result<Browse, String> {
    loop {
        let filtered: Vec<&ModelSummary> = models
            .iter()
            .filter(|model| model_matches(model, &state.query))
            .collect();
        let theme = screen.theme;
        let drawn = screen.draw(|frame| {
            draw_model_picker(frame, &theme, state, &filtered, models.len(), current);
        });
        if let Err(error) = drawn {
            return Err(error);
        }
        // Blocks on input only: no idle redraw ticker once models are loaded.
        let event = match screen.events.next().await {
            Some(Ok(event)) => event,
            Some(Err(_)) | None => return Ok(Browse::Cancelled),
        };
        let key = match event {
            Event::Key(key) => key,
            Event::Paste(text) => {
                state
                    .query
                    .push_str(&sanitize_terminal_text(&text).replace('\n', " "));
                state.reset();
                continue;
            }
            _ => continue,
        };
        match handle_list_key(state, key, filtered.len()) {
            ListKey::Select => {
                if let Some(model) = filtered.get(state.selected) {
                    return Ok(Browse::Selected(model.model_id.clone()));
                }
            }
            ListKey::Cancel => return Ok(Browse::Cancelled),
            ListKey::Refresh => return Ok(Browse::Refresh),
            ListKey::Ignored => {}
        }
    }
}

/// Searchable picker over tool-capable models. `Ok(None)` means cancelled.
pub(crate) async fn model_picker(
    screen: &mut Screen,
    client: &RoninApiClient,
    current: &str,
) -> Result<Option<String>, String> {
    let mut state = ListState::default();
    let mut refresh = false;
    let mut first_load = true;
    loop {
        let models = match load_models(screen, client, refresh).await {
            Ok(Some(models)) => models,
            Ok(None) => return Ok(None),
            Err(error) => return Err(error),
        };
        let eligible: Vec<ModelSummary> = models
            .into_iter()
            .filter(|model| model.supports_tools)
            .collect();
        if eligible.is_empty() {
            return Err(
                "No tool-capable model is available. Run `ronin login` or `ronin providers setup codex|claude|opencode`."
                    .into(),
            );
        }
        if first_load {
            if let Some(position) = eligible.iter().position(|model| model.model_id == current) {
                state.selected = position;
            }
            first_load = false;
        }
        match browse_models(screen, &mut state, &eligible, current).await {
            Ok(Browse::Selected(model)) => return Ok(Some(model)),
            Ok(Browse::Cancelled) => return Ok(None),
            Ok(Browse::Refresh) => refresh = true,
            Err(error) => return Err(error),
        }
    }
}

fn session_matches(session: &LocalSession, query: &str) -> bool {
    let title = match &session.title {
        Some(title) => title.as_str(),
        None => "",
    };
    matches_query(&format!("{title} {} {}", session.model, session.id), query)
}

fn session_row(
    session: &LocalSession,
    selected: bool,
    current: Option<&str>,
    width: usize,
    theme: &Theme,
) -> Line<'static> {
    let title = match &session.title {
        Some(title) if !title.trim().is_empty() => sanitize_terminal_text(title),
        _ => "Untitled session".into(),
    };
    let updated = session
        .updated_at
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d %H:%M");
    let mut spans = vec![
        Span::styled(
            if selected { "❯ " } else { "  " },
            theme.success.add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            truncate_display(&title, (width * 2 / 5).max(8)),
            if selected {
                theme.accent.add_modifier(Modifier::BOLD)
            } else {
                theme.strong
            },
        ),
    ];
    if current == Some(session.id.as_str()) {
        spans.push(Span::styled(" ● current", theme.success));
    }
    spans.push(Span::styled(
        format!(
            "  {} · {updated} · {} round{} · {} cr · {}",
            sanitize_terminal_text(&session.model),
            session.rounds,
            if session.rounds == 1 { "" } else { "s" },
            credits(session.cost_micro),
            short_id(&session.id)
        ),
        theme.muted,
    ));
    Line::from(spans)
}

pub(crate) fn draw_session_picker(
    frame: &mut Frame,
    theme: &Theme,
    state: &mut ListState,
    filtered: &[&LocalSession],
    total: usize,
    current: Option<&str>,
) {
    let area = frame.area();
    let rows = picker_rows(area);
    state.clamp(filtered.len(), rows);
    let width = usize::from(area.width);
    let lines: Vec<Line<'static>> = filtered
        .iter()
        .enumerate()
        .skip(state.offset)
        .take(rows)
        .map(|(index, session)| {
            session_row(session, index == state.selected, current, width, theme)
        })
        .collect();
    let counter = range_counter(state, lines.len(), filtered.len(), total);
    draw_picker_frame(
        frame,
        theme,
        &state.query,
        "type to search sessions",
        counter,
        lines,
        "no sessions match",
        "  ↑↓ navigate · pgup/pgdn page · enter resume · esc cancel",
    );
}

/// Searchable picker over `sessions`; returns the chosen session ID or
/// `Ok(None)` when cancelled (esc, ctrl+c, or end of input).
pub(crate) async fn session_picker(
    screen: &mut Screen,
    sessions: &[LocalSession],
    current: Option<&str>,
) -> Result<Option<String>, String> {
    let mut state = ListState::default();
    if let Some(position) = sessions
        .iter()
        .position(|session| Some(session.id.as_str()) == current)
    {
        state.selected = position;
    }
    loop {
        let filtered: Vec<&LocalSession> = sessions
            .iter()
            .filter(|session| session_matches(session, &state.query))
            .collect();
        let theme = screen.theme;
        let drawn = screen.draw(|frame| {
            draw_session_picker(
                frame,
                &theme,
                &mut state,
                &filtered,
                sessions.len(),
                current,
            );
        });
        if let Err(error) = drawn {
            return Err(error);
        }
        let event = match screen.events.next().await {
            Some(Ok(event)) => event,
            Some(Err(_)) | None => return Ok(None),
        };
        let key = match event {
            Event::Key(key) => key,
            Event::Paste(text) => {
                state
                    .query
                    .push_str(&sanitize_terminal_text(&text).replace('\n', " "));
                state.reset();
                continue;
            }
            _ => continue,
        };
        match handle_list_key(&mut state, key, filtered.len()) {
            ListKey::Select => {
                if let Some(session) = filtered.get(state.selected) {
                    return Ok(Some(session.id.clone()));
                }
            }
            ListKey::Cancel => return Ok(None),
            // Session lists are local; there is nothing to refresh.
            ListKey::Refresh | ListKey::Ignored => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{RoninConfig, ThemeMode};
    use ratatui::{backend::TestBackend, Terminal};
    use ronin_agent_core::{AgentToolDefinition, AgentToolKind, ToolResult, UserQuestionOption};

    fn theme() -> Theme {
        Theme::build(ThemeMode::Dark, false)
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn request(
        questions: Vec<UserQuestion>,
    ) -> (
        QuestionRequest,
        oneshot::Receiver<Result<Vec<UserAnswer>, String>>,
    ) {
        let (response, receiver) = oneshot::channel();
        (
            QuestionRequest {
                questions,
                response,
            },
            receiver,
        )
    }

    fn question(multi_select: bool, allow_other: bool, options: usize) -> UserQuestion {
        UserQuestion {
            id: "choice".into(),
            header: "Choice".into(),
            question: "Choose an option".into(),
            options: (0..options)
                .map(|index| UserQuestionOption {
                    id: [
                        "one", "two", "three", "four", "five", "six", "seven", "eight", "nine",
                        "ten",
                    ][index % 10]
                        .into(),
                    label: format!("Option {}", index + 1),
                    description: "details".into(),
                })
                .collect(),
            multi_select,
            allow_other,
        }
    }

    fn prompt(multi_select: bool, allow_other: bool) -> QuestionPrompt {
        let (request, _) = request(vec![question(multi_select, allow_other, 2)]);
        match QuestionPrompt::open(request) {
            Some(prompt) => prompt,
            None => panic!("prompt should open"),
        }
    }

    fn terminal(width: u16, height: u16) -> Terminal<TestBackend> {
        match Terminal::new(TestBackend::new(width, height)) {
            Ok(terminal) => terminal,
            Err(error) => panic!("terminal: {error}"),
        }
    }

    #[test]
    fn single_and_multi_select_keys_produce_stable_option_ids() {
        let mut single = prompt(false, false);
        assert_eq!(
            handle_question_key(&mut single, key(KeyCode::Char('2'))),
            QuestionKey::Pending
        );
        assert_eq!(
            handle_question_key(&mut single, key(KeyCode::Enter)),
            QuestionKey::Complete
        );
        assert_eq!(single.answers()[0].selected_option_ids, ["two"]);

        let mut multi = prompt(true, false);
        handle_question_key(&mut multi, key(KeyCode::Char('1')));
        handle_question_key(&mut multi, key(KeyCode::Down));
        handle_question_key(&mut multi, key(KeyCode::Char(' ')));
        assert_eq!(
            handle_question_key(&mut multi, key(KeyCode::Enter)),
            QuestionKey::Complete
        );
        assert_eq!(multi.answers()[0].selected_option_ids, ["one", "two"]);
    }

    #[test]
    fn other_answer_uses_inline_editor_and_esc_returns_to_options() {
        let mut value = prompt(false, true);
        handle_question_key(&mut value, key(KeyCode::Down));
        handle_question_key(&mut value, key(KeyCode::Down));
        assert_eq!(
            handle_question_key(&mut value, key(KeyCode::Enter)),
            QuestionKey::Pending
        );
        assert!(value.editing_other);
        assert_eq!(
            handle_question_key(&mut value, key(KeyCode::Esc)),
            QuestionKey::Pending
        );
        assert!(!value.editing_other, "esc leaves the text field only");
        handle_question_key(&mut value, key(KeyCode::Enter));
        assert!(value.editing_other);
        for character in "custom".chars() {
            handle_question_key(&mut value, key(KeyCode::Char(character)));
        }
        assert_eq!(
            handle_question_key(&mut value, key(KeyCode::Enter)),
            QuestionKey::Complete
        );
        assert_eq!(value.answers()[0].other_text.as_deref(), Some("custom"));
        assert_eq!(
            handle_question_key(&mut value, key(KeyCode::Esc)),
            QuestionKey::Cancel
        );
    }

    #[test]
    fn empty_question_requests_are_rejected_without_panicking() {
        let (request, mut receiver) = request(Vec::new());
        assert!(QuestionPrompt::open(request).is_none());
        match receiver.try_recv() {
            Ok(Err(message)) => assert!(message.contains("no questions")),
            _ => panic!("the request must be answered with an error"),
        }
    }

    #[test]
    fn panels_survive_tiny_terminals() {
        let theme = theme();
        let long_question = {
            let (request, _) = request(vec![question(false, true, 9)]);
            match QuestionPrompt::open(request) {
                Some(prompt) => prompt,
                None => panic!("prompt should open"),
            }
        };
        let mut permission = PermissionView::new(ToolPermissionDescription {
            summary: "Run a command with a very long summary".into(),
            preview: Some("+added\n-removed\n@@ hunk\n".repeat(20)),
            persistence_key: "bash".into(),
            warning: Some("Dangerous".into()),
        });
        let models = [ModelSummary {
            model_id: "codex/gpt".into(),
            display_name: "GPT".into(),
            category: "chat".into(),
            supports_tools: true,
            context_window: 200_000,
            credit_price_micro: Some(3),
        }];
        let filtered: Vec<&ModelSummary> = models.iter().collect();
        for width in 0u16..6 {
            for height in 0u16..5 {
                let mut terminal = terminal(width, height);
                let drawn = terminal.draw(|frame| {
                    let area = frame.area();
                    draw_permission_panel(frame, area, &mut permission, &theme);
                    draw_question_panel(frame, area, &long_question, &theme);
                    let mut state = ListState::default();
                    draw_model_picker(frame, &theme, &mut state, &filtered, 1, "codex/gpt");
                });
                assert!(drawn.is_ok());
            }
        }
    }

    #[test]
    fn permission_action_bar_is_never_clipped_and_preview_scrolls() {
        let theme = theme();
        let mut view = PermissionView::new(ToolPermissionDescription {
            summary: "Edit src/main.rs".into(),
            preview: Some((0..40).map(|index| format!("+line {index}\n")).collect()),
            persistence_key: "edit_file".into(),
            warning: None,
        });
        let mut terminal = terminal(60, 10);
        let render = |terminal: &mut Terminal<TestBackend>, view: &mut PermissionView| -> String {
            if let Err(error) = terminal.draw(|frame| {
                let area = frame.area();
                draw_permission_panel(frame, area, view, &theme);
            }) {
                panic!("draw: {error}");
            }
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect()
        };
        let first = render(&mut terminal, &mut view);
        assert!(first.contains("allow"));
        assert!(first.contains("+line 0"));
        assert_eq!(
            handle_permission_key(&mut view, key(KeyCode::PageDown)),
            PermissionKey::Ignored
        );
        let scrolled = render(&mut terminal, &mut view);
        assert!(!scrolled.contains("+line 0 "));
        assert!(scrolled.contains("allow"));
        handle_permission_key(&mut view, key(KeyCode::End));
        let end = render(&mut terminal, &mut view);
        assert!(end.contains("+line 39"));
        assert_eq!(
            handle_permission_key(&mut view, key(KeyCode::Char('y'))),
            PermissionKey::Decide(PermissionDecision::Yes)
        );
        assert_eq!(
            handle_permission_key(&mut view, key(KeyCode::Esc)),
            PermissionKey::Cancel
        );
    }

    #[test]
    fn permission_scroll_reveals_every_character_of_long_summary_and_preview() {
        let theme = theme();
        let command = "0123456789".repeat(20);
        let mut view = PermissionView::new(ToolPermissionDescription {
            summary: command.clone(),
            preview: Some(command.clone()),
            persistence_key: "bash".into(),
            warning: None,
        });
        // One body row per page, with 38 cells inside the border.
        let mut terminal = terminal(40, 4);
        let mut visible = String::new();
        loop {
            if let Err(error) = terminal.draw(|frame| {
                draw_permission_panel(frame, frame.area(), &mut view, &theme);
            }) {
                panic!("draw: {error}");
            }
            let buffer = terminal.backend().buffer();
            for x in 1..39 {
                visible.push_str(buffer[(x, 1)].symbol().trim_end());
            }
            if view.scroll == view.max_scroll() {
                break;
            }
            handle_permission_key(&mut view, key(KeyCode::PageDown));
        }
        assert_eq!(visible, command.repeat(2));
    }

    #[test]
    fn model_picker_scrolls_past_the_eighth_row() {
        let theme = theme();
        let models: Vec<ModelSummary> = (0..42)
            .map(|index| ModelSummary {
                model_id: format!("provider/model-{index:02}"),
                display_name: format!("Model {index:02}"),
                category: "chat".into(),
                supports_tools: true,
                context_window: 128_000,
                credit_price_micro: None,
            })
            .collect();
        let filtered: Vec<&ModelSummary> = models.iter().collect();
        let mut state = ListState::default();
        let mut terminal = terminal(80, 14);
        for _ in 0..20 {
            handle_list_key(&mut state, key(KeyCode::Down), filtered.len());
            if let Err(error) = terminal.draw(|frame| {
                draw_model_picker(frame, &theme, &mut state, &filtered, models.len(), "");
            }) {
                panic!("draw: {error}");
            }
        }
        assert_eq!(state.selected, 20);
        // A 14-row viewport shows 12 models: the window must have scrolled.
        assert_eq!(state.offset, 9);
        let content: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(content.contains("Model 20"));
        assert!(content.contains("10–21 of 42"));
        handle_list_key(&mut state, key(KeyCode::PageDown), filtered.len());
        assert_eq!(state.selected, 32);
    }

    struct ShellTool;

    #[async_trait]
    impl AgentTool for ShellTool {
        fn definition(&self) -> AgentToolDefinition {
            AgentToolDefinition {
                name: "bash".into(),
                description: String::new(),
                parameters: serde_json::json!({}),
            }
        }
        fn kind(&self) -> AgentToolKind {
            AgentToolKind::Shell
        }
        async fn execute(&self, _: &Value, _: &CancellationToken) -> ToolResult {
            ToolResult::ok("")
        }
    }

    #[tokio::test]
    async fn authorizer_denies_when_the_turn_is_cancelled() {
        let home = match tempfile::tempdir() {
            Ok(home) => home,
            Err(error) => panic!("tempdir: {error}"),
        };
        let policy = match PermissionController::new(
            home.path(),
            home.path(),
            RoninConfig::default(),
            false,
            false,
        ) {
            Ok(policy) => Arc::new(policy),
            Err(error) => panic!("policy: {error}"),
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let authorizer = TuiAuthorizer {
            tx,
            policy,
            cancel: cancel.clone(),
        };
        let description = ToolPermissionDescription {
            summary: "Run `rm -rf build`".into(),
            preview: Some("rm -rf build".into()),
            persistence_key: "bash:rm -rf build".into(),
            warning: None,
        };
        let args = serde_json::json!({"command": "rm -rf build"});
        let pending = authorizer.authorize(&ShellTool, &args, Some(&description));
        tokio::pin!(pending);
        // The prompt is delivered to the UI and left unanswered…
        let held = tokio::select! {
            _ = &mut pending => panic!("authorize must wait for an answer"),
            request = rx.recv() => request,
        };
        assert!(held.is_some());
        // …then the user interrupts the turn.
        cancel.cancel();
        let allowed = match tokio::time::timeout(Duration::from_secs(2), pending).await {
            Ok(allowed) => allowed,
            Err(_) => panic!("authorize ignored cancellation"),
        };
        assert!(!allowed);
        // A cancelled turn never opens another prompt.
        assert!(
            !authorizer
                .authorize(&ShellTool, &args, Some(&description))
                .await
        );
        assert!(rx.try_recv().is_err());
    }
}

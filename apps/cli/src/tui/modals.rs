//! Scrollable modals and pickers drawn in the inline live area: the model
//! and session pickers, the permission prompt, and the question prompt.
//!
//! Every layout computation saturates so terminals only a few cells wide
//! render a clipped panel instead of panicking.

use super::{
    is_press, next_input,
    render::{credits, diff_line_style, provider_label, short_id, spinner, Screen},
    text::{display_width, sanitize_terminal_text, truncate_display, wrap_display},
    theme::Theme,
};
use crate::{client::RoninApiClient, permissions::PermissionController, storage::SessionSummary};
use async_trait::async_trait;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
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
use std::{borrow::Cow, collections::HashSet, sync::Arc, time::Duration};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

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
        _call_id: &str,
    ) -> bool {
        if let Some(decision) = self.policy.preauthorize(tool, description) {
            return decision;
        }
        let Some(description) = description else {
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
            PermissionDecision::Always => self.policy.persist_grant(tool, description).is_ok(),
        }
    }
}

fn sanitize_in_place(text: &mut String) {
    if let Cow::Owned(clean) = sanitize_terminal_text(text) {
        *text = clean;
    }
}

/// Keep pasted answers and searches on a single line.
fn append_paste(target: &mut String, text: &str) -> bool {
    let clean = sanitize_terminal_text(text);
    if clean.contains('\n') {
        target.push_str(&clean.replace('\n', " "));
    } else {
        target.push_str(&clean);
    }
    !clean.is_empty()
}

/// Scroll state and wrapped rows for one permission prompt.
pub(crate) struct PermissionView {
    description: ToolPermissionDescription,
    rows: Vec<Line<'static>>,
    width: Option<usize>,
    scroll: usize,
    page: usize,
}

impl PermissionView {
    pub(crate) fn new(mut description: ToolPermissionDescription) -> Self {
        sanitize_in_place(&mut description.summary);
        if let Some(preview) = &mut description.preview {
            sanitize_in_place(preview);
        }
        if let Some(warning) = &mut description.warning {
            sanitize_in_place(warning);
        }
        Self {
            description,
            rows: Vec::new(),
            width: None,
            scroll: 0,
            page: 1,
        }
    }

    /// Height and scroll only change the visible slice.
    fn wrap_rows(&mut self, width: usize, theme: &Theme) {
        if self.width == Some(width) {
            return;
        }
        self.rows.clear();
        if let Some(warning) = &self.description.warning {
            self.rows.push(Line::from(Span::styled(
                truncate_display(warning, width).into_owned(),
                theme.error,
            )));
        }
        let mut append = |text: &str, style| {
            self.rows.extend(
                wrap_display(text, width)
                    .into_iter()
                    .map(|piece| Line::from(Span::styled(piece, style))),
            );
        };
        append(&self.description.summary, theme.strong);
        if let Some(preview) = &self.description.preview {
            for line in preview.lines() {
                append(line, diff_line_style(line, theme));
            }
        }
        self.width = Some(width);
    }

    fn max_scroll(&self) -> usize {
        self.rows.len().saturating_sub(self.page)
    }
}

/// Result of one key press in a permission prompt.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PermissionKey {
    Scrolled,
    Decide(PermissionDecision),
    Cancel,
    Ignored,
}

/// Distinguishes scrolling from keys that leave the viewport unchanged.
pub(crate) fn handle_permission_key(view: &mut PermissionView, key: KeyEvent) -> PermissionKey {
    if !is_press(&key) {
        return PermissionKey::Ignored;
    }
    if is_ctrl(&key, 'c') {
        return PermissionKey::Cancel;
    }
    let previous = view.scroll;
    let page = view.page;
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
    if previous == view.scroll {
        PermissionKey::Ignored
    } else {
        PermissionKey::Scrolled
    }
}

/// Draw the shared prompt border and reserve the last inner row for actions.
fn panel(
    frame: &mut Frame,
    area: Rect,
    title: impl Into<Cow<'static, str>>,
    style: ratatui::style::Style,
) -> Option<(Rect, Rect)> {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(style)
        .title(Span::styled(title, style.add_modifier(Modifier::BOLD)));
    let mut body = block.inner(area);
    frame.render_widget(block, area);
    if body.is_empty() {
        return None;
    }
    body.height -= 1;
    Some((body, Rect::new(body.x, body.bottom(), body.width, 1)))
}

/// Scroll the full summary and preview together above the pinned action bar.
pub(crate) fn draw_permission_panel(
    frame: &mut Frame,
    area: Rect,
    view: &mut PermissionView,
    theme: &Theme,
) {
    let Some((inner, footer)) = panel(frame, area, " Permission required ", theme.warning) else {
        return;
    };
    view.wrap_rows(usize::from(inner.width), theme);
    let preview_height = inner.height;
    view.page = usize::from(preview_height).max(1);
    view.scroll = view.scroll.min(view.max_scroll());
    for (y, line) in (inner.y..inner.y + preview_height).zip(&view.rows[view.scroll..]) {
        frame.render_widget(line, Rect::new(inner.x, y, inner.width, 1));
    }
    let mut actions = vec![
        Span::styled("y", theme.success.add_modifier(Modifier::BOLD)),
        Span::styled(" allow · ", theme.muted),
        Span::styled("a", theme.info.add_modifier(Modifier::BOLD)),
        Span::styled(" always · ", theme.muted),
        Span::styled("n", theme.error.add_modifier(Modifier::BOLD)),
        Span::styled(" deny", theme.muted),
    ];
    let scrollable = view.rows.len() > usize::from(preview_height);
    if scrollable {
        actions.push(Span::styled(" · ↑↓ scroll", theme.muted));
    }
    actions.push(Span::styled(" · esc cancel", theme.muted));
    if scrollable {
        let last = (view.scroll + usize::from(preview_height)).min(view.rows.len());
        actions.push(Span::styled(
            format!("  {}–{} of {}", view.scroll + 1, last, view.rows.len()),
            theme.muted,
        ));
    }
    frame.render_widget(Line::from(actions), footer);
}

/// Asks for permission outside of a turn (used by `/init`). Esc, ctrl+c, and
/// a closed input stream all deny.
pub(crate) async fn prompt_permission(
    screen: &mut Screen,
    description: ToolPermissionDescription,
) -> Result<PermissionDecision, String> {
    let mut view = PermissionView::new(description);
    let theme = screen.theme;
    let mut dirty = true;
    loop {
        if std::mem::take(&mut dirty) {
            if let Err(error) = screen.draw(|frame| {
                draw_permission_panel(frame, frame.area(), &mut view, &theme);
            }) {
                return Err(error);
            }
        }
        dirty = match next_input(&mut screen.events).await {
            Ok(Event::Resize(..)) => true,
            Ok(Event::Key(key)) => match handle_permission_key(&mut view, key) {
                PermissionKey::Decide(decision) => return Ok(decision),
                PermissionKey::Cancel => return Ok(PermissionDecision::No),
                PermissionKey::Scrolled => true,
                PermissionKey::Ignored => false,
            },
            Ok(_) => false,
            Err(_) => return Ok(PermissionDecision::No),
        };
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
    Ignored,
    Pending,
    Complete,
    Cancel,
}

impl QuestionPrompt {
    /// Opens a prompt for `request`. A request without questions is answered
    /// with an error right away and `None` is returned.
    pub(crate) fn open(mut request: QuestionRequest) -> Option<Self> {
        if request.questions.is_empty() {
            let _ = request
                .response
                .send(Err("The question request contained no questions.".into()));
            return None;
        }
        for question in &mut request.questions {
            sanitize_in_place(&mut question.header);
            sanitize_in_place(&mut question.question);
            for option in &mut question.options {
                sanitize_in_place(&mut option.label);
                sanitize_in_place(&mut option.description);
            }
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

    // open rejects empty requests and only advances to existing questions.
    fn question(&self) -> &UserQuestion {
        &self.request.questions[self.index]
    }

    fn option_count(&self) -> usize {
        let question = self.question();
        question.options.len() + usize::from(question.allow_other)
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

    /// Returns whether pasting changed the free-form answer.
    pub(crate) fn paste(&mut self, text: &str) -> bool {
        self.editing_other && append_paste(&mut self.drafts[self.index].other, text)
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

    fn choose_option(&mut self, index: usize) -> QuestionKey {
        let question = &self.request.questions[self.index];
        let draft = &mut self.drafts[self.index];
        if let Some(option) = question.options.get(index) {
            if question.multi_select {
                if !draft.selected.remove(&option.id) {
                    draft.selected.insert(option.id.clone());
                }
            } else {
                if draft.selected.contains(&option.id) && draft.other.is_empty() {
                    return self.move_cursor(index);
                }
                draft.selected.clear();
                draft.selected.insert(option.id.clone());
                draft.other.clear();
            }
        } else if question.allow_other && index == question.options.len() {
            if !question.multi_select {
                draft.selected.clear();
            }
            self.editing_other = true;
        } else {
            return QuestionKey::Ignored;
        }
        self.cursor = index;
        QuestionKey::Pending
    }

    fn move_cursor(&mut self, index: usize) -> QuestionKey {
        if self.cursor == index {
            return QuestionKey::Ignored;
        }
        self.cursor = index;
        QuestionKey::Pending
    }
}

/// Reports pending only when the prompt needs a redraw.
pub(crate) fn handle_question_key(prompt: &mut QuestionPrompt, key: KeyEvent) -> QuestionKey {
    if !is_press(&key) {
        return QuestionKey::Ignored;
    }
    if is_ctrl(&key, 'c') {
        return QuestionKey::Cancel;
    }
    if prompt.editing_other {
        let draft = &mut prompt.drafts[prompt.index];
        match key.code {
            KeyCode::Esc => {
                prompt.editing_other = false;
                return QuestionKey::Pending;
            }
            KeyCode::Enter if !draft.other.trim().is_empty() => prompt.editing_other = false,
            KeyCode::Backspace if draft.other.pop().is_some() => return QuestionKey::Pending,
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                draft.other.push(character);
                return QuestionKey::Pending;
            }
            _ => return QuestionKey::Ignored,
        }
    } else {
        match key.code {
            KeyCode::Esc => return QuestionKey::Cancel,
            KeyCode::Up | KeyCode::Char('k') => {
                return prompt.move_cursor(prompt.cursor.saturating_sub(1))
            }
            KeyCode::Down | KeyCode::Char('j') => {
                return prompt
                    .move_cursor((prompt.cursor + 1).min(prompt.option_count().saturating_sub(1)))
            }
            KeyCode::Char(character @ '1'..='9') => {
                return prompt.choose_option(character as usize - '1' as usize)
            }
            KeyCode::Char(' ') => return prompt.choose_option(prompt.cursor),
            KeyCode::Enter => {
                let draft = &prompt.drafts[prompt.index];
                if draft.other.trim().is_empty() {
                    if prompt.cursor == prompt.question().options.len()
                        && prompt.question().allow_other
                    {
                        return prompt.choose_option(prompt.cursor);
                    }
                    if draft.selected.is_empty() {
                        return QuestionKey::Ignored;
                    }
                }
            }
            _ => return QuestionKey::Ignored,
        }
    }
    if prompt.index + 1 >= prompt.request.questions.len() {
        QuestionKey::Complete
    } else {
        prompt.index += 1;
        prompt.cursor = 0;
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
    let question = prompt.question();
    let draft = &prompt.drafts[prompt.index];
    let title = format!(
        " {} · {}/{} ",
        truncate_display(&question.header, 40),
        prompt.index + 1,
        prompt.request.questions.len()
    );
    let Some((inner, footer)) = panel(frame, area, title, theme.accent) else {
        return;
    };
    let width = usize::from(inner.width);
    let header: Vec<Line<'static>> = wrap_display(&question.question, width)
        .into_iter()
        .take(2)
        .map(|piece| Line::from(Span::styled(piece, theme.strong)))
        .collect();
    let body_height = inner.height;
    let header_height = (header.len() as u16).min(body_height);
    let list_height = usize::from(body_height.saturating_sub(header_height));
    frame.render_widget(
        Paragraph::new(header),
        Rect::new(inner.x, inner.y, inner.width, header_height),
    );

    let label_width = width.saturating_sub(8);
    // Only the active option can add a description row. Keep its label
    // visible even when the viewport is too short to show both lines.
    let description = question
        .options
        .get(prompt.cursor)
        .map(|option| option.description.as_str())
        .filter(|text| !text.is_empty() && !prompt.editing_other);
    let active_end = prompt.cursor + 1 + usize::from(description.is_some());
    let offset = active_end.saturating_sub(list_height).min(prompt.cursor);
    let mut visible = Vec::new();
    for index in offset..prompt.option_count() {
        if visible.len() >= list_height {
            break;
        }
        let active = prompt.cursor == index;
        let (label, selected) = if let Some(option) = question.options.get(index) {
            (
                truncate_display(&option.label, label_width),
                draft.selected.contains(&option.id),
            )
        } else {
            let other = sanitize_terminal_text(&draft.other);
            let filled = !other.trim().is_empty();
            let label = if prompt.editing_other {
                format!("Other: {other}▏")
            } else if filled {
                format!("Other: {other}")
            } else {
                "Other…".into()
            };
            let clipped = match truncate_display(&label, label_width) {
                Cow::Borrowed("") => Cow::Borrowed(""),
                Cow::Borrowed(_) => Cow::Owned(label),
                Cow::Owned(short) => Cow::Owned(short),
            };
            (clipped, filled)
        };
        visible.push(Line::from(vec![
            Span::styled(if active { "❯ " } else { "  " }, theme.accent),
            Span::styled(
                format!("{} {}. ", if selected { "◉" } else { "○" }, index + 1),
                if selected { theme.success } else { theme.muted },
            ),
            Span::styled(label, if active { theme.strong } else { theme.text }),
        ]));
        if active && visible.len() < list_height {
            if let Some(text) = description {
                visible.push(Line::from(Span::styled(
                    format!("      {}", truncate_display(text, width.saturating_sub(6))),
                    theme.muted,
                )));
            }
        }
    }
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
        footer,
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
        self.page = rows.max(1);
        self.selected = self.selected.min(len.saturating_sub(1));
        self.offset = super::scroll_offset(self.offset, self.selected, len, self.page);
    }

    /// Even an empty edit resets a selection further down the list.
    fn reset_after_edit(&mut self, changed: bool) -> ListKey {
        let moved = self.selected != 0;
        self.selected = 0;
        self.offset = 0;
        if changed {
            ListKey::Filter
        } else if moved {
            ListKey::Redraw
        } else {
            ListKey::Ignored
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ListKey {
    Ignored,
    Redraw,
    Filter,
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
    let previous = state.selected;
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
            let changed = state.query.pop().is_some();
            return state.reset_after_edit(changed);
        }
        KeyCode::Char('u') if ctrl => {
            let changed = !state.query.is_empty();
            state.query.clear();
            return state.reset_after_edit(changed);
        }
        KeyCode::Char(character) if !ctrl && !alt => {
            state.query.push(character);
            return state.reset_after_edit(true);
        }
        _ => return ListKey::Ignored,
    }
    if previous != state.selected {
        ListKey::Redraw
    } else {
        ListKey::Ignored
    }
}

/// Search line, visible rows and pinned hint shared by both pickers.
#[allow(clippy::too_many_arguments)]
fn draw_picker_frame<T>(
    frame: &mut Frame,
    theme: &Theme,
    state: &mut ListState,
    filtered: &[&T],
    total: usize,
    kind: &str,
    hint: &str,
    row: impl Fn(&T, bool, usize) -> Line<'static>,
) {
    let area = frame.area();
    let page = usize::from(area.height.saturating_sub(2)).max(1);
    state.clamp(filtered.len(), page);
    if area.width == 0 || area.height == 0 {
        return;
    }
    let rows: Vec<_> = filtered
        .iter()
        .enumerate()
        .skip(state.offset)
        .take(page)
        .map(|(index, item)| row(item, index == state.selected, usize::from(area.width)))
        .collect();
    let counter = range_counter(state, rows.len(), filtered.len(), total);
    let query = state.query.as_str();
    let mut search = vec![Span::styled(
        "⌕ ",
        theme.accent.add_modifier(Modifier::BOLD),
    )];
    if query.is_empty() {
        search.push(Span::styled(
            format!("type to search {kind}"),
            theme.muted.add_modifier(Modifier::ITALIC),
        ));
    } else {
        search.push(Span::styled(query, theme.strong));
    }
    search.push(Span::styled(format!("  {counter}"), theme.muted));
    frame.render_widget(
        Paragraph::new(Line::from(search)),
        Rect::new(area.x, area.y, area.width, 1),
    );
    let body = if rows.is_empty() {
        vec![Line::from(Span::styled(
            format!("  no {kind} match"),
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
            truncate_display(&sanitize_terminal_text(&model.display_name), width / 3).into_owned(),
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
    draw_picker_frame(
        frame,
        theme,
        state,
        filtered,
        total,
        "models",
        "  ↑↓ navigate · pgup/pgdn page · enter select · ctrl+r refresh · esc cancel",
        |item, selected, width| model_row(item, selected, current, width, theme),
    );
}

/// Fetches models with a spinner. Esc, ctrl+c, or a closed input stream
/// cancel (`Ok(None)`). The animation ticker only exists while loading.
async fn load_models(
    screen: &mut Screen,
    client: &RoninApiClient,
    refresh: bool,
) -> Result<Option<Vec<ModelSummary>>, String> {
    let fetch = async {
        if refresh {
            client.refresh_models().await
        } else {
            client.models().await
        }
    };
    tokio::pin!(fetch);
    let mut ticker = tokio::time::interval(Duration::from_millis(80));
    let label = if refresh {
        "Refreshing models…"
    } else {
        "Loading models…"
    };
    let theme = screen.theme;
    let mut dirty = true;
    loop {
        if std::mem::take(&mut dirty) {
            let status = Line::from(vec![
                spinner(screen.tick, &theme),
                Span::styled(label, theme.text),
                Span::styled("  esc cancel", theme.muted),
            ]);
            if let Err(error) = screen.draw(|frame| frame.render_widget(status, frame.area())) {
                return Err(error);
            }
        }
        dirty = tokio::select! {
            result = &mut fetch => return result.map(Some).map_err(|error| error.to_string()),
            _ = ticker.tick() => {
                screen.tick += 1;
                true
            }
            input = next_input(&mut screen.events) => match input {
                Ok(Event::Resize(..)) => true,
                Ok(Event::Key(key)) if key.code == KeyCode::Esc || is_ctrl(&key, 'c') => return Ok(None),
                Err(_) => return Ok(None),
                _ => false,
            },
        };
    }
}

enum Browse<T> {
    Selected(T),
    Cancelled,
    Refresh,
}

/// Keep the filtered slice across navigation and resizes. Build lowercase
/// search text only when the user starts searching, once per loaded list.
async fn browse_items<'a, T>(
    screen: &mut Screen,
    state: &mut ListState,
    items: &'a [T],
    can_refresh: bool,
    search_text: impl Fn(&T) -> String,
    draw: impl Fn(&mut Frame, &Theme, &mut ListState, &[&T]),
) -> Result<Browse<&'a T>, String> {
    let theme = screen.theme;
    let mut search = None;
    let mut filtered = Vec::with_capacity(items.len());
    let mut query_changed = true;
    let mut dirty = true;
    loop {
        if query_changed {
            filtered.clear();
            if state.query.trim().is_empty() {
                filtered.extend(items.iter());
            } else {
                let texts = search.get_or_insert_with(|| {
                    items
                        .iter()
                        .map(|item| search_text(item).to_lowercase())
                        .collect::<Vec<_>>()
                });
                let query = state.query.to_lowercase();
                let terms: Vec<_> = query.split_whitespace().collect();
                for (item, text) in items.iter().zip(texts.iter()) {
                    if terms.iter().all(|term| text.contains(*term)) {
                        filtered.push(item);
                    }
                }
            }
            query_changed = false;
        }
        if std::mem::take(&mut dirty) {
            if let Err(error) = screen.draw(|frame| draw(frame, &theme, state, &filtered)) {
                return Err(error);
            }
        }
        let action = match next_input(&mut screen.events).await {
            Ok(Event::Key(key)) => handle_list_key(state, key, filtered.len()),
            Ok(Event::Paste(text)) => {
                let changed = append_paste(&mut state.query, &text);
                state.reset_after_edit(changed)
            }
            Ok(Event::Resize(..)) => ListKey::Redraw,
            Ok(_) => ListKey::Ignored,
            Err(_) => return Ok(Browse::Cancelled),
        };
        dirty = match action {
            ListKey::Select => {
                if let Some(&item) = filtered.get(state.selected) {
                    return Ok(Browse::Selected(item));
                }
                false
            }
            ListKey::Cancel => return Ok(Browse::Cancelled),
            ListKey::Refresh if can_refresh => return Ok(Browse::Refresh),
            ListKey::Filter => {
                query_changed = true;
                true
            }
            ListKey::Redraw => true,
            ListKey::Refresh | ListKey::Ignored => false,
        };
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
    loop {
        let mut eligible = match load_models(screen, client, refresh).await {
            Ok(Some(models)) => models,
            Ok(None) => return Ok(None),
            Err(error) => return Err(error),
        };
        eligible.retain(|model| model.supports_tools);
        if eligible.is_empty() {
            return Err(
                "No tool-capable model is available. Run `ronin login` or `ronin providers setup codex|claude|opencode`."
                    .into(),
            );
        }
        if !refresh {
            if let Some(position) = eligible.iter().position(|model| model.model_id == current) {
                state.selected = position;
            }
        }
        match browse_items(
            screen,
            &mut state,
            &eligible,
            true,
            |model| {
                format!(
                    "{} {} {}",
                    model.model_id, model.display_name, model.category
                )
            },
            |frame, theme, state, filtered| {
                draw_model_picker(frame, theme, state, filtered, eligible.len(), current)
            },
        )
        .await
        {
            Ok(Browse::Selected(model)) => return Ok(Some(model.model_id.clone())),
            Ok(Browse::Cancelled) => return Ok(None),
            Ok(Browse::Refresh) => refresh = true,
            Err(error) => return Err(error),
        }
    }
}

fn session_row(
    session: &SessionSummary,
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
            truncate_display(&title, (width * 2 / 5).max(8)).into_owned(),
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

/// Searchable picker over `sessions`; returns the chosen session ID or
/// `Ok(None)` when cancelled (esc, ctrl+c, or end of input).
pub(crate) async fn session_picker(
    screen: &mut Screen,
    sessions: &[SessionSummary],
    current: Option<&str>,
) -> Result<Option<String>, String> {
    let mut state = ListState::default();
    if let Some(position) = sessions
        .iter()
        .position(|session| Some(session.id.as_str()) == current)
    {
        state.selected = position;
    }
    match browse_items(
        screen,
        &mut state,
        sessions,
        false,
        |session| {
            let title = match &session.title {
                Some(title) => title.as_str(),
                None => "",
            };
            format!("{title} {} {}", session.model, session.id)
        },
        |frame, theme, state, filtered| {
            draw_picker_frame(
                frame,
                theme,
                state,
                filtered,
                sessions.len(),
                "sessions",
                "  ↑↓ navigate · pgup/pgdn page · enter resume · esc cancel",
                |item, selected, width| session_row(item, selected, current, width, theme),
            )
        },
    )
    .await
    {
        Ok(Browse::Selected(session)) => Ok(Some(session.id.clone())),
        Ok(Browse::Cancelled | Browse::Refresh) => Ok(None),
        Err(error) => Err(error),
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
            supports_images: false,
            max_output_tokens: None,
            reasoning_efforts: vec![],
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
            PermissionKey::Scrolled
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
    fn permission_rows_are_reused_on_scroll_and_rewrapped_on_resize() {
        let theme = theme();
        let mut view = PermissionView::new(ToolPermissionDescription {
            summary: "abcdefgh".into(),
            preview: Some("+1234567".into()),
            persistence_key: "edit_file".into(),
            warning: None,
        });
        view.wrap_rows(4, &theme);
        assert_eq!(view.rows.len(), 4);
        // A fresh wrap would discard this marker even if the allocator reused the buffer.
        view.rows[0].style = theme.warning;
        assert_eq!(
            handle_permission_key(&mut view, key(KeyCode::Up)),
            PermissionKey::Ignored
        );
        assert_eq!(
            handle_permission_key(&mut view, key(KeyCode::Down)),
            PermissionKey::Scrolled
        );
        view.wrap_rows(4, &theme);
        assert_eq!(view.rows[0].style, theme.warning);
        view.wrap_rows(8, &theme);
        assert_eq!(view.rows.len(), 2);
    }

    #[test]
    fn unchanged_inputs_do_not_request_redraws() {
        let mut question = prompt(false, true);
        for code in [
            KeyCode::Up,
            KeyCode::Enter,
            KeyCode::Char('9'),
            KeyCode::F(1),
        ] {
            assert_eq!(
                handle_question_key(&mut question, key(code)),
                QuestionKey::Ignored
            );
        }
        assert_eq!(
            handle_question_key(&mut question, key(KeyCode::Char('1'))),
            QuestionKey::Pending
        );
        assert_eq!(
            handle_question_key(&mut question, key(KeyCode::Char('1'))),
            QuestionKey::Ignored
        );
        let mut list = ListState::default();
        for code in [
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::Backspace,
            KeyCode::F(1),
        ] {
            assert_eq!(handle_list_key(&mut list, key(code), 1), ListKey::Ignored);
        }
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
                supports_images: false,
                max_output_tokens: None,
                reasoning_efforts: vec![],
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
        let pending = authorizer.authorize(&ShellTool, &args, Some(&description), "call");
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
                .authorize(&ShellTool, &args, Some(&description), "call")
                .await
        );
        assert!(rx.try_recv().is_err());
    }
}

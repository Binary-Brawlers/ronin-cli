//! Transcript and live-area rendering for the inline TUI.
//!
//! Finished content (prompts, answers, tool cards, notes) is committed into
//! the terminal's own scrollback above a small inline viewport; the viewport
//! itself only ever shows "live" state such as the composer, a streaming tail,
//! the status line, or a modal.

use super::{
    guard::TerminalGuard,
    markdown::MarkdownStream,
    modals::{draw_permission_panel, draw_question_panel, PermissionView, QuestionPrompt},
    text::{display_width, sanitize_terminal_text, truncate_display, wrap_display},
    theme::{Theme, Tone},
};
use crate::{
    config::{PermissionMode, ThemeMode},
    run::RunEvent,
    storage::LocalSession,
};
use crossterm::event::EventStream;
use ratatui::{
    backend::CrosstermBackend,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    Frame, Terminal, TerminalOptions, Viewport,
};
use ronin_agent_core::{
    diff_file_changes, AgentLoopEvent, AgentMessage, AgentStopReason, FileChange, SourceCitation,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    time::Instant,
};
use unicode_segmentation::UnicodeSegmentation;

pub(crate) type Term = Terminal<CrosstermBackend<io::Stdout>>;

/// Height of the inline live area: room for a six-line composer, the slash
/// menu, and scrollable modals while staying an inline viewport.
pub(crate) const LIVE_ROWS: u16 = 14;
const SPINNER: [&str; 10] = ["⠋ ", "⠙ ", "⠹ ", "⠸ ", "⠼ ", "⠴ ", "⠦ ", "⠧ ", "⠇ ", "⠏ "];
const VERBS: [&str; 10] = [
    "Thinking",
    "Honing",
    "Forging",
    "Scheming",
    "Meditating",
    "Wandering",
    "Unsheathing",
    "Pondering",
    "Tracing",
    "Weighing",
];
/// Maximum diff lines shown inline under an edit tool card.
const INLINE_DIFF_LINES: usize = 10;

/// The terminal, its input stream, and the resolved theme for one TUI run.
///
/// Field order matters: `term` drops before `_guard`, so the terminal is torn
/// down before raw mode is disabled.
pub(crate) struct Screen {
    pub(crate) term: Term,
    pub(crate) events: EventStream,
    pub(crate) theme: Theme,
    pub(crate) tick: u64,
    /// First scrollback write failure, surfaced on the next draw.
    failure: Option<String>,
    guard: TerminalGuard,
}

impl Screen {
    /// Enters raw mode and creates the inline viewport.
    ///
    /// # Errors
    /// Fails when the terminal cannot enter raw mode or report its size; the
    /// terminal is restored before returning.
    pub(crate) fn open(mode: ThemeMode) -> Result<Self, String> {
        let guard = match TerminalGuard::enable() {
            Ok(guard) => guard,
            Err(error) => return Err(error),
        };
        let height = match crossterm::terminal::size() {
            Ok((_, height)) => height,
            Err(error) => return Err(format!("Could not read terminal size: {error}")),
        };
        let term = match Terminal::with_options(
            CrosstermBackend::new(io::stdout()),
            TerminalOptions {
                viewport: Viewport::Inline(LIVE_ROWS.min(height.saturating_sub(2).max(4))),
            },
        ) {
            Ok(term) => term,
            Err(error) => return Err(format!("Could not start the terminal UI: {error}")),
        };
        Ok(Self {
            term,
            events: EventStream::new(),
            theme: Theme::resolve(mode),
            tick: 0,
            failure: None,
            guard,
        })
    }

    /// Resume interactive input after a worker panic, or exit before reading again.
    pub(crate) fn resume_input(&mut self) {
        if let Err(error) = self.guard.reapply_if_restored() {
            self.failure = Some(error);
        }
    }

    /// Terminal width in cells, with a minimum of one for wrapping.
    pub(crate) fn width(&self) -> usize {
        match self.term.size() {
            Ok(size) => usize::from(size.width).max(1),
            Err(_) => 80,
        }
    }

    /// Redraws the live area, first surfacing any pending scrollback failure.
    pub(crate) fn draw(&mut self, render: impl FnOnce(&mut Frame)) -> Result<(), String> {
        if let Some(error) = self.failure.take() {
            return Err(error);
        }
        match self.term.draw(render) {
            Ok(_) => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }

    /// Returns the first scrollback write failure since the last check.
    pub(crate) fn take_failure(&mut self) -> Result<(), String> {
        match self.failure.take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Inserts finished lines into scrollback above the live area. Failures
    /// are remembered and reported by the next [`Screen::draw`].
    pub(crate) fn commit(&mut self, lines: Vec<Line<'_>>) {
        if lines.is_empty() || self.failure.is_some() {
            return;
        }
        let size = match self.term.size() {
            Ok(size) => size,
            Err(error) => {
                self.failure = Some(error.to_string());
                return;
            }
        };
        // Degenerate terminals (e.g. a PTY with no size) make insert_before loop forever.
        if size.width == 0 || size.height == 0 {
            return;
        }
        let _ = self.term.autoresize();
        for chunk in lines.chunks(100) {
            let inserted = self.term.insert_before(chunk.len() as u16, |buffer| {
                for (row, line) in chunk.iter().enumerate() {
                    buffer.set_line(0, row as u16, line, buffer.area.width);
                }
            });
            if let Err(error) = inserted {
                self.failure = Some(error.to_string());
                return;
            }
        }
    }

    /// Clears the live area and shows the cursor before the guard drops.
    pub(crate) fn close(&mut self) {
        let _ = self.term.clear();
        let _ = self.term.show_cursor();
    }
}

// ---------------------------------------------------------------------------
// Small shared helpers
// ---------------------------------------------------------------------------

pub(crate) fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

pub(crate) fn credits(micro: u64) -> String {
    format!("{:.4}", micro as f64 / 1_000_000.0)
}

/// Number of user turns in a conversation (system and tool messages excluded).
pub(crate) fn user_turns(messages: &[AgentMessage]) -> usize {
    messages
        .iter()
        .filter(|message| matches!(message, AgentMessage::User { .. }))
        .count()
}

/// Human label for the backend that serves `model_id`.
pub(crate) fn provider_label(model_id: &str) -> &'static str {
    if model_id.starts_with("codex/") {
        "Codex"
    } else if model_id.starts_with("claude/") {
        "Claude"
    } else if model_id.starts_with("opencode/") {
        "OpenCode"
    } else {
        "Ronin"
    }
}

pub(crate) fn format_duration(millis: u64) -> String {
    if millis < 1000 {
        format!("{millis}ms")
    } else {
        format!("{:.1}s", millis as f64 / 1000.0)
    }
}

/// Reads the current git branch straight from `.git/HEAD` (no subprocess),
/// following `.git` files used by worktrees and submodules. Detached heads
/// show a short commit hash.
pub(crate) fn git_branch(cwd: &Path) -> Option<String> {
    for directory in cwd.ancestors() {
        let dot_git = directory.join(".git");
        let git_dir: PathBuf = if dot_git.is_dir() {
            dot_git
        } else if dot_git.is_file() {
            let pointer = match std::fs::read_to_string(&dot_git) {
                Ok(pointer) => pointer,
                Err(_) => return None,
            };
            match pointer.trim().strip_prefix("gitdir:") {
                Some(path) => directory.join(path.trim()),
                None => return None,
            }
        } else {
            continue;
        };
        return match std::fs::read_to_string(git_dir.join("HEAD")) {
            Ok(head) => parse_git_head(&head),
            Err(_) => None,
        };
    }
    None
}

fn parse_git_head(head: &str) -> Option<String> {
    let head = head.trim();
    if let Some(reference) = head.strip_prefix("ref:") {
        let reference = reference.trim();
        let branch = match reference.strip_prefix("refs/heads/") {
            Some(branch) => branch,
            None => reference,
        };
        return Some(sanitize_terminal_text(branch).into_owned());
    }
    if head.len() >= 7 && head.chars().all(|c| c.is_ascii_hexdigit()) {
        return Some(head.chars().take(7).collect());
    }
    None
}

/// Style for one unified-diff line.
pub(crate) fn diff_line_style(line: &str, theme: &Theme) -> Style {
    if line.starts_with("+++") || line.starts_with("---") {
        theme.accent.add_modifier(Modifier::BOLD)
    } else if line.starts_with('+') {
        theme.success
    } else if line.starts_with('-') {
        theme.error
    } else if line.starts_with("@@") {
        theme.special
    } else {
        theme.text
    }
}

/// Eight-cell context usage meter, e.g. `▰▰▱▱▱▱▱▱ 25%`.
fn context_meter(percent: f64, theme: &Theme) -> Vec<Span<'static>> {
    let ratio = percent.clamp(0.0, 1.0);
    let filled = (ratio * 8.0).round() as usize;
    let style = if ratio < 0.6 {
        theme.success
    } else if ratio < 0.85 {
        theme.warning
    } else {
        theme.error
    };
    vec![
        Span::styled("▰".repeat(filled), style),
        Span::styled("▱".repeat(8 - filled.min(8)), theme.muted),
        Span::styled(format!(" {:.0}%", ratio * 100.0), theme.muted),
    ]
}

// ---------------------------------------------------------------------------
// Scrollback notes, banner, help
// ---------------------------------------------------------------------------

pub(crate) fn note(screen: &mut Screen, text: &str, tone: Tone) {
    note_with(screen, "◆ ", text, tone);
}

pub(crate) fn note_with(screen: &mut Screen, bullet: &str, text: &str, tone: Tone) {
    let style = screen.theme.tone(tone);
    commit_prefixed(screen, &format!("  {bullet}"), text, style, style);
}

pub(crate) fn commit_user_prompt(screen: &mut Screen, prompt: &str) {
    let theme = screen.theme;
    commit_prefixed(
        screen,
        "❯ ",
        prompt,
        theme.success.add_modifier(Modifier::BOLD),
        theme.strong,
    );
}

/// Use one hanging indent for prompts and transcript notes.
fn commit_prefixed(screen: &mut Screen, prefix: &str, text: &str, marker: Style, body: Style) {
    let indent = " ".repeat(display_width(prefix));
    let width = screen.width().saturating_sub(indent.len());
    let mut lines = vec![Line::default()];
    for piece in wrap_display(&sanitize_terminal_text(text), width) {
        let head = if lines.len() == 1 { prefix } else { &indent };
        lines.push(Line::from(vec![
            Span::styled(head, marker),
            Span::styled(piece, body),
        ]));
    }
    screen.commit(lines);
}

/// What the startup banner describes.
pub(crate) struct BannerInfo<'a> {
    pub(crate) model: &'a str,
    pub(crate) cwd: &'a Path,
    pub(crate) branch: Option<&'a str>,
    pub(crate) session: Option<&'a LocalSession>,
    pub(crate) mode: PermissionMode,
    pub(crate) dangerous: bool,
}

pub(crate) fn banner(screen: &mut Screen, info: &BannerInfo<'_>) {
    let theme = screen.theme;
    let width = screen.width();
    let value_width = width.saturating_sub(14);
    let label = |text: &str| Span::styled(format!("  {text:<11}"), theme.muted);
    let model = sanitize_terminal_text(info.model);
    let cwd = info.cwd.to_string_lossy();
    let workspace_path = sanitize_terminal_text(&cwd);
    let mut lines = vec![
        Line::default(),
        Line::from(vec![
            Span::styled("◆ ", theme.accent.add_modifier(Modifier::BOLD)),
            Span::styled("Ronin", theme.special.add_modifier(Modifier::BOLD)),
            Span::styled(format!("  v{}", env!("CARGO_PKG_VERSION")), theme.muted),
        ]),
        Line::from(vec![
            label("model"),
            Span::styled(
                truncate_display(&model, value_width.saturating_sub(12)),
                theme.text,
            ),
            Span::styled(format!("  [{}]", provider_label(info.model)), theme.info),
        ]),
    ];
    let mut workspace = vec![
        label("workspace"),
        Span::styled(
            truncate_display(&workspace_path, value_width.saturating_sub(20)),
            theme.text,
        ),
    ];
    if let Some(branch) = info.branch {
        workspace.push(Span::styled(
            format!("  ⎇ {}", truncate_display(branch, 24)),
            theme.special,
        ));
    }
    lines.push(Line::from(workspace));
    if let Some(session) = info.session {
        let turns = user_turns(&session.messages);
        lines.push(Line::from(vec![
            label("session"),
            Span::styled(
                format!(
                    "resumed {} · {turns} turn{} · {} credits",
                    short_id(&session.id),
                    if turns == 1 { "" } else { "s" },
                    credits(session.cost_micro)
                ),
                theme.text,
            ),
        ]));
    }
    let suffix = if info.dangerous && info.mode == PermissionMode::Yolo {
        " (--dangerously-skip-permissions)"
    } else {
        ""
    };
    lines.push(Line::from(vec![
        label("mode"),
        Span::styled(
            format!("{}{suffix}", info.mode.label()),
            theme.mode(info.mode).add_modifier(Modifier::BOLD),
        ),
    ]));
    lines.push(Line::from(Span::styled(
        "  / for commands · alt+enter newline · shift+tab mode · esc interrupts · ctrl+c quits",
        theme.muted,
    )));
    screen.commit(lines);
}

pub(crate) fn commit_help(screen: &mut Screen) {
    let theme = screen.theme;
    let rows: [(&str, &str); 18] = [
        ("/help", "Show this help"),
        ("/model [id]", "Pick a model (searchable) or switch by id"),
        ("/models", "Browse every available model"),
        ("/sessions", "Switch to another session in this workspace"),
        ("/cost", "Show credits spent in this session"),
        (
            "/clear",
            "Clear the conversation (keeps project instructions)",
        ),
        ("/mcp", "List MCP servers"),
        ("/skills", "List skills to run with /<skill>"),
        ("/agents", "List available agents"),
        ("/effort", "Choose a reasoning effort level"),
        ("/compact", "Summarize the context to free space"),
        ("/diff", "Show file changes from the latest turn"),
        ("/undo", "Undo file changes from the latest turn"),
        (
            "/web on|off",
            "Enable or disable model-controlled web search",
        ),
        ("/init [--force]", "Generate RONIN.md for this workspace"),
        ("/exit", "Quit (ctrl+c on an empty prompt also works)"),
        ("shift+tab", "Cycle Manual, Accept edits, Plan, and Auto"),
        ("alt+enter", "Insert a newline (also shift+enter, ctrl+j)"),
    ];
    let mut lines = vec![Line::default()];
    for (command, help) in rows {
        lines.push(Line::from(vec![
            Span::styled(format!("  {command:<17}"), theme.accent),
            Span::styled(help, theme.text),
        ]));
    }
    screen.commit(lines);
}

/// Commits a full unified diff (used by `/diff`), wrapped to the terminal.
pub(crate) fn commit_change_diff(screen: &mut Screen, diff: &str) {
    const MAX_DIFF_LINES: usize = 500;
    let theme = screen.theme;
    let width = screen.width();
    let clean = sanitize_terminal_text(diff);
    let total = clean.lines().count();
    let mut lines = vec![Line::default()];
    for line in clean.lines().take(MAX_DIFF_LINES) {
        let style = diff_line_style(line, &theme);
        for piece in wrap_display(line, width) {
            lines.push(Line::from(Span::styled(piece, style)));
        }
    }
    if total > MAX_DIFF_LINES {
        lines.push(Line::from(Span::styled(
            format!("… {} more diff line(s) omitted.", total - MAX_DIFF_LINES),
            theme.muted,
        )));
    }
    screen.commit(lines);
}

/// Semantic label for a tool name, covering Ronin's built-in tools and the
/// differently named tools reported by native harnesses.
pub(crate) fn tool_label(name: &str) -> String {
    if name == "run_agents" {
        return "Delegate".into();
    }
    if name.starts_with("mcp__") {
        return format!("MCP {}", sanitize_terminal_text(name));
    }
    let lower = name.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| lower.contains(needle));
    let label = if name == "update_plan" {
        "Plan"
    } else if has(&["ask", "question"]) {
        "Ask"
    } else if has(&["grep", "glob", "search", "list", "find"]) {
        "Search"
    } else if has(&["read", "view", "cat"]) {
        "Read"
    } else if has(&["write", "edit", "patch", "replace", "create"]) {
        "Edit"
    } else if has(&["bash", "shell", "exec", "command", "terminal"]) {
        "Shell"
    } else if has(&["web", "fetch", "url"]) {
        "Web"
    } else {
        return sanitize_terminal_text(name).into_owned();
    };
    label.to_string()
}

fn tool_style(label: &str, theme: &Theme) -> Style {
    match label {
        "Edit" => theme.warning,
        "Shell" => theme.special,
        "Ask" => theme.accent,
        _ => theme.info,
    }
}

fn tool_args_summary(args: &str) -> String {
    let summary = match serde_json::from_str::<Value>(args) {
        Ok(value) => {
            let direct = ["command", "file_path", "path", "pattern", "query", "url"]
                .iter()
                .find_map(|key| value.get(key).and_then(Value::as_str));
            let question = value
                .get("questions")
                .and_then(|questions| questions.get(0))
                .and_then(|question| question.get("question"))
                .and_then(Value::as_str);
            match direct.or(question) {
                Some(text) => text.to_string(),
                None => args.to_string(),
            }
        }
        Err(_) => args.to_string(),
    };
    sanitize_terminal_text(&summary)
        .replace('\n', " ")
        .trim()
        .to_string()
}

fn commit_tool_start(screen: &mut Screen, name: &str, args: &str) -> String {
    let theme = screen.theme;
    let label = tool_label(name);
    let style = tool_style(&label, &theme);
    let room = screen.width().saturating_sub(display_width(&label) + 6);
    let mut plan = Vec::new();
    if name == "update_plan" {
        if let Ok(value) = serde_json::from_str::<Value>(args) {
            if let Some(entries) = value["entries"].as_array() {
                for entry in entries {
                    let Some(content) = entry["content"].as_str() else {
                        continue;
                    };
                    let mark = match entry["status"].as_str() {
                        Some("completed") => "✓",
                        Some("in_progress") => "▶",
                        _ => "○",
                    };
                    let text = sanitize_terminal_text(content).replace('\n', " ");
                    plan.push(Line::from(Span::styled(
                        format!(
                            "  {mark} {}",
                            truncate_display(&text, screen.width().saturating_sub(4))
                        ),
                        theme.text,
                    )));
                }
            }
        }
    }
    let summary = if name == "update_plan" {
        String::new()
    } else {
        tool_args_summary(args)
    };
    let mut lines = vec![
        Line::default(),
        Line::from(vec![
            Span::styled("● ", style),
            Span::styled(label.as_str(), style.add_modifier(Modifier::BOLD)),
            Span::raw("  "),
            Span::styled(truncate_display(&summary, room), theme.text),
        ]),
    ];
    lines.extend(plan);
    screen.commit(lines);
    format!("Running {label}")
}

/// Inline diff summary shown under an edit tool card.
pub(crate) struct DiffPreview {
    pub(crate) added: usize,
    pub(crate) removed: usize,
    pub(crate) lines: Vec<Line<'static>>,
}

pub(crate) fn diff_preview(
    diff: &str,
    max_lines: usize,
    width: usize,
    theme: &Theme,
) -> DiffPreview {
    let mut preview = DiffPreview {
        added: 0,
        removed: 0,
        lines: Vec::new(),
    };
    for line in sanitize_terminal_text(diff).lines() {
        // File headers are redundant with the tool card's path.
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        if line.starts_with('+') {
            preview.added += 1;
        } else if line.starts_with('-') {
            preview.removed += 1;
        }
        if preview.lines.len() < max_lines {
            preview.lines.push(Line::from(Span::styled(
                truncate_display(line, width).into_owned(),
                diff_line_style(line, theme),
            )));
        }
    }
    preview
}

fn commit_tool_end(
    screen: &mut Screen,
    result: &str,
    is_error: bool,
    elapsed_ms: u64,
    file_changes: &[FileChange],
) {
    let theme = screen.theme;
    let width = screen.width();
    let duration = format_duration(elapsed_ms);
    let mut lines = Vec::new();
    if !is_error && !file_changes.is_empty() {
        let preview = diff_preview(
            &diff_file_changes(file_changes),
            INLINE_DIFF_LINES,
            width.saturating_sub(5),
            &theme,
        );
        lines.push(Line::from(vec![
            Span::styled("  ⎿  ", theme.muted),
            Span::styled(format!("+{}", preview.added), theme.success),
            Span::styled(" / ", theme.muted),
            Span::styled(format!("-{}", preview.removed), theme.error),
            Span::styled(
                format!(
                    " · {} file{} · {duration}",
                    file_changes.len(),
                    if file_changes.len() == 1 { "" } else { "s" }
                ),
                theme.muted,
            ),
        ]));
        for line in preview.lines {
            let mut spans = vec![Span::raw("     ")];
            spans.extend(line.spans);
            lines.push(Line::from(spans));
        }
        lines.push(Line::from(Span::styled(
            "     use /diff for full diff",
            theme.muted.add_modifier(Modifier::ITALIC),
        )));
        screen.commit(lines);
        return;
    }
    let output = sanitize_terminal_text(result);
    let mut all = output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .peekable();
    let style = if is_error { theme.error } else { theme.muted };
    let room = width.saturating_sub(18);
    if all.peek().is_none() {
        let mut spans = vec![Span::styled("  ⎿  ", theme.muted)];
        if is_error {
            spans.push(Span::styled(
                "✗ failed",
                theme.error.add_modifier(Modifier::BOLD),
            ));
        } else {
            spans.push(Span::styled("done", theme.muted));
        }
        spans.push(Span::styled(format!(" · {duration}"), theme.muted));
        lines.push(Line::from(spans));
    }
    for (index, text) in all.by_ref().take(3).enumerate() {
        let head = if index == 0 { "  ⎿  " } else { "     " };
        let mut spans = vec![Span::styled(head, theme.muted)];
        if index == 0 && is_error {
            spans.push(Span::styled("✗ ", theme.error.add_modifier(Modifier::BOLD)));
        }
        spans.push(Span::styled(truncate_display(text.trim_end(), room), style));
        if index == 0 {
            spans.push(Span::styled(format!(" · {duration}"), theme.muted));
        }
        lines.push(Line::from(spans));
    }
    let remaining = all.count();
    if remaining > 0 {
        lines.push(Line::from(Span::styled(
            format!("     … +{remaining} lines"),
            theme.muted.add_modifier(Modifier::ITALIC),
        )));
    }
    screen.commit(lines);
}

fn commit_source(screen: &mut Screen, source: &SourceCitation) {
    let theme = screen.theme;
    let width = screen.width().saturating_sub(8);
    let url = sanitize_terminal_text(&source.url);
    let title = sanitize_terminal_text(&source.title);
    let label = if title.trim().is_empty() {
        &url
    } else {
        &title
    };
    let label = truncate_display(label, width / 2);
    let url_room = width.saturating_sub(display_width(&label));
    screen.commit(vec![Line::from(vec![
        Span::styled("  ↗ ", theme.info),
        Span::styled(label, theme.info),
        Span::styled(
            format!("  {}", truncate_display(&url, url_room)),
            theme.muted,
        ),
    ])]);
}

// ---------------------------------------------------------------------------
// Turn state and streaming answer
// ---------------------------------------------------------------------------

/// Live state of one agent turn.
pub(crate) struct TurnView {
    pub(crate) started: Instant,
    pending: Tail,
    pub(crate) segment_open: bool,
    reasoning: Tail,
    pub(crate) round: u32,
    pub(crate) total_micro: u64,
    pub(crate) context_percent: Option<f64>,
    pub(crate) running_tool: Option<String>,
    pub(crate) stopping: bool,
    pub(crate) checkpoint_session_id: Option<String>,
    /// Model currently compacting the context, if any.
    pub(crate) compacting: Option<String>,
    markdown: MarkdownStream,
    tool_started: HashMap<String, Instant>,
}

impl TurnView {
    pub(crate) fn new() -> Self {
        Self {
            started: Instant::now(),
            pending: Tail::default(),
            segment_open: false,
            reasoning: Tail::default(),
            round: 1,
            total_micro: 0,
            context_percent: None,
            running_tool: None,
            stopping: false,
            checkpoint_session_id: None,
            compacting: None,
            markdown: MarkdownStream::new(),
            tool_started: HashMap::new(),
        }
    }
}

fn commit_answer_line(screen: &mut Screen, view: &mut TurnView, text: &str) {
    if !view.segment_open && text.trim().is_empty() {
        return;
    }
    let theme = screen.theme;
    let mut lines = view
        .markdown
        .push_line(text, screen.width().saturating_sub(2), &theme);
    for (index, line) in lines.iter_mut().enumerate() {
        let head = if !view.segment_open && index == 0 {
            Span::styled("● ", theme.strong)
        } else {
            Span::raw("  ")
        };
        line.spans.insert(0, head);
    }
    if !view.segment_open {
        lines.insert(0, Line::default());
    }
    view.segment_open = true;
    screen.commit(lines);
}

/// Flushes the answer and closes any open code block before other output.
pub(crate) fn close_segment(screen: &mut Screen, view: &mut TurnView) {
    if !view.pending.text.is_empty() {
        let pending = std::mem::take(&mut view.pending);
        commit_answer_line(screen, view, &pending.text);
    }
    let mut closing = view.markdown.finish(&screen.theme);
    for line in &mut closing {
        line.spans.insert(0, Span::raw("  "));
    }
    screen.commit(closing);
    view.segment_open = false;
}

pub(crate) fn handle_run_event(screen: &mut Screen, view: &mut TurnView, event: RunEvent) {
    match event {
        RunEvent::Started { .. } => {}
        RunEvent::Subagent { event, .. } => {
            if matches!(
                event,
                AgentLoopEvent::ToolStart(..) | AgentLoopEvent::ToolEnd(..)
            ) {
                // The parent's run_agents call is still the running tool.
                let parent_tool = view.running_tool.clone();
                handle_agent_event(screen, view, event);
                view.running_tool = parent_tool;
            }
        }
        RunEvent::Agent(event) => handle_agent_event(screen, view, event),
        RunEvent::Warning(warning) => {
            close_segment(screen, view);
            note_with(screen, "⚠ ", &warning.message, Tone::Warning);
        }
        RunEvent::CompactionStarted { model } => {
            close_segment(screen, view);
            note_with(
                screen,
                "↻ ",
                &format!("Compacting context with {model}…"),
                Tone::Muted,
            );
            view.compacting = Some(model);
        }
        RunEvent::CompactionCompleted {
            cost_micro,
            succeeded,
            ..
        } => {
            view.compacting = None;
            if !succeeded {
                return;
            }
            note_with(
                screen,
                "↻ ",
                &format!("Context compacted · {} credits", credits(cost_micro)),
                Tone::Muted,
            );
        }
        RunEvent::Checkpoint { session_id, .. } => view.checkpoint_session_id = Some(session_id),
    }
}

fn handle_agent_event(screen: &mut Screen, view: &mut TurnView, event: AgentLoopEvent) {
    match event {
        AgentLoopEvent::Delta(text) => {
            // Only the incoming chunk can contain newlines.
            let mut rest = text.as_str();
            while let Some((part, next)) = rest.split_once('\n') {
                if view.pending.text.is_empty() {
                    commit_answer_line(screen, view, part);
                } else {
                    let mut line = std::mem::take(&mut view.pending);
                    line.text.push_str(part);
                    commit_answer_line(screen, view, &line.text);
                }
                rest = next;
            }
            view.pending.append(rest);
        }
        AgentLoopEvent::Reasoning(text) => {
            view.reasoning.append(&text);
            let reasoning = &mut view.reasoning.text;
            let mut cut = reasoning.len().saturating_sub(2000);
            while !reasoning.is_char_boundary(cut) {
                cut += 1;
            }
            if cut != 0 {
                reasoning.drain(..cut);
                view.reasoning.has_content = !reasoning.trim().is_empty();
            }
        }
        AgentLoopEvent::RoundStart(round) => view.round = round + 1,
        AgentLoopEvent::GenerationStart(_, _) => view.reasoning = Tail::default(),
        AgentLoopEvent::ToolStart(name, args, call_id) => {
            close_segment(screen, view);
            view.running_tool = Some(commit_tool_start(screen, &name, &args));
            view.tool_started.insert(call_id, Instant::now());
        }
        AgentLoopEvent::ToolRequested { .. } => {}
        AgentLoopEvent::ToolRejected {
            call_id, reason, ..
        } => {
            // Cancellation can arrive just after the card was opened.
            if view.tool_started.remove(&call_id).is_some() {
                view.running_tool = None;
                commit_tool_end(screen, &reason, true, 0, &[]);
            }
        }
        AgentLoopEvent::ToolEnd(_, result, is_error, call_id, reported_ms, metadata, _) => {
            view.running_tool = None;
            let elapsed_ms = match view.tool_started.remove(&call_id) {
                Some(started) => match u64::try_from(started.elapsed().as_millis()) {
                    Ok(millis) => millis,
                    Err(_) => u64::MAX,
                },
                None => reported_ms,
            };
            commit_tool_end(
                screen,
                &result,
                is_error,
                elapsed_ms,
                &metadata.file_changes,
            );
        }
        AgentLoopEvent::Citation(source) => commit_source(screen, &source),
        AgentLoopEvent::RoundCost(_, total) => view.total_micro = total,
        AgentLoopEvent::RoundUsage(_, percent) => view.context_percent = percent,
    }
}

fn context_suffix(percent: Option<f64>) -> String {
    match percent {
        Some(value) => format!(" · {:.0}% context", value * 100.0),
        None => String::new(),
    }
}

pub(crate) fn commit_turn_stats(screen: &mut Screen, view: &TurnView, session: &LocalSession) {
    let theme = screen.theme;
    let stop = match session.stop_reason.as_ref() {
        Some(AgentStopReason::Complete) | None => "complete",
        Some(AgentStopReason::MaxRounds) => "max rounds reached",
        Some(AgentStopReason::BudgetExhausted) => "credit budget exhausted",
        Some(AgentStopReason::ContextLimit) => "context limit reached",
        Some(AgentStopReason::Aborted) => "aborted",
        Some(AgentStopReason::Stopped) => "interrupted",
    };
    let ok = matches!(session.stop_reason, Some(AgentStopReason::Complete) | None);
    let context = context_suffix(view.context_percent.or(session.context_percent));
    let line = Line::from(vec![
        Span::styled(
            format!("  {} ", if ok { "✔" } else { "◼" }),
            if ok { theme.success } else { theme.warning },
        ),
        Span::styled(
            format!(
                "{stop} · {} round{} · {} credits · {}s{context}",
                view.round,
                if view.round == 1 { "" } else { "s" },
                credits(view.total_micro),
                view.started.elapsed().as_secs(),
            ),
            theme.muted,
        ),
    ]);
    screen.commit(vec![Line::default(), line]);
}

pub(crate) fn commit_turn_summary(
    screen: &mut Screen,
    affected_paths: &[String],
    commands: &[String],
) {
    if affected_paths.is_empty() && commands.is_empty() {
        return;
    }
    let mut parts = Vec::new();
    if !affected_paths.is_empty() {
        parts.push(format!(
            "{} file edit{}: {}",
            affected_paths.len(),
            if affected_paths.len() == 1 { "" } else { "s" },
            affected_paths.join(", ")
        ));
    }
    if !commands.is_empty() {
        parts.push(format!(
            "{} command{} executed",
            commands.len(),
            if commands.len() == 1 { "" } else { "s" }
        ));
    }
    note(screen, &parts.join(" · "), Tone::Muted);
}

// ---------------------------------------------------------------------------
// Live area
// ---------------------------------------------------------------------------

/// The composer reuses this line until the next command or turn.
pub(crate) fn status_line<'a>(
    model: &'a str,
    branch: Option<&str>,
    session: Option<&LocalSession>,
    theme: &Theme,
) -> Line<'a> {
    let muted = |text| Span::styled(text, theme.muted);
    let mut spans = vec![
        Span::styled("◆ ", theme.accent),
        Span::styled(sanitize_terminal_text(model), theme.text),
        muted(format!(" ({})", provider_label(model))),
    ];
    if let Some(branch) = branch {
        spans.push(muted(format!(" · ⎇ {branch}")));
    }
    if let Some(session) = session {
        spans.push(muted(format!(
            " · session {} · {} cr",
            short_id(&session.id),
            credits(session.cost_micro)
        )));
        if let Some(percent) = session.context_percent {
            spans.push(Span::styled(" · ", theme.muted));
            spans.extend(context_meter(percent, theme));
        }
    } else {
        spans.push(Span::styled(" · new session", theme.muted));
    }
    Line::from(spans)
}

pub(crate) fn mode_pill(mode: PermissionMode, theme: &Theme) -> Span<'static> {
    Span::styled(
        format!(" {} ", mode.label()),
        theme
            .mode(mode)
            .add_modifier(Modifier::BOLD | Modifier::REVERSED),
    )
}

/// The model loader and running turn use the same animation.
pub(super) fn spinner(tick: u64, theme: &Theme) -> Span<'static> {
    let spin = SPINNER[tick as usize % SPINNER.len()];
    Span::styled(spin, theme.accent.add_modifier(Modifier::BOLD))
}

fn running_status<'a>(theme: &Theme, tick: u64, view: &'a TurnView) -> Line<'a> {
    let (prefix, verb) = if view.stopping {
        ("", "Stopping")
    } else if view.compacting.is_some() {
        ("", "Compacting context")
    } else if let Some(tool) = &view.running_tool {
        ("Running ", tool.as_str())
    } else {
        ("", VERBS[((tick / 28) as usize) % VERBS.len()])
    };
    let mut spans = Vec::with_capacity(prefix.len() + verb.len() + 3);
    spans.push(spinner(tick, theme));
    let wave = [theme.text, theme.strong, theme.text, theme.muted];
    let graphemes = prefix.graphemes(true).chain(verb.graphemes(true));
    for (index, grapheme) in graphemes.chain(["…"]).enumerate() {
        let phase = (tick as usize / 2).wrapping_sub(index) % wave.len();
        spans.push(Span::styled(
            grapheme,
            wave[phase].add_modifier(Modifier::BOLD),
        ));
    }
    let context = context_suffix(view.context_percent);
    spans.push(Span::styled(
        format!(
            " ({}s · round {} · {} credits{context} · esc to interrupt)",
            view.started.elapsed().as_secs(),
            view.round,
            credits(view.total_micro),
        ),
        theme.muted,
    ));
    Line::from(spans)
}

/// Retain the raw answer for Markdown, but wrap only a viewport of live text.
#[derive(Default)]
struct Tail {
    text: String,
    size: Option<(usize, usize)>,
    rows: Vec<Line<'static>>,
    has_escapes: bool,
    has_content: bool,
}

impl Tail {
    fn append(&mut self, chunk: &str) {
        if !chunk.is_empty() {
            self.has_content |= !chunk.trim().is_empty();
            self.has_escapes |= chunk.contains([
                '\x1b', '\u{90}', '\u{98}', '\u{9b}', '\u{9d}', '\u{9e}', '\u{9f}',
            ]);
            self.text.push_str(chunk);
            self.size = None;
        }
    }

    fn lines(&mut self, width: usize, max: usize, style: Style) -> &[Line<'static>] {
        if self.size == Some((width, max)) {
            return &self.rows;
        }
        self.size = Some((width, max));
        self.rows.clear();
        // An OSC or DCS can span the cut. Strip it before slicing.
        let clean;
        let text = if self.has_escapes {
            clean = sanitize_terminal_text(&self.text);
            clean.as_ref()
        } else {
            &self.text
        };
        let room = width.max(1);
        // Bound the reverse newline search too. Leave room for multibyte
        // characters and word breaks, aligning long ASCII runs to whole rows.
        let budget = room * (max + 2) * 4;
        let start = text.len().saturating_sub(budget) / room * room;
        let mut suffix = text;
        if start > 0 {
            if let Some((i, _)) = text.grapheme_indices(true).rev().find(|(i, _)| *i <= start) {
                suffix = &text[i..];
            }
        }
        for line in suffix.lines().rev().take(max) {
            let wrapped = wrap_display(&sanitize_terminal_text(line), room);
            for piece in wrapped.into_iter().rev().take(max - self.rows.len()) {
                self.rows.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(piece, style),
                ]));
            }
            if self.rows.len() == max {
                break;
            }
        }
        self.rows.reverse();
        &self.rows
    }
}

/// Draws the live area while a turn runs: a modal when one is open,
/// otherwise the streaming tail and the animated status line.
pub(crate) fn draw_running(
    frame: &mut Frame,
    theme: &Theme,
    tick: u64,
    view: &mut TurnView,
    permission: Option<&mut PermissionView>,
    question: Option<&QuestionPrompt>,
) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    let panel = Rect::new(area.x, area.y, area.width, area.height - 1);
    let footer = Rect::new(area.x, panel.bottom(), area.width, 1);
    let waiting =
        |text: &'static str| Span::styled(text, theme.muted.add_modifier(Modifier::ITALIC));
    if let Some(prompt) = question {
        draw_question_panel(frame, panel, prompt, theme);
        frame.render_widget(waiting("  awaiting your answer…"), footer);
        return;
    }
    if let Some(permission) = permission {
        if panel.height < 4 {
            draw_permission_panel(frame, area, permission, theme);
        } else {
            draw_permission_panel(frame, panel, permission, theme);
            frame.render_widget(waiting("  awaiting your approval…"), footer);
        }
        return;
    }
    let width = usize::from(area.width.saturating_sub(2));
    let max = usize::from(area.height.saturating_sub(2));
    let tail = if view.pending.has_content {
        view.pending.lines(width, max, theme.text)
    } else if view.reasoning.has_content {
        view.reasoning
            .lines(width, max, theme.muted.add_modifier(Modifier::ITALIC))
    } else {
        &[]
    };
    // The cache holds at most area.height - 2 rows.
    let tail_height = tail.len() as u16;
    for (row, line) in tail.iter().enumerate() {
        frame.render_widget(line, Rect::new(area.x, area.y + row as u16, area.width, 1));
    }
    frame.render_widget(
        running_status(theme, tick, view),
        Rect::new(area.x, area.y + tail_height, area.width, 1),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_reuses_rows_and_handles_long_lines_resize_and_escape_sequences() {
        let mut tail = Tail::default();
        let style = Style::default();
        tail.append(&"abcd".repeat(5000));
        tail.append("z");
        assert_eq!(tail.lines(4, 2, style)[1].to_string(), "  z");
        tail.rows[0] = Line::raw("cached");
        assert_eq!(tail.lines(4, 2, style)[0].to_string(), "cached");
        assert_eq!(tail.lines(4, 1, style)[0].to_string(), "  z");
        tail.append("x");
        assert_eq!(tail.lines(4, 1, style)[0].to_string(), "  zx");
        assert_eq!(tail.lines(2, 2, style)[0].to_string(), "  cd");
        tail.append("\n日\x1b]0;");
        tail.append(&"hidden".repeat(500));
        tail.append("\x07本");
        assert_eq!(tail.lines(4, 1, style)[0].to_string(), "  日本");
    }

    #[test]
    fn reads_branch_names_and_detached_heads() {
        assert_eq!(
            parse_git_head("ref: refs/heads/main\n").as_deref(),
            Some("main")
        );
        assert_eq!(
            parse_git_head("ref: refs/heads/feat/tui").as_deref(),
            Some("feat/tui")
        );
        assert_eq!(
            parse_git_head("c13bc0d5a1b2c3d4e5f6\n").as_deref(),
            Some("c13bc0d")
        );
        assert_eq!(parse_git_head("garbage"), None);
    }

    #[test]
    fn git_branch_walks_up_from_nested_directories() {
        let root = match tempfile::tempdir() {
            Ok(root) => root,
            Err(error) => panic!("tempdir: {error}"),
        };
        let nested = root.path().join("a/b");
        assert!(std::fs::create_dir_all(&nested).is_ok());
        assert!(std::fs::create_dir_all(root.path().join(".git")).is_ok());
        assert!(std::fs::write(root.path().join(".git/HEAD"), "ref: refs/heads/dev\n").is_ok());
        assert_eq!(git_branch(&nested).as_deref(), Some("dev"));
    }

    #[test]
    fn counts_only_user_turns() {
        let messages = vec![
            AgentMessage::system("rules"),
            AgentMessage::user("one"),
            AgentMessage::Assistant {
                content: "reply".into(),
                tool_calls: None,
                reasoning: None,
            },
            AgentMessage::user("two"),
        ];
        assert_eq!(user_turns(&messages), 2);
    }

    #[test]
    fn labels_tools_and_providers() {
        assert_eq!(tool_label("read_file"), "Read");
        assert_eq!(tool_label("grep"), "Search");
        assert_eq!(tool_label("list_dir"), "Search");
        assert_eq!(tool_label("edit_file"), "Edit");
        assert_eq!(tool_label("bash"), "Shell");
        assert_eq!(tool_label("ask_user"), "Ask");
        assert_eq!(tool_label("custom\x1b[31m"), "custom");
        assert_eq!(provider_label("codex/gpt-5"), "Codex");
        assert_eq!(provider_label("claude/sonnet"), "Claude");
        assert_eq!(provider_label("opencode/x"), "OpenCode");
        assert_eq!(provider_label("openai/gpt"), "Ronin");
        assert_eq!(format_duration(42), "42ms");
        assert_eq!(format_duration(1234), "1.2s");
    }

    #[test]
    fn diff_preview_counts_changes_and_caps_lines() {
        let theme = Theme::build(ThemeMode::Dark, false);
        let mut diff = String::from("--- a/x\n+++ b/x\n@@ -1,3 +1,30 @@\n-old\n");
        for index in 0..30 {
            diff.push_str(&format!("+line {index}\n"));
        }
        let preview = diff_preview(&diff, 10, 40, &theme);
        assert_eq!(preview.added, 30);
        assert_eq!(preview.removed, 1);
        assert_eq!(preview.lines.len(), 10);
        assert_eq!(preview.lines[1].spans[0].style, theme.error);
    }

    #[test]
    fn tool_summaries_are_sanitized_single_lines() {
        assert_eq!(
            tool_args_summary(r#"{"command":"ls\n-la \u001b[31m"}"#),
            "ls -la"
        );
        assert_eq!(
            tool_args_summary(r#"{"questions":[{"question":"Which?"}]}"#),
            "Which?"
        );
    }
}

//! The message area's "line model": lays out all messages into screen lines, remembering where each piece of text came from in the source.
//!
//! We used to hand wrapping to Paragraph, and after drawing only the screen characters were left, with no way to tell content from
//! role markers and indentation. Now we wrap ourselves and every piece carries its origin, so selection and copy only see the content.
//! Plain text and markdown both go through MessageBuilder into the VisualLines here.

use std::ops::Range;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::markdown;
use super::{Message, Role};
use crate::llm::{NoKey, Variable};
use crate::sandbox::notes::{self, is_row};
use crate::subagent::Step;
use crate::tools::ACCESS_ROW;
use crate::ui::changes;
use crate::ui::highlight::{self, Palette};
use crate::ui::tasks::{AgentText, TaskText};
use crate::ui::theme::{
    ACCENT, DETAIL_TEXT, DIFF_ADD, DIFF_DEL, ERROR, MUTED, TOOL, TOOL_DIM, TOOL_DONE, TOOL_NAME,
    TOOL_OK, USER_TEXT, WARNING, WATER,
};
use syntect::parsing::SyntaxReference;

/// Role markers and continuation indents both take 2 cells
const PREFIX_WIDTH: usize = 2;

/// A position in the source: which message, which byte of the message text (always on a character boundary).
/// The field order decides the derived comparison: message first, then byte, which is exactly reading order
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct TextPos {
    pub msg: usize,
    pub offset: usize,
}

/// A run of text with the same style on a screen line
pub struct Piece {
    pub text: String,
    pub style: Style,
    /// Byte where this text starts in the source. None = decoration (role marker, indent), which can't be selected
    pub source: Option<usize>,
}

/// What clicking a line expands or collapses
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Toggle {
    /// The message's own detail (a tool call's output or diff)
    Detail,
    /// The folded run of tool calls that starts at this message
    Fold,
    /// Nothing here: a page opens, a sub-agent's or that of `/diff`
    Page,
}

/// One screen line after wrapping
pub struct VisualLine {
    /// Which message it belongs to
    pub msg: usize,
    pub pieces: Vec<Piece>,
    /// Clicking this line expands/collapses something of its message: a tool call's title, or a run's summary line
    pub toggle: Option<Toggle>,
    /// This line is expanded tool content that scrolls on its own: the furthest it can scroll. None = not scrollable
    pub scroll_max: Option<usize>,
    /// Drawn across the whole message area, margins and scrollbar column included, instead of inside the text margins.
    /// Only the header's lines: its drawing is laid out for the terminal's full width
    pub bleed: bool,
}

impl VisualLine {
    /// Turn into a ratatui Line, borrowing the strings in pieces without copying.
    /// selected = the selected byte range in this message; content inside it is shown reversed, decoration is unaffected
    pub fn to_line(&self, selected: Option<Range<usize>>) -> Line<'_> {
        let mut spans = Vec::new();
        for piece in &self.pieces {
            let (Some(src), Some(sel)) = (piece.source, &selected) else {
                spans.push(Span::styled(piece.text.as_str(), piece.style));
                continue;
            };
            // The overlap of the selection and this text, converted to indexes inside this text.
            // The selection's ends are on character boundaries, so slicing by bytes is fine
            let end = src + piece.text.len();
            let lo = sel.start.clamp(src, end) - src;
            let hi = sel.end.clamp(src, end) - src;
            // Reverse video: each piece swaps its own foreground and background. Red text becomes a red background when selected,
            // and differently coloured markdown text gets its own matching reverse colours
            let highlight = piece.style.add_modifier(Modifier::REVERSED);
            // Split into before / inside / after the selection, skipping empty pieces
            for (range, style) in [
                (0..lo, piece.style),
                (lo..hi, highlight),
                (hi..piece.text.len(), piece.style),
            ] {
                if !range.is_empty() {
                    spans.push(Span::styled(&piece.text[range], style));
                }
            }
        }
        Line::from(spans)
    }

    /// Start of the first content on this line. None when there's no content (an empty line between messages)
    pub fn text_start(&self) -> Option<TextPos> {
        let src = self.pieces.iter().find_map(|p| p.source)?;
        Some(TextPos {
            msg: self.msg,
            offset: src,
        })
    }

    /// End of the last content on this line
    pub fn text_end(&self) -> Option<TextPos> {
        let piece = self.pieces.iter().rev().find(|p| p.source.is_some())?;
        Some(TextPos {
            msg: self.msg,
            offset: piece.source? + piece.text.len(),
        })
    }
}

/// The whole laid-out message area
#[derive(Default)]
pub struct Document {
    /// Each message's selectable, copyable text: the characters actually displayed (markdown markers like **,
    /// list bullets and table borders are not in it). TextPos.offset points at bytes in here
    pub texts: Vec<String>,
    pub lines: Vec<VisualLine>,
}

impl Document {
    /// Lay out all messages into screen lines for a width. User messages are shown as is, assistant messages rendered as markdown.
    ///
    /// A folded run of tool calls draws its summary line on the first message of the run; while it's closed, the other
    /// messages of the run get no lines and an empty text, so nothing hidden can be selected or copied
    pub fn build(messages: &[Message], width: u16) -> Self {
        let mut doc = Document::default();
        let mut msg_index = 0;
        // End (exclusive) of the opened fold being drawn: its rows are nested under the summary line
        let mut fold_end = 0;
        while let Some(msg) = messages.get(msg_index) {
            // Width available for content = total width - the role marker/indent in front
            let prefix = match msg.role {
                Role::Page | Role::Task(_) => 0,
                _ => PREFIX_WIDTH,
            };
            let text_width = usize::from(width).saturating_sub(prefix);
            let mut builder = MessageBuilder::new(msg_index, &msg.role, text_width);
            // The first message after what this iteration draws
            let mut next = msg_index + 1;
            match &msg.role {
                Role::Notice => render_notice(&mut builder, &msg.text),
                Role::Undo => render_undo(&mut builder, &msg.text),
                Role::Changes(changes) => {
                    let row = changes::row(changes, builder.width).into_iter();
                    let parts = row.map(|(text, style)| Part::Text(text, style));
                    builder.push_line(parts.collect(), true);
                    for line in &mut builder.lines {
                        line.toggle = Some(Toggle::Page);
                    }
                }
                Role::Diff(diff) => changes::render_page(&mut builder, diff),
                Role::Agent(_) => render_agent(&mut builder, msg),
                Role::Command(_) => render_tool(&mut builder, msg, false),
                Role::Divider => render_divider(&mut builder, msg),
                Role::NoKey(no_key) => render_no_key(&mut builder, no_key),
                Role::Warning => render_warning(&mut builder, &msg.text, WARNING),
                Role::Error => render_warning(&mut builder, &msg.text, ERROR),
                Role::Task(task) => render_task(&mut builder, task),
                Role::User => render_plain(&mut builder, &msg.text),
                Role::Assistant => markdown::render(&mut builder, &msg.text),
                Role::Page => markdown::render_page(&mut builder, &msg.text),
                Role::Tool => match msg.fold {
                    Some(fold) => {
                        let run = &messages[msg_index..(msg_index + fold.len).min(messages.len())];
                        render_fold(&mut builder, run, fold.expanded);
                        if fold.expanded {
                            fold_end = msg_index + run.len();
                            // The same gap as between the rows, so the first row isn't glued to the summary
                            builder.next_marker = Some(("", Style::new()));
                            builder.push_line(Vec::new(), false);
                            render_tool(&mut builder, msg, true);
                        } else {
                            next = msg_index + run.len();
                        }
                    }
                    None => render_tool(&mut builder, msg, msg_index < fold_end),
                },
            }
            let (text, lines) = builder.finish();
            doc.texts.push(text);
            doc.lines.extend(lines);
            // Hidden messages of a closed run: keep texts indexed by message
            doc.texts
                .extend(std::iter::repeat_n(String::new(), next - msg_index - 1));
            // A page is alone, and ends with its text
            if matches!(msg.role, Role::Page | Role::Task(_) | Role::Diff(_)) {
                break;
            }
            // An empty line between messages, tool calls included: rows packed tight were hard to tell apart.
            // It belongs to no message's text
            doc.lines.push(VisualLine {
                msg: msg_index,
                pieces: Vec::new(),
                toggle: None,
                scroll_max: None,
                bleed: false,
            });
            msg_index = next;
        }
        doc
    }
}

impl Document {
    /// How many lines the header takes, its empty line included
    pub fn header_rows(&self) -> usize {
        match self.lines.iter().take_while(|line| line.bleed).count() {
            0 => 0,
            rows => rows + 1,
        }
    }

    /// The lines of a message, the empty line after it included. None if it has none (inside a closed run)
    pub fn rows_of(&self, msg: usize) -> Option<Range<usize>> {
        let header = self.header_rows();
        let lines = &self.lines[header..];
        let start = lines.iter().position(|line| line.msg == msg)?;
        let len = lines[start..]
            .iter()
            .take_while(|line| line.msg == msg)
            .count();
        Some(header + start..header + start + len)
    }

    /// Put the header's lines in front of the messages, followed by the usual empty line. They are all decoration
    /// (no source), so the header scrolls with the conversation but can't be selected or copied, like the empty
    /// lines between messages. They are tagged with message 0, which is harmless: lines without content never take part in selection
    pub fn prepend_header(&mut self, header: Vec<Line<'static>>) {
        let blank = VisualLine {
            msg: 0,
            pieces: Vec::new(),
            toggle: None,
            scroll_max: None,
            bleed: false,
        };
        let lines: Vec<VisualLine> = header
            .into_iter()
            .map(|line| VisualLine {
                msg: 0,
                pieces: line
                    .spans
                    .into_iter()
                    .map(|span| Piece {
                        text: span.content.into_owned(),
                        style: span.style,
                        source: None,
                    })
                    .collect(),
                toggle: None,
                scroll_max: None,
                bleed: true,
            })
            .chain(std::iter::once(blank))
            .collect();
        self.lines.splice(0..0, lines);
    }
}

/// User message: plain text, split on '\n', each line wrapped. The text is a bit darker, to set it apart from reply text
fn render_plain(builder: &mut MessageBuilder, text: &str) {
    let style = Style::new().fg(USER_TEXT);
    for line in text.split('\n') {
        builder.paragraph(&[(line.to_string(), style)], &[], &[]);
    }
}

/// `✓ task 1 finished · 2:04 · exit 0`. The first character says how it went
fn render_notice(builder: &mut MessageBuilder, text: &str) {
    let (head, rest) = text.split_at(text.find(" · ").unwrap_or(text.len()));
    let (mark, what) = head.split_at(head.chars().next().map_or(0, char::len_utf8));
    let (mark_style, style) = match mark {
        "✓" => (Style::new().fg(ACCENT).bold(), Style::new()),
        "✗" => (Style::new().fg(ERROR).bold(), Style::new().fg(ERROR)),
        "?" => (Style::new().bold(), Style::new().bold()),
        _ => (Style::new().fg(TOOL_DIM), Style::new()),
    };
    let runs = [
        (mark.to_string(), mark_style),
        (what.to_string(), style),
        (rest.to_string(), Style::new().fg(TOOL_DIM)),
    ];
    builder.paragraph(&runs, &[], &[Part::Decor("  ".to_string(), Style::new())]);
}

/// `↩ Took back "make the parser faster" · 2 files back · /redo`, and what stays below it
fn render_undo(builder: &mut MessageBuilder, text: &str) {
    let dim = Style::new().fg(TOOL_DIM);
    for (i, line) in text.lines().enumerate() {
        if i > 0 {
            let indent = [Part::Decor("  ".to_string(), Style::new())];
            builder.paragraph(&[(line.to_string(), dim)], &indent, &indent);
            continue;
        }
        let (mark, rest) = line.split_at(line.chars().next().map_or(0, char::len_utf8));
        // The message may have such a dot too
        let quote = rest.rfind("\" · ").map(|at| at + 1);
        let end = quote.or_else(|| rest.find(" · ")).unwrap_or(rest.len());
        let runs = [
            (mark.to_string(), Style::new().fg(ACCENT)),
            (rest[..end].to_string(), Style::new()),
            (rest[end..].to_string(), dim),
        ];
        builder.next_marker = Some(("", Style::new()));
        builder.paragraph(&runs, &[], &[Part::Decor("  ".to_string(), Style::new())]);
    }
}

/// `──── ▸ Compacted · 680k → ~38k tokens ────` across the whole width; open, the summary follows
fn render_divider(builder: &mut MessageBuilder, msg: &Message) {
    let rule = Style::new().fg(MUTED);
    let arrow = if msg.expanded { "▾ " } else { "▸ " };
    let arrow = Part::Decor(arrow.into(), Style::new().fg(ACCENT).bold());
    let text = Style::new().fg(TOOL_DIM);
    // The rule starts where the markers of the other messages are
    let width = builder.width + PREFIX_WIDTH;
    let label = msg.text.width() + 2;
    let first = builder.lines.len();
    if label + 6 <= width {
        let left = (width - label - 2) / 2;
        let right = width - label - 2 - left;
        builder.next_marker = Some(("", Style::new()));
        let line = vec![
            Part::Decor(format!("{} ", "─".repeat(left)), rule),
            arrow,
            Part::Text(msg.text.clone(), text),
            Part::Decor(format!(" {}", "─".repeat(right)), rule),
        ];
        builder.push_line(line, true);
    } else {
        // No room for a rule
        builder.next_marker = Some(("", Style::new()));
        let runs = [(msg.text.clone(), text)];
        builder.paragraph(&runs, &[arrow], &[]);
    }
    for line in &mut builder.lines[first..] {
        line.toggle = Some(Toggle::Detail);
    }
    if let Some(summary) = msg.detail.as_ref().filter(|_| msg.expanded) {
        builder.push_line(Vec::new(), true);
        markdown::render(builder, summary);
    }
}

fn render_warning(builder: &mut MessageBuilder, text: &str, color: Color) {
    let style = Style::new().fg(color);
    builder.next_marker = Some(("", Style::new()));
    let (mark, rest) = text.split_once(' ').unwrap_or(("", text));
    let first = [Part::Text(format!("{mark} "), style)];
    builder.paragraph(&[(rest.to_string(), style)], &first, &[]);
}

/// How to get a key, before anybody has typed. What can be typed as it is has a colour
fn render_no_key(builder: &mut MessageBuilder, no_key: &NoKey) {
    let plain = |text: &str| (text.to_string(), Style::new());
    let quiet = Style::new().fg(TOOL_DIM);
    let typed = |text: String| (text, Style::new().fg(WATER));
    let these = match no_key.variables.len() {
        1 => "this",
        _ => "one of these",
    };
    let next = format!("et {these}, then start capy again:");
    let model = &no_key.model;
    match &no_key.works {
        Some(works) => {
            let has_none = format!("capy has no key for {model}.");
            builder.paragraph(&[plain(&has_none)], &[], &[]);
            let found = plain(" works now: capy found a key for it.");
            builder.paragraph(&[typed(format!("/model {works}")), found], &[], &[]);
            builder.push_line(Vec::new(), true);
            builder.paragraph(&[plain(&format!("Or s{next}"))], &[], &[]);
        }
        None if no_key.variables.len() == 1 => {
            let text = format!("capy has no key for {model}. S{next}");
            builder.paragraph(&[plain(&text)], &[], &[]);
        }
        None => {
            let text = format!("capy needs a key for a model. S{next}");
            builder.paragraph(&[plain(&text)], &[], &[]);
        }
    }
    builder.push_line(Vec::new(), true);

    let indent = |cells: usize| Part::Decor(" ".repeat(cells), Style::new());
    let export = |variable: &Variable| format!("export {}=…", variable.name);
    let variables = &no_key.variables;
    let widest = variables.iter().map(|v| export(v).width()).max();
    let column = widest.unwrap_or(0) + 4;
    let room = |page: &str| 2 + column + "from ".len() + page.width() <= builder.width;
    let one_line = variables.iter().filter_map(|v| v.page).all(room);
    for variable in variables {
        let export = export(variable);
        let gap = column - export.width();
        let (text, style) = typed(export);
        let mut line = vec![indent(2), Part::Text(text, style)];
        if let Some(page) = variable.page.filter(|_| one_line) {
            line.push(indent(gap));
            line.push(Part::Text(format!("from {page}"), quiet));
        }
        builder.push_line(line, true);
        // The bare address below it, which fits in 40 columns
        if let Some(page) = variable.page.filter(|_| !one_line) {
            builder.paragraph(&[(page.to_string(), quiet)], &[indent(2)], &[indent(2)]);
        }
    }
    builder.push_line(Vec::new(), true);
    if let Some(claude) = no_key.ant {
        let runs = [
            plain("After "),
            typed("ant auth login".into()),
            plain(" Claude needs none: "),
            typed(format!("/model {claude}")),
        ];
        builder.paragraph(&runs, &[], &[]);
    }
    let runs = [
        plain(&format!("A key can also be in {}. ", no_key.config)),
        typed("/config".into()),
        plain(" shows what capy found."),
    ];
    builder.paragraph(&runs, &[], &[]);
}

pub const AGENT_TITLE: Style = Style::new().add_modifier(Modifier::BOLD);

/// A sub-agent: its title, and under it how it is doing, in one line however long that is. So the row never changes its
/// height while it runs
fn render_agent(builder: &mut MessageBuilder, msg: &Message) {
    let (title, state) = tool_parts(msg);
    let failed = tool_failed(msg);
    if failed {
        builder.next_marker = Some(("◆ ", Style::new().fg(ERROR)));
    }
    let name = Style::new().fg(TOOL_NAME).add_modifier(Modifier::BOLD);
    let runs = [
        ("agent".to_string(), name),
        ("  ".to_string(), Style::new()),
        (title.to_string(), AGENT_TITLE),
    ];
    builder.paragraph(&runs, &[], &[]);
    if !state.is_empty() {
        let quiet = Style::new().fg(TOOL_DIM);
        let state = cut(state, builder.width);
        let (how, rest) = state.split_at(match failed {
            true => state.find(" · ").unwrap_or(state.len()),
            false => 0,
        });
        let line = vec![
            Part::Text(how.to_string(), Style::new().fg(ERROR)),
            Part::Text(rest.to_string(), quiet),
        ];
        builder.push_line(line, true);
    }
    for line in &mut builder.lines {
        line.toggle = Some(Toggle::Page);
    }
}

/// The text in at most so many cells
pub fn cut(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    let mut cut = String::new();
    for c in text.graphemes(true) {
        if cut.width() + c.width() + 1 > width {
            break;
        }
        cut.push_str(c);
    }
    cut.push('…');
    cut
}

/// A sub-agent's page: what it is, its task, each step, and what it wrote. The last text is the report
fn render_agent_page(builder: &mut MessageBuilder, title: &str, agent: &AgentText) {
    let quiet = Style::new().fg(TOOL_DIM);
    builder.paragraph(&[(agent.about.clone(), quiet)], &[], &[]);
    builder.push_line(Vec::new(), true);
    builder.paragraph(&[(title.to_string(), AGENT_TITLE)], &[], &[]);
    let mut last_was_call = false;
    for (i, step) in agent.steps.iter().enumerate() {
        let is_call = matches!(step, Step::Call { .. });
        // The task belongs to its title, calls stand together, and Markdown brings its own empty line
        let is_text = matches!(step, Step::Text { .. });
        if i > 0 && !is_text && !(is_call && last_was_call) {
            builder.push_line(Vec::new(), true);
        }
        last_was_call = is_call;
        match step {
            Step::Prompt { text } => {
                // Later ones are from capy
                let style = if i == 0 { Style::new() } else { quiet };
                for line in text.trim().split('\n') {
                    builder.paragraph(&[(line.to_string(), style)], &[], &[]);
                }
            }
            Step::Text { text } => markdown::render(builder, text.trim()),
            Step::Call { title, result } => {
                let (name, rest) = title.split_at(title.find(' ').unwrap_or(title.len()));
                let bold = Style::new().fg(TOOL_NAME).add_modifier(Modifier::BOLD);
                let mut runs = vec![(name.to_string(), bold), (rest.to_string(), Style::new())];
                if let Some(result) = result {
                    let failed = result.starts_with('✗');
                    let style = Style::new().fg(if failed { ERROR } else { TOOL_DIM });
                    runs.push(("  · ".to_string(), quiet));
                    runs.push((result.replace('\n', " "), style));
                }
                builder.paragraph(&runs, &[], &[Part::Decor("  ".to_string(), quiet)]);
            }
            Step::Gap { steps } => {
                let gap = format!("… {steps} earlier steps left out");
                builder.paragraph(&[(gap, quiet)], &[], &[]);
            }
            Step::Unknown => {}
        }
    }
    if let Some((text, failed)) = &agent.end {
        let style = Style::new().fg(if *failed { ERROR } else { WARNING });
        builder.push_line(Vec::new(), true);
        builder.paragraph(&[(text.clone(), style)], &[], &[]);
    }
}

/// Cells of the labels on a task's page
const LABEL: usize = 10;

/// A task's page: the command and its state, then the output as it is
fn render_task(builder: &mut MessageBuilder, task: &TaskText) {
    if let Some(agent) = &task.agent {
        return render_agent_page(builder, &task.command, agent);
    }
    let quiet = Style::new().fg(TOOL_DIM);
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let mut field = |label: &str, runs: &[(String, Style)]| {
        let label = Part::Text(format!("{label:<LABEL$}"), quiet);
        let indent = Part::Decor(" ".repeat(LABEL), quiet);
        builder.paragraph(runs, &[label], &[indent]);
    };
    for (i, line) in task.command.lines().enumerate() {
        let label = if i == 0 { "Command" } else { "" };
        field(label, &[(line.to_string(), bold)]);
    }
    let (word, rest) = task.state.clone();
    let state = if task.running { bold.fg(ACCENT) } else { bold };
    field("State", &[(word, state), (rest, Style::new())]);
    if task.saved {
        let place = "kept in the thread's folder".to_string();
        field("Log file", &[(place, Style::new())]);
    }
    builder.push_line(Vec::new(), true);
    if task.output.is_empty() {
        let so_far = if task.running { " so far" } else { "" };
        let nothing = format!("It has printed nothing{so_far}");
        return builder.paragraph(&[(nothing, quiet)], &[], &[]);
    }
    for line in task.output.split('\n') {
        builder.paragraph(&[(line.to_string(), Style::new())], &[], &[]);
    }
}

/// Expanded content takes at most this many rows; more scrolls within that height
const DETAIL_HEIGHT: usize = 10;

/// A tool message's text: the title (what was called) on the first line, the status after it
fn tool_parts(msg: &Message) -> (&str, &str) {
    msg.text.split_once('\n').unwrap_or((&msg.text, ""))
}

/// The status of a failed call starts with ✗ (an error result, cancelled, abandoned)
fn tool_failed(msg: &Message) -> bool {
    tool_parts(msg).1.starts_with('✗')
}

/// The tool name: the title up to the first space (describe() puts two spaces before the arguments)
fn tool_name(msg: &Message) -> &str {
    let title = tool_parts(msg).0;
    title.split(' ').next().unwrap_or(title)
}

/// Tool call, as `name  args  · status` on one line. The name is bold in its own hue, the arguments in the
/// terminal's own foreground (they're the information), the status green when it worked and red when it failed.
/// A running call keeps the bright ◆; a finished one gets a darker marker, ▸ / ▾ when it has detail to expand.
/// nested = it's a row of an opened fold, drawn 2 cells further right so it reads as part of the summary line above
fn render_tool(builder: &mut MessageBuilder, msg: &Message, nested: bool) {
    let (title, status) = tool_parts(msg);
    let failed = tool_failed(msg);
    let name = tool_name(msg);
    let args = &title[name.len()..];
    let mut runs = vec![(
        name.to_string(),
        Style::new().fg(TOOL_NAME).add_modifier(Modifier::BOLD),
    )];
    if !args.is_empty() {
        runs.push((args.to_string(), Style::new()));
    }
    // What the sandbox did says how to go on, so it gets a line of its own
    let is_note = msg.done && is_row(status);
    let below = is_note || (msg.done && !failed && name == ACCESS_ROW);
    if !status.is_empty() && !below {
        let status_color = match (msg.done, failed) {
            (_, true) => ERROR,
            // Not final yet: running…, waiting for you
            (false, false) => TOOL_DIM,
            // Not final either: it goes on in the background
            (true, false) if status.starts_with("moved to background") => TOOL_DIM,
            (true, false) if status.starts_with("background task") => TOOL_DIM,
            (true, false) => TOOL_OK,
        };
        runs.push(("  · ".to_string(), Style::new().fg(TOOL_DIM)));
        runs.push((status.replace('\n', " "), Style::new().fg(status_color)));
    }
    let marker_style = Style::new().fg(match (msg.done, failed) {
        (false, _) => TOOL,
        (true, true) => ERROR,
        (true, false) if is_note => WARNING,
        (true, false) => TOOL_DONE,
    });
    let marker = match (msg.detail.is_some(), msg.expanded) {
        (false, _) => "◆ ",
        (true, false) => "▸ ",
        (true, true) => "▾ ",
    };
    let first = builder.lines.len();
    if nested {
        // The builder's marker slot holds the extra indent; the call's own marker follows it as decoration
        builder.next_marker = Some(("  ", Style::new()));
        let lead = [Part::Decor(marker.to_string(), marker_style)];
        builder.paragraph(&runs, &lead, &[Part::Decor("  ".to_string(), Style::new())]);
    } else {
        builder.next_marker = Some((marker, marker_style));
        builder.paragraph(&runs, &[], &[]);
    }
    if below && !status.is_empty() {
        let quiet = Style::new().fg(TOOL_DIM);
        let indent = if nested { "  " } else { "" };
        let part = |text: &str| [Part::Decor(format!("{indent}{text}"), quiet)];
        let line = [(status.replace('\n', " "), quiet)];
        builder.paragraph(&line, &part("└ "), &part("  "));
    }
    // The title may wrap into several lines; all of them are clickable
    if msg.detail.is_some() {
        for line in &mut builder.lines[first..] {
            line.toggle = Some(Toggle::Detail);
        }
    }

    if let Some(detail) = msg.detail.as_ref().filter(|_| msg.expanded) {
        let kind = match name {
            "edit_file" | "write_file" => DetailKind::Diff,
            // The title shows the file's path; its extension picks the language
            "read_file" => match highlight::syntax_for_path(args.trim()) {
                Some(syntax) => DetailKind::Code(syntax),
                None => DetailKind::Output,
            },
            _ => DetailKind::Output,
        };
        // One level deeper than the call's text: group → call → output
        let indent = if nested { 4 } else { 2 };
        render_detail(builder, detail, msg.detail_scroll, kind, indent);
    }
}

/// The summary line of a folded run: `▸ 6 tool calls · bash ×4, read_file, edit_file · 1 failed`.
/// It's the run's first message's copyable text, like a title. Open (▾), the individual rows follow it, indented
fn render_fold(builder: &mut MessageBuilder, run: &[Message], expanded: bool) {
    // Tool names in order of first use, with how often each was called
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for msg in run {
        let name = tool_name(msg);
        match counts.iter_mut().find(|(n, _)| *n == name) {
            Some((_, count)) => *count += 1,
            None => counts.push((name, 1)),
        }
    }
    let names: Vec<String> = counts
        .iter()
        .map(|&(name, count)| match count {
            1 => name.to_string(),
            n => format!("{name} ×{n}"),
        })
        .collect();
    let mut runs = vec![
        (
            format!("{} tool calls", run.len()),
            Style::new().fg(TOOL_NAME).add_modifier(Modifier::BOLD),
        ),
        (
            format!(" · {}", names.join(", ")),
            Style::new().fg(TOOL_DIM),
        ),
    ];
    let failed = run.iter().filter(|msg| tool_failed(msg)).count();
    if failed > 0 {
        runs.push((" · ".to_string(), Style::new().fg(TOOL_DIM)));
        runs.push((format!("{failed} failed"), Style::new().fg(ERROR)));
    }
    // A changed hook runs outside the sandbox later, so it must not go unseen in here
    for (start, word) in [
        (notes::CLOSED, "closed"),
        (notes::CHANGED_ROW, "changed a hook"),
        (notes::IN_PIPE_ROW, "failed in a pipe"),
    ] {
        let is_one = |msg: &&Message| tool_parts(msg).1.starts_with(start);
        let count = run.iter().filter(is_one).count();
        if count > 0 {
            runs.push((" · ".to_string(), Style::new().fg(TOOL_DIM)));
            runs.push((format!("{count} {word}"), Style::new().fg(WARNING)));
        }
    }
    let marker = if expanded { "▾ " } else { "▸ " };
    builder.next_marker = Some((marker, Style::new().fg(TOOL_DONE)));
    let first = builder.lines.len();
    builder.paragraph(&runs, &[], &[]);
    for line in &mut builder.lines[first..] {
        line.toggle = Some(Toggle::Fold);
    }
}

/// How expanded content is coloured
#[derive(Clone, Copy)]
enum DetailKind {
    /// A tool's output. Lines shaped "number<tab>text" (read_file) get the number dimmed
    Output,
    /// read_file output of a file in a known language: numbered lines as in Output, their text syntax highlighted
    Code(&'static SyntaxReference),
    /// An edit's hunks or a write's preview: "+ " lines green, "- " lines red, the rest as context
    Diff,
}

/// A "number<tab>text" line of read_file output, split in two
fn numbered(line: &str) -> Option<(&str, &str)> {
    let (number, rest) = line.split_once('\t')?;
    let digits = number.trim();
    (!digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())).then_some((number, rest))
}

/// One source line of expanded content as styled runs. Tabs have no fixed width in a terminal, so they become spaces.
/// code = this line's highlighted text, for a numbered line of DetailKind::Code
fn detail_runs(line: &str, kind: DetailKind, code: Option<&Runs>) -> Runs {
    let text = Style::new().fg(DETAIL_TEXT);
    match kind {
        DetailKind::Output | DetailKind::Code(_) => match numbered(line) {
            Some((number, rest)) => {
                // DIM fades toward the background on light and dark terminals alike, which no fixed colour can do
                let number_style = text.add_modifier(Modifier::DIM);
                let mut runs = vec![(number.to_string(), number_style), ("  ".to_string(), text)];
                match code {
                    Some(code) => runs.extend(
                        code.iter()
                            .map(|(piece, style)| (piece.replace('\t', "  "), *style)),
                    ),
                    None => runs.push((rest.replace('\t', "  "), text)),
                }
                runs
            }
            None => vec![(line.replace('\t', "  "), text)],
        },
        DetailKind::Diff => {
            let color = if line.starts_with("+ ") {
                DIFF_ADD
            } else if line.starts_with("- ") {
                DIFF_DEL
            } else if line.starts_with("── ") {
                TOOL_DIM
            } else {
                DETAIL_TEXT
            };
            vec![(line.replace('\t', "  "), Style::new().fg(color))]
        }
    }
}

/// Expanded content: wrap all of it first, then show only DETAIL_HEIGHT rows starting at scroll.
/// When it's taller than that, a small scrollbar is drawn on the right, and the wheel over the content scrolls it.
/// indent = cells in front of the └ corner (after the builder's own 2), so the content sits one level under its call
fn render_detail(
    builder: &mut MessageBuilder,
    detail: &str,
    scroll: usize,
    kind: DetailKind,
    indent: usize,
) {
    let muted = Style::new().fg(MUTED);
    // indent + 2 cells of corner on the left; 2 cells reserved on the right (a space + the scrollbar),
    // with or without a scrollbar, so wrapping doesn't change
    let width = builder.width.saturating_sub(indent + 4);
    // Each screen row: its styled text, and whether it starts a new source line (wrapped continuations get no newline when copied)
    let mut rows: Vec<(Runs, bool)> = Vec::new();
    let lines: Vec<&str> = detail.trim_end().lines().collect();
    // The text of all numbered lines goes through the highlighter as one block, so state that spans lines
    // (block comments, multi-line strings) carries across them; notes like "(file has only N lines)" stay plain
    let code = match kind {
        DetailKind::Code(syntax) => {
            let text: Vec<&str> = lines
                .iter()
                .filter_map(|line| numbered(line).map(|(_, rest)| rest))
                .collect();
            highlight::highlight(&text.join("\n"), syntax, Palette::Detail)
        }
        _ => None,
    };
    let mut code_lines = code.iter().flat_map(|lines| lines.iter());
    for line in lines {
        let line_code = numbered(line).and_then(|_| code_lines.next());
        let runs = detail_runs(line, kind, line_code);
        let joined: String = runs.iter().map(|(text, _)| text.as_str()).collect();
        for (i, range) in wrap(&joined, width).into_iter().enumerate() {
            rows.push((slice_runs(&runs, range), i == 0));
        }
    }

    let max_scroll = rows.len().saturating_sub(DETAIL_HEIGHT);
    let scroll = scroll.min(max_scroll);
    let visible = &rows[scroll..rows.len().min(scroll + DETAIL_HEIGHT)];
    // The scrollbar thumb: length by the visible fraction, position by the scroll fraction
    let thumb = (max_scroll > 0).then(|| {
        let len = (DETAIL_HEIGHT * DETAIL_HEIGHT / rows.len()).max(1);
        let start = scroll * (DETAIL_HEIGHT - len) / max_scroll;
        start..start + len
    });

    for (i, (row, new_line)) in visible.iter().enumerate() {
        // The first row has a corner, showing it belongs to the call above. The corner, indent and scrollbar are decoration and never copied
        let lead = if i == 0 { "└ " } else { "  " };
        let mut parts = vec![Part::Decor(format!("{}{lead}", " ".repeat(indent)), muted)];
        if row.is_empty() {
            // Empty lines get an empty piece of content too, so a click on one can be located here
            parts.push(Part::Text(String::new(), Style::new()));
        }
        parts.extend(
            row.iter()
                .map(|(text, style)| Part::Text(text.clone(), *style)),
        );
        if let Some(thumb) = &thumb {
            let row_width: usize = row.iter().map(|(text, _)| text.width()).sum();
            let pad = width.saturating_sub(row_width) + 1;
            let (bar, style) = if thumb.contains(&i) {
                ("┃", Style::new().fg(TOOL))
            } else {
                ("│", muted)
            };
            parts.push(Part::Decor(" ".repeat(pad), muted));
            parts.push(Part::Decor(bar.to_string(), style));
        }
        // The first row always counts as a new line: the title comes before it
        builder.push_line(parts, *new_line || i == 0);
        if max_scroll > 0
            && let Some(line) = builder.lines.last_mut()
        {
            line.scroll_max = Some(max_scroll);
        }
    }
}

/// A piece of a line handed to MessageBuilder
#[derive(Clone)]
pub enum Part {
    /// Content: displayed, goes into this message's copyable text, can be selected
    Text(String, Style),
    /// Decoration: list bullets, quote bars, table borders, spaces that pad a background... only displayed, can't be selected
    Decor(String, Style),
    /// Only in the copyable text, not displayed: e.g. tabs between table cells, so pasting into a spreadsheet splits the columns
    CopyOnly(&'static str),
}

/// A run of styled text, e.g. "plain **bold** plain" is three pieces
pub type Runs = Vec<(String, Style)>;

/// How many cells a list of parts takes
pub fn parts_width(parts: &[Part]) -> usize {
    parts
        .iter()
        .map(|part| match part {
            Part::Text(text, _) | Part::Decor(text, _) => text.width(),
            Part::CopyOnly(_) => 0,
        })
        .sum()
}

/// Lays out one message: renderers add lines one by one, it adds the role marker,
/// and at the same time builds the message's copyable text (the one in Document.texts)
pub struct MessageBuilder {
    msg: usize,
    /// Marker in front of the next line pushed, then taken. Starts as the role marker for the first line;
    /// a folded run sets it again so the first call's row under the summary line gets its own marker
    next_marker: Option<(&'static str, Style)>,
    /// What goes in front of the other lines
    continuation: (&'static str, Style),
    /// Width available for content (the 2 cells of the role marker already taken off)
    pub width: usize,
    text: String,
    /// Newlines owed but not yet written to text. They're added when the next content arrives,
    /// so borders and empty lines at the start and end don't add empty lines to the copied text
    pending_newlines: usize,
    lines: Vec<VisualLine>,
}

impl MessageBuilder {
    fn new(msg: usize, role: &Role, width: usize) -> Self {
        let (marker, continuation) = match role {
            // User message: a cyan bar on the left of every line, so the whole message reads as one block, apart from replies
            Role::User => {
                let bar = ("▎ ", Style::new().cyan());
                (bar, bar)
            }
            // Reply: a green dot on the first line, other lines indented to match
            Role::Assistant => (("● ", Style::new().fg(ACCENT)), ("  ", Style::new())),
            // Tool call: a diamond on the first line, results indented below
            Role::Tool | Role::Command(_) => (("◆ ", Style::new().fg(TOOL)), ("  ", Style::new())),
            Role::Agent(_) => (("◆ ", Style::new().fg(ACCENT)), ("  ", Style::new())),
            Role::Notice
            | Role::Undo
            | Role::Changes(_)
            | Role::Divider
            | Role::Warning
            | Role::Error => (("  ", Style::new()), ("  ", Style::new())),
            Role::NoKey(_) => (("● ", Style::new().fg(WARNING)), ("  ", Style::new())),
            Role::Page | Role::Task(_) | Role::Diff(_) => (("", Style::new()), ("", Style::new())),
        };
        MessageBuilder {
            msg,
            next_marker: Some(marker),
            continuation,
            width,
            text: String::new(),
            pending_newlines: 0,
            lines: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// Add a screen line.
    /// new_line = true: this starts a new line, so a newline is added to the copyable text first;
    /// false: a continuation wrapped from the previous line, or a decoration line without content (border, divider); text continues
    pub fn push_line(&mut self, parts: Vec<Part>, new_line: bool) {
        if new_line && !self.lines.is_empty() {
            self.pending_newlines += 1;
        }
        let (marker, marker_style) = self.next_marker.take().unwrap_or(self.continuation);
        let mut pieces = vec![Piece {
            text: marker.to_string(),
            style: marker_style,
            source: None,
        }];
        for part in parts {
            match part {
                Part::Text(text, style) => {
                    self.write_pending_newlines();
                    pieces.push(Piece {
                        source: Some(self.text.len()),
                        style,
                        text: text.clone(),
                    });
                    self.text.push_str(&text);
                }
                Part::Decor(text, style) => pieces.push(Piece {
                    text,
                    style,
                    source: None,
                }),
                Part::CopyOnly(text) => {
                    self.write_pending_newlines();
                    self.text.push_str(text);
                }
            }
        }
        self.lines.push(VisualLine {
            msg: self.msg,
            pieces,
            toggle: None,
            scroll_max: None,
            bleed: false,
        });
    }

    /// Write the owed newlines before content. Not while the text is still empty (start of the message)
    fn write_pending_newlines(&mut self) {
        if !self.text.is_empty() {
            for _ in 0..self.pending_newlines {
                self.text.push('\n');
            }
        }
        self.pending_newlines = 0;
    }

    /// Add wrapping rich text. first goes in front of the first line (e.g. a list bullet "• "),
    /// rest in front of wrapped lines (e.g. spaces as wide as the bullet), so continuation lines line up with the first
    pub fn paragraph(&mut self, runs: &[(String, Style)], first: &[Part], rest: &[Part]) {
        let joined: String = runs.iter().map(|(text, _)| text.as_str()).collect();
        let prefix_width = parts_width(first).max(parts_width(rest));
        let rows = wrap(&joined, self.width.saturating_sub(prefix_width));
        for (i, row) in rows.into_iter().enumerate() {
            let mut parts = if i == 0 {
                first.to_vec()
            } else {
                rest.to_vec()
            };
            let texts = slice_runs(runs, row);
            if texts.is_empty() {
                // Empty lines get an empty piece of content too, so a click on one can be located here
                parts.push(Part::Text(String::new(), Style::new()));
            }
            parts.extend(
                texts
                    .into_iter()
                    .map(|(text, style)| Part::Text(text, style)),
            );
            self.push_line(parts, i == 0);
        }
    }

    fn finish(mut self) -> (String, Vec<VisualLine>) {
        // Nothing was rendered (e.g. an empty message): keep at least one line so the role marker shows
        if self.lines.is_empty() {
            self.push_line(Vec::new(), true);
        }
        (self.text, self.lines)
    }
}

/// Cut the byte range `range` (indexes into the joined text) out of a run of styled text, keeping each piece's style
pub fn slice_runs(runs: &[(String, Style)], range: Range<usize>) -> Runs {
    let mut out = Vec::new();
    let mut start = 0;
    for (text, style) in runs {
        let end = start + text.len();
        // The overlap of this piece and range
        let lo = range.start.clamp(start, end);
        let hi = range.end.clamp(start, end);
        if lo < hi {
            out.push((text[lo - start..hi - start].to_string(), *style));
        }
        start = end;
    }
    out
}

/// Wrap a piece of text without newlines to a width, returning each row's byte range in the text.
///
/// The rules are those of most terminal programs: break after whitespace where possible; only break inside a word when it's longer than a whole line.
/// Wide CJK characters have no spaces between them, so a break is allowed before and after each of them.
/// Spaces that don't fit at the end of a line hang there (they're invisible anyway), so the next line doesn't start with a space
pub fn wrap(text: &str, width: usize) -> Vec<Range<usize>> {
    let width = width.max(1);
    let mut rows = Vec::new();
    // Byte where the current line starts, and how many cells it already takes
    let mut start = 0;
    let mut line_width = 0;
    // The latest position where a break is allowed: (byte position, width of the current line up to it)
    let mut break_at: Option<(usize, usize)> = None;

    // A grapheme is what a user sees as "one character"; é, for example, may be two chars
    for (i, g) in text.grapheme_indices(true) {
        let w = g.width();
        let is_space = g.chars().all(char::is_whitespace);
        if w >= 2 {
            break_at = Some((i, line_width));
        }

        if !is_space && line_width + w > width {
            // Doesn't fit: first go back to the latest break point
            if let Some((pos, pos_width)) = break_at.take()
                && pos > start
            {
                rows.push(start..pos);
                start = pos;
                line_width -= pos_width;
            }
            // Still doesn't fit after going back (a word longer than the whole line): hard-break before this character
            if line_width + w > width && i > start {
                rows.push(start..i);
                start = i;
                line_width = 0;
            }
        }

        line_width += w;
        if is_space || w >= 2 {
            break_at = Some((i + g.len(), line_width));
        }
    }
    rows.push(start..text.len());
    rows
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::ui::theme::{SYN_COMMENT, SYN_FUNCTION, SYN_KEYWORD};

    fn rows(text: &str, width: usize) -> Vec<&str> {
        wrap(text, width).into_iter().map(|r| &text[r]).collect()
    }

    #[test]
    fn wraps_at_spaces() {
        assert_eq!(rows("hello world foo", 11), ["hello world ", "foo"]);
        assert_eq!(rows("hello world", 5), ["hello ", "world"]);
    }

    #[test]
    fn breaks_long_words() {
        assert_eq!(rows("abcdefgh", 3), ["abc", "def", "gh"]);
    }

    #[test]
    fn wide_chars() {
        // Chinese on purpose: each character takes two cells and there are no spaces to break at
        assert_eq!(rows("你好世界", 5), ["你好", "世界"]);
        assert_eq!(rows("ab你好", 4), ["ab你", "好"]);
    }

    #[test]
    fn empty_line() {
        assert_eq!(rows("", 10), [""]);
    }

    /// Each laid-out line as plain text: what the screen shows, markers included
    pub(crate) fn text(doc: &Document) -> Vec<String> {
        doc.lines
            .iter()
            .map(|l| l.pieces.iter().map(|p| p.text.as_str()).collect())
            .collect()
    }

    fn tool(text: &str, done: bool) -> Message {
        let mut msg = Message::new(Role::Tool, text);
        msg.done = done;
        msg
    }

    #[test]
    fn what_the_sandbox_did_has_a_line_of_its_own() {
        let msg = tool("access  ~/a\nOpen for reading in this thread", true);
        let doc = Document::build(&[msg], 60);
        assert_eq!(
            text(&doc),
            ["◆ access  ~/a", "  └ Open for reading in this thread", ""]
        );
        let closed = "Closed: ~/a is outside this project · /allow ~/a";
        let doc = Document::build(&[tool(&format!("bash  ls ~/a\n{closed}"), true)], 60);
        assert_eq!(text(&doc)[1], format!("  └ {closed}"));
    }

    fn no_key(
        works: Option<&str>,
        ant: bool,
        variables: &[(&str, Option<&'static str>)],
    ) -> Message {
        let variable = |(name, page): &(&str, Option<&'static str>)| Variable {
            name: name.to_string(),
            page: *page,
        };
        let no_key = NoKey {
            model: "deepseek/deepseek-flash".into(),
            variables: variables.iter().map(variable).collect(),
            works: works.map(str::to_string),
            ant: ant.then_some("anthropic/claude-opus-5-6"),
            config: "~/.capy/config.toml".into(),
        };
        Message::new(Role::NoKey(no_key), "")
    }

    fn help_lines(help: &[Message], width: u16) -> Vec<String> {
        let lines = text(&Document::build(help, width)).into_iter();
        lines.map(|line| line.trim_end().to_string()).collect()
    }

    const DEEPSEEK: (&str, Option<&str>) =
        ("DEEPSEEK_API_KEY", Some("platform.deepseek.com/api_keys"));
    const CLAUDE: (&str, Option<&str>) = (
        "ANTHROPIC_API_KEY",
        Some("platform.claude.com/settings/keys"),
    );

    #[test]
    fn help_without_a_key_fits_wide_and_narrow_screens() {
        let help = [no_key(None, false, &[DEEPSEEK, CLAUDE])];
        // 80 columns, without the margins and the scrollbar
        assert_eq!(
            help_lines(&help, 77),
            [
                "● capy needs a key for a model. Set one of these, then start capy again:",
                "",
                "    export DEEPSEEK_API_KEY=…     from platform.deepseek.com/api_keys",
                "    export ANTHROPIC_API_KEY=…    from platform.claude.com/settings/keys",
                "",
                "  A key can also be in ~/.capy/config.toml. /config shows what capy found.",
                "",
            ]
        );
        assert_eq!(
            help_lines(&help, 37),
            [
                "● capy needs a key for a model. Set",
                "  one of these, then start capy",
                "  again:",
                "",
                "    export DEEPSEEK_API_KEY=…",
                "    platform.deepseek.com/api_keys",
                "    export ANTHROPIC_API_KEY=…",
                "    platform.claude.com/settings/keys",
                "",
                "  A key can also be in",
                "  ~/.capy/config.toml. /config shows",
                "  what capy found.",
                "",
            ]
        );
    }

    #[test]
    fn help_without_a_key_names_the_quickest_way_first() {
        let claude = "anthropic/claude-opus-5-6";
        let help = [no_key(Some(claude), false, &[DEEPSEEK])];
        let lines = help_lines(&help, 77);
        assert_eq!(
            lines[..4],
            [
                "● capy has no key for deepseek/deepseek-flash.",
                "  /model anthropic/claude-opus-5-6 works now: capy found a key for it.",
                "",
                "  Or set this, then start capy again:",
            ]
        );
        let help = [no_key(None, true, &[DEEPSEEK])];
        let lines = help_lines(&help, 77).join("\n");
        assert!(
            lines.contains("deepseek-flash. Set this, then start capy"),
            "{lines}"
        );
        let ant = "\n  After ant auth login Claude needs none: /model anthropic/claude-opus-5-6\n";
        assert!(lines.contains(ant), "{lines}");
        // A service capy doesn't know
        let help = [no_key(None, false, &[("X_KEY", None)])];
        let lines = help_lines(&help, 77);
        assert!(
            lines.contains(&"    export X_KEY=…".to_string()),
            "{lines:?}"
        );
    }

    #[test]
    fn tool_detail_folds() {
        let mut msg = tool("bash  ls\n2 lines", true);
        msg.detail = Some("a\nb".to_string());
        // Collapsed: just one title line (plus the empty line after the message), clickable
        let doc = Document::build(std::slice::from_ref(&msg), 40);
        assert_eq!(text(&doc), ["▸ bash  ls  · 2 lines", ""]);
        assert_eq!(doc.lines[0].toggle, Some(Toggle::Detail));
        // Expanded: content one level under the call's text, content lines aren't clickable
        msg.expanded = true;
        let doc = Document::build(std::slice::from_ref(&msg), 40);
        assert_eq!(
            text(&doc),
            ["▾ bash  ls  · 2 lines", "    └ a", "      b", ""]
        );
        assert_eq!(doc.lines[1].toggle, None);
        // The indent and corner are decoration: only the output is copied
        assert_eq!(doc.texts[0], "bash  ls  · 2 lines\na\nb");
        // Within the maximum height: not scrollable, no scrollbar
        assert_eq!(doc.lines[1].scroll_max, None);
    }

    #[test]
    fn tool_rows_have_gaps() {
        let messages = [
            Message::new(Role::User, "hi"),
            tool("ls  .\n3 entries", true),
            tool("read_file  a.rs\n9 lines", true),
            Message::new(Role::Assistant, "done"),
        ];
        let doc = Document::build(&messages, 40);
        // One empty line after every message, between consecutive calls too
        assert_eq!(
            text(&doc),
            [
                "▎ hi",
                "",
                "◆ ls  .  · 3 entries",
                "",
                "◆ read_file  a.rs  · 9 lines",
                "",
                "● done",
                ""
            ]
        );
    }

    #[test]
    fn tool_row_styles() {
        let style = |doc: &Document, piece: usize| doc.lines[0].pieces[piece].style;
        let fg = |doc: &Document, piece: usize| style(doc, piece).fg;
        // Running: the bright marker; the name bold in its hue, the arguments in the terminal's own colour
        let doc = Document::build(&[tool("bash  ls -la\nrunning…", false)], 40);
        assert_eq!(text(&doc)[0], "◆ bash  ls -la  · running…");
        assert_eq!(fg(&doc, 0), Some(TOOL));
        assert_eq!(
            style(&doc, 1),
            Style::new().fg(TOOL_NAME).add_modifier(Modifier::BOLD)
        );
        assert_eq!(style(&doc, 2), Style::new());
        assert_eq!(fg(&doc, 3), Some(TOOL_DIM));
        // A status that isn't final yet is neutral
        assert_eq!(fg(&doc, 4), Some(TOOL_DIM));
        // Finished: a darker marker, the status green
        let doc = Document::build(&[tool("bash  ls -la\n9 lines", true)], 40);
        assert_eq!(fg(&doc, 0), Some(TOOL_DONE));
        assert_eq!(fg(&doc, 4), Some(TOOL_OK));
        // Failed: marker and status in red
        let doc = Document::build(&[tool("bash  false\n✗ exit 1", true)], 40);
        assert_eq!(text(&doc)[0], "◆ bash  false  · ✗ exit 1");
        assert_eq!(fg(&doc, 0), Some(ERROR));
        assert_eq!(fg(&doc, 4), Some(ERROR));
    }

    #[test]
    fn detail_styles() {
        // The pieces after the 2-cell continuation and the indent/corner decoration
        let content = |line: &VisualLine| -> Vec<(String, Style)> {
            line.pieces[2..]
                .iter()
                .map(|p| (p.text.clone(), p.style))
                .collect()
        };
        let grey = Style::new().fg(DETAIL_TEXT);
        // read_file output of a file in no known language: the line number dimmer than the text
        let mut read = tool("read_file  a.txt\n2 lines", true);
        read.detail = Some("1\tfn main() {\n2\t}".to_string());
        read.expanded = true;
        let doc = Document::build(&[read], 40);
        assert_eq!(text(&doc)[1], "    └ 1  fn main() {");
        assert_eq!(
            content(&doc.lines[1]),
            [
                ("1".to_string(), grey.add_modifier(Modifier::DIM)),
                ("  ".to_string(), grey),
                ("fn main() {".to_string(), grey),
            ]
        );
        // Line numbers aren't lost in the copy, only the tab becomes spaces
        assert_eq!(
            doc.texts[0],
            "read_file  a.txt  · 2 lines\n1  fn main() {\n2  }"
        );
        // An edit: added lines green, removed red, context grey, the header neutral
        let mut edit = tool("edit_file  a.rs\nedited", true);
        edit.detail = Some("── edit 1/1 ──\n  keep\n- old\n+ new".to_string());
        edit.expanded = true;
        let doc = Document::build(&[edit], 40);
        let fgs: Vec<_> = doc.lines[1..5]
            .iter()
            .map(|l| l.pieces.last().unwrap().style.fg)
            .collect();
        assert_eq!(
            fgs,
            [
                Some(TOOL_DIM),
                Some(DETAIL_TEXT),
                Some(DIFF_DEL),
                Some(DIFF_ADD)
            ]
        );
        // The same "- " in plain command output is just output
        let mut bash = tool("bash  cat notes\n1 line", true);
        bash.detail = Some("- a list item".to_string());
        bash.expanded = true;
        let doc = Document::build(&[bash], 40);
        assert_eq!(doc.lines[1].pieces.last().unwrap().style, grey);
    }

    #[test]
    fn read_file_detail_is_highlighted() {
        let mut read = tool("read_file  src/a.rs\n3 lines", true);
        read.detail =
            Some("1\t/* a\n2\tb */ fn main() {\n3\t}\n(file has only 3 lines)".to_string());
        read.expanded = true;
        let doc = Document::build(&[read], 60);
        // Line numbers kept, dimmed as before
        assert_eq!(text(&doc)[2], "      2  b */ fn main() {");
        let row = &doc.lines[2].pieces;
        assert_eq!(row[2].text, "2");
        assert_eq!(
            row[2].style,
            Style::new().fg(DETAIL_TEXT).add_modifier(Modifier::DIM)
        );
        // The comment opened on line 1 is still a comment on line 2: the lines went through as one block
        let fg = |text: &str| {
            row.iter()
                .find(|p| p.text.contains(text))
                .and_then(|p| p.style.fg)
        };
        assert_eq!(fg("b "), Some(SYN_COMMENT));
        assert_eq!(fg("*/"), Some(SYN_COMMENT));
        assert_eq!(fg("fn"), Some(SYN_KEYWORD));
        assert_eq!(fg("main"), Some(SYN_FUNCTION));
        // The note after the file isn't code
        assert_eq!(
            doc.lines[4].pieces.last().unwrap().style,
            Style::new().fg(DETAIL_TEXT)
        );
        // Copy: the numbers and the code, as shown
        assert!(doc.texts[0].ends_with("\n2  b */ fn main() {\n3  }\n(file has only 3 lines)"));

        // An unknown extension stays plain grey
        let mut plain = tool("read_file  notes.txt\n1 line", true);
        plain.detail = Some("1\tfn main".to_string());
        plain.expanded = true;
        let doc = Document::build(&[plain], 60);
        assert_eq!(
            doc.lines[1].pieces.last().unwrap().style,
            Style::new().fg(DETAIL_TEXT)
        );
    }

    #[test]
    fn long_detail_scrolls() {
        let mut msg = Message::new(Role::Tool, "seq 20");
        msg.detail = Some(
            (1..=20)
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
        );
        msg.expanded = true;
        // Text width 12: 4 cells of indent and corner, content 6 cells + space + scrollbar
        let doc = Document::build(std::slice::from_ref(&msg), 14);
        // Title + 10 content rows + empty line
        assert_eq!(doc.lines.len(), 12);
        assert_eq!(text(&doc)[1], "    └ 1      ┃");
        assert_eq!(doc.lines[1].scroll_max, Some(10));
        // Scrolled to the end: rows 11..20 are shown, the thumb is at the bottom
        msg.detail_scroll = 99;
        let doc = Document::build(std::slice::from_ref(&msg), 14);
        assert_eq!(text(&doc)[1], "    └ 11     │");
        assert_eq!(text(&doc)[10], "      20     ┃");
        // Only the visible rows are copied
        assert!(doc.texts[0].ends_with("19\n20"));
    }
}

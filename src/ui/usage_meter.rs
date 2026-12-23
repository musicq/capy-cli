//! Session token usage and estimated cost, shown on the right of the input box's top border.
//!
//! In front of it is how full the model's context window is (`41% · 1.2M tokens`), if its size is known.
//! Click to toggle between compact tokens (`48.2k tokens`) and estimated USD cost (`$0.42`).
//! Hover shows a breakdown card above the input box (input, cache write, cache read, output, and per model
//! when more than one model was used). It only takes plain counts and list prices, not the model table's Model type

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Padding, Paragraph, Widget};
use serde::{Deserialize, Serialize};
use unicode_width::UnicodeWidthStr;

use super::theme::{ACCENT, ERROR, MUTED, USAGE_COST, USAGE_DIM, USAGE_METER, WARNING};
use crate::llm::{Price, Usage};
use crate::session::ContextInfo;

/// Blank cells between columns in the hover breakdown card
const GAP: &str = "  ";
pub const WEB_REQUEST_USD: f64 = 0.00075;
/// Cap long custom model names in the breakdown card so the columns stay compact
const MAX_MODEL_WIDTH: usize = 26;

/// One model's accumulated usage and list prices for this session.
/// Plain data so the widget doesn't depend on the model table's Model type
pub struct ModelUsage<'a> {
    /// Display name shown when more than one model was used, e.g. "claude-opus-5-5"
    pub name: &'a str,
    pub usage: Usage,
    pub price: Price,
}

/// Which summary the border label shows; persists for the session
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageView {
    #[default]
    Tokens,
    Cost,
}

impl UsageView {
    pub fn toggle(self) -> Self {
        match self {
            UsageView::Tokens => UsageView::Cost,
            UsageView::Cost => UsageView::Tokens,
        }
    }
}

/// `680k`, `1.2M`: for a line that only gives an idea
pub fn format_short(tokens: u64) -> String {
    match tokens {
        0..1_000 => tokens.to_string(),
        1_000..9_950 => format!("{:.1}k", tokens as f64 / 1e3),
        9_950..999_500 => format!("{:.0}k", tokens as f64 / 1e3),
        _ => format!("{:.1}M", tokens as f64 / 1e6),
    }
}

/// Estimated USD cost for one bucket, one model or the whole session
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Cost {
    /// Every non-zero token bucket had a known price
    Exact(f64),
    /// At least one non-zero bucket had a price (summed here) and at least one did not
    Partial(f64),
    /// No non-zero bucket had a known price
    Unknown,
}

/// The usage meter on the input box's top border. Remembers its view, drawn area, hover and press state
#[derive(Default)]
pub struct UsageMeter {
    pub view: UsageView,
    /// Billable DeepSeek requests across all models, separate from token counts.
    pub web_requests: u64,
    /// What the thread takes of the context window. None: no message yet, or the session is an older capy's
    pub context: Option<ContextInfo>,
    /// Where the meter was last drawn; empty when hidden (no usage yet, narrow terminal, or panel up)
    area: Rect,
    /// The mouse is over the meter
    hovered: bool,
    /// The left button was pressed on the meter; only toggles if released on the meter too
    pressed: bool,
}

impl UsageMeter {
    /// Whether the mouse is over the meter. Used for the hand pointer and to keep top-border resize out of its way
    pub fn contains(&self, pos: Position) -> bool {
        self.area.contains(pos)
    }

    /// Whether a click started on the meter and hasn't been released yet
    pub fn is_pressed(&self) -> bool {
        self.pressed
    }

    /// Handle a mouse event. Returns true when a click toggled the view
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> bool {
        let pos = Position::new(mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::Moved => {
                self.hovered = self.contains(pos);
                false
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.pressed = self.contains(pos);
                false
            }
            MouseEventKind::Up(MouseButton::Left)
                if std::mem::take(&mut self.pressed) && self.contains(pos) =>
            {
                self.view = self.view.toggle();
                true
            }
            _ => false,
        }
    }

    /// The input box is hidden (the approval panel took its place): clear hit state, keep the chosen view
    pub fn hide(&mut self) {
        self.area = Rect::default();
        self.hovered = false;
        self.pressed = false;
    }

    /// What it says, the longest form first, with one blank cell on each side so it reads clearly against the border
    /// and is easier to click. Empty when there is nothing to show
    fn labels(&self, models: &[ModelUsage<'_>]) -> Vec<Line<'static>> {
        let total_tokens = sum_usage(models).total();
        if total_tokens == 0 && self.web_requests == 0 {
            return Vec::new();
        }
        let (label, color) = match self.view {
            UsageView::Tokens => (format_tokens(total_tokens), USAGE_METER),
            UsageView::Cost => {
                let cost = total_cost(models, self.web_requests);
                (format_cost(cost), USAGE_COST)
            }
        };
        let style = |style: Style| match self.hovered {
            true => Style::new().fg(ACCENT).bold(),
            false => style,
        };
        let quiet = style(Style::new().fg(color));
        let Some((full, color)) = self.context.as_ref().and_then(fullness) else {
            return vec![Line::styled(format!(" {label} "), quiet)];
        };
        let full = Span::styled(full, style(Style::new().fg(color).bold()));
        let edge = || Span::styled(" ", quiet);
        vec![
            Line::from(vec![
                edge(),
                full.clone(),
                Span::styled(format!(" · {label}"), quiet),
                edge(),
            ]),
            Line::from(vec![edge(), full, edge()]),
        ]
    }

    /// The cells it takes in each of its forms, the longest first; empty when there is nothing to show
    pub fn widths(&self, models: &[ModelUsage<'_>]) -> Vec<u16> {
        let labels = self.labels(models);
        labels.iter().map(|label| label.width() as u16).collect()
    }

    /// Draw on the input box's top border row, right-aligned.
    /// border is the available slice (already clear of the corners and any "thinking" text on the left).
    /// Before the first usage arrives, or when there isn't enough room, nothing is drawn
    pub fn render(&mut self, models: &[ModelUsage<'_>], border: Rect, buf: &mut Buffer) {
        let mut labels = self.labels(models).into_iter();
        let Some(label) = labels.find(|label| label.width() <= border.width.into()) else {
            self.area = Rect::default();
            return;
        };
        let width = label.width() as u16;
        self.area = Rect::new(border.right() - width, border.y, width, 1);
        label.render(self.area, buf);
    }

    /// While hovered, draw the breakdown card above the input box (in the message area).
    /// above is the input box's top row
    pub fn render_tooltip(
        &self,
        models: &[ModelUsage<'_>],
        screen: Rect,
        above: u16,
        buf: &mut Buffer,
    ) {
        if !self.hovered || self.area.is_empty() {
            return;
        }
        let used: Vec<&ModelUsage<'_>> = models.iter().filter(|m| !m.usage.is_empty()).collect();
        if used.is_empty() && self.web_requests == 0 {
            return;
        }

        let totals = sum_usage(models);
        let session_cost = total_cost(models, self.web_requests);
        let show_models = used.len() > 1;

        let model_rows: Vec<(String, String, String)> = if show_models {
            used.iter()
                .map(|m| {
                    (
                        fit(m.name, MAX_MODEL_WIDTH),
                        format_count(m.usage.total()),
                        format_cost(model_cost(m.usage, m.price)),
                    )
                })
                .collect()
        } else {
            Vec::new()
        };

        let mut category_rows = vec![
            (
                "input",
                format_count(totals.input),
                format_cost(bucket_cost(models, |u| u.input, |p| p.input)),
            ),
            (
                "cache write",
                format_count(totals.cache_write),
                format_cost(bucket_cost(models, |u| u.cache_write, |p| p.cache_write)),
            ),
            (
                "cache read",
                format_count(totals.cache_read),
                format_cost(bucket_cost(models, |u| u.cache_read, |p| p.cache_read)),
            ),
            (
                "output",
                format_count(totals.output),
                format_cost(bucket_cost(models, |u| u.output, |p| p.output)),
            ),
        ];
        if self.web_requests > 0 {
            category_rows.push((
                "web calls",
                format_count(self.web_requests),
                format_usd(self.web_requests as f64 * WEB_REQUEST_USD),
            ));
        }
        let total_row = (
            "total",
            format_count(totals.total()),
            format_cost(session_cost),
        );

        let note = match session_cost {
            Cost::Exact(_) => "estimated from list prices",
            Cost::Partial(_) => "partial · estimated from list prices",
            Cost::Unknown => "no list prices configured",
        };
        let title = " Session usage ";
        let hint = match self.view {
            UsageView::Tokens => " click for cost ",
            UsageView::Cost => " click for tokens ",
        };

        // Compute column widths across all rows so every table section lines up cleanly
        let label_width = model_rows
            .iter()
            .map(|(l, _, _)| l.width())
            .chain(category_rows.iter().map(|(l, _, _)| l.width()))
            .chain([total_row.0.width()])
            .max()
            .unwrap_or(0);
        let count_width = model_rows
            .iter()
            .map(|(_, c, _)| c.width())
            .chain(category_rows.iter().map(|(_, c, _)| c.width()))
            .chain([total_row.1.width()])
            .max()
            .unwrap_or(0);
        let cost_width = model_rows
            .iter()
            .map(|(_, _, p)| p.width())
            .chain(category_rows.iter().map(|(_, _, p)| p.width()))
            .chain([total_row.2.width()])
            .max()
            .unwrap_or(0);

        let context = self.context.as_ref().map(context_line);
        let table_width = label_width + GAP.len() + count_width + GAP.len() + cost_width;
        let inner_width = table_width
            .max(note.width())
            .max(context.as_ref().map_or(0, |line| line.width()))
            .max(title.width())
            .max(hint.width());
        // Spread any extra width (from the footnote or border titles) into the label column so counts/costs stay right-aligned
        let padded_label_width = label_width + inner_width.saturating_sub(table_width);

        let dim = Style::new().fg(USAGE_DIM);
        let cost_style = Style::new().fg(USAGE_COST);
        let separator = Line::from(Span::styled(
            "─".repeat(inner_width),
            Style::new().fg(MUTED),
        ));

        let row_line = |label: &str,
                        count: &str,
                        cost: &str,
                        label_style: Style,
                        count_style: Style,
                        price_style: Style| {
            Line::from(vec![
                Span::styled(pad_right(label, padded_label_width), label_style),
                Span::raw(GAP),
                Span::styled(pad_left(count, count_width), count_style),
                Span::raw(GAP),
                Span::styled(
                    pad_left(cost, cost_width),
                    if cost == "—" { dim } else { price_style },
                ),
            ])
        };

        let mut lines = Vec::new();
        if let Some(context) = context {
            lines.push(Line::raw(context));
            lines.push(separator.clone());
        }
        if show_models {
            for (name, count, cost) in &model_rows {
                lines.push(row_line(name, count, cost, Style::new(), dim, cost_style));
            }
            lines.push(separator.clone());
        }
        for (label, count, cost) in &category_rows {
            lines.push(row_line(label, count, cost, dim, Style::new(), cost_style));
        }
        lines.push(separator);
        lines.push(row_line(
            total_row.0,
            &total_row.1,
            &total_row.2,
            Style::new().bold(),
            Style::new().bold(),
            cost_style.bold(),
        ));
        lines.push(Line::from(Span::styled(
            note,
            dim.add_modifier(Modifier::DIM),
        )));

        // Card size: 2 border rows + content lines; 2 border cols + 2 padding cols + inner_width
        let width = (inner_width as u16 + 4).min(screen.width);
        let height = lines.len() as u16 + 2;
        let room = above.saturating_sub(screen.y);
        if room < height || width == 0 {
            return;
        }
        // Prefer a one-row gap above the input box; sit right above it when vertical room is tight
        let y = if room > height {
            above - height - 1
        } else {
            above - height
        };
        let x = self
            .area
            .right()
            .saturating_sub(width)
            .max(screen.x)
            .min(screen.right() - width);

        // Draw onto a scratch canvas first, then copy onto the screen buffer (like Toast)
        let card_area = Rect::new(0, 0, width, height);
        let mut card = Buffer::empty(card_area);
        Paragraph::new(lines)
            .block(
                Block::bordered()
                    .border_type(BorderType::Rounded)
                    .border_style(Style::new().fg(MUTED))
                    .title(Span::styled(title, Style::new().fg(USAGE_COST).bold()))
                    .title_bottom(
                        Line::from(Span::styled(hint, Style::new().fg(MUTED))).right_aligned(),
                    )
                    .padding(Padding::horizontal(1)),
            )
            .render(card_area, &mut card);
        for pos in card_area.positions() {
            let target = Position::new(x + pos.x, y + pos.y);
            if !screen.contains(target) {
                continue;
            }
            let mut cell = card[pos].clone();
            if target.x + cell.symbol().width() as u16 > screen.right() {
                cell.set_symbol(" ");
            }
            buf[target] = cell;
        }
    }
}

/// Without a trigger of its own the meter is red from here, and yellow this many points before
const FULL: u8 = 80;
const NEARLY: u8 = 20;

/// How full the window is, and in which colour. None when its size isn't known
fn fullness(context: &ContextInfo) -> Option<(String, Color)> {
    let window = context.window.filter(|&window| window > 0)?;
    let percent = context.used.saturating_mul(100) / window;
    let full = u64::from(context.at.unwrap_or(FULL));
    let color = match percent {
        p if p >= full => ERROR,
        p if p + u64::from(NEARLY) >= full => WARNING,
        _ => USAGE_METER,
    };
    let about = if context.estimated { "~" } else { "" };
    Some((format!("{about}{percent}%"), color))
}

/// The card's first line: `context 412,000 of 1,000,000 · compacts at 80%`
fn context_line(context: &ContextInfo) -> String {
    let about = if context.estimated { "~" } else { "" };
    let used = format_count(context.used);
    let window = match context.window {
        Some(window) => format!(" of {}", format_count(window)),
        None => " · window unknown".into(),
    };
    let at = match (context.window, context.at) {
        (Some(_), Some(at)) => format!(" · compacts at {at}%"),
        _ => String::new(),
    };
    format!("context {about}{used}{window}{at}")
}

/// Sum token counts across all models in the session
pub fn sum_usage(models: &[ModelUsage<'_>]) -> Usage {
    let mut total = Usage::default();
    for m in models {
        total.add(m.usage);
    }
    total
}

/// Estimated cost for one model across all four token buckets.
/// Zero-token buckets don't affect known/unknown status (e.g. DeepSeek has no cache_write price and 0 cache_write tokens)
pub fn model_cost(usage: Usage, price: Price) -> Cost {
    let buckets = [
        (usage.input, price.input),
        (usage.cache_write, price.cache_write),
        (usage.cache_read, price.cache_read),
        (usage.output, price.output),
    ];
    let mut known = 0.0;
    let mut any_known = false;
    let mut any_unknown = false;
    for (tokens, rate) in buckets {
        if tokens == 0 {
            continue;
        }
        match rate {
            Some(r) => {
                known += (tokens as f64) * r / 1_000_000.0;
                any_known = true;
            }
            None => any_unknown = true,
        }
    }
    match (any_known, any_unknown) {
        (_, false) => Cost::Exact(known),
        (true, true) => Cost::Partial(known),
        (false, true) => Cost::Unknown,
    }
}

/// Estimated total cost across all models used in the session
pub fn total_cost(models: &[ModelUsage<'_>], web_requests: u64) -> Cost {
    let mut known = web_requests as f64 * WEB_REQUEST_USD;
    let mut any_known = web_requests > 0;
    let mut any_unknown = false;
    for m in models {
        if m.usage.is_empty() {
            continue;
        }
        match model_cost(m.usage, m.price) {
            Cost::Exact(usd) => {
                known += usd;
                any_known = true;
            }
            Cost::Partial(usd) => {
                known += usd;
                any_known = true;
                any_unknown = true;
            }
            Cost::Unknown => any_unknown = true,
        }
    }
    match (any_known, any_unknown) {
        (_, false) => Cost::Exact(known),
        (true, true) => Cost::Partial(known),
        (false, true) => Cost::Unknown,
    }
}

/// Estimated cost for one token category summed across all models
fn bucket_cost(
    models: &[ModelUsage<'_>],
    tokens_of: fn(Usage) -> u64,
    rate_of: fn(Price) -> Option<f64>,
) -> Cost {
    let mut known = 0.0;
    let mut any_known = false;
    let mut any_unknown = false;
    let mut any_rate_defined = false;
    for m in models {
        let tokens = tokens_of(m.usage);
        let rate = rate_of(m.price);
        if tokens == 0 {
            any_rate_defined |= rate.is_some();
            continue;
        }
        match rate {
            Some(r) => {
                known += (tokens as f64) * r / 1_000_000.0;
                any_known = true;
            }
            None => any_unknown = true,
        }
    }
    if any_unknown {
        if any_known {
            Cost::Partial(known)
        } else {
            Cost::Unknown
        }
    } else if any_known || any_rate_defined {
        Cost::Exact(known)
    } else {
        Cost::Unknown
    }
}

/// Compact token summary for the border label: `950 tokens`, `48.2k tokens`, `1.2M tokens`
pub fn format_tokens(n: u64) -> String {
    if n == 1 {
        "1 token".into()
    } else if n < 1_000 {
        format!("{n} tokens")
    } else if n < 999_950 {
        format!("{:.1}k tokens", n as f64 / 1_000.0)
    } else if n < 999_950_000 {
        format!("{:.1}M tokens", n as f64 / 1_000_000.0)
    } else {
        format!("{:.1}B tokens", n as f64 / 1_000_000_000.0)
    }
}

/// Format a USD amount: two decimals for $0.01+, three for $0.001..$0.01, four for smaller amounts
pub fn format_usd(usd: f64) -> String {
    if usd <= 0.0 {
        "$0.00".into()
    } else if usd >= 0.009_5 {
        format!("${usd:.2}")
    } else if usd >= 0.000_95 {
        format!("${usd:.3}")
    } else if usd >= 0.000_05 {
        format!("${usd:.4}")
    } else {
        "<$0.0001".into()
    }
}

/// Format a Cost: `$0.42`, `$0.42+` when partial, or `—` when unknown
pub fn format_cost(cost: Cost) -> String {
    match cost {
        Cost::Exact(usd) => format_usd(usd),
        Cost::Partial(usd) => format!("{}+", format_usd(usd)),
        Cost::Unknown => "—".into(),
    }
}

/// Format an exact token count with thousands separators, e.g. `48,200`
pub fn format_count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn pad_right(text: &str, width: usize) -> String {
    format!("{text}{}", " ".repeat(width.saturating_sub(text.width())))
}

fn pad_left(text: &str, width: usize) -> String {
    format!("{}{text}", " ".repeat(width.saturating_sub(text.width())))
}

fn fit(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    let mut cut = String::new();
    for ch in text.chars() {
        if cut.width() + ch.to_string().width() + 1 > width {
            break;
        }
        cut.push(ch);
    }
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::KeyModifiers;

    const OPUS_PRICE: Price = Price {
        input: Some(4.0),
        output: Some(20.0),
        cache_read: Some(0.20),
        cache_write: Some(5.0),
    };

    const FLASH_PRICE: Price = Price {
        input: Some(0.30),
        output: Some(1.20),
        cache_read: Some(0.006),
        cache_write: None,
    };

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn rows(buf: &Buffer, area: Rect) -> Vec<String> {
        (area.y..area.bottom())
            .map(|y| {
                (area.x..area.right())
                    .map(|x| buf[(x, y)].symbol())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn token_and_cost_formatting() {
        assert_eq!(format_tokens(0), "0 tokens");
        assert_eq!(format_tokens(1), "1 token");
        assert_eq!(format_tokens(950), "950 tokens");
        assert_eq!(format_tokens(1_000), "1.0k tokens");
        assert_eq!(format_tokens(48_200), "48.2k tokens");
        assert_eq!(format_tokens(999_949), "999.9k tokens");
        assert_eq!(format_tokens(999_950), "1.0M tokens");
        assert_eq!(format_tokens(1_200_000), "1.2M tokens");

        assert_eq!(format_usd(0.0), "$0.00");
        assert_eq!(format_usd(0.000_03), "<$0.0001");
        assert_eq!(format_usd(0.000_4), "$0.0004");
        assert_eq!(format_usd(0.004), "$0.004");
        assert_eq!(format_usd(0.42), "$0.42");
        assert_eq!(format_usd(12.30), "$12.30");

        assert_eq!(format_cost(Cost::Exact(0.42)), "$0.42");
        assert_eq!(format_cost(Cost::Partial(0.42)), "$0.42+");
        assert_eq!(format_cost(Cost::Unknown), "—");

        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(950), "950");
        assert_eq!(format_count(48_200), "48,200");
        assert_eq!(format_count(1_234_567), "1,234,567");
    }

    #[test]
    fn cost_math_including_cache_and_unknown_prices() {
        // Opus: 100k input ($0.40) + 20k cache write ($0.10) + 500k cache read ($0.10) + 10k output ($0.20) = $0.80
        let opus_usage = Usage {
            input: 100_000,
            cache_write: 20_000,
            cache_read: 500_000,
            output: 10_000,
        };
        match model_cost(opus_usage, OPUS_PRICE) {
            Cost::Exact(usd) => assert!((usd - 0.80).abs() < 1e-9, "{usd}"),
            other => panic!("expected exact cost, got {other:?}"),
        }

        // DeepSeek has no cache_write price, but 0 cache_write tokens -> still exact
        let flash_usage = Usage {
            input: 10_000,      // $0.003
            cache_read: 50_000, // $0.0003
            cache_write: 0,
            output: 5_000, // $0.006
        };
        match model_cost(flash_usage, FLASH_PRICE) {
            Cost::Exact(usd) => assert!((usd - 0.0093).abs() < 1e-9, "{usd}"),
            other => panic!("expected exact cost, got {other:?}"),
        }

        // Unpriced model -> Unknown
        let custom_usage = Usage {
            input: 5_000,
            output: 1_000,
            ..Usage::default()
        };
        assert_eq!(model_cost(custom_usage, Price::default()), Cost::Unknown);

        // Partially priced model -> Partial
        let partial_price = Price {
            input: Some(2.0),
            output: None,
            cache_read: None,
            cache_write: None,
        };
        match model_cost(custom_usage, partial_price) {
            Cost::Partial(usd) => assert!((usd - 0.01).abs() < 1e-9, "{usd}"),
            other => panic!("expected partial cost, got {other:?}"),
        }

        // Mixed session: priced model + unpriced model -> Partial total
        let models = [
            ModelUsage {
                name: "claude-opus-5-5",
                usage: opus_usage,
                price: OPUS_PRICE,
            },
            ModelUsage {
                name: "custom/local",
                usage: custom_usage,
                price: Price::default(),
            },
        ];
        assert_eq!(total_cost(&[], 2), Cost::Exact(0.0015));
        assert_eq!(total_cost(&models[1..], 1), Cost::Partial(0.00075));
        assert_eq!(total_cost(&models[..1], 1), Cost::Exact(0.80 + 0.00075));
        match total_cost(&models, 0) {
            Cost::Partial(usd) => assert!((usd - 0.80).abs() < 1e-9, "{usd}"),
            other => panic!("expected partial total, got {other:?}"),
        }
    }

    #[test]
    fn empty_session_draws_nothing_and_narrow_border_hides() {
        let mut meter = UsageMeter::default();
        let screen = Rect::new(0, 0, 80, 24);
        let border = Rect::new(2, 19, 76, 1);
        let mut buf = Buffer::empty(screen);
        meter.render(&[], border, &mut buf);
        assert!(meter.area.is_empty());

        let models = [ModelUsage {
            name: "claude-opus-5-5",
            usage: Usage {
                input: 48_200,
                ..Usage::default()
            },
            price: OPUS_PRICE,
        }];
        // " 48.2k tokens " needs 14 cells; 13 cells hides it cleanly
        meter.render(&models, Rect::new(2, 19, 13, 1), &mut buf);
        assert!(meter.area.is_empty());
        meter.render(&models, Rect::new(2, 19, 14, 1), &mut buf);
        assert_eq!(meter.area, Rect::new(2, 19, 14, 1));
    }

    fn context(used: u64, window: Option<u64>, at: Option<u8>) -> ContextInfo {
        ContextInfo {
            used,
            estimated: false,
            window,
            at,
        }
    }

    #[test]
    fn the_percentage_changes_colour_towards_the_trigger() {
        let of = |used, at| fullness(&context(used, Some(1_000), at)).unwrap();
        for (used, at, text, color) in [
            (0, Some(80), "0%", USAGE_METER),
            (599, Some(80), "59%", USAGE_METER),
            (600, Some(80), "60%", WARNING),
            (799, Some(80), "79%", WARNING),
            (800, Some(80), "80%", ERROR),
            (1_200, Some(80), "120%", ERROR),
            (300, Some(50), "30%", WARNING),
            (500, Some(50), "50%", ERROR),
            // Small triggers have no room for a quiet part
            (0, Some(10), "0%", WARNING),
            (590, None, "59%", USAGE_METER),
            (800, None, "80%", ERROR),
        ] {
            assert_eq!(of(used, at), (text.to_string(), color), "{used} at {at:?}");
        }
        assert_eq!(fullness(&context(5, None, Some(80))), None);
        let estimated = ContextInfo {
            estimated: true,
            ..context(41, Some(1_000), None)
        };
        assert_eq!(fullness(&estimated).unwrap().0, "~4%");
    }

    #[test]
    fn the_percentage_stands_before_the_count_and_outlasts_it() {
        let mut meter = UsageMeter {
            context: Some(context(680_000, Some(1_000_000), Some(80))),
            ..UsageMeter::default()
        };
        let models = [ModelUsage {
            name: "claude-opus-5-5",
            usage: Usage {
                input: 2_400_000,
                ..Usage::default()
            },
            price: OPUS_PRICE,
        }];
        let screen = Rect::new(0, 0, 80, 24);
        let mut buf = Buffer::empty(screen);
        meter.render(&models, Rect::new(2, 19, 76, 1), &mut buf);
        let row = rows(&buf, screen)[19].clone();
        assert!(row.contains(" 68% · 2.4M tokens "), "{row}");
        let at = meter.area.x + 1;
        assert_eq!(buf[(at, 19)].fg, WARNING);
        assert!(buf[(at, 19)].modifier.contains(Modifier::BOLD));
        assert_eq!(buf[(at + 4, 19)].fg, USAGE_METER);

        // The card says it in tokens
        for (window, at, line) in [
            (
                Some(1_000_000),
                Some(80),
                "context 680,000 of 1,000,000 · compacts at 80%",
            ),
            (Some(1_000_000), None, "context 680,000 of 1,000,000 "),
            (None, None, "context 680,000 · window unknown"),
        ] {
            meter.context = Some(context(680_000, window, at));
            let mut buf = Buffer::empty(screen);
            meter.render(&models, Rect::new(2, 19, 76, 1), &mut buf);
            let x = meter.area.x + 1;
            meter.handle_mouse(mouse(MouseEventKind::Moved, x, 19));
            meter.render_tooltip(&models, screen, 19, &mut buf);
            let text = rows(&buf, screen).join("\n");
            assert!(text.contains(line), "{text}");
        }

        // A click still changes the other part only
        meter.context = Some(context(680_000, Some(1_000_000), None));
        meter.view = UsageView::Cost;
        let mut buf = Buffer::empty(screen);
        meter.render(&models, Rect::new(2, 19, 76, 1), &mut buf);
        assert!(rows(&buf, screen)[19].contains(" 68% · $9.60 "));

        let mut buf = Buffer::empty(screen);
        meter.render(&models, Rect::new(2, 19, 10, 1), &mut buf);
        assert_eq!(rows(&buf, screen)[19].trim(), "68%");
        assert_eq!(meter.area.width, 5);
        meter.render(&models, Rect::new(2, 19, 4, 1), &mut buf);
        assert!(meter.area.is_empty());
    }

    #[test]
    fn click_toggles_view_and_hide_preserves_choice() {
        let mut meter = UsageMeter::default();
        let screen = Rect::new(0, 0, 80, 24);
        let border = Rect::new(2, 19, 76, 1);
        let models = [ModelUsage {
            name: "claude-opus-5-5",
            usage: Usage {
                input: 100_000,
                output: 1_000,
                ..Usage::default()
            },
            price: OPUS_PRICE,
        }];
        let mut buf = Buffer::empty(screen);
        meter.render(&models, border, &mut buf);
        assert!(rows(&buf, screen)[19].contains(" 101.0k tokens "));
        let hit_x = meter.area.x + 2;

        // Press and release on the meter toggles to cost view
        assert!(!meter.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), hit_x, 19)));
        assert!(meter.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), hit_x, 19)));
        assert_eq!(meter.view, UsageView::Cost);

        // Hiding clears area/hover but preserves the chosen view for the session
        meter.hide();
        assert!(meter.area.is_empty());
        assert_eq!(meter.view, UsageView::Cost);

        let mut buf = Buffer::empty(screen);
        meter.render(&models, border, &mut buf);
        assert!(rows(&buf, screen)[19].contains(" $0.42 "));
    }

    #[test]
    fn hover_tooltip_shows_breakdown_and_multi_model_partial_state() {
        let mut meter = UsageMeter::default();
        let screen = Rect::new(0, 0, 80, 24);
        let border = Rect::new(2, 19, 76, 1);
        let models = [
            ModelUsage {
                name: "claude-opus-5-5",
                usage: Usage {
                    input: 10_000,
                    cache_write: 20_000,
                    cache_read: 50_000,
                    output: 5_000,
                },
                price: OPUS_PRICE,
            },
            ModelUsage {
                name: "custom/local",
                usage: Usage {
                    input: 3_000,
                    output: 1_000,
                    ..Usage::default()
                },
                price: Price::default(),
            },
        ];
        let mut buf = Buffer::empty(screen);
        meter.render(&models, border, &mut buf);
        // Not hovered: tooltip does not draw
        meter.render_tooltip(&models, screen, 19, &mut buf);
        assert!(
            !rows(&buf, screen)
                .iter()
                .any(|r| r.contains("Session usage"))
        );

        // Move onto the meter -> tooltip appears with per-model lines, breakdown, partial note
        let hit_x = meter.area.x + 2;
        meter.handle_mouse(mouse(MouseEventKind::Moved, hit_x, 19));
        meter.render_tooltip(&models, screen, 19, &mut buf);
        let text = rows(&buf, screen).join("\n");
        assert!(text.contains("Session usage"), "{text}");
        assert!(text.contains("claude-opus-5-5"), "{text}");
        assert!(text.contains("custom/local"), "{text}");
        assert!(text.contains("—"), "{text}");
        assert!(text.contains("input"), "{text}");
        assert!(text.contains("cache write"), "{text}");
        assert!(text.contains("cache read"), "{text}");
        assert!(text.contains("output"), "{text}");
        assert!(text.contains("$0.25+"), "{text}");
        assert!(
            text.contains("partial · estimated from list prices"),
            "{text}"
        );
    }
}

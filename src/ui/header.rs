//! The header at the top of the message area ("Surfacing"), and the one-second splash that draws it at startup.
//!
//! A capybara swimming in a hot spring: a low back, a boxy head and one small ear. The waterline and the capybara are
//! one continuous rounded line, the same ╭─╮ │ ╰─╯ the input box is drawn with. The water flows up over the back,
//! the head and the ear, down the blunt nose and out again; a yuzu floats beside it. Name, version, model and directory
//! sit on the surface to the right, and the key hints are under the water.
//!
//! ```text
//!               ╭─╮         capy  v0.1.0
//!           ╭───╯ ╰────╮    claude-opus-5-5
//!    ╭──────╯       •  │    ~/github/musicq/capy
//! ┄╌─╯                 ╰─●────────────────────────────────────────────────╌╌╌╌┄┄┄┄
//!                           ↑↓ history  /model switch model  /help all keys
//! ```
//! (80 columns; row 0, above the ear, is empty)
//!
//! Nothing here is hand-drawn character by character. The outline is a polygon on the cell grid (HEAD) that runs
//! through cell centres; it's clipped at the waterline, and each cell's character comes from which neighbours the
//! line connects it to (up/down/left/right → ─ │ ╭ ╮ ╰ ╯). So the frames where the capybara is still rising, and the
//! narrow-terminal version where only its ear shows, come out of the same code as the finished picture.
//!
//! The splash is 30 frames at 30 fps. Frame f is a pure function of (f, width, model, directory): lines() draws it,
//! and Splash only keeps the clock. The last frame is the static header

use std::path::Path;
use std::time::{Duration, Instant};

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

use crate::ui::theme::{BUBBLE, CAPY, WATER, YUZU};

/// Frames per second of the splash
pub const FPS: u32 = 30;
/// Frames in the splash: one second
pub const FRAMES: u8 = 30;
/// The last frame, which is also the static header
pub const LAST_FRAME: u8 = FRAMES - 1;
/// How long one frame is shown
pub const FRAME_TIME: Duration = Duration::from_nanos(1_000_000_000 / FPS as u64);

type Hints = &'static [(&'static str, &'static str)];

/// The hint line, as (key, what it does), and how wide it is with the 2-space gaps: the first that fits is shown. The
/// keys match the real bindings: Up/Down recall earlier inputs, /model opens the model page
const HINTS: [(Hints, i32); 3] = [
    (
        &[
            ("↑↓", "history"),
            ("/model", "switch model"),
            ("/help", "all keys"),
        ],
        47,
    ),
    (&[("↑↓", "history"), ("/model", ""), ("/help", "")], 25),
    (&[("↑↓", "history"), ("/help", "")], 17),
];

/// The outline, in cells relative to the capybara's own corner: x = column, y = row, y = 0 is the tip of the ear.
/// Walking along it: up the back of the back (x 0), along the back, up to the head (x 7), the ear (x 11-13), along the top
/// of the head and down the nose (x 18). The two ends are far below the water and get clipped there
const HEAD: [(i32, i32); 10] = [
    (0, 9),
    (0, 2),
    (7, 2),
    (7, 1),
    (11, 1),
    (11, 0),
    (13, 0),
    (13, 1),
    (18, 1),
    (18, 9),
];
/// Where the eye is, in the same coordinates: under the top of the head, a little in front of the ear
const EYE: (i32, i32) = (15, 2);
/// Columns of the back's end (where it leaves the water) and of the nose, and of the ear's left edge
const HEAD_LEFT: i32 = 0;
const HEAD_RIGHT: i32 = 18;
const EAR_X: i32 = 11;

/// What the header shows. Built by the App every loop round; the message area only redoes its layout when it changes
#[derive(Clone, Debug, PartialEq)]
pub struct Header {
    /// The current model's id: it follows /model
    pub model: String,
    /// The working directory, with the home directory shown as ~
    pub dir: String,
    /// The thread's short id once it is saved, shown dimmed after the version
    pub thread: Option<String>,
    /// Which splash frame to draw; LAST_FRAME is the finished header
    pub frame: u8,
}

impl Header {
    /// The header drawn for this width, as plain styled lines. Every line is decoration: none of it is selectable
    pub fn lines(&self, width: u16) -> Vec<Line<'static>> {
        scene(self, i32::from(width)).into_lines()
    }
}

/// How many rows the header takes at this width (without the empty line after it)
pub fn height(width: u16) -> u16 {
    Layout::new(i32::from(width)).height as u16
}

/// The working directory as shown: the home directory becomes ~ (only a whole path component: /home/me2 stays as is)
pub fn tilde(dir: &Path, home: Option<&Path>) -> String {
    match home
        .filter(|home| !home.as_os_str().is_empty())
        .map(|home| dir.strip_prefix(home))
    {
        Some(Ok(rest)) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(Ok(rest)) => format!("~/{}", rest.display()),
        _ => dir.display().to_string(),
    }
}

/// The directory for the header: like tilde, but when the home directory is spelled differently from the working
/// directory (a symlink: /tmp vs /private/tmp on macOS), the home's real path is tried too
pub fn shown_dir(dir: &Path, home: Option<&Path>) -> String {
    let shown = tilde(dir, home);
    if shown.starts_with('~') {
        return shown;
    }
    match home.and_then(|home| home.canonicalize().ok()) {
        Some(real) => tilde(dir, Some(&real)),
        None => shown,
    }
}

/// Whether to play the splash, from the CAPY_NO_SPLASH environment variable: any non-empty value turns it off.
/// Takes the value rather than reading the environment, so tests don't have to change the process environment
pub fn splash_wanted(no_splash: Option<std::ffi::OsString>) -> bool {
    no_splash.is_none_or(|value| value.is_empty())
}

/// The splash's clock. It's started by the event loop right before the first draw, not when the app is built,
/// so loading and terminal setup don't eat into the animation
pub struct Splash {
    start: Option<Instant>,
    /// Reached the last frame, skipped by a key or mouse event, or never played
    finished: bool,
}

impl Splash {
    /// play = false: the header is shown finished straight away
    pub fn new(play: bool) -> Self {
        Splash {
            start: None,
            finished: !play,
        }
    }

    /// Start the clock (once; later calls do nothing)
    pub fn start(&mut self) {
        if !self.finished {
            self.start.get_or_insert_with(Instant::now);
        }
    }

    /// The frame to draw now: the first one until the clock is started
    pub fn frame(&mut self) -> u8 {
        if self.finished {
            return LAST_FRAME;
        }
        let Some(start) = self.start else {
            return 0;
        };
        let frame = frame_at(start.elapsed());
        if frame == LAST_FRAME {
            self.finished = true;
        }
        frame
    }

    /// How long until the next frame is due. None once it's finished (or not started), so the event loop can sleep
    pub fn next_frame(&self) -> Option<Duration> {
        if self.finished {
            return None;
        }
        let start = self.start?;
        let elapsed = start.elapsed();
        let next = FRAME_TIME * (u32::from(frame_at(elapsed)) + 1);
        Some(next.saturating_sub(elapsed))
    }

    /// Jump to the finished header (any key or mouse event, or a terminal too short to show it)
    pub fn skip(&mut self) {
        self.finished = true;
    }

    pub fn is_playing(&self) -> bool {
        !self.finished
    }
}

/// Which frame is due this long after the splash started
pub fn frame_at(elapsed: Duration) -> u8 {
    let frame = elapsed.as_nanos() / FRAME_TIME.as_nanos();
    frame.min(u128::from(LAST_FRAME)) as u8
}

// ===================== layout =====================

/// Where everything goes at a given width. Two arrangements:
/// - 44 columns and up: the capybara on the left, text from column 26, hints under the water (shorter below 74)
/// - narrower: the capybara ducks under and only its ear pokes out of the line near the right edge; text on the left
struct Layout {
    width: i32,
    height: i32,
    compact: bool,
    /// Column of the capybara's local x = 0
    ox: i32,
    /// The waterline's row
    water: i32,
    /// Column where the text starts, and how many columns it may use
    text_x: i32,
    room: i32,
    yuzu_x: i32,
    hints: Option<&'static [(&'static str, &'static str)]>,
    /// How many cells at each end of the waterline fade out (╌ then ┄)
    fade_left: i32,
    fade_right: i32,
}

/// Rows of the text: name and version, model, directory; the hints go under the water
const NAME_ROW: i32 = 1;
const MODEL_ROW: i32 = 2;
const DIR_ROW: i32 = 3;
const HINT_ROW: i32 = 5;

impl Layout {
    fn new(width: i32) -> Self {
        if width >= 44 {
            let text_x = 26;
            let room = width - 1 - text_x;
            let hints = HINTS.iter().find(|(_, width)| room >= *width);
            Layout {
                width,
                height: 6,
                compact: false,
                ox: 3,
                water: 4,
                text_x,
                room,
                yuzu_x: 23,
                hints: hints.map(|(hints, _)| *hints),
                fade_left: 2,
                fade_right: if width >= 72 { 8 } else { 4 },
            }
        } else {
            let ox = width - 21;
            Layout {
                width,
                height: 5,
                compact: true,
                ox,
                water: 4,
                text_x: 1,
                // Up to 2 columns before the ear
                room: ox + EAR_X - 3,
                yuzu_x: -1,
                hints: None,
                fade_left: 2,
                fade_right: 3,
            }
        }
    }

    /// How many rows the capybara has risen above the water in this frame. It rises one row per frame from frame 8,
    /// overshoots by one row and settles back: a bob. Narrow terminals only show the ear, with a smaller bob
    fn rise(&self, frame: u8) -> i32 {
        if self.compact {
            match frame {
                0..=7 => 0,
                8 => 1,
                9 | 10 => 2,
                _ => 1,
            }
        } else {
            match frame {
                0..=7 => 0,
                8 => 1,
                9 => 2,
                10 => 3,
                11 | 12 => 4,
                _ => 3,
            }
        }
    }
}

// ===================== the cell grid =====================

/// A character cell: what's drawn and how
#[derive(Clone, Copy, PartialEq)]
struct Cell {
    ch: char,
    style: Style,
}

/// Marks the second cell of a double-width character (a CJK directory name); it draws nothing of its own
const WIDE_TAIL: char = '\0';

const BLANK: Cell = Cell {
    ch: ' ',
    style: Style::new(),
};

/// The header as a grid of cells; out-of-range writes are dropped, which is all the clipping it needs
struct Grid {
    width: i32,
    height: i32,
    cells: Vec<Cell>,
}

impl Grid {
    fn new(width: i32, height: i32) -> Self {
        Grid {
            width,
            height,
            cells: vec![BLANK; (width.max(0) * height) as usize],
        }
    }

    fn index(&self, x: i32, y: i32) -> Option<usize> {
        ((0..self.width).contains(&x) && (0..self.height).contains(&y))
            .then(|| (y * self.width + x) as usize)
    }

    fn get(&self, x: i32, y: i32) -> Option<char> {
        self.index(x, y).map(|i| self.cells[i].ch)
    }

    fn set(&mut self, x: i32, y: i32, ch: char, style: Style) {
        if let Some(i) = self.index(x, y) {
            self.cells[i] = Cell { ch, style };
        }
    }

    /// Write text from column x. A double-width character takes two cells; one that wouldn't fit is dropped
    fn put(&mut self, x: i32, y: i32, text: &str, style: Style) {
        let mut x = x;
        for ch in text.chars() {
            let w = ch.width().unwrap_or(0) as i32;
            if w == 0 {
                continue;
            }
            if x + w > self.width {
                break;
            }
            self.set(x, y, ch, style);
            if w == 2 {
                self.set(x + 1, y, WIDE_TAIL, style);
            }
            x += w;
        }
    }

    /// Rows of cells → ratatui lines, merging neighbouring cells of the same style into one span
    fn into_lines(self) -> Vec<Line<'static>> {
        self.cells
            .chunks(self.width.max(1) as usize)
            .take(self.height as usize)
            .map(|row| {
                let mut spans: Vec<Span<'static>> = Vec::new();
                let mut text = String::new();
                let mut style = Style::new();
                for cell in row.iter().filter(|cell| cell.ch != WIDE_TAIL) {
                    if cell.style != style && !text.is_empty() {
                        spans.push(Span::styled(std::mem::take(&mut text), style));
                    }
                    style = cell.style;
                    text.push(cell.ch);
                }
                if !text.is_empty() {
                    spans.push(Span::styled(text, style));
                }
                Line::from(spans)
            })
            .collect()
    }
}

// ===================== the line =====================

/// Which of a cell's four sides the line leaves through, and whether that bit of line is the capybara's
#[derive(Clone, Copy, Default)]
struct Joint {
    left: bool,
    right: bool,
    up: bool,
    down: bool,
    head: bool,
    /// The waterline's very first half cell while it's still being drawn
    tip: bool,
}

impl Joint {
    fn used(&self) -> bool {
        self.left || self.right || self.up || self.down || self.tip
    }

    fn vertical(&self) -> bool {
        self.up || self.down
    }

    /// The box-drawing character for these connections. Corners are the rounded ones, as in the input box's border
    fn ch(&self) -> char {
        match (self.up, self.left, self.right, self.down) {
            (true, true, false, false) => '╯',
            (true, false, true, false) => '╰',
            (false, true, false, true) => '╮',
            (false, false, true, true) => '╭',
            (false, true, true, false) => '─',
            (true, false, false, true) => '│',
            (false, true, false, false) => '╴',
            (false, false, true, false) => '╶',
            (true, false, false, false) => '╵',
            (false, false, false, true) => '╷',
            _ => '┼',
        }
    }
}

/// The joints of the whole grid; line segments between neighbouring cell centres are added to it
struct Joints {
    width: i32,
    height: i32,
    /// The water row: nothing below it is drawn
    water: i32,
    joints: Vec<Joint>,
}

impl Joints {
    fn at(&mut self, x: i32, y: i32) -> &mut Joint {
        &mut self.joints[(y * self.width + x) as usize]
    }

    /// A line between the centres of two neighbouring cells. Dropped when either end is below the water or off the grid
    fn segment(&mut self, (xa, ya): (i32, i32), (xb, yb): (i32, i32), head: bool) {
        if ya.max(yb) > self.water || ya.min(yb) < 0 || ya.max(yb) >= self.height {
            return;
        }
        if xa.min(xb) < 0 || xa.max(xb) >= self.width {
            return;
        }
        if xa != xb {
            let x = xa.min(xb);
            self.at(x, ya).right = true;
            self.at(x + 1, ya).left = true;
            if head {
                self.at(x, ya).head = true;
                self.at(x + 1, ya).head = true;
            }
        } else {
            let y = ya.min(yb);
            self.at(xa, y).down = true;
            self.at(xa, y + 1).up = true;
            if head {
                self.at(xa, y).head = true;
                self.at(xa, y + 1).head = true;
            }
        }
    }
}

/// Whether a point is strictly inside the outline (even-odd ray casting). Points on a cell-centre line count as outside
fn inside(poly: &[(i32, i32)], px: f64, py: f64) -> bool {
    let mut inside = false;
    let mut j = poly.len() - 1;
    for i in 0..poly.len() {
        let (xi, yi) = (f64::from(poly[i].0), f64::from(poly[i].1));
        let (xj, yj) = (f64::from(poly[j].0), f64::from(poly[j].1));
        if (yi > py) != (yj > py) && px < (xj - xi) * (py - yi) / (yj - yi) + xi {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// Draw the waterline, which runs from the left edge up to `end` (fractional while it's still being drawn), and,
/// if `rise` > 0, the capybara risen that many rows above it. The water doesn't run through the capybara's body:
/// where the outline meets the water the two join into ╯ and ╰
fn draw_line(grid: &mut Grid, layout: &Layout, rise: i32, end: f64) {
    let water = layout.water;
    let mut joints = Joints {
        width: grid.width,
        height: grid.height,
        water,
        joints: vec![Joint::default(); (grid.width.max(0) * grid.height) as usize],
    };
    // The ear's tip sits `rise` rows above the water
    let poly: Vec<(i32, i32)> = HEAD
        .iter()
        .map(|&(x, y)| (x + layout.ox, y + water - rise))
        .collect();
    let head = rise > 0;
    if head {
        for (i, &a) in poly.iter().enumerate() {
            let b = poly[(i + 1) % poly.len()];
            // Walk the edge one cell at a time
            let (dx, dy) = ((b.0 - a.0).signum(), (b.1 - a.1).signum());
            let mut p = a;
            while p != b {
                let q = (p.0 + dx, p.1 + dy);
                joints.segment(p, q, true);
                p = q;
            }
        }
    }
    let full = end.floor() as i32;
    for x in 0..full.min(layout.width) {
        if head && inside(&poly, f64::from(x) + 0.5, f64::from(water)) {
            continue;
        }
        joints.segment((x, water), (x + 1, water), false);
    }
    if full == 0 && end >= 0.5 && grid.width > 0 {
        joints.at(0, water).tip = true;
    }

    for y in 0..grid.height {
        for x in 0..grid.width {
            let joint = joints.joints[(y * grid.width + x) as usize];
            if !joint.used() {
                continue;
            }
            let on_water = y == water;
            let mut ch = joint.ch();
            if joint.tip && !joint.left && !joint.right && !joint.vertical() {
                ch = '╶';
            }
            // The capybara's colour for its outline; flat line on the water row is water, even where the top of the
            // head is level with the surface while it rises
            let color = if joint.head && (joint.vertical() || !on_water) {
                CAPY
            } else {
                WATER
            };
            // The waterline fades out at both ends instead of stopping dead: ╌ then ┄
            if on_water && !joint.vertical() && matches!(ch, '─' | '╶' | '╴') {
                if x < layout.fade_left {
                    ch = if x < (layout.fade_left + 1) / 2 {
                        '┄'
                    } else {
                        '╌'
                    };
                }
                if x > layout.width - 1 - layout.fade_right {
                    ch = if x > layout.width - 1 - (layout.fade_right + 1) / 2 {
                        '┄'
                    } else {
                        '╌'
                    };
                }
            }
            grid.set(x, y, ch, Style::new().fg(color));
        }
    }
}

/// Braille dots: (x, y) in dot units, 2 dots across and 4 down per cell. Only drawn into empty cells
fn braille(grid: &mut Grid, dots: &[(i32, i32)], style: Style) {
    // Bit of each dot within its cell, by [row][column]
    const BITS: [[u32; 2]; 4] = [[0x01, 0x08], [0x02, 0x10], [0x04, 0x20], [0x40, 0x80]];
    for &(dx, dy) in dots {
        let (x, y) = (dx.div_euclid(2), dy.div_euclid(4));
        let bit = BITS[dy.rem_euclid(4) as usize][dx.rem_euclid(2) as usize];
        let current = match grid.get(x, y) {
            Some(' ') => 0,
            Some(ch @ '\u{2800}'..='\u{28ff}') => ch as u32 - 0x2800,
            _ => continue,
        };
        if let Some(ch) = char::from_u32(0x2800 + (current | bit)) {
            grid.set(x, y, ch, style);
        }
    }
}

/// A ripple: two ~ running along the water away from x, two cells per frame, for `life` frames from frame `from`.
/// It only shows on plain stretches of line
fn ripple(grid: &mut Grid, layout: &Layout, frame: u8, (x, from, dir, life): (i32, u8, i32, u8)) {
    let Some(t) = frame.checked_sub(from).filter(|&t| t < life) else {
        return;
    };
    let at = x + dir * (1 + 2 * i32::from(t));
    for x in [at, at + dir] {
        if grid.get(x, layout.water) == Some('─') {
            grid.set(x, layout.water, '~', Style::new().fg(WATER));
        }
    }
}

/// The first n characters
fn typed(text: &str, n: i32) -> String {
    text.chars().take(n.max(0) as usize).collect()
}

/// Fit text into n columns: too long, it keeps the end and starts with … (…/musicq/capy)
pub fn fit(text: &str, n: i32) -> String {
    let n = n.max(0) as usize;
    if unicode_width::UnicodeWidthStr::width(text) <= n {
        return text.to_string();
    }
    if n == 0 {
        return String::new();
    }
    let mut tail: Vec<char> = Vec::new();
    let mut used = 1;
    for ch in text.chars().rev() {
        let w = ch.width().unwrap_or(0);
        if used + w > n {
            break;
        }
        used += w;
        tail.push(ch);
    }
    std::iter::once('…').chain(tail.into_iter().rev()).collect()
}

// ===================== the scene =====================

/// Draw frame `header.frame` at this width. Timeline (30 fps):
/// - 0-7: the waterline draws left to right like a pen stroke; 4-7: a few bubbles rise where the capybara will come up
/// - 8-13: it rises one row per frame, ear first, overshoots a row and bobs back; its eye surfaces shut.
///   ~ ripples run along the water from the nose and the back
/// - 12-24: the name types out, then the version, model, directory and hints
/// - 17: the eye opens; 21-24: a yuzu drops in and lands on the line; 25-26: one slow blink
fn scene(header: &Header, width: i32) -> Grid {
    let layout = Layout::new(width);
    let mut grid = Grid::new(width, layout.height);
    let f = header.frame.min(LAST_FRAME);
    let water = layout.water;
    let rise = layout.rise(f);

    // The line is drawn with an ease-out: fast at first, slowing as it reaches the right edge
    let end = if f >= 7 {
        f64::from(width)
    } else {
        let t = (f64::from(f) + 1.0) / 8.0;
        f64::from(width) * (1.0 - (1.0 - t).powi(3))
    };
    draw_line(&mut grid, &layout, rise, end);

    let head_left = layout.ox + HEAD_LEFT;
    let head_right = layout.ox + HEAD_RIGHT;
    let style = |color| Style::new().fg(color);

    if !layout.compact {
        // Bubbles before it surfaces, in dot units around the middle of the head
        let mid = (layout.ox + 12) * 2;
        let surface = water * 4;
        let dots: &[(i32, i32)] = match f {
            4 => &[(mid, surface - 1)],
            5 => &[(mid + 1, surface - 3), (mid - 3, surface - 1)],
            6 => &[(mid, surface - 6), (mid - 3, surface - 3)],
            7 => &[(mid - 2, surface - 6)],
            _ => &[],
        };
        braille(&mut grid, dots, style(BUBBLE));

        // The eye: shut while surfacing, opens at 17, one slow blink at 25-26
        let eye_row = EYE.1 + water - rise;
        if rise > 0 && eye_row < water {
            let open = (17..=24).contains(&f) || f >= 27;
            let eye = if open { '•' } else { '─' };
            grid.set(
                EYE.0 + layout.ox,
                eye_row,
                eye,
                style(CAPY).add_modifier(Modifier::BOLD),
            );
        }

        // Ripples where it breaks the surface: from the nose at 9 and again at 12, briefly from the back at 10
        for r in [
            (head_left, 10, -1, 2),
            (head_right, 9, 1, 5),
            (head_right, 12, 1, 4),
        ] {
            ripple(&mut grid, &layout, f, r);
        }

        // The yuzu drops in over 21-23 and lands on the line at 24, with a small ripple
        let yuzu = style(YUZU);
        match f {
            21..=23 => grid.set(layout.yuzu_x, water - 3 + i32::from(f - 21), '●', yuzu),
            24.. => {
                grid.set(layout.yuzu_x, water, '●', yuzu);
                ripple(&mut grid, &layout, f, (layout.yuzu_x, 24, -1, 2));
                ripple(&mut grid, &layout, f, (layout.yuzu_x, 24, 1, 3));
            }
            _ => {}
        }
    } else {
        let ear = layout.ox + EAR_X;
        ripple(&mut grid, &layout, f, (ear, 8, -1, 4));
        ripple(&mut grid, &layout, f, (ear + 2, 8, 1, 3));
    }

    // The text types itself out on the surface
    let f = i32::from(f);
    let (x, room) = (layout.text_x, layout.room);
    let dim = Style::new().add_modifier(Modifier::DIM);
    let name = style(CAPY).add_modifier(Modifier::BOLD);
    grid.put(x, NAME_ROW, &typed("capy", f - 11), name);
    if f >= 16 {
        let version = format!("v{}", crate::proto::VERSION);
        grid.put(x + 6, NAME_ROW, &fit(&version, room - 6), dim);
        // The thread id after the version, only when it fits whole
        let after = 6 + version.chars().count() as i32 + 2;
        if let Some(thread) = &header.thread
            && after + thread.chars().count() as i32 <= room
        {
            grid.put(x + after, NAME_ROW, thread, dim);
        }
    }
    if f >= 15 {
        grid.put(
            x,
            MODEL_ROW,
            &typed(&fit(&header.model, room), (f - 14) * 4),
            Style::new(),
        );
    }
    if f >= 17 {
        grid.put(
            x,
            DIR_ROW,
            &typed(&fit(&header.dir, room), (f - 16) * 5),
            dim,
        );
    }
    if let Some(hints) = layout.hints.filter(|_| f >= 21) {
        // Keys in the water's colour, what they do dimmed, 12 characters a frame
        let mut runs: Vec<(String, Style)> = Vec::new();
        for &(key, label) in hints {
            runs.push((key.to_string(), style(WATER)));
            if !label.is_empty() {
                runs.push((format!(" {label}"), dim));
            }
            runs.push(("  ".to_string(), Style::new()));
        }
        let mut budget = (f - 20) * 12;
        let mut at = x;
        for (text, style) in runs {
            grid.put(at, HINT_ROW, &typed(&text, budget), style);
            let len = text.chars().count() as i32;
            at += len;
            budget -= len;
            if budget <= 0 {
                break;
            }
        }
    }
    grid
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The finished header at 80 columns, exactly as in the mockup
    pub(crate) const FULL_80: [&str; 6] = [
        "",
        "              ╭─╮         capy  v0.1.0",
        "          ╭───╯ ╰────╮    claude-opus-5-5",
        "   ╭──────╯       •  │    ~/github/musicq/capy",
        "┄╌─╯                 ╰─●────────────────────────────────────────────────╌╌╌╌┄┄┄┄",
        "                          ↑↓ history  /model switch model  /help all keys",
    ];

    fn header(frame: u8) -> Header {
        Header {
            model: "claude-opus-5-5".to_string(),
            dir: "~/github/musicq/capy".to_string(),
            thread: None,
            frame,
        }
    }

    /// The header's text, trailing spaces trimmed
    pub(crate) fn text(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|line| line.to_string().trim_end().to_string())
            .collect()
    }

    fn show(frame: u8, width: u16) -> Vec<String> {
        let shown = text(&header(frame).lines(width));
        println!("frame {frame}, {width} columns:\n{}\n", shown.join("\n"));
        shown
    }

    #[test]
    fn full_width_header() {
        // At 80 columns, exactly the mockup
        assert_eq!(show(LAST_FRAME, 80), FULL_80);
        // Wider: the waterline just runs on, the rest is the same
        let wide = show(LAST_FRAME, 100);
        assert_eq!(wide[4].chars().count(), 100);
        assert!(wide[4].ends_with("────╌╌╌╌┄┄┄┄"));
        assert_eq!(wide[..4], FULL_80[..4]);
        assert_eq!(wide[5], FULL_80[5]);
    }

    #[test]
    fn the_thread_id_follows_the_version_when_it_fits() {
        let mut h = header(LAST_FRAME);
        h.thread = Some("0193a5b2".to_string());
        let rows = show_header(&h, 80);
        assert_eq!(rows[1], "              ╭─╮         capy  v0.1.0  0193a5b2");
        assert_eq!(rows[2..], FULL_80[2..]);
        // Where it doesn't fit it is left out rather than cut
        let mut left_out = false;
        for width in 10..60 {
            let text = show_header(&h, width).join("\n");
            assert_eq!(text.contains("0193"), text.contains("0193a5b2"), "{text}");
            left_out |= !text.contains("0193");
        }
        assert!(left_out);
    }

    #[test]
    fn narrower_headers() {
        // The full hints fit down to 74 columns
        assert_eq!(show(LAST_FRAME, 74)[5], FULL_80[5]);
        assert_eq!(
            show(LAST_FRAME, 73)[5],
            "                          ↑↓ history  /model  /help"
        );
        // Below that they get shorter
        assert_eq!(
            show(LAST_FRAME, 56),
            [
                "",
                "              ╭─╮         capy  v0.1.0",
                "          ╭───╯ ╰────╮    claude-opus-5-5",
                "   ╭──────╯       •  │    ~/github/musicq/capy",
                "┄╌─╯                 ╰─●────────────────────────────╌╌┄┄",
                "                          ↑↓ history  /model  /help",
            ]
        );
        assert_eq!(
            show(LAST_FRAME, 45)[5],
            "                          ↑↓ history  /help"
        );
        // From 44: still the full drawing; the directory is cut from the left
        assert_eq!(
            show(LAST_FRAME, 44),
            [
                "",
                "              ╭─╮         capy  v0.1.0",
                "          ╭───╯ ╰────╮    claude-opus-5-5",
                "   ╭──────╯       •  │    …thub/musicq/capy",
                "┄╌─╯                 ╰─●────────────────╌╌┄┄",
                "                          ↑↓ history  /help",
            ]
        );
        // Below 44 the capybara ducks: only its ear pokes out, near the right edge
        assert_eq!(
            show(LAST_FRAME, 30),
            [
                "",
                " capy  v0.1.0",
                " claude-opus-5-5",
                " …thub/musicq/capy  ╭─╮",
                "┄╌──────────────────╯ ╰────╌┄┄",
            ]
        );
        assert_eq!((height(80), height(44), height(43)), (6, 6, 5));
    }

    #[test]
    fn colours_and_styles() {
        let lines = header(LAST_FRAME).lines(80);
        let find = |row: usize, text: &str| -> Style {
            lines[row]
                .spans
                .iter()
                .find(|span| span.content.contains(text))
                .map(|span| span.style)
                .unwrap_or_else(|| panic!("no span with {text:?} on row {row}"))
        };
        assert_eq!(find(1, "capy").fg, Some(CAPY));
        assert!(find(1, "capy").add_modifier.contains(Modifier::BOLD));
        assert!(find(1, "v0.1.0").add_modifier.contains(Modifier::DIM));
        // The model uses the terminal's own foreground
        assert_eq!(find(2, "claude-opus-5-5"), Style::new());
        assert!(find(3, "~/github").add_modifier.contains(Modifier::DIM));
        assert_eq!(find(4, "●").fg, Some(YUZU));
        assert_eq!(find(4, "╯").fg, Some(CAPY));
        assert_eq!(find(4, "┄╌─").fg, Some(WATER));
        assert_eq!(find(2, "╭───╯").fg, Some(CAPY));
        assert_eq!(find(5, "/model").fg, Some(WATER));
        assert!(find(5, "switch model").add_modifier.contains(Modifier::DIM));
    }

    #[test]
    fn only_the_mockups_characters() {
        let allowed = "╭─╮│╰╯╴╶╌┄•●~ ";
        for width in [100, 80, 56, 44, 30, 12] {
            for frame in 0..FRAMES {
                for line in text(&header(frame).lines(width)) {
                    // ASCII is the text; the hint arrows and the … of a cut directory are text too
                    let other: String = line
                        .chars()
                        .filter(|&c| !c.is_ascii() && !allowed.contains(c) && !"↑↓⇧…".contains(c))
                        .filter(|c| !('\u{2800}'..='\u{28ff}').contains(c))
                        .collect();
                    assert!(
                        other.is_empty(),
                        "frame {frame}, width {width}: {other:?} in {line:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn animation_frames() {
        assert_eq!((FRAMES, FPS), (30, 30));
        // 30 frames of 33.3 ms: one second
        assert_eq!(
            FRAME_TIME * u32::from(FRAMES),
            Duration::from_nanos(999_999_990)
        );
        assert_eq!(frame_at(Duration::ZERO), 0);
        assert_eq!(frame_at(Duration::from_millis(33)), 0);
        assert_eq!(frame_at(Duration::from_millis(34)), 1);
        assert_eq!(frame_at(Duration::from_millis(500)), 15);
        assert_eq!(frame_at(Duration::from_millis(967)), LAST_FRAME);
        assert_eq!(frame_at(Duration::from_secs(5)), LAST_FRAME);

        // The first frame: the line already a third of the way across, its pen tip a half cell, nothing else
        assert_eq!(
            show(0, 80),
            ["", "", "", "", "┄╌────────────────────────╴", ""]
        );
        // Frame 8: only the ear is out of the water
        assert_eq!(
            show(8, 80)[3..5],
            [
                "              ╭─╮",
                "┄╌────────────╯ ╰───────────────────────────────────────────────────────╌╌╌╌┄┄┄┄",
            ]
        );
        // Frame 11: risen one row too far (the bob), eye still shut, a ripple running off to the right
        assert_eq!(
            show(11, 80)[..5],
            [
                "              ╭─╮",
                "          ╭───╯ ╰────╮",
                "   ╭──────╯       ─  │",
                "   │                 │",
                "┄╌─╯                 ╰────~~────────────────────────────────────────────╌╌╌╌┄┄┄┄",
            ]
        );
        // Frame 22: the yuzu is falling, two rows above the water; the hints are half typed
        let falling = show(22, 80);
        assert_eq!(falling[2], "          ╭───╯ ╰────╮ ●  claude-opus-5-5");
        assert_eq!(
            falling[5],
            "                          ↑↓ history  /model switc"
        );
        // 25-26: the blink; from 27 it's the finished header, and the last frame is exactly the static one
        assert_eq!(
            show(25, 80)[3],
            "   ╭──────╯       ─  │    ~/github/musicq/capy"
        );
        assert_eq!(show(27, 80), FULL_80);
        assert_eq!(show(LAST_FRAME, 80), FULL_80);
        assert_eq!(header(LAST_FRAME).lines(80), header(200).lines(80));
    }

    #[test]
    fn splash_clock() {
        let mut off = Splash::new(false);
        assert!(!off.is_playing());
        assert_eq!(off.frame(), LAST_FRAME);
        assert_eq!(off.next_frame(), None);

        let mut on = Splash::new(true);
        assert!(on.is_playing());
        // Not started yet: it stays on the first frame and nothing is timed
        assert_eq!(on.next_frame(), None);
        assert_eq!(on.frame(), 0);
        assert!(on.is_playing());
        on.start();
        assert_eq!(on.frame(), 0);
        assert!(on.next_frame().unwrap() <= FRAME_TIME);
        on.skip();
        assert_eq!(on.frame(), LAST_FRAME);
        assert_eq!(on.next_frame(), None);
    }

    #[test]
    fn splash_setting() {
        assert!(splash_wanted(None));
        assert!(splash_wanted(Some("".into())));
        assert!(!splash_wanted(Some("1".into())));
        assert!(!splash_wanted(Some("yes".into())));
    }

    #[test]
    fn home_becomes_tilde() {
        let home = Path::new("/home/me");
        assert_eq!(
            tilde(Path::new("/home/me/github/capy"), Some(home)),
            "~/github/capy"
        );
        assert_eq!(tilde(Path::new("/home/me"), Some(home)), "~");
        assert_eq!(tilde(Path::new("/home/me2/x"), Some(home)), "/home/me2/x");
        assert_eq!(tilde(Path::new("/srv/x"), None), "/srv/x");
        assert_eq!(tilde(Path::new("/srv/x"), Some(Path::new(""))), "/srv/x");
    }

    #[test]
    fn home_behind_a_symlink() {
        // On macOS the temp dir is behind a symlink (/var -> /private/var), and the working directory is always the real path
        let home = std::env::temp_dir().join(format!("capy-header-home-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let real = home.canonicalize().unwrap();
        assert_eq!(shown_dir(&real.join("proj"), Some(&home)), "~/proj");
        assert_eq!(shown_dir(&real.join("proj"), Some(&real)), "~/proj");
        assert_eq!(
            shown_dir(Path::new("/elsewhere"), Some(&home)),
            "/elsewhere"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn long_and_wide_text_fits() {
        assert_eq!(fit("~/github/musicq/capy", 13), "…/musicq/capy");
        assert_eq!(fit("short", 10), "short");
        assert_eq!(fit("abc", 0), "");
        // Double-width characters count as two columns
        assert_eq!(fit("~/项目/capy", 8), "…目/capy");
        let mut h = header(LAST_FRAME);
        h.dir = "~/项目/capy".to_string();
        assert_eq!(
            show_header(&h, 80)[3],
            "   ╭──────╯       •  │    ~/项目/capy"
        );
    }

    fn show_header(h: &Header, width: u16) -> Vec<String> {
        text(&h.lines(width))
    }
}

//! Text selection: map mouse positions to positions in the source text, keep the selection, extract the selected text.
//!
//! The selection stores source positions (which byte of which message), not screen coordinates, so scrolling, resizing the window
//! or new messages arriving leave it on the same characters

use std::ops::Range;
use std::time::{Duration, Instant};

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::layout::{Document, TextPos, VisualLine};

/// Where the mouse landed.
/// On a character, before / after are the positions just before and after it;
/// on decoration or blank space it snaps to the nearest content, and before == after
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hit {
    before: TextPos,
    after: TextPos,
}

impl Hit {
    fn at(pos: TextPos) -> Self {
        Hit {
            before: pos,
            after: pos,
        }
    }
}

/// Clicks closer together than this count as a multi-click (double, triple)
const MULTI_CLICK_INTERVAL: Duration = Duration::from_millis(500);

/// Besides letters and digits, these characters also count as part of a word, so a double click selects a whole path, file name
/// or version number. Same as iTerm2's default (pi copies this set too)
const WORD_JOINERS: &[char] = &['/', '-', '+', '\\', '~', '_', '.'];

/// Counts multi-clicks: clicks near the same spot with short enough gaps count as the 2nd, 3rd; the 4th starts again at 1
#[derive(Default)]
pub struct ClickCounter {
    /// Time and screen position of the last click
    last: Option<(Instant, u16, u16)>,
    count: u8,
}

impl ClickCounter {
    /// Record a click, return which click in a row this is (1, 2, 3)
    pub fn click(&mut self, column: u16, row: u16) -> u8 {
        let now = Instant::now();
        // Hands shake: one cell off left or right still counts as the same spot
        let repeat = self.last.is_some_and(|(time, c, r)| {
            now.duration_since(time) < MULTI_CLICK_INTERVAL && r == row && c.abs_diff(column) <= 1
        });
        self.count = if repeat { self.count % 3 + 1 } else { 1 };
        self.last = Some((now, column, row));
        self.count
    }
}

/// One selection: dragged from where the button went down (anchor) to the current position (focus)
pub struct Selection {
    anchor: Hit,
    focus: Hit,
    /// Not dragged since the press: just a click so far, nothing selected
    moved: bool,
}

impl Selection {
    /// Mouse pressed: start a new selection
    pub fn start(hit: Hit) -> Self {
        Selection {
            anchor: hit,
            focus: hit,
            moved: false,
        }
    }

    /// Double / triple click: select the whole word / paragraph at once, then keep dragging to extend it.
    ///
    /// The trick: treat the whole word as one "big character", so the anchor's before / after are the two ends of the word.
    /// range() needs no changes: dragging forward selects from the start of the word, dragging back to its end, and the word always stays selected
    pub fn start_unit(doc: &Document, hit: Hit, clicks: u8) -> Self {
        let unit = match clicks {
            2 => word_at(doc, hit),
            3 => paragraph_at(doc, hit),
            _ => return Self::start(hit),
        };
        Selection {
            anchor: unit,
            focus: unit,
            moved: true,
        }
    }

    /// Dragged to a new position
    pub fn extend(&mut self, hit: Hit) {
        self.focus = hit;
        self.moved = true;
    }

    /// The selected range [start, end). None when no character is selected.
    ///
    /// Dragging forward selects from before the pressed character to after the current one, dragging back the other way round,
    /// so the characters at both ends are selected, which feels like terminals and editors
    pub fn range(&self) -> Option<(TextPos, TextPos)> {
        if !self.moved {
            return None;
        }
        let (start, end) = if self.focus.before >= self.anchor.before {
            (self.anchor.before, self.focus.after)
        } else {
            (self.focus.before, self.anchor.after)
        };
        (start < end).then_some((start, end))
    }

    /// The selected byte range inside message msg, used when drawing the highlight
    pub fn range_in(&self, msg: usize) -> Option<Range<usize>> {
        let (start, end) = self.range()?;
        if msg < start.msg || msg > end.msg {
            return None;
        }
        let lo = if msg == start.msg { start.offset } else { 0 };
        let hi = if msg == end.msg {
            end.offset
        } else {
            usize::MAX
        };
        Some(lo..hi)
    }

    /// Extract the selected text. Across messages, the messages are separated by an empty line, as on screen
    pub fn text(&self, doc: &Document) -> Option<String> {
        let (start, end) = self.range()?;
        let parts: Vec<&str> = (start.msg..=end.msg)
            .filter_map(|msg| {
                let text = doc.texts.get(msg)?;
                let lo = if msg == start.msg { start.offset } else { 0 };
                let hi = if msg == end.msg {
                    end.offset
                } else {
                    text.len()
                };
                Some(&text[lo..hi])
            })
            // The selection may start right at the end of a message, which contributes an empty string
            .filter(|part| !part.is_empty())
            .collect();
        Some(parts.join("\n\n"))
    }
}

/// Where line row, column col of the layout (both from 0, col not counting the left margin) lands in the source text.
/// A row past the last line counts as the last line; returns None when the whole message area is empty
pub fn hit_test(doc: &Document, row: usize, col: usize) -> Option<Hit> {
    let row = row.min(doc.lines.len().checked_sub(1)?);
    if let Some(hit) = hit_in_line(&doc.lines[row], col) {
        return Some(hit);
    }
    // The line has no content (an empty line between messages): snap to the end of the nearest content line above,
    // or if there's none above, to the start of the nearest line below
    doc.lines[..row]
        .iter()
        .rev()
        .find_map(VisualLine::text_end)
        .or_else(|| doc.lines[row + 1..].iter().find_map(VisualLine::text_start))
        .map(Hit::at)
}

/// Double-click word selection: find the run of "word characters" around the clicked character.
/// On a space or punctuation only that one character is selected; on blank space (a snapped position) nothing is
fn word_at(doc: &Document, hit: Hit) -> Hit {
    let Some(text) = doc.texts.get(hit.before.msg) else {
        return hit;
    };
    if hit.before == hit.after {
        return hit;
    }
    let is_word = |s: &str| {
        s.chars()
            .all(|c| c.is_alphanumeric() || WORD_JOINERS.contains(&c))
    };
    // Split by Unicode rules into words, whitespace and punctuation, and find the clicked piece
    let segments: Vec<(usize, &str)> = text.split_word_bound_indices().collect();
    let Some(i) = segments
        .iter()
        .position(|(start, seg)| (*start..start + seg.len()).contains(&hit.before.offset))
    else {
        return hit;
    };
    if !is_word(segments[i].1) {
        return hit;
    }
    // Merge adjacent word pieces on both sides: paths like a/b.rs and runs of Chinese are selected as a whole
    let mut lo = i;
    while lo > 0 && is_word(segments[lo - 1].1) {
        lo -= 1;
    }
    let mut hi = i;
    while hi + 1 < segments.len() && is_word(segments[hi + 1].1) {
        hi += 1;
    }
    let pos = |offset| TextPos {
        msg: hit.before.msg,
        offset,
    };
    Hit {
        before: pos(segments[lo].0),
        after: pos(segments[hi].0 + segments[hi].1.len()),
    }
}

/// Triple-click paragraph selection: the whole paragraph between two newlines in the source (it may wrap into several screen lines)
fn paragraph_at(doc: &Document, hit: Hit) -> Hit {
    let Some(text) = doc.texts.get(hit.before.msg) else {
        return hit;
    };
    let offset = hit.before.offset;
    let lo = text[..offset].rfind('\n').map_or(0, |i| i + 1);
    let hi = text[offset..].find('\n').map_or(text.len(), |i| offset + i);
    let pos = |offset| TextPos {
        msg: hit.before.msg,
        offset,
    };
    Hit {
        before: pos(lo),
        after: pos(hi),
    }
}

/// Find column col in a line. Returns None when the line has no content
fn hit_in_line(line: &VisualLine, col: usize) -> Option<Hit> {
    let pos = |offset| TextPos {
        msg: line.msg,
        offset,
    };
    // How many cells counted so far from the left of the screen
    let mut x = 0;
    // Clicked on decoration (marker, indent): snap to the start of the first content to its right
    let mut on_decoration = false;

    for piece in &line.pieces {
        let width = piece.text.width();
        let Some(src) = piece.source else {
            on_decoration |= (x..x + width).contains(&col);
            x += width;
            continue;
        };
        if on_decoration {
            return Some(Hit::at(pos(src)));
        }
        // Count widths one character at a time to find which character col falls on
        for (i, g) in piece.text.grapheme_indices(true) {
            let w = g.width();
            if (x..x + w).contains(&col) {
                return Some(Hit {
                    before: pos(src + i),
                    after: pos(src + i + g.len()),
                });
            }
            x += w;
        }
    }
    // Clicked to the right of the text (or there's no content after the decoration): snap to the end of the line's content
    line.text_end().map(Hit::at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::messages::{Message, Role};

    /// The Chinese text in these tests is on purpose: wide characters (two cells each) and
    /// word boundaries without spaces are exactly what selection has to get right
    fn doc() -> Document {
        let messages = vec![
            Message::new(Role::User, "hello world"),
            Message::new(Role::Assistant, "你好\nsecond"),
        ];
        // Text width 8: "hello " / "world" wrap into two lines
        Document::build(&messages, 10)
    }

    fn pos(msg: usize, offset: usize) -> TextPos {
        TextPos { msg, offset }
    }

    #[test]
    fn hit_on_text_and_decoration() {
        let doc = doc();
        // Line 0 "› hello ": column 2 is h
        assert_eq!(
            hit_test(&doc, 0, 2),
            Some(Hit {
                before: pos(0, 0),
                after: pos(0, 1)
            })
        );
        // Clicked on the marker: snap to before h
        assert_eq!(hit_test(&doc, 0, 0), Some(Hit::at(pos(0, 0))));
        // Line 1 "  world", clicked on the blank space to the right: snap to the end of world
        assert_eq!(hit_test(&doc, 1, 9), Some(Hit::at(pos(0, 11))));
        // Line 2 is empty: snap to the end of the previous message
        assert_eq!(hit_test(&doc, 2, 3), Some(Hit::at(pos(0, 11))));
        // Line 3 "● 你好": columns 4 and 5 are both "好" (a wide character takes two cells)
        let hao = Some(Hit {
            before: pos(1, 3),
            after: pos(1, 6),
        });
        assert_eq!(hit_test(&doc, 3, 4), hao);
        assert_eq!(hit_test(&doc, 3, 5), hao);
    }

    #[test]
    fn selection_range() {
        let doc = doc();
        // Pressed without dragging: nothing selected
        let mut sel = Selection::start(hit_test(&doc, 1, 2).unwrap());
        assert_eq!(sel.range(), None);
        // Drag from the w of "world" to "你": the characters at both ends are selected
        sel.extend(hit_test(&doc, 3, 2).unwrap());
        assert_eq!(sel.range(), Some((pos(0, 6), pos(1, 3))));
        // Dragging the other way gives the same result
        let mut sel = Selection::start(hit_test(&doc, 3, 2).unwrap());
        sel.extend(hit_test(&doc, 1, 2).unwrap());
        assert_eq!(sel.range(), Some((pos(0, 6), pos(1, 3))));
        // Highlighted ranges: message 0 from w to the end, message 1 from the start to after "你"
        assert_eq!(sel.range_in(0), Some(6..usize::MAX));
        assert_eq!(sel.range_in(1), Some(0..3));
    }

    #[test]
    fn double_and_triple_click() {
        let messages = vec![Message::new(
            Role::User,
            "open src/ui/messages.rs now, 然后看看\nnext line",
        )];
        let doc = Document::build(&messages, 80);
        // Double-click "ui" in the middle of the path: the whole path is selected
        let sel = Selection::start_unit(&doc, hit_test(&doc, 0, 11).unwrap(), 2);
        assert_eq!(sel.text(&doc).as_deref(), Some("src/ui/messages.rs"));
        // Double-click Chinese: selects up to punctuation / space
        let sel = Selection::start_unit(&doc, hit_test(&doc, 0, 32).unwrap(), 2);
        assert_eq!(sel.text(&doc).as_deref(), Some("然后看看"));
        // Double-click the comma: only the comma
        let sel = Selection::start_unit(&doc, hit_test(&doc, 0, 29).unwrap(), 2);
        assert_eq!(sel.text(&doc).as_deref(), Some(","));
        // Triple click: the whole paragraph, without the newline
        let sel = Selection::start_unit(&doc, hit_test(&doc, 0, 5).unwrap(), 3);
        assert_eq!(
            sel.text(&doc).as_deref(),
            Some("open src/ui/messages.rs now, 然后看看")
        );
        // Double-click, then drag back: the end of the word stays selected
        let mut sel = Selection::start_unit(&doc, hit_test(&doc, 0, 11).unwrap(), 2);
        sel.extend(hit_test(&doc, 0, 2).unwrap());
        assert_eq!(sel.text(&doc).as_deref(), Some("open src/ui/messages.rs"));
    }

    #[test]
    fn click_counter() {
        let mut clicks = ClickCounter::default();
        assert_eq!(clicks.click(5, 1), 1);
        assert_eq!(clicks.click(6, 1), 2);
        assert_eq!(clicks.click(6, 1), 3);
        assert_eq!(clicks.click(6, 1), 1);
        // A new line: count again
        assert_eq!(clicks.click(6, 2), 1);
    }

    #[test]
    fn selection_text_skips_decoration() {
        let doc = doc();
        // Drag from the w of "world" to "你"
        let mut sel = Selection::start(hit_test(&doc, 1, 2).unwrap());
        assert_eq!(sel.text(&doc), None);
        sel.extend(hit_test(&doc, 3, 2).unwrap());
        assert_eq!(sel.text(&doc).as_deref(), Some("world\n\n你"));
        // Dragging the other way gives the same result
        let mut sel = Selection::start(hit_test(&doc, 3, 2).unwrap());
        sel.extend(hit_test(&doc, 1, 2).unwrap());
        assert_eq!(sel.text(&doc).as_deref(), Some("world\n\n你"));
        // A soft wrap doesn't add a newline
        let mut sel = Selection::start(hit_test(&doc, 0, 2).unwrap());
        sel.extend(hit_test(&doc, 1, 6).unwrap());
        assert_eq!(sel.text(&doc).as_deref(), Some("hello world"));
    }
}

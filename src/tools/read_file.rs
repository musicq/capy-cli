//! read_file: read a text file and return it with line numbers.
//!
//! The file goes through in pieces and only what is returned stays in memory: it can be a log of several gigabytes.

use std::io::{self, BufRead, BufReader};
use std::path::PathBuf;

use serde::Deserialize;
use serde_json::{Value, json};

use super::parse_args;
use crate::llm::ToolSpec;
use crate::sandbox::Plan;
use crate::ui::usage_meter::format_count;

/// Return at most this many lines at once; for longer files the model reads in chunks with offset
const MAX_LINES: usize = 2000;
/// At most this many characters per line, so a minified js file can't fill the answer with one line
const MAX_LINE_CHARS: usize = 2000;
/// At most this many characters at once, in whole lines. As much as a command's output or an MCP server's answer
const MAX_CHARS: usize = 30_000;
/// The part of them that is for the last line, which says how to go on
const LAST_LINE: usize = 100;
/// So many bytes are read behind what is returned, to say how much more there is
const READ_ON: usize = 16 * 1024 * 1024;

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: "read_file".to_string(),
        description: format!(
            "Read a text file. Returns the content with line numbers (`<number>\\t<line>`); \
             the numbers are not part of the file. At most {MAX_LINES} lines and {MAX_CHARS} characters per call: \
             use offset and limit to read long files in parts. Lines are cut after {MAX_LINE_CHARS} characters."
        ),
        parameters: json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path, relative to the workspace root or absolute"},
                "offset": {"type": "integer", "description": "First line to read, starting at 1. Default 1"},
                "limit": {"type": "integer", "description": "How many lines to read"},
            },
            "required": ["path"],
        }),
    }
}

/// Arguments. The model may leave out the Option fields
#[derive(Deserialize)]
struct Args {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

pub async fn run(arguments: &Value, plan: &Plan) -> anyhow::Result<String> {
    let args: Args = parse_args(arguments)?;
    let (path, plan) = (PathBuf::from(&args.path), plan.clone());
    // Doesn't block the runtime's threads
    let read = tokio::task::spawn_blocking(move || {
        let file = BufReader::new(plan.open_file(&path)?);
        Ok(read_lines(file, args.offset, args.limit)?)
    });
    read.await?
        .map_err(|e| super::unless_closed(e, || format!("cannot read {}", args.path)))
}

/// Take the lines [offset, offset + limit) and prefix each with its line number
fn read_lines(
    mut from: impl BufRead,
    offset: Option<usize>,
    limit: Option<usize>,
) -> io::Result<String> {
    let start = offset.unwrap_or(1).max(1);
    let limit = limit.unwrap_or(MAX_LINES).clamp(1, MAX_LINES);
    let mut out = String::new();
    let mut chars = 0;
    // The last line in `out`, and the last one that was read
    let (mut shown, mut number) = (start - 1, 0);
    let mut full = false;
    let mut read_on = 0;
    let at_end = loop {
        let wanted = !full && number + 1 >= start;
        let mut line = Line::default();
        let end = loop {
            // Only text that isn't returned counts: a line's rest, or what comes behind the last one
            let left = match full || line.is_cut() {
                true => READ_ON.saturating_sub(read_on),
                false => usize::MAX,
            };
            if left == 0 {
                break End::GivenUp;
            }
            let piece = match from.fill_buf() {
                Ok(piece) => piece,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if piece.is_empty() {
                break End::File;
            }
            let end = piece.iter().position(|&byte| byte == b'\n');
            let piece = &piece[..end.unwrap_or(piece.len())];
            line.add(piece, wanted)?;
            let used = piece.len() + usize::from(end.is_some());
            from.consume(used);
            if left < usize::MAX {
                read_on += used;
            }
            if end.is_some() {
                break End::Line;
            }
        };
        if end == End::File && line.is_empty() {
            break true;
        }
        number += 1;
        if wanted {
            let text = format!("{number}\t{}\n", line.shown(end)?);
            chars += text.chars().count();
            if chars > MAX_CHARS - LAST_LINE {
                full = true;
            } else {
                out += &text;
                shown = number;
                full = number + 1 - start == limit;
            }
        } else {
            line.check(end)?;
        }
        match end {
            End::Line => {}
            End::File => break true,
            End::GivenUp => break false,
        }
    };
    if at_end && number == 0 {
        return Ok("(empty file)".to_string());
    }
    if at_end && start > number {
        return Ok(format!("(file has only {number} lines)"));
    }
    if !at_end || shown < number {
        // The number of lines is only known when all of them were read
        let of = if at_end {
            format!(" of {number}")
        } else {
            String::new()
        };
        let next = shown + 1;
        out +=
            &format!("... (showing lines {start}-{shown}{of}; use offset={next} to read more)\n");
    }
    Ok(out)
}

/// Where a line ends
#[derive(Clone, Copy, PartialEq)]
enum End {
    Line,
    File,
    /// It goes on, but nobody reads the rest
    GivenUp,
}

/// A line that comes in pieces, of which only the beginning is kept
#[derive(Default)]
struct Line {
    start: String,
    chars: usize,
    /// The first bytes of a character whose others are in the next piece
    half: Vec<u8>,
    ends_with_return: bool,
}

impl Line {
    fn add(&mut self, piece: &[u8], keep: bool) -> io::Result<()> {
        let joined;
        let bytes = if self.half.is_empty() {
            piece
        } else {
            joined = [&std::mem::take(&mut self.half), piece].concat();
            &joined
        };
        let text = match std::str::from_utf8(bytes) {
            Ok(text) => text,
            // No length: the bytes are right so far, there are only too few
            Err(e) if e.error_len().is_none() => {
                let (text, half) = bytes.split_at(e.valid_up_to());
                self.half = half.to_vec();
                std::str::from_utf8(text).map_err(|_| not_utf8())?
            }
            Err(_) => return Err(not_utf8()),
        };
        if keep {
            let room = MAX_LINE_CHARS.saturating_sub(self.chars);
            self.start.extend(text.chars().take(room));
        }
        self.chars += text.chars().count();
        if !text.is_empty() {
            self.ends_with_return = text.ends_with('\r');
        }
        Ok(())
    }

    fn is_empty(&self) -> bool {
        self.chars == 0 && self.half.is_empty()
    }

    fn is_cut(&self) -> bool {
        self.chars > MAX_LINE_CHARS
    }

    /// Whether it ends in the middle of a character
    fn check(&self, end: End) -> io::Result<()> {
        match self.half.is_empty() || end == End::GivenUp {
            true => Ok(()),
            false => Err(not_utf8()),
        }
    }

    fn shown(mut self, end: End) -> io::Result<String> {
        self.check(end)?;
        // A line of a file from Windows ends with two characters
        if self.ends_with_return && end == End::Line {
            self.chars -= 1;
            if self.chars < MAX_LINE_CHARS {
                self.start.pop();
            }
        }
        if self.is_cut() {
            let more = if end == End::GivenUp {
                "more than "
            } else {
                ""
            };
            self.start += &format!(
                "… [line cut: {} of {more}{} characters]",
                format_count(MAX_LINE_CHARS as u64),
                format_count(self.chars as u64)
            );
        }
        Ok(self.start)
    }
}

fn not_utf8() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "stream did not contain valid UTF-8",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn run(args: &Value) -> anyhow::Result<String> {
        super::run(args, &Plan::none()).await
    }

    fn lines(text: &str, offset: Option<usize>, limit: Option<usize>) -> String {
        // Pieces so small that every line and many characters are in several
        let text = BufReader::with_capacity(3, text.as_bytes());
        read_lines(text, offset, limit).unwrap()
    }

    #[test]
    fn numbers_and_slices() {
        let text = "a\nb\nc\n";
        assert_eq!(lines(text, None, None), "1\ta\n2\tb\n3\tc\n");
        assert_eq!(
            lines(text, Some(2), Some(1)),
            "2\tb\n... (showing lines 2-2 of 3; use offset=3 to read more)\n"
        );
        assert_eq!(lines(text, Some(2), Some(2)), "2\tb\n3\tc\n");
        assert_eq!(lines(text, Some(9), None), "(file has only 3 lines)");
        assert_eq!(lines("", None, None), "(empty file)");
    }

    #[test]
    fn lines_are_split_as_everywhere() {
        // Without a line end at the end, with that of Windows, empty lines, characters of every length
        let text = "aé漢😀\r\n\n\r\r\n漢\rb\nlast\r";
        let expected: String = text
            .lines()
            .enumerate()
            .map(|(i, line)| format!("{}\t{line}\n", i + 1))
            .collect();
        assert_eq!(lines(text, None, None), expected);
    }

    #[test]
    fn a_long_line_is_cut_and_says_so() {
        let long = "漢".repeat(48_211);
        let text = format!("{long}\r\nshort\n");
        let start = "漢".repeat(2000);
        assert_eq!(
            lines(&text, None, None),
            format!("1\t{start}… [line cut: 2,000 of 48,211 characters]\n2\tshort\n")
        );
        // Exactly as long as a line can be
        for end in ["\n", "\r\n", ""] {
            assert_eq!(
                lines(&format!("{start}{end}"), None, None),
                format!("1\t{start}\n")
            );
        }
    }

    #[test]
    fn one_call_returns_whole_lines_up_to_a_limit() {
        let line = "x".repeat(98);
        let text = format!("{line}\n").repeat(5000);
        let mut next = 1;
        let mut seen = 0;
        while next <= 5000 {
            let out = lines(&text, Some(next), None);
            let count = out.chars().count();
            assert!(
                count <= MAX_CHARS && (count > 29_000 || next > 4700),
                "{count}"
            );
            let read = out.lines().filter(|read| read.ends_with(&line)).count();
            seen += read;
            let last = next + read - 1;
            if last < 5000 {
                let more = last + 1;
                let says = format!(
                    "... (showing lines {next}-{last} of 5000; use offset={more} to read more)"
                );
                assert_eq!(out.lines().last(), Some(says.as_str()));
            }
            next += read;
        }
        assert_eq!(seen, 5000);
        // Lines that are cut count as they are shown, and there is always at least one
        let wide = format!("{}\n", "y".repeat(9000)).repeat(20);
        let out = lines(&wide, None, None);
        assert!(out.ends_with("... (showing lines 1-14 of 20; use offset=15 to read more)\n"));
    }

    /// Text without an end, and how much of it was read
    struct Endless<'a> {
        piece: &'a [u8],
        read: usize,
    }

    impl io::Read for Endless<'_> {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            unreachable!("read_lines uses the pieces")
        }
    }

    impl BufRead for Endless<'_> {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            Ok(self.piece)
        }

        fn consume(&mut self, amount: usize) {
            self.read += amount;
        }
    }

    #[test]
    fn a_huge_file_is_not_read_to_its_end() {
        let mut short = Endless {
            piece: b"line\n",
            read: 0,
        };
        let out = read_lines(&mut short, Some(1000), Some(2)).unwrap();
        let says = "... (showing lines 1000-1001; use offset=1002 to read more)";
        assert_eq!(out, format!("1000\tline\n1001\tline\n{says}\n"));
        assert!(short.read < READ_ON + 10_000, "{}", short.read);

        let mut long = Endless {
            piece: &[b'x'; 64 * 1024],
            read: 0,
        };
        let out = read_lines(&mut long, None, None).unwrap();
        assert!(out.contains("… [line cut: 2,000 of more than 16,"), "{out}");
        assert!(out.ends_with("\n... (showing lines 1-1; use offset=2 to read more)\n"));
        assert!(long.read < READ_ON + 200_000, "{}", long.read);
    }

    #[tokio::test]
    async fn missing_file_is_an_error() {
        let err = run(&json!({"path": "no/such/file"})).await.unwrap_err();
        assert!(format!("{err:#}").contains("No such file"));
        let err = run(&json!({"file": "x"})).await.unwrap_err();
        assert!(format!("{err:#}").contains("path"));
    }

    #[test]
    fn half_a_character_is_not_text() {
        for bytes in [
            &b"ab\xe6\xbc\nc"[..],
            b"ab\xe6\xbc",
            b"\xff\n",
            b"1\n2\n\xe9",
        ] {
            let from = BufReader::with_capacity(2, bytes);
            let error = read_lines(from, None, Some(1)).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{bytes:?}");
        }
    }
}

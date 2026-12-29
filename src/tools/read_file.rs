//! read_file: read a text file and return it with line numbers, or a picture for the model to look at.
//!
//! A text file goes through in pieces and only what is returned stays in memory: it can be a log of several gigabytes.

use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

use anyhow::bail;
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse_args;
use crate::attachment::{self, Attachment};
use crate::llm::{Image, Model, ToolSpec};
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
            "Read a text file, or look at a PNG or JPEG picture. Returns the content with line numbers (`<number>\\t<line>`); \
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

/// What the model gets of a file
#[derive(Debug)]
pub struct Read {
    pub text: String,
    /// A picture's text only says what it is
    pub picture: Option<Image>,
}

/// `model` is the one that asks: it may not be able to see
pub async fn run(arguments: &Value, model: &'static Model, plan: &Plan) -> anyhow::Result<Read> {
    let args: Args = parse_args(arguments)?;
    let (path, plan) = (PathBuf::from(&args.path), plan.clone());
    // Doesn't block the runtime's threads: a large picture takes a second to decode
    let read = tokio::task::spawn_blocking(move || {
        let mut file = BufReader::new(plan.open_file(&path)?);
        // The name says nothing: a screenshot can be called `shot` and a web page `logo.png`
        let start = file.fill_buf()?;
        if let Some(kind) = picture(start) {
            return look(file, &path, kind, model);
        }
        if let Some((what, hint)) = not_text(start) {
            let size = size(file.get_ref().metadata()?.len());
            bail!("{what} ({size}){hint}");
        }
        Ok(Read {
            text: read_lines(file, args.offset, args.limit)?,
            picture: None,
        })
    });
    read.await?
        .map_err(|e| super::unless_closed(e, || format!("cannot read {}", args.path)))
}

/// The kind of picture that begins with these bytes, if capy can send it
fn picture(start: &[u8]) -> Option<&'static str> {
    if start.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("PNG")
    } else if start.starts_with(b"\xff\xd8\xff") {
        Some("JPEG")
    } else {
        None
    }
}

/// What a file that begins like this is, if it can't be read, and what to do about it. Named so that the model takes another way at once
/// and doesn't try the same with an offset
fn not_text(start: &[u8]) -> Option<(&'static str, &'static str)> {
    let pictures = ". Only PNG and JPEG can be opened";
    if start.starts_with(b"%PDF-") {
        Some(("it is a PDF", ""))
    } else if start.starts_with(b"GIF87a") || start.starts_with(b"GIF89a") {
        Some(("it is a GIF picture", pictures))
    } else if start.starts_with(b"RIFF") && start.get(8..12) == Some(b"WEBP") {
        Some(("it is a WebP picture", pictures))
    } else if start.starts_with(b"\xff\xfe") || start.starts_with(b"\xfe\xff") {
        // The mark that Windows programs put in front
        Some((
            "it is text in UTF-16",
            ". Only UTF-8 can be read: `iconv -f UTF-16 -t UTF-8` converts it",
        ))
    } else if start.contains(&0) {
        // As git and grep tell them apart: no text has a zero byte
        Some(("it isn't a text file", ""))
    } else {
        None
    }
}

/// `2.1 MB`
fn size(bytes: u64) -> String {
    match bytes {
        0..1_000 => format!("{bytes} bytes"),
        1_000..1_000_000 => format!("{:.1} kB", bytes as f64 / 1e3),
        1_000_000..1_000_000_000 => format!("{:.1} MB", bytes as f64 / 1e6),
        _ => format!("{:.1} GB", bytes as f64 / 1e9),
    }
}

fn look(file: BufReader<File>, path: &Path, kind: &str, model: &Model) -> anyhow::Result<Read> {
    if !model.vision {
        bail!(
            "{} can't see pictures. Go on without it, or say that this needs a model with vision",
            model.id
        );
    }
    let bytes = attachment::read_limited(file)?;
    let (width, height) = attachment::size(&bytes)?;
    let (sent, is_turned) = attachment::from_bytes(&bytes)?;
    drop(bytes);
    attachment::give_back_memory();
    let Attachment {
        mime,
        data,
        width: sent_width,
        height: sent_height,
    } = sent;
    let mut text = format!("{}: {kind}, {width}×{height}", path.display());
    // Whoever measures in the picture has to know
    let is_smaller = sent_width.max(sent_height) < width.max(height);
    let what = match (is_turned, is_smaller) {
        (false, false) => None,
        (false, true) => Some("made smaller"),
        (true, false) => Some("turned upright"),
        (true, true) => Some("turned upright and made smaller"),
    };
    if let Some(what) = what {
        text += &format!(", {what} to {sent_width}×{sent_height}");
    }
    Ok(Read {
        text,
        picture: Some(Image {
            mime: mime.to_string(),
            data,
        }),
    })
}

/// `1440×900` for the row of a picture
pub fn picture_size(text: &str) -> Option<&str> {
    let (_, about) = text.rsplit_once(": ")?;
    about.split(", ").nth(1)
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
        let mut line = Line {
            number: number + 1,
            ..Line::default()
        };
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
    number: usize,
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
                std::str::from_utf8(text).map_err(|_| self.not_utf8())?
            }
            Err(_) => return Err(self.not_utf8()),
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

    /// Without zero bytes at the start it is most likely text of another kind
    fn not_utf8(&self) -> io::Error {
        let why = format!(
            "line {} isn't UTF-8. If the file is text in Latin-1, `iconv -f ISO-8859-1 -t UTF-8` converts it",
            self.number
        );
        io::Error::new(io::ErrorKind::InvalidData, why)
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
            false => Err(self.not_utf8()),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attachment::tests::{photo, png_bytes, png_that_says};

    async fn run(args: &Value) -> anyhow::Result<Read> {
        run_as(args, true).await
    }

    async fn run_as(args: &Value, vision: bool) -> anyhow::Result<Read> {
        let mut model = crate::llm::scripted::model("{}").unwrap();
        model.vision = vision;
        super::run(args, Box::leak(Box::new(model)), &Plan::none()).await
    }

    #[tokio::test]
    async fn a_picture_is_known_by_its_content() {
        let dir = tempfile::tempdir().unwrap();
        let read = async |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            let read = run(&json!({"path": path, "offset": 3})).await;
            let folder = format!("{}/", dir.path().display());
            read.map(|read| (read.text.replace(&folder, ""), read.picture))
                .map_err(|e| format!("{e:#}").replace(&folder, ""))
        };
        let (text, picture) = read("a: b, c.txt", &png_bytes(3, 2)).await.unwrap();
        assert_eq!(text, "a: b, c.txt: PNG, 3×2");
        assert_eq!(picture_size(&text), Some("3×2"));
        assert_eq!(picture.unwrap().mime, "image/png");
        let (text, picture) = read("wide", &png_bytes(3136, 4)).await.unwrap();
        assert_eq!(text, "wide: PNG, 3136×4, made smaller to 1568×2");
        assert_eq!(picture_size(&text), Some("3136×4"));
        assert!(picture.is_some());
        let (text, picture) = read("phone.jpg", &photo(200, 100, 6)).await.unwrap();
        assert_eq!(text, "phone.jpg: JPEG, 200×100, turned upright to 100×200");
        assert!(picture.is_some());
        let (text, _) = read("large.jpg", &photo(2000, 1000, 6)).await.unwrap();
        let what = "turned upright and made smaller to 784×1568";
        assert_eq!(text, format!("large.jpg: JPEG, 2000×1000, {what}"));
        let (text, picture) = read("page.png", b"1\n2\n<html>\n").await.unwrap();
        assert_eq!((text.as_str(), picture), ("3\t<html>\n", None));
        // One that can't be sent is an error, not a request that every provider refuses from then on
        let error = read("half.png", &png_bytes(3, 2)[..40]).await.unwrap_err();
        assert!(
            error.starts_with("cannot read half.png: could not decode the image"),
            "{error}"
        );
        let error = read("bomb.png", &png_that_says(50_000, 50_000))
            .await
            .unwrap_err();
        assert_eq!(
            error,
            "cannot read bomb.png: the image is too large: 50000×50000"
        );
    }

    #[tokio::test]
    async fn a_file_that_is_not_text_is_named_as_what_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.bin");
        let error = async |bytes: &[u8]| {
            std::fs::write(&path, bytes).unwrap();
            let error = run(&json!({"path": path})).await.unwrap_err();
            let error = format!("{error:#}");
            let start = format!("cannot read {}: ", path.display());
            error.strip_prefix(&start).unwrap().to_string()
        };
        let mut program = b"\x7fELF\x02\x01\x01".to_vec();
        program.resize(2_100_000, 0);
        assert_eq!(error(&program).await, "it isn't a text file (2.1 MB)");
        assert_eq!(
            error(b"%PDF-1.7\n%\xe2\xe3").await,
            "it is a PDF (12 bytes)"
        );
        for (start, kind) in [
            (&b"GIF89a\x01"[..], "GIF"),
            (b"RIFF\x24\0\0\0WEBPVP8 ", "WebP"),
        ] {
            let error = error(start).await;
            assert!(
                error.starts_with(&format!("it is a {kind} picture (")),
                "{error}"
            );
        }
        for wide in [&b"\xff\xfeh\0i\0"[..], b"\xfe\xff\0h\0i"] {
            let error = error(wide).await;
            assert!(
                error.starts_with("it is text in UTF-16 (6 bytes). Only UTF-8"),
                "{error}"
            );
        }
        let error = error(b"one\ncaf\xe9 au lait\n").await;
        assert!(
            error.starts_with("line 2 isn't UTF-8. If the file is text in Latin-1"),
            "{error}"
        );
        // What only looks like one of them is read
        std::fs::write(&path, "RIFF\n%PDF-1.7\n\u{feff}\n").unwrap();
        let text = run(&json!({"path": path})).await.unwrap().text;
        assert_eq!(text, "1\tRIFF\n2\t%PDF-1.7\n3\t\u{feff}\n");
    }

    #[test]
    fn sizes_are_short() {
        let sizes = [999, 1_000, 48_211, 2_100_000, 4_294_967_296].map(size);
        assert_eq!(
            sizes,
            ["999 bytes", "1.0 kB", "48.2 kB", "2.1 MB", "4.3 GB"]
        );
    }

    #[tokio::test]
    async fn a_model_that_cannot_see_is_told_so() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shot.png");
        std::fs::write(&path, png_bytes(1, 1)).unwrap();
        let error = run_as(&json!({"path": path}), false).await.unwrap_err();
        let error = format!("{error:#}");
        assert!(
            error.contains(" can't see pictures. Go on without it"),
            "{error}"
        );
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

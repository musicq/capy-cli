//! Image attachments: read from the clipboard or a file, shrink to a size the model accepts, encode as base64.
//!
//! Models only accept image formats like PNG / JPEG, not raw pixels: the clipboard gives RGBA, which has to be encoded first.
//! An image in the request is just a base64 string, put straight into UserContent::Image

use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use image::codecs::jpeg::JpegEncoder;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};

use crate::session::ImageIn;

/// Longest side at most this many pixels. Anthropic recommends at most 1568; larger images get shrunk by the server anyway, wasting tokens
const MAX_SIDE: u32 = 1568;
/// Raw image at most this big. Anthropic's limit is 5MB per image; above that, PNG becomes JPEG
const MAX_BYTES: usize = 5 * 1024 * 1024;
/// A larger file isn't read
pub const MAX_FILE: u64 = 50 * 1024 * 1024;
/// A picture of more pixels isn't decoded: a small file can hold 50,000 × 50,000 of one colour, which take 10 GB in
/// memory. Photos of 48 megapixels are fine
const MAX_PIXELS: u64 = 50_000_000;

/// Of a JPEG, up to 100
const QUALITY: u8 = 75;
/// For a photo that is only turned: nobody sees that it was encoded twice
const TURNED_QUALITY: u8 = 95;

/// An image attached to a user message
#[derive(Debug, Clone)]
pub struct Attachment {
    /// image/png or image/jpeg. Goes into media_type in the request
    pub mime: &'static str,
    /// base64-encoded image data, without the data: prefix
    pub data: String,
    pub width: u32,
    pub height: u32,
}

impl Attachment {
    /// As it goes to the session, or to a file
    pub fn to_wire(&self) -> ImageIn {
        ImageIn {
            mime: self.mime.to_string(),
            data: self.data.clone(),
            width: self.width,
            height: self.height,
        }
    }

    /// Back from a file. None for a type capy never attaches
    pub fn from_wire(image: ImageIn) -> Option<Self> {
        let mime = match image.mime.as_str() {
            "image/png" => "image/png",
            "image/jpeg" => "image/jpeg",
            _ => return None,
        };
        Some(Self {
            mime,
            data: image.data,
            width: image.width,
            height: image.height,
        })
    }
}

/// The label shown on screen for an image of this size
pub fn label(width: u32, height: u32) -> String {
    format!("[image {width}×{height}]")
}

/// Raw clipboard pixels (RGBA) -> attachment
pub fn from_rgba(width: u32, height: u32, rgba: &[u8]) -> anyhow::Result<Attachment> {
    let image = image::RgbaImage::from_raw(width, height, rgba.to_vec())
        .context("the clipboard image data is invalid")?;
    let image = DynamicImage::ImageRgba8(image);
    let attachment = encode(image, Orientation::NoTransforms, true, QUALITY);
    give_back_memory();
    attachment
}

/// Image file -> attachment
pub fn from_file(path: &Path) -> anyhow::Result<Attachment> {
    let cannot_read = || format!("cannot read {}", path.display());
    let file = std::fs::File::open(path).with_context(cannot_read)?;
    let bytes = read_limited(file).with_context(cannot_read)?;
    let (attachment, _) = from_bytes(&bytes)?;
    drop(bytes);
    give_back_memory();
    Ok(attachment)
}

/// Decoding takes up to 200 MB for a moment. macOS' allocator keeps such blocks for the next one who wants as much, which
/// is nobody: the process would stay that large. Call it when they are freed. musl, which capy is built with for Linux,
/// gives them back by itself
pub fn give_back_memory() {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
        }
        // SAFETY: as declared in macOS' <malloc/malloc.h>. No zone means all of them, and 0 as much as there is. It
        // touches only what is free, under the allocator's own locks
        unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) };
    }
}

/// All of an image file, unless it is too large
pub fn read_limited(from: impl Read) -> anyhow::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    // One byte more than allowed tells a file that is too large from one that just fits
    from.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE {
        bail!("the image file is larger than {} MB", MAX_FILE >> 20);
    }
    Ok(bytes)
}

/// Width and height of an image that isn't too large to decode. They are in its first bytes, so this decodes nothing yet
pub fn size(bytes: &[u8]) -> anyhow::Result<(u32, u32)> {
    let (width, height) = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()?
        .into_dimensions()
        .context("could not decode the image")?;
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        bail!("the image is too large: {width}×{height}");
    }
    Ok((width, height))
}

/// The content of an image file -> attachment, and whether it was turned upright
pub fn from_bytes(bytes: &[u8]) -> anyhow::Result<(Attachment, bool)> {
    let format = image::guess_format(bytes).context("this is not an image")?;
    let mime = match format {
        ImageFormat::Png => "image/png",
        ImageFormat::Jpeg => "image/jpeg",
        _ => bail!("only PNG and JPEG are supported"),
    };
    let (width, height) = size(bytes)?;
    let cannot_decode = "could not decode the image";
    let mut decoder = ImageReader::with_format(Cursor::new(bytes), format)
        .into_decoder()
        .context(cannot_decode)?;
    // A phone saves what its sensor sees and says in the EXIF data how to turn it. Data that is broken says nothing
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let image = DynamicImage::from_decoder(decoder).context(cannot_decode)?;
    // Send it as is when size and dimensions are fine: re-encoding a JPEG photo makes it bigger and takes time. Not one
    // that lies on its side: a model may not get the EXIF data
    let fits = width.max(height) <= MAX_SIDE && bytes.len() <= MAX_BYTES;
    let is_upright = orientation == Orientation::NoTransforms;
    if fits && is_upright {
        let attachment = Attachment {
            mime,
            data: STANDARD.encode(bytes),
            width,
            height,
        };
        return Ok((attachment, false));
    }
    let quality = if fits { TURNED_QUALITY } else { QUALITY };
    let attachment = encode(image, orientation, mime == "image/png", quality)?;
    Ok((attachment, !is_upright))
}

/// Shrink (if needed), turn it upright, then encode as base64: the new file has no EXIF data that would say how it is
/// turned. prefer_png: try PNG first, switch to JPEG when it's over the size limit
fn encode(
    image: DynamicImage,
    orientation: Orientation,
    prefer_png: bool,
    quality: u8,
) -> anyhow::Result<Attachment> {
    let mut image = shrink(image);
    image.apply_orientation(orientation);
    let mut mime = "image/png";
    let mut bytes = Vec::new();
    if prefer_png {
        bytes = to_bytes(&image, ImageFormat::Png)?;
    }
    if !prefer_png || bytes.len() > MAX_BYTES {
        mime = "image/jpeg";
        bytes = to_jpeg(&image, quality)?;
        if bytes.len() > MAX_BYTES && quality > QUALITY {
            bytes = to_jpeg(&image, QUALITY)?;
        }
    }
    Ok(Attachment {
        mime,
        data: STANDARD.encode(&bytes),
        width: image.width(),
        height: image.height(),
    })
}

fn to_jpeg(image: &DynamicImage, quality: u8) -> anyhow::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    image
        .write_with_encoder(JpegEncoder::new_with_quality(&mut bytes, quality))
        .context("could not encode the image")?;
    Ok(bytes)
}

/// Shrink proportionally when the longest side exceeds MAX_SIDE
fn shrink(image: DynamicImage) -> DynamicImage {
    if image.width().max(image.height()) > MAX_SIDE {
        image.resize(MAX_SIDE, MAX_SIDE, image::imageops::FilterType::Triangle)
    } else {
        image
    }
}

fn to_bytes(image: &DynamicImage, format: ImageFormat) -> anyhow::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    image
        .write_to(Cursor::new(&mut bytes), format)
        .context("could not encode the image")?;
    Ok(bytes)
}

/// Whether pasted text is a list of image file paths. Dragging files into the terminal or copying files in Finder
/// makes the terminal paste a list of paths, and that also works over SSH
pub fn image_paths(text: &str) -> Vec<PathBuf> {
    let paths: Vec<PathBuf> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(clean_path)
        .collect();
    // If any line isn't an image path, none count: a file path inside normal text must not swallow the text
    if paths.is_empty() || !paths.iter().all(|path| is_image_file(path)) {
        return Vec::new();
    }
    paths
}

/// Paths may be wrapped in quotes and spaces may be backslash-escaped; remove those
fn clean_path(line: &str) -> PathBuf {
    let line = line.trim();
    let line = line
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .or_else(|| {
            line.strip_prefix('\'')
                .and_then(|rest| rest.strip_suffix('\''))
        })
        .unwrap_or(line);
    PathBuf::from(line.replace("\\ ", " "))
}

/// A file that exists and has a PNG or JPEG extension
fn is_image_file(path: &Path) -> bool {
    is_image_name(path) && path.is_file()
}

/// Whether it is a picture by its name
pub fn is_image_name(path: &Path) -> bool {
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(extension.as_str(), "png" | "jpg" | "jpeg")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A file in the temp directory; the name includes the process id so tests don't collide
    fn temp_file(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("capy-attachment-{}-{name}", std::process::id()))
    }

    pub(crate) fn png_bytes(width: u32, height: u32) -> Vec<u8> {
        let rgba = vec![255u8; (width * height * 4) as usize];
        to_bytes(
            &DynamicImage::ImageRgba8(image::RgbaImage::from_raw(width, height, rgba).unwrap()),
            ImageFormat::Png,
        )
        .unwrap()
    }

    #[test]
    fn rgba_becomes_png() {
        // A 2x2 red image
        let rgba = [255u8, 0, 0, 255].repeat(4);
        let attachment = from_rgba(2, 2, &rgba).unwrap();
        assert_eq!(attachment.mime, "image/png");
        assert_eq!((attachment.width, attachment.height), (2, 2));
        let bytes = STANDARD.decode(&attachment.data).unwrap();
        assert_eq!(&bytes[..4], b"\x89PNG");
        assert_eq!(label(attachment.width, attachment.height), "[image 2×2]");
    }

    #[test]
    fn large_images_are_shrunk() {
        // A thin strip with a 1600 long side; after shrinking the long side should be 1568
        let attachment = from_rgba(1600, 2, &vec![0u8; 1600 * 2 * 4]).unwrap();
        assert_eq!(attachment.width, 1568);
        assert!(attachment.height <= 2);
    }

    /// A JPEG whose left half is red and whose right half is blue, with this mark for how to turn it
    pub(crate) fn photo(width: u32, height: u32, mark: u8) -> Vec<u8> {
        let colour = |x| match x < width / 2 {
            true => image::Rgb([255, 0, 0]),
            false => image::Rgb([0, 0, 255]),
        };
        let image = image::RgbImage::from_fn(width, height, |x, _| colour(x));
        let jpeg = to_bytes(&DynamicImage::ImageRgb8(image), ImageFormat::Jpeg).unwrap();
        // Little-endian TIFF with one entry: orientation (0x0112), a short, once
        let mut exif = b"Exif\0\0II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0".to_vec();
        exif.extend([mark, 0, 0, 0, 0, 0, 0, 0]);
        let length = u16::try_from(exif.len() + 2).unwrap().to_be_bytes();
        // Behind the two bytes that begin every JPEG
        [&jpeg[..2], b"\xff\xe1", &length, &exif, &jpeg[2..]].concat()
    }

    #[test]
    fn a_photo_that_is_made_smaller_is_turned_upright() {
        // Where the red half is then: (x, y) in quarters of the picture, and in the opposite place it is blue
        for (mark, (width, height), red) in [
            (1, (1568, 784), (1, 2)),
            (2, (1568, 784), (3, 2)),
            (3, (1568, 784), (3, 2)),
            (6, (784, 1568), (2, 1)),
            (8, (784, 1568), (2, 3)),
            // No such mark
            (9, (1568, 784), (1, 2)),
        ] {
            let (attachment, turned) = from_bytes(&photo(2000, 1000, mark)).unwrap();
            assert_eq!(
                (attachment.width, attachment.height),
                (width, height),
                "{mark}"
            );
            assert_eq!(turned, (2..=8).contains(&mark));
            let bytes = STANDARD.decode(&attachment.data).unwrap();
            let image = image::load_from_memory(&bytes).unwrap().to_rgb8();
            let at = |(x, y)| image.get_pixel(width * x / 4, height * y / 4).0;
            let is_red = |[r, _, b]: [u8; 3]| r > 200 && b < 50;
            let is_blue = |[r, _, b]: [u8; 3]| b > 200 && r < 50;
            assert!(is_red(at(red)), "{mark}: {:?}", at(red));
            assert!(is_blue(at((4 - red.0, 4 - red.1))), "{mark}");
        }
    }

    #[test]
    fn a_small_photo_that_lies_on_its_side_is_turned_upright() {
        let small = photo(200, 100, 6);
        let (attachment, turned) = from_bytes(&small).unwrap();
        assert_eq!(
            (attachment.mime, attachment.width, attachment.height, turned),
            ("image/jpeg", 100, 200, true)
        );
        let sent = STANDARD.decode(&attachment.data).unwrap();
        let shown = image::load_from_memory(&sent).unwrap();
        let mut wanted = image::load_from_memory(&small).unwrap();
        wanted.apply_orientation(Orientation::Rotate90);
        // The same picture for the eye: no pixel is more than a shade off
        let pixels = shown.to_rgb8().into_raw().into_iter();
        let furthest = pixels
            .zip(wanted.to_rgb8().into_raw())
            .map(|(a, b)| a.abs_diff(b))
            .max();
        assert!(furthest < Some(10), "{furthest:?}");

        // One that is upright, or whose mark means nothing, keeps its bytes
        for mark in [1, 9] {
            let small = photo(200, 100, mark);
            let (attachment, turned) = from_bytes(&small).unwrap();
            assert_eq!(STANDARD.decode(&attachment.data).unwrap(), small, "{mark}");
            let size = (attachment.width, attachment.height);
            assert_eq!((size, turned), ((200, 100), false));
        }
    }

    #[test]
    fn file_round_trip() {
        let path = temp_file("round-trip.png");
        std::fs::write(&path, png_bytes(3, 2)).unwrap();
        let attachment = from_file(&path).unwrap();
        assert_eq!(attachment.mime, "image/png");
        assert_eq!((attachment.width, attachment.height), (3, 2));
        // When the size is fine it's sent as is, not re-encoded
        assert_eq!(STANDARD.decode(&attachment.data).unwrap(), png_bytes(3, 2));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn big_file_is_shrunk() {
        let path = temp_file("big.png");
        std::fs::write(&path, png_bytes(1600, 2)).unwrap();
        let attachment = from_file(&path).unwrap();
        assert_eq!(attachment.width, 1568);
        std::fs::remove_file(&path).unwrap();
    }

    /// A small file that says it holds a picture of this size
    pub(crate) fn png_that_says(width: u32, height: u32) -> Vec<u8> {
        let mut png = png_bytes(1, 1);
        // The first block: its length and name (8 bytes) follow the file's own 8, then the two numbers
        png[16..20].copy_from_slice(&width.to_be_bytes());
        png[20..24].copy_from_slice(&height.to_be_bytes());
        // The checksum over the block's name and content
        let mut crc = u32::MAX;
        for byte in &png[12..29] {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb8_8320 * (crc & 1));
            }
        }
        png[29..33].copy_from_slice(&(!crc).to_be_bytes());
        png
    }

    #[test]
    fn a_picture_that_would_fill_the_memory_is_not_decoded() {
        let error = from_bytes(&png_that_says(50_000, 50_000)).unwrap_err();
        assert_eq!(error.to_string(), "the image is too large: 50000×50000");
        // Checked by its content: here that says one pixel, so the size is no reason
        assert!(from_bytes(&png_that_says(1, 1)).is_ok());
        let error = read_limited(std::io::repeat(0)).unwrap_err();
        assert_eq!(error.to_string(), "the image file is larger than 50 MB");
    }

    #[test]
    fn not_an_image_file() {
        let path = temp_file("note.png");
        std::fs::write(&path, b"hello").unwrap();
        assert!(from_file(&path).is_err());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn pasted_paths_are_recognized() {
        let dir = std::env::temp_dir();
        let with_space = dir.join(format!("capy attachment {}.png", std::process::id()));
        let plain = temp_file("paste.png");
        let text_file = temp_file("paste.txt");
        std::fs::write(&with_space, png_bytes(1, 1)).unwrap();
        std::fs::write(&plain, png_bytes(1, 1)).unwrap();
        std::fs::write(&text_file, b"hi").unwrap();

        // A single path
        assert_eq!(
            image_paths(&plain.display().to_string()),
            vec![plain.clone()]
        );
        // Quoted, and with escaped spaces
        assert_eq!(
            image_paths(&format!("\"{}\"", with_space.display())),
            vec![with_space.clone()]
        );
        assert_eq!(
            image_paths(&with_space.display().to_string().replace(' ', "\\ ")),
            vec![with_space.clone()]
        );
        // Several files, one per line
        let two = format!("{}\n{}", plain.display(), with_space.display());
        assert_eq!(image_paths(&two), vec![plain.clone(), with_space.clone()]);
        // Plain text, other files and missing files don't count
        assert!(image_paths("look at this function").is_empty());
        assert!(image_paths(&text_file.display().to_string()).is_empty());
        assert!(image_paths("/no/such/file.png").is_empty());
        // A path inside text doesn't count either: the user's text must not be swallowed
        assert!(image_paths(&format!("look at {}", plain.display())).is_empty());
        assert!(image_paths(&format!("{}\nhello", plain.display())).is_empty());

        std::fs::remove_file(&with_space).unwrap();
        std::fs::remove_file(&plain).unwrap();
        std::fs::remove_file(&text_file).unwrap();
    }
}

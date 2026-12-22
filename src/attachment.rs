//! Image attachments: read from the clipboard or a file, shrink to a size the model accepts, encode as base64.
//!
//! Models only accept image formats like PNG / JPEG, not raw pixels: the clipboard gives RGBA, which has to be encoded first.
//! An image in the request is just a base64 string, put straight into UserContent::Image

use std::io::Cursor;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use image::{DynamicImage, ImageFormat};

use crate::session::ImageIn;

/// Longest side at most this many pixels. Anthropic recommends at most 1568; larger images get shrunk by the server anyway, wasting tokens
const MAX_SIDE: u32 = 1568;
/// Raw image at most this big. Anthropic's limit is 5MB per image; above that, PNG becomes JPEG
const MAX_BYTES: usize = 5 * 1024 * 1024;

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
    encode(DynamicImage::ImageRgba8(image), true)
}

/// Image file -> attachment
pub fn from_file(path: &Path) -> anyhow::Result<Attachment> {
    let bytes = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    let format = image::guess_format(&bytes).context("this is not an image")?;
    let mime = match format {
        ImageFormat::Png => "image/png",
        ImageFormat::Jpeg => "image/jpeg",
        _ => bail!("only PNG and JPEG are supported: {}", path.display()),
    };
    let image = image::load_from_memory_with_format(&bytes, format)
        .context("could not decode the image")?;
    let (width, height) = (image.width(), image.height());
    // Send it as is when size and dimensions are fine: re-encoding a JPEG photo makes it bigger and takes time
    if width.max(height) <= MAX_SIDE && bytes.len() <= MAX_BYTES {
        return Ok(Attachment {
            mime,
            data: STANDARD.encode(&bytes),
            width,
            height,
        });
    }
    encode(image, mime == "image/png")
}

/// Shrink (if needed), then encode as base64. prefer_png: try PNG first, switch to JPEG when it's over the size limit
fn encode(image: DynamicImage, prefer_png: bool) -> anyhow::Result<Attachment> {
    let image = shrink(image);
    let (width, height) = (image.width(), image.height());
    let (mime, bytes) = if prefer_png {
        let png = to_bytes(&image, ImageFormat::Png)?;
        if png.len() <= MAX_BYTES {
            ("image/png", png)
        } else {
            ("image/jpeg", to_bytes(&image, ImageFormat::Jpeg)?)
        }
    } else {
        ("image/jpeg", to_bytes(&image, ImageFormat::Jpeg)?)
    };
    Ok(Attachment {
        mime,
        data: STANDARD.encode(&bytes),
        width,
        height,
    })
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
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(extension.as_str(), "png" | "jpg" | "jpeg") && path.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file in the temp directory; the name includes the process id so tests don't collide
    fn temp_file(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("capy-attachment-{}-{name}", std::process::id()))
    }

    fn png_bytes(width: u32, height: u32) -> Vec<u8> {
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

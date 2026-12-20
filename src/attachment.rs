//! 图片附件：从剪贴板或文件读进来，缩到模型能接受的大小，编码成 base64。
//!
//! 模型只认 PNG / JPEG 这类图片格式，不认识原始像素：剪贴板给的是 RGBA，要先编码。
//! 请求里的图片就是一段 base64 字符串，直接放进 UserContent::Image

use std::io::Cursor;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use image::{DynamicImage, ImageFormat};

/// 长边最多这么多像素。Anthropic 建议不超过 1568，再大也会被服务器缩下去，白花 token
const MAX_SIDE: u32 = 1568;
/// 原始图片最多这么大。Anthropic 单张上限 5MB，超了就把 PNG 换成 JPEG
const MAX_BYTES: usize = 5 * 1024 * 1024;

/// 一张挂在用户消息上的图片
#[derive(Debug, Clone)]
pub struct Attachment {
    /// image/png 或 image/jpeg。发请求时放在 media_type 里
    pub mime: &'static str,
    /// base64 编码的图片数据，不带 data: 前缀
    pub data: String,
    pub width: u32,
    pub height: u32,
}

impl Attachment {
    /// 屏幕上显示这张图用的说明
    pub fn label(&self) -> String {
        format!("[image {}×{}]", self.width, self.height)
    }
}

/// 剪贴板里的原始像素（RGBA）→ 附件
pub fn from_rgba(width: u32, height: u32, rgba: &[u8]) -> anyhow::Result<Attachment> {
    let image = image::RgbaImage::from_raw(width, height, rgba.to_vec())
        .context("剪贴板里的图片数据不对")?;
    encode(DynamicImage::ImageRgba8(image), true)
}

/// 图片文件 → 附件
pub fn from_file(path: &Path) -> anyhow::Result<Attachment> {
    let bytes = std::fs::read(path).with_context(|| format!("读不了 {}", path.display()))?;
    let format = image::guess_format(&bytes).context("这不是一张图片")?;
    let mime = match format {
        ImageFormat::Png => "image/png",
        ImageFormat::Jpeg => "image/jpeg",
        _ => bail!("只支持 PNG 和 JPEG：{}", path.display()),
    };
    let image = image::load_from_memory_with_format(&bytes, format).context("图片解码失败")?;
    let (width, height) = (image.width(), image.height());
    // 尺寸和大小都合适就原样发：JPEG 照片重新编码会变大，也费时间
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

/// 缩小（需要的话）再编码成 base64。prefer_png：先试 PNG，超过大小上限就换成 JPEG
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

/// 长边超过 MAX_SIDE 就等比缩小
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
        .context("图片编码失败")?;
    Ok(bytes)
}

/// 粘贴进来的文字是不是一串图片文件路径。把文件拖进终端、从访达复制文件，
/// 终端贴进来的都是一串路径——这条路在 SSH 远程时也能用
pub fn image_paths(text: &str) -> Vec<PathBuf> {
    let paths: Vec<PathBuf> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(clean_path)
        .collect();
    // 有一条不是图片路径就都不算：普通文字里夹了个文件路径的话，不能把文字吞掉
    if paths.is_empty() || !paths.iter().all(|path| is_image_file(path)) {
        return Vec::new();
    }
    paths
}

/// 路径外面可能包着引号、空格可能被反斜杠转义，去掉它们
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

/// 确实存在、并且扩展名是 PNG 或 JPEG 的文件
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

    /// 临时目录里的一个文件，名字带进程号，测试之间不会撞
    fn temp_file(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("wren-attachment-{}-{name}", std::process::id()))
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
        // 2x2 的红色图
        let rgba = [255u8, 0, 0, 255].repeat(4);
        let attachment = from_rgba(2, 2, &rgba).unwrap();
        assert_eq!(attachment.mime, "image/png");
        assert_eq!((attachment.width, attachment.height), (2, 2));
        let bytes = STANDARD.decode(&attachment.data).unwrap();
        assert_eq!(&bytes[..4], b"\x89PNG");
        assert_eq!(attachment.label(), "[image 2×2]");
    }

    #[test]
    fn large_images_are_shrunk() {
        // 长边 1600 的细条，缩完长边应该是 1568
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
        // 尺寸合适时原样发，不重新编码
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
        let with_space = dir.join(format!("wren attachment {}.png", std::process::id()));
        let plain = temp_file("paste.png");
        let text_file = temp_file("paste.txt");
        std::fs::write(&with_space, png_bytes(1, 1)).unwrap();
        std::fs::write(&plain, png_bytes(1, 1)).unwrap();
        std::fs::write(&text_file, b"hi").unwrap();

        // 单个路径
        assert_eq!(
            image_paths(&plain.display().to_string()),
            vec![plain.clone()]
        );
        // 带引号、空格被转义
        assert_eq!(
            image_paths(&format!("\"{}\"", with_space.display())),
            vec![with_space.clone()]
        );
        assert_eq!(
            image_paths(&with_space.display().to_string().replace(' ', "\\ ")),
            vec![with_space.clone()]
        );
        // 好几个文件，一行一个
        let two = format!("{}\n{}", plain.display(), with_space.display());
        assert_eq!(image_paths(&two), vec![plain.clone(), with_space.clone()]);
        // 普通文字、别的文件、不存在的文件都不算
        assert!(image_paths("看下这个函数").is_empty());
        assert!(image_paths(&text_file.display().to_string()).is_empty());
        assert!(image_paths("/no/such/file.png").is_empty());
        // 文字里夹着路径也不算：不能把用户的文字吞掉
        assert!(image_paths(&format!("看下 {}", plain.display())).is_empty());
        assert!(image_paths(&format!("{}\nhello", plain.display())).is_empty());

        std::fs::remove_file(&with_space).unwrap();
        std::fs::remove_file(&plain).unwrap();
        std::fs::remove_file(&text_file).unwrap();
    }
}

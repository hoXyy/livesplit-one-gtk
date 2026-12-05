//! Loading of images embedded in split notes (`![alt](src)`).
//!
//! Everything in here is plain Rust without GTK types so it can run on a
//! worker thread: resolving the image source, reading or downloading the
//! bytes and decoding them into RGBA pixels.

use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::{Duration, SystemTime},
};

use anyhow::{bail, Context, Result};

/// Decoded images are shrunk to fit within this box to keep memory in check.
const MAX_DECODED_SIZE: u32 = 1600;
/// Remote images larger than this are refused.
const MAX_DOWNLOAD_BYTES: u64 = 25 * 1024 * 1024;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageSource {
    Remote(String),
    Local(PathBuf),
}

impl ImageSource {
    /// Resolves the destination of a markdown image. Relative paths are
    /// resolved against `base_dir` (the folder of the notes file).
    pub fn resolve(dest: &str, base_dir: Option<&Path>) -> Option<Self> {
        let dest = dest.trim();
        if dest.is_empty() {
            return None;
        }
        let lower = dest.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            return Some(Self::Remote(dest.to_owned()));
        }
        let path = if let Some(path) = dest.strip_prefix("file://") {
            PathBuf::from(path)
        } else if lower.contains("://") || lower.starts_with("data:") {
            return None;
        } else if let Some(rest) = dest.strip_prefix("~/") {
            directories::BaseDirs::new()?.home_dir().join(rest)
        } else {
            PathBuf::from(dest)
        };
        if path.is_absolute() {
            Some(Self::Local(path))
        } else {
            Some(Self::Local(base_dir?.join(path)))
        }
    }

    /// A key that identifies this image's current contents. Local files
    /// include their modification time so edited images get reloaded.
    pub fn cache_key(&self) -> String {
        match self {
            Self::Remote(url) => url.clone(),
            Self::Local(path) => {
                let modified = std::fs::metadata(path)
                    .and_then(|metadata| metadata.modified())
                    .ok()
                    .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
                    .map_or(0, |duration| duration.as_nanos());
                format!("{}@{modified}", path.display())
            }
        }
    }
}

/// SVGs are rasterized at this multiple of their own size so they stay sharp
/// on HiDPI screens; they are still shown at their own size.
const SVG_OVERSAMPLING: f32 = 2.0;

pub struct DecodedImage {
    /// Size of `rgba` in pixels.
    pub width: u32,
    pub height: u32,
    /// Tightly packed, non-premultiplied RGBA8 pixels.
    pub rgba: Vec<u8>,
    /// Size the image should be shown at. Differs from the pixel size for
    /// SVGs, which are rendered at a higher resolution.
    pub display_width: u32,
    pub display_height: u32,
}

/// Reads (or downloads) and decodes an image. Blocking: call it off the UI
/// thread.
pub fn load(source: &ImageSource) -> Result<DecodedImage> {
    let (bytes, resources_dir) = match source {
        ImageSource::Local(path) => (
            std::fs::read(path).with_context(|| format!("Failed reading {}", path.display()))?,
            path.parent().map(Path::to_path_buf),
        ),
        ImageSource::Remote(url) => (download(url)?, None),
    };
    if is_svg(&bytes) {
        decode_svg(&bytes, resources_dir)
    } else {
        decode(&bytes)
    }
}

/// Recognizes SVG (and gzip-compressed SVGZ) by content, since remote URLs
/// often have no telling extension.
fn is_svg(bytes: &[u8]) -> bool {
    if bytes.starts_with(&[0x1f, 0x8b]) {
        return true;
    }
    let head = &bytes[..bytes.len().min(4096)];
    let text = String::from_utf8_lossy(head);
    let text = text.trim_start_matches('\u{feff}').trim_start();
    text.starts_with('<') && text.contains("<svg")
}

fn decode_svg(bytes: &[u8], resources_dir: Option<PathBuf>) -> Result<DecodedImage> {
    use resvg::{tiny_skia, usvg};

    static FONTS: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    let fontdb = FONTS
        .get_or_init(|| {
            let mut fonts = usvg::fontdb::Database::new();
            fonts.load_system_fonts();
            Arc::new(fonts)
        })
        .clone();
    let options = usvg::Options {
        resources_dir,
        fontdb,
        ..usvg::Options::default()
    };
    let tree = usvg::Tree::from_data(bytes, &options).context("Invalid SVG image")?;
    let size = tree.size();
    let longest = size.width().max(size.height());
    let scale = SVG_OVERSAMPLING.min(MAX_DECODED_SIZE as f32 / longest);
    let width = ((size.width() * scale).ceil() as u32).max(1);
    let height = ((size.height() * scale).ceil() as u32).max(1);
    let mut pixmap =
        tiny_skia::Pixmap::new(width, height).context("SVG image has an invalid size")?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    let rgba = pixmap
        .pixels()
        .iter()
        .flat_map(|pixel| {
            let color = pixel.demultiply();
            [color.red(), color.green(), color.blue(), color.alpha()]
        })
        .collect();
    Ok(DecodedImage {
        width,
        height,
        rgba,
        display_width: (size.width().round() as u32).max(1),
        display_height: (size.height().round() as u32).max(1),
    })
}

fn download(url: &str) -> Result<Vec<u8>> {
    let response = ureq::AgentBuilder::new()
        .timeout(DOWNLOAD_TIMEOUT)
        .build()
        .get(url)
        .call()
        .with_context(|| format!("Failed downloading {url}"))?;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(MAX_DOWNLOAD_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("Failed downloading {url}"))?;
    if bytes.len() as u64 > MAX_DOWNLOAD_BYTES {
        bail!("Image is larger than {} MiB", MAX_DOWNLOAD_BYTES / 1024 / 1024);
    }
    Ok(bytes)
}

fn decode(bytes: &[u8]) -> Result<DecodedImage> {
    let mut image = image::load_from_memory(bytes).context("Unsupported or corrupt image")?;
    if image.width() > MAX_DECODED_SIZE || image.height() > MAX_DECODED_SIZE {
        image = image.resize(
            MAX_DECODED_SIZE,
            MAX_DECODED_SIZE,
            image::imageops::FilterType::Triangle,
        );
    }
    let rgba = image.into_rgba8();
    Ok(DecodedImage {
        width: rgba.width(),
        height: rgba.height(),
        display_width: rgba.width(),
        display_height: rgba.height(),
        rgba: rgba.into_raw(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_sources() {
        let base = Path::new("/splits");
        assert_eq!(
            ImageSource::resolve("https://example.com/a.png", Some(base)),
            Some(ImageSource::Remote("https://example.com/a.png".into()))
        );
        assert_eq!(
            ImageSource::resolve("img/route.png", Some(base)),
            Some(ImageSource::Local("/splits/img/route.png".into()))
        );
        assert_eq!(
            ImageSource::resolve("/abs/route.png", None),
            Some(ImageSource::Local("/abs/route.png".into()))
        );
        assert_eq!(
            ImageSource::resolve("file:///abs/route.png", None),
            Some(ImageSource::Local("/abs/route.png".into()))
        );
        assert_eq!(ImageSource::resolve("relative.png", None), None);
        assert_eq!(ImageSource::resolve("ftp://example.com/a.png", None), None);
        assert_eq!(ImageSource::resolve("", Some(base)), None);
    }

    #[test]
    fn decodes_and_shrinks_large_images() {
        let mut png = Vec::new();
        image::RgbaImage::new(3200, 100)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let decoded = decode(&png).unwrap();
        assert_eq!((decoded.width, decoded.height), (1600, 50));
        assert_eq!(decoded.rgba.len(), 1600 * 50 * 4);
        assert!(decode(b"not an image").is_err());
    }

    #[test]
    fn renders_svgs_at_double_resolution() {
        let svg = br##"<?xml version="1.0"?>
            <svg xmlns="http://www.w3.org/2000/svg" width="40" height="20">
                <rect width="20" height="20" fill="#ff0000"/>
            </svg>"##;
        assert!(is_svg(svg));
        let image = load_bytes(svg);
        assert_eq!((image.width, image.height), (80, 40));
        assert_eq!((image.display_width, image.display_height), (40, 20));
        assert_eq!(&image.rgba[..4], &[255, 0, 0, 255]);
        // Right half is transparent.
        assert_eq!(image.rgba[(79 * 4) + 3], 0);

        let huge = br#"<svg xmlns="http://www.w3.org/2000/svg" width="4000" height="1000"/>"#;
        let image = load_bytes(huge);
        assert_eq!((image.width, image.height), (1600, 400));

        assert!(!is_svg(b"\x89PNG\r\n"));
        assert!(decode_svg(b"<svg not closed", None).is_err());
    }

    fn load_bytes(bytes: &[u8]) -> DecodedImage {
        decode_svg(bytes, None).unwrap()
    }

    #[test]
    fn loads_local_files() {
        let dir = std::env::temp_dir().join(format!("lso-note-images-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tiny.png");
        image::RgbaImage::new(4, 2).save(&path).unwrap();
        let source = ImageSource::resolve("tiny.png", Some(&dir)).unwrap();
        let decoded = load(&source).unwrap();
        assert_eq!((decoded.width, decoded.height), (4, 2));
        assert!(load(&ImageSource::Local(dir.join("missing.png"))).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

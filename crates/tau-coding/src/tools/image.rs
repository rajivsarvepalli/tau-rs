//! Recognizing images and fitting them within what model providers accept inline.

use std::io::Cursor;

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{AnimationDecoder, DynamicImage, ImageFormat, ImageReader};

use crate::tools::truncate::format_size;

/// Largest attachment sent to a model.
pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
/// Larger source files are not decoded at all.
pub const MAX_SOURCE_IMAGE_BYTES: usize = 50 * 1024 * 1024;
/// Longest side of an attachment, in pixels.
pub const MAX_IMAGE_DIMENSION: u32 = 2_000;
pub const MAX_SOURCE_PIXELS: u64 = 40_000_000;
const MAX_RESIZE_ATTEMPTS: u32 = 12;
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

/// An image ready to attach, and what was done to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessedImage {
    pub data: Vec<u8>,
    pub mime_type: &'static str,
    pub width: u32,
    pub height: u32,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PngKind {
    Static,
    Animated,
    Invalid,
}

fn classify_png(data: &[u8]) -> PngKind {
    let be32 = |at: usize| u32::from_be_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]) as usize;
    if data.len() < 33 || be32(8) != 13 || &data[12..16] != b"IHDR" {
        return PngKind::Invalid;
    }
    let mut offset = PNG_SIGNATURE.len();
    while offset + 12 <= data.len() {
        let length = be32(offset);
        match &data[offset + 4..offset + 8] {
            b"acTL" => return PngKind::Animated,
            b"IDAT" => return PngKind::Static,
            _ => {}
        }
        let next = offset + 12 + length;
        if next <= offset || next > data.len() {
            return PngKind::Invalid;
        }
        offset = next;
    }
    PngKind::Invalid
}

fn valid_bmp_header(data: &[u8]) -> bool {
    if data.len() < 30 {
        return false;
    }
    let le32 = |at: usize| u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]) as u64;
    let le16 = |at: usize| u16::from_le_bytes([data[at], data[at + 1]]);
    let (declared_size, pixel_offset, dib_size) = (le32(2), le32(10), le32(14));
    if declared_size != 0 && declared_size < 26 {
        return false;
    }
    if pixel_offset < 14 + dib_size || (declared_size != 0 && pixel_offset >= declared_size) {
        return false;
    }
    let (planes, bits) = match dib_size {
        12 => (le16(22), le16(24)),
        40..=124 => (le16(26), le16(28)),
        _ => return false,
    };
    planes == 1 && matches!(bits, 1 | 4 | 8 | 16 | 24 | 32)
}

/// The image family the first bytes of a file belong to, supported or not.
pub fn image_family(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\xff\xd8\xff\xf7") {
        Some("image/jxl")
    } else if data.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if data.starts_with(PNG_SIGNATURE) {
        Some("image/png")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if data.starts_with(b"RIFF") && data.len() >= 12 && &data[8..12] == b"WEBP" {
        Some("image/webp")
    } else if data.starts_with(b"BM") {
        Some("image/bmp")
    } else {
        None
    }
}

/// Why a recognized image cannot be attached, for the variants Tau refuses on purpose.
pub fn unsupported_reason(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\xff\xd8\xff\xf7") {
        Some("JPEG XL images are not supported")
    } else if data.starts_with(PNG_SIGNATURE) && classify_png(data) == PngKind::Animated {
        Some("animated PNG images are not supported")
    } else {
        None
    }
}

/// The MIME type of a supported image, judged by content rather than file name.
pub fn supported_mime(data: &[u8]) -> Option<&'static str> {
    match image_family(data)? {
        "image/jpeg" => Some("image/jpeg"),
        "image/png" => (classify_png(data) == PngKind::Static).then_some("image/png"),
        "image/gif" => Some("image/gif"),
        "image/webp" => (data.len() >= 16 && matches!(&data[12..16], b"VP8 " | b"VP8L" | b"VP8X")).then_some("image/webp"),
        "image/bmp" => valid_bmp_header(data).then_some("image/bmp"),
        _ => None,
    }
}

fn is_animated(data: &[u8], mime_type: &str) -> bool {
    match mime_type {
        "image/gif" => image::codecs::gif::GifDecoder::new(Cursor::new(data)).map(|decoder| decoder.into_frames().take(2).count() > 1).unwrap_or(false),
        "image/webp" => image::codecs::webp::WebPDecoder::new(Cursor::new(data)).map(|decoder| decoder.has_animation()).unwrap_or(false),
        _ => false,
    }
}

fn encode(image: &DynamicImage, mime_type: &str, attempt: u32) -> Result<Vec<u8>, String> {
    let mut output = Vec::new();
    if mime_type == "image/jpeg" {
        let quality = 90u32.saturating_sub(attempt * 8).max(45) as u8;
        JpegEncoder::new_with_quality(&mut output, quality).encode_image(&image.to_rgb8()).map_err(|error| error.to_string())?;
    } else {
        image.write_to(&mut Cursor::new(&mut output), ImageFormat::Png).map_err(|error| error.to_string())?;
    }
    Ok(output)
}

/// Check an image and, if it is too large or in a format providers do not take, resize or
/// convert it. Images are never enlarged and keep their aspect ratio.
pub fn process_image(data: &[u8], mime_type: &'static str) -> Result<ProcessedImage, String> {
    if data.len() > MAX_SOURCE_IMAGE_BYTES {
        return Err(format!("source is {}, exceeding the {} processing limit", format_size(data.len()), format_size(MAX_SOURCE_IMAGE_BYTES)));
    }
    let reader = ImageReader::new(Cursor::new(data)).with_guessed_format().map_err(|error| format!("could not decode a valid image ({error})"))?;
    let (width, height) = reader.into_dimensions().map_err(|error| format!("could not decode a valid image ({error})"))?;
    if width == 0 || height == 0 {
        return Err("could not decode a valid image (image dimensions must be positive)".to_owned());
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels > MAX_SOURCE_PIXELS {
        return Err(format!("image has {pixels} pixels, exceeding the {MAX_SOURCE_PIXELS}-pixel processing limit"));
    }

    let needs_conversion = mime_type == "image/bmp";
    let needs_resize = width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION || data.len() > MAX_IMAGE_BYTES;
    if !needs_conversion && !needs_resize {
        return Ok(ProcessedImage { data: data.to_vec(), mime_type, width, height, notes: Vec::new() });
    }
    if is_animated(data, mime_type) {
        return Err("animated image exceeds inline limits and cannot be resized without losing animation".to_owned());
    }

    let mut reader = ImageReader::new(Cursor::new(data)).with_guessed_format().map_err(|error| format!("could not decode image pixels ({error})"))?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_SOURCE_PIXELS * 8);
    reader.limits(limits);
    let mut image = reader.decode().map_err(|error| format!("could not decode image pixels ({error})"))?;

    // JPEG stays JPEG; everything else is re-encoded as PNG, which every provider accepts.
    let output_mime = if mime_type == "image/jpeg" { "image/jpeg" } else { "image/png" };
    let mut notes = Vec::new();
    if output_mime != mime_type {
        notes.push(format!("Image converted from {mime_type} to {output_mime}."));
    }
    if width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
        image = image.resize(MAX_IMAGE_DIMENSION, MAX_IMAGE_DIMENSION, FilterType::Lanczos3);
    }
    for attempt in 0..MAX_RESIZE_ATTEMPTS {
        let encoded = encode(&image, output_mime, attempt).map_err(|error| format!("could not encode processed image ({error})"))?;
        if encoded.len() <= MAX_IMAGE_BYTES {
            let (final_width, final_height) = (image.width(), image.height());
            if (final_width, final_height) != (width, height) {
                notes.push(format!("Image resized from {width}x{height} to {final_width}x{final_height}."));
            }
            return Ok(ProcessedImage { data: encoded, mime_type: output_mime, width: final_width, height: final_height, notes });
        }
        let next_width = ((f64::from(image.width()) * 0.8) as u32).max(1);
        let next_height = ((f64::from(image.height()) * 0.8) as u32).max(1);
        if (next_width, next_height) == (image.width(), image.height()) {
            break;
        }
        image = image.resize_exact(next_width, next_height, FilterType::Lanczos3);
    }
    Err(format!("could not resize image below the {} attachment limit", format_size(MAX_IMAGE_BYTES)))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    pub(crate) fn encoded(width: u32, height: u32, format: ImageFormat) -> Vec<u8> {
        let image = RgbImage::from_fn(width, height, |x, y| Rgb([(x % 251) as u8, (y % 241) as u8, ((x + y) % 239) as u8]));
        let mut bytes = Vec::new();
        DynamicImage::ImageRgb8(image).write_to(&mut Cursor::new(&mut bytes), format).unwrap();
        bytes
    }

    #[test]
    fn images_are_recognized_by_content() {
        let png = encoded(4, 4, ImageFormat::Png);
        assert_eq!(supported_mime(&png), Some("image/png"));
        assert_eq!(supported_mime(&encoded(4, 4, ImageFormat::Jpeg)), Some("image/jpeg"));
        assert_eq!(supported_mime(&encoded(4, 4, ImageFormat::Gif)), Some("image/gif"));
        assert_eq!(supported_mime(&encoded(4, 4, ImageFormat::Bmp)), Some("image/bmp"));
        assert_eq!(supported_mime(&encoded(4, 4, ImageFormat::WebP)), Some("image/webp"));
        assert_eq!(supported_mime(b"plain text"), None);
        assert_eq!(supported_mime(b"BM not really a bitmap at all, just text"), None);
        assert_eq!(image_family(b"\xff\xd8\xff\xf7rest"), Some("image/jxl"));
        assert_eq!(unsupported_reason(b"\xff\xd8\xff\xf7rest"), Some("JPEG XL images are not supported"));
        assert_eq!(unsupported_reason(&png), None);
    }

    #[test]
    fn animated_pngs_are_refused() {
        let mut apng = PNG_SIGNATURE.to_vec();
        apng.extend_from_slice(&[0, 0, 0, 13]);
        apng.extend_from_slice(b"IHDR");
        apng.extend_from_slice(&[0; 17]);
        apng.extend_from_slice(&[0, 0, 0, 8]);
        apng.extend_from_slice(b"acTL");
        apng.extend_from_slice(&[0; 12]);
        assert_eq!(unsupported_reason(&apng), Some("animated PNG images are not supported"));
        assert_eq!(supported_mime(&apng), None);
    }

    #[test]
    fn small_images_pass_through_and_large_or_bmp_images_are_normalized() {
        let small = encoded(64, 48, ImageFormat::Png);
        let processed = process_image(&small, "image/png").unwrap();
        assert_eq!(processed.data, small);
        assert!(processed.notes.is_empty());

        let wide = encoded(2600, 1300, ImageFormat::Jpeg);
        let processed = process_image(&wide, "image/jpeg").unwrap();
        assert_eq!((processed.width, processed.height, processed.mime_type), (2000, 1000, "image/jpeg"));
        assert_eq!(processed.notes, ["Image resized from 2600x1300 to 2000x1000."]);

        let bitmap = encoded(32, 32, ImageFormat::Bmp);
        let processed = process_image(&bitmap, "image/bmp").unwrap();
        assert_eq!(processed.mime_type, "image/png");
        assert_eq!(processed.notes, ["Image converted from image/bmp to image/png."]);
        assert_eq!(supported_mime(&processed.data), Some("image/png"));

        let error = process_image(b"\x89PNG\r\n\x1a\nbroken", "image/png").unwrap_err();
        assert!(error.starts_with("could not decode a valid image"), "{error}");
    }
}

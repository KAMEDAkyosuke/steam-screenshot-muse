//! Makes a screenshot fit Muse's limit: 2 MiB, as JPEG or PNG.

use std::io::Cursor;
use std::path::Path;

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;

/// The SDK's MAX_IMAGE_BYTES.
pub const MAX_BYTES: usize = 2 * 1024 * 1024;

pub struct Picture {
    pub data: Vec<u8>,
    pub mime_type: &'static str,
    pub filename: String,
}

/// Reads an image. One over the limit is encoded again as JPEG, at a lower
/// quality and then smaller, until it fits; the file itself is not changed.
pub fn load(path: &Path) -> Result<Picture, String> {
    let data = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mime_type = if data.starts_with(b"\xFF\xD8\xFF") {
        "image/jpeg"
    } else if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else {
        return Err(format!("{} is not a JPEG or PNG image", path.display()));
    };
    let filename = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if data.len() <= MAX_BYTES {
        return Ok(Picture { data, mime_type, filename });
    }
    let data = shrink(&data, MAX_BYTES).map_err(|e| format!("{}: {e}", path.display()))?;
    let stem = path.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    Ok(Picture { data, mime_type: "image/jpeg", filename: format!("{stem}.jpg") })
}

fn shrink(data: &[u8], limit: usize) -> Result<Vec<u8>, String> {
    let mut picture = image::load_from_memory(data).map_err(|e| e.to_string())?.to_rgb8();
    loop {
        for quality in [90, 80, 70] {
            let mut out = Cursor::new(Vec::new());
            JpegEncoder::new_with_quality(&mut out, quality).encode_image(&picture).map_err(|e| e.to_string())?;
            let out = out.into_inner();
            if out.len() <= limit {
                return Ok(out);
            }
        }
        let (w, h) = (picture.width() * 3 / 4, picture.height() * 3 / 4);
        if w == 0 || h == 0 {
            return Err("cannot be made small enough".to_string());
        }
        picture = image::imageops::resize(&picture, w, h, FilterType::Triangle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shrinks_to_the_limit() {
        // Noise, which JPEG compresses badly.
        let mut x = 1u32;
        let noise = image::RgbImage::from_fn(400, 300, |_, _| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            image::Rgb([(x >> 24) as u8, (x >> 16) as u8, (x >> 8) as u8])
        });
        let mut png = Cursor::new(Vec::new());
        noise.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let out = shrink(png.get_ref(), 30_000).unwrap();
        assert!(out.len() <= 30_000);
        assert!(image::load_from_memory(&out).unwrap().width() < 400);
    }
}

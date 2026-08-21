//! Conversions between Windows clipboard representations and the portable wire formats.
//!
//! Three Windows formats need translating:
//!
//! * `CF_DIB` is a bitmap *without* the 14-byte file header, so it cannot be handed to a
//!   decoder directly.
//! * `CF_HTML` wraps the markup in a header of byte offsets that must be recomputed.
//! * `CF_HDROP` is a `DROPFILES` struct followed by a double-null-terminated list of
//!   UTF-16 paths.

use crate::{Error, Result};
use std::path::{Path, PathBuf};

/// Size of `BITMAPFILEHEADER`, the part `CF_DIB` omits.
const BMP_FILE_HEADER_LEN: usize = 14;
/// Offset of `biBitCount` within `BITMAPINFOHEADER`.
const BI_BIT_COUNT_OFFSET: usize = 14;
/// Offset of `biCompression` within `BITMAPINFOHEADER`.
const BI_COMPRESSION_OFFSET: usize = 16;
/// Offset of `biClrUsed` within `BITMAPINFOHEADER`.
const BI_CLR_USED_OFFSET: usize = 32;
/// `BI_BITFIELDS` — masks follow a 40-byte header.
const BI_BITFIELDS: u32 = 3;
/// Byte layout of `DROPFILES`: `pFiles`, `POINT`, `fNC`, `fWide`.
const DROPFILES_HEADER_LEN: usize = 20;

fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    bytes
        .get(offset..offset + 4)
        .map(|s| u32::from_le_bytes(s.try_into().unwrap()))
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Option<u16> {
    bytes
        .get(offset..offset + 2)
        .map(|s| u16::from_le_bytes(s.try_into().unwrap()))
}

/// Wraps raw `CF_DIB` bytes in a BMP file header and re-encodes them as PNG.
pub fn dib_to_png(dib: &[u8]) -> Result<Vec<u8>> {
    let header_size = read_u32_le(dib, 0)
        .ok_or_else(|| Error::Api("DIB is too short to hold a header".into()))?
        as usize;
    if header_size < 12 || header_size > dib.len() {
        return Err(Error::Api(format!("implausible DIB header size {header_size}")));
    }

    let bit_count = read_u16_le(dib, BI_BIT_COUNT_OFFSET).unwrap_or(0);
    let clr_used = read_u32_le(dib, BI_CLR_USED_OFFSET).unwrap_or(0) as usize;
    let compression = read_u32_le(dib, BI_COMPRESSION_OFFSET).unwrap_or(0);

    // Images of 8 bits or fewer carry a palette between the header and the pixels; its
    // size must be included when computing where the pixel data starts.
    let palette_entries = if bit_count <= 8 {
        if clr_used > 0 {
            clr_used
        } else {
            1usize << bit_count
        }
    } else {
        clr_used
    };
    let palette_bytes = palette_entries * 4;
    // A 40-byte BITMAPINFOHEADER with BI_BITFIELDS is followed by 3 (or 4) colour masks
    // that are *not* part of biSize. Snipping Tool 32-bit screenshots use this layout.
    let extra_masks = if compression == BI_BITFIELDS && header_size == 40 {
        if bit_count == 32 { 16 } else { 12 }
    } else {
        0
    };
    let pixel_offset = BMP_FILE_HEADER_LEN + header_size + palette_bytes + extra_masks;

    let total = BMP_FILE_HEADER_LEN + dib.len();
    let mut bmp = Vec::with_capacity(total);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&(total as u32).to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes()); // reserved
    bmp.extend_from_slice(&(pixel_offset as u32).to_le_bytes());
    bmp.extend_from_slice(dib);

    let img = image::load_from_memory_with_format(&bmp, image::ImageFormat::Bmp)
        .map_err(|e| Error::Api(format!("could not decode clipboard bitmap: {e}")))?;

    let mut png = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .map_err(|e| Error::Api(format!("could not encode PNG: {e}")))?;
    Ok(png)
}

/// Accepts PNG clipboard bytes, which GlobalAlloc often pads past IEND.
pub fn png_bytes_to_png(bytes: &[u8]) -> Result<Vec<u8>> {
    let start = bytes
        .windows(8)
        .position(|w| w == b"\x89PNG\r\n\x1a\n")
        .ok_or_else(|| Error::Api("clipboard PNG is missing the PNG signature".into()))?;
    let png = &bytes[start..];
    let img = image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .map_err(|e| Error::Api(format!("could not decode clipboard PNG: {e}")))?;
    let mut out = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .map_err(|e| Error::Api(format!("could not re-encode PNG: {e}")))?;
    Ok(out)
}

/// Decodes PNG and produces `CF_DIB` bytes: a BMP with its file header stripped.
///
/// The image is flattened to 24-bit RGB. A 32-bit DIB carries an alpha channel that many
/// Windows applications ignore, pasting transparent regions as black; discarding alpha
/// produces a correct-looking paste everywhere.
pub fn png_to_dib(png: &[u8]) -> Result<Vec<u8>> {
    let img = image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .map_err(|e| Error::Api(format!("could not decode PNG: {e}")))?;

    let mut bmp = Vec::new();
    image::DynamicImage::ImageRgb8(img.to_rgb8())
        .write_to(&mut std::io::Cursor::new(&mut bmp), image::ImageFormat::Bmp)
        .map_err(|e| Error::Api(format!("could not encode bitmap: {e}")))?;

    if bmp.len() <= BMP_FILE_HEADER_LEN {
        return Err(Error::Api("encoded bitmap is empty".into()));
    }
    Ok(bmp.split_off(BMP_FILE_HEADER_LEN))
}

/// Extracts the fragment from a `CF_HTML` payload.
///
/// Prefers the `<!--StartFragment-->` markers over the numeric offsets in the header:
/// the offsets are frequently wrong in payloads written by third-party applications,
/// whereas the comment markers are reliable.
pub fn parse_cf_html(payload: &str) -> Option<String> {
    const START: &str = "<!--StartFragment-->";
    const END: &str = "<!--EndFragment-->";

    if let (Some(s), Some(e)) = (payload.find(START), payload.find(END)) {
        if s + START.len() <= e {
            return Some(payload[s + START.len()..e].trim().to_string());
        }
    }

    // Fall back to the declared offsets when the markers are absent.
    let start = header_value(payload, "StartFragment")?;
    let end = header_value(payload, "EndFragment")?;
    payload
        .get(start..end)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn header_value(payload: &str, key: &str) -> Option<usize> {
    let line = payload
        .lines()
        .find(|l| l.starts_with(key) && l.as_bytes().get(key.len()) == Some(&b':'))?;
    line[key.len() + 1..].trim().parse().ok()
}

/// Builds a `CF_HTML` payload around a fragment.
///
/// Offsets are byte counts into the finished payload, and the header declaring them
/// changes length as they grow. Fixed ten-digit zero-padded fields keep the header a
/// constant size, so the offsets can be computed once rather than iterated to a fixed
/// point.
pub fn build_cf_html(fragment: &str) -> String {
    const PREFIX: &str = "<html><body>\r\n<!--StartFragment-->";
    const SUFFIX: &str = "<!--EndFragment-->\r\n</body></html>";

    let header_template = "Version:0.9\r\n\
         StartHTML:0000000000\r\n\
         EndHTML:0000000000\r\n\
         StartFragment:0000000000\r\n\
         EndFragment:0000000000\r\n";
    let header_len = header_template.len();

    let start_html = header_len;
    let start_fragment = start_html + PREFIX.len();
    let end_fragment = start_fragment + fragment.len();
    let end_html = end_fragment + SUFFIX.len();

    format!(
        "Version:0.9\r\n\
         StartHTML:{start_html:010}\r\n\
         EndHTML:{end_html:010}\r\n\
         StartFragment:{start_fragment:010}\r\n\
         EndFragment:{end_fragment:010}\r\n\
         {PREFIX}{fragment}{SUFFIX}"
    )
}

/// Reads the paths out of a `CF_HDROP` payload.
pub fn parse_hdrop(bytes: &[u8]) -> Result<Vec<PathBuf>> {
    let files_offset = read_u32_le(bytes, 0)
        .ok_or_else(|| Error::Api("HDROP is too short".into()))? as usize;
    let wide = read_u32_le(bytes, 16).unwrap_or(0) != 0;

    let list = bytes
        .get(files_offset..)
        .ok_or_else(|| Error::Api("HDROP offset is out of range".into()))?;

    if !wide {
        // Every modern application writes the wide variant; the ANSI form would need a
        // codepage conversion to interpret correctly, so it is refused rather than
        // guessed at.
        return Err(Error::Unsupported("ANSI file lists on the clipboard"));
    }

    let units: Vec<u16> = list
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();

    let mut paths = Vec::new();
    for segment in units.split(|&u| u == 0) {
        if segment.is_empty() {
            // An empty segment is the terminating double null.
            break;
        }
        paths.push(PathBuf::from(String::from_utf16_lossy(segment)));
    }
    Ok(paths)
}

/// Builds a `CF_HDROP` payload from absolute paths.
pub fn build_hdrop(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = Vec::with_capacity(DROPFILES_HEADER_LEN + paths.len() * 64);
    out.extend_from_slice(&(DROPFILES_HEADER_LEN as u32).to_le_bytes()); // pFiles
    out.extend_from_slice(&0u32.to_le_bytes()); // pt.x
    out.extend_from_slice(&0u32.to_le_bytes()); // pt.y
    out.extend_from_slice(&0u32.to_le_bytes()); // fNC
    out.extend_from_slice(&1u32.to_le_bytes()); // fWide: paths are UTF-16

    for path in paths {
        for unit in encode_wide(path) {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        out.extend_from_slice(&0u16.to_le_bytes());
    }
    // Terminating null for the list itself.
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn encode_wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_survives_a_round_trip() {
        let fragment = "<b>hello</b> world";
        let payload = build_cf_html(fragment);
        assert_eq!(parse_cf_html(&payload).as_deref(), Some(fragment));
    }

    #[test]
    fn html_offsets_point_at_the_real_fragment() {
        let fragment = "<i>offset check</i>";
        let payload = build_cf_html(fragment);

        let start = header_value(&payload, "StartFragment").unwrap();
        let end = header_value(&payload, "EndFragment").unwrap();
        assert_eq!(
            &payload[start..end],
            fragment,
            "declared offsets must bracket the fragment exactly"
        );

        let end_html = header_value(&payload, "EndHTML").unwrap();
        assert_eq!(end_html, payload.len(), "EndHTML must equal the total length");
    }

    #[test]
    fn html_from_other_applications_parses_via_markers() {
        // Deliberately wrong offsets, as many real applications emit.
        let payload = "Version:0.9\r\n\
             StartHTML:0000000999\r\n\
             EndHTML:0000000999\r\n\
             StartFragment:0000000999\r\n\
             EndFragment:0000000999\r\n\
             <html><body><!--StartFragment--><p>real</p><!--EndFragment--></body></html>";
        assert_eq!(parse_cf_html(payload).as_deref(), Some("<p>real</p>"));
    }

    #[test]
    fn non_html_payloads_yield_nothing() {
        assert_eq!(parse_cf_html("just some text"), None);
    }

    #[test]
    fn hdrop_survives_a_round_trip() {
        let paths = vec![
            PathBuf::from("C:\\Users\\test\\a.txt"),
            PathBuf::from("C:\\Users\\test\\folder"),
        ];
        let blob = build_hdrop(&paths);
        assert_eq!(parse_hdrop(&blob).unwrap(), paths);
    }

    #[test]
    fn hdrop_handles_non_ascii_paths() {
        // Chinese and emoji in filenames are common and must survive UTF-16 encoding.
        let paths = vec![PathBuf::from("C:\\文档\\报告 v2.docx")];
        let blob = build_hdrop(&paths);
        assert_eq!(parse_hdrop(&blob).unwrap(), paths);
    }

    #[test]
    fn an_empty_selection_produces_an_empty_list() {
        let blob = build_hdrop(&[]);
        assert!(parse_hdrop(&blob).unwrap().is_empty());
    }

    #[test]
    fn truncated_hdrop_is_rejected() {
        assert!(parse_hdrop(&[0u8; 2]).is_err());
    }

    #[test]
    fn images_survive_the_dib_round_trip() {
        // Build a small PNG, convert to DIB and back, and check the pixels survive.
        let mut source = image::RgbImage::new(4, 3);
        source.put_pixel(0, 0, image::Rgb([255, 0, 0]));
        source.put_pixel(3, 2, image::Rgb([0, 0, 255]));

        let mut png = Vec::new();
        image::DynamicImage::ImageRgb8(source.clone())
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();

        let dib = png_to_dib(&png).expect("png to dib");
        let back = dib_to_png(&dib).expect("dib to png");

        let decoded = image::load_from_memory(&back).unwrap().to_rgb8();
        assert_eq!(decoded.dimensions(), (4, 3));
        assert_eq!(decoded.get_pixel(0, 0), &image::Rgb([255, 0, 0]));
        assert_eq!(decoded.get_pixel(3, 2), &image::Rgb([0, 0, 255]));
    }

    #[test]
    fn padded_png_clipboard_bytes_still_decode() {
        let mut png = Vec::new();
        image::DynamicImage::ImageRgb8(image::RgbImage::new(2, 2))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        png.extend_from_slice(&[0u8; 64]);
        let cleaned = png_bytes_to_png(&png).expect("padded png");
        assert!(cleaned.starts_with(b"\x89PNG"));
    }

    #[test]
    fn malformed_dib_is_rejected_rather_than_panicking() {
        assert!(dib_to_png(&[]).is_err());
        assert!(dib_to_png(&[0xFF; 8]).is_err());
    }
}

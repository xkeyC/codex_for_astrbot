//! Fork addition: byte-level completeness checks for prompt images.
//!
//! The JPEG decoder accepts a file cut short (a base64 payload an agent
//! truncated, a partial download) and fills the missing part, so the prompt
//! path keeps the truncated bytes and sends them on. Strict decoders on the
//! model server reject them ("invalid JPEG image"), and because chat clients
//! resend the whole history, every later request of the conversation fails.
//! These checks walk the container structure only; they do not decode pixels.

use crate::ImageProcessingError;

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

/// Container formats the prompt path accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SniffedImageFormat {
    Png,
    Jpeg,
    Gif,
    WebP,
}

impl SniffedImageFormat {
    pub fn name(self) -> &'static str {
        match self {
            SniffedImageFormat::Png => "PNG",
            SniffedImageFormat::Jpeg => "JPEG",
            SniffedImageFormat::Gif => "GIF",
            SniffedImageFormat::WebP => "WebP",
        }
    }
}

/// Recognizes PNG, JPEG, GIF and WebP by their leading bytes.
pub fn sniff_image_format(bytes: &[u8]) -> Option<SniffedImageFormat> {
    if bytes.starts_with(PNG_SIGNATURE) {
        Some(SniffedImageFormat::Png)
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(SniffedImageFormat::Jpeg)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(SniffedImageFormat::Gif)
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(SniffedImageFormat::WebP)
    } else {
        None
    }
}

/// Fails when a PNG, JPEG or WebP ends before its structure does.
///
/// Bytes of another format pass: whether they decode is for the decoder to
/// say. GIF is left to the decoder too, which already rejects a cut-off file.
pub fn check_image_complete(bytes: &[u8]) -> Result<(), ImageProcessingError> {
    let Some(format) = sniff_image_format(bytes) else {
        return Ok(());
    };
    let complete = match format {
        SniffedImageFormat::Jpeg => jpeg_is_complete(bytes),
        SniffedImageFormat::Png => png_is_complete(bytes),
        SniffedImageFormat::WebP => webp_is_complete(bytes),
        SniffedImageFormat::Gif => true,
    };
    if complete {
        Ok(())
    } else {
        Err(ImageProcessingError::IncompleteImage {
            format: format.name(),
        })
    }
}

/// Checks an image data URL before it becomes tool output: base64 that
/// decodes, a PNG/JPEG/GIF/WebP payload, and a complete one.
pub fn check_image_data_url(image_url: &str) -> Result<SniffedImageFormat, ImageProcessingError> {
    let bytes = crate::decode_data_url(image_url, crate::PromptImageDecoder::Legacy)?;
    let format =
        sniff_image_format(&bytes).ok_or_else(|| ImageProcessingError::InvalidDataUrl {
            reason: "the payload is not a PNG, JPEG, GIF or WebP image".to_string(),
        })?;
    check_image_complete(&bytes)?;
    Ok(format)
}

/// Walks the marker segments up to the first scan, then requires an
/// end-of-image marker after it. Inside entropy-coded data 0xFF is always
/// followed by 0x00 or a restart marker, so FF D9 there can only be EOI;
/// before the scan it could sit inside a segment (an EXIF thumbnail).
fn jpeg_is_complete(bytes: &[u8]) -> bool {
    let mut pos = 2; // after SOI
    loop {
        // Markers may be preceded by fill bytes (0xFF).
        if bytes.get(pos) != Some(&0xFF) {
            return false;
        }
        while bytes.get(pos) == Some(&0xFF) {
            pos += 1;
        }
        let Some(&marker) = bytes.get(pos) else {
            return false;
        };
        pos += 1;
        match marker {
            // Standalone markers carry no length.
            0x01 | 0xD0..=0xD7 => continue,
            // EOI before any scan: no image data at all.
            0xD9 => return false,
            _ => {}
        }
        let Some(length) = bytes
            .get(pos..pos + 2)
            .map(|len| usize::from(u16::from_be_bytes([len[0], len[1]])))
        else {
            return false;
        };
        if length < 2 || pos + length > bytes.len() {
            return false;
        }
        pos += length;
        if marker == 0xDA {
            return bytes[pos..].windows(2).any(|pair| pair == [0xFF, 0xD9]);
        }
    }
}

/// Walks the chunks and requires every chunk whole, ending with IEND.
fn png_is_complete(bytes: &[u8]) -> bool {
    let mut pos = PNG_SIGNATURE.len();
    while let Some(header) = bytes.get(pos..pos + 8) {
        let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let end = pos.checked_add(12).and_then(|end| end.checked_add(length));
        match end {
            Some(end) if end <= bytes.len() => {}
            _ => return false,
        }
        if &header[4..8] == b"IEND" {
            return true;
        }
        pos += 12 + length;
    }
    false
}

/// The RIFF header states the file size; a shorter file was cut off.
fn webp_is_complete(bytes: &[u8]) -> bool {
    let riff_size = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    bytes.len() >= riff_size.saturating_add(8)
}

#[cfg(test)]
#[path = "integrity_tests.rs"]
mod tests;

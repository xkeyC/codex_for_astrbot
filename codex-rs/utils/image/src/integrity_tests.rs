use std::io::Cursor;
use std::path::Path;

use image::DynamicImage;
use image::ImageBuffer;
use image::ImageFormat;
use image::Rgb;

use super::*;
use crate::PromptImageDecoder;
use crate::PromptImageMode;
use crate::data_url_from_bytes;
use crate::load_data_url_for_prompt_uncached;
use crate::load_for_prompt_bytes;

fn encoded(format: ImageFormat) -> Vec<u8> {
    let image = ImageBuffer::from_fn(160, 120, |x, y| {
        Rgb([(x % 256) as u8, (y % 256) as u8, ((x * y) % 256) as u8])
    });
    let image = match format {
        ImageFormat::Jpeg => DynamicImage::ImageRgb8(image),
        _ => DynamicImage::ImageRgba8(DynamicImage::ImageRgb8(image).to_rgba8()),
    };
    let mut out = Cursor::new(Vec::new());
    image.write_to(&mut out, format).expect("encode test image");
    out.into_inner()
}

/// Cut points from just past the format signature to one byte short. Fewer
/// bytes are not recognized as the format and are left to the decoder.
fn cuts(len: usize) -> impl Iterator<Item = usize> {
    [12, 20, 64, len / 4, len / 2, len * 3 / 4, len - 2, len - 1].into_iter()
}

#[test]
fn whole_images_pass() {
    for format in [
        ImageFormat::Jpeg,
        ImageFormat::Png,
        ImageFormat::Gif,
        ImageFormat::WebP,
    ] {
        let bytes = encoded(format);
        check_image_complete(&bytes).unwrap_or_else(|e| panic!("{format:?}: {e}"));
        check_image_data_url(&data_url_from_bytes("image/png", &bytes))
            .unwrap_or_else(|e| panic!("{format:?} data URL: {e}"));
    }
}

#[test]
fn cut_off_jpeg_png_and_webp_are_incomplete() {
    for format in [ImageFormat::Jpeg, ImageFormat::Png, ImageFormat::WebP] {
        let bytes = encoded(format);
        for cut in cuts(bytes.len()) {
            let error = check_image_complete(&bytes[..cut])
                .expect_err(&format!("{format:?} cut to {cut} of {} bytes", bytes.len()));
            assert!(
                matches!(error, ImageProcessingError::IncompleteImage { .. }),
                "{format:?} cut to {cut}: {error}"
            );
        }
    }
}

#[test]
fn prompt_path_rejects_a_truncated_jpeg_the_decoder_accepts() {
    let bytes = encoded(ImageFormat::Jpeg);
    // Cut on a 3-byte boundary so the base64 payload is still well formed.
    let truncated = &bytes[..bytes.len() / 2 / 3 * 3];
    let image = image::load_from_memory(truncated);
    assert!(
        image.is_ok(),
        "the JPEG decoder fills a truncated file; if this changes, this check may be redundant"
    );

    let url = data_url_from_bytes("image/jpeg", truncated);
    for decoder in [PromptImageDecoder::Legacy, PromptImageDecoder::Sanitizer] {
        let error = load_data_url_for_prompt_uncached(&url, PromptImageMode::HIGH_DETAIL, decoder)
            .expect_err("a truncated JPEG must not reach the model");
        assert!(
            matches!(
                error,
                ImageProcessingError::IncompleteImage { format: "JPEG" }
            ),
            "{decoder:?}: {error}"
        );
    }
    let error = load_for_prompt_bytes(
        Path::new("shot.jpg"),
        truncated.to_vec(),
        PromptImageMode::ResizeToFit,
    )
    .expect_err("a truncated local JPEG must not reach the model");
    assert!(matches!(
        error,
        ImageProcessingError::IncompleteImage { .. }
    ));
}

#[test]
fn jpeg_with_thumbnail_eoi_before_the_scan_is_still_checked() {
    let bytes = encoded(ImageFormat::Jpeg);
    // An APP1 segment holding FF D9 (as an embedded EXIF thumbnail would).
    let mut app1 = vec![0xFF, 0xE1, 0x00, 0x08, 0xFF, 0xD8, 0x00, 0x00, 0xFF, 0xD9];
    let mut with_thumbnail = bytes[..2].to_vec();
    with_thumbnail.append(&mut app1);
    with_thumbnail.extend_from_slice(&bytes[2..]);
    check_image_complete(&with_thumbnail).expect("whole JPEG with a thumbnail");

    let cut = &with_thumbnail[..with_thumbnail.len() / 2];
    assert!(
        check_image_complete(cut).is_err(),
        "the thumbnail's FF D9 must not count as the image's end"
    );
}

#[test]
fn jpeg_with_bytes_after_eoi_passes() {
    let mut bytes = encoded(ImageFormat::Jpeg);
    bytes.extend_from_slice(b"trailing vendor data");
    check_image_complete(&bytes).expect("data after EOI is tolerated by decoders");
}

#[test]
fn data_url_check_names_what_is_wrong() {
    let bytes = encoded(ImageFormat::Jpeg);
    let not_base64 = "data:image/jpeg;base64,/9j/4AAQ!!!";
    assert!(matches!(
        check_image_data_url(not_base64),
        Err(ImageProcessingError::InvalidDataUrl { .. })
    ));
    let text = data_url_from_bytes("image/png", b"hello, not an image");
    assert!(matches!(
        check_image_data_url(&text),
        Err(ImageProcessingError::InvalidDataUrl { .. })
    ));
    let truncated = data_url_from_bytes("image/jpeg", &bytes[..bytes.len() / 3 * 2 / 3 * 3]);
    let error = check_image_data_url(&truncated).expect_err("truncated");
    assert_eq!(
        error.to_string(),
        "image data is incomplete: the JPEG file ends early (was it truncated?)"
    );
}

#[test]
fn other_bytes_are_left_to_the_decoder() {
    check_image_complete(b"BM not sniffed").expect("unknown formats pass the structure check");
    check_image_complete(&[0xFF, 0xD8, 0xFF, 0xE0]).expect_err("SOI and a cut marker");
}

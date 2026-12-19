//! Lossless WebP on the wire, native image formats at the Windows clipboard.
use anyhow::{Result, ensure};
use image::{DynamicImage, ImageDecoder, ImageFormat};
use std::io::Cursor;

fn decode(mut decoder: impl ImageDecoder) -> Result<DynamicImage> {
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(super::MAX_DATA as u64);
    decoder.set_limits(limits)?;
    ensure!(
        decoder.total_bytes() <= super::MAX_DATA as u64,
        "clipboard image too large"
    );
    Ok(DynamicImage::from_decoder(decoder)?)
}

pub(super) fn to_webp(bytes: &[u8], id: u32) -> Result<Vec<u8>> {
    let input = Cursor::new(bytes);
    let picture = if matches!(id, 8 | 17) {
        decode(image::codecs::bmp::BmpDecoder::new_without_file_header(
            input,
        )?)?
    } else {
        decode(image::codecs::png::PngDecoder::new(input)?)?
    };
    let mut output = Cursor::new(Vec::new());
    picture.write_to(&mut output, ImageFormat::WebP)?;
    Ok(output.into_inner())
}

pub(super) fn from_webp(bytes: &[u8], id: u32) -> Result<Vec<u8>> {
    let picture = decode(image::codecs::webp::WebPDecoder::new(Cursor::new(bytes))?)?;
    if id == 17 {
        // CF_DIBV5: top-down BGRA with explicit alpha and sRGB color space.
        let (w, h) = (picture.width(), picture.height());
        ensure!(
            u64::from(w) * u64::from(h) * 4 + 124 <= super::MAX_DATA as u64,
            "clipboard bitmap too large"
        );
        let mut dib = vec![0; 124];
        for (offset, value) in [
            (0, 124u32),
            (4, w),
            (8, (-(h as i32)) as u32),
            (16, 3),
            (20, w * h * 4),
            (40, 0xff0000),
            (44, 0xff00),
            (48, 0xff),
            (52, 0xff000000),
            (56, 0x73524742),
        ] {
            dib[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib.reserve((w * h * 4) as usize);
        for pixel in picture.into_rgba8().pixels() {
            let [r, g, b, a] = pixel.0;
            dib.extend_from_slice(&[b, g, r, a]);
        }
        return Ok(dib);
    }
    let mut output = Cursor::new(Vec::new());
    if id == 8 {
        DynamicImage::ImageRgb8(picture.into_rgb8()).write_to(&mut output, ImageFormat::Bmp)?;
        let mut dib = output.into_inner();
        dib.drain(..14); // CF_DIB omits BITMAPFILEHEADER.
        Ok(dib)
    } else {
        picture.write_to(&mut output, ImageFormat::Png)?;
        Ok(output.into_inner())
    }
}

//! Minimal PNG and Windows DIB conversion for clipboard images.
//! Supports non-interlaced 8-bit PNG (gray, RGB, palette, gray+alpha, RGBA)
//! and Windows CF_DIB / CF_DIBV5 with 24/32-bit or 8-bit palette pixels.
#![allow(dead_code)]

use anyhow::{Context, Result, bail, ensure};
use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use std::io::{Read, Write};

pub const MAX_IMAGE_PIXELS: u64 = 40_000_000;

pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = i32::from(a) + i32::from(b) - i32::from(c);
    let pa = (p - i32::from(a)).abs();
    let pb = (p - i32::from(b)).abs();
    let pc = (p - i32::from(c)).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

pub fn png_decode(data: &[u8]) -> Result<RgbaImage> {
    ensure!(
        data.len() >= 8 && data[..8] == [137, 80, 78, 71, 13, 10, 26, 10],
        "invalid PNG signature"
    );
    let mut pos = 8usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut depth = 0u8;
    let mut color = 0u8;
    let mut interlace = 0u8;
    let mut palette: Vec<[u8; 3]> = Vec::new();
    let mut idat = Vec::new();
    let mut seen_ihdr = false;
    while pos + 12 <= data.len() {
        let len = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
        let kind = &data[pos + 4..pos + 8];
        pos += 8;
        ensure!(pos.checked_add(len + 4).is_some_and(|end| end <= data.len()), "truncated PNG chunk");
        let body = &data[pos..pos + len];
        pos += len;
        let expected = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap());
        ensure!(crc32(&data[pos - len - 4..pos]) == expected, "PNG chunk CRC mismatch");
        pos += 4;
        match kind {
            b"IHDR" => {
                ensure!(len == 13, "invalid IHDR length");
                width = u32::from_be_bytes(body[0..4].try_into().unwrap());
                height = u32::from_be_bytes(body[4..8].try_into().unwrap());
                depth = body[8];
                color = body[9];
                ensure!(body[10] == 0 && body[11] == 0, "unsupported PNG compression/filter");
                interlace = body[12];
                seen_ihdr = true;
            }
            b"PLTE" => {
                ensure!(len % 3 == 0 && len <= 256 * 3, "invalid PNG palette");
                palette = body.chunks_exact(3).map(|c| [c[0], c[1], c[2]]).collect();
            }
            b"IDAT" => idat.extend_from_slice(body),
            b"IEND" => break,
            _ => {}
        }
    }
    ensure!(seen_ihdr, "PNG missing IHDR");
    ensure!(width > 0 && height > 0, "invalid PNG dimensions");
    ensure!(depth == 8, "unsupported PNG bit depth {depth}");
    ensure!(interlace == 0, "interlaced PNG is not supported");
    ensure!(
        u64::from(width) * u64::from(height) <= MAX_IMAGE_PIXELS,
        "PNG image too large"
    );
    let channels = match color {
        0 => 1usize,
        2 => 3,
        3 => 1,
        4 => 2,
        6 => 4,
        other => bail!("unsupported PNG color type {other}"),
    };
    if color == 3 {
        ensure!(!palette.is_empty(), "indexed PNG missing palette");
    }
    let stride = width as usize * channels;
    let expected_len = (stride + 1)
        .checked_mul(height as usize)
        .context("PNG size overflow")?;
    let mut decoder = ZlibDecoder::new(&idat[..]);
    let mut raw = Vec::with_capacity(expected_len);
    decoder
        .read_to_end(&mut raw)
        .context("PNG zlib decode failed")?;
    ensure!(raw.len() == expected_len, "PNG image data length mismatch");
    let mut pixels = vec![0u8; stride * height as usize];
    let mut previous = vec![0u8; stride];
    for y in 0..height as usize {
        let filter = raw[y * (stride + 1)];
        let src = &raw[y * (stride + 1) + 1..(y + 1) * (stride + 1)];
        let row = &mut pixels[y * stride..(y + 1) * stride];
        for x in 0..stride {
            let left = if x >= channels { row[x - channels] } else { 0 };
            let up = previous[x];
            let up_left = if x >= channels { previous[x - channels] } else { 0 };
            let value = match filter {
                0 => src[x],
                1 => src[x].wrapping_add(left),
                2 => src[x].wrapping_add(up),
                3 => src[x].wrapping_add(((u16::from(left) + u16::from(up)) / 2) as u8),
                4 => src[x].wrapping_add(paeth(left, up, up_left)),
                other => bail!("unsupported PNG filter {other}"),
            };
            row[x] = value;
        }
        previous.copy_from_slice(row);
    }
    let mut rgba = vec![0u8; width as usize * height as usize * 4];
    for i in 0..width as usize * height as usize {
        let src = &pixels[i * channels..(i + 1) * channels];
        let dst = &mut rgba[i * 4..(i + 1) * 4];
        match color {
            0 => {
                dst[0] = src[0];
                dst[1] = src[0];
                dst[2] = src[0];
                dst[3] = 255;
            }
            2 => {
                dst[0] = src[0];
                dst[1] = src[1];
                dst[2] = src[2];
                dst[3] = 255;
            }
            3 => {
                let entry = *palette
                    .get(src[0] as usize)
                    .context("PNG palette index out of range")?;
                dst[0] = entry[0];
                dst[1] = entry[1];
                dst[2] = entry[2];
                dst[3] = 255;
            }
            4 => {
                dst[0] = src[0];
                dst[1] = src[0];
                dst[2] = src[0];
                dst[3] = src[1];
            }
            6 => dst.copy_from_slice(src),
            _ => unreachable!(),
        }
    }
    Ok(RgbaImage {
        width,
        height,
        pixels: rgba,
    })
}

fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]) {
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

pub fn png_encode(image: &RgbaImage) -> Result<Vec<u8>> {
    let (width, height) = (image.width as usize, image.height as usize);
    ensure!(width > 0 && height > 0, "empty image");
    ensure!(image.pixels.len() == width * height * 4, "RGBA buffer size mismatch");
    let opaque = image.pixels.chunks_exact(4).all(|p| p[3] == 255);
    let channels = if opaque { 3usize } else { 4 };
    let mut raw = Vec::with_capacity((width * channels + 1) * height);
    for row in image.pixels.chunks_exact(width * 4) {
        raw.push(0);
        for pixel in row.chunks_exact(4) {
            raw.extend_from_slice(&pixel[..channels]);
        }
    }
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(&raw)?;
    let compressed = encoder.finish()?;
    let mut out = Vec::with_capacity(compressed.len() + 64);
    out.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&(image.width).to_be_bytes());
    ihdr.extend_from_slice(&(image.height).to_be_bytes());
    ihdr.extend_from_slice(&[8, if opaque { 2 } else { 6 }, 0, 0, 0]);
    png_chunk(&mut out, b"IHDR", &ihdr);
    png_chunk(&mut out, b"IDAT", &compressed);
    png_chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

fn mask_channel(pixel: u32, mask: u32, default: u8) -> u8 {
    if mask == 0 {
        return default;
    }
    let shift = mask.trailing_zeros();
    let max = mask >> shift;
    let value = (pixel & mask) >> shift;
    ((u64::from(value) * 255 + u64::from(max) / 2) / u64::from(max)) as u8
}

pub fn dib_decode(data: &[u8]) -> Result<RgbaImage> {
    ensure!(data.len() >= 40, "DIB too short");
    let header_size = u32::from_le_bytes(data[0..4].try_into().unwrap()) as usize;
    ensure!(header_size >= 40 && header_size <= data.len(), "invalid DIB header size");
    let width = i32::from_le_bytes(data[4..8].try_into().unwrap());
    let height = i32::from_le_bytes(data[8..12].try_into().unwrap());
    ensure!(width > 0 && height != 0, "invalid DIB dimensions");
    let height_u = height.unsigned_abs();
    ensure!(
        u64::from(width as u32) * u64::from(height_u) <= MAX_IMAGE_PIXELS,
        "DIB image too large"
    );
    let planes = u16::from_le_bytes(data[12..14].try_into().unwrap());
    ensure!(planes == 1, "invalid DIB planes");
    let bpp = u16::from_le_bytes(data[14..16].try_into().unwrap());
    let compression = u32::from_le_bytes(data[16..20].try_into().unwrap());
    ensure!(
        matches!(compression, 0 | 3 | 6),
        "unsupported DIB compression {compression}"
    );
    ensure!(
        matches!(bpp, 8 | 24 | 32),
        "unsupported DIB bit depth {bpp}"
    );
    ensure!(
        !(bpp == 8 && compression != 0),
        "unsupported compressed palette DIB"
    );
    let u32_at = |offset: usize| -> Option<u32> {
        data.get(offset..offset + 4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    };
    let (red_mask, green_mask, blue_mask, alpha_mask) = if compression != 0 {
        if header_size >= 56 {
            (
                u32_at(40).unwrap_or(0),
                u32_at(44).unwrap_or(0),
                u32_at(48).unwrap_or(0),
                u32_at(52).unwrap_or(0),
            )
        } else {
            (
                u32_at(40).unwrap_or(0),
                u32_at(44).unwrap_or(0),
                u32_at(48).unwrap_or(0),
                0,
            )
        }
    } else {
        (0, 0, 0, 0)
    };
    let clr_used = u32::from_le_bytes(data[32..36].try_into().unwrap()) as usize;
    let mut offset = header_size;
    if compression != 0 && header_size == 40 {
        offset += if compression == 6 { 16 } else { 12 };
    }
    let palette_count = if bpp == 8 {
        if clr_used > 0 { clr_used } else { 256 }
    } else {
        0
    };
    let palette_end = offset
        .checked_add(palette_count * 4)
        .context("DIB palette overflow")?;
    ensure!(palette_end <= data.len(), "truncated DIB palette");
    let palette = &data[offset..palette_end];
    offset = palette_end;
    let width_u = width as usize;
    let stride = ((width_u * bpp as usize + 31) / 32) * 4;
    let bytes = stride
        .checked_mul(height_u as usize)
        .context("DIB size overflow")?;
    ensure!(
        offset.checked_add(bytes).is_some_and(|end| end <= data.len()),
        "truncated DIB pixel data"
    );
    let bottom_up = height > 0;
    let mut pixels = vec![0u8; width_u * height_u as usize * 4];
    for y in 0..height_u as usize {
        let src_y = if bottom_up { height_u as usize - 1 - y } else { y };
        let row = &data[offset + src_y * stride..offset + src_y * stride + stride];
        for x in 0..width_u {
            let dst = &mut pixels[(y * width_u + x) * 4..(y * width_u + x) * 4 + 4];
            match bpp {
                32 => {
                    let raw = u32::from_le_bytes(row[x * 4..x * 4 + 4].try_into().unwrap());
                    if compression == 0 {
                        dst[0] = row[x * 4 + 2];
                        dst[1] = row[x * 4 + 1];
                        dst[2] = row[x * 4];
                        dst[3] = 255;
                    } else {
                        dst[0] = mask_channel(raw, red_mask, 0);
                        dst[1] = mask_channel(raw, green_mask, 0);
                        dst[2] = mask_channel(raw, blue_mask, 0);
                        dst[3] = if alpha_mask == 0 { 255 } else { mask_channel(raw, alpha_mask, 255) };
                    }
                }
                24 => {
                    dst[0] = row[x * 3 + 2];
                    dst[1] = row[x * 3 + 1];
                    dst[2] = row[x * 3];
                    dst[3] = 255;
                }
                8 => {
                    let entry = &palette[(row[x] as usize).min(palette_count - 1) * 4..][..4];
                    dst[0] = entry[2];
                    dst[1] = entry[1];
                    dst[2] = entry[0];
                    dst[3] = 255;
                }
                _ => unreachable!(),
            }
        }
    }
    Ok(RgbaImage {
        width: width as u32,
        height: height_u,
        pixels,
    })
}

pub fn dib_encode(image: &RgbaImage, v5: bool) -> Result<Vec<u8>> {
    let (width, height) = (image.width as usize, image.height as usize);
    ensure!(width > 0 && height > 0, "empty image");
    ensure!(image.pixels.len() == width * height * 4, "RGBA buffer size mismatch");
    if v5 {
        ensure!(
            width * height * 4 + 124 <= 128 * 1024 * 1024,
            "DIB image too large"
        );
        let mut dib = vec![0u8; 124];
        let values: [(usize, u32); 11] = [
            (0, 124),
            (4, width as u32),
            (8, (-(height as i32)) as u32),
            (12, 1),
            (14, 32),
            (16, 3),
            (20, (width * height * 4) as u32),
            (40, 0x00ff_0000),
            (44, 0x0000_ff00),
            (48, 0x0000_00ff),
            (52, 0xff00_0000),
        ];
        for (offset, value) in values {
            dib[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        dib[56..60].copy_from_slice(&0x7352_4742u32.to_le_bytes());
        dib.reserve(width * height * 4);
        for pixel in image.pixels.chunks_exact(4) {
            dib.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
        return Ok(dib);
    }
    // CF_DIB: 40-byte BITMAPINFOHEADER, bottom-up 24-bit BGR.
    let stride = (width * 3 + 3) & !3;
    ensure!(
        40 + stride * height <= 128 * 1024 * 1024,
        "DIB image too large"
    );
    let mut dib = vec![0u8; 40];
    let values: [(usize, u32); 8] = [
        (0, 40),
        (4, width as u32),
        (8, height as u32),
        (12, 1),
        (14, 24),
        (16, 0),
        (20, (stride * height) as u32),
        (24, 2835),
    ];
    for (offset, value) in values {
        dib[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    dib[28..32].copy_from_slice(&2835u32.to_le_bytes());
    dib.reserve(stride * height);
    for y in (0..height).rev() {
        let row = &image.pixels[y * width * 4..(y + 1) * width * 4];
        for pixel in row.chunks_exact(4) {
            dib.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
        }
        dib.resize(dib.len() + (stride - width * 3), 0);
    }
    Ok(dib)
}

pub fn png_to_dib(png: &[u8], v5: bool) -> Result<Vec<u8>> {
    let image = png_decode(png)?;
    dib_encode(&image, v5)
}

pub fn dib_to_png(dib: &[u8]) -> Result<Vec<u8>> {
    let image = dib_decode(dib)?;
    png_encode(&image)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> RgbaImage {
        let mut pixels = Vec::new();
        for y in 0..5u8 {
            for x in 0..7u8 {
                pixels.extend_from_slice(&[x * 30, y * 50, x.wrapping_add(y) * 20, 255]);
            }
        }
        RgbaImage {
            width: 7,
            height: 5,
            pixels,
        }
    }

    #[test]
    fn png_round_trip_and_dib_conversions() {
        let image = sample();
        let png = png_encode(&image).unwrap();
        let decoded = png_decode(&png).unwrap();
        assert_eq!(decoded.pixels, image.pixels);
        for v5 in [false, true] {
            let dib = png_to_dib(&png, v5).unwrap();
            let back = dib_decode(&dib).unwrap();
            assert_eq!(back.width, image.width);
            assert_eq!(back.height, image.height);
            assert_eq!(back.pixels, image.pixels, "v5={v5}");
            let png2 = dib_to_png(&dib).unwrap();
            assert_eq!(png_decode(&png2).unwrap().pixels, image.pixels);
        }
    }

    #[test]
    fn alpha_png_round_trip() {
        let mut image = sample();
        for (i, pixel) in image.pixels.chunks_exact_mut(4).enumerate() {
            pixel[3] = (i * 7) as u8;
        }
        let png = png_encode(&image).unwrap();
        assert_eq!(png_decode(&png).unwrap().pixels, image.pixels);
        let dib = png_to_dib(&png, true).unwrap();
        assert_eq!(dib_decode(&dib).unwrap().pixels, image.pixels);
    }

    #[test]
    fn rejects_non_png_garbage() {
        assert!(png_decode(b"not an image").is_err());
        assert!(png_to_dib(&[0; 20], false).is_err());
    }
}

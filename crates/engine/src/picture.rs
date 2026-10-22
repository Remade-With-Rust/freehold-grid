//! Every picture GridCraft decodes or encodes. PNG is read and written with `rusty_png` (Remade
//! With Rust); JPEG is read with `image`'s own decoder (zune-jpeg), exactly as before. Cell
//! pictures, floating pictures (screen, print and PDF), control-channel screenshots and the app
//! icon all come through here.
//!
//! `image` stays as the pixel container (`DynamicImage`), for thumbnails and for JPEG; it is built
//! without its PNG codec. PNG decoding returns the same `DynamicImage` variant `image` 0.25's own
//! decoder returned (16-bit PNGs stay 16-bit), so everything downstream is unchanged.

use std::io::Cursor;

use image::{DynamicImage, ImageBuffer, Limits, Luma, LumaA, Rgb, Rgba};

/// The picture formats GridCraft reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Png,
    Jpeg,
}

impl Format {
    /// The format of `data`, from its signature; `None` for anything that is not PNG or JPEG.
    pub fn sniff(data: &[u8]) -> Option<Format> {
        match image::guess_format(data).ok()? {
            image::ImageFormat::Png => Some(Format::Png),
            image::ImageFormat::Jpeg => Some(Format::Jpeg),
            _ => None,
        }
    }

    /// The MIME type stored with the picture.
    pub fn mime(self) -> &'static str {
        match self {
            Format::Png => "image/png",
            Format::Jpeg => "image/jpeg",
        }
    }
}

/// Width and height from the file header, without decoding the pixels.
pub fn dimensions(data: &[u8], format: Format) -> Result<(u32, u32), String> {
    match format {
        Format::Png => {
            let mut dec = rusty_png::Decoder::new(Cursor::new(data));
            let info = dec.read_header_info().map_err(|e| e.to_string())?;
            Ok((info.width, info.height))
        }
        Format::Jpeg => image::ImageReader::with_format(Cursor::new(data), image::ImageFormat::Jpeg).into_dimensions().map_err(|e| e.to_string()),
    }
}

/// Decodes a PNG or JPEG of any colour type within `limits` (the width, height and allocation
/// caps `image::ImageReader` applied before).
pub fn decode(data: &[u8], limits: &Limits) -> Result<DynamicImage, String> {
    match Format::sniff(data).ok_or("not a PNG or JPEG picture")? {
        Format::Png => decode_png(data, limits),
        Format::Jpeg => decode_jpeg(data, limits),
    }
}

/// [`decode`] with `image`'s default limits (what `image::load_from_memory` used).
pub fn load(data: &[u8]) -> Result<DynamicImage, String> {
    decode(data, &Limits::default())
}

fn check_limits(limits: &Limits, width: u32, height: u32, bytes: u64) -> Result<(), String> {
    if limits.max_image_width.is_some_and(|m| width > m) || limits.max_image_height.is_some_and(|m| height > m) {
        return Err(format!("picture is {width}×{height}, over the size limit"));
    }
    if limits.max_alloc.is_some_and(|m| bytes > m) {
        return Err("picture cannot be decoded within the memory limit".into());
    }
    Ok(())
}

fn decode_png(data: &[u8], limits: &Limits) -> Result<DynamicImage, String> {
    let max_bytes = usize::try_from(limits.max_alloc.unwrap_or(u64::MAX)).unwrap_or(usize::MAX);
    let mut dec = rusty_png::Decoder::new_with_limits(Cursor::new(data), rusty_png::Limits { bytes: max_bytes });
    // EXPAND: palette to RGB(A), low bit depths to 8 and tRNS to alpha; 16-bit samples are kept.
    dec.set_transformations(rusty_png::Transformations::EXPAND);
    let mut reader = dec.read_info().map_err(|e| e.to_string())?;
    let (color, depth) = reader.output_color_type();
    let (width, height) = (reader.info().width, reader.info().height);
    check_limits(limits, width, height, reader.output_buffer_size() as u64)?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let out = reader.next_frame(&mut buf).map_err(|e| e.to_string())?;
    buf.truncate(out.buffer_size());
    let bad = || "PNG pixel buffer does not match its size".to_string();
    use rusty_png::{BitDepth, ColorType};
    let image = match (color, depth) {
        (ColorType::Grayscale, BitDepth::Eight) => {
            DynamicImage::ImageLuma8(ImageBuffer::<Luma<u8>, _>::from_raw(width, height, buf).ok_or_else(bad)?)
        }
        (ColorType::GrayscaleAlpha, BitDepth::Eight) => {
            DynamicImage::ImageLumaA8(ImageBuffer::<LumaA<u8>, _>::from_raw(width, height, buf).ok_or_else(bad)?)
        }
        (ColorType::Rgb, BitDepth::Eight) => DynamicImage::ImageRgb8(ImageBuffer::<Rgb<u8>, _>::from_raw(width, height, buf).ok_or_else(bad)?),
        (ColorType::Rgba, BitDepth::Eight) => DynamicImage::ImageRgba8(ImageBuffer::<Rgba<u8>, _>::from_raw(width, height, buf).ok_or_else(bad)?),
        (color, BitDepth::Sixteen) => {
            // PNG samples are big-endian.
            let samples: Vec<u16> = buf.as_chunks::<2>().0.iter().map(|&c| u16::from_be_bytes(c)).collect();
            match color {
                ColorType::Grayscale => DynamicImage::ImageLuma16(ImageBuffer::<Luma<u16>, _>::from_raw(width, height, samples).ok_or_else(bad)?),
                ColorType::GrayscaleAlpha => {
                    DynamicImage::ImageLumaA16(ImageBuffer::<LumaA<u16>, _>::from_raw(width, height, samples).ok_or_else(bad)?)
                }
                ColorType::Rgb => DynamicImage::ImageRgb16(ImageBuffer::<Rgb<u16>, _>::from_raw(width, height, samples).ok_or_else(bad)?),
                ColorType::Rgba => DynamicImage::ImageRgba16(ImageBuffer::<Rgba<u16>, _>::from_raw(width, height, samples).ok_or_else(bad)?),
                other => return Err(format!("unsupported PNG colour type {other:?}")),
            }
        }
        (other, depth) => return Err(format!("unsupported PNG colour type {other:?} at {depth:?}")),
    };
    Ok(image)
}

fn decode_jpeg(data: &[u8], limits: &Limits) -> Result<DynamicImage, String> {
    // `image`'s JPEG decoder (zune-jpeg), kept over rusty_jpeg for speed (Remade-With-Rust/remade_ffmpeg_rs#48).
    let mut reader = image::ImageReader::with_format(Cursor::new(data), image::ImageFormat::Jpeg);
    reader.limits(limits.clone());
    reader.decode().map_err(|e| e.to_string())
}

/// Encodes straight 8-bit RGBA as PNG with the settings `image` 0.25 used by default (fast
/// deflate, adaptive filter).
pub fn encode_png_rgba8(width: u32, height: u32, pixels: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    {
        let mut enc = rusty_png::Encoder::new(&mut out, width, height);
        enc.set_color(rusty_png::ColorType::Rgba);
        enc.set_depth(rusty_png::BitDepth::Eight);
        enc.set_compression(rusty_png::Compression::Fast);
        enc.set_adaptive_filter(rusty_png::AdaptiveFilterType::Adaptive);
        let mut writer = enc.write_header().map_err(|e| e.to_string())?;
        writer.write_image_data(pixels).map_err(|e| e.to_string())?;
        writer.finish().map_err(|e| e.to_string())?;
    }
    Ok(out)
}

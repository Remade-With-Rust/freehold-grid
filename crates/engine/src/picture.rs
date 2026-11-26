//! Every picture GridCraft decodes or encodes, on Remade With Rust codecs: PNG with `rusty_png`,
//! JPEG with `rusty_jpeg`. Cell pictures, floating pictures (screen, print and PDF), control-channel
//! screenshots and the app icon all come through here.
//!
//! `image` stays only as the pixel container (`DynamicImage`) and for thumbnails; it is built
//! without any codec. Decoding returns the same `DynamicImage` variant `image` 0.25's own PNG and
//! JPEG decoders returned (16-bit PNGs stay 16-bit), so everything downstream is unchanged.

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
        Format::Jpeg => {
            let mut dec = rusty_jpeg::decode::Decoder::new(data);
            dec.read_info().map_err(|e| e.to_string())?;
            let info = jpeg_takes(&dec).map_err(|e| e.to_string())?;
            Ok((u32::from(info.width), u32::from(info.height)))
        }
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

/// The header of a JPEG GridCraft reads, once `read_info` has succeeded: the layouts rusty_jpeg
/// 0.4.7 decoded, plus arithmetic coding at 8 bits. Samples wider than 8 bits stay where 0.4.7 left
/// them: lossless grey is read (`Luma16`, unscaled, as before); 12-bit DCT, wide lossless colour
/// and two-component lossless are refused, as before.
fn jpeg_takes(dec: &rusty_jpeg::decode::Decoder<&[u8]>) -> Result<rusty_jpeg::decode::ImageInfo, rusty_jpeg::decode::Error> {
    use rusty_jpeg::decode::{CodingProcess, Error, UnsupportedFeature};
    let frame = dec.frame_header().ok_or_else(|| Error::Format("JPEG header without a frame".into()))?;
    if frame.precision > 8 && (frame.coding_process != CodingProcess::Lossless || frame.components != 1) {
        return Err(Error::Unsupported(UnsupportedFeature::SamplePrecision(frame.precision)));
    }
    dec.info().ok_or(Error::Unsupported(UnsupportedFeature::ComponentCount(frame.components)))
}

/// rusty_jpeg 0.4.9 and later recover every damaged stream, as libjpeg-turbo does, and list what
/// they repaired. GridCraft keeps what it opened with 0.4.7: a file cut short still opens (0.4.7
/// with the end-of-image retry below), and so does a scan that ends early or stray bytes between
/// segments (0.4.7 read past both without a word). Anything else, a bad Huffman or arithmetic code,
/// restart markers out of step or a component with no scan at all, refuses the picture, as 0.4.7
/// did.
fn jpeg_damage_kept(dec: &rusty_jpeg::decode::Decoder<&[u8]>) -> Result<(), rusty_jpeg::decode::Error> {
    use rusty_jpeg::decode::{Error, Warning};
    match dec.warnings().iter().find(|w| !matches!(w, Warning::Truncated | Warning::SegmentEndedEarly | Warning::ExtraneousBytes)) {
        Some(w) => Err(Error::Format(format!("damaged JPEG: {w}"))),
        None => Ok(()),
    }
}

fn decode_jpeg(data: &[u8], limits: &Limits) -> Result<DynamicImage, String> {
    use rusty_jpeg::decode::{Decoder, Error, PixelFormat};
    let run = |bytes: &[u8]| -> Result<(Vec<u8>, rusty_jpeg::decode::ImageInfo), Error> {
        // Not strict: damage is decoded and then judged by `jpeg_damage_kept`.
        let mut dec = Decoder::new(bytes);
        dec.read_info()?;
        let info = jpeg_takes(&dec)?;
        let bytes_per_pixel = match info.pixel_format {
            PixelFormat::L8 => 1,
            PixelFormat::L16 => 2,
            PixelFormat::RGB24 => 3,
            PixelFormat::CMYK32 => 4,
        };
        let bytes = u64::from(info.width) * u64::from(info.height) * bytes_per_pixel;
        check_limits(limits, u32::from(info.width), u32::from(info.height), bytes).map_err(Error::Format)?;
        if let Some(max) = limits.max_alloc {
            dec.set_max_decoding_buffer_size(usize::try_from(max).unwrap_or(usize::MAX));
        }
        let pixels = dec.decode()?;
        jpeg_damage_kept(&dec)?;
        let info = dec.info().ok_or_else(|| Error::Format("JPEG without a frame".into()))?;
        Ok((pixels, info))
    };
    // A file cut short (often only its end-of-image marker is missing) still opens, as it did
    // with `image`: retry with the marker appended.
    let (pixels, info) = match run(data) {
        Err(Error::UnexpectedEof) => {
            let mut padded = Vec::with_capacity(data.len() + 2);
            padded.extend_from_slice(data);
            padded.extend_from_slice(&[0xFF, 0xD9]);
            run(&padded)
        }
        other => other,
    }
    .map_err(|e| e.to_string())?;
    let (width, height) = (u32::from(info.width), u32::from(info.height));
    let bad = || "JPEG pixel buffer does not match its size".to_string();
    let image = match info.pixel_format {
        PixelFormat::L8 => DynamicImage::ImageLuma8(ImageBuffer::<Luma<u8>, _>::from_raw(width, height, pixels).ok_or_else(bad)?),
        PixelFormat::L16 => {
            let samples: Vec<u16> = pixels.as_chunks::<2>().0.iter().map(|&c| u16::from_ne_bytes(c)).collect();
            DynamicImage::ImageLuma16(ImageBuffer::<Luma<u16>, _>::from_raw(width, height, samples).ok_or_else(bad)?)
        }
        PixelFormat::RGB24 => DynamicImage::ImageRgb8(ImageBuffer::<Rgb<u8>, _>::from_raw(width, height, pixels).ok_or_else(bad)?),
        PixelFormat::CMYK32 => {
            // rusty_jpeg returns ink amounts (0 = no ink); convert naively to RGB, without ICC.
            let rgb = pixels
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|&[c, m, y, k]| {
                    let k = 255 - u32::from(k);
                    let f = |ink: u8| ((255 - u32::from(ink)) * k / 255) as u8;
                    [f(c), f(m), f(y)]
                })
                .collect();
            DynamicImage::ImageRgb8(ImageBuffer::<Rgb<u8>, _>::from_raw(width, height, rgb).ok_or_else(bad)?)
        }
    };
    Ok(image)
}

/// Encodes straight 8-bit RGBA as PNG with the settings `image` 0.25 used by default (fast
/// deflate, adaptive filter).
pub fn encode_png_rgba8(width: u32, height: u32, pixels: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    encode_png_rgba8_to(&mut out, width, height, pixels)?;
    Ok(out)
}

/// [`encode_png_rgba8`] streamed to `out`, so a large picture is not held in memory twice.
pub fn encode_png_rgba8_to<W: std::io::Write>(out: W, width: u32, height: u32, pixels: &[u8]) -> Result<(), String> {
    let mut enc = rusty_png::Encoder::new(out, width, height);
    enc.set_color(rusty_png::ColorType::Rgba);
    enc.set_depth(rusty_png::BitDepth::Eight);
    enc.set_compression(rusty_png::Compression::Fast);
    enc.set_adaptive_filter(rusty_png::AdaptiveFilterType::Adaptive);
    let mut writer = enc.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(pixels).map_err(|e| e.to_string())?;
    writer.finish().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_jpeg::decode::Warning;

    /// A 64×64 colour gradient as JPEG, with a restart marker after every MCU when `restart`.
    fn jpeg(restart: bool) -> Vec<u8> {
        let mut rgb = Vec::new();
        for y in 0..64u32 {
            for x in 0..64u32 {
                rgb.extend_from_slice(&[(x * 4) as u8, (y * 4) as u8, ((x + y) * 2) as u8]);
            }
        }
        let mut out = Vec::new();
        let mut enc = rusty_jpeg::encode::Encoder::new(&mut out, 90);
        if restart {
            enc.set_restart_interval(1);
        }
        enc.encode(&rgb, 64, 64, rusty_jpeg::encode::ColorType::Rgb).unwrap();
        out
    }

    /// Offsets of the first SOS marker and of the first byte of its entropy-coded data.
    fn first_scan(j: &[u8]) -> (usize, usize) {
        let sos = j.windows(2).position(|w| w == [0xFF, 0xDA]).unwrap();
        (sos, sos + 2 + usize::from(u16::from_be_bytes([j[sos + 2], j[sos + 3]])))
    }

    /// What rusty_jpeg 0.4.14 says about `data` on its own (it recovers by default).
    fn rusty_warnings(data: &[u8]) -> Vec<Warning> {
        let mut dec = rusty_jpeg::decode::Decoder::new(data);
        dec.decode().expect("rusty_jpeg recovers it");
        dec.warnings().to_vec()
    }

    #[test]
    fn a_jpeg_cut_short_or_with_stray_bytes_still_opens_as_with_rusty_jpeg_0_4_7() {
        let whole = jpeg(false);
        let image = load(&whole).unwrap();
        assert!(whole.ends_with(&[0xFF, 0xD9]));
        // Only the end-of-image marker missing: the same picture.
        let no_eoi = &whole[..whole.len() - 2];
        assert!(rusty_warnings(no_eoi).contains(&Warning::Truncated));
        assert_eq!(load(no_eoi).unwrap().as_bytes(), image.as_bytes());
        // Cut in the middle of the scan: opens at full size.
        let (sos, data) = first_scan(&whole);
        let cut = &whole[..data + (whole.len() - data) / 2];
        assert!(rusty_warnings(cut).contains(&Warning::Truncated));
        let picture = load(cut).unwrap();
        assert_eq!((picture.width(), picture.height()), (64, 64));
        // Bytes between two segments: skipped, the same picture.
        let stray = [&whole[..sos], &[0x5A; 16][..], &whole[sos..]].concat();
        assert!(rusty_warnings(&stray).contains(&Warning::ExtraneousBytes));
        assert_eq!(load(&stray).unwrap().as_bytes(), image.as_bytes());
    }

    #[test]
    fn a_corrupt_jpeg_is_refused_as_with_rusty_jpeg_0_4_7_though_rusty_jpeg_recovers_it() {
        // Entropy data of all one bits: no Huffman code is all ones.
        let whole = jpeg(false);
        let (_, data) = first_scan(&whole);
        let mut bad_code = whole.clone();
        for i in (data + 8..data + 40).step_by(2) {
            bad_code[i] = 0xFF;
            bad_code[i + 1] = 0x00;
        }
        assert!(rusty_warnings(&bad_code).contains(&Warning::BadHuffmanCode));
        assert!(load(&bad_code).is_err());
        assert!(decode(&bad_code, &Limits::default()).is_err());
        // The first two restart markers swapped.
        let mut swapped = jpeg(true);
        let (_, data) = first_scan(&swapped);
        let rst: Vec<usize> = (data..swapped.len() - 1).filter(|&i| swapped[i] == 0xFF && (0xD0..=0xD7).contains(&swapped[i + 1])).take(2).collect();
        assert_eq!(rst.len(), 2);
        swapped.swap(rst[0] + 1, rst[1] + 1);
        assert!(rusty_warnings(&swapped).contains(&Warning::RestartMarkerMismatch));
        assert!(load(&swapped).is_err());
    }
}

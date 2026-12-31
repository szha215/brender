use std::{
    borrow::Cow,
    io::{BufReader, Seek, Write},
};

use brender_protocol::types::Dimension;
use png::{BitDepth, ColorType, Decoder, DeflateCompression, Encoder, Filter};
use tempfile::NamedTempFile;
use webp_turbo::{EncodeOptions, MAX_DIMENSION, PixelFormat, Pixels};

use crate::{Error, Result};

const REPACK_PIXELS: u64 = 7680 * 4320;
const SMALL_WEBP_PIXELS: u64 = 960 * 540;
const SMALL_WEBP_QUALITY: f32 = 75.0;
const LARGE_WEBP_QUALITY: f32 = 82.0;

enum WebpPixels {
    Rgb(Vec<u8>),
    Rgba(Vec<u8>),
}

fn check_dimensions([width, height]: [u32; 2]) -> Result<()> {
    if ![width, height]
        .into_iter()
        .all(|n| Dimension::try_from(i64::from(n)).is_ok())
    {
        return Err(Error::Picture);
    }
    Ok(())
}

fn open_png(
    data: &mut NamedTempFile,
    [width, height]: [u32; 2],
) -> Result<png::Reader<BufReader<&NamedTempFile>>> {
    check_dimensions([width, height])?;
    data.rewind()?;
    let mut decoder = Decoder::new(BufReader::new(&*data));
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    decoder.ignore_checksums(false);
    let reader = decoder.read_info().map_err(|_| Error::Picture)?;
    let info = reader.info();
    if info.size() != (width, height) || info.animation_control.is_some() {
        return Err(Error::Picture);
    }
    Ok(reader)
}

fn strip_channel(bytes: &[u8], pixel_bytes: usize, color_bytes: usize) -> Result<Vec<u8>> {
    let pixel_count = bytes.len() / pixel_bytes;
    let mut out = Vec::with_capacity(pixel_count * color_bytes);
    for px in bytes.chunks_exact(pixel_bytes) {
        let color = px.get(..color_bytes).ok_or(Error::Picture)?;
        out.extend_from_slice(color);
    }
    Ok(out)
}

fn strip_opaque_alpha(
    color_type: ColorType,
    bit_depth: BitDepth,
    bytes: &[u8],
) -> Result<(ColorType, Cow<'_, [u8]>)> {
    match (color_type, bit_depth) {
        (ColorType::Rgba, BitDepth::Eight) => {
            let (pixels, tail) = bytes.as_chunks::<4>();
            if tail.is_empty() && pixels.iter().all(|[_, _, _, a]| *a == 255) {
                return Ok((ColorType::Rgb, Cow::Owned(strip_channel(bytes, 4, 3)?)));
            }
        }
        (ColorType::Rgba, BitDepth::Sixteen) => {
            let (pixels, tail) = bytes.as_chunks::<8>();
            if tail.is_empty()
                && pixels
                    .iter()
                    .all(|[_, _, _, _, _, _, a_hi, a_lo]| [*a_hi, *a_lo] == [0xff, 0xff])
            {
                return Ok((ColorType::Rgb, Cow::Owned(strip_channel(bytes, 8, 6)?)));
            }
        }
        (ColorType::GrayscaleAlpha, BitDepth::Eight) => {
            let (pixels, tail) = bytes.as_chunks::<2>();
            if tail.is_empty() && pixels.iter().all(|[_, a]| *a == 255) {
                return Ok((
                    ColorType::Grayscale,
                    Cow::Owned(strip_channel(bytes, 2, 1)?),
                ));
            }
        }
        (ColorType::GrayscaleAlpha, BitDepth::Sixteen) => {
            let (pixels, tail) = bytes.as_chunks::<4>();
            if tail.is_empty()
                && pixels
                    .iter()
                    .all(|[_, _, a_hi, a_lo]| [*a_hi, *a_lo] == [0xff, 0xff])
            {
                return Ok((
                    ColorType::Grayscale,
                    Cow::Owned(strip_channel(bytes, 4, 2)?),
                ));
            }
        }
        _ => {}
    }
    Ok((color_type, Cow::Borrowed(bytes)))
}

pub fn repack(mut data: NamedTempFile, [width, height]: [u32; 2]) -> Result<NamedTempFile> {
    let mut reader = open_png(&mut data, [width, height])?;
    let info = reader.info();
    if u64::from(width) * u64::from(height) > REPACK_PIXELS
        || info.trns.is_some()
        || info.interlaced
        || !matches!(info.bit_depth, BitDepth::Eight | BitDepth::Sixteen)
        || info.color_type == ColorType::Indexed
    {
        while reader.next_row().map_err(|_| Error::Picture)?.is_some() {}
        reader.finish().map_err(|_| Error::Picture)?;
        return Ok(data);
    }
    let mut pixels = vec![0; reader.output_buffer_size().ok_or(Error::Picture)?];
    let frame = reader.next_frame(&mut pixels).map_err(|_| Error::Picture)?;
    reader.finish().map_err(|_| Error::Picture)?;
    let raw = pixels.get(..frame.buffer_size()).ok_or(Error::Picture)?;
    let (color, packed) = strip_opaque_alpha(frame.color_type, frame.bit_depth, raw)?;
    let mut out = NamedTempFile::new()?;
    let mut encoder = Encoder::new(&mut out, width, height);
    encoder.set_color(color);
    encoder.set_depth(frame.bit_depth);
    encoder.set_deflate_compression(DeflateCompression::Level(1));
    encoder.set_filter(Filter::Adaptive);
    let mut writer = encoder.write_header().map_err(|_| Error::Picture)?;
    writer
        .write_image_data(&packed)
        .map_err(|_| Error::Picture)?;
    writer.finish().map_err(|_| Error::Picture)?;
    Ok(out)
}

fn downscale_16_to_8(bytes: &[u8]) -> Result<Vec<u8>> {
    let (pairs, tail) = bytes.as_chunks::<2>();
    if !tail.is_empty() {
        return Err(Error::Picture);
    }
    let mut out = Vec::with_capacity(pairs.len());
    for &[hi, _] in pairs {
        out.push(hi);
    }
    Ok(out)
}

fn to_webp_pixels(color_type: ColorType, bit_depth: BitDepth, raw: &[u8]) -> Result<WebpPixels> {
    let bytes: Cow<'_, [u8]> = match bit_depth {
        BitDepth::Eight => Cow::Borrowed(raw),
        BitDepth::Sixteen => Cow::Owned(downscale_16_to_8(raw)?),
        _ => return Err(Error::Picture),
    };
    match color_type {
        ColorType::Rgb => Ok(WebpPixels::Rgb(bytes.into_owned())),
        ColorType::Grayscale => {
            let mut rgb = Vec::with_capacity(bytes.len() * 3);
            for &g in bytes.as_ref() {
                rgb.extend_from_slice(&[g, g, g]);
            }
            Ok(WebpPixels::Rgb(rgb))
        }
        ColorType::Rgba => {
            let (pixels, tail) = bytes.as_chunks::<4>();
            if !tail.is_empty() {
                return Err(Error::Picture);
            }
            if pixels.iter().all(|[_, _, _, a]| *a == 255) {
                Ok(WebpPixels::Rgb(strip_channel(&bytes, 4, 3)?))
            } else {
                Ok(WebpPixels::Rgba(bytes.into_owned()))
            }
        }
        ColorType::GrayscaleAlpha => gray_alpha_to_webp(&bytes),
        ColorType::Indexed => Err(Error::Picture),
    }
}

fn gray_alpha_to_webp(bytes: &[u8]) -> Result<WebpPixels> {
    let (pixels, tail) = bytes.as_chunks::<2>();
    if !tail.is_empty() {
        return Err(Error::Picture);
    }
    if pixels.iter().all(|[_, a]| *a == 255) {
        let mut rgb = Vec::with_capacity(pixels.len() * 3);
        for &[g, _] in pixels {
            rgb.extend_from_slice(&[g, g, g]);
        }
        Ok(WebpPixels::Rgb(rgb))
    } else {
        let mut rgba = Vec::with_capacity(pixels.len() * 4);
        for &[g, a] in pixels {
            rgba.extend_from_slice(&[g, g, g, a]);
        }
        Ok(WebpPixels::Rgba(rgba))
    }
}

pub fn encode_webp(mut data: NamedTempFile, [width, height]: [u32; 2]) -> Result<NamedTempFile> {
    let pixel_count = u64::from(width) * u64::from(height);
    if width > MAX_DIMENSION || height > MAX_DIMENSION || pixel_count > REPACK_PIXELS {
        return Err(Error::Picture);
    }
    let mut reader = open_png(&mut data, [width, height])?;
    let info = reader.info();
    if info.trns.is_some()
        || !matches!(info.bit_depth, BitDepth::Eight | BitDepth::Sixteen)
        || info.color_type == ColorType::Indexed
    {
        return Err(Error::Picture);
    }
    let mut pixels = vec![0; reader.output_buffer_size().ok_or(Error::Picture)?];
    let frame = reader.next_frame(&mut pixels).map_err(|_| Error::Picture)?;
    reader.finish().map_err(|_| Error::Picture)?;
    let raw = pixels.get(..frame.buffer_size()).ok_or(Error::Picture)?;
    let webp_pixels = to_webp_pixels(frame.color_type, frame.bit_depth, raw)?;
    let quality = if pixel_count <= SMALL_WEBP_PIXELS {
        SMALL_WEBP_QUALITY
    } else {
        LARGE_WEBP_QUALITY
    };
    let options = EncodeOptions::lossy(quality);
    let encoded = match webp_pixels {
        WebpPixels::Rgb(rgb) => {
            webp_turbo::encode(Pixels::new(rgb, width, height, PixelFormat::Rgb8), &options)
        }
        WebpPixels::Rgba(rgba) => webp_turbo::encode_rgba8(rgba, width, height, &options),
    }
    .map_err(|_| Error::Picture)?;
    if webp_dimensions(&encoded) != Some([width, height]) {
        return Err(Error::Picture);
    }
    let mut out = NamedTempFile::new()?;
    out.write_all(&encoded)?;
    Ok(out)
}

#[must_use]
pub fn webp_dimensions(data: &[u8]) -> Option<[u32; 2]> {
    if data.len() < 20 || data.get(..4) != Some(b"RIFF") || data.get(8..12) != Some(b"WEBP") {
        return None;
    }
    let riff_size = u32::from_le_bytes(*data.get(4..8)?.first_chunk()?);
    if u64::from(riff_size).checked_add(8)? != u64::try_from(data.len()).ok()? {
        return None;
    }
    let (tag, payload, next_offset) = read_riff_chunk(data, 12)?;
    match tag {
        b"VP8 " => (next_offset == data.len())
            .then(|| parse_vp8_dimensions(payload))
            .flatten(),
        b"VP8L" => (next_offset == data.len())
            .then(|| parse_vp8l_dimensions(payload))
            .flatten(),
        b"VP8X" => parse_vp8x_container(data, payload, next_offset),
        _ => None,
    }
}

fn read_riff_chunk(data: &[u8], offset: usize) -> Option<(&[u8], &[u8], usize)> {
    let header_end = offset.checked_add(8)?;
    let tag = data.get(offset..offset.checked_add(4)?)?;
    let size_bytes = data
        .get(offset.checked_add(4)?..header_end)?
        .first_chunk()?;
    let chunk_size = usize::try_from(u32::from_le_bytes(*size_bytes)).ok()?;
    let payload_end = header_end.checked_add(chunk_size)?;
    let payload = data.get(header_end..payload_end)?;
    let next_offset = if chunk_size % 2 == 1 {
        if data.get(payload_end) != Some(&0) {
            return None;
        }
        payload_end.checked_add(1)?
    } else {
        payload_end
    };
    Some((tag, payload, next_offset))
}

fn parse_vp8_dimensions(payload: &[u8]) -> Option<[u32; 2]> {
    if payload.len() < 10 || payload.first().copied()? & 1 != 0 {
        return None;
    }
    if payload.get(3..6) != Some(&[0x9d, 0x01, 0x2a]) {
        return None;
    }
    let w = u32::from(u16::from_le_bytes(*payload.get(6..8)?.first_chunk()?) & 0x3fff);
    let h = u32::from(u16::from_le_bytes(*payload.get(8..10)?.first_chunk()?) & 0x3fff);
    (w > 0 && h > 0).then_some([w, h])
}

fn parse_vp8l_dimensions(payload: &[u8]) -> Option<[u32; 2]> {
    if payload.len() < 5 || payload.first().copied() != Some(0x2f) {
        return None;
    }
    let bits = u32::from_le_bytes(*payload.get(1..5)?.first_chunk()?);
    if (bits >> 29) != 0 {
        return None;
    }
    let w = (bits & 0x3fff) + 1;
    let h = ((bits >> 14) & 0x3fff) + 1;
    Some([w, h])
}

fn parse_vp8x_container(data: &[u8], payload: &[u8], mut offset: usize) -> Option<[u32; 2]> {
    if payload.len() != 10
        || payload.first().copied()? & 0xc3 != 0
        || payload.get(1..4) != Some(&[0, 0, 0])
    {
        return None;
    }
    let [w0, w1, w2, h0, h1, h2] = *payload.get(4..10)?.first_chunk()?;
    let w = u32::from_le_bytes([w0, w1, w2, 0]).checked_add(1)?;
    let h = u32::from_le_bytes([h0, h1, h2, 0]).checked_add(1)?;
    if u64::from(w).checked_mul(u64::from(h))? > u64::from(u32::MAX) {
        return None;
    }
    let mut has_bitstream = false;
    while offset < data.len() {
        let (tag, sub_payload, next_offset) = read_riff_chunk(data, offset)?;
        match tag {
            b"VP8 " => {
                if has_bitstream || parse_vp8_dimensions(sub_payload)? != [w, h] {
                    return None;
                }
                has_bitstream = true;
            }
            b"VP8L" => {
                if has_bitstream || parse_vp8l_dimensions(sub_payload)? != [w, h] {
                    return None;
                }
                has_bitstream = true;
            }
            _ => {}
        }
        offset = next_offset;
    }
    has_bitstream.then_some([w, h])
}

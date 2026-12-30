use brender_protocol::types::Dimension;
use std::io::{BufReader, Seek};
use tempfile::NamedTempFile;

use png::{BitDepth, ColorType, Decoder, Encoder};

use crate::{Error, Result};

const REPACK_PIXELS: u64 = 7680 * 4320;

pub fn repack(mut data: NamedTempFile, [width, height]: [u32; 2]) -> Result<NamedTempFile> {
    if ![width, height]
        .into_iter()
        .all(|n| Dimension::try_from(i64::from(n)).is_ok())
    {
        return Err(Error::Picture);
    }
    data.rewind()?;
    let mut decoder = Decoder::new(BufReader::new(&data));
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    decoder.ignore_checksums(false);
    let mut reader = decoder.read_info().map_err(|_| Error::Picture)?;
    let info = reader.info();
    if info.size() != (width, height) || info.animation_control.is_some() {
        return Err(Error::Picture);
    }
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
    let mut out = NamedTempFile::new()?;
    let mut encoder = Encoder::new(&mut out, width, height);
    encoder.set_color(frame.color_type);
    encoder.set_depth(frame.bit_depth);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header().map_err(|_| Error::Picture)?;
    writer
        .write_image_data(&pixels)
        .map_err(|_| Error::Picture)?;
    writer.finish().map_err(|_| Error::Picture)?;
    Ok(out)
}

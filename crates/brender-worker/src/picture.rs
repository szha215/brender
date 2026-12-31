use std::{
    fs::File,
    io::{BufRead, BufReader, BufWriter, Read, Seek, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

use brender_protocol::{
    types::{Md5, Positive, Sha256},
    wire::ImageFormat,
};
use md5::Digest;
use rustix::fs::{Mode, OFlags, open, openat};
use tempfile::NamedTempFile;

pub use crate::png::webp_dimensions;
use crate::{Error, Result, hex, png};

const MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const HEADER_BYTES: u64 = 1024 * 1024;

pub struct Artifact {
    pub(crate) file: NamedTempFile,
    pub(crate) size: Positive,
    pub(crate) md5: Md5,
    pub(crate) sha256: Sha256,
}

impl Artifact {
    #[must_use]
    pub fn path(&self) -> &Path {
        self.file.path()
    }
}

fn owned(path: &Path, owner: u32) -> Result<(File, u64)> {
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let directory = open(
        path.parent().ok_or(Error::Picture)?,
        flags | OFlags::DIRECTORY,
        Mode::empty(),
    )
    .map_err(|_| Error::Picture)?;
    let fd = openat(
        directory,
        path.file_name().ok_or(Error::Picture)?,
        flags | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|_| Error::Picture)?;
    let file = File::from(fd);
    let status = file.metadata()?;
    if !status.is_file()
        || status.nlink() != 1
        || status.uid() != owner
        || !(1..=MAX_BYTES).contains(&status.len())
    {
        return Err(Error::Picture);
    }
    Ok((file, status.len()))
}

pub async fn picture(
    path: PathBuf,
    owner: u32,
    format: ImageFormat,
    size: [u32; 2],
    bytes: Positive,
) -> Result<Artifact> {
    tokio::task::spawn_blocking(move || {
        let (source, length) = owned(&path, owner)?;
        if length != i64::from(bytes).unsigned_abs() {
            return Err(Error::Picture);
        }
        let mut copy = NamedTempFile::new()?;
        snapshot(source, length, &mut copy)?;
        match format {
            ImageFormat::Png => copy = png::repack(copy, size)?,
            ImageFormat::Jpeg => copy = strip_jpeg(copy, size)?,
            ImageFormat::Webp => copy = png::encode_webp(copy, size)?,
            ImageFormat::Exr => {
                let header = header(&mut copy)?;
                if exr(&header) != Some(size) {
                    return Err(Error::Picture);
                }
            }
        }
        describe(copy)
    })
    .await
    .map_err(|_| Error::Picture)?
}

fn snapshot(source: File, size: u64, copy: &mut NamedTempFile) -> Result<()> {
    if std::io::copy(&mut source.take(size + 1), copy)? != size {
        return Err(Error::Picture);
    }
    Ok(())
}

pub(crate) async fn save(
    path: PathBuf,
    owner: u32,
    bytes: Positive,
    dir: PathBuf,
) -> Result<Artifact> {
    tokio::task::spawn_blocking(move || {
        let (source, size) = owned(&path, owner)?;
        if size != i64::from(bytes).unsigned_abs() {
            return Err(Error::Picture);
        }
        let mut copy = tempfile::Builder::new().suffix(".blend").tempfile_in(dir)?;
        snapshot(source, size, &mut copy)?;
        let data = header(&mut copy)?;
        if ![b"BLENDER".as_slice(), b"\x28\xb5\x2f\xfd", b"\x1f\x8b"]
            .iter()
            .any(|prefix| data.starts_with(prefix))
        {
            return Err(Error::Picture);
        }
        copy.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o444))?;
        copy.as_file().sync_all()?;
        describe(copy)
    })
    .await
    .map_err(|_| Error::Picture)?
}

fn header(file: &mut NamedTempFile) -> Result<Vec<u8>> {
    file.rewind()?;
    let mut data = Vec::new();
    file.take(HEADER_BYTES).read_to_end(&mut data)?;
    Ok(data)
}

fn describe(mut file: NamedTempFile) -> Result<Artifact> {
    file.rewind()?;
    let size = i64::try_from(file.as_file().metadata()?.len())
        .map_err(|_| Error::Picture)?
        .try_into()?;
    let mut md5 = md5::Md5::new();
    let mut sha = sha2::Sha256::new();
    let mut buffer = vec![0; 1 << 20];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        let block = buffer.get(..count).ok_or(Error::Picture)?;
        md5.update(block);
        sha.update(block);
    }
    Ok(Artifact {
        file,
        size,
        md5: Md5::from(<[u8; 16]>::from(md5.finalize())),
        sha256: hex(&sha.finalize()).parse()?,
    })
}

fn read_byte(reader: &mut impl Read) -> Result<u8> {
    let mut buf = [0; 1];
    reader.read_exact(&mut buf).map_err(|_| Error::Picture)?;
    let [byte] = buf;
    Ok(byte)
}

fn read_u16_be(reader: &mut impl Read) -> Result<[u8; 2]> {
    let mut buf = [0; 2];
    reader.read_exact(&mut buf).map_err(|_| Error::Picture)?;
    Ok(buf)
}

fn read_marker_after_ff(reader: &mut impl Read) -> Result<u8> {
    let mut marker = read_byte(reader)?;
    while marker == 0xff {
        marker = read_byte(reader)?;
    }
    Ok(marker)
}

fn is_sof(marker: u8) -> bool {
    matches!(
        marker,
        0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf
    )
}

fn is_dropped_jpeg_marker(marker: u8) -> bool {
    matches!(marker, 0xfe | 0xe1 | 0xe3..=0xef)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FrameInfo {
    size: [u32; 2],
    components: u8,
}

struct JpegState {
    expected: [u32; 2],
    sof: Option<FrameInfo>,
    scans: usize,
    saw_scan_data: bool,
}

fn sof_info(length: usize, payload: &[u8]) -> Option<FrameInfo> {
    if length < 8 {
        return None;
    }
    let components = *payload.get(5)?;
    if components < 1 || length != 8 + 3 * usize::from(components) {
        return None;
    }
    let [h1, h2, w1, w2] = *payload.get(1..)?.first_chunk()?;
    let width = u32::from(u16::from_be_bytes([w1, w2]));
    let height = u32::from(u16::from_be_bytes([h1, h2]));
    if width == 0 || height == 0 {
        return None;
    }
    Some(FrameInfo {
        size: [width, height],
        components,
    })
}

fn sos_components(length: usize, payload: &[u8]) -> Option<u8> {
    if length < 6 {
        return None;
    }
    let components = *payload.first()?;
    (components >= 1 && length == 6 + 2 * usize::from(components)).then_some(components)
}

fn write_segment(writer: &mut impl Write, marker: u8, len: [u8; 2], payload: &[u8]) -> Result<()> {
    let [hi, lo] = len;
    writer.write_all(&[0xff, marker, hi, lo])?;
    writer.write_all(payload)?;
    Ok(())
}

fn strip_jpeg(mut source: NamedTempFile, expected: [u32; 2]) -> Result<NamedTempFile> {
    source.rewind()?;
    let output = NamedTempFile::new()?;
    let mut reader = BufReader::new(source.as_file());
    let mut writer = BufWriter::new(output.as_file());
    if read_u16_be(&mut reader)? != [0xff, 0xd8] {
        return Err(Error::Picture);
    }
    writer.write_all(&[0xff, 0xd8])?;
    copy_jpeg_segments(&mut reader, &mut writer, expected)?;
    writer.flush()?;
    drop(writer);
    drop(reader);
    Ok(output)
}

fn stream_jpeg_scan(reader: &mut impl BufRead, writer: &mut impl Write) -> Result<(u8, bool)> {
    let mut saw_data = false;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Err(Error::Picture);
        }
        if let Some(pos) = buf.iter().position(|&b| b == 0xff) {
            if pos > 0 {
                let chunk = buf.get(..pos).ok_or(Error::Picture)?;
                writer.write_all(chunk)?;
                reader.consume(pos);
                saw_data = true;
            }
            reader.consume(1);
            let next = read_byte(reader)?;
            if next == 0x00 {
                writer.write_all(&[0xff, 0x00])?;
                saw_data = true;
                continue;
            }
            let marker = if next == 0xff {
                read_marker_after_ff(reader)?
            } else {
                next
            };
            if matches!(marker, 0xd0..=0xd7) {
                writer.write_all(&[0xff, marker])?;
                continue;
            }
            if marker == 0x00 {
                return Err(Error::Picture);
            }
            return Ok((marker, saw_data));
        }
        let len = buf.len();
        writer.write_all(buf)?;
        reader.consume(len);
        saw_data = true;
    }
}

fn copy_jpeg_segments(
    reader: &mut impl BufRead,
    writer: &mut impl Write,
    expected: [u32; 2],
) -> Result<()> {
    let mut state = JpegState {
        expected,
        sof: None,
        scans: 0,
        saw_scan_data: false,
    };
    let mut pending = None;
    loop {
        let marker = if let Some(next) = pending.take() {
            next
        } else {
            if read_byte(reader)? != 0xff {
                return Err(Error::Picture);
            }
            read_marker_after_ff(reader)?
        };
        if matches!(marker, 0x01 | 0xd0..=0xd7) {
            writer.write_all(&[0xff, marker])?;
            continue;
        }
        if marker == 0xd9 {
            if state.scans == 0
                || !state.saw_scan_data
                || state.sof.map(|frame| frame.size) != Some(state.expected)
            {
                return Err(Error::Picture);
            }
            writer.write_all(&[0xff, 0xd9])?;
            let mut extra = [0; 1];
            if reader.read(&mut extra)? != 0 {
                return Err(Error::Picture);
            }
            return Ok(());
        }
        if matches!(marker, 0x00 | 0xd8) {
            return Err(Error::Picture);
        }
        pending = handle_jpeg_segment(reader, writer, marker, &mut state)?;
    }
}

fn handle_jpeg_segment(
    reader: &mut impl BufRead,
    writer: &mut impl Write,
    marker: u8,
    state: &mut JpegState,
) -> Result<Option<u8>> {
    let len_bytes = read_u16_be(reader)?;
    let length = usize::from(u16::from_be_bytes(len_bytes));
    if length < 2 {
        return Err(Error::Picture);
    }
    let mut payload = vec![0; length - 2];
    reader
        .read_exact(&mut payload)
        .map_err(|_| Error::Picture)?;
    if marker == 0xda {
        let frame = state.sof.ok_or(Error::Picture)?;
        let components = sos_components(length, &payload).ok_or(Error::Picture)?;
        if frame.size != state.expected || components > frame.components {
            return Err(Error::Picture);
        }
        write_segment(writer, marker, len_bytes, &payload)?;
        let (next_marker, scan_data) = stream_jpeg_scan(reader, writer)?;
        state.saw_scan_data |= scan_data;
        state.scans += 1;
        return Ok(Some(next_marker));
    }
    if is_sof(marker) {
        let parsed = sof_info(length, &payload).ok_or(Error::Picture)?;
        if state.sof.is_some_and(|existing| existing != parsed) {
            return Err(Error::Picture);
        }
        state.sof = Some(parsed);
    }
    if !is_dropped_jpeg_marker(marker) {
        write_segment(writer, marker, len_bytes, &payload)?;
    }
    Ok(None)
}

fn field<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
    let end = rest.iter().position(|b| *b == 0)?;
    let name = rest.get(..end)?;
    *rest = rest.get(end + 1..)?;
    Some(name)
}

fn exr(data: &[u8]) -> Option<[u32; 2]> {
    let mut rest = data.strip_prefix(b"\x76\x2f\x31\x01")?.get(4..)?;
    while rest.first() != Some(&0) {
        let name = field(&mut rest)?;
        let kind = field(&mut rest)?;
        let (length, body) = rest.split_first_chunk()?;
        let (value, next) = body.split_at_checked(u32::from_le_bytes(*length) as usize)?;
        if name == b"displayWindow" && kind == b"box2i" && value.len() == 16 {
            let mut coords = value
                .as_chunks::<4>()
                .0
                .iter()
                .map(|v| i64::from(i32::from_le_bytes(*v)));
            let (left, top) = (coords.next()?, coords.next()?);
            return Some([
                (coords.next()? - left + 1).try_into().ok()?,
                (coords.next()? - top + 1).try_into().ok()?,
            ]);
        }
        rest = next;
    }
    None
}

pub(crate) async fn inline(data: Vec<u8>) -> Result<Artifact> {
    tokio::task::spawn_blocking(move || {
        let mut file = NamedTempFile::new()?;
        file.write_all(&data)?;
        describe(file)
    })
    .await
    .map_err(|_| Error::Picture)?
}

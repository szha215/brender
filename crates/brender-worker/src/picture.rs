use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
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
        if format == ImageFormat::Png {
            copy = png::repack(copy, size)?;
        } else {
            let header = header(&mut copy)?;
            let dimensions = match format {
                ImageFormat::Jpeg if ends_jpeg(&mut copy)? => jpeg(&header),
                ImageFormat::Exr => exr(&header),
                _ => None,
            };
            if dimensions != Some(size) {
                return Err(Error::Picture);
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

fn ends_jpeg(file: &mut NamedTempFile) -> Result<bool> {
    if file.as_file().metadata()?.len() < 2 {
        return Err(Error::Picture);
    }
    file.seek(SeekFrom::End(-2))?;
    let mut end = [0; 2];
    file.read_exact(&mut end)?;
    Ok(end == [255, 217])
}

fn jpeg(data: &[u8]) -> Option<[u32; 2]> {
    let mut rest = data.strip_prefix(&[255, 216])?;
    let mut size = None;
    while let [255, marker, tail @ ..] = rest {
        if *marker == 255 {
            rest = rest.get(1..)?;
            continue;
        }
        let length = usize::from(u16::from_be_bytes(tail.first_chunk().copied()?));
        if length < 2 || *marker == 217 {
            return None;
        }
        let segment = tail.get(..length)?;
        match marker {
            0xda if length >= 6 => return size,
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => {
                let [h1, h2, w1, w2] = *segment.get(3..)?.first_chunk()?;
                size = Some([
                    u16::from_be_bytes([w1, w2]).into(),
                    u16::from_be_bytes([h1, h2]).into(),
                ]);
            }
            _ => (),
        }
        rest = tail.get(length..)?;
    }
    None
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
        use std::io::Write;
        let mut file = NamedTempFile::new()?;
        file.write_all(&data)?;
        describe(file)
    })
    .await
    .map_err(|_| Error::Picture)?
}

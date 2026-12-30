use brender_protocol::wire::ImageFormat;
use brender_worker::{
    Error,
    macos_sandbox::{SandboxPaths, build_profile},
    picture::{Artifact, picture},
};
use png::{BitDepth, ColorType};
use rustix::{
    fs::{CWD, Mode, mkfifoat},
    process::geteuid,
};
use std::{io::Cursor, os::unix::fs::symlink, path::Path};

type Test<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn encode(pixels: &[u8], color: ColorType, depth: BitDepth) -> Test<Vec<u8>> {
    let mut data = Vec::new();
    let mut encoder = png::Encoder::new(&mut data, 16, 16);
    encoder.set_color(color);
    encoder.set_depth(depth);
    encoder.add_text_chunk("unsafe".into(), "metadata".into())?;
    let mut writer = encoder.write_header()?;
    writer.write_image_data(pixels)?;
    writer.finish()?;
    Ok(data)
}

async fn inspect(
    path: &Path,
    size: [u32; 2],
    format: ImageFormat,
) -> brender_worker::Result<Artifact> {
    let length = std::fs::symlink_metadata(path)?.len().max(1);
    picture(
        path.to_owned(),
        geteuid().as_raw(),
        format,
        size,
        i64::try_from(length)
            .map_err(|_| Error::Picture)?
            .try_into()?,
    )
    .await
}

#[tokio::test]
async fn preserves_color_grayscale_and_alpha_samples_and_strips_text() -> Test {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("output.png");
    for (depth, bytes) in [(BitDepth::Eight, 1), (BitDepth::Sixteen, 2)] {
        for (color, channels) in [
            (ColorType::Grayscale, 1),
            (ColorType::GrayscaleAlpha, 2),
            (ColorType::Rgb, 3),
            (ColorType::Rgba, 4),
        ] {
            let pixels: Vec<_> = (0..=255u8).cycle().take(256 * channels * bytes).collect();
            std::fs::write(&path, encode(&pixels, color, depth)?)?;
            let artifact = inspect(&path, [16, 16], ImageFormat::Png).await?;
            let data = std::fs::read(artifact.path())?;
            assert!(!data.windows(4).any(|w| w == b"tEXt"));
            let mut reader = png::Decoder::new(Cursor::new(data)).read_info()?;
            let mut actual = vec![0; pixels.len()];
            let info = reader.next_frame(&mut actual)?;
            assert_eq!((info.color_type, info.bit_depth), (color, depth));
            assert_eq!(actual, pixels);
        }
    }
    Ok(())
}

#[tokio::test]
async fn bad_crc_dimensions_owner_links_and_fifo_fail_before_publication() -> Test {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("image");
    let mut data = encode(&vec![0; 768], ColorType::Rgb, BitDepth::Eight)?;
    std::fs::write(&path, &data)?;
    for size in [[7681, 4320], [7680, 4321], [17, 16]] {
        assert!(matches!(
            inspect(&path, size, ImageFormat::Png).await,
            Err(Error::Picture)
        ));
    }
    let wrong = geteuid().as_raw().wrapping_add(1);
    assert!(matches!(
        picture(
            path.clone(),
            wrong,
            ImageFormat::Png,
            [16, 16],
            i64::try_from(data.len())?.try_into()?
        )
        .await,
        Err(Error::Picture)
    ));
    let link = dir.path().join("link");
    symlink(&path, &link)?;
    let fifo = dir.path().join("fifo");
    mkfifoat(CWD, &fifo, Mode::RUSR | Mode::WUSR)?;
    let hard = dir.path().join("hard");
    std::fs::hard_link(&path, &hard)?;
    for file in [&fifo, &link, &hard] {
        assert!(matches!(
            inspect(file, [16, 16], ImageFormat::Png).await,
            Err(Error::Picture)
        ));
    }
    std::fs::remove_file(hard)?;
    let idat = data
        .windows(4)
        .position(|w| w == b"IDAT")
        .ok_or("missing data")?;
    *data.get_mut(idat + 5).ok_or("short data")? ^= 1;
    std::fs::write(&path, data)?;
    assert!(matches!(
        inspect(&path, [16, 16], ImageFormat::Png).await,
        Err(Error::Picture)
    ));
    Ok(())
}

#[tokio::test]
async fn jpeg_scan_terminator_and_exr_display_window_are_checked() -> Test {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("output");
    std::fs::write(&path, [255])?;
    assert!(matches!(
        inspect(&path, [24, 12], ImageFormat::Jpeg).await,
        Err(Error::Picture)
    ));
    let jpeg = [
        255, 216, 255, 192, 0, 11, 8, 0, 12, 0, 24, 1, 1, 17, 0, 255, 218, 0, 8, 1, 1, 0, 0, 63, 0,
        42, 255, 217,
    ];
    std::fs::write(&path, jpeg)?;
    let artifact = inspect(&path, [24, 12], ImageFormat::Jpeg).await?;
    assert_eq!(std::fs::read(artifact.path())?, jpeg);
    std::fs::write(&path, jpeg.get(..jpeg.len() - 1).ok_or("jpeg")?)?;
    assert!(matches!(
        inspect(&path, [24, 12], ImageFormat::Jpeg).await,
        Err(Error::Picture)
    ));
    let mut exr = b"\x76\x2f\x31\x01\x02\0\0\0displayWindow\0box2i\0".to_vec();
    for n in [16_i32, -1, 0, 22, 11] {
        exr.extend(n.to_le_bytes());
    }
    std::fs::write(&path, &exr)?;
    let artifact = inspect(&path, [24, 12], ImageFormat::Exr).await?;
    assert_eq!(std::fs::read(artifact.path())?, exr);
    assert!(matches!(
        inspect(&path, [23, 12], ImageFormat::Exr).await,
        Err(Error::Picture)
    ));
    Ok(())
}

fn jpeg_segment(marker: u8, payload: &[u8]) -> Test<Vec<u8>> {
    let len = u16::try_from(payload.len() + 2)?;
    let mut segment = Vec::with_capacity(payload.len() + 4);
    segment.extend([0xff, marker]);
    segment.extend(len.to_be_bytes());
    segment.extend(payload);
    Ok(segment)
}

#[tokio::test]
async fn jpeg_strips_com_and_app1_metadata_while_preserving_jfif_icc_and_scan() -> Test {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("preview.jpg");
    let app0 = jpeg_segment(0xe0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0")?;
    let app1 = jpeg_segment(0xe1, b"Exif\0\0secret")?;
    let app2 = jpeg_segment(0xe2, b"ICC_PROFILE\0\x01\x01")?;
    let app13 = jpeg_segment(0xed, b"Photoshop 3.0\0hidden")?;
    let com1 = jpeg_segment(0xfe, b"Blender:File:/private/tmp/.tmpSecret/scene.blend")?;
    let com2 = jpeg_segment(0xfe, b"between-scans-secret")?;
    let app14 = jpeg_segment(0xee, b"Adobe-trailing-secret")?;
    let frame_header = jpeg_segment(0xc2, &[8, 0, 12, 0, 24, 1, 1, 0x11, 0])?;
    let scan_header_1 = jpeg_segment(0xda, &[1, 1, 0, 0, 0, 0])?;
    let scan_header_2 = jpeg_segment(0xda, &[1, 1, 0, 1, 63, 0])?;
    let scan1: &[u8] = &[0x11, 0xff, 0x00, 0x22, 0xff, 0xd0, 0x33];
    let scan2: &[u8] = &[0x44, 0xff, 0x00, 0x55];

    let mut input = vec![0xff, 0xd8];
    input.extend(&app0);
    input.extend([0xff, 0xff]);
    input.extend(&app1);
    input.extend(&app2);
    input.extend(&app13);
    input.extend(&com1);
    input.extend(&frame_header);
    input.extend(&scan_header_1);
    input.extend(scan1);
    input.extend([0xff, 0xff]);
    input.extend(&com2);
    input.extend(&scan_header_2);
    input.extend(scan2);
    input.extend(&app14);
    input.extend([0xff, 0xd9]);
    std::fs::write(&path, &input)?;

    let artifact = inspect(&path, [24, 12], ImageFormat::Jpeg).await?;
    let output = std::fs::read(artifact.path())?;
    let mut expected = vec![0xff, 0xd8];
    for part in [
        app0.as_slice(),
        app2.as_slice(),
        frame_header.as_slice(),
        scan_header_1.as_slice(),
        scan1,
        scan_header_2.as_slice(),
        scan2,
        &[0xff, 0xd9],
    ] {
        expected.extend(part);
    }
    assert_eq!(output, expected);
    for leaked in [
        b"Blender:File".as_slice(),
        b"/private/tmp".as_slice(),
        b"Exif".as_slice(),
        b"between-scans-secret".as_slice(),
        b"Photoshop".as_slice(),
        b"Adobe-trailing".as_slice(),
    ] {
        assert!(!output.windows(leaked.len()).any(|w| w == leaked));
    }
    Ok(())
}

#[tokio::test]
async fn jpeg_rejects_trailing_bytes_truncated_segments_and_invalid_headers() -> Test {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("bad.jpg");
    let sof0 = jpeg_segment(0xc0, &[8, 0, 12, 0, 24, 1, 1, 0x11, 0])?;
    let sos = jpeg_segment(0xda, &[1, 1, 0, 0, 63, 0])?;
    let mut valid = vec![0xff, 0xd8];
    valid.extend(&sof0);
    valid.extend(&sos);
    valid.extend([42, 0xff, 0xd9]);

    let mut trailing = valid.clone();
    trailing.extend([0x00, 0xff, 0xd9]);
    let truncated_com = vec![0xff, 0xd8, 0xff, 0xfe, 0x00, 0x10, 0x41, 0xff, 0xd9];
    let length_lt_2 = vec![0xff, 0xd8, 0xff, 0xfe, 0x00, 0x01, 0xff, 0xd9];
    let bad_frame = [
        vec![0xff, 0xd8],
        jpeg_segment(0xc0, &[8, 0, 12, 0, 24, 1])?,
        sos.clone(),
        vec![42, 0xff, 0xd9],
    ]
    .concat();
    let bad_scan = [
        vec![0xff, 0xd8],
        sof0.clone(),
        jpeg_segment(0xda, &[0, 0, 0, 0])?,
        vec![42, 0xff, 0xd9],
    ]
    .concat();
    let no_eoi = valid.get(..valid.len() - 2).ok_or("valid")?.to_vec();

    for case in [
        trailing,
        truncated_com,
        length_lt_2,
        bad_frame,
        bad_scan,
        no_eoi,
    ] {
        std::fs::write(&path, &case)?;
        assert!(matches!(
            inspect(&path, [24, 12], ImageFormat::Jpeg).await,
            Err(Error::Picture)
        ));
    }
    Ok(())
}

#[tokio::test]
async fn jpeg_rejects_empty_scans_and_mismatched_component_counts() -> Test {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("bad_scan.jpg");
    let sof0 = jpeg_segment(0xc0, &[8, 0, 12, 0, 24, 1, 1, 0x11, 0])?;
    let sos = jpeg_segment(0xda, &[1, 1, 0, 0, 63, 0])?;
    let empty_scan = [
        vec![0xff, 0xd8],
        sof0.clone(),
        sos.clone(),
        vec![0xff, 0xd9],
    ]
    .concat();
    let rst_only_scan = [
        vec![0xff, 0xd8],
        sof0.clone(),
        sos.clone(),
        vec![0xff, 0xd0, 0xff, 0xd9],
    ]
    .concat();
    let sos_exceeds_sof = [
        vec![0xff, 0xd8],
        sof0.clone(),
        jpeg_segment(0xda, &[2, 1, 0, 2, 0, 0, 63, 0])?,
        vec![42, 0xff, 0xd9],
    ]
    .concat();
    let contradictory_sof = [
        vec![0xff, 0xd8],
        sof0,
        jpeg_segment(
            0xc0,
            &[8, 0, 12, 0, 24, 3, 1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0],
        )?,
        sos,
        vec![42, 0xff, 0xd9],
    ]
    .concat();

    for case in [
        empty_scan,
        rst_only_scan,
        sos_exceeds_sof,
        contradictory_sof,
    ] {
        std::fs::write(&path, &case)?;
        assert!(matches!(
            inspect(&path, [24, 12], ImageFormat::Jpeg).await,
            Err(Error::Picture)
        ));
    }
    Ok(())
}

#[test]
fn seatbelt_limits_writes_exec_and_profile_injection() -> Test {
    let root = tempfile::tempdir()?;
    let make = |name: &str| -> Test<_> {
        let path = root.path().join(name);
        std::fs::create_dir(&path)?;
        Ok(path.canonicalize()?)
    };
    let paths = SandboxPaths {
        blender_app: &make("Blender.app")?,
        runner: &make("runner")?,
        scenes: &make("scenes")?,
        workspace: &make("private work")?,
        metal_cache: &make("isolated")?,
    };
    let profile = build_profile(&paths)?;
    assert!(profile.starts_with("(version 1)\n(deny default)"));
    assert!(!profile.contains("allow network"));
    for literal in [r#"(literal "/private/tmp")"#, r#"(literal "/tmp")"#] {
        assert!(profile.contains(literal));
    }
    assert_eq!(profile.matches("allow process-exec").count(), 1);
    assert!(profile.contains(&format!(
        "(allow process-exec* (subpath \"{}\"))",
        paths.blender_app.display()
    )));
    let writes = profile
        .lines()
        .find(|line| line.contains("allow file-read* file-read-metadata file-write*"))
        .ok_or("write rule")?;
    assert!(
        writes.contains("private work")
            && writes.contains("isolated")
            && !writes.contains("runner")
    );
    for name in ["org.blenderfoundation.blender", "a\"b", "a\\b", "a\nb"] {
        let invalid = make(name)?;
        assert_eq!(
            build_profile(&SandboxPaths {
                metal_cache: &invalid,
                ..paths
            }),
            Err(Error::Config)
        );
    }
    Ok(())
}

fn grayscale(
    width: u32,
    height: u32,
    depth: BitDepth,
    palette: bool,
    transparent: bool,
) -> Test<Vec<u8>> {
    let mut data = Vec::new();
    let mut encoder = png::Encoder::new(&mut data, width, height);
    encoder.set_compression(png::Compression::Fastest);
    encoder.set_depth(depth);
    if palette {
        encoder.set_color(ColorType::Indexed);
        encoder.set_palette(vec![1, 2, 3, 4, 5, 6]);
    }
    if transparent {
        encoder.set_trns(vec![0, 0]);
    }
    encoder.add_text_chunk("source".into(), "original".into())?;
    let mut writer = encoder.write_header()?;
    let stride = if depth == BitDepth::One {
        width.div_ceil(8)
    } else {
        width
    };
    writer.write_image_data(&vec![0; usize::try_from(stride * height)?])?;
    writer.finish()?;
    Ok(data)
}

#[tokio::test]
async fn portrait_at_pixel_budget_is_repacked_and_larger_images_are_verified_unchanged() -> Test {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("render.png");
    for (size, repack) in [([4320, 7680], true), ([8192, 4096], false)] {
        let [width, height] = size;
        let data = grayscale(width, height, BitDepth::Eight, false, false)?;
        std::fs::write(&path, &data)?;
        let file = inspect(&path, size, ImageFormat::Png).await?;
        let output = std::fs::read(file.path())?;
        if repack {
            assert!(!output.windows(4).any(|w| w == b"tEXt"));
            let mut decoder = png::Decoder::new(Cursor::new(output)).read_info()?;
            assert_eq!(decoder.info().size(), (width, height));
            while let Some(row) = decoder.next_row()? {
                assert!(row.data().iter().all(|v| *v == 0));
            }
            decoder.finish()?;
        } else {
            assert_eq!(data, output);
        }
    }
    Ok(())
}

#[tokio::test]
async fn palette_transparency_and_sub_byte_pngs_require_complete_streams() -> Test {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("snapshot");
    for (depth, palette, alpha) in [
        (BitDepth::Eight, true, false),
        (BitDepth::Eight, false, true),
        (BitDepth::One, false, false),
    ] {
        let data = grayscale(16, 16, depth, palette, alpha)?;
        std::fs::write(&path, &data)?;
        let file = inspect(&path, [16, 16], ImageFormat::Png).await?;
        assert_eq!(std::fs::read(file.path())?, data);
        std::fs::write(&path, data.get(..data.len() - 12).ok_or("missing trailer")?)?;
        assert!(matches!(
            inspect(&path, [16, 16], ImageFormat::Png).await,
            Err(Error::Picture)
        ));
    }
    Ok(())
}

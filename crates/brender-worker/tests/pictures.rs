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

fn encode_sized(
    width: u32,
    height: u32,
    pixels: &[u8],
    color: ColorType,
    depth: BitDepth,
) -> Test<Vec<u8>> {
    let mut data = Vec::new();
    let mut encoder = png::Encoder::new(&mut data, width, height);
    encoder.set_color(color);
    encoder.set_depth(depth);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(pixels)?;
    writer.finish()?;
    Ok(data)
}

fn gradient_pixels(width: u32, height: u32, alpha: impl Fn(u32, u32) -> u8) -> Vec<u8> {
    let mut out = Vec::with_capacity((width * height * 4) as usize);
    let mut state = 0x1234_5678_9abc_def0_u64;
    for y in 0..height {
        for x in 0..width {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let noise = u8::try_from((state >> 56) & 0x3f).unwrap_or(0);
            let r = u8::try_from((x * 2 + y) % 192)
                .unwrap_or(0)
                .saturating_add(noise);
            let g = u8::try_from((x + y * 3) % 192)
                .unwrap_or(0)
                .saturating_add(noise >> 1);
            let b = u8::try_from((x * 3 + y * 2) % 192)
                .unwrap_or(0)
                .saturating_add(noise);
            out.extend_from_slice(&[r, g, b, alpha(x, y)]);
        }
    }
    out
}

#[tokio::test]
async fn png_repack_strips_opaque_alpha_and_preserves_single_semitransparent_pixel() -> Test {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("alpha.png");
    let opaque8 = gradient_pixels(64, 64, |_, _| 255);
    let png8 = encode_sized(64, 64, &opaque8, ColorType::Rgba, BitDepth::Eight)?;
    std::fs::write(&path, &png8)?;
    let repacked = inspect(&path, [64, 64], ImageFormat::Png).await?;
    let repacked_bytes = std::fs::read(repacked.path())?;
    assert!(repacked_bytes.len() < png8.len());
    let mut reader = png::Decoder::new(Cursor::new(repacked_bytes)).read_info()?;
    let mut rgb = vec![0; reader.output_buffer_size().ok_or("buf")?];
    let info = reader.next_frame(&mut rgb)?;
    assert_eq!(
        (info.color_type, info.bit_depth),
        (ColorType::Rgb, BitDepth::Eight)
    );
    let expected_rgb: Vec<u8> = opaque8
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|&[r, g, b, _]| [r, g, b])
        .collect();
    assert_eq!(rgb.get(..info.buffer_size()), Some(expected_rgb.as_slice()));

    let mut almost_opaque8 = opaque8;
    *almost_opaque8.last_mut().ok_or("alpha")? = 254;
    let semi_png8 = encode_sized(64, 64, &almost_opaque8, ColorType::Rgba, BitDepth::Eight)?;
    std::fs::write(&path, &semi_png8)?;
    let kept = inspect(&path, [64, 64], ImageFormat::Png).await?;
    let mut reader = png::Decoder::new(Cursor::new(std::fs::read(kept.path())?)).read_info()?;
    let mut rgba = vec![0; reader.output_buffer_size().ok_or("buf")?];
    let info = reader.next_frame(&mut rgba)?;
    assert_eq!(
        (info.color_type, info.bit_depth),
        (ColorType::Rgba, BitDepth::Eight)
    );
    assert_eq!(
        rgba.get(..info.buffer_size()),
        Some(almost_opaque8.as_slice())
    );
    Ok(())
}

#[tokio::test]
async fn png_repack_strips_16bit_opaque_alpha_and_preserves_16bit_transparency() -> Test {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("alpha16.png");
    let mut opaque16 = Vec::with_capacity(32 * 32 * 8);
    let mut state = 0xfeed_face_cafe_beef_u64;
    for _ in 0..(32 * 32u16) {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let r = u16::try_from((state >> 48) & 0xffff).unwrap_or(0);
        let g = u16::try_from((state >> 32) & 0xffff).unwrap_or(0);
        let b = u16::try_from((state >> 16) & 0xffff).unwrap_or(0);
        opaque16.extend_from_slice(&r.to_be_bytes());
        opaque16.extend_from_slice(&g.to_be_bytes());
        opaque16.extend_from_slice(&b.to_be_bytes());
        opaque16.extend_from_slice(&0xffffu16.to_be_bytes());
    }
    let png16 = encode_sized(32, 32, &opaque16, ColorType::Rgba, BitDepth::Sixteen)?;
    std::fs::write(&path, &png16)?;
    let repacked = inspect(&path, [32, 32], ImageFormat::Png).await?;
    let repacked_bytes = std::fs::read(repacked.path())?;
    assert!(repacked_bytes.len() < png16.len());
    let mut reader = png::Decoder::new(Cursor::new(repacked_bytes)).read_info()?;
    let mut rgb16 = vec![0; reader.output_buffer_size().ok_or("buf")?];
    let info = reader.next_frame(&mut rgb16)?;
    assert_eq!(
        (info.color_type, info.bit_depth),
        (ColorType::Rgb, BitDepth::Sixteen)
    );
    let expected_rgb16: Vec<u8> = opaque16
        .as_chunks::<8>()
        .0
        .iter()
        .flat_map(|&[r0, r1, g0, g1, b0, b1, _, _]| [r0, r1, g0, g1, b0, b1])
        .collect();
    assert_eq!(
        rgb16.get(..info.buffer_size()),
        Some(expected_rgb16.as_slice())
    );

    let mut semi16 = opaque16;
    *semi16.last_mut().ok_or("alpha16")? = 0xfe;
    std::fs::write(
        &path,
        encode_sized(32, 32, &semi16, ColorType::Rgba, BitDepth::Sixteen)?,
    )?;
    let kept = inspect(&path, [32, 32], ImageFormat::Png).await?;
    let mut reader = png::Decoder::new(Cursor::new(std::fs::read(kept.path())?)).read_info()?;
    let mut kept16 = vec![0; reader.output_buffer_size().ok_or("buf")?];
    let info = reader.next_frame(&mut kept16)?;
    assert_eq!(
        (info.color_type, info.bit_depth),
        (ColorType::Rgba, BitDepth::Sixteen)
    );
    assert_eq!(kept16.get(..info.buffer_size()), Some(semi16.as_slice()));
    Ok(())
}

#[tokio::test]
async fn webp_encodes_rgb_opaque_rgba_transparent_rgba_16bit_and_grayscale() -> Test {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("input.png");
    let rgba_opaque = gradient_pixels(128, 96, |_, _| 255);
    let png_opaque = encode_sized(128, 96, &rgba_opaque, ColorType::Rgba, BitDepth::Eight)?;
    std::fs::write(&path, &png_opaque)?;
    let out_opaque = inspect(&path, [128, 96], ImageFormat::Webp).await?;
    let bytes = std::fs::read(out_opaque.path())?;
    assert_eq!(bytes.get(..4), Some(b"RIFF".as_slice()));
    assert_eq!(bytes.get(8..12), Some(b"WEBP".as_slice()));
    assert!(bytes.len() < png_opaque.len());
    let img = webp_turbo::read(&bytes, webp_turbo::DecodeLimits::default())?;
    assert_eq!((img.width(), img.height()), (128, 96));
    assert!(!img.has_alpha());

    let rgba_alpha = gradient_pixels(128, 96, |x, _| if x < 64 { 0 } else { 200 });
    std::fs::write(
        &path,
        encode_sized(128, 96, &rgba_alpha, ColorType::Rgba, BitDepth::Eight)?,
    )?;
    let out_alpha = inspect(&path, [128, 96], ImageFormat::Webp).await?;
    let bytes = std::fs::read(out_alpha.path())?;
    let img = webp_turbo::read(&bytes, webp_turbo::DecodeLimits::default())?;
    assert_eq!((img.width(), img.height()), (128, 96));
    assert!(img.has_alpha());
    let decoded = img.to_rgba8(webp_turbo::AlphaOutput::Straight)?;
    assert_eq!(decoded.get(3), Some(&0));
    assert_eq!(decoded.get(64 * 4 + 3), Some(&200));

    let rgb8: Vec<u8> = rgba_opaque
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|&[r, g, b, _]| [r, g, b])
        .collect();
    let gray8: Vec<u8> = (0..128 * 96)
        .map(|i| u8::try_from(i % 256).unwrap_or(0))
        .collect();
    let rgba16: Vec<u8> = rgba_opaque.iter().flat_map(|&b| [b, b]).collect();
    for (pixels, color, depth) in [
        (rgb8, ColorType::Rgb, BitDepth::Eight),
        (gray8, ColorType::Grayscale, BitDepth::Eight),
        (rgba16, ColorType::Rgba, BitDepth::Sixteen),
    ] {
        std::fs::write(&path, encode_sized(128, 96, &pixels, color, depth)?)?;
        let out = inspect(&path, [128, 96], ImageFormat::Webp).await?;
        let webp = std::fs::read(out.path())?;
        let img = webp_turbo::read(&webp, webp_turbo::DecodeLimits::default())?;
        assert_eq!((img.width(), img.height()), (128, 96));
    }
    let indexed = grayscale(16, 16, BitDepth::Eight, true, false)?;
    std::fs::write(&path, indexed)?;
    assert!(matches!(
        inspect(&path, [16, 16], ImageFormat::Webp).await,
        Err(Error::Picture)
    ));
    Ok(())
}

#[tokio::test]
async fn grayscale_alpha_opaque_strip_works_for_8bit_and_16bit_png_and_webp() -> Test {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("ga.png");
    let mut state = 0x1357_2468_9ace_bdf0_u64;
    let mut ga8 = Vec::with_capacity(64 * 64 * 2);
    let mut ga16 = Vec::with_capacity(32 * 32 * 4);
    for _ in 0..(64 * 64) {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        ga8.extend_from_slice(&[u8::try_from((state >> 56) & 0xff).unwrap_or(0), 255]);
    }
    for _ in 0..(32 * 32) {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        let g = u16::try_from((state >> 48) & 0xffff).unwrap_or(0);
        ga16.extend_from_slice(&g.to_be_bytes());
        ga16.extend_from_slice(&0xffffu16.to_be_bytes());
    }
    for (size, pixels, depth) in [
        ([64, 64], ga8.as_slice(), BitDepth::Eight),
        ([32, 32], ga16.as_slice(), BitDepth::Sixteen),
    ] {
        let orig = encode_sized(size[0], size[1], pixels, ColorType::GrayscaleAlpha, depth)?;
        std::fs::write(&path, &orig)?;
        let repacked = inspect(&path, size, ImageFormat::Png).await?;
        let out_bytes = std::fs::read(repacked.path())?;
        assert!(out_bytes.len() < orig.len());
        let mut reader = png::Decoder::new(Cursor::new(out_bytes)).read_info()?;
        let mut buf = vec![0; reader.output_buffer_size().ok_or("buf")?];
        let info = reader.next_frame(&mut buf)?;
        assert_eq!(
            (info.color_type, info.bit_depth),
            (ColorType::Grayscale, depth)
        );
        let webp_art = inspect(&path, size, ImageFormat::Webp).await?;
        let webp_bytes = std::fs::read(webp_art.path())?;
        let img = webp_turbo::read(&webp_bytes, webp_turbo::DecodeLimits::default())?;
        assert_eq!((img.width(), img.height()), (size[0], size[1]));
        assert!(!img.has_alpha());
    }
    let mut semi8 = ga8;
    *semi8.last_mut().ok_or("alpha")? = 128;
    std::fs::write(
        &path,
        encode_sized(64, 64, &semi8, ColorType::GrayscaleAlpha, BitDepth::Eight)?,
    )?;
    let kept = inspect(&path, [64, 64], ImageFormat::Png).await?;
    let reader = png::Decoder::new(Cursor::new(std::fs::read(kept.path())?)).read_info()?;
    assert_eq!(reader.info().color_type, ColorType::GrayscaleAlpha);
    let semi_webp = inspect(&path, [64, 64], ImageFormat::Webp).await?;
    let semi_bytes = std::fs::read(semi_webp.path())?;
    let img = webp_turbo::read(&semi_bytes, webp_turbo::DecodeLimits::default())?;
    assert!(img.has_alpha());
    Ok(())
}

fn build_riff_webp(chunks: &[(&[u8; 4], &[u8], Option<u8>)]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(b"WEBP");
    for (tag, payload, pad) in chunks {
        body.extend_from_slice(*tag);
        body.extend_from_slice(&(u32::try_from(payload.len()).unwrap_or(0)).to_le_bytes());
        body.extend_from_slice(payload);
        if let Some(byte) = pad {
            body.push(*byte);
        }
    }
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(u32::try_from(body.len()).unwrap_or(0)).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

fn vp8_payload(tag: u8, start: [u8; 3], w: u16, h: u16) -> [u8; 10] {
    let [s0, s1, s2] = start;
    let [w0, w1] = w.to_le_bytes();
    let [h0, h1] = h.to_le_bytes();
    [tag, 0, 0, s0, s1, s2, w0, w1, h0, h1]
}

fn vp8l_payload(packed: u32) -> [u8; 5] {
    let [b0, b1, b2, b3] = packed.to_le_bytes();
    [0x2f, b0, b1, b2, b3]
}

fn vp8x_payload(flags: u8, reserved: [u8; 3], w: u32, h: u32) -> [u8; 10] {
    let [r0, r1, r2] = reserved;
    let [w0, w1, w2, _] = (w - 1).to_le_bytes();
    let [h0, h1, h2, _] = (h - 1).to_le_bytes();
    [flags, r0, r1, r2, w0, w1, w2, h0, h1, h2]
}

#[test]
fn webp_header_parser_validates_vp8_vp8l_vp8x_and_rejects_corrupt_headers() {
    use brender_worker::picture::webp_dimensions;
    let valid_vp8 = vp8_payload(0x00, [0x9d, 0x01, 0x2a], 1920, 1080);
    assert_eq!(
        webp_dimensions(&build_riff_webp(&[(b"VP8 ", &valid_vp8, None)])),
        Some([1920, 1080])
    );
    for bad in [
        vp8_payload(0x01, [0x9d, 0x01, 0x2a], 1920, 1080),
        vp8_payload(0x00, [0x00, 0x01, 0x2a], 1920, 1080),
        vp8_payload(0x00, [0x9d, 0x01, 0x2a], 0, 1080),
    ] {
        assert_eq!(
            webp_dimensions(&build_riff_webp(&[(b"VP8 ", &bad, None)])),
            None
        );
    }
    assert_eq!(
        webp_dimensions(&build_riff_webp(&[
            (b"VP8 ", &valid_vp8, None),
            (b"JUNK", &[0, 0], None)
        ])),
        None
    );

    let packed: u32 = (640 - 1) | ((480 - 1) << 14);
    let vp8l_bytes = vp8l_payload(packed);
    assert_eq!(
        webp_dimensions(&build_riff_webp(&[(b"VP8L", &vp8l_bytes, Some(0))])),
        Some([640, 480])
    );
    assert_eq!(
        webp_dimensions(&build_riff_webp(&[(b"VP8L", &vp8l_bytes, None)])),
        None
    );
    assert_eq!(
        webp_dimensions(&build_riff_webp(&[(b"VP8L", &vp8l_bytes, Some(1))])),
        None
    );
    assert_eq!(
        webp_dimensions(&build_riff_webp(&[(
            b"VP8L",
            &vp8l_payload(packed | (1 << 29)),
            Some(0)
        )])),
        None
    );
    assert_webp_vp8x_validation(&valid_vp8, vp8l_bytes);
}

fn assert_webp_vp8x_validation(valid_vp8: &[u8; 10], valid_vp8l: [u8; 5]) {
    use brender_worker::picture::webp_dimensions;
    let ok_vp8x = vp8x_payload(0x10, [0, 0, 0], 1920, 1080);
    assert_eq!(
        webp_dimensions(&build_riff_webp(&[
            (b"VP8X", &ok_vp8x, None),
            (b"VP8 ", valid_vp8, None)
        ])),
        Some([1920, 1080])
    );
    let ok_vp8x_lossless = vp8x_payload(0x10, [0, 0, 0], 640, 480);
    assert_eq!(
        webp_dimensions(&build_riff_webp(&[
            (b"VP8X", &ok_vp8x_lossless, None),
            (b"VP8L", &valid_vp8l, Some(0))
        ])),
        Some([640, 480])
    );
    assert_eq!(
        webp_dimensions(&build_riff_webp(&[(b"VP8X", &ok_vp8x, None)])),
        None
    );
    assert_eq!(
        webp_dimensions(&build_riff_webp(&[
            (b"VP8X", &vp8x_payload(0x10, [0, 0, 0], 641, 480), None),
            (b"VP8L", &valid_vp8l, Some(0))
        ])),
        None
    );
    for bad in [
        vp8x_payload(0x10, [0, 0, 0], 3840, 2160),
        vp8x_payload(0x02, [0, 0, 0], 1920, 1080),
        vp8x_payload(0x01, [0, 0, 0], 1920, 1080),
        vp8x_payload(0x80, [0, 0, 0], 1920, 1080),
        vp8x_payload(0x10, [1, 0, 0], 1920, 1080),
        vp8x_payload(0x10, [0, 0, 0], 65_536, 65_536),
    ] {
        assert_eq!(
            webp_dimensions(&build_riff_webp(&[
                (b"VP8X", &bad, None),
                (b"VP8 ", valid_vp8, None)
            ])),
            None
        );
    }
}

#[test]
fn brender_worker_binary_exits_3_on_missing_config_and_validates_runner_dir() -> Test {
    use std::io::{Read, Write};
    let bin = env!("CARGO_BIN_EXE_brender-worker");
    let missing = std::process::Command::new(bin).env_clear().output()?;
    assert_eq!(missing.status.code(), Some(3));

    let tmp = tempfile::tempdir()?;
    let empty_dir = tmp.path().join("empty");
    std::fs::create_dir(&empty_dir)?;
    let bad_dir = run_worker_bin(bin, "http://127.0.0.1:1", &empty_dir, None)?;
    assert_eq!(bad_dir.status.code(), Some(3));

    let pkg_dir = tmp.path().join("pkg");
    let inner_dir = pkg_dir.join("brender_runner");
    std::fs::create_dir_all(&inner_dir)?;
    std::fs::write(inner_dir.join("__main__.py"), b"")?;

    let bad_url = run_worker_bin(bin, "http://example.test", &pkg_dir, None)?;
    assert_eq!(bad_url.status.code(), Some(3));

    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let server = std::thread::spawn(move || {
        for _ in 0..3 {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                );
            }
        }
    });
    let url = format!("http://{addr}");
    for (dir, cwd) in [
        (pkg_dir.as_path(), None),
        (Path::new("pkg"), Some(tmp.path())),
        (Path::new("pkg/brender_runner"), Some(tmp.path())),
    ] {
        let out = run_worker_bin(bin, &url, dir, cwd)?;
        assert_eq!(out.status.code(), Some(1));
        assert!(!String::from_utf8_lossy(&out.stderr).contains("brt_"));
    }
    let _ = server.join();
    Ok(())
}

fn run_worker_bin(
    bin: &str,
    api_url: &str,
    runner_dir: &Path,
    cwd: Option<&Path>,
) -> std::io::Result<std::process::Output> {
    let mut cmd = std::process::Command::new(bin);
    cmd.env_clear()
        .env("BRENDER_API_URL", api_url)
        .env("BRENDER_WORKER_ID", "wrk-aaaaaaaaaaaaaaaaaaaa")
        .env(
            "BRENDER_START_TOKEN",
            format!("brt_wrk-aaaaaaaaaaaaaaaaaaaa_{}", "a".repeat(64)),
        )
        .env("BRENDER_RUNNER_DIR", runner_dir);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.output()
}

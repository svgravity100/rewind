use super::*;
use crate::{avi::ClipSpec, mp4, settings::Codec};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn handle_count() -> u32 {
    let mut count = 0;
    unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) }
        .expect("GetProcessHandleCount");
    count
}

#[test]
#[ignore = "requires NVIDIA HEVC; run alone to measure process handles"]
fn nvenc_returns_from_fallback_without_handle_growth() {
    const W: u32 = 2560;
    const H: u32 = 1440;
    const FPS: u32 = 60;
    const FRAMES: usize = 6;
    const SEGMENTS: usize = 128;
    const DELAY: Duration = Duration::from_millis(3100);

    mf::com_init();
    let device =
        standalone_video_device("NVENC recovery regression").expect("hardware video device");
    let manager = unsafe {
        let adapter = device.cast::<IDXGIDevice>().unwrap().GetAdapter().unwrap();
        assert_eq!(
            adapter.GetDesc().unwrap().VendorId,
            0x10de,
            "requires NVIDIA"
        );
        device_manager(&device).expect("DXGI device manager")
    };
    let conv = Converter::new_with_manager(&device, W, H, W, H, FPS, &manager).unwrap();
    let blank = texture(
        &device,
        W,
        H,
        DXGI_FORMAT_B8G8R8A8_UNORM,
        (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
    )
    .unwrap();
    unsafe {
        let mut view = None;
        device
            .CreateRenderTargetView(&blank, None, Some(&mut view))
            .unwrap();
        device
            .GetImmediateContext()
            .unwrap()
            .ClearRenderTargetView(&view.unwrap(), &[0.5, 0.5, 0.5, 1.0]);
    }

    let mut encoder = mf::SegmentEncoder::default();
    let open = |encoder: &mut mf::SegmentEncoder, standard: bool, generation| {
        let opened = encoder
            .open(None, (W, H), FPS, 8_000_000, Codec::Hevc, Some(&manager))
            .unwrap();
        assert_eq!(encoder.using_standard(), standard);
        assert_eq!(encoder.using_nvenc(), !standard);
        assert_eq!(encoder.generation(), generation);
        opened
    };
    let write = |encoder: &mut mf::SegmentEncoder, writer: &mut mf::VideoSegWriter, slot| {
        let sample = conv.convert(&blank).unwrap();
        encoder
            .write(writer, mf::VideoFrame::Texture(&sample.0), slot)
            .unwrap();
    };
    let segment = |encoder: &mut mf::SegmentEncoder, standard, generation, frames, delay| {
        let (mut writer, memory) = open(encoder, standard, generation);
        let started = Instant::now();
        if delay {
            encoder.delay_next_nvenc_output(DELAY);
        }
        for slot in 0..frames {
            write(encoder, &mut writer, slot as u64);
        }
        encoder.drain(&writer).unwrap();
        if delay {
            assert!(started.elapsed() >= DELAY);
        }
        writer.finish().unwrap();
        let output = mp4::parse(memory.unwrap().bytes().unwrap()).unwrap();
        assert_eq!(output.frames.len(), frames);
        assert!(output.frames[0].key);
        for (slot, frame) in output.frames.iter().enumerate() {
            let actual = frame.time as f64 * f64::from(FPS) / f64::from(output.timescale);
            assert!((actual - slot as f64).abs() <= 0.1, "slot {slot}: {actual}");
        }
        output.data
    };

    let slow = segment(&mut encoder, false, 0, FRAMES, true);
    for _ in 0..2 {
        let (mut writer, _) = open(&mut encoder, false, 0);
        write(&mut encoder, &mut writer, 0);
        encoder.suppress_nvenc_events();
        let error = encoder.drain(&writer).unwrap_err();
        assert!(
            error.contains("дренирование; кадров в очереди: 1"),
            "{error}"
        );
        assert_eq!(encoder.generation(), 0, "a failure is not a transition");
    }
    let fallback = segment(&mut encoder, true, 1, FRAMES, false);
    // Closing a standard segment is not proof the persistent encoder works.
    segment(&mut encoder, true, 1, FRAMES, false);
    encoder.expire_nvenc_cooldown();
    let recovered = segment(&mut encoder, false, 2, 600, false);
    for _ in 0..8 {
        segment(&mut encoder, false, 2, FRAMES, false);
    }
    let before = handle_count();
    for _ in 0..SEGMENTS {
        segment(&mut encoder, false, 2, FRAMES, false);
    }
    let after = handle_count();
    let growth = i64::from(after) - i64::from(before);
    eprintln!(
        "HEVC 1440p60 after recovery: {before} -> {after} handles ({growth:+} over {SEGMENTS} segments)"
    );
    assert!(
        growth <= 48,
        "gained {growth} handles over {SEGMENTS} segments"
    );

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "rewind-nvenc-recovery-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir(&dir).unwrap();
    let dir = TempDir(dir);
    for (name, bytes) in [
        ("slow", slow),
        ("fallback", fallback),
        ("recovered", recovered),
    ] {
        let path = dir.0.join(format!("{name}.mp4"));
        fs::write(&path, bytes).unwrap();
        let (w, h, bgra) = mf::last_frame_bgra(&path).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(w, W, "{name}");
        assert!(h >= H, "{name}: {h}");
        assert!(
            bgra[..(W * H * 4) as usize]
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[..3].iter().all(|&value| value.abs_diff(128) <= 24)),
            "{name}: unexpected decoded pixels"
        );
    }
}

#[test]
#[ignore = "requires NVIDIA hardware with H.264 and HEVC encoding; run alone to measure process handles"]
fn nvenc_segments_bound_handles_and_keep_frames() {
    const W: u32 = 640;
    const H: u32 = 360;
    const FPS: u32 = 60;
    const BITRATE: u32 = 1_000_000;
    const WARMUP: usize = 8;
    const SEGMENTS: usize = 128;
    const FRAMES: usize = 6;

    mf::com_init();
    let device =
        standalone_video_device("NVENC segment regression").expect("hardware video device");
    let manager = unsafe {
        let adapter = device.cast::<IDXGIDevice>().unwrap().GetAdapter().unwrap();
        assert_eq!(
            adapter.GetDesc().unwrap().VendorId,
            0x10de,
            "requires NVIDIA"
        );
        device_manager(&device).expect("DXGI device manager")
    };
    let conv =
        Converter::new_with_manager(&device, W, H, W, H, FPS, &manager).expect("GPU converter");
    let blank = texture(
        &device,
        W,
        H,
        DXGI_FORMAT_B8G8R8A8_UNORM,
        (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
    )
    .expect("synthetic input texture");
    let (ctx, view) = unsafe {
        let mut view = None;
        device
            .CreateRenderTargetView(&blank, None, Some(&mut view))
            .expect("synthetic render target");
        (device.GetImmediateContext().unwrap(), view.unwrap())
    };

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("rewind-nvenc-{}-{nonce}", std::process::id()));
    fs::create_dir(&dir).expect("create isolated NVENC test directory");
    let dir = TempDir(dir);
    let path = dir.0.join("segment.mp4");

    let measurements = [Codec::H264, Codec::Hevc].map(|codec| {
        let mut encoder = mf::SegmentEncoder::default();
        let mut first_stsd = None;
        let mut saved = Vec::new();
        let mut drains = Vec::new();
        let mut segment = |index: usize| {
            let frames = match index {
                0 => 1,
                1 => 600,
                _ => FRAMES,
            };
            let in_memory = index.is_multiple_of(2);
            let gray = if in_memory { 64u8 } else { 192 };
            let level = f32::from(gray) / 255.0;
            unsafe { ctx.ClearRenderTargetView(&view, &[level, level, level, 1.0]) };
            let (mut writer, memory) = encoder
                .open(
                    (!in_memory).then_some(path.as_path()),
                    (W, H),
                    FPS,
                    BITRATE,
                    codec,
                    Some(&manager),
                )
                .expect("hardware segment writer");
            assert!(encoder.using_nvenc(), "unexpected standard writer");
            for frame in 0..frames {
                let sample = conv.convert(&blank).expect("convert synthetic frame");
                encoder
                    .write(
                        &mut writer,
                        mf::VideoFrame::Texture(&sample.0),
                        frame as u64,
                    )
                    .expect("write GPU frame");
            }
            let started = Instant::now();
            encoder.drain(&writer).expect("drain GPU frames");
            drains.push(started.elapsed());
            writer.finish().expect("finalize MP4");
            let bytes = if let Some(memory) = memory {
                memory.bytes().expect("read memory MP4")
            } else {
                let bytes = fs::read(&path).expect("read disk MP4");
                fs::remove_file(&path).expect("remove disk MP4");
                bytes
            };
            let mp4 =
                mp4::parse(bytes).unwrap_or_else(|e| panic!("{codec:?} segment {index}: {e}"));
            assert_eq!(mp4.frames.len(), frames, "{codec:?} segment {index}");
            assert!(
                mp4.frames[0].key,
                "{codec:?} segment {index}: not a keyframe"
            );
            for slot in [0, frames - 1] {
                let actual =
                    mp4.frames[slot].time as f64 * f64::from(FPS) / f64::from(mp4.timescale);
                assert!(
                    (actual - slot as f64).abs() <= 0.1,
                    "{codec:?} segment {index}: slot {slot} has timestamp at slot {actual}"
                );
            }
            // stsd starts with version/flags and entry count, then the sample entry size and type.
            let tag = mp4.stsd.get(12..16);
            assert!(
                match codec {
                    Codec::H264 => tag == Some(b"avc1"),
                    Codec::Hevc => tag == Some(b"hvc1") || tag == Some(b"hev1"),
                },
                "{codec:?} segment {index}: wrong MP4 sample entry {tag:?}"
            );
            if let Some(first) = &first_stsd {
                assert_eq!(&mp4.stsd, first, "{codec:?} segment {index}: stsd changed");
            } else {
                first_stsd = Some(mp4.stsd);
            }
            if index >= WARMUP + SEGMENTS - 2 {
                saved.push((gray, mp4.data));
            }
        };
        (0..WARMUP).for_each(&mut segment);
        let before = handle_count();
        (WARMUP..WARMUP + SEGMENTS).for_each(segment);
        let after = handle_count();
        drains.sort_unstable();
        eprintln!(
            "{codec:?} drain p95={:?}, max={:?}",
            drains[drains.len() * 95 / 100],
            drains.last().unwrap()
        );
        let growth = i64::from(after) - i64::from(before);
        eprintln!("{codec:?}: {before} -> {after} handles ({growth:+} over {SEGMENTS} segments)");
        (codec, growth, saved)
    });

    let check_gray = |path: &Path, gray: u8| {
        // The HEVC decoder pads the surface to 384 rows. Check the actual
        // MP4 display dimensions and every pixel in the 360 visible rows.
        let desc = mp4::read(path).unwrap().stsd;
        assert_eq!(&desc[40..42], &(W as u16).to_be_bytes());
        assert_eq!(&desc[42..44], &(H as u16).to_be_bytes());
        let (w, h, bgra) =
            mf::last_frame_bgra(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        assert_eq!(w, W);
        assert!(h >= H);
        let mismatch = bgra[..(W * H * 4) as usize]
            .as_chunks::<4>()
            .0
            .iter()
            .find(|px| px[..3].iter().any(|&v| v.abs_diff(gray) > 24));
        assert!(
            mismatch.is_none(),
            "{}: expected gray {gray}, found BGRA {mismatch:?}",
            path.display()
        );
    };
    for (codec, growth, saved) in measurements {
        assert!(
            growth <= 48,
            "{codec:?}: gained {growth} handles over {SEGMENTS} segments"
        );
        assert_eq!(saved.len(), 2);
        let last_gray = saved[1].0;
        let segments: Vec<_> = saved
            .into_iter()
            .enumerate()
            .map(|(i, (gray, bytes))| {
                let path = dir.0.join(format!("{codec:?}-{i}.mp4"));
                fs::write(&path, bytes).expect("save standalone segment");
                check_gray(&path, gray);
                mf::SegRef {
                    mp4: path,
                    audio: PathBuf::new(),
                    base_slot: (i * FRAMES) as u64,
                }
            })
            .collect();
        let joined = dir.0.join(format!("{codec:?}-joined.mp4"));
        let spec = ClipSpec {
            from_ms: 0,
            to_ms: 200,
            fps: FPS,
            width: W,
            height: H,
            audio_tracks: 0,
            mix_weights: None,
        };
        mf::save_mp4(&segments, &spec, &joined).expect("join NVENC segments");
        assert_eq!(mp4::read(&joined).unwrap().frames.len(), 2 * FRAMES);
        check_gray(&joined, last_gray);
    }
}

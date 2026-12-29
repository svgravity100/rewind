use super::*;
use crate::settings::Codec;
use std::sync::atomic::AtomicU64;

mod nvenc_recovery;

struct TestDir(PathBuf);
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixture(storage: StorageMode) -> (TestDir, History, Receiver<Finalize>, Receiver<Arc<Segment>>) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = TestDir(std::env::temp_dir().join(format!(
        "rewind-writer-{nonce}-{}",
        NEXT.fetch_add(1, Relaxed)
    )));
    let session = Session::open(
        root.0.join(format!("rw-{}-123", std::process::id())),
        storage,
    )
    .unwrap();
    let spec = Spec {
        storage,
        budget: 1 << 20,
        w: 16,
        h: 16,
        fps: 30,
        audio_tracks: 0,
        format: Format::Avi,
        codec: Codec::H264,
        bitrate: 1_000_000,
        n_parts: 0,
    };
    let (finalize, finished) = bounded(1);
    let (spill, spills) = bounded(1);
    let shared = Arc::new(Shared::default());
    shared.buffer_secs.store(30, Relaxed);
    let history = History {
        spec,
        session,
        segments: VecDeque::new(),
        cur: None,
        encoder: Default::default(),
        index: 0,
        epoch: 0,
        shared,
        events: bounded(4).0,
        finalize,
        spill,
        next_update: 0,
    };
    (root, history, finished, spills)
}

fn picture(h: &mut History, finished: &Receiver<Finalize>, slot: u64) -> Arc<Segment> {
    let mut jpeg = Vec::new();
    jpeg_encoder::Encoder::new(&mut jpeg, 70)
        .encode(&[90; 16 * 16 * 3], 16, 16, jpeg_encoder::ColorType::Rgb)
        .unwrap();
    h.record(slot * 1000 / 30, avi::KIND_VIDEO, slot, &jpeg)
        .unwrap();
    h.close();
    let (cur, seg) = finished.try_recv().unwrap();
    cur.finish(&seg).unwrap();
    seg
}

#[test]
fn standard_gpu_initialization_failure_is_not_a_disk_open_failure() {
    use windows::Win32::Media::MediaFoundation::MFCreateDXGIDeviceManager;

    mf::com_init();
    mf::startup().unwrap();
    let mut manager = None;
    unsafe { MFCreateDXGIDeviceManager(&mut 0, &mut manager).unwrap() };
    let manager = manager.unwrap();
    let mut outcomes = Vec::new();
    for disk_error in [true, false] {
        let (_root, mut h, _finished, _spills) = fixture(StorageMode::Disk);
        h.spec.w = 640;
        h.spec.h = 360;
        h.spec.format = Format::Mp4;
        mf::nvenc_force_standard(&mut h.encoder);
        if disk_error {
            h.current(0).unwrap();
            // The records exist already, but the MP4 destination has no parent.
            h.session.dir = h.session.dir.join("missing");
        } else {
            mf::fail_next_standard_input_type();
        }
        let err = h
            .frame(0, 0, Some(&manager), mf::VideoFrame::Nv12(&[]))
            .unwrap_err();
        eprintln!("disk_error={disk_error}: {err:?}");
        assert!(h.cur.as_ref().unwrap().video.is_none());
        assert!(!h.encoder.using_standard(), "no writer was opened");
        assert_eq!(matches!(err, mf::VideoError::Sink(_)), disk_error);
        outcomes.push(err.is_standard_encoder());
    }
    assert_eq!(outcomes, [false, true]);
}

#[test]
fn synthetic_mp4_survives_queue_and_immediate_stop_in_every_mode() {
    mf::com_init();
    for mode in [StorageMode::Disk, StorageMode::Ram, StorageMode::Hybrid] {
        let (root, history, _, _) = fixture(mode);
        let spec = Spec {
            format: Format::Mp4,
            w: 640,
            h: 360,
            ..history.spec
        };
        let out = root.0.join("recording.mp4");
        let queue = SaveQueue::new();
        let (tx, rx) = bounded(12);
        let (events, results) = bounded(8);
        for slot in 0..6 {
            history.shared.raw_queued.fetch_add(1, Relaxed);
            tx.send(WriterMsg::Raw {
                slot,
                data: vec![128; 640 * 360 * 3 / 2],
            })
            .unwrap();
        }
        tx.send(WriterMsg::Save {
            from_ms: 0,
            to_ms: 175,
            out: out.clone(),
            what: "Клип".into(),
            permit: queue.reserve().unwrap(),
        })
        .unwrap();
        tx.send(WriterMsg::Stop).unwrap();
        run(
            rx,
            history.shared.clone(),
            Instant::now(),
            spec,
            history.session,
            events,
            queue.clone(),
        );
        assert_eq!(queue.pending(), 0);
        match results.try_recv().unwrap() {
            AppEvent::Saved { path, secs, .. } => {
                assert_eq!(path, out);
                assert_eq!(secs, 6.0 / 30.0);
            }
            AppEvent::Error(msg) => panic!("{mode:?}: {msg}"),
        }
        mf::assert_h264_samples(&fs::read(&out).unwrap(), 6);
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 1);
    }
}

#[test]
#[ignore = "requires NVIDIA HEVC; run alone to measure process handles"]
fn nvenc_keeps_session_across_audio_only_intervals() {
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
    let handles = || {
        let mut count = 0;
        // SAFETY: pseudo-handle for this process and a writable local count.
        unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count).unwrap() };
        count
    };
    mf::com_init();
    let (_root, mut h, finished, _spills) = fixture(StorageMode::Ram);
    h.spec.format = Format::Mp4;
    h.spec.codec = Codec::Hevc;
    h.spec.w = 640;
    h.spec.h = 360;
    let data = vec![128; 640 * 360 * 3 / 2];
    let mut before = 0;
    for i in 0..40 {
        let now = i * 20_000;
        for offset in [0, 1, 30] {
            h.frame(
                now + offset * 1000 / 30,
                i * 600 + offset,
                None,
                mf::VideoFrame::Nv12(&data),
            )
            .unwrap();
        }
        h.rotate_if_due(now + 10_000);
        assert!(h.encoder.using_nvenc());
        let (cur, seg) = finished.try_recv().unwrap();
        cur.finish(&seg).unwrap();
        let payload = seg.snapshot(Duration::ZERO).unwrap().unwrap();
        let mp4 = crate::mp4::parse(payload.video.clone().unwrap()).unwrap();
        assert_eq!(mp4.frames.len(), 3);
        assert!(mp4.frames[0].key);
        assert!(mp4.frames[2].time.abs_diff(mp4.timescale as u64) <= 1);
        h.record(now + 10_000, avi::KIND_AUDIO, 0, &[0; 4]).unwrap();
        h.rotate_if_due(now + 20_000);
        assert!(finished.is_empty());
        if i == 7 {
            before = handles();
        }
    }
    let growth = i64::from(handles()) - i64::from(before);
    eprintln!("HEVC NV12 + audio-only intervals: {growth:+} handles over 32 rotations");
    assert!(growth <= 48);
}

#[test]
fn single_frame_can_be_saved_after_eviction_in_each_mode() {
    for mode in [StorageMode::Disk, StorageMode::Ram, StorageMode::Hybrid] {
        let (root, mut h, finished, spills) = fixture(mode);
        let seg = picture(&mut h, &finished, 0);
        assert_eq!(seg.path("buf").exists(), mode == StorageMode::Disk);
        let pin = seg.pin(h.shared.pinned_bytes.clone());
        let extra = seg.pin(h.shared.pinned_bytes.clone());
        assert_eq!(h.shared.pinned_bytes.load(Relaxed), seg.bytes());
        drop(extra);
        h.spec.budget = seg.bytes() - 1;
        h.update(250);
        if mode == StorageMode::Hybrid {
            spills.try_recv().unwrap().spill().unwrap();
            assert!(seg.path("buf").is_file());
        }
        drop(seg);
        h.update(32_000);
        assert!(h.segments.is_empty());
        let out = root.0.join("test.avi");
        let (tx, rx) = bounded(1);
        Clip {
            list: vec![pin],
            from_ms: 0,
            to_ms: 40,
            out: out.clone(),
            what: "Клип".into(),
        }
        .run(&tx);
        match rx.try_recv().unwrap() {
            AppEvent::Saved { path, .. } => assert_eq!(path, out),
            AppEvent::Error(e) => panic!("{e}"),
        }
        assert_eq!(&fs::read(out).unwrap()[..4], b"RIFF");
        assert_eq!(h.shared.pinned_bytes.load(Relaxed), 0);
        assert_eq!(
            fs::read_dir(&root.0).unwrap().count(),
            if mode == StorageMode::Ram { 1 } else { 2 }
        );
    }
}

#[test]
fn failed_spill_shortens_history_without_retry_loop_or_invalidating_pins() {
    let (_root, mut h, finished, spills) = fixture(StorageMode::Hybrid);
    let old = picture(&mut h, &finished, 0);
    let recent = picture(&mut h, &finished, 30);
    h.spec.budget = recent.bytes();
    let pin = old.pin(h.shared.pinned_bytes.clone());
    h.update(1050);
    let job = spills.try_recv().unwrap();
    assert_eq!(job.entry.index, 0);
    fs::create_dir(job.path("buf")).unwrap();
    assert!(job.spill().is_err());
    h.update(1400);
    assert!(spills.is_empty());
    assert_eq!(h.segments.len(), 1);
    assert_eq!(h.segments[0].entry.index, 1);
    assert!(pin.segment.snapshot(Duration::ZERO).unwrap().is_some());
}

#[test]
fn delayed_jpeg_never_enters_a_new_capture_generation() {
    let (_root, mut h, _finished, _spills) = fixture(StorageMode::Ram);
    let (tx, rx) = bounded(4);
    tx.send(WriterMsg::Discontinuity).unwrap();
    tx.send(WriterMsg::Video {
        slot: 1,
        generation: 0,
        data: vec![1],
    })
    .unwrap();
    tx.send(WriterMsg::Stop).unwrap();
    process(&mut h, rx, Instant::now(), &SaveQueue::new());
    assert!(h.cur.is_none());
    assert_eq!(h.epoch, 1);
}

#[test]
fn recovery_includes_the_last_fractional_frame_and_rejects_stale_tails() {
    let (_root, mut h, finished, _spills) = fixture(StorageMode::Ram);
    let frame = picture(&mut h, &finished, 1);
    assert_eq!(frame.entry.end_ms * 30 / 1000, 1);
    h.epoch += 1;
    assert!(h.select(0, 1000).is_err());
}

#[test]
fn unhealthy_tail_cannot_be_published_as_a_success() {
    let (_root, mut h, finished, _spills) = fixture(StorageMode::Ram);
    let first = picture(&mut h, &finished, 0);
    let second = picture(&mut h, &finished, 30);
    second.failed("broken".into());
    assert!(h.select(0, 1000).is_err());
    let good = picture(&mut h, &finished, 60);
    let selected = h.select(0, 2100).unwrap();
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].segment.entry.index, good.entry.index);
    assert!(first.snapshot(Duration::ZERO).is_ok());
}

#[test]
fn full_finalizer_fails_the_request_instead_of_saving_only_old_frames() {
    let (_root, mut h, finished, _spills) = fixture(StorageMode::Ram);
    picture(&mut h, &finished, 0);
    h.record(1000, avi::KIND_VIDEO, 30, &[1, 2]).unwrap();
    h.close();
    h.record(2000, avi::KIND_VIDEO, 60, &[3, 4]).unwrap();
    h.close();
    assert!(h.select(0, 2000).is_err());
}

#[test]
fn media_clock_does_not_move_when_writer_is_delayed() {
    let msg = WriterMsg::Video {
        slot: 30,
        generation: 0,
        data: vec![0],
    };
    assert_eq!(media_ms(&msg, 60), Some(500));
    let sound = WriterMsg::Audio {
        track: 0,
        pos: 24_000,
        data: vec![0; 1920],
    };
    assert_eq!(media_ms(&sound, 60), Some(500));
}

#[test]
fn save_fence_waits_for_delayed_sound_and_earlier_jpegs_only() {
    let (_root, mut h, _finished, _spills) = fixture(StorageMode::Ram);
    h.spec.audio_tracks = 1;
    h.shared.jpeg_inflight.lock().unwrap().extend([28, 33]);
    assert!(!h.caught_up(1000, 980));
    assert!(!h.caught_up(1000, 1010));
    h.shared.jpeg_inflight.lock().unwrap().remove(&28);
    assert!(h.caught_up(1000, 1010));
    assert!(!h.caught_up(1000, 980));
}

#[test]
fn mp4_with_stalled_video_rotates_on_sound_alone() {
    let (_root, mut h, finished, _spills) = fixture(StorageMode::Ram);
    h.spec.format = Format::Mp4;
    h.current(0).unwrap().has_picture = true;
    h.record(10_001, avi::KIND_AUDIO, 480_048, &[0; 4]).unwrap();
    h.rotate_if_due(10_001);
    assert!(h.cur.is_none());
    assert!(finished.try_recv().is_ok());
}

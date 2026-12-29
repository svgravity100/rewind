use super::*;

#[test]
#[ignore = "requires NVIDIA HEVC; synthetic backend recovery and clip boundary"]
fn nvenc_backend_recovery_separates_clip_epochs() {
    mf::com_init();
    let (root, mut h, finished, _spills) = fixture(StorageMode::Ram);
    h.spec.format = Format::Mp4;
    h.spec.codec = Codec::Hevc;
    h.spec.w = 640;
    h.spec.h = 360;
    h.spec.fps = 60;
    h.spec.budget = 32 << 20;
    let data = vec![128; 640 * 360 * 3 / 2];
    for (i, expected_epoch) in [0, 0, 1, 1, 2, 2].into_iter().enumerate() {
        if i == 2 {
            mf::nvenc_force_standard(&mut h.encoder);
        }
        if i == 4 {
            mf::nvenc_expire_cooldown(&mut h.encoder);
        }
        let now = i as u64 * 10_000;
        // Audio can open the segment before its video backend is selected.
        h.record(now, avi::KIND_AUDIO, 0, &[0; 4]).unwrap();
        for offset in 0..3 {
            h.frame(
                now + offset * 1000 / 60,
                i as u64 * 600 + offset,
                None,
                mf::VideoFrame::Nv12(&data),
            )
            .unwrap();
        }
        assert_eq!(h.encoder.using_standard(), (2..4).contains(&i));
        assert_eq!(h.epoch, expected_epoch, "segment {i}");
        h.close();
        let (cur, seg) = finished.try_recv().unwrap();
        assert_eq!(seg.entry.epoch, expected_epoch, "segment {i}");
        cur.finish(&seg).unwrap();
        let payload = seg.snapshot(Duration::ZERO).unwrap().unwrap();
        let parsed = crate::mp4::parse(payload.video.clone().unwrap()).unwrap();
        assert_eq!(parsed.frames.len(), 3);
        assert!(parsed.frames[0].key);
    }

    // Older, incompatible segments remain recoverable, but are not joined.
    assert_eq!(h.segments.len(), 6);
    let list = h.select(0, 60_000).unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].segment.entry.index, 4);
    assert_eq!(list[1].segment.entry.index, 5);
    let out = root.0.join("recovered-backend.mp4");
    let (events, results) = bounded(1);
    Clip {
        list,
        from_ms: 0,
        to_ms: 60_000,
        out: out.clone(),
        what: "Клип".into(),
    }
    .run(&events);
    match results.try_recv().unwrap() {
        AppEvent::Saved { path, .. } => assert_eq!(path, out),
        AppEvent::Error(message) => panic!("{message}"),
    }
    assert_eq!(crate::mp4::read(&out).unwrap().frames.len(), 6);
    let (width, height, pixels) = mf::last_frame_bgra(&out).unwrap();
    assert_eq!(width, 640);
    assert!(height >= 360);
    assert!(pixels.len() >= 640 * 360 * 4);
}

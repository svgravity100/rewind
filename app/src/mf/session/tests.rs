use super::*;

pub(crate) fn force_standard(encoder: &mut SegmentEncoder) {
    encoder.failed("Синтетический сбой NVENC");
    encoder.failed("Синтетический сбой NVENC");
}

pub(crate) fn expire_cooldown(encoder: &mut SegmentEncoder) {
    assert!(matches!(encoder.probe, Probe::Cooldown(_)));
    encoder.probe = Probe::Cooldown(Instant::now());
}

#[test]
fn slow_output_does_not_spend_event_budget() {
    let mut steps = 0;
    pump_events(true, || {
        steps += 1;
        if steps == 1 {
            std::thread::sleep(EVENT_TIMEOUT + Duration::from_millis(100));
            Ok((Some(METransformHaveOutput), 0))
        } else {
            Ok((Some(METransformDrainComplete), 0))
        }
    })
    .unwrap();
    assert_eq!(steps, 2);
}

#[test]
fn missing_events_timeout_with_phase_and_pending() {
    let start = Instant::now();
    let err = String::from(pump_events(false, || Ok((None, 7))).unwrap_err());
    assert!(start.elapsed() >= EVENT_TIMEOUT);
    assert!(err.contains("ожидание входа"), "{err}");
    assert!(err.contains("кадров в очереди: 7"), "{err}");
}

#[test]
fn storage_write_failure_does_not_count_against_either_encoder() {
    use windows::Win32::Foundation::{ERROR_DISK_FULL, STG_E_WRITEFAULT};

    for code in [ERROR_DISK_FULL.to_hresult(), STG_E_WRITEFAULT] {
        let error = VideoError::standard_encoder("Кадр", windows::core::Error::from(code));
        assert!(matches!(error, VideoError::Sink(_)));
        assert!(!error.is_standard_encoder());
    }
    assert!(VideoError::standard_encoder(
        "Кадр",
        windows::core::Error::from(MF_E_HW_MFT_FAILED_START_STREAMING)
    )
    .is_standard_encoder());

    let mut encoder = SegmentEncoder::default();
    encoder.fail_at(Instant::now());
    encoder.note_nvenc_error(&VideoError::Sink("Сбой записи MP4".into()));
    assert!(encoder.should_probe(Instant::now()));
    encoder.fail_at(Instant::now());
    assert!(
        !encoder.should_probe(Instant::now()),
        "the earlier NVENC fault is retained"
    );
}

#[test]
fn two_failures_trigger_cooldown_and_retry_exactly_at_boundary() {
    let mut encoder = SegmentEncoder::default();
    let now = Instant::now();
    let cooldown = Duration::from_secs(60);
    encoder.fail_at(now);
    assert!(encoder.should_probe(now));
    encoder.fail_at(now);
    assert!(!encoder.should_probe(now));
    assert!(!encoder.should_probe(now + cooldown - Duration::from_millis(1)));
    assert!(encoder.should_probe(now + cooldown));

    // A failed cooldown probe starts a fresh interval, not a probe on every open.
    encoder.fail_at(now + cooldown);
    assert!(!encoder.should_probe(now + cooldown));
    assert!(encoder.should_probe(now + cooldown * 2));
}

#[test]
fn unsupported_backend_does_not_probe_again() {
    let mut encoder = SegmentEncoder::default();
    let now = Instant::now();
    assert!(encoder.should_probe(now));
    encoder.unsupported();
    assert!(!encoder.should_probe(now + Duration::from_secs(3600)));
}

#[test]
fn successful_drain_resets_consecutive_failures() {
    let mut encoder = SegmentEncoder::default();
    let now = Instant::now();
    encoder.fail_at(now);
    encoder.drained();
    encoder.fail_at(now);
    assert!(encoder.should_probe(now));
    encoder.fail_at(now);
    assert!(!encoder.should_probe(now));
}

#[test]
fn backend_generation_tracks_successful_opens_only() {
    let mut encoder = SegmentEncoder::default();
    encoder.fail_at(Instant::now());
    // A creation or start error may fall through to a standard writer even
    // before cooldown. Once it opens, it is the actual backend.
    encoder.opened(Backend::Standard);
    assert!(encoder.using_standard());
    assert_eq!(encoder.generation(), 0);
    encoder.fail_at(Instant::now());
    assert!(encoder.using_standard());
    assert_eq!(encoder.generation(), 0);
    encoder.opened(Backend::Standard);
    assert_eq!(encoder.generation(), 0);
    encoder.opened(Backend::Nvenc);
    assert!(!encoder.using_standard());
    assert_eq!(encoder.generation(), 1);
    encoder.opened(Backend::Nvenc);
    assert_eq!(encoder.generation(), 1);
}

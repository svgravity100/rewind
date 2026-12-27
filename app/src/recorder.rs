//! The always-on pipeline: capture → encoder → rolling buffer of short
//! segments on disk or in memory. Saves pin their own snapshot of history.
//!
//! MP4 mode: frames go to the H.264 encoder (one MP4 per segment), sound is
//! kept as raw PCM next to it. AVI mode: frames become JPEGs in a record file.

mod writer;

use crate::capture::{self, Capturer, MonitorInfo};
use crate::clip_save::Permit;
use crate::mf;
use crate::saves::SaveQueue;
use crate::settings::{Codec, Format, StorageMode};
use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Media::MediaFoundation::{IMFDXGIDeviceManager, IMFSample};

const SEGMENT_MS: u64 = 10_000;
const MAX_RAW_QUEUE: usize = 8;

pub enum AppEvent {
    Saved {
        path: PathBuf,
        secs: f64,
        bytes: u64,
        what: String,
        truncated: bool,
    },
    Error(String),
}

pub enum WriterMsg {
    /// JPEG frame (AVI mode).
    Video {
        slot: u64,
        generation: u64,
        data: Vec<u8>,
    },
    /// NV12 frame (MP4 mode).
    Raw {
        slot: u64,
        data: Vec<u8>,
    },
    /// NV12 frame on the video card (MP4, GPU mode).
    Gpu {
        slot: u64,
        sample: mf::Mf<IMFSample>,
    },
    /// PCM block for one sound track (index into the clip's track list).
    Audio {
        track: u8,
        pos: u64,
        data: Vec<u8>,
    },
    Save {
        from_ms: u64,
        to_ms: u64,
        out: PathBuf,
        what: String,
        permit: Permit,
    },
    Device(mf::Mf<IMFDXGIDeviceManager>),
    Discontinuity,
    Stop,
}

#[derive(Default)]
pub struct Shared {
    pub buffer_secs: AtomicU64,
    pub buffered_ms: AtomicU64,
    pub disk_bytes: AtomicU64,
    pub ram_bytes: AtomicU64,
    pub pinned_bytes: Arc<AtomicU64>,
    pub bytes_written: AtomicU64,
    pub dropped_queue: AtomicU64,
    pub dropped_convert: AtomicU64,
    pub dropped_encode: AtomicU64,
    pub capture_losses: AtomicU64,
    pub frames_sent: AtomicU64,
    pub frames_dropped: AtomicU64,
    pub fps_x10: AtomicU64,
    pub level_sys: AtomicU32,
    pub level_chat: AtomicU32,
    pub level_mic: AtomicU32,
    /// The voice chat is inside the game sound (per-app capture unavailable).
    pub chat_in_game: AtomicBool,
    /// Voice-chat apps currently captured on their own track.
    pub chat_found: Mutex<Vec<String>>,
    pub error: Mutex<Option<String>>,
    pub audio_note: Mutex<Option<String>>,
    pub format_note: Mutex<Option<String>>,
    pub saving: Arc<AtomicU32>,
    pub show_cursor: AtomicBool,
    raw_queued: AtomicUsize,
    jpeg_inflight: Mutex<std::collections::BTreeSet<u64>>,
    gpu_failed: AtomicBool,
}

pub struct PipelineConfig {
    pub monitor: MonitorInfo,
    pub fps: u32,
    #[allow(dead_code)] // output size, kept for diagnostics
    pub out_w: u32,
    #[allow(dead_code)]
    pub out_h: u32,
    pub quality: u8,
    pub bitrate: u32,
    pub codec: Codec,
    pub format: Format,
    pub game_audio: bool,
    pub chat_track: bool,
    pub chat_apps: Vec<String>,
    pub mic: bool,
    pub temp_dir: PathBuf,
    pub storage: StorageMode,
    pub ram_mib: u32,
    pub key: String,
}

pub struct Pipeline {
    pub shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    writer_tx: Sender<WriterMsg>,
    saves: SaveQueue,
    threads: Vec<JoinHandle<()>>,
    writer: Option<JoinHandle<()>>,
    t0: Instant,
    pub key: String,
    pub fps: u32,
    #[allow(dead_code)] // output size, kept for diagnostics
    pub out_w: u32,
    #[allow(dead_code)]
    pub out_h: u32,
    pub codec: crate::settings::Codec,
    pub format: Format,
    /// Frames go capture → encoder on the video card (MP4 only).
    pub gpu: bool,
    pub tracks: Vec<crate::audio::Track>,
}

struct Frame {
    slot: u64,
    generation: u64,
    data: Vec<u8>,
}

#[derive(Clone, Copy)]
struct Spec {
    storage: StorageMode,
    budget: u64,
    fps: u32,
    w: u32,
    h: u32,
    audio_tracks: u8,
    /// Number of stored sound tracks when the mix is made at save time.
    n_parts: u8,
    format: Format,
    bitrate: u32,
    codec: Codec,
}

fn probe_gpu(cfg: &PipelineConfig, monitor: &MonitorInfo) -> Result<(), String> {
    if cfg.storage == StorageMode::Disk {
        crate::gpu::probe(
            monitor,
            &cfg.temp_dir,
            cfg.out_w,
            cfg.out_h,
            cfg.fps,
            cfg.bitrate,
            cfg.codec,
        )
    } else {
        crate::gpu::probe_memory(
            monitor,
            cfg.out_w,
            cfg.out_h,
            cfg.fps,
            cfg.bitrate,
            cfg.codec,
        )
    }
}

fn probe_cpu(cfg: &PipelineConfig) -> Result<(), String> {
    let (w, h) = (cfg.out_w, cfg.out_h);
    if cfg.storage == StorageMode::Disk {
        return mf::probe(&cfg.temp_dir, w, h, cfg.fps, cfg.bitrate, cfg.codec);
    }
    let (mut encoder, stream) =
        mf::VideoSegWriter::create_memory(w, h, cfg.fps, cfg.bitrate, cfg.codec, None)?;
    let blank = vec![128; (w * h * 3 / 2) as usize];
    for slot in 0..3 {
        encoder.write(&blank, slot)?;
    }
    encoder.finish()?;
    if stream.bytes()?.is_empty() {
        return Err("Пустой поток MP4 в памяти".into());
    }
    Ok(())
}

impl Pipeline {
    pub fn start(
        mut cfg: PipelineConfig,
        buffer_secs: u64,
        events: Sender<AppEvent>,
        saves: SaveQueue,
    ) -> Result<Pipeline, String> {
        let session = writer::Session::open(cfg.temp_dir.clone(), cfg.storage)?;
        let shared = Arc::new(Shared {
            saving: saves.counter(),
            ..Shared::default()
        });
        shared.buffer_secs.store(buffer_secs, Ordering::Relaxed);
        let mut gpu = false;
        if cfg.format == Format::Mp4 {
            // Probe on a worker thread: the UI thread is a COM STA (set up by the
            // window system), and Media Foundation objects made there misbehave.
            // HEVC first if chosen (falls back to H.264 when the video card can't),
            // then check whether frames can stay on the video card (much less CPU).
            let probe = std::thread::scope(|s| {
                s.spawn(|| {
                    mf::com_init();
                    let mut cpu = probe_cpu(&cfg);
                    if cfg.codec == Codec::Hevc && cpu.is_err() {
                        cfg.codec = Codec::H264;
                        cfg.bitrate = (cfg.bitrate as f64 / 0.6) as u32;
                        cpu = probe_cpu(&cfg);
                        *shared.format_note.lock().unwrap() =
                            Some("HEVC этой видеокартой не поддерживается — пишу в H.264".into());
                    }
                    cpu?;
                    if std::env::var_os("RB_NOGPU").is_some() {
                        return Ok::<bool, String>(false);
                    }
                    Ok(probe_gpu(&cfg, &cfg.monitor).is_ok())
                })
                .join()
                .unwrap_or_else(|_| Err("сбой проверки".into()))
            });
            match probe {
                Ok(g) => gpu = g,
                Err(e) => {
                    cfg.format = Format::Avi;
                    *shared.format_note.lock().unwrap() = Some(format!("MP4 недоступен ({e}) — пишу в AVI"));
                }
            }
        }
        let stop = Arc::new(AtomicBool::new(false));
        let t0 = Instant::now();
        let (writer_tx, writer_rx) = bounded::<WriterMsg>(128);
        let any_audio = cfg.game_audio || cfg.chat_track || cfg.mic;
        let mix_only = cfg.format == Format::Avi;
        let tracks = if !any_audio {
            Vec::new()
        } else if mix_only {
            vec![crate::audio::Track::Mix]
        } else {
            crate::audio::tracks(cfg.game_audio, cfg.chat_track, cfg.mic)
        };
        let mut threads = Vec::new();

        let frame_tx = if cfg.format == Format::Avi {
            let (frame_tx, frame_rx) = bounded::<Frame>(6);
            let encoders = if cfg.fps >= 60 { 4 } else { 3 };
            for _ in 0..encoders {
                let rx = frame_rx.clone();
                let tx = writer_tx.clone();
                let (w, h, q) = (cfg.out_w, cfg.out_h, cfg.quality);
                let sh = shared.clone();
                threads.push(std::thread::spawn(move || {
                    encoder_thread(rx, tx, w, h, q, sh)
                }));
            }
            Some(frame_tx)
        } else {
            None
        };

        if any_audio {
            let acfg = crate::audio::AudioConfig {
                game: cfg.game_audio,
                chat: cfg.chat_track,
                mic: cfg.mic,
                chat_apps: cfg.chat_apps.clone(),
                mix_only,
            };
            let (st, tx, sh) = (stop.clone(), writer_tx.clone(), shared.clone());
            threads.push(std::thread::spawn(move || crate::audio::run(acfg, st, tx, t0, sh)));
        }

        let stored = crate::audio::stored(&tracks);
        let derived_mix = stored.len() < tracks.len();
        let spec = Spec {
            storage: cfg.storage,
            budget: u64::from(cfg.ram_mib) << 20,
            fps: cfg.fps,
            w: cfg.out_w,
            h: cfg.out_h,
            audio_tracks: tracks.len() as u8,
            n_parts: if derived_mix { stored.len() as u8 } else { 0 },
            format: cfg.format,
            bitrate: cfg.bitrate,
            codec: cfg.codec,
        };
        let writer = {
            let sh = shared.clone();
            let ev = events.clone();
            let queue = saves.clone();
            std::thread::spawn(move || writer::run(writer_rx, sh, t0, spec, session, ev, queue))
        };

        let key = cfg.key.clone();
        {
            let sh = shared.clone();
            let st = stop.clone();
            let wtx = writer_tx.clone();
            threads.insert(
                0,
                std::thread::spawn(move || capture_thread(cfg, gpu, sh, st, frame_tx, wtx, t0)),
            );
        }

        Ok(Pipeline {
            saves,
            shared,
            stop,
            writer_tx,
            threads,
            writer: Some(writer),
            t0,
            key,
            fps: spec.fps,
            out_w: spec.w,
            out_h: spec.h,
            codec: spec.codec,
            format: spec.format,
            gpu,
            tracks,
        })
    }

    pub fn now_ms(&self) -> u64 {
        self.t0.elapsed().as_millis() as u64
    }

    pub fn save_last(&self, secs: u64, out: PathBuf, what: String) -> Result<(), String> {
        let to_ms = self.now_ms();
        let from_ms = to_ms.saturating_sub(secs.saturating_mul(1000));
        let permit = self.saves.reserve()?;
        self.writer_tx
            .try_send(WriterMsg::Save {
                from_ms,
                to_ms,
                out,
                what,
                permit,
            })
            .map_err(|_| "Поток записи занят или остановлен".into())
    }

    pub fn stop(mut self) {
        // The mixer deliberately runs 100 ms behind video. Let the last accepted
        // hotkey reach its audio watermark even on an immediate exit.
        if self.shared.saving.load(Ordering::Acquire) > 0 && !self.tracks.is_empty() {
            std::thread::sleep(Duration::from_millis(150));
        }
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        let _ = self.writer_tx.send(WriterMsg::Stop);
        if let Some(w) = self.writer.take() {
            let _ = w.join();
        }
    }
}

#[test]
fn retry_delay_caps_and_does_not_spin() {
    assert_eq!(
        [0, 1, 2, 3, 500].map(retry_delay_ms),
        [500, 1000, 2000, 4000, 4000]
    );
}

fn retry_delay_ms(attempt: u32) -> u64 {
    500 << attempt.min(3)
}

fn capture_thread(
    cfg: PipelineConfig,
    gpu: bool,
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    jpeg_tx: Option<Sender<Frame>>,
    writer_tx: Sender<WriterMsg>,
    t0: Instant,
) {
    crate::util::time_critical();
    mf::com_init();
    let mut attempt = 0u32;
    while !stop.load(Ordering::Relaxed) {
        let before = shared.frames_sent.load(Ordering::Relaxed);
        let monitor = if attempt == 0 {
            Some(cfg.monitor.clone())
        } else {
            capture::same_monitor(&cfg.monitor)
        };
        let result = monitor
            .ok_or_else(|| "Ожидаю исходный монитор".to_owned())
            .and_then(|monitor| {
                let use_gpu = gpu
                    && !shared.gpu_failed.load(Ordering::Acquire)
                    && (attempt == 0 || probe_gpu(&cfg, &monitor).is_ok());
                if gpu && !use_gpu {
                    *shared.format_note.lock().unwrap() =
                        Some("После восстановления конвертация выполняется на CPU".into());
                }
                let cap = Capturer::new(&monitor)?;
                capture_epoch(
                    &cfg,
                    cap,
                    &monitor,
                    use_gpu,
                    &shared,
                    &stop,
                    jpeg_tx.as_ref(),
                    &writer_tx,
                    t0,
                )
            });
        let Err(msg) = result else { break };
        if shared.frames_sent.load(Ordering::Relaxed) != before {
            attempt = 0;
        }
        if attempt == 0 {
            shared.capture_losses.fetch_add(1, Ordering::Relaxed);
            if writer_tx.send(WriterMsg::Discontinuity).is_err() {
                break;
            }
        }
        shared.fps_x10.store(0, Ordering::Relaxed);
        crate::error_log::record("capture", &msg);
        *shared.error.lock().unwrap() = Some(format!("Восстанавливаю захват: {msg}"));
        for _ in 0..retry_delay_ms(attempt) / 100 {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        attempt = attempt.saturating_add(1);
    }
}

#[allow(clippy::too_many_arguments)]
fn capture_epoch(
    cfg: &PipelineConfig,
    mut cap: Capturer,
    monitor: &MonitorInfo,
    gpu: bool,
    shared: &Shared,
    stop: &AtomicBool,
    jpeg_tx: Option<&Sender<Frame>>,
    writer_tx: &Sender<WriterMsg>,
    t0: Instant,
) -> Result<(), String> {
    // GPU mode: pictures stay on the video card and are converted there.
    let mut conv: Option<crate::gpu::Converter> = None;
    let mut white = 1.0f32;
    let manager = if gpu {
        cap.gpu = true;
        // HDR screen (or RB_FORCE_HDR for testing on a normal one): 16-bit capture,
        // tone-mapped to normal colours on the video card.
        let hdr_on = capture::is_hdr(monitor);
        if (hdr_on || std::env::var_os("RB_FORCE_HDR").is_some()) && cap.set_hdr(true).is_ok() {
            white = if hdr_on {
                capture::sdr_white(monitor)
            } else {
                1.0
            };
        }
        // SAFETY: this thread owns the live capturer/device and has initialized COM.
        let m = unsafe { crate::gpu::device_manager(cap.device()) }?;
        writer_tx
            .send(WriterMsg::Device(mf::Mf(m.clone())))
            .map_err(|_| "Писатель остановлен")?;
        Some(m)
    } else {
        None
    };
    let fps = cfg.fps as f64;
    let (w, h) = (cfg.out_w, cfg.out_h);
    let mut scaled = if gpu {
        Vec::new()
    } else {
        vec![0u8; (w * h * 4) as usize]
    };
    let mut have = false;
    let mut dirty = false;
    let mut last_sent = Instant::now() - Duration::from_secs(10);
    let mut fps_window = (Instant::now(), 0u64);
    let mut last_change = Instant::now();
    let mut failures = 0;
    let mut conversion_errors = 0;
    while !stop.load(Ordering::Relaxed) {
        if gpu && shared.gpu_failed.load(Ordering::Acquire) {
            return Err("Не удалось продолжить кодирование на GPU".into());
        }
        // Still screen: instead of asking 60 times a second, wait (up to 100 ms,
        // and not past the once-a-second refresh) for Windows to hand over a
        // new picture. While things move, take the latest one once per frame.
        let idle = last_change.elapsed() > Duration::from_millis(500);
        let wait_ms = if idle {
            let to_refresh = Duration::from_secs(1).saturating_sub(last_sent.elapsed());
            (to_refresh.as_millis() as u32).clamp(1, 100)
        } else {
            0
        };
        let got = cap.grab(wait_ms);
        let slot = (t0.elapsed().as_secs_f64() * fps) as u64;
        if matches!(got, Ok(true)) {
            last_change = Instant::now();
            failures = 0;
        }
        match got {
            Ok(true) if gpu => {
                have = true;
                dirty = true;
                *shared.error.lock().unwrap() = None;
            }
            Ok(true) => {
                capture::scale_bgra_par(&cap.frame, cap.width, cap.height, &mut scaled, w, h);
                if shared.show_cursor.load(Ordering::Relaxed) {
                    capture::draw_pointer(&cap.pointer, cap.width, cap.height, &mut scaled, w, h);
                }
                have = true;
                dirty = true;
                *shared.error.lock().unwrap() = None;
            }
            Ok(false) => {}
            Err(e) => {
                failures += 1;
                if cap.device_lost() || failures >= 3 {
                    return Err(e);
                }
                *shared.error.lock().unwrap() = Some(e);
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
        }
        // Send changed pictures, plus a refresh at least once a second so
        // every part of the buffer has a picture to start from.
        if have && (dirty || last_sent.elapsed() >= Duration::from_secs(1)) {
            let mut queue_full = true;
            let sent = match jpeg_tx {
                Some(tx) => {
                    let frame = Frame {
                        slot,
                        generation: shared.capture_losses.load(Ordering::Relaxed),
                        data: scaled.clone(),
                    };
                    let mut inflight = shared.jpeg_inflight.lock().unwrap();
                    match tx.try_send(frame) {
                        Ok(()) => {
                            inflight.insert(slot);
                            true
                        }
                        Err(TrySendError::Full(_)) => false,
                        Err(TrySendError::Disconnected(_)) => break,
                    }
                }
                None if gpu => {
                    if shared.raw_queued.load(Ordering::Relaxed) >= MAX_RAW_QUEUE {
                        false
                    } else if let Some(latest) = cap.latest().cloned() {
                        if conv
                            .as_ref()
                            .is_none_or(|c| c.in_w != cap.width || c.in_h != cap.height)
                        {
                            let manager = manager.as_ref().ok_or("Нет менеджера видеокарты")?;
                            match crate::gpu::Converter::new_with_manager(
                                cap.device(),
                                cap.width,
                                cap.height,
                                w,
                                h,
                                cfg.fps,
                                manager,
                            ) {
                                Ok(mut c) => {
                                    c.white = white;
                                    conv = Some(c)
                                }
                                Err(e) => {
                                    shared.dropped_convert.fetch_add(1, Ordering::Relaxed);
                                    shared.frames_dropped.fetch_add(1, Ordering::Relaxed);
                                    return Err(e);
                                }
                            }
                        }
                        let c = conv.as_mut().unwrap();
                        let pointer = shared.show_cursor.load(Ordering::Relaxed).then_some(&cap.pointer);
                        let src = c.compose(&latest, pointer);
                        match c.convert(&src) {
                            Ok(sample) => {
                                conversion_errors = 0;
                                shared.raw_queued.fetch_add(1, Ordering::Relaxed);
                                send_frame(writer_tx, shared, WriterMsg::Gpu { slot, sample })?
                            }
                            Err(e) => {
                                shared.dropped_convert.fetch_add(1, Ordering::Relaxed);
                                conversion_errors += 1;
                                if cap.device_lost() || conversion_errors >= 3 {
                                    if conversion_errors >= 3 {
                                        shared.gpu_failed.store(true, Ordering::Release);
                                    }
                                    shared.frames_dropped.fetch_add(1, Ordering::Relaxed);
                                    return Err(e);
                                }
                                queue_full = false;
                                *shared.error.lock().unwrap() = Some(e);
                                false
                            }
                        }
                    } else {
                        false
                    }
                }
                None => {
                    if shared.raw_queued.load(Ordering::Relaxed) >= MAX_RAW_QUEUE {
                        false
                    } else {
                        let mut nv12 = Vec::new();
                        mf::bgra_to_nv12_par(&scaled, w as usize, h as usize, &mut nv12);
                        shared.raw_queued.fetch_add(1, Ordering::Relaxed);
                        send_frame(writer_tx, shared, WriterMsg::Raw { slot, data: nv12 })?
                    }
                }
            };
            if sent {
                dirty = false;
                last_sent = Instant::now();
                shared.frames_sent.fetch_add(1, Ordering::Relaxed);
                fps_window.1 += 1;
            } else {
                shared.frames_dropped.fetch_add(1, Ordering::Relaxed);
                if queue_full {
                    shared.dropped_queue.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        if fps_window.0.elapsed() >= Duration::from_secs(1) {
            let el = fps_window.0.elapsed().as_secs_f64();
            shared.fps_x10.store((fps_window.1 as f64 * 10.0 / el) as u64, Ordering::Relaxed);
            fps_window = (Instant::now(), 0);
        }
        if !idle {
            let next = t0 + Duration::from_secs_f64((slot + 1) as f64 / fps);
            let now = Instant::now();
            if next > now {
                std::thread::sleep(next - now);
            }
        }
    }
    Ok(())
}

fn send_frame(tx: &Sender<WriterMsg>, shared: &Shared, msg: WriterMsg) -> Result<bool, String> {
    if let Err(e) = tx.try_send(msg) {
        shared.raw_queued.fetch_sub(1, Ordering::Relaxed);
        if e.is_disconnected() {
            return Err("Писатель остановлен".into());
        }
        return Ok(false);
    }
    Ok(true)
}

fn encoder_thread(
    rx: Receiver<Frame>,
    tx: Sender<WriterMsg>,
    w: u32,
    h: u32,
    q: u8,
    shared: Arc<Shared>,
) {
    while let Ok(f) = rx.recv() {
        let mut out = Vec::with_capacity((w * h / 4) as usize);
        let enc = jpeg_encoder::Encoder::new(&mut out, q);
        if let Err(e) = enc.encode(&f.data, w as u16, h as u16, jpeg_encoder::ColorType::Bgra) {
            shared.jpeg_inflight.lock().unwrap().remove(&f.slot);
            shared.dropped_encode.fetch_add(1, Ordering::Relaxed);
            shared.frames_dropped.fetch_add(1, Ordering::Relaxed);
            crate::error_log::record("jpeg", &e.to_string());
        } else if tx
            .send(WriterMsg::Video {
                slot: f.slot,
                generation: f.generation,
                data: out,
            })
            .is_err()
        {
            break;
        }
    }
}

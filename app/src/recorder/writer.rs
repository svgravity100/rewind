use super::{AppEvent, Shared, Spec, WriterMsg, SEGMENT_MS};
use crate::recovery::{self, Entry};
use crate::saves::{Clip, SaveQueue};
use crate::settings::{Format, StorageMode};
use crate::storage::{pressure, Payload, Pressure, Records, Segment};
use crate::{avi, error_log, mf};
use crossbeam_channel::{bounded, Receiver, RecvTimeoutError, Sender};
use std::collections::VecDeque;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Win32::Media::MediaFoundation::IMFDXGIDeviceManager;

#[cfg(test)]
mod tests;

pub(super) struct Session {
    dir: PathBuf,
    lock: Option<File>,
}

impl Session {
    pub fn open(dir: PathBuf, mode: StorageMode) -> Result<Self, String> {
        if mode == StorageMode::Ram {
            return Ok(Self { dir, lock: None });
        }
        let parent = dir.parent().ok_or("Нет папки буфера")?;
        fs::create_dir_all(parent).map_err(|e| format!("Папка буфера: {e}"))?;
        let lock = recovery::create_session(&dir)?;
        Ok(Self {
            dir,
            lock: Some(lock),
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.lock.is_none() {
            return;
        }
        drop(self.lock.take());
        let _ = fs::remove_file(self.dir.join(".rewind.lock"));
        let _ = fs::remove_dir(&self.dir);
    }
}

struct Current {
    rec: Records,
    video: Option<mf::VideoSegWriter>,
    memory: Option<mf::MemoryVideo>,
    entry: Entry,
    has_picture: bool,
    bytes: u64,
}

impl Current {
    fn open(dir: &Path, spec: Spec, index: u64, epoch: u64, now: u64) -> Result<Self, String> {
        let rec = Records::open(&dir.join(format!("seg{index:06}.buf")), spec.storage)
            .map_err(|e| format!("Нет записи в буфер: {e}"))?;
        Ok(Self {
            rec,
            video: None,
            memory: None,
            entry: Entry {
                index,
                start_ms: now,
                end_ms: now,
                base_slot: 0,
                fps: spec.fps,
                width: spec.w,
                height: spec.h,
                audio_tracks: spec.audio_tracks,
                format: spec.format,
                codec: spec.codec,
                epoch,
                mix_weights: None,
            },
            has_picture: false,
            bytes: 0,
        })
    }

    fn encoder(
        &mut self,
        dir: &Path,
        spec: Spec,
        slot: u64,
        manager: Option<&IMFDXGIDeviceManager>,
        encoder: &mut mf::SegmentEncoder,
        epoch: &mut u64,
    ) -> Result<&mut mf::VideoSegWriter, mf::VideoError> {
        if self.video.is_none() {
            let Spec {
                w,
                h,
                fps,
                bitrate,
                codec,
                ..
            } = spec;
            let path = dir.join(format!("seg{:06}.mp4", self.entry.index));
            let generation = encoder.generation();
            let (writer, memory) = encoder.open(
                (spec.storage == StorageMode::Disk).then_some(path.as_path()),
                (w, h),
                fps,
                bitrate,
                codec,
                manager,
            )?;
            if encoder.generation() != generation {
                // Backend transitions may change the MP4 stream description.
                // Audio may already have opened this segment: update its
                // metadata before any video or finalized entry is published.
                *epoch += 1;
                self.entry.epoch = *epoch;
            }
            self.memory = memory;
            self.entry.base_slot = slot;
            self.video = Some(writer);
        }
        self.video.as_mut().ok_or_else(|| "Нет кодировщика".into())
    }

    fn estimate(&self, spec: Spec) -> u64 {
        let elapsed = self.entry.end_ms.saturating_sub(self.entry.start_ms);
        let video = if let Some(mem) = &self.memory {
            mem.len()
        } else if self.video.is_some() {
            spec.bitrate as u64 / 8 * elapsed / 1000
        } else {
            0
        };
        self.bytes + video
    }

    fn finish(self, seg: &Segment) -> Result<(), String> {
        let audio = self
            .rec
            .finish()
            .map_err(|e| format!("Запись звука: {e}"))?;
        if let Some(writer) = self.video {
            writer.finish()?;
        }
        if let Some(records) = audio {
            let video = self.memory.map(mf::MemoryVideo::bytes).transpose()?;
            if self.entry.format == Format::Mp4 && video.as_ref().is_none_or(Vec::is_empty) {
                return Err("Пустой видеосегмент".into());
            }
            seg.resident(Payload { records, video });
            Ok(())
        } else {
            seg.disk_ready()
        }
    }
}

fn disk_update_due(now_ms: u64, next_ms: &mut u64) -> bool {
    if now_ms < *next_ms {
        return false;
    }
    *next_ms = now_ms + 250;
    true
}

#[test]
fn disk_update_cadence() {
    let mut next_ms = 0;
    let due = [0, 0, 249, 250, 5000, 5001].map(|now| disk_update_due(now, &mut next_ms));
    assert_eq!(due, [true, false, false, true, true, false]);
}

fn report(events: &Sender<AppEvent>, msg: String) {
    error_log::record("buffer", &msg);
    let _ = events.send(AppEvent::Error(msg));
}

type Finalize = (Current, Arc<Segment>);

struct History {
    spec: Spec,
    session: Session,
    segments: VecDeque<Arc<Segment>>,
    cur: Option<Current>,
    encoder: mf::SegmentEncoder,
    index: u64,
    epoch: u64,
    shared: Arc<Shared>,
    events: Sender<AppEvent>,
    finalize: Sender<Finalize>,
    spill: Sender<Arc<Segment>>,
    next_update: u64,
}

impl History {
    fn current(&mut self, now: u64) -> Result<&mut Current, String> {
        if self.cur.is_none() {
            let cur = Current::open(&self.session.dir, self.spec, self.index, self.epoch, now)?;
            self.index += 1;
            self.cur = Some(cur);
        }
        self.cur.as_mut().ok_or_else(|| "Буфер не открыт".into())
    }

    fn abandon(&mut self) {
        if let Some(cur) = self.cur.take() {
            // An audio-only interval never started a video stream. The
            // encoder is already drained and can be reused as-is.
            if cur.video.is_some() {
                self.encoder.abort();
            }
            let seg = Segment::new(&self.session.dir, cur.entry.clone(), 0, self.spec.storage);
            drop(cur);
            drop(seg);
        }
    }

    fn close(&mut self) {
        if self.cur.as_ref().is_some_and(|c| !c.has_picture) {
            self.abandon();
            return;
        }
        if let Some(writer) = self.cur.as_ref().and_then(|cur| cur.video.as_ref()) {
            if let Err(msg) = self.encoder.drain(writer) {
                report(&self.events, msg);
                self.shared.dropped_encode.fetch_add(1, Relaxed);
                self.abandon();
                self.epoch += 1;
                return;
            }
        }
        let Some(mut cur) = self.cur.take() else {
            return;
        };
        if self.spec.n_parts > 0 {
            // The chat block itself marks whether the game already includes it.
            cur.entry.mix_weights = Some(vec![1.0; self.spec.n_parts as usize]);
        }
        if let Some(prev) = self.segments.back() {
            // Audio arrives behind video. Keep metadata ranges non-overlapping;
            // the individual PCM and frame timestamps remain untouched.
            cur.entry.start_ms = cur.entry.start_ms.max(prev.entry.end_ms);
            cur.entry.end_ms = cur.entry.end_ms.max(cur.entry.start_ms);
        }
        let seg = Arc::new(Segment::new(
            &self.session.dir,
            cur.entry.clone(),
            cur.estimate(self.spec),
            self.spec.storage,
        ));
        if self.finalize.try_send((cur, seg.clone())).is_err() {
            report(
                &self.events,
                "Завершение сегментов не успевает за записью".into(),
            );
            self.shared.dropped_encode.fetch_add(1, Relaxed);
            seg.failed("Не удалось завершить сегмент".into());
        }
        self.segments.push_back(seg);
    }

    fn select(&self, from_ms: u64, to_ms: u64) -> Result<Vec<crate::storage::Pin>, String> {
        let mut list = Vec::new();
        let mut next = None;
        for s in self
            .segments
            .iter()
            .rev()
            .filter(|s| s.entry.start_ms <= to_ms)
        {
            if s.entry.end_ms < from_ms
                || s.entry.epoch != self.epoch
                || s.unavailable()
                || next.is_some_and(|(index, epoch)| {
                    (s.entry.index + 1, s.entry.epoch) != (index, epoch)
                })
            {
                break;
            }
            next = Some((s.entry.index, s.entry.epoch));
            list.push(s.pin(self.shared.pinned_bytes.clone()));
        }
        if list.is_empty() {
            return Err("В буфере нет готовых кадров для этого интервала".into());
        }
        list.reverse();
        Ok(list)
    }

    fn record(&mut self, now: u64, kind: u8, pos: u64, data: &[u8]) -> Result<(), String> {
        let fps = u64::from(self.spec.fps);
        let cur = self.current(now)?;
        avi::write_record(&mut cur.rec, kind, pos, data)
            .map_err(|e| format!("Запись сегмента: {e}"))?;
        cur.entry.start_ms = cur.entry.start_ms.min(now);
        cur.entry.end_ms = cur.entry.end_ms.max(now);
        cur.bytes += (data.len() + avi::REC_HEADER) as u64;
        if kind == avi::KIND_VIDEO {
            cur.entry.end_ms = cur.entry.end_ms.max((pos * 1000).div_ceil(fps));
            if !cur.has_picture {
                cur.entry.base_slot = pos;
            }
            cur.has_picture = true;
        }
        Ok(())
    }

    fn frame(
        &mut self,
        now: u64,
        slot: u64,
        manager: Option<&IMFDXGIDeviceManager>,
        input: mf::VideoFrame<'_>,
    ) -> Result<(), mf::VideoError> {
        if self
            .cur
            .as_ref()
            .is_some_and(|c| now.saturating_sub(c.entry.start_ms) >= SEGMENT_MS)
        {
            self.close();
        }
        let spec = self.spec;
        if self.cur.is_none() {
            self.current(now)?;
        }
        let cur = self.cur.as_mut().ok_or("Буфер не открыт")?;
        let local = if cur.video.is_some() {
            slot.saturating_sub(cur.entry.base_slot)
        } else {
            0
        };
        let writer = cur.encoder(
            &self.session.dir,
            spec,
            slot,
            manager,
            &mut self.encoder,
            &mut self.epoch,
        )?;
        self.encoder.write(writer, input, local)?;
        cur.has_picture = true;
        cur.entry.start_ms = cur.entry.start_ms.min(now);
        cur.entry.end_ms = cur
            .entry
            .end_ms
            .max((slot * 1000).div_ceil(u64::from(spec.fps)));
        Ok(())
    }

    fn caught_up(&self, to_ms: u64, audio_ms: u64) -> bool {
        (self.spec.audio_tracks == 0 || audio_ms >= to_ms)
            && (self.spec.format != Format::Avi
                || self
                    .shared
                    .jpeg_inflight
                    .lock()
                    .unwrap()
                    .first()
                    .is_none_or(|&slot| slot > to_ms * self.spec.fps as u64 / 1000))
    }

    fn rotate_if_due(&mut self, now: u64) {
        if self
            .cur
            .as_ref()
            .is_some_and(|c| now.saturating_sub(c.entry.start_ms) >= SEGMENT_MS)
        {
            self.close();
        }
    }

    fn update(&mut self, now: u64) {
        let window = self.shared.buffer_secs.load(Relaxed) * 1000;
        let keep = now.saturating_sub(window);
        while self.segments.front().is_some_and(|s| s.entry.end_ms < keep) {
            self.segments.pop_front();
        }
        if disk_update_due(now, &mut self.next_update) {
            let mut ram = 0;
            let mut disk = 0;
            let mut pending = 0;
            for s in &self.segments {
                let (memory, bytes, spill, _) = s.usage();
                ram += memory;
                disk += bytes;
                pending += spill;
            }
            while pressure(self.spec.storage, ram, self.spec.budget, pending) != Pressure::Keep {
                let Some(i) = self.segments.iter().position(|s| s.usage().3) else {
                    break;
                };
                let s = &self.segments[i];
                if self.spec.storage == StorageMode::Hybrid && s.begin_spill() {
                    if self.spill.try_send(s.clone()).is_ok() {
                        pending += s.bytes();
                        continue;
                    }
                    s.cancel_spill();
                    report(
                        &self.events,
                        "Диск не успевает: история буфера сокращена".into(),
                    );
                }
                ram = ram.saturating_sub(s.bytes());
                // Never claim continuous history across a hole left by a failed spill.
                for old in self.segments.drain(..=i) {
                    disk = disk.saturating_sub(old.usage().1);
                }
            }
            if let Some(cur) = &self.cur {
                let size = cur.estimate(self.spec);
                if self.spec.storage == StorageMode::Disk {
                    disk += size;
                } else {
                    ram += size;
                }
            }
            self.shared.disk_bytes.store(disk, Relaxed);
            self.shared.ram_bytes.store(ram, Relaxed);
        } else {
            return;
        }
        let active = self.cur.as_ref().filter(|c| c.has_picture);
        let mut expected = active.map(|c| c.entry.index).unwrap_or(self.index);
        let mut oldest = active.map(|c| c.entry.start_ms);
        let mut newest = active.map(|c| c.entry.end_ms);
        for s in self.segments.iter().rev() {
            if s.entry.epoch != self.epoch || s.entry.index + 1 != expected || s.unavailable() {
                break;
            }
            expected = s.entry.index;
            oldest = Some(s.entry.start_ms);
            newest.get_or_insert(s.entry.end_ms);
        }
        let depth = newest
            .zip(oldest)
            .map_or(0, |(end, start)| end.saturating_sub(start));
        self.shared.buffered_ms.store(depth.min(window), Relaxed);
    }
}

pub(super) fn run(
    rx: Receiver<WriterMsg>,
    shared: Arc<Shared>,
    t0: Instant,
    spec: Spec,
    session: Session,
    events: Sender<AppEvent>,
    queue: SaveQueue,
) {
    mf::com_init();
    let (finalize, finished) = bounded::<Finalize>(2);
    let (spill, spills) = bounded::<Arc<Segment>>(1);
    let mut history = History {
        spec,
        session,
        segments: VecDeque::new(),
        cur: None,
        encoder: Default::default(),
        index: 0,
        epoch: 0,
        shared: shared.clone(),
        events: events.clone(),
        finalize,
        spill,
        next_update: 0,
    };
    let (segments, session) = std::thread::scope(|scope| {
        scope.spawn(|| {
            mf::com_init();
            while let Ok((cur, seg)) = finished.recv() {
                match cur.finish(&seg) {
                    Ok(()) if spec.storage == StorageMode::Disk => {
                        shared.bytes_written.fetch_add(seg.bytes(), Relaxed);
                    }
                    Ok(()) => {}
                    Err(msg) => {
                        seg.failed(msg.clone());
                        shared.dropped_encode.fetch_add(1, Relaxed);
                        report(&events, msg);
                    }
                }
            }
        });
        if spec.storage == StorageMode::Hybrid {
            scope.spawn(|| {
                while let Ok(seg) = spills.recv() {
                    if let Err(e) = seg.spill() {
                        report(&events, format!("Ошибка выгрузки на диск: {e}"));
                    } else {
                        shared.bytes_written.fetch_add(seg.bytes(), Relaxed);
                    }
                }
            });
        }
        process(&mut history, rx, t0, &queue);
        history.close();
        // Close both worker channels before scope joins them.
        drop(history.finalize);
        drop(history.spill);
        (history.segments, history.session)
    });
    queue.drain();
    drop(segments);
    drop(session);
}

fn media_ms(msg: &WriterMsg, fps: u32) -> Option<u64> {
    match msg {
        WriterMsg::Raw { slot, .. }
        | WriterMsg::Gpu { slot, .. }
        | WriterMsg::Video { slot, .. } => Some(slot * 1000 / fps as u64),
        WriterMsg::Audio { pos, .. } => Some(pos * 1000 / crate::audio::RATE as u64),
        _ => None,
    }
}

struct Request {
    from_ms: u64,
    to_ms: u64,
    out: PathBuf,
    what: String,
    permit: crate::clip_save::Permit,
}

impl Request {
    fn submit(self, h: &mut History, queue: &SaveQueue) -> Result<(), String> {
        let Self {
            from_ms,
            to_ms,
            out,
            what,
            permit,
        } = self;
        if h.cur.as_ref().is_some_and(|c| c.has_picture) {
            h.close();
        }
        let list = h.select(from_ms, to_ms)?;
        let clip = Clip {
            list,
            from_ms,
            to_ms,
            out,
            what,
        };
        let events = h.events.clone();
        queue.submit(permit, move || clip.run(&events))
    }
}

fn process(h: &mut History, rx: Receiver<WriterMsg>, t0: Instant, queue: &SaveQueue) {
    let mut manager = None;
    let mut retry_at = 0;
    let mut pending = VecDeque::<Request>::new();
    let mut audio_ms = 0;
    let mut capture_generation = 0;
    loop {
        let timeout = if pending.is_empty() { 200 } else { 20 };
        let msg = match rx.recv_timeout(Duration::from_millis(timeout)) {
            Ok(m) => Some(m),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => Some(WriterMsg::Stop),
        };
        let now = t0.elapsed().as_millis() as u64;
        let timestamp = msg.as_ref().and_then(|m| media_ms(m, h.spec.fps));
        let stop = matches!(msg, Some(WriterMsg::Stop));
        let boundary = matches!(msg, Some(WriterMsg::Discontinuity));
        if let Some(WriterMsg::Video { slot, .. }) = &msg {
            h.shared.jpeg_inflight.lock().unwrap().remove(slot);
        }
        if let Some(WriterMsg::Audio { pos, data, track }) = &msg {
            let tracks = if h.spec.n_parts > 0 {
                h.spec.n_parts
            } else {
                h.spec.audio_tracks
            };
            if (track & !avi::KIND_CHAT_IN_GAME) + 1 == tracks {
                audio_ms = (pos + data.len() as u64 / 4) * 1000 / crate::audio::RATE as u64;
            }
        }
        if matches!(msg, Some(WriterMsg::Raw { .. } | WriterMsg::Gpu { .. })) {
            h.shared.raw_queued.fetch_sub(1, Relaxed);
        }
        // A direct transform failure need not imply a failed capture
        // device. Give the standard GPU writer a chance before CPU fallback.
        let gpu_frame = matches!(msg, Some(WriterMsg::Gpu { .. }));
        let media = timestamp.unwrap_or(now);
        let result = match msg {
            Some(WriterMsg::Stop) => Ok(()),
            Some(WriterMsg::Save {
                from_ms,
                to_ms,
                out,
                what,
                permit,
            }) => {
                pending.push_back(Request {
                    from_ms,
                    to_ms,
                    out,
                    what,
                    permit,
                });
                Ok(())
            }
            Some(WriterMsg::Discontinuity) => {
                h.close();
                h.encoder = Default::default();
                h.epoch += 1;
                capture_generation += 1;
                manager = None;
                report(&h.events, "Захват прерван. Ожидаю исходный монитор".into());
                Ok(())
            }
            Some(WriterMsg::Device(m)) => {
                if h.cur.as_ref().is_some_and(|cur| cur.video.is_some()) {
                    h.close();
                }
                h.encoder = Default::default();
                manager = Some(m);
                retry_at = 0;
                Ok(())
            }
            None => Ok(()),
            Some(WriterMsg::Audio { .. }) if now < retry_at => Ok(()),
            Some(_) if now < retry_at => {
                h.shared.dropped_encode.fetch_add(1, Relaxed);
                h.shared.frames_dropped.fetch_add(1, Relaxed);
                Ok(())
            }
            Some(WriterMsg::Video { generation, .. }) if generation != capture_generation => {
                h.shared.frames_dropped.fetch_add(1, Relaxed);
                Ok(())
            }
            Some(WriterMsg::Video { slot, data, .. }) => h
                .record(media, avi::KIND_VIDEO, slot, &data)
                .map_err(Into::into),
            Some(WriterMsg::Audio { track, pos, data }) => h
                .record(media, avi::KIND_AUDIO + track, pos, &data)
                .map_err(Into::into),
            Some(WriterMsg::Raw { slot, data }) => {
                h.frame(media, slot, None, mf::VideoFrame::Nv12(&data))
            }
            Some(WriterMsg::Gpu { slot, sample }) => match &manager {
                Some(m) => h.frame(media, slot, Some(&m.0), mf::VideoFrame::Texture(&sample.0)),
                None => Err("Нет устройства кодировщика".into()),
            },
        };
        if let Err(error) = result {
            if gpu_frame && error.is_standard_encoder() {
                h.shared
                    .gpu_failed
                    .store(true, std::sync::atomic::Ordering::Release);
            }
            let msg = String::from(error);
            h.abandon();
            h.epoch += 1;
            while pending.pop_front().is_some() {
                report(&h.events, format!("Не удалось сохранить: {msg}"));
            }
            h.shared.dropped_encode.fetch_add(1, Relaxed);
            h.shared.frames_dropped.fetch_add(1, Relaxed);
            report(&h.events, msg);
            retry_at = now + 1000;
        }
        // Keep the requested history intact while the mixer and JPEG workers
        // catch up. Bound only this fence, not the subsequent save itself.
        while let Some(req) = pending.front() {
            let ready = h.caught_up(req.to_ms, audio_ms);
            if !ready && !stop && !boundary && now.saturating_sub(req.to_ms) < 750 {
                break;
            }
            let Some(req) = pending.pop_front() else {
                break;
            };
            let result = if !ready || now < retry_at {
                Err("Не дождались кадров или звука для конца клипа".into())
            } else {
                req.submit(h, queue)
            };
            if let Err(msg) = result {
                report(&h.events, format!("Не удалось сохранить: {msg}"));
            }
        }
        if stop {
            return;
        }
        if let Some(ms) = timestamp {
            h.rotate_if_due(ms);
        }
        if pending.is_empty() {
            h.update(now);
        }
    }
}

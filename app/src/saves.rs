//! A single ordered queue shared by live capture and crash recovery.
use crate::clip_save::{self, Permit};
use crate::recorder::{AppEvent, Shared};
use crate::settings::Format;
use crate::storage::Pin;
use crate::{avi, error_log, mf};
use crossbeam_channel::{bounded, Sender};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

type Job = Box<dyn FnOnce() + Send>;

#[derive(Clone)]
pub struct SaveQueue {
    tx: Sender<Job>,
    admissions: Arc<Shared>,
}

impl SaveQueue {
    pub fn new() -> Self {
        let (tx, rx) = bounded::<Job>(3);
        std::thread::spawn(move || {
            while let Ok(job) = rx.recv() {
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).is_err() {
                    error_log::record("save", "Сбой обработчика сохранения");
                }
            }
        });
        Self {
            tx,
            admissions: Arc::default(),
        }
    }

    pub fn counter(&self) -> Arc<AtomicU32> {
        self.admissions.saving.clone()
    }

    pub fn pending(&self) -> u32 {
        self.admissions.saving.load(Ordering::Acquire)
    }

    pub fn reserve(&self) -> Result<Permit, String> {
        clip_save::reserve(&self.admissions)
    }

    pub fn submit(
        &self,
        permit: Permit,
        job: impl FnOnce() + Send + 'static,
    ) -> Result<(), String> {
        self.tx
            .try_send(Box::new(move || {
                let _permit = permit;
                job();
            }))
            .map_err(|_| "Очередь сохранения недоступна".to_owned())
    }

    /// Called only after stopping producers. The barrier runs after all accepted jobs.
    pub fn drain(&self) {
        let (tx, rx) = bounded(1);
        if self
            .tx
            .send(Box::new(move || {
                let _ = tx.send(());
            }))
            .is_ok()
        {
            let _ = rx.recv();
        }
    }
}

pub struct Clip {
    pub list: Vec<Pin>,
    pub from_ms: u64,
    pub to_ms: u64,
    pub out: PathBuf,
    pub what: String,
}

// Private per-save workspace. No segment files are made for RAM until a save is requested.
struct Scratch(PathBuf);

impl Scratch {
    fn new(parent: &Path) -> Result<Self, String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = parent.join(format!(".rewind-{}-{n}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_dir_all(&self.0) {
            error_log::record("cleanup", &e.to_string());
        }
    }
}

impl Clip {
    pub fn run(self, events: &Sender<AppEvent>) {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.save()))
            .unwrap_or_else(|_| Err("Сбой при сборке клипа".into()));
        let event = result.unwrap_or_else(|e| {
            error_log::record("save", &e);
            AppEvent::Error(format!("Не удалось сохранить: {e}"))
        });
        let _ = events.send(event);
    }

    fn save(&self) -> Result<AppEvent, String> {
        let first = &self
            .list
            .first()
            .ok_or("В буфере ещё нет кадров")?
            .segment
            .entry;
        let spec = avi::ClipSpec {
            from_ms: self.from_ms,
            to_ms: self.to_ms,
            fps: first.fps,
            width: first.width,
            height: first.height,
            audio_tracks: first.audio_tracks,
            mix_weights: first.mix_weights.clone(),
        };
        let mut sources = Vec::with_capacity(self.list.len());
        let started = Instant::now();
        let mut needed = 0u64;
        for pin in &self.list {
            let seg = &pin.segment;
            let data = seg.snapshot(Duration::from_secs(15).saturating_sub(started.elapsed()))?;
            needed = needed.saturating_add(seg.bytes());
            if data.is_some() {
                needed = needed.saturating_add(seg.bytes());
            }
            sources.push(data);
        }
        let (path, result) = clip_save::publish(&self.out, needed, |out| {
            let mut work = None;
            let mut refs = Vec::with_capacity(sources.len());
            let mut avi_paths = Vec::new();
            for (pin, data) in self.list.iter().zip(sources) {
                let seg = &pin.segment;
                let (audio, mp4) = if let Some(data) = data {
                    if work.is_none() {
                        work = Some(Scratch::new(out.parent().ok_or("Нет папки клипа")?)?);
                    }
                    let dir = &work.as_ref().ok_or("Нет временной папки")?.0;
                    let audio = dir.join(format!("{}.buf", seg.entry.index));
                    let mp4 = dir.join(format!("{}.mp4", seg.entry.index));
                    data.write(&audio, &mp4)?;
                    (audio, mp4)
                } else {
                    (seg.path("buf"), seg.path("mp4"))
                };
                if !audio.is_file() || (first.format == Format::Mp4 && !mp4.is_file()) {
                    return Err("Не найден файл сегмента".into());
                }
                match first.format {
                    Format::Avi => avi_paths.push(audio),
                    Format::Mp4 => refs.push(mf::SegRef {
                        mp4,
                        audio,
                        base_slot: seg.entry.base_slot,
                    }),
                }
            }
            match first.format {
                Format::Avi => avi::assemble(&avi_paths, &spec, out).map_err(|e| e.to_string()),
                Format::Mp4 => mf::save_mp4(&refs, &spec, out),
            }
        })?;
        Ok(AppEvent::Saved {
            path,
            secs: result.frames as f64 / spec.fps as f64,
            bytes: result.bytes,
            what: self.what.clone(),
            truncated: result.truncated,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutdown_waits_for_admitted_jobs_in_order() {
        let queue = SaveQueue::new();
        let (tx, rx) = crossbeam_channel::unbounded();
        let (release, wait) = crossbeam_channel::bounded(1);
        for n in 0..3 {
            let tx = tx.clone();
            let wait = wait.clone();
            let permit = queue.reserve().unwrap();
            queue
                .submit(permit, move || {
                    if n == 0 {
                        wait.recv().unwrap();
                    }
                    tx.send(n).unwrap();
                })
                .unwrap();
        }
        assert!(queue.reserve().is_err());
        assert!(rx.try_recv().is_err());
        release.send(()).unwrap();
        queue.drain();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [0, 1, 2]);
        assert_eq!(queue.pending(), 0);
    }
}

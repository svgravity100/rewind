//! Segment ownership. A queued save keeps an Arc; spilling never invalidates its view.
use crate::recovery::{self, Entry};
use crate::settings::{Format, StorageMode};
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

pub enum Records {
    File(BufWriter<File>),
    Memory(Vec<u8>),
}

impl Records {
    pub fn open(path: &Path, mode: StorageMode) -> io::Result<Self> {
        if mode == StorageMode::Disk {
            Ok(Self::File(BufWriter::with_capacity(
                1 << 20,
                File::create_new(path)?,
            )))
        } else {
            Ok(Self::Memory(Vec::new()))
        }
    }

    pub fn finish(mut self) -> io::Result<Option<Vec<u8>>> {
        self.flush()?;
        Ok(match self {
            Self::Memory(bytes) => Some(bytes),
            Self::File(_) => None,
        })
    }
}

impl Write for Records {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        match self {
            Self::File(f) => f.write(data),
            Self::Memory(v) => v.write(data),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::File(f) => f.flush(),
            Self::Memory(_) => Ok(()),
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Pressure {
    Keep,
    Evict,
    Spill,
}

pub fn pressure(mode: StorageMode, ram: u64, budget: u64, spilling: u64) -> Pressure {
    if ram.saturating_sub(spilling) <= budget {
        return Pressure::Keep;
    }
    match mode {
        StorageMode::Disk => Pressure::Keep,
        StorageMode::Ram => Pressure::Evict,
        StorageMode::Hybrid => Pressure::Spill,
    }
}

pub struct Payload {
    pub records: Vec<u8>,
    pub video: Option<Vec<u8>>,
}

impl Payload {
    pub fn bytes(&self) -> u64 {
        self.records.len() as u64 + self.video.as_ref().map_or(0, |v| v.len() as u64)
    }
}

enum State {
    Pending,
    Failed(String),
    Resident(Arc<Payload>),
    Spilling(Arc<Payload>),
    SpillFailed(Arc<Payload>),
    Disk,
}

pub struct Segment {
    pub entry: Entry,
    pub dir: PathBuf,
    state: Mutex<State>,
    ready: Condvar,
    size: AtomicU64,
    pins: Mutex<(usize, Option<Arc<AtomicU64>>)>,
    owned: bool,
}

impl Segment {
    pub fn new(dir: &Path, entry: Entry, estimate: u64, mode: StorageMode) -> Self {
        Self {
            entry,
            dir: dir.into(),
            state: Mutex::new(State::Pending),
            ready: Condvar::new(),
            size: AtomicU64::new(estimate),
            pins: Mutex::new((0, None)),
            owned: mode != StorageMode::Ram,
        }
    }

    pub fn recovered(dir: &Path, entry: Entry) -> Result<Self, String> {
        let mut s = Self::new(dir, entry, 0, StorageMode::Disk);
        s.owned = false;
        s.disk_ready()?;
        Ok(s)
    }

    pub fn path(&self, ext: &str) -> PathBuf {
        self.dir.join(format!("seg{:06}.{ext}", self.entry.index))
    }

    pub fn bytes(&self) -> u64 {
        self.size.load(Ordering::Relaxed)
    }

    pub fn failed(&self, msg: String) {
        self.resize(0);
        *self.state.lock().unwrap() = State::Failed(msg);
        self.ready.notify_all();
    }

    pub fn resident(&self, data: Payload) {
        self.resize(data.bytes());
        *self.state.lock().unwrap() = State::Resident(Arc::new(data));
        self.ready.notify_all();
    }

    pub fn disk_ready(&self) -> Result<(), String> {
        let len = |ext| {
            fs::metadata(self.path(ext))
                .map(|m| m.len())
                .map_err(|e| e.to_string())
        };
        let mut bytes = len("buf")?;
        if self.entry.format == Format::Mp4 {
            let video = len("mp4")?;
            if video == 0 {
                return Err("Пустой видеосегмент".into());
            }
            bytes += video;
        }
        if self.owned {
            recovery::publish(&self.dir, &self.entry)?;
        }
        self.resize(bytes);
        *self.state.lock().unwrap() = State::Disk;
        self.ready.notify_all();
        Ok(())
    }

    /// RAM, on disk, being spilled, eligible for a new spill.
    pub fn usage(&self) -> (u64, u64, u64, bool) {
        match &*self.state.lock().unwrap() {
            State::Resident(_) | State::SpillFailed(_) => (self.bytes(), 0, 0, true),
            State::Spilling(_) => (self.bytes(), 0, self.bytes(), false),
            State::Disk => (0, self.bytes(), 0, false),
            _ => (0, 0, 0, false),
        }
    }

    pub fn unavailable(&self) -> bool {
        matches!(*self.state.lock().unwrap(), State::Failed(_))
    }

    fn resize(&self, bytes: u64) {
        let pins = self.pins.lock().unwrap();
        let old = self.size.swap(bytes, Ordering::Relaxed);
        if let Some(counter) = &pins.1 {
            if old < bytes {
                counter.fetch_add(bytes - old, Ordering::Relaxed);
            } else {
                counter.fetch_sub(old - bytes, Ordering::Relaxed);
            }
        }
    }

    pub fn begin_spill(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if let State::Resident(data) = &*state {
            *state = State::Spilling(data.clone());
            return true;
        }
        false
    }

    pub fn cancel_spill(&self) {
        let mut state = self.state.lock().unwrap();
        if let State::Spilling(data) = &*state {
            *state = State::SpillFailed(data.clone());
        }
    }

    pub fn spill(&self) -> Result<(), String> {
        let data = self
            .snapshot(Duration::ZERO)?
            .ok_or("Сегмент уже на диске")?;
        let result = data
            .write(&self.path("buf"), &self.path("mp4"))
            .and_then(|_| self.disk_ready());
        if result.is_err() {
            self.cancel_spill();
        }
        result
    }

    pub fn snapshot(&self, timeout: Duration) -> Result<Option<Arc<Payload>>, String> {
        let state = self.state.lock().unwrap();
        let (state, _) = self
            .ready
            .wait_timeout_while(state, timeout, |s| matches!(s, State::Pending))
            .unwrap();
        match &*state {
            State::Pending => Err("Не дождались завершения сегмента".into()),
            State::Failed(e) => Err(e.clone()),
            State::Disk => Ok(None),
            State::Resident(data) | State::Spilling(data) | State::SpillFailed(data) => {
                Ok(Some(data.clone()))
            }
        }
    }

    pub fn pin(self: &Arc<Self>, counter: Arc<AtomicU64>) -> Pin {
        let mut pins = self.pins.lock().unwrap();
        if pins.0 == 0 {
            counter.fetch_add(self.bytes(), Ordering::Relaxed);
            pins.1 = Some(counter);
        }
        pins.0 += 1;
        Pin {
            segment: self.clone(),
        }
    }
}

impl Payload {
    pub fn write(&self, records: &Path, video: &Path) -> Result<(), String> {
        let write = |path: &Path, bytes: &[u8]| {
            fs::write(path, bytes).map_err(|e| format!("Запись сегмента: {e}"))
        };
        write(records, &self.records)?;
        if let Some(data) = &self.video {
            write(video, data)?;
        }
        Ok(())
    }
}

impl Drop for Segment {
    fn drop(&mut self) {
        if self.owned {
            recovery::forget(&self.dir, self.entry.index);
            let _ = fs::remove_file(self.path("buf"));
            if self.entry.format == Format::Mp4 {
                let _ = fs::remove_file(self.path("mp4"));
            }
        }
    }
}

pub struct Pin {
    pub segment: Arc<Segment>,
}

impl Drop for Pin {
    fn drop(&mut self) {
        let mut pins = self.segment.pins.lock().unwrap();
        pins.0 -= 1;
        if pins.0 == 0 {
            if let Some(counter) = pins.1.take() {
                counter.fetch_sub(self.segment.bytes(), Ordering::Relaxed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_pressure_selects_oldest_without_recounting_pending_spill() {
        assert_eq!(pressure(StorageMode::Disk, 500, 100, 0), Pressure::Keep);
        assert_eq!(pressure(StorageMode::Ram, 101, 100, 0), Pressure::Evict);
        assert_eq!(pressure(StorageMode::Hybrid, 101, 100, 0), Pressure::Spill);
        assert_eq!(pressure(StorageMode::Hybrid, 120, 100, 20), Pressure::Keep);
        assert_eq!(pressure(StorageMode::Hybrid, 120, 100, 19), Pressure::Spill);
    }

    #[test]
    fn ram_recording_writes_no_files() {
        let absent = std::env::temp_dir()
            .join(format!("rewind-missing-{}", std::process::id()))
            .join("test.buf");
        let mut writer = Records::open(&absent, StorageMode::Ram).unwrap();
        writer.write_all(b"block").unwrap();
        assert_eq!(writer.finish().unwrap().unwrap(), b"block");
        assert!(!absent.exists());
    }
}

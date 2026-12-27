//! Best-effort, local diagnostics. Callers must pass diagnostic reasons only,
//! not raw requests, credentials, or captured data.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
};

const LOG_NAME: &str = "errors.log";
const OLD_NAME: &str = "errors.log.1";
const LOG_LIMIT: u64 = 1024 * 1024;
const REPEAT_WINDOW: Duration = Duration::from_secs(60);
const MAX_RECENT: usize = 64;

static LOG: LazyLock<Mutex<Logger>> = LazyLock::new(|| Mutex::new(Logger::new(LOG_LIMIT)));

pub fn record(category: &str, msg: &str) {
    if let Some(dir) = crate::util::settings_path().parent() {
        record_at(dir, category, msg);
    }
}

pub(crate) fn record_at(dir: &Path, category: &str, msg: &str) {
    if let Ok(mut logger) = LOG.lock() {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let _ = logger.append(dir, Instant::now(), timestamp, category, msg);
    }
}

struct Logger {
    limit: u64,
    recent: VecDeque<(String, String, Instant)>,
}

impl Logger {
    fn new(limit: u64) -> Self {
        Self {
            limit,
            recent: VecDeque::new(),
        }
    }

    fn append(
        &mut self,
        dir: &Path,
        now: Instant,
        timestamp: u64,
        category: &str,
        msg: &str,
    ) -> io::Result<()> {
        let category = clean(category, 48);
        let msg = clean(msg, 1024);
        self.recent
            .retain(|(_, _, last)| now.saturating_duration_since(*last) < REPEAT_WINDOW);
        if self
            .recent
            .iter()
            .any(|(c, m, _)| c == &category && m == &msg)
        {
            return Ok(());
        }
        let prefix = format!("{timestamp} [{category}] ");
        let remaining = (self.limit as usize).saturating_sub(prefix.len() + 1);
        let line = format!("{prefix}{}\n", clean(&msg, remaining));
        if line.len() as u64 > self.limit {
            return Ok(());
        }
        // Bound both diagnostic work and repeat state even if the disk is unavailable.
        if self.recent.len() == MAX_RECENT {
            self.recent.pop_front();
        }
        self.recent.push_back((category, msg, now));
        fs::create_dir_all(dir)?;
        let path = dir.join(LOG_NAME);
        let mut file = open_log(&path)?;
        let size = file.metadata()?.len();
        if size.saturating_add(line.len() as u64) > self.limit {
            drop(file);
            if size > self.limit {
                fs::remove_file(&path)?;
            } else {
                fs::rename(&path, dir.join(OLD_NAME))?;
            }
            file = open_log(&path)?;
        }
        if file.metadata()?.len().saturating_add(line.len() as u64) <= self.limit {
            file.write_all(line.as_bytes())?;
        }
        Ok(())
    }
}

fn open_log(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .share_mode(FILE_SHARE_READ.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(io::Error::other("not a regular diagnostic file"));
    }
    Ok(file)
}

fn clean(s: &str, max_bytes: usize) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        let ch = if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
            ' '
        } else {
            ch
        };
        if out.len() + ch.len_utf8() > max_bytes {
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_and_suppresses_nonconsecutive_duplicates() {
        let dir = std::env::temp_dir().join(format!(
            "rewind-log-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let result = || {
            let mut logger = Logger::new(192);
            let now = Instant::now();
            logger.append(&dir, now, 0, "cat", "first").unwrap();
            logger.append(&dir, now, 0, "cat", "second\nline").unwrap();
            logger.append(&dir, now, 0, "cat", "first").unwrap();
            let read = std::fs::read_to_string(dir.join(LOG_NAME)).unwrap();
            assert_eq!(read.lines().count(), 2);
            assert!(read.contains("second line"));
            logger
                .append(&dir, now + REPEAT_WINDOW, 60, "cat", "first")
                .unwrap();
            assert_eq!(
                std::fs::read_to_string(dir.join(LOG_NAME))
                    .unwrap()
                    .lines()
                    .count(),
                3
            );
            for i in 0..20 {
                logger
                    .append(
                        &dir,
                        now + REPEAT_WINDOW,
                        60,
                        "cat",
                        &format!("{i}: {}", "я".repeat(100)),
                    )
                    .unwrap();
            }
            assert!(std::fs::metadata(dir.join(LOG_NAME)).unwrap().len() <= 192);
            assert!(std::fs::metadata(dir.join(OLD_NAME)).unwrap().len() <= 192);
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        };
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(self.0.join(LOG_NAME));
                let _ = std::fs::remove_file(self.0.join(OLD_NAME));
                let _ = std::fs::remove_dir(&self.0);
            }
        }
        let _cleanup = Cleanup(dir.clone());
        result();
    }
}

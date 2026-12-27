//! Admission and atomic publication for clip saves.

use crate::recorder::Shared;
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use windows::core::{HRESULT, HSTRING};
use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS};
use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVE_FILE_FLAGS};

const MAX_SAVES: u32 = 3;

/// Owns one slot in the total of one active save and two waiting saves.
#[must_use]
pub struct Permit {
    shared: Arc<Shared>,
}

pub fn reserve(shared: &Arc<Shared>) -> Result<Permit, String> {
    let mut count = shared.saving.load(Ordering::Relaxed);
    loop {
        if count >= MAX_SAVES {
            return Err("Очередь сохранения заполнена (3 заявки)".into());
        }
        match shared.saving.compare_exchange_weak(
            count,
            count + 1,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => {
                return Ok(Permit {
                    shared: Arc::clone(shared),
                })
            }
            Err(actual) => count = actual,
        }
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.shared.saving.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Write to an exclusively reserved sibling path and publish without replacing
/// an existing file. `write` must finalize its container, propagate write/flush
/// errors and close its handles before returning successfully.
pub fn publish<T>(
    out: &Path,
    required_bytes: u64,
    write: impl FnOnce(&Path) -> Result<T, String>,
) -> Result<(PathBuf, T), String> {
    let name = out
        .file_name()
        .filter(|name| !name.as_encoded_bytes().contains(&0))
        .ok_or("Недопустимое имя файла клипа")?;
    let dir = out
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir).map_err(|e| format!("Создание папки клипов: {e}"))?;
    let free =
        crate::util::free_space(dir).ok_or("Не удалось проверить свободное место для клипа")?;
    if free < required_bytes {
        return Err(format!(
            "Недостаточно места для клипа: нужно {required_bytes} байт, доступно {free}"
        ));
    }

    // Canonicalize only the directory, giving the Win32 rename absolute paths
    // that also work beyond MAX_PATH. The writer gets the original path form.
    let move_dir = fs::canonicalize(dir).map_err(|e| format!("Папка клипов: {e}"))?;
    let mut temporary = Temporary::create(dir, name, out.extension())
        .map_err(|e| format!("Создание временного файла клипа: {e}"))?;
    let result = (|| {
        let value = write(&temporary.path)?;
        // sync_all maps to FlushFileBuffers on Windows. Close this handle
        // before renaming, just as the caller must close the muxer first.
        {
            let file = OpenOptions::new()
                .write(true)
                .open(&temporary.path)
                .map_err(|e| format!("Открытие готового временного файла клипа: {e}"))?;
            file.sync_all()
                .map_err(|e| format!("Сброс данных файла клипа на диск: {e}"))?;
        }
        let from = move_dir.join(temporary.path.file_name().unwrap());
        let actual = move_into_place(&from, &move_dir, out, name)?;
        Ok((actual, value))
    })();

    match result {
        Ok(result) => {
            temporary.armed = false;
            Ok(result)
        }
        Err(reason) => match temporary.remove() {
            Ok(()) => Err(reason),
            Err(cleanup) => Err(format!("{reason}; удаление временного файла: {cleanup}")),
        },
    }
}

fn move_into_place(from: &Path, dir: &Path, out: &Path, name: &OsStr) -> Result<PathBuf, String> {
    let from = HSTRING::from(from.as_os_str());
    for suffix in 1..=u64::MAX {
        let target = if suffix == 1 {
            out.to_owned()
        } else {
            let mut candidate = out.file_stem().unwrap_or(name).to_os_string();
            candidate.push(format!(" ({suffix})"));
            if let Some(ext) = out.extension() {
                candidate.push(".");
                candidate.push(ext);
            }
            out.with_file_name(candidate)
        };
        let to = dir.join(target.file_name().unwrap());
        let to_wide = HSTRING::from(to.as_os_str());
        // Neither REPLACE_EXISTING nor COPY_ALLOWED is set: this is a single
        // filesystem rename, not a TOCTOU existence check or copy/delete.
        match unsafe { MoveFileExW(&from, &to_wide, MOVE_FILE_FLAGS(0)) } {
            Ok(()) => return Ok(target),
            Err(e)
                if e.code() == HRESULT::from_win32(ERROR_ALREADY_EXISTS.0)
                    || e.code() == HRESULT::from_win32(ERROR_FILE_EXISTS.0)
                    || (e.code() == HRESULT::from_win32(ERROR_ACCESS_DENIED.0)
                        && fs::symlink_metadata(&to).is_ok()) => {}
            Err(e) => return Err(format!("Публикация клипа {}: {e}", target.display())),
        }
    }
    Err("Не удалось подобрать свободное имя клипа".into())
}

struct Temporary {
    path: PathBuf,
    armed: bool,
}

impl Temporary {
    fn create(dir: &Path, out_name: &OsStr, extension: Option<&OsStr>) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
            let mut name = OsString::from(format!(
                ".rewind-save-{}-{sequence}.part",
                std::process::id()
            ));
            if let Some(ext) = extension {
                name.push(".");
                name.push(ext);
            }
            if name.eq_ignore_ascii_case(out_name) {
                continue;
            }
            let path = dir.join(name);
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => {
                    drop(file);
                    return Ok(Self { path, armed: true });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
    }

    fn remove(&mut self) -> io::Result<()> {
        if self.armed {
            match fs::remove_file(&self.path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            self.armed = false;
        }
        Ok(())
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            loop {
                let path = std::env::temp_dir().join(format!(
                    "rewind-clip-save-test-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => panic!("test directory: {e}"),
                }
            }
        }

        fn file_count(&self) -> usize {
            fs::read_dir(&self.0).unwrap().count()
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn fourth_request_rejected_and_drop_releases_slot() {
        let shared = Arc::new(Shared::default());
        let first = reserve(&shared).unwrap();
        let second = reserve(&shared).unwrap();
        let third = reserve(&shared).unwrap();
        let fourth = reserve(&shared);
        assert!(fourth.is_err());
        assert_eq!(shared.saving.load(Ordering::Relaxed), 3);
        drop(first);
        let replacement = reserve(&shared).unwrap();
        assert_eq!(shared.saving.load(Ordering::Relaxed), 3);
        drop((second, third, replacement));
        assert_eq!(shared.saving.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn collisions_leave_existing_files_intact() {
        let dir = TestDir::new();
        let out = dir.0.join("клип.mp4");
        let second = dir.0.join("клип (2).mp4");
        let original = b"previous";
        fs::write(&out, original).unwrap();
        let (actual, value) = publish(&out, 3, |temporary| {
            assert_ne!(temporary, out);
            assert_eq!(temporary.parent(), out.parent());
            assert_eq!(temporary.extension(), out.extension());
            // Make another name unavailable after the save has already started.
            fs::write(&second, b"concurrent").unwrap();
            fs::write(temporary, b"new").unwrap();
            Ok(42)
        })
        .unwrap();
        assert_eq!(actual, dir.0.join("клип (3).mp4"));
        assert_eq!(value, 42);
        assert_eq!(fs::read(out).unwrap(), original);
        assert_eq!(fs::read(second).unwrap(), b"concurrent");
        assert_eq!(fs::read(actual).unwrap(), b"new");
        assert_eq!(dir.file_count(), 3);
    }

    #[test]
    fn writer_error_removes_partial_and_preserves_existing_clip() {
        let dir = TestDir::new();
        let out = dir.0.join("clip.avi");
        fs::write(&out, b"previous").unwrap();
        let result = publish::<()>(&out, 7, |temporary| {
            assert_eq!(temporary.extension(), out.extension());
            fs::write(temporary, b"partial").unwrap();
            Err("write failure".into())
        });
        assert_eq!(result.unwrap_err(), "write failure");
        assert_eq!(fs::read(out).unwrap(), b"previous");
        assert_eq!(dir.file_count(), 1);
    }

    #[test]
    fn move_error_removes_unpublished_file() {
        let dir = TestDir::new();
        let out = dir.0.join(format!("{}.avi", "x".repeat(300)));
        let mut wrote = false;
        let result = publish(&out, 7, |temporary| {
            fs::write(temporary, b"written").unwrap();
            wrote = true;
            Ok(())
        });
        assert!(wrote, "the failure must occur after writing");
        assert!(result.unwrap_err().starts_with("Публикация клипа"));
        assert_eq!(dir.file_count(), 0);
    }

    #[test]
    fn insufficient_space_skips_writer() {
        let dir = TestDir::new();
        let out = dir.0.join("clip.mp4");
        let result = publish::<()>(&out, u64::MAX, |_| panic!("writer must not run"));
        assert!(result.is_err());
        assert_eq!(dir.file_count(), 0);
    }
}

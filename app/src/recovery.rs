//! Commit records for closed disk segments. A media file by itself is never recoverable.

use crate::settings::{Codec, Format};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    ffi::OsStr,
    fs::{self, File, Metadata, OpenOptions, TryLockError},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime},
};

#[cfg(windows)]
use std::os::windows::{
    ffi::OsStrExt,
    fs::{MetadataExt, OpenOptionsExt},
    io::AsRawHandle,
};
#[cfg(windows)]
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::{GENERIC_READ, HANDLE},
        Storage::FileSystem::{
            FileDispositionInfo, GetFileInformationByHandle, MoveFileExW,
            SetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, DELETE,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS,
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
            MOVEFILE_WRITE_THROUGH,
        },
    },
};

const LOCK_NAME: &str = ".rewind.lock";
const LOCK_MAGIC: &[u8] = b"rewind-recovery\n";
const VERSION: u32 = 1;
const MAX_METADATA: u64 = 4096;
const MAX_GAP_MS: u64 = 2000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub index: u64,
    pub start_ms: u64,
    pub end_ms: u64,
    pub base_slot: u64,
    pub fps: u32,
    pub width: u32,
    pub height: u32,
    pub audio_tracks: u8,
    pub mix_weights: Option<Vec<f32>>,
    pub format: Format,
    pub codec: Codec,
    pub epoch: u64,
}

#[derive(Clone, Debug)]
pub struct Recovery {
    pub id: String,
    pub label: String,
    pub dir: PathBuf,
    pub entries: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
struct Commit {
    version: u32,
    entry: Entry,
    buf_len: u64,
    mp4_len: Option<u64>,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn session_name(name: &OsStr) -> Option<(&str, u32)> {
    let name = name.to_str()?;
    let (pid, nonce) = name.strip_prefix("rw-")?.split_once('-')?;
    let (pid_value, nonce_value): (u32, u64) = (pid.parse().ok()?, nonce.parse().ok()?);
    (name == format!("rw-{pid_value}-{nonce_value}")).then_some((name, pid_value))
}

fn segment_name(index: u64, ext: &str) -> String {
    format!("seg{index:06}.{ext}")
}

fn metadata_index(name: &OsStr) -> Option<u64> {
    let name = name.to_str()?;
    let index = name
        .strip_prefix("seg")?
        .strip_suffix(".json")?
        .parse()
        .ok()?;
    (name == segment_name(index, "json")).then_some(index)
}

fn absolute(path: &Path) -> io::Result<PathBuf> {
    for part in path.components() {
        match part {
            Component::ParentDir => return Err(invalid("Недопустимый путь буфера")),
            #[cfg(windows)]
            Component::Normal(name) => {
                let name = name.to_string_lossy();
                if name.ends_with(['.', ' ']) || name.contains(':') {
                    return Err(invalid("Недопустимый путь буфера"));
                }
            }
            #[cfg(windows)]
            Component::Prefix(prefix)
                if matches!(
                    prefix.kind(),
                    std::path::Prefix::DeviceNS(_) | std::path::Prefix::Verbatim(_)
                ) =>
            {
                return Err(invalid("Недопустимый путь буфера"));
            }
            _ => {}
        }
    }
    std::path::absolute(path)
}

fn is_link(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

// Check every ancestor before resolving its children. On Windows, keep handles open
// without FILE_SHARE_DELETE so checked directories cannot be moved/replaced mid-operation.
fn pin_dirs(dir: &Path, create: bool) -> io::Result<Vec<File>> {
    let mut pins = Vec::new();
    let chain: Vec<_> = dir.ancestors().collect();
    for &path in chain.iter().rev().filter(|p| p.has_root()) {
        if create {
            match fs::symlink_metadata(path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => match fs::create_dir(path) {
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    result => result?,
                },
                Err(e) => return Err(e),
                Ok(_) => {}
            }
        }
        #[cfg(windows)]
        let file = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES.0)
            .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(path)?;
        #[cfg(not(windows))]
        let file = {
            if is_link(&fs::symlink_metadata(path)?) {
                return Err(invalid("Ссылка в пути буфера"));
            }
            File::open(path)?
        };
        let meta = file.metadata()?;
        if !meta.is_dir() || is_link(&meta) {
            return Err(invalid("Недопустимый каталог буфера"));
        }
        pins.push(file);
    }
    Ok(pins)
}

fn single_link(file: &File, meta: &Metadata) -> io::Result<bool> {
    #[cfg(windows)]
    {
        let _ = meta;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the File owns a valid handle and info is writable.
        unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
            .map_err(io::Error::other)?;
        Ok(info.nNumberOfLinks == 1)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = file;
        Ok(meta.nlink() == 1)
    }
}

#[derive(Clone, Copy)]
enum Access {
    Read,
    Lock,
    Delete,
}

fn regular(path: &Path, access: Access) -> io::Result<(File, Metadata)> {
    let mut options = OpenOptions::new();
    options.read(true);
    if matches!(access, Access::Lock) {
        options.write(true);
    }
    #[cfg(windows)]
    {
        options
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .share_mode(match access {
                Access::Lock => FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0,
                _ => FILE_SHARE_READ.0,
            });
        if matches!(access, Access::Delete) {
            options.access_mode(GENERIC_READ.0 | DELETE.0);
        }
    }
    let original = fs::symlink_metadata(path)?;
    if !original.is_file() || is_link(&original) {
        return Err(invalid("Недопустимый файл буфера"));
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || is_link(&meta) || !single_link(&file, &meta)? {
        return Err(invalid("Недопустимый файл буфера"));
    }
    Ok((file, meta))
}

/// Caller supplies a unique `rw-{current pid}-{nonce}` path and keeps the returned
/// file open until its writer/finalizers and segment cleanup have finished.
pub fn create_session(dir: &Path) -> Result<File, String> {
    (|| -> io::Result<File> {
        let dir = absolute(dir)?;
        if !dir
            .file_name()
            .and_then(session_name)
            .is_some_and(|(_, pid)| pid == std::process::id())
        {
            return Err(invalid("Недопустимое имя сессии"));
        }
        let _parent = pin_dirs(
            dir.parent().ok_or_else(|| invalid("Нет каталога буфера"))?,
            true,
        )?;
        fs::create_dir(&dir)?;
        let _session = pin_dirs(&dir, false)?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(windows)]
        options.share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0);
        let mut file = options.open(dir.join(LOCK_NAME))?;
        file.try_lock().map_err(io::Error::from)?;
        file.write_all(LOCK_MAGIC)?;
        file.sync_all()?;
        Ok(file)
    })()
    .map_err(|e| format!("Создание сессии восстановления: {e}"))
}

fn active(dir: &Path) -> io::Result<File> {
    if !dir
        .file_name()
        .and_then(session_name)
        .is_some_and(|(_, pid)| pid == std::process::id())
    {
        return Err(invalid("Сессия не принадлежит текущему процессу"));
    }
    let (file, meta) = regular(&dir.join(LOCK_NAME), Access::Lock)?;
    match file.try_lock() {
        Err(TryLockError::WouldBlock) if meta.len() == LOCK_MAGIC.len() as u64 => Ok(file),
        _ => Err(invalid("Сессия записи не заблокирована")),
    }
}

fn inactive(dir: &Path) -> io::Result<File> {
    if !dir
        .file_name()
        .and_then(session_name)
        .is_some_and(|(_, pid)| pid != std::process::id())
    {
        return Err(invalid("Недопустимая или текущая сессия записи"));
    }
    let (mut file, meta) = regular(&dir.join(LOCK_NAME), Access::Lock)?;
    file.try_lock().map_err(io::Error::from)?;
    if meta.len() != LOCK_MAGIC.len() as u64 {
        return Err(invalid("Неизвестная сессия записи"));
    }
    let mut magic = [0; LOCK_MAGIC.len()];
    file.read_exact(&mut magic)?;
    if magic != LOCK_MAGIC {
        return Err(invalid("Неизвестная сессия записи"));
    }
    Ok(file)
}

fn validate(entry: &Entry) -> io::Result<()> {
    if entry.start_ms > entry.end_ms
        || entry.end_ms > i64::MAX as u64 / 10_000
        || entry.base_slot > i64::MAX as u64 / 10_000_000
        || !(1..=240).contains(&entry.fps)
        || entry.width == 0
        || entry.height == 0
        || entry.width > u16::MAX as u32
        || entry.height > u16::MAX as u32
        || entry
            .width
            .checked_mul(entry.height)
            .and_then(|pixels| pixels.checked_mul(3))
            .is_none()
        || entry.audio_tracks > 4
        || entry.mix_weights.as_ref().is_some_and(|weights| {
            weights.is_empty()
                || weights.len() >= entry.audio_tracks as usize
                || weights.iter().any(|w| !(0.0..=1.0).contains(w))
        })
    {
        return Err(invalid("Некорректное описание сегмента"));
    }
    Ok(())
}

struct CheckedFile {
    #[cfg(unix)]
    path: PathBuf,
    handle: File,
    len: u64,
}

impl CheckedFile {
    fn open(path: PathBuf, access: Access) -> io::Result<Self> {
        let (handle, meta) = regular(&path, access)?;
        Ok(Self {
            #[cfg(unix)]
            path,
            handle,
            len: meta.len(),
        })
    }

    fn remove(self) -> io::Result<()> {
        #[cfg(windows)]
        {
            // SAFETY: this handle was opened with DELETE access, and info lives through the call.
            // Delete by the checked handle, not by resolving the pathname a second time.
            let info = FILE_DISPOSITION_INFO {
                DeleteFile: true.into(),
            };
            unsafe {
                SetFileInformationByHandle(
                    HANDLE(self.handle.as_raw_handle()),
                    FileDispositionInfo,
                    (&info as *const FILE_DISPOSITION_INFO).cast(),
                    std::mem::size_of_val(&info) as u32,
                )
            }
            .map_err(io::Error::other)
        }
        #[cfg(unix)]
        {
            fs::remove_file(self.path)
        }
    }
}

fn media(
    dir: &Path,
    entry: &Entry,
    access: Access,
) -> io::Result<(CheckedFile, Option<CheckedFile>)> {
    let buf = CheckedFile::open(dir.join(segment_name(entry.index, "buf")), access)?;
    let mp4 = if entry.format == Format::Mp4 {
        Some(CheckedFile::open(
            dir.join(segment_name(entry.index, "mp4")),
            access,
        )?)
    } else {
        None
    };
    if (buf.len == 0 && (entry.format == Format::Avi || entry.audio_tracks != 0))
        || mp4.as_ref().is_some_and(|file| file.len == 0)
    {
        return Err(invalid("Пустой файл сегмента"));
    }
    Ok((buf, mp4))
}

#[cfg(windows)]
fn install_commit(from: &Path, to: &Path) -> io::Result<()> {
    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>()
    };
    // Pinning the session prevents a directory replacement. The flags intentionally
    // do not include REPLACE_EXISTING or COPY_ALLOWED.
    let from = wide(from);
    let to = wide(to);
    // SAFETY: both UTF-16 paths are NUL-terminated and live through the call.
    unsafe {
        MoveFileExW(
            PCWSTR(from.as_ptr()),
            PCWSTR(to.as_ptr()),
            MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(io::Error::other)
}

#[cfg(unix)]
fn install_commit(from: &Path, to: &Path) -> io::Result<()> {
    fs::hard_link(from, to)?;
    fs::remove_file(from)
}

/// Publish only after the recorder has finished and flushed both media outputs.
/// The commit records their lengths to reject missing or changed-length files.
pub fn publish(dir: &Path, entry: &Entry) -> Result<(), String> {
    (|| -> io::Result<()> {
        validate(entry)?;
        let dir = absolute(dir)?;
        let _pins = pin_dirs(&dir, false)?;
        let _marker = active(&dir)?;
        let (buf, mp4) = media(&dir, entry, Access::Read)?;
        let commit = Commit {
            version: VERSION,
            entry: entry.clone(),
            buf_len: buf.len,
            mp4_len: mp4.as_ref().map(|file| file.len),
        };
        let temp = dir.join(segment_name(entry.index, "json.tmp"));
        let final_path = dir.join(segment_name(entry.index, "json"));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        let flushed = serde_json::to_writer(&mut file, &commit)
            .map_err(io::Error::other)
            .and_then(|_| file.sync_all());
        drop(file);
        let result = flushed.and_then(|_| install_commit(&temp, &final_path));
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    })()
    .map_err(|e| format!("Метаданные сегмента {}: {e}", entry.index))
}

fn read_commit(sidecar: &mut CheckedFile, index: u64) -> io::Result<Commit> {
    if sidecar.len > MAX_METADATA {
        return Err(invalid("Слишком большой файл метаданных"));
    }
    let mut bytes = Vec::new();
    (&mut sidecar.handle)
        .take(MAX_METADATA + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 != sidecar.len {
        return Err(invalid("Размер метаданных изменился"));
    }
    let commit: Commit = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if commit.version != VERSION || commit.entry.index != index {
        return Err(invalid("Неизвестные метаданные сегмента"));
    }
    validate(&commit.entry)?;
    Ok(commit)
}

/// Forget a recorder-owned commit without touching media files.
pub fn forget(dir: &Path, index: u64) {
    let _ = (|| -> io::Result<()> {
        let dir = absolute(dir)?;
        let _pins = pin_dirs(&dir, false)?;
        let _marker = active(&dir)?;
        let mut sidecar = CheckedFile::open(dir.join(segment_name(index, "json")), Access::Delete)?;
        read_commit(&mut sidecar, index)?;
        sidecar.remove()
    })();
}

fn checked_segment(
    dir: &Path,
    index: u64,
    access: Access,
) -> io::Result<(Entry, CheckedFile, CheckedFile, Option<CheckedFile>)> {
    let mut sidecar = CheckedFile::open(dir.join(segment_name(index, "json")), access)?;
    let commit = read_commit(&mut sidecar, index)?;
    let (buf, mp4) = media(dir, &commit.entry, access)?;
    if commit.buf_len != buf.len || commit.mp4_len != mp4.as_ref().map(|file| file.len) {
        return Err(invalid("Размер файла сегмента изменился"));
    }
    Ok((commit.entry, sidecar, buf, mp4))
}

fn adjacent(prev: &Entry, next: &Entry) -> bool {
    prev.index.checked_add(1) == Some(next.index)
        && (prev.end_ms..=prev.end_ms.saturating_add(MAX_GAP_MS)).contains(&next.start_ms)
        && prev.format == next.format
        && prev.codec == next.codec
        && prev.epoch == next.epoch
        && prev.fps == next.fps
        && prev.width == next.width
        && prev.height == next.height
        && prev.audio_tracks == next.audio_tracks
        && prev.mix_weights == next.mix_weights
        && (prev.format != Format::Mp4 || prev.base_slot < next.base_slot)
}

// Canonicalize only after the root's ancestors have been checked and pinned.
// Encode the native path losslessly, including non-Unicode names and delimiters.
fn root_key(root: &Path) -> io::Result<String> {
    let canonical = fs::canonicalize(root)?;
    #[cfg(windows)]
    let bytes = canonical
        .as_os_str()
        .encode_wide()
        .flat_map(u16::to_le_bytes);
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        canonical.as_os_str().as_bytes().iter().copied()
    };
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut key = String::new();
    for byte in bytes {
        key.push(HEX[(byte >> 4) as usize] as char);
        key.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(key)
}

fn range_id(root: &str, session: &str, first: u64, last: u64) -> String {
    format!("{root}:{session}:{first}-{last}")
}

fn ranges(root: &str, dir: &Path) -> io::Result<Vec<(SystemTime, Recovery)>> {
    let _pins = pin_dirs(dir, false)?;
    let _lock = inactive(dir)?;
    let (session, _) = dir
        .file_name()
        .and_then(session_name)
        .expect("checked by inactive");
    let mut ready = Vec::new();
    for item in fs::read_dir(dir)?.flatten() {
        if let Some(index) = metadata_index(&item.file_name()) {
            if let Ok((entry, sidecar, _, _)) = checked_segment(dir, index, Access::Read) {
                let written = sidecar
                    .handle
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                ready.push((entry, written));
            }
        }
    }
    // Estimate a wall-clock end from the session's most recent timeline point.
    // This lets ranges from different sessions be interleaved by age without
    // letting asynchronous finalizer completion reorder one session's timeline.
    let (latest_end, latest_written) = ready
        .iter()
        .map(|(entry, time)| (entry.end_ms, *time))
        .max()
        .unwrap_or((0, SystemTime::UNIX_EPOCH));
    ready.sort_unstable_by_key(|(entry, _)| entry.index);
    let mut groups: Vec<Vec<Entry>> = Vec::new();
    for (entry, _) in ready {
        if let Some(group) = groups
            .last_mut()
            .filter(|g| g.last().is_some_and(|p| adjacent(p, &entry)))
        {
            group.push(entry);
        } else {
            groups.push(vec![entry]);
        }
    }
    Ok(groups
        .into_iter()
        .map(|entries| {
            let first = &entries[0];
            let last = &entries[entries.len() - 1];
            let label = format!(
                "Восстановление {session}: {:.1}–{:.1} с",
                first.start_ms as f64 / 1000.0,
                last.end_ms as f64 / 1000.0,
            );
            let ended = latest_written
                .checked_sub(Duration::from_millis(latest_end - last.end_ms))
                .unwrap_or(SystemTime::UNIX_EPOCH);
            (
                ended,
                Recovery {
                    id: range_id(root, session, first.index, last.index),
                    label,
                    dir: dir.to_owned(),
                    entries,
                },
            )
        })
        .collect())
}

/// Discover all configured roots once and sort their ranges together, newest first.
pub fn discover_roots(roots: &[PathBuf]) -> Vec<Recovery> {
    let mut seen = HashSet::new();
    let mut recovered = Vec::new();
    for requested in roots {
        let Ok(root) = absolute(requested) else {
            continue;
        };
        let Ok(_pins) = pin_dirs(&root, false) else {
            continue;
        };
        let Ok(key) = root_key(&root) else { continue };
        if !seen.insert(key.clone()) {
            continue;
        }
        let Ok(dirs) = fs::read_dir(&root) else {
            continue;
        };
        recovered.extend(
            dirs.flatten()
                .filter(|item| {
                    session_name(&item.file_name())
                        .is_some_and(|(_, pid)| pid != std::process::id())
                })
                .filter_map(|item| ranges(&key, &item.path()).ok())
                .flatten(),
        );
    }
    recovered.sort_unstable_by(|(time_a, a), (time_b, b)| {
        time_b
            .cmp(time_a)
            .then_with(|| {
                b.entries
                    .last()
                    .map(|e| e.end_ms)
                    .cmp(&a.entries.last().map(|e| e.end_ms))
            })
            .then_with(|| {
                b.entries
                    .last()
                    .map(|e| e.index)
                    .cmp(&a.entries.last().map(|e| e.index))
            })
            .then_with(|| a.id.cmp(&b.id))
    });
    recovered
        .into_iter()
        .map(|(_, recovery)| recovery)
        .collect()
}

#[cfg(test)]
fn discover(root: &Path) -> Vec<Recovery> {
    discover_roots(&[root.to_path_buf()])
}

/// Holds the checked files, the session lock, and the directory handles until dropped.
pub struct RangeGuard {
    segments: Vec<(CheckedFile, CheckedFile, Option<CheckedFile>)>,
    _lock: File,
    _pins: Vec<File>,
}

fn check_range(r: &Recovery, access: Access) -> io::Result<RangeGuard> {
    let dir = absolute(&r.dir)?;
    let pins = pin_dirs(&dir, false)?;
    let lock = inactive(&dir)?;
    let (session, _) = dir
        .file_name()
        .and_then(session_name)
        .expect("checked by inactive");
    let (Some(first), Some(last)) = (r.entries.first(), r.entries.last()) else {
        return Err(invalid("Пустой диапазон восстановления"));
    };
    let root = root_key(dir.parent().ok_or_else(|| invalid("Нет каталога буфера"))?)?;
    if r.id != range_id(&root, session, first.index, last.index)
        || !r
            .entries
            .windows(2)
            .all(|pair| adjacent(&pair[0], &pair[1]))
    {
        return Err(invalid("Некорректный диапазон восстановления"));
    }

    let mut segments = Vec::new();
    for expected in &r.entries {
        let (entry, sidecar, buf, mp4) = checked_segment(&dir, expected.index, access)?;
        if entry != *expected {
            return Err(invalid("Диапазон восстановления изменился"));
        }
        segments.push((sidecar, buf, mp4));
    }
    Ok(RangeGuard {
        segments,
        _lock: lock,
        _pins: pins,
    })
}

/// Revalidate a discovered range before saving. On Windows the guard permits
/// other readers but denies writes, renames, and deletion of the checked files.
pub fn pin_range(r: &Recovery) -> Result<RangeGuard, String> {
    check_range(r, Access::Read).map_err(|e| format!("Открытие фрагмента восстановления: {e}"))
}

/// Remove just the selected range's checked commit and media files. The session
/// marker, incomplete tail, and any unrelated files are deliberately left in place.
pub fn discard(r: &Recovery) -> Result<(), String> {
    (|| -> io::Result<()> {
        // Validate *all* selected records and pin their exact files before any deletion.
        let mut guard = check_range(r, Access::Delete)?;
        for (sidecar, buf, mp4) in guard.segments.drain(..) {
            if let Some(mp4) = mp4 {
                mp4.remove()?;
            }
            buf.remove()?;
            sidecar.remove()?;
        }
        Ok(())
    })()
    .map_err(|e| format!("Удаление фрагмента восстановления: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        sync::atomic::{AtomicU64, Ordering},
    };

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "rewind-recovery-test-{}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }

        fn live(&self) -> (PathBuf, std::fs::File) {
            let path = self.0.join(format!("rw-{}-1", std::process::id()));
            let lock = create_session(&path).unwrap();
            (path, lock)
        }

        fn old(&self, path: &Path) -> PathBuf {
            let other = self.0.join(format!("rw-{}-1", std::process::id() ^ 1));
            fs::rename(path, &other).unwrap();
            other
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn entry(index: u64) -> Entry {
        Entry {
            index,
            start_ms: index * 1000,
            end_ms: (index + 1) * 1000,
            base_slot: index * 60,
            fps: 60,
            width: 1920,
            height: 1080,
            audio_tracks: 1,
            mix_weights: None,
            format: Format::Mp4,
            codec: Codec::H264,
            epoch: 0,
        }
    }

    fn put(dir: &Path, e: &Entry) {
        fs::write(dir.join(format!("seg{:06}.buf", e.index)), b"audio").unwrap();
        fs::write(dir.join(format!("seg{:06}.mp4", e.index)), b"video").unwrap();
        publish(dir, e).unwrap();
    }

    #[test]
    fn returns_separate_ranges_newest_first_and_skips_foreign_folders() {
        let f = Fixture::new();
        let (live, lock) = f.live();
        put(&live, &entry(0));
        let mut near = entry(1);
        near.start_ms += 1000;
        near.end_ms += 1000;
        put(&live, &near);
        put(&live, &entry(3));
        let mut next = entry(4);
        next.epoch += 1;
        put(&live, &next);
        let mut later = entry(5);
        later.epoch += 1;
        later.start_ms += 2500;
        later.end_ms += 2500;
        put(&live, &later);
        drop(lock);
        let old = f.old(&live);
        let foreign = f.0.join("rw-01-1");
        fs::create_dir(&foreign).unwrap();
        for item in fs::read_dir(old).unwrap() {
            let item = item.unwrap();
            fs::copy(item.path(), foreign.join(item.file_name())).unwrap();
        }
        let ranges = discover(&f.0);
        assert!(ranges[0].label.starts_with("Восстановление "));
        assert_eq!(
            ranges
                .iter()
                .map(|r| r.entries.iter().map(|e| e.index).collect::<Vec<_>>())
                .collect::<Vec<_>>(),
            vec![vec![5], vec![4], vec![3], vec![0, 1]],
        );
    }

    #[test]
    fn incomplete_invalid_and_forgotten_segments_are_not_recoverable() {
        let f = Fixture::new();
        let (live, lock) = f.live();
        put(&live, &entry(0));
        put(&live, &entry(1));
        put(&live, &entry(2));
        fs::remove_file(live.join("seg000001.buf")).unwrap();
        forget(&live, 2);
        assert!(live.join("seg000002.buf").is_file());
        assert!(live.join("seg000002.mp4").is_file());
        fs::write(live.join("seg000003.buf"), b"uncommitted").unwrap();
        assert!(publish(&live, &entry(3)).is_err());
        let mut invalid = entry(4);
        invalid.end_ms = invalid.start_ms - 1;
        fs::write(live.join("seg000004.buf"), b"audio").unwrap();
        fs::write(live.join("seg000004.mp4"), b"video").unwrap();
        assert!(publish(&live, &invalid).is_err());
        put(&live, &entry(5));
        fs::write(live.join("seg000005.mp4"), b"truncated").unwrap();
        drop(lock);
        f.old(&live);
        let result = discover(&f.0);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].entries[0].index, 0);
    }

    #[test]
    fn protects_live_and_current_sessions_and_discards_only_selected_files() {
        let f = Fixture::new();
        let (live, lock) = f.live();
        put(&live, &entry(0));
        put(&live, &entry(2));
        fs::write(live.join("unrelated"), b"keep").unwrap();
        assert!(create_session(&live).is_err());
        assert!(discover(&f.0).is_empty());
        drop(lock);
        assert!(discover(&f.0).is_empty());
        let old = f.old(&live);
        let ranges = discover(&f.0);
        assert_eq!(ranges.len(), 2);
        let held = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(old.join(LOCK_NAME))
            .unwrap();
        held.try_lock().unwrap();
        assert!(discover(&f.0).is_empty());
        assert!(discard(&ranges[0]).is_err());
        drop(held);
        discard(&ranges[0]).unwrap();
        assert_eq!(discover(&f.0)[0].entries[0].index, 0);
        assert!(!old.join("seg000002.buf").exists());
        assert!(!old.join("seg000002.mp4").exists());
        assert_eq!(fs::read(old.join("unrelated")).unwrap(), b"keep");
    }

    #[test]
    fn pins_checked_media_for_reading_and_releases_on_drop() {
        fn assert_send<T: Send>() {}
        assert_send::<RangeGuard>();

        let f = Fixture::new();
        let (live, lock) = f.live();
        let lone_frame = Entry {
            end_ms: 0,
            ..entry(0)
        };
        put(&live, &lone_frame);
        drop(lock);
        let old = f.old(&live);
        let range = discover(&f.0).remove(0);
        assert_eq!(range.entries, vec![lone_frame]);
        let media = old.join("seg000000.mp4");
        fs::write(&media, b"x").unwrap();
        assert!(pin_range(&range).is_err());
        fs::write(&media, b"video").unwrap();

        let guard = pin_range(&range).unwrap();
        assert_eq!(fs::read(&media).unwrap(), b"video");
        assert!(pin_range(&range).is_err());
        assert!(discard(&range).is_err());
        #[cfg(windows)]
        {
            assert!(fs::write(&media, b"truncated").is_err());
            assert!(fs::rename(&media, old.join("renamed.mp4")).is_err());
            assert!(fs::rename(&old, f.0.join("renamed-session")).is_err());
        }
        drop(guard);
        assert!(pin_range(&range).is_ok());
        fs::write(&media, b"x").unwrap();
        assert!(pin_range(&range).is_err());
    }

    #[test]
    fn interleaves_roots_and_keeps_copied_sessions_distinct() {
        let a = Fixture::new();
        let b = Fixture::new();
        let (live, lock) = a.live();
        put(&live, &entry(0));
        put(&live, &entry(2));
        drop(lock);
        let old_a = a.old(&live);
        let old_b = b.0.join(old_a.file_name().unwrap());
        fs::create_dir(&old_b).unwrap();
        for item in fs::read_dir(&old_a).unwrap() {
            let item = item.unwrap();
            fs::copy(item.path(), old_b.join(item.file_name())).unwrap();
        }
        for (dir, secs) in [(&old_a, 100), (&old_b, 101)] {
            OpenOptions::new()
                .write(true)
                .open(dir.join("seg000002.json"))
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
                .unwrap();
        }

        let roots = vec![a.0.clone(), b.0.clone(), a.0.join(".")];
        #[cfg(windows)]
        let roots = {
            let mut roots = roots;
            let upper =
                a.0.file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_ascii_uppercase();
            roots.push(a.0.with_file_name(upper));
            roots
        };
        let result = discover_roots(&roots);
        let order: Vec<_> = result
            .iter()
            .map(|r| (&r.dir, r.entries[0].index))
            .collect();
        assert_eq!(
            order,
            vec![(&old_b, 2), (&old_a, 2), (&old_b, 0), (&old_a, 0)]
        );
        let ids: std::collections::HashSet<_> = result.iter().map(|r| &r.id).collect();
        assert_eq!(ids.len(), 4);
        assert_eq!(
            result.iter().map(|r| r.id.clone()).collect::<Vec<_>>(),
            discover_roots(&[b.0.clone(), a.0.clone()])
                .into_iter()
                .map(|r| r.id)
                .collect::<Vec<_>>(),
        );

        let mut wrong_root = result[0].clone();
        wrong_root.dir = old_a.clone();
        assert!(pin_range(&wrong_root).is_err());
        assert!(discard(&wrong_root).is_err());
        assert!(pin_range(&result[0]).is_ok());
        discard(&result[0]).unwrap();
        assert!(old_a.join("seg000002.mp4").exists());
        assert!(!old_b.join("seg000002.mp4").exists());
    }

    #[test]
    fn rejects_path_traversal_and_external_file_links() {
        let f = Fixture::new();
        let (live, lock) = f.live();
        put(&live, &entry(0));
        let outside = f.0.join("outside.buf");
        fs::write(&outside, b"audio").unwrap();
        fs::hard_link(&outside, live.join("seg000001.buf")).unwrap();
        fs::write(live.join("seg000001.mp4"), b"video").unwrap();
        assert!(publish(&live, &entry(1)).is_err());
        drop(lock);
        let old = f.old(&live);
        let mut result = discover(&f.0).remove(0);
        result.dir = old.join("..").join(old.file_name().unwrap());
        assert!(discard(&result).is_err());
        result.dir = old.clone();
        fs::remove_file(old.join("seg000000.buf")).unwrap();
        fs::hard_link(&outside, old.join("seg000000.buf")).unwrap();
        assert!(discover(&f.0).is_empty());
        assert!(discard(&result).is_err());
        assert_eq!(fs::read(outside).unwrap(), b"audio");
    }

    #[test]
    fn publishes_without_replacing_and_handles_avi_and_silent_mp4() {
        let f = Fixture::new();
        let (live, lock) = f.live();
        let mut avi = entry(0);
        avi.format = Format::Avi;
        fs::write(live.join("seg000000.buf"), b"avi records").unwrap();
        publish(&live, &avi).unwrap();
        let mut duplicate = avi.clone();
        duplicate.end_ms -= 1;
        assert!(publish(&live, &duplicate).is_err());
        assert!(!live.join("seg000000.json.tmp").exists());
        let mut silent = entry(1);
        silent.audio_tracks = 0;
        fs::write(live.join("seg000001.buf"), b"").unwrap();
        fs::write(live.join("seg000001.mp4"), b"video").unwrap();
        publish(&live, &silent).unwrap();
        fs::write(live.join("seg000002.json.tmp"), b"incomplete metadata").unwrap();
        // For AVI this sibling is not part of the commit.
        fs::write(live.join("seg000000.mp4"), b"not ours").unwrap();
        drop(lock);
        let old = f.old(&live);
        let recovered = discover(&f.0);
        assert_eq!(recovered[0].entries, vec![silent]);
        assert_eq!(recovered[1].entries, vec![avi]);
        discard(&recovered[1]).unwrap();
        assert!(old.join("seg000000.mp4").exists());
        assert!(old.join("seg000002.json.tmp").exists());
    }
}

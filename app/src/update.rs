//! Updates from GitHub Releases.
//!
//! Checks `releases/latest` of the repository now and then. When a newer
//! version is out, the UI offers it; installing downloads the right package:
//!  - installed copy: the setup .exe, run silently after this program exits
//!    (the installer starts the new version when it is done);
//!  - portable copy: the zip; the new Rewind.exe replaces the old one only
//!    after the recording shutdown has drained and the old process has exited.

use crate::controller::QUIT;
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows::core::{w, HSTRING, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, WAIT_OBJECT_0,
};
use windows::Win32::Storage::FileSystem::{
    MoveFileExW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
};
use windows::Win32::System::Threading::{
    CreateMutexW, OpenProcess, QueryFullProcessImageNameW, WaitForSingleObject, INFINITE,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};

pub const REPO: &str = "svgravity100/rewind";
const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_NEW_CONSOLE: u32 = 0x10;
const MAX_PACKAGE: u64 = 256 * 1024 * 1024;
const HELPER_ARG: &str = "--rewind-update-helper";
const STAGE_DIR: &str = ".rewind-update";
const HELPER_EXE: &str = "helper.exe";
const BACKUP_EXE: &str = "previous.exe";
const APP_EXE: &str = "Rewind.exe";
type Sha256Digest = [u8; 32];

#[derive(Clone, Debug)]
struct Asset {
    url: String,
    digest: Option<String>,
}

impl Asset {
    fn expected_digest(&self) -> Result<Sha256Digest, String> {
        parse_digest(self.digest.as_deref())
    }
}

#[derive(Clone, Debug)]
pub struct Release {
    pub version: String,
    setup: Option<Asset>,
    portable: Option<Asset>,
}

impl Release {
    fn asset(&self, portable: bool) -> Result<&Asset, String> {
        if portable {
            self.portable
                .as_ref()
                .ok_or_else(|| "в релизе нет переносного архива".into())
        } else {
            self.setup
                .as_ref()
                .ok_or_else(|| "в релизе нет установщика".into())
        }
    }
}

#[derive(Clone, Debug)]
pub enum State {
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    /// Downloading: percent done.
    Downloading(u8),
    /// Downloaded; the program is closing to finish the update.
    Installing,
    Failed(String),
}

pub static STATE: Mutex<State> = Mutex::new(State::Idle);

fn set(s: State) {
    *STATE.lock().unwrap() = s;
}

pub fn state() -> State {
    STATE.lock().unwrap().clone()
}

/// This program's version (RB_FAKE_VERSION pretends to be older, for testing).
pub fn current() -> String {
    std::env::var("RB_FAKE_VERSION").unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_string())
}

fn parts(v: &str) -> Vec<u64> {
    v.trim_start_matches('v').split(['.', '-', '+']).map_while(|p| p.parse().ok()).collect()
}

/// Is `a` a newer version than `b`? ("0.10.0" > "0.9.3")
pub fn newer(a: &str, b: &str) -> bool {
    let (a, b) = (parts(a), parts(b));
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i).copied().unwrap_or(0), b.get(i).copied().unwrap_or(0));
        if x != y {
            return x > y;
        }
    }
    false
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(60))
        .build()
}

/// Ask GitHub for the latest release. Ok(None) when there is none yet.
fn latest() -> Result<Option<Release>, String> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let resp = match agent()
        .get(&url)
        .set("User-Agent", "Rewind-updater")
        .set("Accept", "application/vnd.github+json")
        .call()
    {
        Ok(r) => r,
        Err(ureq::Error::Status(404, _)) => return Ok(None),
        Err(ureq::Error::Status(403 | 429, _)) => return Err("GitHub временно ограничил проверки".into()),
        Err(ureq::Error::Status(code, _)) => return Err(format!("GitHub ответил ошибкой {code}")),
        Err(ureq::Error::Transport(t)) => {
            return Err(match t.kind() {
                ureq::ErrorKind::Dns | ureq::ErrorKind::ConnectionFailed => "нет интернета".into(),
                ureq::ErrorKind::Io => "связь оборвалась".into(),
                _ => "нет связи с GitHub".into(),
            })
        }
    };
    if resp.status() != 200 {
        return Err("неожиданный ответ GitHub".into());
    }
    // Bound release metadata, and don't propagate arbitrary response bodies to the log.
    let v = serde_json::from_reader(resp.into_reader().take(2 * 1024 * 1024))
        .map_err(|_| "ответ GitHub не прочитан")?;
    release_from_json(&v).map(Some)
}

fn release_from_json(v: &serde_json::Value) -> Result<Release, String> {
    let tag = v["tag_name"].as_str().ok_or("в релизе нет версии")?;
    let mut r = Release {
        version: tag.trim_start_matches('v').to_string(),
        setup: None,
        portable: None,
    };
    for a in v["assets"].as_array().into_iter().flatten() {
        let (Some(name), Some(url)) = (a["name"].as_str(), a["browser_download_url"].as_str())
        else {
            continue;
        };
        let slot = if name.ends_with("-setup.exe") {
            &mut r.setup
        } else if name.ends_with("-portable.zip") {
            &mut r.portable
        } else {
            continue;
        };
        if slot.is_some() {
            return Err("в релизе несколько пакетов одного типа".into());
        }
        *slot = Some(Asset {
            url: url.to_string(),
            digest: a["digest"].as_str().map(str::to_string),
        });
    }
    Ok(r)
}

fn parse_digest(value: Option<&str>) -> Result<Sha256Digest, String> {
    let value = value.ok_or("у пакета релиза нет SHA-256")?;
    let error = "неверный формат SHA-256 пакета";
    let hex = value.strip_prefix("sha256:").ok_or(error)?;
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(error.into());
    }
    let mut bytes = [0; 32];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).map_err(|_| error)?;
    }
    Ok(bytes)
}

fn hash(mut source: impl Read) -> Result<Sha256Digest, String> {
    let mut sha = Sha256::new();
    let mut buf = [0; 64 * 1024];
    let mut size = 0;
    loop {
        let n = source
            .read(&mut buf)
            .map_err(|e| format!("не прочитать пакет ({e})"))?;
        if n == 0 {
            return Ok(sha.finalize().into());
        }
        size += n as u64;
        if size > MAX_PACKAGE {
            return Err("пакет слишком велик".into());
        }
        sha.update(&buf[..n]);
    }
}

fn verify(source: impl Read, expected: &Sha256Digest) -> Result<(), String> {
    if hash(source)? != *expected {
        return Err("SHA-256 пакета не совпадает с GitHub Releases".into());
    }
    Ok(())
}

fn fail(e: String) {
    crate::error_log::record("update", &e);
    set(State::Failed(e));
}

/// Testing: what the check sees, as text.
pub fn report() -> String {
    match latest() {
        Ok(Some(r)) => format!(
            "current {}, latest {} (setup: {}, portable: {}), update: {}",
            current(),
            r.version,
            r.setup.is_some(),
            r.portable.is_some(),
            newer(&r.version, &current())
        ),
        Ok(None) => format!("current {}, no releases yet", current()),
        Err(e) => {
            crate::error_log::record("update", &e);
            format!("check failed: {e}")
        }
    }
}

/// Check once, now (on a background thread). `announce`: show the corner
/// notice when an update is found.
pub fn check_now(announce: bool) {
    {
        let mut state = STATE.lock().unwrap();
        if matches!(
            *state,
            State::Checking | State::Downloading(_) | State::Installing
        ) {
            return;
        }
        *state = State::Checking;
    }
    std::thread::spawn(move || match latest() {
        Ok(Some(r)) if newer(&r.version, &current()) => {
            if announce {
                crate::notify::post(format!("Доступно обновление Rewind {}", r.version), "Откройте окно и нажмите U", true);
            }
            set(State::Available(r));
        }
        Ok(_) => set(State::UpToDate),
        Err(e) => fail(e),
    });
}

/// Check at start-up and then every few hours, while `enabled()` says so.
pub fn start_auto(enabled: impl Fn() -> bool + Send + 'static) {
    std::thread::spawn(move || {
        // Let the program settle first.
        let mut next = Instant::now() + Duration::from_secs(10);
        // After a failed check (e.g. no network yet right after Windows starts):
        // try again sooner, 1, 5, then 15 minutes later.
        let retries = [60u64, 300, 900];
        let mut failed = 0usize;
        let mut was_checking = false;
        while !QUIT.load(Ordering::Relaxed) {
            let st = state();
            if was_checking && !matches!(st, State::Checking) {
                was_checking = false;
                if matches!(st, State::Failed(_)) {
                    next = Instant::now() + Duration::from_secs(retries[failed.min(retries.len() - 1)]);
                    failed += 1;
                } else {
                    failed = 0;
                }
            }
            if Instant::now() >= next {
                if enabled() && !matches!(st, State::Available(_) | State::Downloading(_) | State::Installing) {
                    check_now(true);
                    was_checking = true;
                }
                next = Instant::now() + CHECK_EVERY;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    });
}

struct Prepared {
    stage: PathBuf,
    digest: Sha256Digest,
}

static PREPARED: Mutex<Option<Prepared>> = Mutex::new(None);

/// Stage a verified package and request the ordinary (draining) shutdown.
pub fn install() {
    let r = {
        let mut state = STATE.lock().unwrap();
        let State::Available(r) = &*state else { return };
        let r = r.clone();
        *state = State::Downloading(0);
        r
    };
    std::thread::spawn(move || match prepare(&r) {
        Ok(prepared) => {
            let mut pending = PREPARED.lock().unwrap();
            if QUIT.load(Ordering::SeqCst) {
                cleanup_stage(&prepared.stage);
                return;
            }
            *pending = Some(prepared);
            set(State::Installing);
            QUIT.store(true, Ordering::SeqCst);
        }
        Err(e) => fail(e),
    });
}

fn https(url: &str) -> bool {
    url.starts_with("https://") && !url.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn download_response(url: &str) -> Result<ureq::Response, String> {
    if !url.starts_with(&format!("https://github.com/{REPO}/releases/download/")) {
        return Err("недопустимый адрес пакета GitHub".into());
    }
    let mut url = url.to_owned();
    let agent = agent();
    for _ in 0..=5 {
        if !https(&url) {
            return Err("загрузка обновления разрешена только через HTTPS".into());
        }
        let resp = agent
            .get(&url)
            .set("User-Agent", "Rewind-updater")
            .call()
            .map_err(|_| "не удалось скачать пакет GitHub")?;
        match resp.status() {
            200 => return Ok(resp),
            301 | 302 | 303 | 307 | 308 => {
                url = resp
                    .header("Location")
                    .ok_or("перенаправление без адреса")?
                    .to_owned();
            }
            _ => return Err("неожиданный ответ при загрузке пакета".into()),
        }
    }
    Err("слишком много перенаправлений при загрузке пакета".into())
}

fn disk_error(e: io::Error) -> String {
    format!("не удалось записать или прочитать файлы обновления ({e})")
}

fn download(url: &str, to: &Path) -> Result<(), String> {
    let resp = download_response(url)?;
    let length = resp
        .header("Content-Length")
        .and_then(|v| v.parse::<u64>().ok());
    if length.is_some_and(|n| n > MAX_PACKAGE) {
        return Err("пакет слишком велик".into());
    }
    let mut src = resp.into_reader();
    let mut f = create_new(to).map_err(disk_error)?;
    let mut buf = [0; 64 * 1024];
    let mut done = 0u64;
    let mut percent = 0;
    loop {
        if QUIT.load(Ordering::Relaxed) {
            return Err("загрузка отменена при выходе".into());
        }
        let n = src
            .read(&mut buf)
            .map_err(|_| "загрузка пакета прервалась")?;
        if n == 0 {
            break;
        }
        done += n as u64;
        if done > MAX_PACKAGE {
            return Err("пакет слишком велик".into());
        }
        f.write_all(&buf[..n]).map_err(disk_error)?;
        if let Some(total) = length.filter(|n| *n != 0) {
            let next = (done * 100 / total).min(100) as u8;
            if next != percent {
                set(State::Downloading(next));
                percent = next;
            }
        }
    }
    if length.is_some_and(|n| done != n) {
        return Err("файл скачан не полностью".into());
    }
    f.sync_all().map_err(disk_error)
}

fn no_reparse(meta: &fs::Metadata) -> bool {
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0
}

fn regular(path: &Path) -> io::Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)?;
    let meta = f.metadata()?;
    if !meta.is_file() || !no_reparse(&meta) {
        return Err(io::Error::other("not a regular update file"));
    }
    Ok(f)
}

fn create_new(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(path)
}

fn copy_new(from: &Path, to: &Path) -> Result<(), String> {
    let mut source = regular(from).map_err(disk_error)?;
    let mut dest = create_new(to).map_err(disk_error)?;
    let result = io::copy(&mut source, &mut dest).and_then(|_| dest.sync_all());
    drop(dest);
    if result.is_err() {
        let _ = fs::remove_file(to);
    }
    result.map_err(disk_error)
}

fn package_name(portable: bool) -> &'static str {
    if portable {
        "release.zip"
    } else {
        "setup.exe"
    }
}

fn prepare(r: &Release) -> Result<Prepared, String> {
    let portable = crate::util::portable_dir().is_some();
    let asset = r.asset(portable)?;
    let digest = asset.expected_digest()?; // No package download or staging without a digest.
    let exe = std::env::current_exe().map_err(disk_error)?;
    if !app_name(&exe) {
        return Err("для обновления имя программы должно быть Rewind.exe".into());
    }
    let settings = crate::util::settings_path();
    let dir = settings.parent().ok_or("нет папки настроек")?;
    fs::create_dir_all(dir).map_err(disk_error)?;
    let stage = dir.join(STAGE_DIR);
    cleanup_stage(&stage);
    fs::create_dir(&stage).map_err(disk_error)?; // Never reuse abandoned or foreign staged data.
    let held = match create_new(&stage.join("lease")) {
        Ok(file) => file,
        Err(e) => {
            let _ = fs::remove_dir(&stage);
            return Err(disk_error(e));
        }
    };
    let result = (|| {
        let package = stage.join(package_name(portable));
        download(&asset.url, &package)?;
        verify(regular(&package).map_err(disk_error)?, &digest)?;
        copy_new(&exe, &stage.join(HELPER_EXE))?;
        Ok(())
    })();
    drop(held);
    if let Err(e) = result {
        cleanup_stage(&stage);
        return Err(e);
    }
    Ok(Prepared { stage, digest })
}

/// Call only after the normal controller shutdown has drained accepted saves.
pub fn finish_after_drain() {
    let Some(prepared) = PREPARED.lock().unwrap().take() else {
        return;
    };
    if let Err(e) = launch_helper(&prepared) {
        fail(e);
        cleanup_stage(&prepared.stage);
    }
}

fn launch_helper(prepared: &Prepared) -> Result<(), String> {
    if !is_stage(&prepared.stage) {
        return Err("нет защищённой папки помощника обновления".into());
    }
    let helper = prepared.stage.join(HELPER_EXE);
    let mut locked = regular(&helper).map_err(disk_error)?;
    let exe = std::env::current_exe().map_err(disk_error)?;
    if hash(&mut locked)? != hash(regular(&exe).map_err(disk_error)?)? {
        return Err("файл помощника обновления был изменён".into());
    }
    let mut child = Command::new(helper)
        .arg(HELPER_ARG)
        .arg(std::process::id().to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("не запустить помощник обновления ({e})"))?;
    child
        .stdin
        .take()
        .ok_or("нет канала помощника обновления")?
        .write_all(&prepared.digest)
        .map_err(disk_error)?;
    // Keep this process alive until the helper holds its exact kernel handle.
    let mut ready = [0];
    child
        .stdout
        .take()
        .ok_or("нет подтверждения помощника обновления")?
        .read_exact(&mut ready)
        .map_err(|_| "помощник не подтвердил готовность")?;
    if ready != [1] {
        return Err("помощник не подтвердил готовность".into());
    }
    Ok(())
}

struct WinHandle(HANDLE);

impl Drop for WinHandle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn app_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case(APP_EXE))
}

fn process_image(parent: &WinHandle) -> Result<PathBuf, String> {
    let mut buf = vec![0; 32768];
    let mut len = buf.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(
            parent.0,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    }
    .map_err(|_| "не определить путь исходного процесса")?;
    fs::canonicalize(PathBuf::from(OsString::from_wide(&buf[..len as usize]))).map_err(disk_error)
}

fn installed_settings_dir() -> Result<PathBuf, String> {
    let appdata = std::env::var_os("APPDATA").ok_or("нет APPDATA для обновления")?;
    fs::canonicalize(PathBuf::from(appdata).join("ReplayBuffer")).map_err(disk_error)
}

/// Internal entry point; no caller-supplied path, executable, or installer arguments.
pub fn run_helper(args: &[String]) -> bool {
    if args.get(1).map(String::as_str) != Some(HELPER_ARG) {
        return false;
    }
    let Ok(helper) = std::env::current_exe() else {
        return true;
    };
    let Some(stage) = helper
        .parent()
        .filter(|p| p.file_name().is_some_and(|n| n == STAGE_DIR))
    else {
        return true;
    };
    if !helper.file_name().is_some_and(|n| n == HELPER_EXE) || !is_stage(stage) {
        return true;
    }
    let Some(root) = stage.parent() else {
        return true;
    };
    if let Err(e) = helper_main(args, &helper, stage, root) {
        // Don't write to an unrelated directory if the helper was invoked out of place.
        let app = root.join(APP_EXE);
        if (regular(&root.join("portable")).is_ok()
            && (regular(&app).is_ok() || regular(&stage.join(BACKUP_EXE)).is_ok()))
            || fs::canonicalize(root).is_ok_and(|r| installed_settings_dir().is_ok_and(|s| r == s))
        {
            crate::error_log::record_at(root, "update", &e);
        }
    }
    true
}

fn helper_main(args: &[String], helper: &Path, stage: &Path, root: &Path) -> Result<(), String> {
    let [_, _, pid] = args else {
        return Err("неверный вызов помощника обновления".into());
    };
    let pid = pid
        .parse::<u32>()
        .map_err(|_| "неверный идентификатор исходного процесса")?;
    let parent = WinHandle(
        unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                pid,
            )
        }
        .map_err(|_| "не открыть исходный процесс")?,
    );
    let image = process_image(&parent)?;
    let root = fs::canonicalize(root).map_err(disk_error)?;
    let portable =
        image.parent().is_some_and(|d| d == root) && regular(&root.join("portable")).is_ok();
    if !app_name(&image)
        || (!portable && root != installed_settings_dir()?)
        || hash(regular(&image).map_err(disk_error)?)?
            != hash(regular(helper).map_err(disk_error)?)?
    {
        return Err("помощник не принадлежит исходной копии Rewind".into());
    }
    let _lease = lease(stage).map_err(disk_error)?;
    let mut staged_digest = [0; 32];
    io::stdin()
        .read_exact(&mut staged_digest)
        .map_err(|_| "нет дайджеста подготовленного пакета")?;
    io::stdout()
        .write_all(&[1])
        .and_then(|_| io::stdout().flush())
        .map_err(disk_error)?;
    if unsafe { WaitForSingleObject(parent.0, INFINITE) } != WAIT_OBJECT_0 {
        return Err("не дождаться выхода исходного процесса".into());
    }
    let package = stage.join(package_name(portable));
    let result = (|| {
        // Authority is GitHub, not the helper's caller or a leftover sidecar.
        // A release change or connectivity failure after staging fails closed too.
        let release = latest()?.ok_or("релиз обновления больше недоступен")?;
        let trusted = release.asset(portable)?.expected_digest()?;
        if trusted != staged_digest {
            return Err("пакет релиза изменился после загрузки".into());
        }
        let mut file = regular(&package).map_err(disk_error)?;
        verify(&mut file, &trusted)?;
        if portable {
            file.rewind().map_err(disk_error)?;
            replace_portable(file, stage, &root.join(APP_EXE))
        } else {
            // Hold the verified file open without write/delete sharing through execution.
            let status = Command::new(&package)
                .args(["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"])
                .env_remove("RB_CONHOST")
                .creation_flags(CREATE_NO_WINDOW)
                .status()
                .map_err(|e| format!("не запустить установщик ({e})"))?;
            if !status.success() {
                return Err(format!("установщик завершился с ошибкой ({status})"));
            }
            Ok(())
        }
    })();
    let _ = fs::remove_file(&package);
    let _ = fs::remove_file(stage.join("candidate.exe"));
    result
}

fn move_replace(from: &Path, to: &Path) -> windows::core::Result<()> {
    unsafe {
        MoveFileExW(
            &HSTRING::from(from.as_os_str()),
            &HSTRING::from(to.as_os_str()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
}

fn replace_portable(zip: File, stage: &Path, exe: &Path) -> Result<(), String> {
    let candidate = stage.join("candidate.exe");
    extract_exe(zip, &candidate)?;
    let (guard, already_running) = unsafe {
        let handle = CreateMutexW(None, false, w!("Local\\RewindReplayBuffer"))
            .map_err(|_| "не проверить, запущена ли другая копия Rewind")?;
        (WinHandle(handle), GetLastError() == ERROR_ALREADY_EXISTS)
    };
    if already_running {
        return Err("уже запущена другая копия Rewind".into());
    }
    let backup = stage.join(BACKUP_EXE);
    copy_new(exe, &backup)?;
    if let Err(e) = move_replace(&candidate, exe) {
        if regular(exe).is_ok() {
            let _ = fs::remove_file(&backup);
        } else if let Err(rollback) = move_replace(&backup, exe) {
            return Err(format!(
                "не заменить программу ({e}); восстановление не удалось ({rollback}), предыдущая версия сохранена в {STAGE_DIR}/{BACKUP_EXE}"
            ));
        }
        return Err(format!("не заменить переносную программу ({e})"));
    }
    drop(guard);
    if let Err(e) = Command::new(exe)
        .env_remove("RB_CONHOST")
        .creation_flags(CREATE_NEW_CONSOLE)
        .spawn()
    {
        return match move_replace(&backup, exe) {
            Ok(()) => Err(format!("новая версия не запустилась, восстановлена предыдущая ({e})")),
            Err(rollback) => Err(format!(
                "новая версия не запустилась ({e}); восстановление не удалось ({rollback}), предыдущая версия сохранена в {STAGE_DIR}/{BACKUP_EXE}"
            )),
        };
    }
    let _ = fs::remove_file(&backup);
    Ok(())
}

fn extract_exe(source: impl Read + Seek, to: &Path) -> Result<(), String> {
    let mut z = zip::ZipArchive::new(source).map_err(|e| format!("архив повреждён ({e})"))?;
    let mut executable = None;
    for i in 0..z.len() {
        let entry = z.by_index(i).map_err(|_| "не прочитать элемент архива")?;
        if entry.name().eq_ignore_ascii_case(APP_EXE)
            && (!entry.is_file()
                || entry.is_symlink()
                || entry.size() > MAX_PACKAGE
                || executable.replace(i).is_some())
        {
            return Err("неоднозначный или недопустимый Rewind.exe в архиве".into());
        }
    }
    let mut entry = z
        .by_index(executable.ok_or("в архиве нет Rewind.exe")?)
        .map_err(|_| "не прочитать программу в архиве")?;
    let size = entry.size();
    let mut out = create_new(to).map_err(disk_error)?;
    if io::copy(&mut (&mut entry).take(MAX_PACKAGE + 1), &mut out).map_err(disk_error)? != size {
        return Err("неверный размер программы в архиве".into());
    }
    out.sync_all().map_err(disk_error)
}

fn is_stage(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && no_reparse(&m))
}

fn lease(stage: &Path) -> io::Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(stage.join("lease"))?;
    let meta = f.metadata()?;
    if !meta.is_file() || !no_reparse(&meta) {
        return Err(io::Error::other("not a regular update lease"));
    }
    Ok(f)
}

fn cleanup_stage(stage: &Path) {
    if !is_stage(stage) {
        return;
    }
    let Ok(held) = lease(stage) else { return };
    // Preserve the previous binary if a swap/restart was interrupted.
    if !matches!(fs::symlink_metadata(stage.join(BACKUP_EXE)), Err(e) if e.kind() == io::ErrorKind::NotFound)
    {
        return;
    }
    for name in [HELPER_EXE, "release.zip", "setup.exe", "candidate.exe"] {
        let _ = fs::remove_file(stage.join(name));
    }
    drop(held);
    let _ = fs::remove_file(stage.join("lease"));
    let _ = fs::remove_dir(stage); // Never recurse into an unexpected directory.
}

/// Clean up inactive staging and leftovers from the legacy portable updater.
pub fn cleanup() {
    if let Some(dir) = crate::util::settings_path().parent() {
        cleanup_stage(&dir.join(STAGE_DIR));
    }
    if let Some(dir) = crate::util::portable_dir() {
        let _ = fs::remove_file(dir.join("Rewind.old.exe"));
        let _ = fs::remove_file(dir.join("Rewind.new.exe"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_correct_sha256_and_rejects_missing_malformed_or_changed_data() {
        let valid = "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(parse_digest(None).is_err());
        assert!(parse_digest(Some("sha256:abc")).is_err());
        assert!(parse_digest(Some(&valid.replace("ba78", "zzzz"))).is_err());
        assert!(parse_digest(Some(&valid.replace("sha256:", "sha512:"))).is_err());
        let expected = parse_digest(Some(valid)).unwrap();
        assert!(verify(&b"abc"[..], &expected).is_ok());
        assert!(verify(&b"abd"[..], &expected).is_err());
    }

    #[test]
    fn digest_is_bound_to_the_selected_asset() {
        let good = "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let release = release_from_json(&serde_json::json!({
            "tag_name": "v1.0",
            "assets": [
                {"name": "rewind-setup.exe", "browser_download_url": "https://github.com/x.exe"},
                {"name": "rewind-portable.zip", "browser_download_url": "https://github.com/x.zip", "digest": good}
            ]
        })).unwrap();
        assert!(release.setup.as_ref().unwrap().expected_digest().is_err());
        assert!(release.portable.as_ref().unwrap().expected_digest().is_ok());
    }

    #[test]
    fn refuses_insecure_or_non_release_download_urls_before_network_access() {
        assert!(download_response(
            "http://github.com/svgravity100/rewind/releases/download/v1/a.exe"
        )
        .is_err());
        assert!(download_response("https://example.com/a.exe").is_err());
        assert!(!https("http://release-assets.githubusercontent.com/a.exe"));
        assert!(!https("https://example.com/\r\na.exe"));
        assert!(https(
            "https://release-assets.githubusercontent.com/a.exe?token=example"
        ));
    }

    #[test]
    fn abandoned_staging_never_touches_current_executable_or_backup() {
        let stage = std::env::temp_dir().join(format!(
            "rewind-update-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&stage).unwrap();
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                for name in [APP_EXE, BACKUP_EXE, "release.zip", "candidate.exe", "lease"] {
                    let _ = fs::remove_file(self.0.join(name));
                }
                let _ = fs::remove_dir(&self.0);
            }
        }
        let _fixture = Fixture(stage.clone());
        let exe = stage.join(APP_EXE);
        let backup = stage.join(BACKUP_EXE);
        let zip = stage.join("release.zip");
        fs::write(&exe, b"current").unwrap();
        fs::write(&zip, b"abandoned").unwrap();
        cleanup_stage(&stage);
        assert!(zip.is_file()); // No lease marker means the directory isn't ours.
        drop(create_new(&stage.join("lease")).unwrap());
        let held = lease(&stage).unwrap();
        cleanup_stage(&stage);
        assert!(zip.is_file());
        drop(held);
        fs::write(&backup, b"fallback").unwrap();
        cleanup_stage(&stage);
        assert_eq!(fs::read(&backup).unwrap(), b"fallback");
        fs::remove_file(&backup).unwrap();
        cleanup_stage(&stage);
        assert!(!zip.exists());
        assert_eq!(fs::read(&exe).unwrap(), b"current");
    }

    #[test]
    fn parent_process_is_resolved_via_a_real_windows_handle() {
        let handle = WinHandle(
            unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                    false,
                    std::process::id(),
                )
            }
            .unwrap(),
        );
        assert_eq!(
            process_image(&handle).unwrap(),
            fs::canonicalize(std::env::current_exe().unwrap()).unwrap()
        );
        assert_ne!(unsafe { WaitForSingleObject(handle.0, 0) }, WAIT_OBJECT_0);
    }

    #[test]
    fn compares_versions_by_number() {
        assert!(newer("0.2.0", "0.1.0"));
        assert!(newer("v0.10.0", "0.9.9"));
        assert!(newer("1.0", "0.99.99"));
        assert!(!newer("0.1.0", "0.1.0"));
        assert!(!newer("0.1.0", "0.2.0"));
        assert!(!newer("v0.1.0", "0.1"));
    }
}

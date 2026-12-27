//! Shared control surface used by both the window and the global hotkeys
//! and the tray (both work while the console window is hidden).

use crate::capture::{self, MonitorInfo};
use crate::recorder::{AppEvent, Pipeline, PipelineConfig};
use crate::recovery::{self, Recovery};
use crate::saves::{Clip, SaveQueue};
use crate::settings::{Hotkey, Mods, Settings};
use crate::storage::Segment;
use crate::util;
use crossbeam_channel::Sender;
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Action {
    SaveReplay,
    ToggleReplay,
    ToggleCrosshair,
}

/// Set from the tray or the console close handler; the UI loop exits on it.
pub static QUIT: AtomicBool = AtomicBool::new(false);

#[test]
fn concurrent_shutdown_waits_for_the_first_drain() {
    let c = Controller::new(Settings::default(), crossbeam_channel::unbounded().0);
    let (entered, started) = crossbeam_channel::bounded(1);
    let (release, wait) = crossbeam_channel::bounded(1);
    let (ended, exited) = crossbeam_channel::bounded(1);
    std::thread::scope(|s| {
        s.spawn(|| {
            c.shutdown_once.call_once(|| {
                entered.send(()).unwrap();
                wait.recv().unwrap();
            })
        });
        started.recv().unwrap();
        s.spawn(|| {
            c.shutdown();
            ended.send(()).unwrap();
        });
        assert!(exited
            .recv_timeout(std::time::Duration::from_millis(50))
            .is_err());
        release.send(()).unwrap();
        exited
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
    });
}

pub struct Controller {
    pub settings: Mutex<Settings>,
    pub pipeline: Mutex<Option<Pipeline>>,
    pub monitors: Vec<MonitorInfo>,
    pub events: Sender<AppEvent>,
    saves: SaveQueue,
    recoveries: Mutex<Vec<Recovery>>,
    recovering: Arc<Mutex<HashSet<String>>>,
    stopping: AtomicBool,
    shutdown_once: std::sync::Once,
    transition: Mutex<Option<std::thread::JoinHandle<()>>>,
    session: AtomicU64,
    pub restart_note: Mutex<Option<String>>,
}

impl Controller {
    pub fn new(settings: Settings, events: Sender<AppEvent>) -> Self {
        Self {
            saves: SaveQueue::new(),
            recoveries: Mutex::default(),
            recovering: Arc::default(),
            stopping: AtomicBool::new(false),
            shutdown_once: std::sync::Once::new(),
            transition: Mutex::default(),
            settings: Mutex::new(settings),
            pipeline: Mutex::new(None),
            monitors: capture::list_monitors(),
            events,
            session: AtomicU64::new(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos() as u64,
            ),
            restart_note: Mutex::new(None),
        }
    }

    pub fn scan_recovery(&self) {
        let configured = self.settings.lock().unwrap().buffer_dir.clone();
        let root = util::buffer_root(&None);
        let other = util::buffer_root(&configured);
        let items = recovery::discover_roots(&[root, other]);
        if !items.is_empty() {
            *self.restart_note.lock().unwrap() =
                Some(format!("Доступно восстановление: {} фрагм.", items.len()));
        }
        *self.recoveries.lock().unwrap() = items;
    }

    pub fn recovery_items(&self) -> Vec<(String, String)> {
        self.recoveries
            .lock()
            .unwrap()
            .iter()
            .map(|r| (r.id.clone(), r.label.clone()))
            .collect()
    }

    pub fn pending_saves(&self) -> u32 {
        self.saves.pending()
    }

    pub fn discard_recovery(&self, id: &str) -> Result<(), String> {
        let mut list = self.recoveries.lock().unwrap();
        let at = list
            .iter()
            .position(|r| r.id == id)
            .ok_or("Фрагмент не найден")?;
        if self.recovering.lock().unwrap().contains(id) {
            return Err("Дождитесь завершения восстановления".into());
        }
        recovery::discard(&list[at])?;
        list.remove(at);
        Ok(())
    }

    pub fn recover(&self, id: &str) -> Result<(), String> {
        let output = self.settings.lock().unwrap().output_dir.clone();
        let list = self.recoveries.lock().unwrap();
        if self.stopping.load(Ordering::Acquire) {
            return Err("Запись останавливается".into());
        }
        let item = list
            .iter()
            .find(|r| r.id == id)
            .ok_or("Фрагмент не найден")?
            .clone();
        let permit = self.saves.reserve()?;
        let guard = recovery::pin_range(&item)?;
        let first = item.entries.first().ok_or("Пустой фрагмент")?;
        let last = item.entries.last().ok_or("Пустой фрагмент")?;
        let counter = Arc::default();
        let clip = Clip {
            list: item
                .entries
                .iter()
                .map(|entry| {
                    let seg = Arc::new(Segment::recovered(&item.dir, entry.clone())?);
                    Ok(seg.pin(Arc::clone(&counter)))
                })
                .collect::<Result<_, String>>()?,
            from_ms: first.start_ms,
            to_ms: last.end_ms,
            out: util::unique_path(
                &output,
                &format!("Rewind Recovery {}", util::stamp()),
                first.format.ext(),
            ),
            what: "Клип".into(),
        };
        let active = self.recovering.clone();
        if !active.lock().unwrap().insert(id.to_owned()) {
            return Err("Фрагмент уже восстанавливается".into());
        }
        let key = id.to_owned();
        let events = self.events.clone();
        self.saves
            .submit(permit, move || {
                let _guard = guard;
                clip.run(&events);
                active.lock().unwrap().remove(&key);
            })
            .inspect_err(|_| {
                self.recovering.lock().unwrap().remove(id);
            })
    }

    fn config(&self, s: &Settings) -> Option<PipelineConfig> {
        let m = self
            .monitors
            .get(s.monitor)
            .or(self.monitors.first())?
            .clone();
        let (out_w, out_h) = s.resolution.output_size(m.width, m.height);
        let n = self.session.fetch_add(1, Ordering::Relaxed);
        Some(PipelineConfig {
            monitor: m,
            fps: s.fps,
            out_w,
            out_h,
            quality: s.quality.jpeg(),
            bitrate: crate::mf::bitrate(out_w, out_h, s.fps, s.quality, s.codec),
            codec: s.codec,
            format: s.format,
            game_audio: s.system_audio,
            chat_track: s.chat_track,
            chat_apps: s.chat_apps.clone(),
            mic: s.microphone,
            temp_dir: util::buffer_root(&s.buffer_dir)
                .join(format!("rw-{}-{n}", std::process::id())),
            storage: s.storage,
            ram_mib: s.ram_mib,
            key: s.capture_key(),
        })
    }

    /// Start capturing without touching the saved settings.
    pub fn start_now(&self) {
        let mut p = self.pipeline.lock().unwrap();
        self.start_locked(&mut p);
    }

    fn start_locked(&self, p: &mut Option<Pipeline>) {
        if p.is_some() || self.stopping.load(Ordering::Acquire) || QUIT.load(Ordering::Acquire) {
            return;
        }
        let s = self.settings.lock().unwrap().clone();
        match self.config(&s) {
            Some(cfg) => {
                let pl = match Pipeline::start(
                    cfg,
                    s.buffer_minutes as u64 * 60,
                    self.events.clone(),
                    self.saves.clone(),
                ) {
                    Ok(pl) => pl,
                    Err(msg) => {
                        crate::error_log::record("start", &msg);
                        let _ = self.events.send(AppEvent::Error(msg));
                        return;
                    }
                };
                // The pointer is always part of the recording.
                pl.shared.show_cursor.store(true, Ordering::Relaxed);
                *p = Some(pl);
            }
            None => {
                let _ = self.events.send(AppEvent::Error("Не найден ни один экран для записи".into()));
            }
        }
    }

    pub fn set_replay(self: &Arc<Self>, on: bool) {
        {
            let mut s = self.settings.lock().unwrap();
            s.replay_enabled = on;
            s.save();
        }
        self.reconfigure();
    }

    /// Detach the old pipeline immediately. Never hold the UI's pipeline
    /// lock across a drain. Edits during the drain are applied together.
    fn reconfigure(self: &Arc<Self>) {
        let mut worker = self.transition.lock().unwrap();
        if self.stopping.load(Ordering::Acquire) {
            return;
        }
        let mut running = self.pipeline.lock().unwrap();
        let s = self.settings.lock().unwrap().clone();
        if let Some(pl) = running.as_ref() {
            pl.shared
                .buffer_secs
                .store(s.buffer_minutes as u64 * 60, Ordering::Relaxed);
            if s.replay_enabled && pl.key == s.capture_key() {
                return;
            }
        } else if worker.as_ref().is_some_and(|t| !t.is_finished()) || !s.replay_enabled {
            return;
        }
        let old = running.take();
        let ctrl = self.clone();
        *worker = Some(std::thread::spawn(move || {
            if let Some(old) = old {
                old.stop();
            }
            let mut pipeline = ctrl.pipeline.lock().unwrap();
            if ctrl.settings.lock().unwrap().replay_enabled {
                ctrl.start_locked(&mut pipeline);
                if pipeline.is_some() {
                    *ctrl.restart_note.lock().unwrap() =
                        Some("Настройки применены — буфер начат заново".into());
                }
            }
        }));
    }

    pub fn save_replay(&self, secs: Option<u64>) {
        if self.stopping.load(Ordering::Acquire) || QUIT.load(Ordering::Acquire) {
            return;
        }
        let transition = self.transition.lock().unwrap();
        if transition
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
        {
            let _ = self.events.send(AppEvent::Error(
                "Буфер перезапускается — повторите сохранение позже".into(),
            ));
            return;
        }
        let s = self.settings.lock().unwrap().clone();
        let p = self.pipeline.lock().unwrap();
        drop(transition);
        let Some(p) = p.as_ref() else {
            crate::notify::post(
                "Буфер выключен",
                "включите его, чтобы сохранять клипы",
                false,
            );
            let _ = self.events.send(AppEvent::Error(
                "Буфер выключен — включите его, чтобы сохранять моменты".into(),
            ));
            return;
        };
        let secs = secs.unwrap_or(s.buffer_minutes as u64 * 60);
        // Right away, at the key press: the notice. It changes to
        // "Клип сохранён" when the file is ready.
        let len = if secs % 60 == 0 {
            format!("{} мин", secs / 60)
        } else {
            format!("{secs} с")
        };
        let out = s
            .output_dir
            .join(format!("Rewind {}.{}", util::stamp(), p.format.ext()));
        match p.save_last(secs, out, "Клип".into()) {
            Ok(()) => crate::notify::post("Сохраняю клип…", format!("последние {len}"), true),
            Err(e) => {
                crate::error_log::record("save", &e);
                let _ = self
                    .events
                    .send(AppEvent::Error(format!("Не удалось сохранить: {e}")));
            }
        }
    }

    /// Apply edited settings: update the live buffer length, and restart the
    /// capture when something it depends on changed.
    pub fn apply(self: &Arc<Self>, new: Settings) {
        {
            let mut s = self.settings.lock().unwrap();
            if *s == new {
                return;
            }
            *s = new.clone();
            s.save();
        }
        self.reconfigure();
    }

    pub fn run(self: &Arc<Self>, a: Action) {
        match a {
            Action::SaveReplay => self.save_replay(None),
            Action::ToggleReplay => {
                let on = self.settings.lock().unwrap().replay_enabled;
                self.set_replay(!on);
            }
            Action::ToggleCrosshair => {
                let mut s = self.settings.lock().unwrap();
                s.crosshair_enabled = !s.crosshair_enabled;
                s.save();
            }
        }
    }

    pub fn shutdown(&self) {
        self.stopping.store(true, Ordering::Release);
        self.shutdown_once.call_once(|| {
            let worker = self.transition.lock().unwrap().take();
            if let Some(worker) = worker {
                let _ = worker.join();
            }
            let pipeline = self.pipeline.lock().unwrap().take();
            if let Some(p) = pipeline {
                p.stop();
            }
            // A recovery request may have been admitted just before the stop flag.
            drop(self.recoveries.lock().unwrap());
            self.saves.drain();
        });
    }
}

pub fn to_hotkey(h: Hotkey) -> HotKey {
    let mods = match h.mods {
        Mods::Alt => Modifiers::ALT,
        Mods::CtrlAlt => Modifiers::CONTROL | Modifiers::ALT,
        Mods::CtrlShift => Modifiers::CONTROL | Modifiers::SHIFT,
        Mods::AltShift => Modifiers::ALT | Modifiers::SHIFT,
    };
    let code = match h.key {
        1 => Code::F1,
        2 => Code::F2,
        3 => Code::F3,
        4 => Code::F4,
        5 => Code::F5,
        6 => Code::F6,
        7 => Code::F7,
        8 => Code::F8,
        9 => Code::F9,
        10 => Code::F10,
        11 => Code::F11,
        _ => Code::F12,
    };
    HotKey::new(Some(mods), code)
}

/// Global hotkeys. Must be created on a thread that pumps window messages.
pub struct Hotkeys {
    manager: Option<GlobalHotKeyManager>,
    registered: Vec<HotKey>,
    map: Arc<Mutex<HashMap<u32, Action>>>,
    pub failed: HashMap<Action, String>,
    current: Vec<(Action, Hotkey)>,
}

impl Hotkeys {
    pub fn new(ctrl: Arc<Controller>) -> Self {
        let map: Arc<Mutex<HashMap<u32, Action>>> = Arc::default();
        let manager = GlobalHotKeyManager::new().ok();
        if manager.is_some() {
            let m = map.clone();
            std::thread::spawn(move || {
                while let Ok(ev) = GlobalHotKeyEvent::receiver().recv() {
                    if ev.state != HotKeyState::Pressed {
                        continue;
                    }
                    let a = m.lock().unwrap().get(&ev.id).copied();
                    if let Some(a) = a {
                        ctrl.run(a);
                    }
                }
            });
        }
        Self { manager, registered: Vec::new(), map, failed: HashMap::new(), current: Vec::new() }
    }

    pub fn sync(&mut self, s: &Settings) {
        let want = vec![
            (Action::SaveReplay, s.hk_save),
            (Action::ToggleReplay, s.hk_toggle),
            (Action::ToggleCrosshair, s.hk_crosshair),
        ];
        if want == self.current {
            return;
        }
        self.current = want.clone();
        let Some(m) = &self.manager else {
            for (a, _) in &want {
                self.failed.insert(*a, "горячие клавиши недоступны".into());
            }
            return;
        };
        for hk in self.registered.drain(..) {
            let _ = m.unregister(hk);
        }
        self.failed.clear();
        let mut map = self.map.lock().unwrap();
        map.clear();
        for (a, h) in want {
            let hk = to_hotkey(h);
            if map.contains_key(&hk.id()) {
                self.failed.insert(a, "уже назначено другому действию".into());
                continue;
            }
            match m.register(hk) {
                Ok(()) => {
                    self.registered.push(hk);
                    map.insert(hk.id(), a);
                }
                Err(_) => {
                    self.failed.insert(a, "занято другой программой".into());
                }
            }
        }
    }
}

use super::{dashboard, ACCENT, LINE, MUTED, TEXT};
use crate::recorder::Shared;
use crate::util;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph};
use ratatui::Frame;
use std::collections::VecDeque;
use std::sync::{atomic::Ordering, Arc, Weak};
use std::time::{Duration, Instant};

const WINDOW: usize = 60;
const METRICS: [&str; 9] = [
    "CPU процесса",
    "RAM процесса",
    "FPS записи",
    "Кадры: очередь",
    "Кадры: конвертация",
    "Кадры: кодировщик",
    "Потери захвата",
    "Заявки сохранения",
    "Запись на диск",
];
const N: usize = METRICS.len();

#[derive(Clone, Copy, Default)]
struct Sample([Option<f64>; N]);

#[derive(Default)]
pub(super) struct Stats {
    history: VecDeque<Sample>,
    last: Option<Instant>,
    cpu: Option<u64>,
    disk: Option<(Weak<Shared>, u64)>,
    logical_cpus: Option<f64>,
    interrupted: bool,
    pub(super) paused: bool,
    pub(super) list: ListState,
}

impl Stats {
    pub(super) fn idle(&mut self) {
        self.interrupted = true;
        self.cpu = None;
        self.disk = None;
    }

    pub(super) fn toggle_pause(&mut self) {
        self.paused = !self.paused;
        self.idle();
    }

    pub(super) fn reset(&mut self) {
        self.history.clear();
        self.idle();
    }

    pub(super) fn select(&mut self, n: usize) {
        self.list.select(Some(n.min(N - 1)));
    }

    pub(super) fn step(&mut self, d: i32) {
        self.select((self.list.selected().unwrap_or(0) as i32 + d).clamp(0, N as i32 - 1) as usize);
    }

    pub(super) fn tick(&mut self, now: Instant, read: impl FnOnce() -> (Option<Arc<Shared>>, u32)) {
        if self.paused {
            return;
        }
        let elapsed = self.last.map(|t| now.duration_since(t));
        if elapsed.is_some_and(|t| t < Duration::from_secs(1)) {
            return;
        }
        self.last = Some(now);
        let seconds = elapsed.map(|t| t.as_secs_f64());
        let (cpu, ram) = process();
        let cpus = *self.logical_cpus.get_or_insert_with(|| {
            std::thread::available_parallelism().map_or(1.0, |n| n.get() as f64)
        });
        let cpu_percent = self
            .cpu
            .zip(cpu)
            .and_then(|(old, new)| new.checked_sub(old))
            .zip(seconds)
            .map(|(ticks, secs)| (ticks as f64 / (100_000.0 * secs * cpus)).clamp(0.0, 100.0));
        self.cpu = cpu;
        let mut sample = Sample::default();
        sample.0[0] = cpu_percent;
        sample.0[1] = ram.map(|n| n as f64);
        let (shared, pending) = read();
        if let Some(sh) = shared {
            let load = |a: &std::sync::atomic::AtomicU64| a.load(Ordering::Relaxed) as f64;
            let disk = sh.bytes_written.load(Ordering::Relaxed);
            let rate = self
                .disk
                .as_ref()
                .and_then(|(previous, value)| {
                    Weak::ptr_eq(previous, &Arc::downgrade(&sh))
                        .then(|| disk.checked_sub(*value))
                        .flatten()
                })
                .zip(seconds)
                .map(|(delta, secs)| delta as f64 / secs);
            self.disk = Some((Arc::downgrade(&sh), disk));
            sample.0[2..].copy_from_slice(&[
                Some(load(&sh.fps_x10) / 10.0),
                Some(load(&sh.dropped_queue)),
                Some(load(&sh.dropped_convert)),
                Some(load(&sh.dropped_encode)),
                Some(load(&sh.capture_losses)),
                Some(f64::from(pending)),
                rate,
            ]);
        } else {
            self.disk = None;
            sample.0[7] = Some(f64::from(pending));
        }
        if !self.history.is_empty() {
            let skipped = elapsed
                .map_or(0, |e| e.as_secs().saturating_sub(1))
                .min((WINDOW - 1) as u64);
            for _ in 0..skipped.max(u64::from(self.interrupted)) {
                self.push(Sample::default());
            }
        }
        self.interrupted = false;
        self.push(sample);
    }

    fn push(&mut self, s: Sample) {
        if self.history.len() == WINDOW {
            self.history.pop_front();
        }
        self.history.push_back(s);
    }

    pub(super) fn draw(&mut self, f: &mut Frame, area: Rect) -> (Rect, Rect, Rect) {
        let [controls, body] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
        let pause = if self.paused {
            " ▶ Продолжить "
        } else {
            " Ⅱ Пауза "
        };
        let pause_r = Rect::new(
            controls.x,
            controls.y,
            (pause.chars().count() as u16).min(controls.width),
            controls.height,
        );
        let reset_r = Rect::new(
            pause_r.right(),
            controls.y,
            controls.right().saturating_sub(pause_r.right()).min(10),
            controls.height,
        );
        f.render_widget(
            Paragraph::new(Span::styled(pause, Style::new().fg(ACCENT).bold())),
            pause_r,
        );
        f.render_widget(
            Paragraph::new(Span::styled(" ↺ Сброс ", Style::new().fg(MUTED))),
            reset_r,
        );
        if controls.right() > reset_r.right() {
            f.render_widget(
                Paragraph::new(Span::styled(
                    "  ·  1 замер/с  ·  — нет данных",
                    Style::new().fg(MUTED),
                )),
                Rect::new(
                    reset_r.right(),
                    controls.y,
                    controls.right() - reset_r.right(),
                    controls.height,
                ),
            );
        }
        let [metrics, graph] = if area.width >= 70 {
            Layout::horizontal([Constraint::Length(36), Constraint::Min(0)]).areas(body)
        } else {
            Layout::vertical([
                Constraint::Length(body.height.saturating_sub(5).min(11).max(body.height / 2)),
                Constraint::Min(0),
            ])
            .areas(body)
        };
        let metrics_box = dashboard::panel(" Замеры ");
        let metrics_inner = metrics_box.inner(metrics);
        let last = self.history.back().copied().unwrap_or_default();
        let items: Vec<_> = METRICS
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let val = value(i, last.0[i]);
                let padding = (metrics_inner.width.saturating_sub(2) as usize)
                    .saturating_sub(name.chars().count() + val.chars().count())
                    .max(1);
                ListItem::new(Line::from(vec![
                    Span::raw(*name),
                    Span::raw(" ".repeat(padding)),
                    Span::styled(val, Style::new().fg(ACCENT)),
                ]))
            })
            .collect();
        if self.list.selected().is_none() {
            self.select(0);
        }
        f.render_stateful_widget(
            List::new(items)
                .block(metrics_box)
                .highlight_symbol("▌ ")
                .highlight_style(Style::new().bold()),
            metrics,
            &mut self.list,
        );
        self.graph(f, graph, self.list.selected().unwrap_or(0));
        (metrics_inner, pause_r, reset_r)
    }

    fn graph(&self, f: &mut Frame, area: Rect, metric: usize) {
        let block = dashboard::panel(format!(" {} ", METRICS[metric]));
        let i = block.inner(area);
        f.render_widget(block, area);
        if i.width < 5 || i.height < 2 {
            return;
        }
        let h = i.height - 1;
        let w = usize::from(i.width).min(WINDOW);
        let slice = self
            .history
            .iter()
            .skip(self.history.len().saturating_sub(w))
            .map(|s| s.0[metric])
            .collect::<Vec<_>>();
        let max = slice
            .iter()
            .flatten()
            .copied()
            .fold(None, |v: Option<f64>, n| Some(v.map_or(n, |x| x.max(n))));
        let offset = i.width - slice.len() as u16;
        if let Some(max) = max {
            let buffer = f.buffer_mut();
            for x in i.x..i.right() {
                buffer[(x, i.y + h - 1)].set_symbol("─").set_fg(LINE);
            }
            for (col, point) in slice.iter().enumerate() {
                let x = i.x + offset + col as u16;
                if let Some(point) = point {
                    let fraction = if max > 0.0 { point / max } else { 0.0 };
                    let height = (fraction * f64::from(h - 1)).round() as u16;
                    let y = i.y + h - 1 - height;
                    buffer[(x, y)].set_symbol("●").set_fg(ACCENT);
                } else {
                    buffer[(x, i.y + h - 1)].set_symbol(" ").set_fg(LINE);
                }
            }
        } else {
            f.render_widget(
                Paragraph::new(Span::styled(" Нет замеров", Style::new().fg(MUTED))),
                i,
            );
        }
        let status = format!(
            " {} · пик {} · сейчас → ",
            if self.paused {
                "пауза"
            } else {
                "история"
            },
            value(metric, max)
        );
        f.render_widget(
            Paragraph::new(Span::styled(status, Style::new().fg(TEXT))),
            Rect::new(i.x, i.y + h, i.width, 1),
        );
    }
}

fn value(metric: usize, n: Option<f64>) -> String {
    let Some(n) = n else { return "—".into() };
    match metric {
        0 => format!("{n:.1}%"),
        1 => util::fmt_bytes(n as u64),
        2 => format!("{n:.1}"),
        8 => format!("{}/с", util::fmt_bytes(n as u64)),
        _ => format!("{n:.0}"),
    }
}

fn process() -> (Option<u64>, Option<usize>) {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let mut mem = PROCESS_MEMORY_COUNTERS {
        cb,
        ..Default::default()
    };
    let ticks = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
    unsafe {
        let p = GetCurrentProcess();
        let cpu = GetProcessTimes(p, &mut created, &mut exited, &mut kernel, &mut user)
            .ok()
            .map(|_| ticks(kernel) + ticks(user));
        let ram = K32GetProcessMemoryInfo(p, &mut mem, cb)
            .as_bool()
            .then_some(mem.WorkingSetSize);
        (cpu, ram)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};

    #[test]
    fn graph_marks_measured_zero_but_leaves_missing_sample_blank() {
        let mut stats = Stats::default();
        let mut s = Sample::default();
        s.0[2] = Some(0.0);
        stats.push(s);
        stats.push(Sample::default());
        s.0[2] = Some(45.0);
        stats.push(s);
        let mut t = Terminal::new(TestBackend::new(32, 8)).unwrap();
        t.draw(|f| stats.graph(f, f.area(), 2)).unwrap();
        let b = t.backend().buffer();
        assert_eq!(b[(28, 5)].symbol(), "●");
        assert_eq!(b[(29, 5)].symbol(), " ");
        assert_eq!(b[(30, 1)].symbol(), "●");
        stats.toggle_pause();
        let n = stats.history.len();
        stats.tick(Instant::now(), || panic!("paused stats must not sample"));
        assert_eq!(n, stats.history.len());
        stats.reset();
        assert!(stats.history.is_empty());
    }
}

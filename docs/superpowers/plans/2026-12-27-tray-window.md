# Rewind tray window Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Убирать кнопку Rewind с панели задач при «−» и `Esc`.

**Architecture:** Использовать уже имеющиеся `tray::hide` и `tray::show`
только для отдельной классической консоли. Создавать её скрытой до старта
записи, не передавая Windows Terminal управление новым окном.

**Tech Stack:** Rust, windows 0.58, Win32, tray-icon.

**Spec:** `docs/superpowers/specs/2026-12-27-tray-window-design.md`

## Global Constraints

Без изменения системных настроек, остановки записи или скрытия других окон.
Диагностические команды, помощник обновления и приоритет `Esc` в меню сохраняются.

## Review Focus

- Вкладка Windows Terminal не служит окном для `SW_HIDE`.
- Общая консоль PowerShell не скрывается.
- Дочерний процесс не перезапускает сам себя.
- Автозапуск с `--tray` не показывает подготовленное окно.
- При ошибке создания значка окно остаётся доступным.

---

### Task 1: Собственное окно и безопасный возврат

**Files:** `app/src/main.rs`, `app/src/console.rs`, `app/src/tray.rs`,
`app/src/shell.rs`, `app/src/tui.rs`. Tests: `app/src/console.rs`, `app/src/tray.rs`.

**Interfaces:** `console::owned_window() -> Option<isize>` проверяет класс
`ConsoleWindowClass` и единственный процесс. `console::spawn_owned(to_tray: bool) -> std::io::Result<()>`
передаёт флаг одноразового запуска и `--tray` при необходимости.
`tray::install(ctrl: Arc<Controller>, hwnd: isize) -> bool` подтверждает создание значка.

- [ ] Проверить невидимость отдельной тестовой консоли и условия запуска:
  `assert!(!owned("PseudoConsoleWindow", 1)); assert!(!owned("ConsoleWindowClass", 2));`
  `assert!(owned("ConsoleWindowClass", 1)); assert!(!relaunch(false, true));`
  `assert!(!show_at_start(true, true)); assert!(show_at_start(true, false));`
- [ ] `cargo test --locked -- console:: tray::` из `app/`: воспроизвести сбой.
- [ ] До создания контроллера открыть только текущий EXE через `CreateProcessW`
  с `CREATE_NEW_CONSOLE`, `STARTF_USESHOWWINDOW`, `SW_HIDE` и отдельным аргументом
  вместо наследуемого `RB_CONHOST`. Не передавать стандартные потоки родителя.
- [ ] После создания значка разрешить скрытие; при ошибке вернуть окно и не
  перехватывать минимизацию. Проверить `Esc`, «−» и восстановление без записи.
- [ ] Повторить целевые тесты, `cargo test --locked`, `cargo build --release --locked`,
  `--render` и `git diff --check`. Ожидается код 0 и шесть вкладок.
- [ ] Проверить итоговый diff и зафиксировать изменённые пути в `fix/tray-window`.

# NVENC Timeout Recovery Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Устранить ложный таймаут при медленной записи MP4 и постоянное закрепление резервного кодировщика.
**Architecture:** Ограниченное ожидание событий отдельно от записи; временный резервный путь с повтором через 60 секунд на границе сегмента. Смена backend отделяет эпохи записи.
**Tech Stack:** Rust, Media Foundation, D3D11, NVIDIA.
**Spec:** `docs/superpowers/specs/2026-12-30-nvenc-timeout-design.md`

## Global Constraints

- Не менять установленное приложение, настройки и пользовательский буфер.
- Сохранить аппаратное ускорение, 10-секундные сегменты и проверку кадров.
- Без новых зависимостей, релиза и несвязанного форматирования.
- Все тестовые данные синтетические и изолированные.

## Review Focus

- Устройство не поддерживает постоянный NVENC: резервный путь остаётся доступен.
- Повторная ошибка после cooldown: нет попытки на каждом кадре.
- Медленная запись не скрывает реальное отсутствие событий.
- Смена backend не смешивает несовместимые потоки при сохранении.
- Ошибка открытия файла не превращается в неисправность GPU.

### Task 1: Pump and recovery

**Files:** `app/src/mf/session.rs`, optional `app/src/mf/session/tests.rs`, `app/src/gpu/tests/nvenc.rs`.
**Interfaces:** retain `open/write/drain/abort/using_standard`; add `pub fn generation(&self) -> u64`, increasing only on successful backend transitions (not normal rotation). Initial backend selection is generation zero.

- [x] Add failing tests for delayed output, no-event timeout, two errors, cooldown boundary, unsupported backend, successful drain resetting failures.
- [x] Record focused red test commands and outputs before fixes.
- [x] Implement idle-event budget and temporary fallback, with concise Russian phase and transition diagnostics.
- [x] Add ignored synthetic NVIDIA regression: slow output, forced failure and return, independent decoding, frame/timestamp checks, stable handles after return. Include 2560×1440 HEVC 60 FPS segments.
- [x] Run only focused tests in the lane; record exact commands, exit codes and logs.

### Task 2: Recorder integration and settled verification

**Files:** `app/src/recorder/writer.rs`, `app/src/recorder/writer/tests.rs`.
**Interfaces:** consume `SegmentEncoder::generation()`.

- [x] Add failing test that a backend transition separates epochs; normal rotations do not.
- [x] Update segment metadata and history epoch after successful writer creation when generation changes.
- [x] Review complete diff independently, then reconcile every writer before final checks.
- [x] Run NVIDIA tests serially in isolation, ordinary suite, release build, Clippy, targeted formatting, diff check and rust-analyzer definitions.
- [x] Record limitations and evidence; leave changes local, no publication.

## Verification results

- `cargo test --locked nvenc_ -- --ignored --nocapture --test-threads=1`: 5 passed. Synthetic HEVC 2560×1440/60 FPS after forced failures and return: +4 handles over 128 rotations. Baseline persistent rotations: H.264 −10, HEVC −2.
- `cargo test --locked`: 83 passed, 5 hardware tests ignored (run separately above).
- `cargo build --release --locked`, `cargo clippy --locked --all-targets --all-features --message-format short`, targeted `rustfmt --check`, `git diff --check`: exit 0. Clippy retains 17 baseline warnings; full `cargo fmt --check` retains 203 baseline differences.
- Rust-analyzer: no warning/error diagnostics in session and recorder writer; typed recovery predicate resolves to `VideoError::is_standard_encoder`.
- Independent review accepted the correction separating standard encoder initialization failures from file/muxer failures. Red/green regression confirms recovery is requested for rejected input type even without an opened writer, but not for a missing output directory.
- Logs: `C:/Users/sv_gravity/AppData/Local/Temp/opencode/rewind-timeout-fix/` (`nvenc-final.log`, `suite-final.log`, `build-final.log`, `clippy-final.log`, `round1-*.log`). Final import-only formatting correction verified with `cargo check --locked --all-targets`; behavioral test evidence remains applicable.

Limitations: the original production driver timeout was not reproduced or attributed definitively. Tests use synthetic frames, not a multi-day recording. Unknown standard-writer write errors remain ambiguous; unknown `BeginWriting` errors conservatively do not trigger GPU recovery. Existing installed recording, settings and recoverable buffers were not changed. No release was published.

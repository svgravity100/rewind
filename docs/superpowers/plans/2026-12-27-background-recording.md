# Rewind: фоновая запись — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Уменьшить число выделений памяти и обходов сегментов во время записи.

**Architecture:** Рабочая память принадлежит потоку звука. Писатель ограничивает только частоту расчёта `disk_bytes` по уже имеющемуся `now`.

**Tech Stack:** Rust 2021, Windows x64, Cargo, без новых зависимостей.

**Spec:** [Согласованный подход](../specs/2026-12-27-background-recording-design.md)

## Global Constraints

Не менять FPS, качество, настройки, дорожки, формат, границы клипов и владение PCM.
Команды из `app/`. В проекте нет Git, коммиты не создаются.

## Review Focus

Тишина после сигнала; укороченный блок; рост после сокращения; первый замер в 0 мс; большой скачок времени без серии запоздалых обновлений.

### Task 1: Память аудиопотока

**Files:** `app/src/audio.rs` (код и тесты).
**Interfaces:** `fn reset_samples(buffer: &mut Vec<f32>, frames: usize)`.

- [x] Тест `reset_samples_reuses_silent_stereo`: для 960, 480, 960 кадров после заполнения сигналом проверять `assert_eq!(buffer.len(), frames * 2)`, `assert!(buffer.iter().all(|&s| s == 0.0))` и сохранение ёмкости.
- [x] Изолированно через `rustc --test` воспроизвести ошибку отсутствующей функции и смену адреса при прежнем выделении памяти.
- [x] Вынести три вектора из цикла `run`, сбрасывать через `clear` и `resize` перед `take`. Повторить тест через Cargo до PASS.
- [x] После рецензии: проверить сброс избыточной ёмкости при возврате к обычным блокам после паузы (`reset_samples_releases_spike_after_pause`).

### Task 2: Период расчёта размера

**Files:** `app/src/recorder.rs` (код и тесты).
**Interfaces:** `fn disk_update_due(now_ms: u64, next_ms: &mut u64) -> bool`.

- [x] Тест `disk_update_cadence`: начиная с `next_ms = 0`, для `[0, 0, 249, 250, 5000, 5001]` проверять `assert_eq!(due, [true, false, false, true, true, false])`.
- [x] `cargo test --locked disk_update_cadence` — сначала ошибка отсутствующей функции.
- [x] Ограничить только суммирование и публикацию байтов, назначая следующий срок через 250 мс от текущего. Повторить тест до PASS.

### Проверка

- [x] В изолированном тесте 3000 блоков по 960 кадров: выделения трёх векторов 9000 → 3. За 60 с модельного времени при шаге 5 мс: обходы 360 сегментов 12000 → 240. Это не измерение общей загрузки CPU.
- [x] `cargo test --locked`: 12/12. `cargo clippy --locked --all-targets --all-features`: исходные предупреждения без новых. `cargo fmt --check`: исходные расхождения, без новых.
- [x] `rust-anything app replay`: 4/4 сравнений PCM и пиков в изолированном тесте. `rust-analyzer` через LSP разрешил оба вызова в рабочем коде.

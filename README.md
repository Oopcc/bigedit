# ⚡ BigEdit — blazing-fast text editor for huge files

Open, search, edit and save **30 GB, 100 GB or bigger** text / SQL / log files instantly.
Written in Rust. No loading screen: the file is memory-mapped, edits go into a piece table, search runs on all CPU cores.

> 🇷🇺 Русская версия — ниже.

## Why it is fast

| What | How |
|---|---|
| Open any file | `mmap` — nothing is read into RAM, the OS pages data in on demand |
| Edit | piece table — the original file is never rewritten until you press Save; undo/redo are almost free |
| Line numbers / Go to line | block index of newlines (one entry per 64 KB, ~13 MB for 100 GB), built in the background |
| Search | parallel 16 MB windows (`rayon`), `memchr`/`regex` engines, results stream in |
| Render | only visible rows are decoded; scrolling is by byte offset |

Measured on a 472 MB SQL dump, **1 vCPU**, warm cache: open **10 µs**, line index **47 ms**, jump to line 1 000 000 **79 µs**, find all (1 600 matches) **33 ms**.
On disk-bound cold files, speed is limited by your drive.

## Features

- Find / Replace: plain text, case sensitive, whole word, **regex** (`$1`, `${name}`, `\n`, `\t` in replacement)
- Find all with a clickable results list, Replace one / Replace all (with cancel and progress)
- Go to line, `@byte-offset` or `0xHEX`
- Full undo / redo, typing is grouped
- Save runs in the background through a temp file (needs free disk space ≈ file size)
- CRLF / LF detected automatically, invalid UTF-8 shown as `�` (never crashes)
- Hotkeys work on **any keyboard layout** (Russian, etc.)
- Drag & drop a file into the window

| Keys | |
|---|---|
| Ctrl+O / Ctrl+S / Ctrl+Shift+S | open / save / save as |
| Ctrl+F / Ctrl+H | find / replace |
| F3 / Shift+F3 | next / previous |
| Ctrl+G | go to line / `@offset` / `0xHEX` |
| Ctrl+Z / Ctrl+Y | undo / redo |

## Download

Ready-made binaries (Windows, Linux, macOS) are built by GitHub Actions: see **Releases** or the **Actions** tab → latest run → *Artifacts*.

## Build from source

Rust 1.80+ is required (on Windows also *Visual Studio Build Tools* with “Desktop development with C++”).

```
cargo build --release -p bigedit
```

Result: `target/release/bigedit` (`bigedit.exe` on Windows). Run: `bigedit [file]`.

Tests: `cargo test --release -p bigedit-core`
Benchmark: `cargo run --release -p bigedit-core --example bench -- path/to/huge.sql needle`

## Layout

```
core/   engine: mmap, piece table, line index, search/replace (no UI, tested)
ui/     egui/eframe interface
vendor/egui-winit/   egui-winit 0.27.2 with a one-line patch (see below)
```

`vendor/egui-winit` fixes shortcuts on non-Latin layouts: stock egui drops key events when the
layout produces a non-Latin letter, so Ctrl+F/C/V/Z never arrived. The patch falls back to the physical key.
Original license (MIT / Apache-2.0) is kept in that folder.

## Limitations (v0.1)

UTF-8 only, one file at a time, no word wrap / CSV mode / hex view / macros yet.
Undo history is cleared after Save. Replace-all keeps edits in memory (limit 30 M matches).
Do not modify the opened file from another program while it is open.

## License

MIT

---

# 🇷🇺 BigEdit — очень быстрый редактор огромных файлов

Открывает, ищет, правит и сохраняет текстовые / SQL / лог-файлы на **30, 100 и больше ГБ** мгновенно.
Rust, без экрана загрузки: файл отображается в память (`mmap`), правки хранятся отдельно (piece table), поиск идёт на всех ядрах.

**Скачать:** вкладка **Releases** (или Actions → последний запуск → Artifacts) — готовые сборки под Windows, Linux, macOS.

**Собрать самому:** нужен Rust 1.80+ (на Windows ещё *Visual Studio Build Tools* → «Разработка классических приложений на C++»):

```
cargo build --release -p bigedit
```

Файл: `target\release\bigedit.exe`. Запуск: `bigedit.exe файл.sql` или перетащить файл в окно.

**Возможности:** поиск и замена (текст, регистр, целое слово, regex), «найти всё» со списком, переход к строке / `@смещение` / `0xHEX`, undo/redo, фоновое сохранение с прогрессом, горячие клавиши на любой раскладке.

**Ограничения v0.1:** только UTF-8, один файл, без переноса строк, CSV и hex-режима. После сохранения история undo сбрасывается.

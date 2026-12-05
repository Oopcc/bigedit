#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
//! BigEdit — редактор огромных текстовых файлов (UI на egui).
use bigedit_core::search::{find_all, find_next, find_prev, replace_matches, replace_one};
use bigedit_core::*;
use eframe::egui::{self, Align2, Color32, Event, FontId, Key, Modifiers, Pos2, Rect, Sense, Vec2};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread;

const LINE_CAP: u64 = 8 << 20;
const MAX_COPY: u64 = 64 << 20;
const MAX_REPLACE: usize = 30_000_000;
const MAX_RESULTS: usize = 2_000_000;

// ---------- отображаемые ячейки ----------

#[derive(Clone, Copy)]
struct Cell {
    ch: char,
    boff: u32,
    cont: bool,
}

fn push_char(cells: &mut Vec<Cell>, ch: char, boff: usize, tab: usize) {
    if ch == '\t' {
        let n = tab - cells.len() % tab;
        cells.push(Cell { ch: ' ', boff: boff as u32, cont: false });
        for _ in 1..n {
            cells.push(Cell { ch: ' ', boff: boff as u32 + 1, cont: true });
        }
    } else if ch.is_control() {
        cells.push(Cell { ch: '·', boff: boff as u32, cont: false });
    } else {
        cells.push(Cell { ch, boff: boff as u32, cont: false });
    }
}

fn decode(bytes: &[u8], tab: usize) -> Vec<Cell> {
    let mut cells = Vec::with_capacity(bytes.len().min(1 << 16));
    let mut i = 0;
    while i < bytes.len() {
        let rest = &bytes[i..];
        let (good, bad) = match std::str::from_utf8(rest) {
            Ok(s) => (s, false),
            Err(e) => (std::str::from_utf8(&rest[..e.valid_up_to()]).unwrap(), true),
        };
        for (bi, ch) in good.char_indices() {
            push_char(&mut cells, ch, i + bi, tab);
        }
        i += good.len();
        if bad {
            cells.push(Cell { ch: '\u{FFFD}', boff: i as u32, cont: false });
            i += 1;
        } else {
            break;
        }
    }
    cells
}

fn col_of_byte(cells: &[Cell], rel: usize) -> usize {
    cells.iter().position(|c| !c.cont && c.boff as usize >= rel).unwrap_or(cells.len())
}

fn byte_at_col(cells: &[Cell], col: usize, line_len: usize) -> usize {
    cells.get(col).map(|c| c.boff as usize).unwrap_or(line_len)
}

struct Row {
    start: u64,
    end: u64,
    next: Option<u64>,
    cells: Vec<Cell>,
}

// ---------- фоновые задачи ----------

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Next,
    Prev,
    All,
    ReplaceAll,
}

enum Res {
    Found(Option<Match>, bool),
    All(Vec<Match>),
    Repl(Vec<Match>),
}

struct Job {
    rx: Receiver<Res>,
    cancel: Arc<AtomicBool>,
    progress: Arc<AtomicU64>,
    total: u64,
    label: &'static str,
    matcher: Arc<Matcher>,
    rep: Replacement,
}

enum Pending {
    Open(PathBuf),
    Quit,
}

struct App {
    doc: Doc,
    top: u64,
    hcol: usize,
    scroll_acc: f32,
    caret: u64,
    anchor: u64,
    want_col: Option<usize>,
    reveal: Option<u64>,
    eol: &'static str,
    font_size: f32,
    show_lines: bool,
    tab: usize,
    gen: u64,
    top_line_cache: (u64, u64, Option<u64>),
    caret_cache: (u64, u64, Option<u64>, usize),
    index: Option<IndexJob>,
    save: Option<SaveJob>,
    job: Option<Job>,
    find_open: bool,
    replace_open: bool,
    focus_find: bool,
    query: String,
    repl: String,
    o_regex: bool,
    o_case: bool,
    o_word: bool,
    matcher: Option<(Query, Arc<Matcher>)>,
    results: Vec<Match>,
    show_results: bool,
    current: Option<Match>,
    goto_open: bool,
    goto_text: String,
    focus_goto: bool,
    prompt: Option<(bool, String)>,
    pending: Option<Pending>,
    allow_close: bool,
    status: String,
    last_title: String,
}

fn fmt_size(n: u64) -> String {
    const U: [&str; 5] = ["Б", "КБ", "МБ", "ГБ", "ТБ"];
    let (mut v, mut i) = (n as f64, 0);
    while v >= 1024.0 && i < 4 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{n} Б") } else { format!("{v:.2} {}", U[i]) }
}

fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    for (i, p) in [
        "C:/Windows/Fonts/msyh.ttc",
        "C:/Windows/Fonts/YuGothR.ttc",
        "C:/Windows/Fonts/malgun.ttf",
        "C:/Windows/Fonts/seguisym.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    ]
    .iter()
    .enumerate()
    {
        if let Ok(bytes) = std::fs::read(p) {
            let name = format!("fallback{i}");
            fonts.font_data.insert(name.clone(), egui::FontData::from_owned(bytes));
            for fam in [egui::FontFamily::Monospace, egui::FontFamily::Proportional] {
                fonts.families.entry(fam).or_default().push(name.clone());
            }
        }
    }
    ctx.set_fonts(fonts);
}

#[cfg(windows)]
fn pick_open() -> Option<PathBuf> {
    rfd::FileDialog::new().pick_file()
}
#[cfg(windows)]
fn pick_save(name: &str) -> Option<PathBuf> {
    rfd::FileDialog::new().set_file_name(name).save_file()
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, path: Option<PathBuf>) -> App {
        setup_fonts(&cc.egui_ctx);
        let mut app = App {
            doc: Doc::new(),
            top: 0,
            hcol: 0,
            scroll_acc: 0.0,
            caret: 0,
            anchor: 0,
            want_col: None,
            reveal: None,
            eol: "\n",
            font_size: 14.0,
            show_lines: true,
            tab: 4,
            gen: 0,
            top_line_cache: (u64::MAX, 0, None),
            caret_cache: (u64::MAX, 0, None, 0),
            index: None,
            save: None,
            job: None,
            find_open: false,
            replace_open: false,
            focus_find: false,
            query: String::new(),
            repl: String::new(),
            o_regex: false,
            o_case: false,
            o_word: false,
            matcher: None,
            results: Vec::new(),
            show_results: false,
            current: None,
            goto_open: false,
            goto_text: String::new(),
            focus_goto: false,
            prompt: None,
            pending: None,
            allow_close: false,
            status: "Ctrl+O — открыть файл, или перетащите его в окно".into(),
            last_title: String::new(),
        };
        if let Some(p) = path {
            app.open_path(p);
        }
        app
    }

    fn busy(&self) -> bool {
        self.job.is_some() || self.save.is_some()
    }

    // ---------- файлы ----------

    fn open_path(&mut self, p: PathBuf) {
        match Doc::open(&p) {
            Ok(d) => {
                self.cancel_jobs();
                self.doc = d;
                self.top = 0;
                self.hcol = 0;
                self.caret = 0;
                self.anchor = 0;
                self.results.clear();
                self.current = None;
                self.gen += 1;
                let head = self.doc.read(0, 1 << 16);
                self.eol = if head.windows(2).any(|w| w == b"\r\n") { "\r\n" } else { "\n" };
                self.index = self.doc.spawn_index();
                self.status = format!("Открыт {} ({})", p.display(), fmt_size(self.doc.len()));
            }
            Err(e) => self.status = format!("Не удалось открыть: {e}"),
        }
    }

    fn cancel_jobs(&mut self) {
        if let Some(j) = self.job.take() {
            j.cancel.store(true, Relaxed);
        }
    }

    fn ask_open(&mut self) {
        #[cfg(windows)]
        {
            if let Some(p) = pick_open() {
                self.request_open(p);
            }
        }
        #[cfg(not(windows))]
        {
            self.prompt = Some((false, String::new()));
        }
    }

    fn request_open(&mut self, p: PathBuf) {
        if self.doc.dirty {
            self.pending = Some(Pending::Open(p));
        } else {
            self.open_path(p);
        }
    }

    fn ask_save_as(&mut self) {
        #[cfg(windows)]
        {
            let name = self.doc.path.as_ref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if let Some(p) = pick_save(&name) {
                self.start_save(p);
            }
        }
        #[cfg(not(windows))]
        {
            let t = self.doc.path.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
            self.prompt = Some((true, t));
        }
    }

    fn save_current(&mut self) {
        match self.doc.path.clone() {
            Some(p) => self.start_save(p),
            None => self.ask_save_as(),
        }
    }

    fn start_save(&mut self, p: PathBuf) {
        if self.busy() {
            return;
        }
        match self.doc.spawn_save(&p) {
            Ok(j) => self.save = Some(j),
            Err(e) => self.status = format!("Ошибка сохранения: {e}"),
        }
    }

    // ---------- опрос задач ----------

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(ix) = self.index.take() {
            match ix.rx.try_recv() {
                Ok(Some(i)) => {
                    self.doc.set_index(i);
                    self.gen += 1;
                    ctx.request_repaint();
                }
                Ok(None) | Err(TryRecvError::Disconnected) => {}
                Err(TryRecvError::Empty) => {
                    self.index = Some(ix);
                    ctx.request_repaint_after(std::time::Duration::from_millis(100));
                }
            }
        }
        if let Some(sj) = self.save.take() {
            if sj.is_finished() {
                match self.doc.finish_save(sj) {
                    Ok(()) => {
                        self.caret = self.caret.min(self.doc.len());
                        self.anchor = self.anchor.min(self.doc.len());
                        self.gen += 1;
                        self.index = self.doc.spawn_index();
                        self.status = "Сохранено".into();
                    }
                    Err(e) => self.status = format!("Ошибка сохранения: {e}"),
                }
                ctx.request_repaint();
            } else {
                self.save = Some(sj);
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
            }
        }
        if let Some(job) = self.job.take() {
            match job.rx.try_recv() {
                Ok(res) => {
                    self.finish_job(job, res);
                    ctx.request_repaint();
                }
                Err(TryRecvError::Empty) => {
                    self.job = Some(job);
                    ctx.request_repaint_after(std::time::Duration::from_millis(50));
                }
                Err(TryRecvError::Disconnected) => self.status = "Поиск прерван".into(),
            }
        }
    }

    fn finish_job(&mut self, job: Job, res: Res) {
        match res {
            Res::Found(Some(m), wrapped) => {
                self.anchor = m.start;
                self.caret = m.start + m.len;
                self.current = Some(m);
                self.reveal = Some(m.start);
                self.doc.break_run();
                self.status = if wrapped { "Поиск начат сначала".into() } else { String::new() };
            }
            Res::Found(None, _) => self.status = "Не найдено".into(),
            Res::All(v) => {
                self.status = format!("Найдено: {}{}", v.len(), if v.len() >= MAX_RESULTS { "+ (лимит)" } else { "" });
                self.results = v;
                self.show_results = true;
            }
            Res::Repl(v) => {
                if job.cancel.load(Relaxed) {
                    self.status = "Отменено".into();
                } else if v.len() > MAX_REPLACE {
                    self.status = format!("Больше {MAX_REPLACE} совпадений — сузьте запрос");
                } else {
                    let n = replace_matches(&mut self.doc, &job.matcher, &job.rep, &v);
                    self.after_edit();
                    self.status = format!("Заменено: {n}");
                }
            }
        }
    }

    fn after_edit(&mut self) {
        self.gen += 1;
        self.results.clear();
        self.current = None;
        let len = self.doc.len();
        self.caret = self.caret.min(len);
        self.anchor = self.anchor.min(len);
        self.top = self.top.min(len);
        self.top = self.doc.line_start(self.top, LINE_CAP);
    }

    // ---------- поиск ----------

    fn query_struct(&self) -> Query {
        Query { pattern: self.query.clone(), regex: self.o_regex, case: self.o_case, word: self.o_word }
    }

    fn get_matcher(&mut self) -> Option<Arc<Matcher>> {
        let q = self.query_struct();
        if let Some((cq, m)) = &self.matcher {
            if *cq == q {
                return Some(m.clone());
            }
        }
        match Matcher::compile(&q) {
            Ok(m) => {
                let m = Arc::new(m);
                self.matcher = Some((q, m.clone()));
                Some(m)
            }
            Err(e) => {
                self.status = format!("Запрос: {e}");
                None
            }
        }
    }

    fn start_search(&mut self, kind: Kind) {
        if self.busy() {
            return;
        }
        let Some(m) = self.get_matcher() else { return };
        let snap = self.doc.snapshot();
        let (a, b) = self.sel();
        let total = snap.len();
        let (cancel, progress) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicU64::new(0)));
        let (tx, rx) = channel();
        let (c2, p2, m2) = (cancel.clone(), progress.clone(), m.clone());
        thread::spawn(move || {
            let r = match kind {
                Kind::Next => {
                    let mut r = find_next(&snap, &m2, b, &c2, &p2);
                    let mut wrapped = false;
                    if r.is_none() && b > 0 && !c2.load(Relaxed) {
                        p2.store(0, Relaxed);
                        r = find_next(&snap, &m2, 0, &c2, &p2);
                        wrapped = true;
                    }
                    Res::Found(r, wrapped)
                }
                Kind::Prev => {
                    let mut r = find_prev(&snap, &m2, a, &c2, &p2);
                    let mut wrapped = false;
                    if r.is_none() && a < snap.len() && !c2.load(Relaxed) {
                        p2.store(0, Relaxed);
                        r = find_prev(&snap, &m2, snap.len(), &c2, &p2);
                        wrapped = true;
                    }
                    Res::Found(r, wrapped)
                }
                Kind::All => Res::All(find_all(&snap, &m2, &c2, &p2, MAX_RESULTS)),
                Kind::ReplaceAll => Res::Repl(find_all(&snap, &m2, &c2, &p2, MAX_REPLACE + 1)),
            };
            let _ = tx.send(r);
        });
        let label = match kind {
            Kind::Next | Kind::Prev => "Поиск",
            Kind::All => "Найти всё",
            Kind::ReplaceAll => "Замена",
        };
        let rep = Replacement { text: self.repl.clone(), expand: self.o_regex };
        self.job = Some(Job { rx, cancel, progress, total, label, matcher: m, rep });
    }

    fn replace_current(&mut self) {
        if self.busy() {
            return;
        }
        let Some(m) = self.get_matcher() else { return };
        let sel = self.sel();
        if let Some(c) = self.current {
            if sel == (c.start, c.start + c.len) {
                let rep = Replacement { text: self.repl.clone(), expand: self.o_regex };
                let end = replace_one(&mut self.doc, &m, c, &rep);
                self.after_edit();
                self.caret = end;
                self.anchor = end;
            }
        }
        self.start_search(Kind::Next);
    }

    // ---------- курсор и правки ----------

    fn sel(&self) -> (u64, u64) {
        (self.caret.min(self.anchor), self.caret.max(self.anchor))
    }

    fn move_to(&mut self, off: u64, extend: bool) {
        self.caret = off.min(self.doc.len());
        if !extend {
            self.anchor = self.caret;
        }
        self.doc.break_run();
        self.reveal = Some(self.caret);
    }

    fn prev_boundary(&self, off: u64) -> u64 {
        if off == 0 {
            return 0;
        }
        let s = off.saturating_sub(4);
        let b = self.doc.read(s, (off - s) as usize);
        let mut i = b.len() - 1;
        while i > 0 && (b[i] & 0xC0) == 0x80 {
            i -= 1;
        }
        let mut p = s + i as u64;
        if b[i] == b'\n' && i > 0 && b[i - 1] == b'\r' {
            p -= 1;
        }
        p
    }

    fn next_boundary(&self, off: u64) -> u64 {
        let b = self.doc.read(off, 4);
        if b.is_empty() {
            return off;
        }
        if b[0] == b'\r' && b.get(1) == Some(&b'\n') {
            return off + 2;
        }
        let n = match b[0] {
            0xC0..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xFF => 4,
            _ => 1,
        };
        off + n.min(b.len()) as u64
    }

    fn word_class(c: u8) -> u8 {
        if c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80 { 1 } else if c.is_ascii_whitespace() { 0 } else { 2 }
    }

    fn word_left(&self, off: u64) -> u64 {
        let s = off.saturating_sub(256);
        let b = self.doc.read(s, (off - s) as usize);
        let mut i = b.len();
        while i > 0 && Self::word_class(b[i - 1]) == 0 {
            i -= 1;
        }
        if i > 0 {
            let c = Self::word_class(b[i - 1]);
            while i > 0 && Self::word_class(b[i - 1]) == c {
                i -= 1;
            }
        }
        s + i as u64
    }

    fn word_right(&self, off: u64) -> u64 {
        let b = self.doc.read(off, 256);
        let mut i = 0;
        if i < b.len() {
            let c = Self::word_class(b[i]);
            if c != 0 {
                while i < b.len() && Self::word_class(b[i]) == c {
                    i += 1;
                }
            }
        }
        while i < b.len() && Self::word_class(b[i]) == 0 {
            i += 1;
        }
        off + i as u64
    }

    fn col_of(&self, off: u64) -> usize {
        let ls = self.doc.line_start(off, LINE_CAP);
        let n = (off - ls).min(4 << 20) as usize;
        decode(&self.doc.read(ls, n), self.tab).len()
    }

    fn caret_at(&self, ls: u64, col: usize) -> u64 {
        let (bytes, end, _) = self.doc.line_at(ls, (col + 1) * 4 + 8);
        let cells = decode(&bytes, self.tab);
        let rel = byte_at_col(&cells, col, bytes.len());
        (ls + rel as u64).min(end)
    }

    fn move_vert(&mut self, lines: i64, extend: bool) {
        let col = self.want_col.unwrap_or_else(|| self.col_of(self.caret));
        let mut ls = self.doc.line_start(self.caret, LINE_CAP);
        let mut hit_edge = false;
        for _ in 0..lines.unsigned_abs() {
            if lines > 0 {
                match self.doc.next_line_start(ls, LINE_CAP) {
                    Some(n) => ls = n,
                    None => {
                        hit_edge = true;
                        break;
                    }
                }
            } else if ls == 0 {
                hit_edge = true;
                break;
            } else {
                ls = self.doc.line_start(ls - 1, LINE_CAP);
            }
        }
        let target = if hit_edge && lines > 0 && self.doc.next_line_start(ls, LINE_CAP).is_none() && lines.abs() == 1 {
            self.doc.len()
        } else if hit_edge && lines < 0 && ls == 0 && lines.abs() == 1 {
            0
        } else {
            self.caret_at(ls, col)
        };
        self.move_to(target, extend);
        self.want_col = Some(col);
    }

    fn line_end(&self, ls: u64) -> u64 {
        self.doc.line_at(ls, 1 << 20).1
    }

    fn edit(&mut self, off: u64, del: u64, ins: &[u8]) {
        self.doc.replace(off, del, ins);
        self.gen += 1;
        self.results.clear();
        self.current = None;
        self.reveal = Some(self.caret);
        self.want_col = None;
    }

    fn replace_sel(&mut self, ins: &[u8]) {
        let (a, b) = self.sel();
        self.edit(a, b - a, ins);
        self.caret = a + ins.len() as u64;
        self.anchor = self.caret;
        self.reveal = Some(self.caret);
    }

    fn do_undo(&mut self, redo: bool) {
        let r = if redo { self.doc.redo() } else { self.doc.undo() };
        if let Some(at) = r {
            self.after_edit();
            self.caret = at.min(self.doc.len());
            self.anchor = self.caret;
            self.reveal = Some(self.caret);
        }
    }

    fn copy(&mut self, ctx: &egui::Context, cut: bool) {
        let (a, b) = self.sel();
        if a == b {
            return;
        }
        if b - a > MAX_COPY {
            self.status = format!("Выделение больше {} — копирование отменено", fmt_size(MAX_COPY));
            return;
        }
        let text = String::from_utf8_lossy(&self.doc.read(a, (b - a) as usize)).into_owned();
        ctx.copy_text(text);
        if cut && !self.busy() {
            self.replace_sel(&[]);
        }
    }

    fn key(&mut self, key: Key, m: Modifiers, nrows: usize) {
        let (shift, ctrl) = (m.shift, m.command);
        let sel = self.sel();
        match key {
            Key::Enter => {
                let e = self.eol;
                self.replace_sel(e.as_bytes())
            }
            Key::Tab => self.replace_sel(b"\t"),
            Key::Backspace => {
                if sel.0 != sel.1 {
                    self.replace_sel(&[]);
                } else if self.caret > 0 {
                    let p = self.prev_boundary(self.caret);
                    self.caret = p;
                    self.anchor = p;
                    self.edit(p, sel.0 - p, &[]);
                    self.caret = p;
                }
            }
            Key::Delete => {
                if sel.0 != sel.1 {
                    self.replace_sel(&[]);
                } else if self.caret < self.doc.len() {
                    let n = self.next_boundary(self.caret);
                    self.edit(self.caret, n - self.caret, &[]);
                }
            }
            Key::ArrowLeft => {
                let t = if ctrl { self.word_left(self.caret) } else if sel.0 != sel.1 && !shift { sel.0 } else { self.prev_boundary(self.caret) };
                self.move_to(t, shift);
                self.want_col = None;
            }
            Key::ArrowRight => {
                let t = if ctrl { self.word_right(self.caret) } else if sel.0 != sel.1 && !shift { sel.1 } else { self.next_boundary(self.caret) };
                self.move_to(t, shift);
                self.want_col = None;
            }
            Key::ArrowUp => self.move_vert(-1, shift),
            Key::ArrowDown => self.move_vert(1, shift),
            Key::PageUp => self.move_vert(-(nrows.max(2) as i64 - 1), shift),
            Key::PageDown => self.move_vert(nrows.max(2) as i64 - 1, shift),
            Key::Home => {
                let t = if ctrl { 0 } else { self.doc.line_start(self.caret, LINE_CAP) };
                self.move_to(t, shift);
                self.want_col = None;
            }
            Key::End => {
                let t = if ctrl { self.doc.len() } else { self.line_end(self.doc.line_start(self.caret, LINE_CAP)) };
                self.move_to(t, shift);
                self.want_col = None;
            }
            Key::A if ctrl => {
                self.anchor = 0;
                self.caret = self.doc.len();
            }
            Key::Z if ctrl => self.do_undo(shift),
            Key::Y if ctrl => self.do_undo(true),
            _ => {}
        }
    }

    fn handle_keys(&mut self, ctx: &egui::Context, nrows: usize) {
        let events = ctx.input(|i| i.events.clone());
        let can_edit = !self.busy();
        for ev in events {
            match ev {
                Event::Text(s) if can_edit => {
                    let s: String = s.chars().filter(|c| !c.is_control()).collect();
                    if !s.is_empty() {
                        self.replace_sel(s.as_bytes());
                    }
                }
                Event::Paste(s) if can_edit => {
                    let s = if self.eol == "\r\n" { s.replace("\r\n", "\n").replace('\n', "\r\n") } else { s };
                    self.replace_sel(s.as_bytes());
                }
                Event::Copy => self.copy(ctx, false),
                Event::Cut if can_edit => self.copy(ctx, true),
                Event::Key { key, pressed: true, modifiers, .. } => {
                    let editing = matches!(key, Key::Enter | Key::Tab | Key::Backspace | Key::Delete)
                        || (modifiers.command && matches!(key, Key::Z | Key::Y));
                    if can_edit || !editing {
                        self.key(key, modifiers, nrows);
                    }
                }
                _ => {}
            }
        }
    }

    // ---------- прокрутка ----------

    fn scroll_lines(&mut self, n: i64) {
        for _ in 0..n.unsigned_abs().min(100_000) {
            if n > 0 {
                match self.doc.next_line_start(self.top, LINE_CAP) {
                    Some(t) => self.top = t,
                    None => break,
                }
            } else if self.top == 0 {
                break;
            } else {
                self.top = self.doc.line_start(self.top - 1, LINE_CAP);
            }
        }
    }

    fn ensure_visible(&mut self, off: u64, nrows: usize, cols: usize) {
        let ls = self.doc.line_start(off, LINE_CAP);
        if ls < self.top {
            self.top = ls;
        } else {
            let mut o = self.top;
            let mut found = o == ls;
            for _ in 0..nrows.saturating_sub(1) {
                if found {
                    break;
                }
                match self.doc.next_line_start(o, LINE_CAP) {
                    Some(n) => o = n,
                    None => break,
                }
                found = o == ls;
            }
            if !found {
                let mut t = ls;
                for _ in 0..nrows.saturating_sub(2) {
                    if t == 0 {
                        break;
                    }
                    t = self.doc.line_start(t - 1, LINE_CAP);
                }
                self.top = t;
            }
        }
        let col = self.col_of(off);
        if col < self.hcol {
            self.hcol = col.saturating_sub(4);
        } else if col + 1 > self.hcol + cols {
            self.hcol = (col + 5).saturating_sub(cols);
        }
        self.hcol = self.hcol.min(200_000);
    }

    // ---------- редактор ----------

    fn editor(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let font = FontId::monospace(self.font_size);
        let (cw, lh) = ctx.fonts(|f| (f.glyph_width(&font, 'M'), f.row_height(&font)));
        let avail = ui.available_rect_before_wrap();
        let sb_w = 14.0;
        let digits = self.doc.total_lines().map(|n| n.to_string().len()).unwrap_or(8).max(3);
        let gutter = if self.show_lines { (digits + 2) as f32 * cw } else { 0.0 };
        let text_rect = Rect::from_min_max(Pos2::new(avail.left() + gutter, avail.top()), Pos2::new(avail.right() - sb_w, avail.bottom()));
        let gutter_rect = Rect::from_min_max(avail.left_top(), Pos2::new(avail.left() + gutter, avail.bottom()));
        let bar_rect = Rect::from_min_max(Pos2::new(avail.right() - sb_w, avail.top()), avail.right_bottom());
        let nrows_full = ((text_rect.height() / lh).floor() as usize).max(1);
        let nrows = nrows_full + 1;
        let cols_full = ((text_rect.width() / cw).floor() as usize).max(1);
        let cols = cols_full + 1;

        let id = egui::Id::new("editor");
        let resp = ui.interact(text_rect, id, Sense::click_and_drag());
        if resp.hovered() {
            ctx.set_cursor_icon(egui::CursorIcon::Text);
        }
        let pressed = ctx.input(|i| i.pointer.primary_pressed()) && resp.hovered();
        if pressed {
            ctx.memory_mut(|m| m.request_focus(id));
        }
        let has_focus = ctx.memory(|m| m.has_focus(id));
        if has_focus {
            ctx.memory_mut(|m| {
                m.set_focus_lock_filter(id, egui::EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: false })
            });
            self.handle_keys(&ctx, nrows_full);
        }

        // колесо мыши
        if resp.hovered() {
            let mut d = ctx.input(|i| i.raw_scroll_delta);
            let shift = ctx.input(|i| i.modifiers.shift);
            if shift && d.x == 0.0 {
                d = Vec2::new(d.y, 0.0);
            }
            self.scroll_acc += -d.y / lh;
            let n = self.scroll_acc.trunc() as i64;
            if n != 0 {
                self.scroll_acc -= n as f32;
                self.scroll_lines(n);
            }
            if d.x != 0.0 {
                self.hcol = (self.hcol as f32 - d.x / cw).clamp(0.0, 200_000.0) as usize;
            }
        }
        if let Some(off) = self.reveal.take() {
            self.ensure_visible(off, nrows_full, cols_full);
        }

        // строки
        let mut rows: Vec<Row> = Vec::with_capacity(nrows);
        let mut o = self.top;
        let cap = ((self.hcol + cols) * 4 + 64).min(LINE_CAP as usize);
        for _ in 0..nrows {
            let (bytes, end, mut next) = self.doc.line_at(o, cap);
            if next == Some(end) {
                next = self.doc.next_line_start(end, LINE_CAP);
            }
            let cells = decode(&bytes, self.tab);
            rows.push(Row { start: o, end, next, cells });
            match next {
                Some(n) => o = n,
                None => break,
            }
        }

        // мышь
        if let Some(pos) = resp.interact_pointer_pos() {
            if pressed || resp.dragged() {
                let ri = (((pos.y - text_rect.top()) / lh).floor().max(0.0) as usize).min(rows.len() - 1);
                let col = ((pos.x - text_rect.left()) / cw + 0.5).floor().max(0.0) as usize + self.hcol;
                let row = &rows[ri];
                let rel = byte_at_col(&row.cells, col, (row.end - row.start) as usize);
                let off = (row.start + rel as u64).min(row.end);
                let shift = ctx.input(|i| i.modifiers.shift);
                self.caret = off;
                if pressed && !shift {
                    self.anchor = off;
                }
                self.doc.break_run();
                self.want_col = None;
                if resp.dragged() {
                    if pos.y > text_rect.bottom() {
                        self.scroll_lines(1);
                        ctx.request_repaint();
                    } else if pos.y < text_rect.top() {
                        self.scroll_lines(-1);
                        ctx.request_repaint();
                    }
                }
            }
            if resp.double_clicked() {
                let a = self.word_left(self.caret);
                let b = self.word_right(a);
                self.anchor = a;
                self.caret = b.min(self.doc.len());
            }
        }

        // рисование
        let vis = ui.visuals().clone();
        let bg = vis.extreme_bg_color;
        let fg = vis.text_color();
        let sel_col = Color32::from_rgba_unmultiplied(70, 120, 200, 130);
        let match_col = Color32::from_rgba_unmultiplied(220, 180, 50, 90);
        let cur_col = Color32::from_rgba_unmultiplied(240, 140, 40, 150);
        let painter = ui.painter_at(text_rect);
        painter.rect_filled(text_rect, 0.0, bg);
        let sel = self.sel();
        let cur = self.current;
        let hc = self.hcol;
        let col_x = |c: usize| text_rect.left() + (c as f32 - hc as f32) * cw;
        for (i, row) in rows.iter().enumerate() {
            let y = text_rect.top() + i as f32 * lh;
            let len = (row.end - row.start) as usize;
            let has_eol = matches!(row.next, Some(n) if n > row.end);
            let band = |a: u64, b: u64, color: Color32| {
                if b <= row.start && !(a == b) || a > row.end {
                    return;
                }
                let ra = (a.max(row.start) - row.start) as usize;
                let rb = (b.min(row.end) - row.start) as usize;
                let ca = col_of_byte(&row.cells, ra);
                let mut cb = col_of_byte(&row.cells, rb.min(len));
                if b > row.end && has_eol {
                    cb += 1;
                }
                if cb > ca {
                    painter.rect_filled(Rect::from_min_max(Pos2::new(col_x(ca), y), Pos2::new(col_x(cb), y + lh)), 0.0, color);
                }
            };
            // совпадения из «Найти всё»
            if !self.results.is_empty() {
                let mut k = self.results.partition_point(|m| m.start + m.len < row.start);
                while k < self.results.len() && self.results[k].start <= row.end {
                    let m = self.results[k];
                    band(m.start, m.start + m.len, match_col);
                    k += 1;
                }
            }
            if let Some(c) = cur {
                if sel != (c.start, c.start + c.len) {
                    band(c.start, c.start + c.len, cur_col);
                }
            }
            if sel.1 > sel.0 && sel.0 <= row.end && sel.1 > row.start {
                band(sel.0, sel.1, sel_col);
            } else if sel.1 > sel.0 && sel.0 == row.end + 0 && sel.1 > row.end && has_eol {
                band(sel.0, sel.1, sel_col);
            }
            let s = hc.min(row.cells.len());
            let e = (hc + cols).min(row.cells.len());
            if e > s {
                let text: String = row.cells[s..e].iter().map(|c| c.ch).collect();
                painter.text(Pos2::new(text_rect.left(), y), Align2::LEFT_TOP, text, font.clone(), fg);
            }
            if has_focus && self.caret >= row.start && self.caret <= row.end && row.next.map_or(true, |n| self.caret < n || n == row.end) {
                let c = col_of_byte(&row.cells, (self.caret - row.start) as usize);
                let x = col_x(c);
                if x >= text_rect.left() - 1.0 && x <= text_rect.right() {
                    painter.line_segment([Pos2::new(x, y), Pos2::new(x, y + lh)], egui::Stroke::new(1.5_f32, fg));
                }
            }
        }

        // номера строк
        if self.show_lines {
            let gp = ui.painter_at(gutter_rect);
            gp.rect_filled(gutter_rect, 0.0, vis.faint_bg_color);
            if self.top_line_cache.0 != self.top || self.top_line_cache.1 != self.gen {
                self.top_line_cache = (self.top, self.gen, self.doc.line_of_offset(self.top));
            }
            if let Some(mut n) = self.top_line_cache.2 {
                for (i, row) in rows.iter().enumerate() {
                    let virt = i > 0 && rows[i - 1].next == Some(row.start) && rows[i - 1].end == row.start;
                    if !virt {
                        gp.text(
                            Pos2::new(gutter_rect.right() - cw, text_rect.top() + i as f32 * lh),
                            Align2::RIGHT_TOP,
                            (n + 1).to_string(),
                            font.clone(),
                            vis.weak_text_color(),
                        );
                    }
                    n += 1;
                }
            }
        }

        // вертикальный скроллбар (по байтовому смещению)
        let total = self.doc.len().max(1);
        let bresp = ui.interact(bar_rect, egui::Id::new("vbar"), Sense::click_and_drag());
        if let Some(p) = bresp.interact_pointer_pos() {
            if bresp.dragged() || bresp.clicked() {
                let f = ((p.y - bar_rect.top()) / bar_rect.height()).clamp(0.0, 1.0);
                let t = (f as f64 * total as f64) as u64;
                self.top = self.doc.line_start(t.min(self.doc.len()), LINE_CAP);
            }
        }
        let bp = ui.painter_at(bar_rect);
        bp.rect_filled(bar_rect, 0.0, vis.faint_bg_color);
        let th = (bar_rect.height() * (nrows_full as f32 / self.doc.total_lines().unwrap_or(u64::MAX / 4) as f32)).clamp(24.0, bar_rect.height());
        let ty = bar_rect.top() + (bar_rect.height() - th) * (self.top as f64 / total as f64) as f32;
        bp.rect_filled(
            Rect::from_min_size(Pos2::new(bar_rect.left() + 2.0, ty), Vec2::new(sb_w - 4.0, th)),
            3.0,
            if bresp.hovered() || bresp.dragged() { vis.widgets.hovered.bg_fill } else { vis.widgets.inactive.bg_fill },
        );
    }

    // ---------- панели ----------

    fn find_panel(&mut self, ui: &mut egui::Ui) {
        let busy = self.busy();
        ui.horizontal(|ui| {
            ui.label("Найти:");
            let r = ui.add(egui::TextEdit::singleline(&mut self.query).id(egui::Id::new("findbox")).desired_width(320.0));
            if self.focus_find {
                r.request_focus();
                self.focus_find = false;
            }
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            if enter {
                let back = ui.input(|i| i.modifiers.shift);
                self.start_search(if back { Kind::Prev } else { Kind::Next });
                r.request_focus();
            }
            if ui.add_enabled(!busy, egui::Button::new("▲")).on_hover_text("Назад (Shift+F3)").clicked() {
                self.start_search(Kind::Prev);
            }
            if ui.add_enabled(!busy, egui::Button::new("▼")).on_hover_text("Дальше (F3)").clicked() {
                self.start_search(Kind::Next);
            }
            if ui.add_enabled(!busy, egui::Button::new("Найти всё")).clicked() {
                self.start_search(Kind::All);
            }
            ui.checkbox(&mut self.o_case, "Aa").on_hover_text("Учитывать регистр");
            ui.checkbox(&mut self.o_word, "Слово").on_hover_text("Только целые слова");
            ui.checkbox(&mut self.o_regex, ".*").on_hover_text("Регулярные выражения (замена: $1, \\n, \\t)");
            if ui.button("✕").clicked() {
                self.find_open = false;
                self.replace_open = false;
            }
        });
        if self.replace_open {
            ui.horizontal(|ui| {
                ui.label("Заменить:");
                ui.add(egui::TextEdit::singleline(&mut self.repl).id(egui::Id::new("replbox")).desired_width(320.0));
                if ui.add_enabled(!busy, egui::Button::new("Заменить")).clicked() {
                    self.replace_current();
                }
                if ui.add_enabled(!busy, egui::Button::new("Заменить все")).clicked() {
                    self.start_search(Kind::ReplaceAll);
                }
            });
        }
    }

    fn results_panel(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.strong(format!("Найдено: {}", self.results.len()));
            if ui.button("✕").clicked() {
                self.show_results = false;
            }
        });
        let rh = ui.text_style_height(&egui::TextStyle::Monospace) + 2.0;
        let mut jump = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show_rows(ui, rh, self.results.len(), |ui, range| {
            for i in range {
                let m = self.results[i];
                let ls = self.doc.line_start(m.start, LINE_CAP);
                let (b, _, _) = self.doc.line_at(ls, 240);
                let ln = self.doc.line_of_offset(m.start).map(|n| (n + 1).to_string()).unwrap_or_else(|| format!("@{}", m.start));
                let text = format!("{ln:>10}  {}", String::from_utf8_lossy(&b).replace('\t', " "));
                if ui.selectable_label(false, egui::RichText::new(text).monospace()).clicked() {
                    jump = Some(m);
                }
            }
        });
        if let Some(m) = jump {
            self.anchor = m.start;
            self.caret = m.start + m.len;
            self.current = Some(m);
            self.reveal = Some(m.start);
        }
    }

    fn open_find(&mut self, replace: bool) {
        self.find_open = true;
        self.replace_open = replace;
        self.focus_find = true;
        let (a, b) = self.sel();
        if b > a && b - a <= 200 {
            let t = String::from_utf8_lossy(&self.doc.read(a, (b - a) as usize)).into_owned();
            if !t.contains('\n') {
                self.query = t;
            }
        }
    }

    fn goto(&mut self) {
        let t = self.goto_text.trim().to_string();
        let target = if let Some(h) = t.strip_prefix("0x") {
            u64::from_str_radix(h, 16).ok()
        } else if let Some(o) = t.strip_prefix('@') {
            o.trim().parse::<u64>().ok()
        } else {
            match t.replace([' ', '_', ','], "").parse::<u64>() {
                Ok(n) if n >= 1 => {
                    if let Some(o) = self.doc.offset_of_line(n - 1) {
                        Some(o)
                    } else if self.doc.has_index() {
                        self.status = format!("В файле только {} строк", self.doc.total_lines().unwrap_or(0));
                        None
                    } else {
                        self.status = "Индекс строк ещё строится".into();
                        None
                    }
                }
                _ => None,
            }
        };
        if let Some(o) = target {
            self.move_to(o, false);
            self.goto_open = false;
        }
    }

    fn global_shortcuts(&mut self, ctx: &egui::Context) {
        let take = |m: Modifiers, k: Key| ctx.input_mut(|i| i.consume_key(m, k));
        if take(Modifiers::COMMAND, Key::O) {
            self.ask_open();
        }
        if take(Modifiers::COMMAND | Modifiers::SHIFT, Key::S) {
            self.ask_save_as();
        } else if take(Modifiers::COMMAND, Key::S) {
            self.save_current();
        }
        if take(Modifiers::COMMAND, Key::F) {
            self.open_find(false);
        }
        if take(Modifiers::COMMAND, Key::H) {
            self.open_find(true);
        }
        if take(Modifiers::COMMAND, Key::G) {
            self.goto_open = true;
            self.focus_goto = true;
        }
        if take(Modifiers::SHIFT, Key::F3) {
            self.start_search(Kind::Prev);
        } else if take(Modifiers::NONE, Key::F3) {
            self.start_search(Kind::Next);
        }
        if take(Modifiers::NONE, Key::Escape) {
            if self.job.is_some() {
                self.cancel_jobs();
            } else if self.goto_open {
                self.goto_open = false;
            } else if self.find_open {
                self.find_open = false;
                self.replace_open = false;
            }
        }
        let dropped = ctx.input(|i| i.raw.dropped_files.first().and_then(|f| f.path.clone()));
        if let Some(p) = dropped {
            self.request_open(p);
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll(ctx);
        self.global_shortcuts(ctx);

        // закрытие окна
        if ctx.input(|i| i.viewport().close_requested()) && self.doc.dirty && !self.allow_close {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.pending = Some(Pending::Quit);
        }

        let title = format!(
            "{}{} — BigEdit",
            self.doc.path.as_ref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "Без имени".into()),
            if self.doc.dirty { " •" } else { "" }
        );
        if title != self.last_title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.last_title = title;
        }

        egui::TopBottomPanel::top("menu").show(ctx, |ui| {
            egui::menu::bar(ui, |ui| {
                ui.menu_button("Файл", |ui| {
                    if ui.button("Открыть…  Ctrl+O").clicked() {
                        ui.close_menu();
                        self.ask_open();
                    }
                    if ui.add_enabled(!self.busy(), egui::Button::new("Сохранить  Ctrl+S")).clicked() {
                        ui.close_menu();
                        self.save_current();
                    }
                    if ui.add_enabled(!self.busy(), egui::Button::new("Сохранить как…  Ctrl+Shift+S")).clicked() {
                        ui.close_menu();
                        self.ask_save_as();
                    }
                    if ui.button("Выход").clicked() {
                        ui.close_menu();
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                });
                ui.menu_button("Правка", |ui| {
                    if ui.add_enabled(self.doc.can_undo(), egui::Button::new("Отменить  Ctrl+Z")).clicked() {
                        ui.close_menu();
                        self.do_undo(false);
                    }
                    if ui.add_enabled(self.doc.can_redo(), egui::Button::new("Повторить  Ctrl+Y")).clicked() {
                        ui.close_menu();
                        self.do_undo(true);
                    }
                    ui.separator();
                    if ui.button("Найти…  Ctrl+F").clicked() {
                        ui.close_menu();
                        self.open_find(false);
                    }
                    if ui.button("Заменить…  Ctrl+H").clicked() {
                        ui.close_menu();
                        self.open_find(true);
                    }
                    if ui.button("Перейти к строке/смещению…  Ctrl+G").clicked() {
                        ui.close_menu();
                        self.goto_open = true;
                        self.focus_goto = true;
                    }
                });
                ui.menu_button("Вид", |ui| {
                    ui.checkbox(&mut self.show_lines, "Номера строк");
                    if ui.button("Крупнее").clicked() {
                        self.font_size = (self.font_size + 1.0).min(40.0);
                    }
                    if ui.button("Мельче").clicked() {
                        self.font_size = (self.font_size - 1.0).max(8.0);
                    }
                });
            });
        });

        if self.find_open {
            egui::TopBottomPanel::top("find").show(ctx, |ui| self.find_panel(ui));
        }

        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.horizontal(|ui| {
                if let Some(j) = &self.job {
                    let p = j.progress.load(Relaxed) as f32 / j.total.max(1) as f32;
                    ui.add(egui::ProgressBar::new(p.clamp(0.0, 1.0)).desired_width(160.0).text(j.label));
                    if ui.button("Отмена").clicked() {
                        j.cancel.store(true, Relaxed);
                    }
                } else if let Some(s) = &self.save {
                    let p = s.progress.load(Relaxed) as f32 / s.total.max(1) as f32;
                    ui.add(egui::ProgressBar::new(p.clamp(0.0, 1.0)).desired_width(160.0).text("Сохранение"));
                    if ui.button("Отмена").clicked() {
                        s.cancel.store(true, Relaxed);
                    }
                } else if let Some(ix) = &self.index {
                    let p = ix.progress.load(Relaxed) as f32 / ix.total.max(1) as f32;
                    ui.add(egui::ProgressBar::new(p.clamp(0.0, 1.0)).desired_width(160.0).text("Индекс строк"));
                }
                if self.caret_cache.0 != self.caret || self.caret_cache.1 != self.gen {
                    let line = self.doc.line_of_offset(self.caret);
                    let col = self.col_of(self.caret);
                    self.caret_cache = (self.caret, self.gen, line, col);
                }
                let (_, _, line, col) = self.caret_cache;
                let ln = line.map(|l| (l + 1).to_string()).unwrap_or_else(|| "?".into());
                let total = self.doc.total_lines().map(|n| format!(" / {n}")).unwrap_or_default();
                let (a, b) = self.sel();
                let selinfo = if b > a { format!("  выд.: {}", fmt_size(b - a)) } else { String::new() };
                ui.label(format!(
                    "Стр {ln}{total}  Стлб {}  Смещ {}  Размер {}  {}{selinfo}",
                    col + 1,
                    self.caret,
                    fmt_size(self.doc.len()),
                    if self.eol == "\r\n" { "CRLF" } else { "LF" },
                ));
                ui.separator();
                ui.label(&self.status);
            });
        });

        if self.show_results && !self.results.is_empty() {
            egui::TopBottomPanel::bottom("results").resizable(true).default_height(180.0).show(ctx, |ui| self.results_panel(ui));
        }

        egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| self.editor(ui));

        if self.goto_open {
            let mut open = true;
            egui::Window::new("Перейти").open(&mut open).collapsible(false).resizable(false).show(ctx, |ui| {
                ui.label("Номер строки, @смещение или 0xHEX");
                let r = ui.text_edit_singleline(&mut self.goto_text);
                if self.focus_goto {
                    r.request_focus();
                    self.focus_goto = false;
                }
                if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    self.goto();
                }
                if ui.button("Перейти").clicked() {
                    self.goto();
                }
            });
            self.goto_open = open && self.goto_open;
        }

        if let Some((save, mut text)) = self.prompt.take() {
            let mut keep = true;
            let mut done = false;
            egui::Window::new(if save { "Сохранить как" } else { "Открыть файл" }).collapsible(false).show(ctx, |ui| {
                ui.label("Путь к файлу:");
                let r = ui.add(egui::TextEdit::singleline(&mut text).desired_width(420.0));
                if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    done = true;
                }
                ui.horizontal(|ui| {
                    if ui.button("OK").clicked() {
                        done = true;
                    }
                    if ui.button("Отмена").clicked() {
                        keep = false;
                    }
                });
            });
            if done {
                let p = PathBuf::from(text.trim());
                if save {
                    self.start_save(p);
                } else {
                    self.request_open(p);
                }
            } else if keep {
                self.prompt = Some((save, text));
            }
        }

        if let Some(p) = self.pending.take() {
            let mut keep = true;
            let mut discard = false;
            egui::Window::new("Несохранённые изменения").collapsible(false).resizable(false).show(ctx, |ui| {
                ui.label("Изменения будут потеряны.");
                ui.horizontal(|ui| {
                    if ui.button("Продолжить без сохранения").clicked() {
                        discard = true;
                    }
                    if ui.button("Отмена").clicked() {
                        keep = false;
                    }
                });
            });
            if discard {
                match p {
                    Pending::Open(path) => self.open_path(path),
                    Pending::Quit => {
                        self.allow_close = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            } else if keep {
                self.pending = Some(p);
            }
        }
    }
}

fn main() -> eframe::Result<()> {
    let path = std::env::args().nth(1).map(PathBuf::from);
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1200.0, 760.0]).with_drag_and_drop(true),
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    };
    eframe::run_native("BigEdit", opts, Box::new(move |cc| Box::new(App::new(cc, path))))
}

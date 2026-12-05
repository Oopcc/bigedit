//! Документ = mmap оригинала + append-only куски (chunks) + список кусков (piece table).
//! Snapshot дёшево клонируется (Arc) и безопасен для фоновых потоков поиска/сохранения.
use crate::index::{LineIndex, BLOCK};
use memmap2::Mmap;
use rayon::prelude::*;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

pub const NL_UNKNOWN: u64 = u64::MAX;
const DIRECT: usize = 2 * BLOCK;
const UNDO_LIMIT: usize = 1000;

#[derive(Clone, Copy, Debug)]
pub struct Piece {
    /// 0 = оригинал (mmap), k>0 = chunks[k-1]
    pub src: u32,
    pub start: u64,
    pub len: u64,
    /// число '\n' в куске или NL_UNKNOWN
    pub nl: u64,
}

/// Одна правка для replace_many: заменить [start, start+len) на blob[ins.0 .. ins.0+ins.1].
#[derive(Clone, Copy, Debug)]
pub struct Edit {
    pub start: u64,
    pub len: u64,
    pub ins: (u64, u64),
}

#[derive(Clone)]
pub struct Snapshot {
    orig: Option<Arc<Mmap>>,
    chunks: Arc<Vec<Arc<Vec<u8>>>>,
    pieces: Arc<Vec<Piece>>,
    starts: Arc<Vec<u64>>,
    idx: Option<Arc<LineIndex>>,
}

fn starts_of(pieces: &[Piece]) -> Vec<u64> {
    let mut v = Vec::with_capacity(pieces.len() + 1);
    let mut acc = 0u64;
    v.push(0);
    for p in pieces {
        acc += p.len;
        v.push(acc);
    }
    v
}

impl Snapshot {
    fn empty() -> Self {
        Snapshot {
            orig: None,
            chunks: Arc::new(Vec::new()),
            pieces: Arc::new(Vec::new()),
            starts: Arc::new(vec![0]),
            idx: None,
        }
    }

    pub fn len(&self) -> u64 {
        *self.starts.last().unwrap()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn piece_count(&self) -> usize {
        self.pieces.len()
    }

    pub fn has_index(&self) -> bool {
        self.idx.is_some()
    }

    fn raw(&self, src: u32, start: u64, len: u64) -> &[u8] {
        let (s, e) = (start as usize, (start + len) as usize);
        if src == 0 {
            let m: &Mmap = self.orig.as_ref().unwrap();
            &m[s..e]
        } else {
            &self.chunks[src as usize - 1][s..e]
        }
    }

    fn bytes_of(&self, p: &Piece) -> &[u8] {
        self.raw(p.src, p.start, p.len)
    }

    fn nl_range(&self, src: u32, start: u64, len: u64) -> u64 {
        if src != 0 || len as usize <= DIRECT {
            return bytecount::count(self.raw(src, start, len), b'\n') as u64;
        }
        match &self.idx {
            Some(ix) => {
                let m: &Mmap = self.orig.as_ref().unwrap();
                ix.count_in(m, start, start + len)
            }
            None => NL_UNKNOWN,
        }
    }

    fn sub(&self, p: &Piece, skip: u64, take: u64) -> Piece {
        if skip == 0 && take == p.len {
            return *p;
        }
        Piece {
            src: p.src,
            start: p.start + skip,
            len: take,
            nl: self.nl_range(p.src, p.start + skip, take),
        }
    }

    /// Индекс куска, содержащего off (== piece_count(), если off == len).
    fn piece_at(&self, off: u64) -> usize {
        self.starts.partition_point(|&s| s <= off) - 1
    }

    /// Непрерывные байты начиная с off до конца его куска.
    pub fn slice_from(&self, off: u64) -> &[u8] {
        let i = self.piece_at(off);
        if i >= self.pieces.len() {
            return &[];
        }
        let p = &self.pieces[i];
        let skip = (off - self.starts[i]) as usize;
        &self.bytes_of(p)[skip..]
    }

    pub fn read(&self, off: u64, max: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(max.min(1 << 20));
        let mut o = off;
        while out.len() < max && o < self.len() {
            let s = self.slice_from(o);
            let n = s.len().min(max - out.len());
            out.extend_from_slice(&s[..n]);
            o += n as u64;
        }
        out
    }

    /// Окно [off, off+len): без копирования, если лежит в одном куске.
    pub fn with_window<R>(&self, off: u64, len: usize, f: impl FnOnce(&[u8]) -> R) -> R {
        let total = self.len();
        let len = len.min((total - off.min(total)) as usize);
        let s = self.slice_from(off);
        if s.len() >= len {
            f(&s[..len])
        } else {
            let v = self.read(off, len);
            f(&v)
        }
    }

    // ---------- строки ----------

    /// Начало строки, содержащей off; назад не дальше cap байт (длинные строки режутся виртуально).
    pub fn line_start(&self, off: u64, cap: u64) -> u64 {
        let end = off.min(self.len());
        let floor = end.saturating_sub(cap);
        let mut cur = end;
        while cur > floor {
            let s = cur.saturating_sub(1 << 16).max(floor);
            let hit = self.with_window(s, (cur - s) as usize, |b| memchr::memrchr(b'\n', b));
            if let Some(p) = hit {
                return s + p as u64 + 1;
            }
            cur = s;
        }
        floor
    }

    /// Начало следующей строки после строки с off (None на последней строке).
    pub fn next_line_start(&self, off: u64, cap: u64) -> Option<u64> {
        let total = self.len();
        let end = total.min(off.saturating_add(cap));
        let mut o = off;
        while o < end {
            let s = self.slice_from(o);
            let n = s.len().min((end - o) as usize);
            if let Some(p) = memchr::memchr(b'\n', &s[..n]) {
                return Some(o + p as u64 + 1);
            }
            o += n as u64;
        }
        if o < total {
            Some(o)
        } else {
            None
        }
    }

    /// Текст строки, начинающейся в off (не больше cap байт):
    /// (байты без EOL, смещение конца текста, начало следующей строки).
    pub fn line_at(&self, off: u64, cap: usize) -> (Vec<u8>, u64, Option<u64>) {
        let total = self.len();
        let mut out: Vec<u8> = Vec::new();
        let mut o = off;
        loop {
            if o >= total {
                return (out, total, None);
            }
            let s = self.slice_from(o);
            let n = s.len().min(cap.saturating_sub(out.len()));
            if n == 0 {
                return (out, o, Some(o));
            }
            if let Some(p) = memchr::memchr(b'\n', &s[..n]) {
                out.extend_from_slice(&s[..p]);
                let mut end = o + p as u64;
                if out.last() == Some(&b'\r') {
                    out.pop();
                    end -= 1;
                }
                return (out, end, Some(o + p as u64 + 1));
            }
            out.extend_from_slice(&s[..n]);
            o += n as u64;
        }
    }

    pub fn total_lines(&self) -> Option<u64> {
        let mut t = 0u64;
        for p in self.pieces.iter() {
            if p.nl == NL_UNKNOWN {
                return None;
            }
            t += p.nl;
        }
        Some(t + 1)
    }

    /// Номер строки (с 0) для смещения.
    pub fn line_of_offset(&self, off: u64) -> Option<u64> {
        let off = off.min(self.len());
        let i = self.piece_at(off);
        let mut t = 0u64;
        for p in &self.pieces[..i.min(self.pieces.len())] {
            if p.nl == NL_UNKNOWN {
                return None;
            }
            t += p.nl;
        }
        if i < self.pieces.len() {
            let p = &self.pieces[i];
            let within = off - self.starts[i];
            let c = self.nl_range(p.src, p.start, within);
            if c == NL_UNKNOWN {
                return None;
            }
            t += c;
        }
        Some(t)
    }

    /// Смещение начала строки line (с 0).
    pub fn offset_of_line(&self, line: u64) -> Option<u64> {
        if line == 0 {
            return Some(0);
        }
        let k = line - 1;
        let mut acc = 0u64;
        for (i, p) in self.pieces.iter().enumerate() {
            if p.nl == NL_UNKNOWN {
                return None;
            }
            if k < acc + p.nl {
                let r = k - acc;
                if p.src == 0 && p.len as usize > DIRECT {
                    if let Some(ix) = &self.idx {
                        let m: &Mmap = self.orig.as_ref().unwrap();
                        let g = ix.prefix(m, p.start) + r;
                        let a = ix.after_nl(m, g)?;
                        return Some(self.starts[i] + (a - p.start));
                    }
                }
                let pos = memchr::memchr_iter(b'\n', self.bytes_of(p)).nth(r as usize)?;
                return Some(self.starts[i] + pos as u64 + 1);
            }
            acc += p.nl;
        }
        None
    }

    /// Записать весь документ в w.
    pub fn write_to<W: Write>(&self, w: &mut W, progress: &AtomicU64, cancel: &AtomicBool) -> io::Result<()> {
        for p in self.pieces.iter() {
            for c in self.bytes_of(p).chunks(8 << 20) {
                if cancel.load(Relaxed) {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
                }
                w.write_all(c)?;
                progress.fetch_add(c.len() as u64, Relaxed);
            }
        }
        Ok(())
    }
}

struct Hist {
    pieces: Arc<Vec<Piece>>,
    at: u64,
}

pub struct IndexJob {
    pub rx: Receiver<Option<LineIndex>>,
    pub progress: Arc<AtomicU64>,
    pub total: u64,
}

pub struct SaveJob {
    pub progress: Arc<AtomicU64>,
    pub total: u64,
    pub cancel: Arc<AtomicBool>,
    handle: JoinHandle<io::Result<()>>,
    tmp: PathBuf,
    target: PathBuf,
}

impl SaveJob {
    pub fn is_finished(&self) -> bool {
        self.handle.is_finished()
    }
}

pub struct Doc {
    snap: Snapshot,
    pub path: Option<PathBuf>,
    undo: Vec<Hist>,
    redo: Vec<Hist>,
    run: Option<u64>,
    pub dirty: bool,
    index_cancel: Arc<AtomicBool>,
}

impl Deref for Doc {
    type Target = Snapshot;
    fn deref(&self) -> &Snapshot {
        &self.snap
    }
}

impl Default for Doc {
    fn default() -> Self {
        Doc::new()
    }
}

impl Doc {
    pub fn new() -> Doc {
        Doc {
            snap: Snapshot::empty(),
            path: None,
            undo: Vec::new(),
            redo: Vec::new(),
            run: None,
            dirty: false,
            index_cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn open(path: &Path) -> io::Result<Doc> {
        let mut d = Doc::new();
        d.attach(path)?;
        Ok(d)
    }

    fn attach(&mut self, path: &Path) -> io::Result<()> {
        let f = File::open(path)?;
        let len = f.metadata()?.len();
        let orig = if len > 0 {
            // Файл не должен усекаться другими программами, пока он открыт.
            Some(Arc::new(unsafe { Mmap::map(&f)? }))
        } else {
            None
        };
        let pieces = if len > 0 {
            vec![Piece { src: 0, start: 0, len, nl: NL_UNKNOWN }]
        } else {
            vec![]
        };
        self.index_cancel.store(true, Relaxed);
        self.index_cancel = Arc::new(AtomicBool::new(false));
        self.snap = Snapshot {
            orig,
            chunks: Arc::new(Vec::new()),
            starts: Arc::new(starts_of(&pieces)),
            pieces: Arc::new(pieces),
            idx: None,
        };
        self.path = Some(path.to_path_buf());
        self.undo.clear();
        self.redo.clear();
        self.run = None;
        self.dirty = false;
        Ok(())
    }

    pub fn snapshot(&self) -> Snapshot {
        self.snap.clone()
    }

    // ---------- индекс строк ----------

    pub fn spawn_index(&self) -> Option<IndexJob> {
        let orig = self.snap.orig.clone()?;
        let cancel = self.index_cancel.clone();
        let progress = Arc::new(AtomicU64::new(0));
        let total = orig.len() as u64;
        let (tx, rx) = channel();
        let p2 = progress.clone();
        thread::spawn(move || {
            let r = LineIndex::build(&orig, &p2, &cancel);
            drop(orig);
            let _ = tx.send(r);
        });
        Some(IndexJob { rx, progress, total })
    }

    pub fn set_index(&mut self, idx: LineIndex) {
        self.snap.idx = Some(Arc::new(idx));
        self.fill_nl();
    }

    fn fill_nl(&mut self) {
        if self.snap.pieces.iter().all(|p| p.nl != NL_UNKNOWN) {
            return;
        }
        let me = self.snap.clone();
        let v: Vec<Piece> = me
            .pieces
            .par_iter()
            .map(|p| {
                let mut q = *p;
                if q.nl == NL_UNKNOWN {
                    q.nl = me.nl_range(p.src, p.start, p.len);
                }
                q
            })
            .collect();
        self.snap.pieces = Arc::new(v);
    }

    // ---------- правки ----------

    /// Разорвать серию набора текста (вызывать при перемещении курсора).
    pub fn break_run(&mut self) {
        self.run = None;
    }

    fn push_undo(&mut self, at: u64) {
        self.undo.push(Hist { pieces: self.snap.pieces.clone(), at });
        if self.undo.len() > UNDO_LIMIT {
            self.undo.remove(0);
        }
        self.redo.clear();
        self.dirty = true;
    }

    fn stash(&mut self, data: &[u8]) -> u32 {
        let chunks = Arc::make_mut(&mut self.snap.chunks);
        chunks.push(Arc::new(data.to_vec()));
        chunks.len() as u32
    }

    fn set_pieces(&mut self, v: Vec<Piece>) {
        self.snap.starts = Arc::new(starts_of(&v));
        self.snap.pieces = Arc::new(v);
    }

    fn try_extend(&mut self, off: u64, ins: &[u8]) -> bool {
        let i = self.snap.piece_at(off);
        if i == 0 || self.snap.starts[i] != off {
            return false;
        }
        let p = self.snap.pieces[i - 1];
        if p.src == 0 || p.start + p.len != self.snap.chunks[p.src as usize - 1].len() as u64 {
            return false;
        }
        let n = ins.len() as u64;
        let chunks = Arc::make_mut(&mut self.snap.chunks);
        Arc::make_mut(&mut chunks[p.src as usize - 1]).extend_from_slice(ins);
        let pieces = Arc::make_mut(&mut self.snap.pieces);
        pieces[i - 1].len += n;
        pieces[i - 1].nl += bytecount::count(ins, b'\n') as u64;
        let starts = Arc::make_mut(&mut self.snap.starts);
        for s in starts[i..].iter_mut() {
            *s += n;
        }
        true
    }

    fn copy_range(&self, out: &mut Vec<Piece>, i: &mut usize, mut a: u64, b: u64) {
        let st = &self.snap.starts;
        let ps = &self.snap.pieces;
        while *i < ps.len() && st[*i + 1] <= a {
            *i += 1;
        }
        while a < b && *i < ps.len() {
            let p = ps[*i];
            let e0 = st[*i + 1];
            let take_end = b.min(e0);
            out.push(self.snap.sub(&p, a - st[*i], take_end - a));
            a = take_end;
            if a >= e0 {
                *i += 1;
            }
        }
    }

    fn rebuild(&self, edits: &[(u64, u64, Option<Piece>)]) -> Vec<Piece> {
        let mut out = Vec::with_capacity(self.snap.pieces.len() + edits.len() * 2 + 2);
        let (mut i, mut pos) = (0usize, 0u64);
        for &(start, len, ins) in edits {
            debug_assert!(start >= pos);
            self.copy_range(&mut out, &mut i, pos, start);
            if let Some(p) = ins {
                out.push(p);
            }
            pos = start + len;
        }
        self.copy_range(&mut out, &mut i, pos, self.snap.len());
        out
    }

    pub fn replace(&mut self, off: u64, del: u64, ins: &[u8]) {
        let total = self.snap.len();
        let off = off.min(total);
        let del = del.min(total - off);
        if del == 0 && ins.is_empty() {
            return;
        }
        if del == 0 && self.run == Some(off) && self.try_extend(off, ins) {
            self.run = Some(off + ins.len() as u64);
            self.dirty = true;
            return;
        }
        self.push_undo(off);
        let piece = if ins.is_empty() {
            None
        } else {
            let src = self.stash(ins);
            Some(Piece { src, start: 0, len: ins.len() as u64, nl: bytecount::count(ins, b'\n') as u64 })
        };
        let v = self.rebuild(&[(off, del, piece)]);
        self.set_pieces(v);
        self.run = if del == 0 && !ins.is_empty() { Some(off + ins.len() as u64) } else { None };
    }

    pub fn insert(&mut self, off: u64, ins: &[u8]) {
        self.replace(off, 0, ins)
    }

    pub fn delete(&mut self, off: u64, len: u64) {
        self.replace(off, len, &[])
    }

    /// Массовая замена (replace all): edits отсортированы и не пересекаются, blob хранится одним куском.
    pub fn replace_many(&mut self, edits: &[Edit], blob: &[u8]) {
        if edits.is_empty() {
            return;
        }
        self.push_undo(edits[0].start);
        let src = self.stash(blob);
        let list: Vec<(u64, u64, Option<Piece>)> = edits
            .iter()
            .map(|e| {
                let ins = if e.ins.1 == 0 {
                    None
                } else {
                    let b = &blob[e.ins.0 as usize..(e.ins.0 + e.ins.1) as usize];
                    Some(Piece { src, start: e.ins.0, len: e.ins.1, nl: bytecount::count(b, b'\n') as u64 })
                };
                (e.start, e.len, ins)
            })
            .collect();
        let v = self.rebuild(&list);
        self.set_pieces(v);
        self.run = None;
    }

    fn restore(&mut self, pieces: Arc<Vec<Piece>>) {
        self.snap.starts = Arc::new(starts_of(&pieces));
        self.snap.pieces = pieces;
        self.fill_nl();
        self.dirty = true;
        self.run = None;
    }

    pub fn undo(&mut self) -> Option<u64> {
        let h = self.undo.pop()?;
        self.redo.push(Hist { pieces: self.snap.pieces.clone(), at: h.at });
        self.restore(h.pieces);
        Some(h.at.min(self.snap.len()))
    }

    pub fn redo(&mut self) -> Option<u64> {
        let h = self.redo.pop()?;
        self.undo.push(Hist { pieces: self.snap.pieces.clone(), at: h.at });
        self.restore(h.pieces);
        Some(h.at.min(self.snap.len()))
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    // ---------- сохранение ----------

    /// Запускает фоновую запись во временный файл рядом с целевым.
    pub fn spawn_save(&self, target: &Path) -> io::Result<SaveJob> {
        let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let tmp = target.with_file_name(format!(".{name}.bigedit.tmp"));
        let f = File::create(&tmp)?;
        let snap = self.snap.clone();
        let total = snap.len();
        let progress = Arc::new(AtomicU64::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let (p2, c2, t2) = (progress.clone(), cancel.clone(), tmp.clone());
        let handle = thread::spawn(move || {
            let mut w = BufWriter::with_capacity(8 << 20, f);
            let r = snap.write_to(&mut w, &p2, &c2).and_then(|_| w.flush()).and_then(|_| w.get_ref().sync_all());
            if r.is_err() {
                drop(w);
                let _ = std::fs::remove_file(&t2);
            }
            r
        });
        Ok(SaveJob { progress, total, cancel, handle, tmp, target: target.to_path_buf() })
    }

    /// Дождаться записи, заменить файл, переоткрыть. История undo после сохранения сбрасывается.
    pub fn finish_save(&mut self, job: SaveJob) -> io::Result<()> {
        let SaveJob { handle, tmp, target, .. } = job;
        handle
            .join()
            .map_err(|_| io::Error::new(io::ErrorKind::Other, "save thread panicked"))??;
        let same = match (&self.path, std::fs::canonicalize(&target)) {
            (Some(p), Ok(t)) => std::fs::canonicalize(p).map(|c| c == t).unwrap_or(false),
            _ => false,
        };
        let held = if same {
            // Windows не даёт заменить файл, пока он отображён в память.
            self.index_cancel.store(true, Relaxed);
            self.snap.orig.take()
        } else {
            None
        };
        drop(held);
        let mut last = None;
        for _ in 0..50 {
            match std::fs::rename(&tmp, &target) {
                Ok(()) => {
                    last = None;
                    break;
                }
                Err(e) => {
                    last = Some(e);
                    thread::sleep(std::time::Duration::from_millis(100));
                }
            }
        }
        if let Some(e) = last {
            if same {
                // старый файл цел -> вернуть отображение, куски остаются валидными
                if let Some(p) = self.path.clone() {
                    if let Ok(f) = File::open(&p) {
                        self.snap.orig = unsafe { Mmap::map(&f) }.ok().map(Arc::new);
                    }
                }
            }
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        self.attach(&target)
    }
}

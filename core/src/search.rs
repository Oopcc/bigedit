//! Поиск и замена по Snapshot: окна по 16 МБ, параллельно, с перекрытием на стыках.
use crate::doc::{Doc, Edit, Snapshot};
use memchr::memmem;
use rayon::prelude::*;
use regex::bytes::{Regex, RegexBuilder};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

pub const CHUNK: usize = 16 << 20;
const CTX: usize = 16;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    pub pattern: String,
    pub regex: bool,
    pub case: bool,
    pub word: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Match {
    pub start: u64,
    pub len: u64,
}

pub struct Matcher {
    re: Regex,
    lit: Option<memmem::Finder<'static>>,
    overlap: usize,
    pub is_regex: bool,
}

impl Matcher {
    pub fn compile(q: &Query) -> Result<Matcher, String> {
        if q.pattern.is_empty() {
            return Err("пустой запрос".into());
        }
        let fast = !q.regex && q.case && !q.word;
        let src = if q.regex { q.pattern.clone() } else { regex::escape(&q.pattern) };
        let src = if q.word { format!(r"\b(?:{})\b", src) } else { src };
        let re = RegexBuilder::new(&src)
            .case_insensitive(!q.case)
            .multi_line(true)
            .crlf(true)
            .build()
            .map_err(|e| e.to_string())?;
        let lit = if fast {
            Some(memmem::Finder::new(q.pattern.as_bytes()).into_owned())
        } else {
            None
        };
        let overlap = if q.regex { 1 << 20 } else { q.pattern.len() * 4 + 16 };
        Ok(Matcher { re, lit, overlap, is_regex: q.regex })
    }

    /// Первое непустое совпадение со start в [from, own_end).
    fn first_from(&self, hay: &[u8], from: usize, own_end: usize) -> Option<(usize, usize)> {
        if let Some(f) = &self.lit {
            let p = f.find(&hay[from..])?;
            let s = from + p;
            return if s < own_end { Some((s, s + f.needle().len())) } else { None };
        }
        let mut pos = from;
        while pos <= hay.len() {
            let m = self.re.find_at(hay, pos)?;
            if m.start() >= own_end {
                return None;
            }
            if m.end() > m.start() {
                return Some((m.start(), m.end()));
            }
            pos = m.end() + 1;
        }
        None
    }

    /// Все непересекающиеся совпадения; f возвращает false для остановки.
    fn for_each(&self, hay: &[u8], from: usize, own_end: usize, f: &mut impl FnMut(usize, usize) -> bool) {
        let mut pos = from;
        while pos <= hay.len() {
            match self.first_from(hay, pos, own_end) {
                Some((s, e)) => {
                    if !f(s, e) {
                        return;
                    }
                    pos = e;
                }
                None => return,
            }
        }
    }
}

/// Окно с левым контекстом (для ^ и \b) и правым перекрытием.
/// f(haystack, ctx, own_end, wstart): совпадения владеют диапазоном [ctx, own_end).
fn scan_window<R>(
    snap: &Snapshot,
    m: &Matcher,
    start: u64,
    own: u64,
    f: impl FnOnce(&[u8], usize, usize, u64) -> R,
) -> R {
    let total = snap.len();
    let ctx = (start as usize).min(CTX);
    let wstart = start - ctx as u64;
    let want = (ctx as u64 + own + m.overlap as u64).min(total - wstart) as usize;
    let own_end = (ctx as u64 + own).min(want as u64) as usize;
    snap.with_window(wstart, want, |h| f(h, ctx, own_end, wstart))
}

/// Первое совпадение со start >= from.
pub fn find_next(snap: &Snapshot, m: &Matcher, from: u64, cancel: &AtomicBool, progress: &AtomicU64) -> Option<Match> {
    let total = snap.len();
    let (mut pos, mut batch) = (from, 1usize);
    let maxb = rayon::current_num_threads() * 2;
    while pos < total {
        if cancel.load(Relaxed) {
            return None;
        }
        let left = (total - pos).div_ceil(CHUNK as u64) as usize;
        let n = batch.min(left);
        let res: Vec<Option<Match>> = (0..n)
            .into_par_iter()
            .map(|k| {
                if cancel.load(Relaxed) {
                    return None;
                }
                let s = pos + k as u64 * CHUNK as u64;
                scan_window(snap, m, s, CHUNK as u64, |h, ctx, oe, ws| {
                    m.first_from(h, ctx, oe).map(|(a, e)| Match { start: ws + a as u64, len: (e - a) as u64 })
                })
            })
            .collect();
        if let Some(x) = res.into_iter().flatten().next() {
            return Some(x);
        }
        pos += n as u64 * CHUNK as u64;
        progress.store(pos.min(total), Relaxed);
        batch = (batch * 2).min(maxb);
    }
    None
}

/// Последнее совпадение со start < before.
pub fn find_prev(snap: &Snapshot, m: &Matcher, before: u64, cancel: &AtomicBool, progress: &AtomicU64) -> Option<Match> {
    let mut end = before.min(snap.len());
    let total = end;
    while end > 0 {
        if cancel.load(Relaxed) {
            return None;
        }
        let s = end.saturating_sub(CHUNK as u64);
        let r = scan_window(snap, m, s, end - s, |h, ctx, oe, ws| {
            let mut last = None;
            m.for_each(h, ctx, oe, &mut |a, e| {
                last = Some((a, e));
                true
            });
            last.map(|(a, e)| Match { start: ws + a as u64, len: (e - a) as u64 })
        });
        if r.is_some() {
            return r;
        }
        end = s;
        progress.store(total - end, Relaxed);
    }
    None
}

/// Все совпадения (не больше limit), по порядку.
pub fn find_all(snap: &Snapshot, m: &Matcher, cancel: &AtomicBool, progress: &AtomicU64, limit: usize) -> Vec<Match> {
    let total = snap.len();
    let mut out: Vec<Match> = Vec::new();
    let (mut pos, mut last_end) = (0u64, 0u64);
    let maxb = rayon::current_num_threads() * 2;
    while pos < total && out.len() < limit {
        if cancel.load(Relaxed) {
            break;
        }
        let left = (total - pos).div_ceil(CHUNK as u64) as usize;
        let n = maxb.min(left);
        let parts: Vec<Vec<Match>> = (0..n)
            .into_par_iter()
            .map(|k| {
                let mut v = Vec::new();
                if cancel.load(Relaxed) {
                    return v;
                }
                let s = pos + k as u64 * CHUNK as u64;
                scan_window(snap, m, s, CHUNK as u64, |h, ctx, oe, ws| {
                    m.for_each(h, ctx, oe, &mut |a, e| {
                        v.push(Match { start: ws + a as u64, len: (e - a) as u64 });
                        v.len() < limit
                    });
                });
                v
            })
            .collect();
        for part in parts {
            for mt in part {
                // совпадения на стыке окон могут перекрываться — оставляем первое
                if mt.start >= last_end {
                    last_end = mt.start + mt.len;
                    out.push(mt);
                    if out.len() >= limit {
                        return out;
                    }
                }
            }
        }
        pos += n as u64 * CHUNK as u64;
        progress.store(pos.min(total), Relaxed);
    }
    out
}

// ---------- замена ----------

#[derive(Clone, Debug, Default)]
pub struct Replacement {
    pub text: String,
    /// regex-режим: $1, ${name}, $$ и escape-последовательности \n \t \r \\
    pub expand: bool,
}

fn unescape(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() {
            match b[i + 1] {
                b'n' => out.push(b'\n'),
                b't' => out.push(b'\t'),
                b'r' => out.push(b'\r'),
                b'\\' => out.push(b'\\'),
                c => {
                    out.push(b'\\');
                    out.push(c);
                }
            }
            i += 2;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

impl Matcher {
    /// Байты замены для конкретного совпадения (с подстановкой групп в regex-режиме).
    pub fn replacement_for(&self, snap: &Snapshot, mt: Match, rep: &Replacement) -> Vec<u8> {
        if !rep.expand || !self.is_regex {
            return rep.text.as_bytes().to_vec();
        }
        let template = unescape(&rep.text);
        let ctx = (mt.start as usize).min(CTX);
        let ws = mt.start - ctx as u64;
        let want = ctx + mt.len as usize + CTX;
        snap.with_window(ws, want, |h| {
            let mut dst = Vec::new();
            match self.re.captures_at(h, ctx) {
                Some(c) if c.get(0).map(|m| m.start()) == Some(ctx) => c.expand(&template, &mut dst),
                _ => dst.extend_from_slice(&template),
            }
            dst
        })
    }
}

/// Заменить одно совпадение. Возвращает смещение конца вставленного текста.
pub fn replace_one(doc: &mut Doc, m: &Matcher, mt: Match, rep: &Replacement) -> u64 {
    let ins = m.replacement_for(&doc.snapshot(), mt, rep);
    doc.break_run();
    doc.replace(mt.start, mt.len, &ins);
    doc.break_run();
    mt.start + ins.len() as u64
}

/// Применить замену к уже найденным совпадениям (отсортированы, не пересекаются).
pub fn replace_matches(doc: &mut Doc, m: &Matcher, rep: &Replacement, matches: &[Match]) -> u64 {
    if matches.is_empty() {
        return 0;
    }
    let snap = doc.snapshot();
    let dynamic = rep.expand && m.is_regex && rep.text.contains(['$', '\\']);
    let (blob, edits): (Vec<u8>, Vec<Edit>) = if !dynamic {
        let text = if rep.expand && m.is_regex { unescape(&rep.text) } else { rep.text.as_bytes().to_vec() };
        let l = text.len() as u64;
        let e = matches.iter().map(|x| Edit { start: x.start, len: x.len, ins: (0, l) }).collect();
        (text, e)
    } else {
        let mut blob = Vec::new();
        let mut e = Vec::with_capacity(matches.len());
        for x in matches {
            let b = m.replacement_for(&snap, *x, rep);
            e.push(Edit { start: x.start, len: x.len, ins: (blob.len() as u64, b.len() as u64) });
            blob.extend_from_slice(&b);
        }
        (blob, e)
    };
    doc.replace_many(&edits, &blob);
    matches.len() as u64
}

/// Найти и заменить всё. Возвращает число замен.
pub fn replace_all(
    doc: &mut Doc,
    m: &Matcher,
    rep: &Replacement,
    cancel: &AtomicBool,
    progress: &AtomicU64,
    limit: usize,
) -> Result<u64, String> {
    let matches = find_all(&doc.snapshot(), m, cancel, progress, limit + 1);
    if cancel.load(Relaxed) {
        return Err("отменено".into());
    }
    if matches.len() > limit {
        return Err(format!("больше {limit} совпадений — сузьте запрос"));
    }
    Ok(replace_matches(doc, m, rep, &matches))
}

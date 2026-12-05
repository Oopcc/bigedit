//! Блочный индекс переводов строк: cum[i] = число '\n' в data[..i*BLOCK].
//! 100 ГБ -> ~1.6 млн записей (~13 МБ), номер строки <-> смещение за O(log n + 64 КБ).
use rayon::prelude::*;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

pub const BLOCK: usize = 1 << 16;

pub struct LineIndex {
    cum: Vec<u64>,
}

impl LineIndex {
    pub fn build(data: &[u8], progress: &AtomicU64, cancel: &AtomicBool) -> Option<LineIndex> {
        let counts: Vec<u64> = data
            .par_chunks(BLOCK)
            .map(|c| {
                if cancel.load(Relaxed) {
                    return 0;
                }
                progress.fetch_add(c.len() as u64, Relaxed);
                bytecount::count(c, b'\n') as u64
            })
            .collect();
        if cancel.load(Relaxed) {
            return None;
        }
        let mut cum = Vec::with_capacity(counts.len() + 1);
        let mut acc = 0u64;
        cum.push(0);
        for c in counts {
            acc += c;
            cum.push(acc);
        }
        Some(LineIndex { cum })
    }

    pub fn total_newlines(&self) -> u64 {
        *self.cum.last().unwrap()
    }

    /// Число '\n' в data[..pos].
    pub fn prefix(&self, data: &[u8], pos: u64) -> u64 {
        let pos = pos as usize;
        let blk = pos / BLOCK;
        self.cum[blk] + bytecount::count(&data[blk * BLOCK..pos], b'\n') as u64
    }

    pub fn count_in(&self, data: &[u8], a: u64, b: u64) -> u64 {
        self.prefix(data, b) - self.prefix(data, a)
    }

    /// Смещение сразу после k-го (с нуля) '\n'.
    pub fn after_nl(&self, data: &[u8], k: u64) -> Option<u64> {
        if k >= self.total_newlines() {
            return None;
        }
        let blk = self.cum.partition_point(|&c| c <= k) - 1;
        let start = blk * BLOCK;
        let end = ((blk + 1) * BLOCK).min(data.len());
        let mut r = k - self.cum[blk];
        for p in memchr::memchr_iter(b'\n', &data[start..end]) {
            if r == 0 {
                return Some((start + p + 1) as u64);
            }
            r -= 1;
        }
        None
    }
}

use bigedit_core::search::{find_all, find_next};
use bigedit_core::*;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::time::Instant;

fn main() {
    let path = std::env::args().nth(1).expect("path");
    let pat = std::env::args().nth(2).unwrap_or_else(|| "needle".into());
    let t = Instant::now();
    let mut d = Doc::open(std::path::Path::new(&path)).unwrap();
    println!("open: {:?}, size {} MB", t.elapsed(), d.len() >> 20);
    let t = Instant::now();
    let j = d.spawn_index().unwrap();
    d.set_index(j.rx.recv().unwrap().unwrap());
    println!("index: {:?}, lines {:?}", t.elapsed(), d.total_lines());
    let t = Instant::now();
    println!("goto line 1_000_000: {:?} in {:?}", d.offset_of_line(1_000_000), t.elapsed());
    let (c, g) = (AtomicBool::new(false), AtomicU64::new(0));
    let m = Matcher::compile(&Query { pattern: pat.clone(), ..Default::default() }.with_case()).unwrap();
    let t = Instant::now();
    let r = find_next(&d.snapshot(), &m, 0, &c, &g);
    println!("find_next: {:?} in {:?}", r, t.elapsed());
    let t = Instant::now();
    let r = find_all(&d.snapshot(), &m, &c, &g, usize::MAX);
    println!("find_all: {} matches in {:?}", r.len(), t.elapsed());
    let m = Matcher::compile(&Query { pattern: format!("{pat}-\\d+"), regex: true, case: true, word: false }).unwrap();
    let t = Instant::now();
    let r = find_all(&d.snapshot(), &m, &c, &g, usize::MAX);
    println!("regex find_all: {} matches in {:?}", r.len(), t.elapsed());
}
trait W { fn with_case(self) -> Self; }
impl W for Query { fn with_case(mut self) -> Self { self.case = true; self } }

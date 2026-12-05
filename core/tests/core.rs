use bigedit_core::search::{self, find_all, find_next, find_prev, replace_all, replace_one};
use bigedit_core::*;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64};

fn tmpfile(name: &str, data: &[u8]) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("bigedit_{name}_{}", std::process::id()));
    std::fs::File::create(&p).unwrap().write_all(data).unwrap();
    p
}
fn q(p: &str, regex: bool, case: bool, word: bool) -> Matcher {
    Matcher::compile(&Query { pattern: p.into(), regex, case, word }).unwrap()
}
fn all(d: &Doc) -> Vec<u8> {
    d.read(0, d.len() as usize)
}
fn idx(d: &mut Doc) {
    let j = d.spawn_index().unwrap();
    d.set_index(j.rx.recv().unwrap().unwrap());
}
fn flags() -> (AtomicBool, AtomicU64) {
    (AtomicBool::new(false), AtomicU64::new(0))
}

#[test]
fn edit_undo_redo_and_lines() {
    let p = tmpfile("edit", b"hello\nworld\nlast");
    let mut d = Doc::open(&p).unwrap();
    idx(&mut d);
    assert_eq!(d.total_lines(), Some(3));
    d.insert(5, b" there");
    d.break_run();
    d.delete(0, 1);
    assert_eq!(all(&d), b"ello there\nworld\nlast");
    assert_eq!(d.line_of_offset(11), Some(1));
    assert_eq!(d.offset_of_line(2), Some(17));
    d.undo();
    assert_eq!(all(&d), b"hello there\nworld\nlast");
    d.undo();
    assert_eq!(all(&d), b"hello\nworld\nlast");
    d.redo();
    d.redo();
    assert_eq!(all(&d), b"ello there\nworld\nlast");
    // набор текста склеивается в одну запись undo
    let mut d2 = Doc::open(&p).unwrap();
    for (i, c) in b"abc".iter().enumerate() {
        d2.insert(i as u64, &[*c]);
    }
    assert_eq!(&all(&d2)[..3], b"abc");
    d2.undo();
    assert_eq!(all(&d2), b"hello\nworld\nlast");
}

#[test]
fn search_variants() {
    let p = tmpfile("search", b"Foo foo FOO food\nfoo\r\nbar foo");
    let d = Doc::open(&p).unwrap();
    let s = d.snapshot();
    let (c, g) = flags();
    assert_eq!(find_all(&s, &q("foo", false, true, false), &c, &g, 100).len(), 4);
    assert_eq!(find_all(&s, &q("foo", false, false, false), &c, &g, 100).len(), 6);
    assert_eq!(find_all(&s, &q("foo", false, false, true), &c, &g, 100).len(), 5);
    assert_eq!(find_all(&s, &q(r"^foo$", true, true, false), &c, &g, 100).len(), 1);
    assert_eq!(find_all(&s, &q(r"fo+d", true, true, false), &c, &g, 100).len(), 1);
    let m = q("foo", false, true, false);
    let n = find_next(&s, &m, 1, &c, &g).unwrap();
    assert_eq!(n.start, 4);
    let pv = find_prev(&s, &m, 4, &c, &g);
    assert!(pv.is_none());
    assert_eq!(find_prev(&s, &m, 100, &c, &g).unwrap().start, s.len() - 3);
}

#[test]
fn replace_literal_and_regex() {
    let p = tmpfile("repl", b"a1 b22 c333\na1");
    let mut d = Doc::open(&p).unwrap();
    idx(&mut d);
    let (c, g) = flags();
    let n = replace_all(&mut d, &q("a1", false, true, false), &Replacement { text: "XY".into(), expand: false }, &c, &g, 1000).unwrap();
    assert_eq!(n, 2);
    assert_eq!(all(&d), b"XY b22 c333\nXY");
    assert_eq!(d.total_lines(), Some(2));
    let m = q(r"([a-z])(\d+)", true, true, false);
    let n = replace_all(&mut d, &m, &Replacement { text: "$2$1\\n".into(), expand: true }, &c, &g, 1000).unwrap();
    assert_eq!(n, 2);
    assert_eq!(all(&d), b"XY 22b\n 333c\n\nXY");
    d.undo();
    assert_eq!(all(&d), b"XY b22 c333\nXY");
    // замена одного
    let m = q("b22", false, true, false);
    let mt = find_next(&d.snapshot(), &m, 0, &c, &g).unwrap();
    replace_one(&mut d, &m, mt, &Replacement { text: "Z".into(), expand: false });
    assert_eq!(all(&d), b"XY Z c333\nXY");
}

#[test]
fn save_roundtrip() {
    let p = tmpfile("save", b"one\ntwo\nthree\n");
    let mut d = Doc::open(&p).unwrap();
    d.insert(4, b"2.5\n");
    let job = d.spawn_save(&p).unwrap();
    d.finish_save(job).unwrap();
    assert_eq!(std::fs::read(&p).unwrap(), b"one\n2.5\ntwo\nthree\n");
    assert_eq!(all(&d), b"one\n2.5\ntwo\nthree\n");
    assert!(!d.dirty && !d.can_undo());
    d.insert(0, b">");
    let job = d.spawn_save(&p).unwrap();
    d.finish_save(job).unwrap();
    assert_eq!(std::fs::read(&p).unwrap()[0], b'>');
}

#[test]
fn big_file_window_boundaries() {
    // 40 МБ: матчи на стыках 16-МБ окон и в нескольких кусках
    let line = b"0123456789abcdef-needle-0123456789\n";
    let mut data = Vec::new();
    while data.len() < 40 << 20 {
        data.extend_from_slice(line);
    }
    let want = data.len() / line.len();
    let p = tmpfile("big", &data);
    let mut d = Doc::open(&p).unwrap();
    idx(&mut d);
    assert_eq!(d.total_lines(), Some(want as u64 + 1));
    let (c, g) = flags();
    let m = q("needle", false, true, false);
    let r = find_all(&d.snapshot(), &m, &c, &g, usize::MAX);
    assert_eq!(r.len(), want);
    for w in r.windows(2) {
        assert_eq!(w[1].start - w[0].start, line.len() as u64);
    }
    d.insert(20 << 20, b"needle");
    assert_eq!(find_all(&d.snapshot(), &m, &c, &g, usize::MAX).len(), want + 1);
    let n = replace_all(&mut d, &m, &Replacement { text: "N".into(), expand: false }, &c, &g, usize::MAX - 1).unwrap();
    assert_eq!(n as usize, want + 1);
    assert_eq!(d.len() as usize, data.len() + 6 - (want + 1) * 5);
    assert_eq!(d.line_of_offset(d.len()).unwrap() + 1, d.total_lines().unwrap());
    let _ = search::CHUNK;
}

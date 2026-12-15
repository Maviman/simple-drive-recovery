//! Test harness for src/recover.rs on any OS, against disk image files.
//!   rustc -O --edition 2021 tools/undelete_harness.rs -o /tmp/uh
//!   /tmp/uh <image> <outdir> [deep]      non-interactive: scan, list, recover everything
//!   /tmp/uh <image> --session           interactive session (stdin)
#![allow(dead_code)]
#[path = "../src/recover.rs"]
mod recover;
use std::io::{self, BufRead, Write};

pub fn paint(_c: &str, s: &str) -> String { s.to_string() }
pub fn info(s: &str) { println!("  {}", s); }
pub fn good(s: &str) { println!("  {}", s); }
pub fn warn(s: &str) { println!("  {}", s); }
pub fn bad(s: &str) { println!("  {}", s); }
pub fn head(s: &str) { println!("  {}", s); }
pub fn dim(s: &str) { println!("    {}", s); }
pub fn prompt(msg: &str) -> Option<String> {
    print!("  {}: ", msg);
    let _ = io::stdout().flush();
    let mut s = String::new();
    match io::stdin().lock().read_line(&mut s) { Ok(0) | Err(_) => None, Ok(_) => { println!("{}", s.trim()); Some(s.trim().to_string()) } }
}
pub fn no_default(msg: &str) -> bool { matches!(prompt(msg).as_deref().map(|s| s.to_ascii_lowercase()), Some(ref s) if s.starts_with('y')) }
pub fn user_abort() -> bool { false }
pub fn fmt_bytes(b: u64) -> String {
    let f = b as f64;
    if f >= 1e9 { format!("{:.2} GB", f / 1e9) } else if f >= 1e6 { format!("{:.1} MB", f / 1e6) } else { format!("{} bytes", b) }
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let mut d = recover::Disk::open(&a[0], 0, 512, a[0].clone()).expect("open");
    if a.get(1).map(|s| s.as_str()) == Some("--session") {
        recover::session(&mut d, &|_p| Ok(()));
        return;
    }
    let out = std::path::PathBuf::from(&a[1]);
    let mut vols = recover::find_volumes(&mut d);
    let mut items = Vec::new();
    let mut cov = recover::Covered::default();
    for i in 0..vols.len() {
        let v = vols[i].clone();
        println!("vol {} {:?} off {} len {} {}", i + 1, v.fs, v.off, v.len, v.origin);
        let r = recover::scan_volume(&mut d, i, &v, &mut items, &mut cov, &mut |_, _| true);
        println!("  -> {:?}", r);
    }
    cov.finish();
    if a.get(2).map(|s| s.as_str()) == Some("deep") {
        let nv = vols.len();
        let (found, st) = recover::deep_scan(&mut d, &mut vols, &cov, &items, &mut |_, _| true);
        println!("deep: vbrs {} mft {} fatdirs {} exsets {} newvols {} found {}", st.vbrs, st.mft, st.fat_dirs, st.ex_sets, st.new_vols, found.len());
        items.extend(found);
        for v in &vols[nv..] { println!("lost vol {:?} off {} len {}", v.fs, v.off, v.len); }
    }
    for it in &items { println!("{:<11} {:>9} {:<28} {} {}", it.cond.label(), it.size, it.how, it.path, it.note); }
    let refs: Vec<&recover::Item> = items.iter().filter(|i| i.cond != recover::Cond::NoData).collect();
    let st = recover::recover_items(&mut d, &refs, &out, &mut |_, _| true).expect("recover");
    println!("recovered {} files {} bytes", st.files, st.bytes);
}

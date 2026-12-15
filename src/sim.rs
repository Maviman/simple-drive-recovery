//! Test-only Win32 simulation (compiled on non-Windows hosts only).
//!
//! Lets the real DriveDoctor code run on Linux against disk image files, so the scenarios
//! (dead stick, card reader with no card, bad sectors, write-protect, RAW volume, formatted
//! drive, external HDD...) can be exercised end to end. Every Win32 function DriveDoctor
//! declares is implemented here with the same signature. The machine is described by the text
//! file named in $DD_SIM, re-read on every call so fake external tools (tests/sim/bin) can
//! change it (diskpart "assign" adds a volume line, "attributes ... clear readonly" clears ro):
//!
//!   sys C                       letter of the Windows volume
//!   regwp 1                     StorageDevicePolicies\WriteProtect
//!   disk <n> img=<file> vendor=.. product=.. rev=.. serial=.. bus=USB|SD|MMC|SATA|NVMe|SCSI
//!          removable=0|1 sector=512 size=<bytes, reported capacity; default = image size>
//!          ro=1 (software read-only attribute)  hwro=1 (media/controller write-protect)
//!          offline=1  nomedia=1  dead=1 (every read fails)  bad=<lba>-<lba>,...  mbps=<n>
//!   vol <L> disk=<n> part=<p> [label=..] [free=<pct>] [dirty=1] [pagefile=1] [windows=1]
//!
//! Faults: nomedia -> ERROR_NOT_READY (21), dead -> ERROR_IO_DEVICE (1117), bad sectors ->
//! ERROR_CRC (23), write to ro/hwro -> ERROR_WRITE_PROTECT (19). `size` larger than the image
//! emulates a fake-capacity card: offsets wrap modulo the image size.
#![allow(clippy::missing_safety_doc)]

use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::Mutex;

type HANDLE = *mut c_void;
type BOOL = i32;

// ---------------------------------------------------------------- config
#[derive(Clone, Default)]
pub struct SimDisk { pub n: u32, pub kv: HashMap<String, String> }
#[derive(Clone, Default)]
pub struct SimVol { pub letter: char, pub kv: HashMap<String, String> }
#[derive(Clone, Default)]
pub struct Cfg { pub sys: char, pub regwp: Option<u32>, pub disks: Vec<SimDisk>, pub vols: Vec<SimVol> }

impl SimDisk {
    pub fn get(&self, k: &str) -> &str { self.kv.get(k).map(|s| s.as_str()).unwrap_or("") }
    pub fn flag(&self, k: &str) -> bool { self.get(k) == "1" }
    pub fn img(&self) -> String { self.get("img").to_string() }
    fn img_len(&self) -> u64 { std::fs::metadata(self.img()).map(|m| m.len()).unwrap_or(0) }
    /// Capacity the device reports.
    pub fn size(&self) -> u64 {
        if self.flag("nomedia") { return 0; }
        parse_size(self.get("size")).unwrap_or_else(|| self.img_len())
    }
    pub fn sector(&self) -> u64 { self.get("sector").parse().unwrap_or(512) }
    fn bad(&self) -> Vec<(u64, u64)> {
        self.get("bad").split(',').filter_map(|r| {
            let (a, b) = r.split_once('-')?;
            Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
        }).collect()
    }
}
impl SimVol {
    pub fn get(&self, k: &str) -> &str { self.kv.get(k).map(|s| s.as_str()).unwrap_or("") }
    fn disk(&self) -> u32 { self.get("disk").parse().unwrap_or(999) }
    fn part(&self) -> u32 { self.get("part").parse().unwrap_or(0) }
}

fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() { return None; }
    let (num, mul) = match s.chars().last()? {
        'K' => (&s[..s.len() - 1], 1u64 << 10), 'M' => (&s[..s.len() - 1], 1 << 20),
        'G' => (&s[..s.len() - 1], 1 << 30), 'T' => (&s[..s.len() - 1], 1 << 40), _ => (s, 1),
    };
    num.parse::<u64>().ok().map(|n| n * mul)
}

fn tokens(line: &str) -> Vec<String> {
    let mut v = Vec::new();
    let mut cur = String::new();
    let mut q = false;
    for c in line.chars() {
        match c {
            '"' => q = !q,
            ' ' | '\t' if !q => { if !cur.is_empty() { v.push(std::mem::take(&mut cur)); } }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() { v.push(cur); }
    v
}

pub fn cfg() -> Cfg {
    let mut c = Cfg { sys: 'C', ..Default::default() };
    let Ok(path) = std::env::var("DD_SIM") else { return c };
    let text = std::fs::read_to_string(path).unwrap_or_default();
    for line in text.lines() {
        if line.trim_start().starts_with('#') { continue; }
        let t = tokens(line);
        if t.is_empty() { continue; }
        let kv = |rest: &[String]| rest.iter().filter_map(|x| x.split_once('=').map(|(a, b)| (a.to_string(), b.to_string()))).collect::<HashMap<_, _>>();
        match t[0].as_str() {
            "sys" => c.sys = t.get(1).and_then(|s| s.chars().next()).unwrap_or('C'),
            "regwp" => c.regwp = t.get(1).and_then(|s| s.parse().ok()),
            "disk" => c.disks.push(SimDisk { n: t[1].parse().unwrap_or(999), kv: kv(&t[2..]) }),
            "vol" => c.vols.push(SimVol { letter: t[1].chars().next().unwrap_or('?').to_ascii_uppercase(), kv: kv(&t[2..]) }),
            _ => {}
        }
    }
    c
}

/// Rewrites one key of a disk line in the config file (used for regwp changes).
fn set_regwp(v: u32) {
    let Ok(path) = std::env::var("DD_SIM") else { return };
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let mut out: Vec<String> = text.lines().filter(|l| !l.trim_start().starts_with("regwp")).map(|s| s.to_string()).collect();
    out.push(format!("regwp {}", v));
    let _ = std::fs::write(&path, out.join("\n") + "\n");
}

// ---------------------------------------------------------------- partition layout from the image
pub struct SimPart { pub number: u32, pub offset: u64, pub length: u64, pub mbr_type: u8 }

fn read_img(d: &SimDisk, off: u64, len: usize) -> Vec<u8> {
    let mut b = vec![0u8; len];
    if let Ok(mut f) = std::fs::File::open(d.img()) {
        let il = d.img_len().max(1);
        let _ = f.seek(SeekFrom::Start(off % il));
        let _ = f.read(&mut b);
    }
    b
}

/// (style 0 MBR / 1 GPT / 2 RAW, partitions)
pub fn layout(d: &SimDisk) -> (u32, Vec<SimPart>) {
    let s0 = read_img(d, 0, 512);
    if s0[510] != 0x55 || s0[511] != 0xAA { return (2, vec![]); }
    // a boot sector at LBA 0 (superfloppy) has no table; Windows reports MBR with one partition
    if &s0[3..11] == b"NTFS    " || &s0[3..11] == b"EXFAT   " || &s0[82..87] == b"FAT32" || &s0[54..57] == b"FAT" {
        return (0, vec![SimPart { number: 1, offset: 0, length: d.size(), mbr_type: 0x0C }]);
    }
    let mut v = Vec::new();
    let mut gpt = false;
    for i in 0..4 {
        let e = 446 + i * 16;
        let ty = s0[e + 4];
        if ty == 0xEE { gpt = true; break; }
        let lba = u32::from_le_bytes(s0[e + 8..e + 12].try_into().unwrap()) as u64;
        let cnt = u32::from_le_bytes(s0[e + 12..e + 16].try_into().unwrap()) as u64;
        if ty != 0 && cnt != 0 { v.push(SimPart { number: i as u32 + 1, offset: lba * 512, length: cnt * 512, mbr_type: ty }); }
    }
    if !gpt { return (0, v); }
    let h = read_img(d, 512, 512);
    if &h[0..8] != b"EFI PART" { return (1, vec![]); }
    let ent_lba = u64::from_le_bytes(h[72..80].try_into().unwrap());
    let n = u32::from_le_bytes(h[80..84].try_into().unwrap()) as usize;
    let sz = u32::from_le_bytes(h[84..88].try_into().unwrap()) as usize;
    let ents = read_img(d, ent_lba * 512, n.min(128) * sz);
    let mut out = Vec::new();
    for i in 0..n.min(128) {
        let e = &ents[i * sz..i * sz + sz];
        if e[0..16].iter().all(|&b| b == 0) { continue; }
        let a = u64::from_le_bytes(e[32..40].try_into().unwrap());
        let b = u64::from_le_bytes(e[40..48].try_into().unwrap());
        out.push(SimPart { number: out.len() as u32 + 1, offset: a * 512, length: (b - a + 1) * 512, mbr_type: 0 });
    }
    (1, out)
}

pub fn vol_fs(c: &Cfg, v: &SimVol) -> Option<(String, u64)> {
    let d = c.disks.iter().find(|d| d.n == v.disk())?;
    let (_, parts) = layout(d);
    let p = parts.iter().find(|p| p.number == v.part())?;
    let b = read_img(d, p.offset, 512);
    if b[510] != 0x55 || b[511] != 0xAA { return Some((String::new(), p.length)); }
    let fs = if &b[3..11] == b"NTFS    " { "NTFS" } else if &b[3..11] == b"EXFAT   " { "exFAT" }
        else if &b[82..87] == b"FAT32" { "FAT32" } else if &b[54..57] == b"FAT" { "FAT" } else { "" };
    Some((fs.to_string(), p.length))
}

// ---------------------------------------------------------------- handles
enum H { Disk { n: u32, pos: u64, write: bool }, Vol { letter: char }, Con }
struct State { next: usize, h: HashMap<usize, H>, allocs: HashMap<usize, usize>, last: u32 }
static ST: Mutex<Option<State>> = Mutex::new(None);
fn st<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut g = ST.lock().unwrap();
    let s = g.get_or_insert_with(|| State { next: 0x1000, h: HashMap::new(), allocs: HashMap::new(), last: 0 });
    f(s)
}
fn fail(e: u32) -> BOOL { st(|s| s.last = e); 0 }
fn wstr(p: *const u16) -> String {
    if p.is_null() { return String::new(); }
    let mut n = 0;
    unsafe { while *p.add(n) != 0 { n += 1; } String::from_utf16_lossy(std::slice::from_raw_parts(p, n)) }
}
fn put_w(dst: *mut u16, cap: u32, s: &str) {
    if dst.is_null() { return; }
    let w: Vec<u16> = s.encode_utf16().collect();
    let n = w.len().min(cap as usize - 1);
    unsafe { std::ptr::copy_nonoverlapping(w.as_ptr(), dst, n); *dst.add(n) = 0; }
}

pub unsafe fn CreateFileW(name: *const u16, access: u32, _share: u32, _sa: *mut c_void, _disp: u32, _flags: u32, _t: HANDLE) -> HANDLE {
    let p = wstr(name);
    let c = cfg();
    let h = if let Some(n) = p.strip_prefix(r"\\.\PhysicalDrive").and_then(|x| x.parse::<u32>().ok()) {
        if !c.disks.iter().any(|d| d.n == n) { fail(2); return -1isize as HANDLE; }
        H::Disk { n, pos: 0, write: access & 0x4000_0000 != 0 }
    } else if p.len() == 6 && p.starts_with(r"\\.\") && p.ends_with(':') {
        let l = p.chars().nth(4).unwrap().to_ascii_uppercase();
        if !c.vols.iter().any(|v| v.letter == l) && l != c.sys { fail(2); return -1isize as HANDLE; }
        H::Vol { letter: l }
    } else {
        fail(2);
        return -1isize as HANDLE;
    };
    st(|s| { let id = s.next; s.next += 4; s.h.insert(id, h); id as HANDLE })
}
pub unsafe fn CloseHandle(h: HANDLE) -> BOOL { st(|s| { s.h.remove(&(h as usize)); }); 1 }
pub unsafe fn SetFilePointerEx(h: HANDLE, dist: i64, newpos: *mut i64, _m: u32) -> BOOL {
    st(|s| if let Some(H::Disk { pos, .. }) = s.h.get_mut(&(h as usize)) { *pos = dist as u64; });
    if !newpos.is_null() { *newpos = dist; }
    1
}
fn disk_of(h: HANDLE) -> Option<(u32, u64, bool)> {
    st(|s| match s.h.get(&(h as usize)) { Some(H::Disk { n, pos, write }) => Some((*n, *pos, *write)), _ => None })
}
fn io_check(d: &SimDisk, pos: u64, len: u64, write: bool) -> Result<(), u32> {
    if d.flag("nomedia") { return Err(21); }
    if d.flag("dead") { std::thread::sleep(std::time::Duration::from_millis(20)); return Err(1117); }
    if write && (d.flag("ro") || d.flag("hwro")) { return Err(19); }
    if !write {
        let s = d.sector();
        let (a, b) = (pos / s, (pos + len + s - 1) / s);
        if d.bad().iter().any(|&(x, y)| x < b && a < y) { return Err(23); }
    }
    Ok(())
}
fn throttle(d: &SimDisk, len: u64) {
    if let Ok(m) = d.get("mbps").parse::<f64>() { if m > 0.0 { std::thread::sleep(std::time::Duration::from_secs_f64(len as f64 / (m * 1e6))); } }
}
pub unsafe fn ReadFile(h: HANDLE, buf: *mut c_void, n: u32, done: *mut u32, _ov: *mut c_void) -> BOOL {
    let Some((dn, pos, _)) = disk_of(h) else { return fail(6) };
    let c = cfg();
    let Some(d) = c.disks.iter().find(|d| d.n == dn) else { return fail(21) };
    if let Err(e) = io_check(d, pos, n as u64, false) { return fail(e); }
    let size = d.size();
    let len = (n as u64).min(size.saturating_sub(pos)) as usize;
    let b = read_img(d, pos, len);
    std::ptr::copy_nonoverlapping(b.as_ptr(), buf as *mut u8, len);
    throttle(d, len as u64);
    st(|s| if let Some(H::Disk { pos, .. }) = s.h.get_mut(&(h as usize)) { *pos += len as u64; });
    if !done.is_null() { *done = len as u32; }
    1
}
pub unsafe fn WriteFile(h: HANDLE, buf: *const c_void, n: u32, done: *mut u32, _ov: *mut c_void) -> BOOL {
    let Some((dn, pos, w)) = disk_of(h) else { return fail(6) };
    if !w { return fail(5); }
    let c = cfg();
    let Some(d) = c.disks.iter().find(|d| d.n == dn) else { return fail(21) };
    if let Err(e) = io_check(d, pos, n as u64, true) { return fail(e); }
    let size = d.size();
    let len = (n as u64).min(size.saturating_sub(pos)) as usize;
    let il = d.img_len().max(1);
    if let Ok(mut f) = OpenOptions::new().write(true).open(d.img()) {
        let data = std::slice::from_raw_parts(buf as *const u8, len);
        // fake-capacity cards: addresses past the real flash wrap around
        let mut o = 0;
        while o < len {
            let at = (pos + o as u64) % il;
            let k = ((il - at) as usize).min(len - o);
            let _ = f.seek(SeekFrom::Start(at));
            let _ = f.write_all(&data[o..o + k]);
            o += k;
        }
    }
    st(|s| if let Some(H::Disk { pos, .. }) = s.h.get_mut(&(h as usize)) { *pos += len as u64; });
    if !done.is_null() { *done = len as u32; }
    1
}
pub unsafe fn FlushFileBuffers(_h: HANDLE) -> BOOL { 1 }
pub unsafe fn GetLastError() -> u32 { st(|s| s.last) }

unsafe fn out_bytes(out: *mut c_void, outsz: u32, ret: *mut u32, b: &[u8]) -> BOOL {
    if (outsz as usize) < b.len().min(8) { return fail(122); }
    let n = b.len().min(outsz as usize);
    std::ptr::copy_nonoverlapping(b.as_ptr(), out as *mut u8, n);
    if !ret.is_null() { *ret = n as u32; }
    1
}

pub unsafe fn DeviceIoControl(h: HANDLE, code: u32, _inb: *const c_void, _insz: u32, out: *mut c_void, outsz: u32, ret: *mut u32, _ov: *mut c_void) -> BOOL {
    let c = cfg();
    let which = st(|s| match s.h.get(&(h as usize)) { Some(H::Disk { n, .. }) => Some((Some(*n), None)), Some(H::Vol { letter }) => Some((None, Some(*letter))), _ => None });
    let Some((dn, vl)) = which else { return fail(6) };
    if let Some(l) = vl {
        let v = c.vols.iter().find(|v| v.letter == l);
        return match code {
            0x002D_1080 => { // IOCTL_STORAGE_GET_DEVICE_NUMBER
                let (disk, part) = match v { Some(v) => (v.disk(), v.part()), None => (0, 3) };
                let mut b = vec![0u8; 12];
                b[0..4].copy_from_slice(&7u32.to_le_bytes());
                b[4..8].copy_from_slice(&disk.to_le_bytes());
                b[8..12].copy_from_slice(&part.to_le_bytes());
                out_bytes(out, outsz, ret, &b)
            }
            0x0009_0078 => { // FSCTL_IS_VOLUME_DIRTY
                let d = v.map(|v| v.get("dirty") == "1").unwrap_or(false) as u32;
                out_bytes(out, outsz, ret, &d.to_le_bytes())
            }
            _ => fail(1),
        };
    }
    let n = dn.unwrap();
    let Some(d) = c.disks.iter().find(|d| d.n == n) else { return fail(2) };
    match code {
        0x002D_1400 => { // IOCTL_STORAGE_QUERY_PROPERTY -> STORAGE_DEVICE_DESCRIPTOR
            let mut b = vec![0u8; 40];
            let add = |b: &mut Vec<u8>, at: usize, s: &str| { if s.is_empty() { return; } let o = b.len() as u32; b[at..at + 4].copy_from_slice(&o.to_le_bytes()); b.extend_from_slice(s.as_bytes()); b.push(0); };
            add(&mut b, 12, d.get("vendor"));
            add(&mut b, 16, d.get("product"));
            add(&mut b, 20, d.get("rev"));
            add(&mut b, 24, d.get("serial"));
            b[10] = d.flag("removable") as u8;
            let bus: u32 = match d.get("bus") { "USB" => 7, "SD" => 0xC, "MMC" => 0xD, "SATA" => 0xB, "NVMe" => 0x11, "SCSI" => 1, "ATA" => 3, _ => 0 };
            b[28..32].copy_from_slice(&bus.to_le_bytes());
            let l = b.len() as u32;
            b[0..4].copy_from_slice(&40u32.to_le_bytes());
            b[4..8].copy_from_slice(&l.to_le_bytes());
            out_bytes(out, outsz, ret, &b)
        }
        0x0007_405C => { if d.flag("nomedia") { return fail(21); } out_bytes(out, outsz, ret, &d.size().to_le_bytes()) }
        0x0007_00A0 => { // GEOMETRY_EX
            if d.flag("nomedia") { return fail(21); }
            let mut b = vec![0u8; 32];
            let media: u32 = if d.flag("removable") { 11 } else { 12 };
            b[8..12].copy_from_slice(&media.to_le_bytes());
            b[20..24].copy_from_slice(&(d.sector() as u32).to_le_bytes());
            b[24..32].copy_from_slice(&d.size().to_le_bytes());
            out_bytes(out, outsz, ret, &b)
        }
        0x0007_0050 => { // DRIVE_LAYOUT_EX
            if d.flag("nomedia") { return fail(21); }
            if d.flag("dead") { return fail(1117); }
            let (style, parts) = layout(d);
            let mut b = vec![0u8; 48 + 144 * parts.len()];
            b[0..4].copy_from_slice(&style.to_le_bytes());
            b[4..8].copy_from_slice(&(parts.len() as u32).to_le_bytes());
            for (i, p) in parts.iter().enumerate() {
                let e = 48 + i * 144;
                b[e..e + 4].copy_from_slice(&style.to_le_bytes());
                b[e + 8..e + 16].copy_from_slice(&p.offset.to_le_bytes());
                b[e + 16..e + 24].copy_from_slice(&p.length.to_le_bytes());
                b[e + 24..e + 28].copy_from_slice(&p.number.to_le_bytes());
                b[e + 32] = if style == 0 { p.mbr_type } else { 1 };
            }
            out_bytes(out, outsz, ret, &b)
        }
        0x0007_00F0 => { // GET_DISK_ATTRIBUTES
            let mut b = vec![0u8; 16];
            let a: u64 = d.flag("offline") as u64 | ((d.flag("ro") as u64) << 1);
            b[8..16].copy_from_slice(&a.to_le_bytes());
            out_bytes(out, outsz, ret, &b)
        }
        0x0007_0024 => { if d.flag("hwro") || d.flag("ro") { fail(19) } else { 1 } } // IS_WRITABLE
        _ => fail(1),
    }
}

pub unsafe fn VirtualAlloc(_a: *mut c_void, size: usize, _t: u32, _p: u32) -> *mut c_void {
    let l = std::alloc::Layout::from_size_align(size.max(1), 4096).unwrap();
    let p = std::alloc::alloc_zeroed(l);
    st(|s| s.allocs.insert(p as usize, size.max(1)));
    p as *mut c_void
}
pub unsafe fn VirtualFree(a: *mut c_void, _s: usize, _t: u32) -> BOOL {
    if let Some(sz) = st(|s| s.allocs.remove(&(a as usize))) {
        std::alloc::dealloc(a as *mut u8, std::alloc::Layout::from_size_align(sz, 4096).unwrap());
    }
    1
}

// ---------------------------------------------------------------- console: plain mode, no key events
pub unsafe fn GetStdHandle(_n: u32) -> HANDLE { st(|s| { s.h.insert(0x10, H::Con); }); 0x10 as HANDLE }
pub unsafe fn GetConsoleMode(_h: HANDLE, _m: *mut u32) -> BOOL { 0 }
pub unsafe fn SetConsoleMode(_h: HANDLE, _m: u32) -> BOOL { 0 }
pub unsafe fn GetNumberOfConsoleInputEvents(_h: HANDLE, n: *mut u32) -> BOOL { *n = 0; 1 }
pub unsafe fn ReadConsoleInputW(_h: HANDLE, _b: *mut super::InputRecord, _l: u32, r: *mut u32) -> BOOL { *r = 0; 0 }
pub unsafe fn SetConsoleTitleW(_t: *const u16) -> BOOL { 1 }
pub unsafe fn GetConsoleScreenBufferInfo(_h: HANDLE, _i: *mut c_void) -> BOOL { 0 }
pub unsafe fn FlushConsoleInputBuffer(_h: HANDLE) -> BOOL { 1 }
pub unsafe fn GetConsoleWindow() -> *mut c_void { std::ptr::null_mut() }

// ---------------------------------------------------------------- volumes and files
fn vol_for_root(root: &str) -> Option<(Cfg, SimVol)> {
    let l = root.chars().next()?.to_ascii_uppercase();
    let c = cfg();
    let v = c.vols.iter().find(|v| v.letter == l)?.clone();
    Some((c, v))
}
pub unsafe fn GetVolumeInformationW(root: *const u16, name: *mut u16, namesz: u32, serial: *mut u32, _mc: *mut u32, _fl: *mut u32, fs: *mut u16, fssz: u32) -> BOOL {
    let r = wstr(root);
    let Some((c, v)) = vol_for_root(&r) else {
        if r.starts_with(cfg().sys) { put_w(name, namesz, "Windows"); put_w(fs, fssz, "NTFS"); return 1; }
        return fail(3);
    };
    match vol_fs(&c, &v) {
        Some((f, _)) if !f.is_empty() => {
            put_w(name, namesz, v.get("label"));
            put_w(fs, fssz, &f);
            if !serial.is_null() { *serial = 0x1234_ABCD; }
            1
        }
        _ => fail(1005), // ERROR_UNRECOGNIZED_VOLUME
    }
}
pub unsafe fn GetDiskFreeSpaceExW(root: *const u16, avail: *mut u64, total: *mut u64, free: *mut u64) -> BOOL {
    let Some((c, v)) = vol_for_root(&wstr(root)) else { return fail(3) };
    let Some((f, len)) = vol_fs(&c, &v) else { return fail(3) };
    if f.is_empty() { return fail(1005); }
    let pct: f64 = v.get("free").parse().unwrap_or(50.0);
    let fr = (len as f64 * pct / 100.0) as u64;
    if !avail.is_null() { *avail = fr; }
    if !total.is_null() { *total = len; }
    if !free.is_null() { *free = fr; }
    1
}
pub unsafe fn GetFileAttributesW(name: *const u16) -> u32 {
    let p = wstr(name);
    let c = cfg();
    let b = p.as_bytes();
    if b.len() >= 3 && b[1] == b':' && b[2] == b'\\' {
        let l = (b[0] as char).to_ascii_uppercase();
        let rest = p[3..].to_ascii_lowercase();
        let v = c.vols.iter().find(|v| v.letter == l);
        if l == c.sys { return 0x10; }
        let Some(v) = v else { return 0xFFFF_FFFF };
        return match rest.as_str() {
            "" => 0x10,
            "pagefile.sys" | "swapfile.sys" => if v.get("pagefile") == "1" { 0x20 } else { 0xFFFF_FFFF },
            r"windows\system32\ntoskrnl.exe" => if v.get("windows") == "1" { 0x20 } else { 0xFFFF_FFFF },
            _ => if std::path::Path::new(&p).exists() { 0x20 } else { 0xFFFF_FFFF },
        };
    }
    if std::path::Path::new(&p).exists() { 0x20 } else { 0xFFFF_FFFF }
}
pub unsafe fn GetCurrentProcess() -> HANDLE { -1isize as HANDLE }
pub unsafe fn GetLogicalDrives() -> u32 {
    let c = cfg();
    let mut m = 1u32 << (c.sys as u8 - b'A');
    for v in &c.vols { m |= 1 << (v.letter as u8 - b'A'); }
    m
}
pub unsafe fn GetWindowsDirectoryW(buf: *mut u16, size: u32) -> u32 { put_w(buf, size, &format!("{}:\\Windows", cfg().sys)); 10 }

// ---------------------------------------------------------------- token, registry, shell
pub unsafe fn OpenProcessToken(_p: HANDLE, _a: u32, tok: *mut HANDLE) -> BOOL { *tok = 0x20 as HANDLE; 1 }
pub unsafe fn GetTokenInformation(_t: HANDLE, _c: u32, info: *mut c_void, _l: u32, _r: *mut u32) -> BOOL { *(info as *mut u32) = 1; 1 }
pub unsafe fn RegGetValueW(_k: isize, _s: *const u16, _v: *const u16, _f: u32, ty: *mut u32, data: *mut c_void, _len: *mut u32) -> i32 {
    match cfg().regwp {
        Some(v) => { if !ty.is_null() { *ty = 4; } *(data as *mut u32) = v; 0 }
        None => 2,
    }
}
pub unsafe fn RegSetKeyValueW(_k: isize, _s: *const u16, _v: *const u16, _t: u32, data: *const c_void, _l: u32) -> i32 {
    set_regwp(*(data as *const u32));
    0
}
pub unsafe fn SHFormatDrive(_h: *mut c_void, drive: u32, _f: u32, _o: u32) -> u32 {
    println!("[sim] Windows Format dialog opened for {}:", (b'A' + drive as u8) as char);
    0
}
pub unsafe fn SHObjectProperties(_h: *mut c_void, _k: u32, name: *const u16, page: *const u16) -> BOOL {
    println!("[sim] Properties window opened: {} page {}", wstr(name), wstr(page));
    1
}
pub unsafe fn ShellExecuteW(_h: *mut c_void, op: *const u16, file: *const u16, params: *const u16, _d: *const u16, _s: i32) -> isize {
    println!("[sim] ShellExecute {} {} {}", wstr(op), wstr(file), wstr(params));
    42
}

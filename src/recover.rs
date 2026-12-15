//! Read-only file recovery ("undelete") engine.
//!
//! The source disk is opened for reading only (std `OpenOptions::read`, i.e. GENERIC_READ);
//! nothing in this module ever writes to it. Recovered files are written to a folder the
//! caller has checked is on a different disk.
//!
//! What it finds:
//!   * FAT12/16/32: directory entries marked deleted (0xE5), with long names rebuilt from the
//!     deleted LFN entries (the lost first character of the 8.3 name is recovered from the LFN
//!     checksum). The FAT chain is zeroed on delete, so data is read as the run of *free*
//!     clusters starting at the first cluster (what every FAT undelete tool assumes).
//!   * exFAT: file entry sets with the InUse bit cleared. Files flagged NoFatChain are
//!     contiguous and come back exactly; others use the FAT chain if it is still intact.
//!   * NTFS: MFT records not in use. The data runs survive deletion, so fragmented files come
//!     back too; clusters that $Bitmap shows as reused are reported.
//!   * Recycle Bin ($RECYCLE.BIN): $R files get their original path from the matching $I file.
//!   * Deep scan (formatted cards/disks, deleted partitions): one sequential pass over the whole
//!     disk looking for boot sectors (lost volumes, NTFS backup boot sector), NTFS FILE records,
//!     FAT directory sectors and exFAT entry sets that no longer belong to a live file system.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::{bad, dim, fmt_bytes, good, head, info, no_default, prompt, user_abort, warn};

fn le16(b: &[u8], o: usize) -> u16 { u16::from_le_bytes([b[o], b[o + 1]]) }
fn le32(b: &[u8], o: usize) -> u32 { u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) }
fn le64(b: &[u8], o: usize) -> u64 { u64::from_le_bytes(b[o..o + 8].try_into().unwrap()) }

// ===================================================================== source device (read-only)
const BLK: u64 = 1 << 20;

pub struct Disk {
    f: File,
    pub size: u64,
    pub sector: u64,
    pub label: String,
    pub bad_sectors: u64,
    blk: Vec<u8>,
    blk_off: u64,
    /// Test builds only: (dead, bad LBA ranges) from the $DD_SIM machine description.
    #[cfg(not(windows))]
    faults: (bool, Vec<(u64, u64)>),
}

/// Test builds only: maps `\\.\PhysicalDriveN` to the image file named in $DD_SIM and returns
/// the faults to inject. Any other path (an image file) is opened as is.
#[cfg(not(windows))]
fn sim_map(path: &str) -> (String, (bool, Vec<(u64, u64)>)) {
    let none = (path.to_string(), (false, Vec::new()));
    let Some(n) = path.strip_prefix(r"\\.\PhysicalDrive") else { return none };
    let Ok(cfg) = std::env::var("DD_SIM") else { return none };
    for line in fs::read_to_string(cfg).unwrap_or_default().lines() {
        let t: Vec<&str> = line.split_whitespace().collect();
        if t.len() < 2 || t[0] != "disk" || t[1] != n { continue; }
        let get = |k: &str| t.iter().find_map(|x| x.strip_prefix(&format!("{}=", k))).unwrap_or("");
        let bad = get("bad").split(',').filter_map(|r| { let (a, b) = r.split_once('-')?; Some((a.parse().ok()?, b.parse().ok()?)) }).collect();
        return (get("img").to_string(), (get("dead") == "1" || get("nomedia") == "1", bad));
    }
    none
}

impl Disk {
    /// Opens a physical drive (`\\.\PhysicalDriveN`, size from IOCTL) or an image file
    /// (size 0 = take the file length). Read access only.
    pub fn open(path: &str, size: u64, sector: u64, label: String) -> io::Result<Disk> {
        #[cfg(not(windows))]
        let (path, faults) = sim_map(path);
        #[cfg(not(windows))]
        let path = path.as_str();
        let mut f = OpenOptions::new().read(true).open(path)?;
        let size = if size > 0 { size } else { f.seek(SeekFrom::End(0))? };
        let sector = if sector >= 512 && sector.is_power_of_two() { sector } else { 512 };
        Ok(Disk { f, size, sector, label, bad_sectors: 0, blk: vec![0; BLK as usize], blk_off: u64::MAX,
            #[cfg(not(windows))] faults })
    }

    fn raw(&mut self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        #[cfg(not(windows))]
        {
            let (a, b) = (off / 512, (off + buf.len() as u64 + 511) / 512);
            if self.faults.0 || self.faults.1.iter().any(|&(x, y)| x < b && a < y) {
                return Err(io::Error::new(io::ErrorKind::Other, "simulated CRC error"));
            }
        }
        self.f.seek(SeekFrom::Start(off))?;
        let mut done = 0;
        while done < buf.len() {
            match self.f.read(&mut buf[done..]) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        buf[done..].fill(0);
        Ok(())
    }

    /// Sector-aligned read. Unreadable sectors are zero-filled and counted.
    pub fn read_chunk(&mut self, off: u64, buf: &mut [u8]) {
        if self.raw(off, buf).is_ok() { return; }
        let s = self.sector as usize;
        let mut i = 0;
        while i < buf.len() {
            let end = (i + s).min(buf.len());
            if self.raw(off + i as u64, &mut buf[i..end]).is_err() {
                buf[i..end].fill(0);
                self.bad_sectors += 1;
            }
            i = end;
        }
    }

    /// Unaligned read through a 1 MiB block cache. Past the end reads as zeros.
    pub fn read(&mut self, mut off: u64, buf: &mut [u8]) {
        let mut pos = 0;
        while pos < buf.len() {
            if off >= self.size { buf[pos..].fill(0); return; }
            let b = off / BLK * BLK;
            if b != self.blk_off {
                let mut len = (self.size - b).min(BLK);
                len = (len + self.sector - 1) / self.sector * self.sector;
                let len = len.min(BLK) as usize;
                let mut blk = std::mem::take(&mut self.blk);
                self.read_chunk(b, &mut blk[..len]);
                blk[len..].fill(0);
                self.blk = blk;
                self.blk_off = b;
            }
            let i = (off - b) as usize;
            let n = (BLK as usize - i).min(buf.len() - pos);
            buf[pos..pos + n].copy_from_slice(&self.blk[i..i + n]);
            pos += n;
            off += n as u64;
        }
    }

    pub fn bytes(&mut self, off: u64, len: usize) -> Vec<u8> {
        let mut v = vec![0u8; len];
        self.read(off, &mut v);
        v
    }
}

// ===================================================================== results
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cond {
    /// Data clusters are free and were located with certainty (NTFS runs, exFAT contiguous/chain).
    Good,
    /// Located by the contiguous-free-clusters assumption (FAT, formatted volumes).
    Likely,
    /// Some or all of the data clusters are in use by another file now.
    Overwritten,
    /// Nothing to read (no start cluster, encrypted, ...).
    NoData,
}

impl Cond {
    pub fn label(&self) -> &'static str {
        match self { Cond::Good => "good", Cond::Likely => "likely", Cond::Overwritten => "overwritten", Cond::NoData => "no data" }
    }
}

#[derive(Clone)]
pub enum Data {
    /// (absolute disk offset or u64::MAX for zeros, length)
    Runs(Vec<(u64, u64)>),
    Inline(Vec<u8>),
}

#[derive(Clone)]
pub struct Item {
    pub path: String,
    pub size: u64,
    pub mtime: Option<i64>,
    pub how: &'static str,
    pub cond: Cond,
    pub note: String,
    pub data: Data,
}

impl Item {
    fn first_off(&self) -> u64 {
        match &self.data { Data::Runs(r) => r.iter().find(|x| x.0 != u64::MAX).map(|x| x.0).unwrap_or(0), Data::Inline(_) => 0 }
    }
    pub fn ext(&self) -> String {
        let name = self.path.rsplit('/').next().unwrap_or("");
        match name.rfind('.') { Some(i) if i > 0 => name[i + 1..].to_ascii_lowercase(), _ => String::new() }
    }
}

fn push_run(runs: &mut Vec<(u64, u64)>, off: u64, len: u64) {
    if len == 0 { return; }
    if let Some(last) = runs.last_mut() {
        if off != u64::MAX && last.0 != u64::MAX && last.0 + last.1 == off { last.1 += len; return; }
        if off == u64::MAX && last.0 == u64::MAX { last.1 += len; return; }
    }
    runs.push((off, len));
}

fn trim_runs(runs: &mut Vec<(u64, u64)>, size: u64) {
    let mut left = size;
    let mut out = Vec::new();
    for &(o, l) in runs.iter() {
        if left == 0 { break; }
        let n = l.min(left);
        out.push((o, n));
        left -= n;
    }
    *runs = out;
}

/// Disk byte ranges already covered by a live directory walk / MFT; the deep scan skips them.
#[derive(Default)]
pub struct Covered { r: Vec<(u64, u64)>, sorted: bool }
impl Covered {
    fn add(&mut self, off: u64, len: u64) { if len > 0 { self.r.push((off, off + len)); self.sorted = false; } }
    pub fn finish(&mut self) {
        self.r.sort();
        let mut m: Vec<(u64, u64)> = Vec::new();
        for &(a, b) in &self.r {
            if let Some(l) = m.last_mut() { if a <= l.1 { l.1 = l.1.max(b); continue; } }
            m.push((a, b));
        }
        self.r = m;
        self.sorted = true;
    }
    fn contains(&self, off: u64) -> bool {
        let i = self.r.partition_point(|x| x.0 <= off);
        i > 0 && off < self.r[i - 1].1
    }
}

// ===================================================================== time helpers
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

pub fn fmt_time(t: i64) -> String {
    let days = t.div_euclid(86400);
    let secs = t.rem_euclid(86400);
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{:04}-{:02}-{:02} {:02}:{:02}", y, m, d, secs / 3600, secs / 60 % 60)
}

fn dos_time(date: u16, time: u16) -> Option<i64> {
    if date == 0 { return None; }
    let (y, m, d) = (1980 + (date >> 9) as i64, ((date >> 5) & 15) as i64, (date & 31) as i64);
    if !(1..=12).contains(&m) || d == 0 { return None; }
    let (h, mi, s) = ((time >> 11) as i64, ((time >> 5) & 63) as i64, ((time & 31) * 2) as i64);
    Some(days_from_civil(y, m, d) * 86400 + h * 3600 + mi * 60 + s)
}

fn filetime(ft: u64) -> Option<i64> {
    if ft == 0 { return None; }
    let t = (ft / 10_000_000) as i64 - 11_644_473_600;
    if (0..4_102_444_800).contains(&t) { Some(t) } else { None }
}

fn utf16(b: &[u8]) -> String {
    let w: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    String::from_utf16_lossy(&w)
}

// ===================================================================== volumes and partitions
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fs { Fat(u8), ExFat, Ntfs }

impl Fs {
    pub fn name(&self) -> String {
        match self { Fs::Fat(n) => format!("FAT{}", n), Fs::ExFat => "exFAT".into(), Fs::Ntfs => "NTFS".into() }
    }
}

#[derive(Clone)]
pub struct VolRef {
    pub off: u64,
    pub len: u64,
    pub fs: Option<Fs>,
    pub origin: String,
    /// Boot sector to use (the backup one when the primary is gone).
    pub boot: Vec<u8>,
    /// Walk live files too (the volume was lost, so everything on it is "deleted").
    pub lost: bool,
    /// Browse mode: list live files (as "on disk") next to the deleted ones.
    pub browse: bool,
}

pub fn detect_fs(b: &[u8]) -> Option<Fs> {
    if b.len() < 512 || b[510] != 0x55 || b[511] != 0xAA { return None; }
    if &b[3..11] == b"NTFS    " {
        let bps = le16(b, 11);
        if bps >= 256 && bps <= 4096 && bps.is_power_of_two() && b[13] != 0 { return Some(Fs::Ntfs); }
        return None;
    }
    if &b[3..11] == b"EXFAT   " {
        if b[108] >= 9 && b[108] <= 12 && b[109] <= 25 { return Some(Fs::ExFat); }
        return None;
    }
    FatGeo::parse(b, 0).map(|g| Fs::Fat(g.kind))
}

fn vol_from(d: &mut Disk, off: u64, len: u64, origin: String) -> VolRef {
    let boot = d.bytes(off, 512);
    let fs = detect_fs(&boot);
    VolRef { off, len, fs, origin, boot, lost: false, browse: false }
}

/// Partitions from the MBR/GPT, or the whole disk when sector 0 is itself a boot sector.
pub fn find_volumes(d: &mut Disk) -> Vec<VolRef> {
    let s0 = d.bytes(0, 512);
    let mut v = Vec::new();
    if detect_fs(&s0).is_some() {
        let size = d.size;
        v.push(vol_from(d, 0, size, "whole disk (no partition table)".into()));
        return v;
    }
    if s0[510] != 0x55 || s0[511] != 0xAA { return v; }
    let mut gpt = false;
    for i in 0..4 {
        let e = 446 + i * 16;
        let ty = s0[e + 4];
        let lba = le32(&s0, e + 8) as u64;
        let cnt = le32(&s0, e + 12) as u64;
        if ty == 0xEE { gpt = true; continue; }
        if ty == 0 || cnt == 0 { continue; }
        if ty == 0x05 || ty == 0x0F || ty == 0x85 {
            // extended partition: walk the EBR chain
            let ext = lba;
            let mut next = lba;
            for _ in 0..128 {
                let ebr = d.bytes(next * 512, 512);
                if ebr[510] != 0x55 || ebr[511] != 0xAA { break; }
                let (t1, l1, c1) = (ebr[446 + 4], le32(&ebr, 446 + 8) as u64, le32(&ebr, 446 + 12) as u64);
                if t1 != 0 && c1 > 0 {
                    let off = (next + l1) * 512;
                    v.push(vol_from(d, off, c1 * 512, format!("logical partition (type {:02X})", t1)));
                }
                let l2 = le32(&ebr, 462 + 8) as u64;
                if ebr[462 + 4] == 0 || l2 == 0 { break; }
                next = ext + l2;
            }
            continue;
        }
        v.push(vol_from(d, lba * 512, cnt * 512, format!("MBR partition {} (type {:02X})", i + 1, ty)));
    }
    if gpt {
        for ss in [d.sector, 512, 4096] {
            let h = d.bytes(ss, 512);
            if &h[0..8] != b"EFI PART" { continue; }
            let elba = le64(&h, 72);
            let n = le32(&h, 80).min(256) as usize;
            let esz = le32(&h, 84) as usize;
            if !(128..=1024).contains(&esz) { break; }
            let tab = d.bytes(elba * ss, n * esz);
            for i in 0..n {
                let e = &tab[i * esz..(i + 1) * esz];
                if e[0..16].iter().all(|&x| x == 0) { continue; }
                let (first, last) = (le64(e, 32), le64(e, 40));
                if last < first { continue; }
                let name = utf16(&e[56..128]);
                let name = name.trim_end_matches('\0').to_string();
                v.push(vol_from(d, first * ss, (last - first + 1) * ss, format!("GPT partition {} {}", i + 1, name)));
            }
            break;
        }
    }
    v
}

// ===================================================================== FAT12/16/32
#[derive(Clone)]
struct FatGeo {
    kind: u8,
    cs: u64,
    fat_off: u64,
    fat_bytes: u64,
    root_off: u64,
    root_bytes: u64,
    data_off: u64, // absolute
    nclus: u32,
    root_clus: u32,
}

impl FatGeo {
    fn parse(b: &[u8], base: u64) -> Option<FatGeo> {
        if b.len() < 512 || b[510] != 0x55 || b[511] != 0xAA { return None; }
        if b[0] != 0xEB && b[0] != 0xE9 { return None; }
        let bps = le16(b, 11) as u64;
        let spc = b[13] as u64;
        let rsvd = le16(b, 14) as u64;
        let nfats = b[16] as u64;
        let root_ent = le16(b, 17) as u64;
        let tot = if le16(b, 19) != 0 { le16(b, 19) as u64 } else { le32(b, 32) as u64 };
        let fatsz = if le16(b, 22) != 0 { le16(b, 22) as u64 } else { le32(b, 36) as u64 };
        if !(512..=4096).contains(&bps) || !bps.is_power_of_two() || spc == 0 || !spc.is_power_of_two() { return None; }
        if rsvd == 0 || !(1..=2).contains(&nfats) || fatsz == 0 || tot == 0 { return None; }
        let rds = (root_ent * 32 + bps - 1) / bps;
        let data_sec = rsvd + nfats * fatsz + rds;
        if data_sec >= tot { return None; }
        let nclus = (tot - data_sec) / spc;
        let kind = if nclus < 4085 { 12 } else if nclus < 65525 { 16 } else { 32 };
        if kind == 32 && root_ent != 0 { return None; }
        if kind != 32 && root_ent == 0 { return None; }
        Some(FatGeo {
            kind, cs: spc * bps,
            fat_off: base + rsvd * bps, fat_bytes: fatsz * bps,
            root_off: base + (rsvd + nfats * fatsz) * bps, root_bytes: rds * bps,
            data_off: base + data_sec * bps, nclus: nclus as u32,
            root_clus: if kind == 32 { le32(b, 44) } else { 0 },
        })
    }
    fn clus_off(&self, c: u32) -> u64 { self.data_off + (c as u64 - 2) * self.cs }
    fn valid(&self, c: u32) -> bool { c >= 2 && c < self.nclus + 2 }
}

const EOC: u32 = u32::MAX;

struct FatVol { g: FatGeo, fat: Vec<u32> }

impl FatVol {
    fn load(d: &mut Disk, g: FatGeo) -> FatVol {
        let n = g.nclus as usize + 2;
        let bytes = d.bytes(g.fat_off, (g.fat_bytes as usize).min(n * 4 + 8));
        let mut fat = vec![0u32; n];
        for (c, slot) in fat.iter_mut().enumerate() {
            let v = match g.kind {
                12 => {
                    let i = c * 3 / 2;
                    if i + 1 >= bytes.len() { 0 } else {
                        let w = le16(&bytes, i) as u32;
                        let w = if c & 1 == 1 { w >> 4 } else { w & 0xFFF };
                        if w >= 0xFF8 { EOC } else if w == 0xFF7 { EOC - 1 } else { w }
                    }
                }
                16 => {
                    if c * 2 + 1 >= bytes.len() { 0 } else {
                        let w = le16(&bytes, c * 2) as u32;
                        if w >= 0xFFF8 { EOC } else if w == 0xFFF7 { EOC - 1 } else { w }
                    }
                }
                _ => {
                    if c * 4 + 3 >= bytes.len() { 0 } else {
                        let w = le32(&bytes, c * 4) & 0x0FFF_FFFF;
                        if w >= 0x0FFF_FFF8 { EOC } else if w == 0x0FFF_FFF7 { EOC - 1 } else { w }
                    }
                }
            };
            *slot = v;
        }
        FatVol { g, fat }
    }
    fn free(&self, c: u32) -> bool { (c as usize) < self.fat.len() && self.fat[c as usize] == 0 }
    fn chain(&self, start: u32, max: usize) -> Vec<u32> {
        let mut v = Vec::new();
        let mut c = start;
        while self.g.valid(c) && v.len() < max {
            v.push(c);
            let n = self.fat[c as usize];
            if n == EOC || n == 0 || n == EOC - 1 { break; }
            c = n;
        }
        v
    }
    fn runs_of(&self, cl: &[u32]) -> Vec<(u64, u64)> {
        let mut r = Vec::new();
        for &c in cl { push_run(&mut r, self.g.clus_off(c), self.g.cs); }
        r
    }
}

struct FatEnt {
    name: String,
    attr: u8,
    clus: u32,
    size: u32,
    deleted: bool,
    mtime: Option<i64>,
}

fn sfn_checksum(n: &[u8]) -> u8 {
    let mut s: u8 = 0;
    for &c in n { s = (s >> 1 | (s & 1) << 7).wrapping_add(c); }
    s
}

fn sfn_to_string(n: &[u8], case: u8) -> String {
    let conv = |b: &[u8], lower: bool| -> String {
        let s: String = b.iter().map(|&c| if c < 0x80 { c as char } else { '_' }).collect();
        let s = s.trim_end().to_string();
        if lower { s.to_ascii_lowercase() } else { s }
    };
    let base = conv(&n[0..8], case & 0x08 != 0);
    let ext = conv(&n[8..11], case & 0x10 != 0);
    if ext.is_empty() { base } else { format!("{}.{}", base, ext) }
}

fn sfn_char_ok(c: u8) -> bool {
    c >= 0x20 && !b"\"*+,./:;<=>?[\\]|".contains(&c) && c != 0x7F
}

/// Parses a FAT directory block. `strict` (deep scan) rejects blocks with anything implausible.
fn parse_fat_dir(buf: &[u8], strict: bool) -> Option<Vec<FatEnt>> {
    let mut out = Vec::new();
    let mut lfn: Vec<(u8, Vec<u16>)> = Vec::new(); // (checksum, 13 chars) in disk order
    for e in buf.chunks_exact(32) {
        let first = e[0];
        if first == 0 {
            if strict && e.iter().any(|&x| x != 0) { return None; }
            break;
        }
        let attr = e[11];
        let deleted = first == 0xE5;
        if attr & 0x3F == 0x0F {
            if strict && (le16(e, 26) != 0 || e[12] != 0) { return None; }
            let mut ch = Vec::with_capacity(13);
            for r in [(1, 11), (14, 26), (28, 32)] {
                for i in (r.0..r.1).step_by(2) { ch.push(le16(e, i)); }
            }
            if !deleted && first & 0x40 != 0 { lfn.clear(); }
            lfn.push((e[13], ch));
            continue;
        }
        if attr & 0xC0 != 0 { if strict { return None; } lfn.clear(); continue; }
        let n = &e[0..11];
        if n[0] == b'.' && (&n[1..] == b"          " || &n[1..] == b".         ") && attr & 0x10 != 0 { lfn.clear(); continue; }
        let body_ok = n[1..].iter().all(|&c| sfn_char_ok(c) || c == b' ');
        let first_ok = deleted || sfn_char_ok(first) || first == 0x05 || first == b'.';
        if !body_ok || !first_ok {
            if strict { return None; }
            lfn.clear();
            continue;
        }
        if attr & 0x08 != 0 { lfn.clear(); continue; } // volume label
        if n[0] == b'.' { lfn.clear(); continue; }
        let clus = ((le16(e, 20) as u32) << 16) | le16(e, 26) as u32;
        let size = le32(e, 28);
        let mtime = dos_time(le16(e, 24), le16(e, 22));
        if strict && attr & 0x10 != 0 && size != 0 { return None; }
        // long name
        let mut name = None;
        if !lfn.is_empty() {
            let chk = lfn[0].0;
            if lfn.iter().all(|x| x.0 == chk) {
                let mut sfn = [0u8; 11];
                sfn.copy_from_slice(n);
                let mut ok = sfn_checksum(&sfn) == chk;
                if !ok && deleted {
                    for c in 0x20u8..=0xFF {
                        sfn[0] = c;
                        if sfn_checksum(&sfn) == chk { ok = true; break; }
                    }
                }
                if ok {
                    let mut w: Vec<u16> = Vec::new();
                    for (_, ch) in lfn.iter().rev() { w.extend_from_slice(ch); }
                    let end = w.iter().position(|&x| x == 0 || x == 0xFFFF).unwrap_or(w.len());
                    let s = String::from_utf16_lossy(&w[..end]);
                    if !s.is_empty() { name = Some(s); }
                }
            }
            lfn.clear();
        }
        let name = name.unwrap_or_else(|| {
            let mut sfn = [0u8; 11];
            sfn.copy_from_slice(n);
            if deleted { sfn[0] = b'_'; } else if sfn[0] == 0x05 { sfn[0] = 0xE5; }
            sfn_to_string(&sfn, e[12])
        });
        out.push(FatEnt { name, attr, clus, size, deleted, mtime });
    }
    Some(out)
}

/// Data runs for a FAT file. Deleted files: contiguous free clusters from the start cluster.
fn fat_file_data(v: &FatVol, clus: u32, size: u64, deleted: bool, free_map: bool) -> (Data, Cond, String) {
    if size == 0 { return (Data::Runs(vec![]), Cond::Good, String::new()); }
    if !v.g.valid(clus) { return (Data::Runs(vec![]), Cond::NoData, "no start cluster".into()); }
    let n = ((size + v.g.cs - 1) / v.g.cs) as usize;
    if !deleted {
        let ch = v.chain(clus, n);
        let mut r = v.runs_of(&ch);
        trim_runs(&mut r, size);
        let cond = if ch.len() == n { Cond::Good } else { Cond::Overwritten };
        return (Data::Runs(r), cond, if ch.len() == n { String::new() } else { "FAT chain too short".into() });
    }
    let start_used = free_map && !v.free(clus);
    let mut cl = Vec::with_capacity(n);
    let mut c = clus;
    let mut skipped = 0u64;
    while cl.len() < n && v.g.valid(c) {
        if !free_map || c == clus || v.free(c) { cl.push(c); } else { skipped += 1; if skipped > 65536 { break; } }
        c += 1;
    }
    let mut r = v.runs_of(&cl);
    let got: u64 = r.iter().map(|x| x.1).sum();
    if got < size { push_run(&mut r, u64::MAX, size - got); }
    trim_runs(&mut r, size);
    let (cond, note) = if start_used {
        (Cond::Overwritten, "first cluster is in use by another file".to_string())
    } else if cl.len() < n {
        (Cond::Overwritten, "ran off the end of the volume".to_string())
    } else if skipped > 0 {
        (Cond::Likely, format!("skipped {} in-use clusters (assumed fragmented)", skipped))
    } else {
        (Cond::Likely, String::new())
    };
    (Data::Runs(r), cond, note)
}

fn fat_dir_clusters_deleted(d: &mut Disk, v: &FatVol, start: u32) -> Vec<u32> {
    // a deleted directory has no size and no chain: read free clusters from its start while
    // they still look like directory data (max 256 clusters)
    let mut out = Vec::new();
    let mut c = start;
    while v.g.valid(c) && out.len() < 256 {
        if c != start && !v.free(c) { break; }
        let b = d.bytes(v.g.clus_off(c), v.g.cs as usize);
        if c == start && !(b[0] == b'.' && b[11] & 0x10 != 0) { break; }
        if c != start && (b[0] == 0 || parse_fat_dir(&b, true).is_none()) { break; }
        out.push(c);
        if b.chunks_exact(32).any(|e| e[0] == 0) { break; }
        c += 1;
    }
    out
}

struct Walk<'a> {
    items: &'a mut Vec<Item>,
    covered: &'a mut Covered,
    recycle_i: HashMap<String, String>, // "<dir>/$Ixxxx.ext" -> original path
}

fn fat_walk(d: &mut Disk, vol: &VolRef, prefix: &str, w: &mut Walk) -> Option<String> {
    let g = FatGeo::parse(&vol.boot, vol.off)?;
    let fv = FatVol::load(d, g.clone());
    let lost = vol.lost;
    let browse = vol.browse;
    // stack: (clusters or fixed root, path, deleted?)
    let mut stack: Vec<(Vec<(u64, u64)>, String, bool)> = Vec::new();
    if g.kind == 32 {
        let ch = fv.chain(g.root_clus, 1 << 16);
        stack.push((fv.runs_of(&ch), String::new(), false));
    } else {
        stack.push((vec![(g.root_off, g.root_bytes)], String::new(), false));
    }
    let mut seen: HashSet<u64> = HashSet::new();
    let mut dirs = 0;
    while let Some((runs, path, del_dir)) = stack.pop() {
        if runs.is_empty() || !seen.insert(runs[0].0) { continue; }
        dirs += 1;
        let mut buf = Vec::new();
        for &(o, l) in &runs {
            w.covered.add(o, l);
            buf.extend_from_slice(&d.bytes(o, l as usize));
        }
        let ents = parse_fat_dir(&buf, false).unwrap_or_default();
        let in_bin = path.to_ascii_uppercase().starts_with("$RECYCLE.BIN") || path.to_ascii_uppercase().starts_with("RECYCLER");
        for e in ents {
            let p = if path.is_empty() { e.name.clone() } else { format!("{}/{}", path, e.name) };
            let deleted = e.deleted || del_dir;
            if e.attr & 0x10 != 0 {
                if !fv.g.valid(e.clus) { continue; }
                let cl = if e.deleted { fat_dir_clusters_deleted(d, &fv, e.clus) } else { fv.chain(e.clus, 1 << 16) };
                stack.push((fv.runs_of(&cl), p, deleted));
                continue;
            }
            if in_bin && !deleted && e.name.starts_with("$I") && e.size < 4096 {
                let (data, _, _) = fat_file_data(&fv, e.clus, e.size as u64, false, true);
                if let Some(orig) = read_i_file(d, &data, e.size as u64) {
                    w.recycle_i.insert(format!("{}/{}", path, e.name).to_ascii_uppercase(), orig);
                }
            }
            if !deleted && !lost {
                // live file data: the deep scan / carver must not report it as a lost file
                if let (Data::Runs(r), _, _) = fat_file_data(&fv, e.clus, e.size as u64, false, true) {
                    for (o, l) in r { if o != u64::MAX { w.covered.add(o, l); } }
                }
            }
            let want = deleted || lost || browse || (in_bin && !e.name.starts_with("$I") && !e.name.eq_ignore_ascii_case("desktop.ini"));
            if !want { continue; }
            let (data, cond, note) = fat_file_data(&fv, e.clus, e.size as u64, deleted, !lost);
            let how = if lost { "lost partition" } else if deleted { "deleted" } else if in_bin { "recycle bin" } else { "on disk" };
            w.items.push(Item { path: format!("{}{}", prefix, p), size: e.size as u64, mtime: e.mtime, how, cond, note, data });
        }
    }
    Some(format!("{} directories", dirs))
}

/// Reads a Recycle Bin $I file and returns the original path (without the drive letter).
fn read_i_file(d: &mut Disk, data: &Data, size: u64) -> Option<String> {
    let b = read_data(d, data, size.min(4096));
    if b.len() < 24 { return None; }
    let ver = le64(&b, 0);
    let raw = match ver {
        1 if b.len() >= 24 + 520 => &b[24..24 + 520],
        2 if b.len() >= 28 => { let n = le32(&b, 24) as usize * 2; &b[28..(28 + n).min(b.len())] }
        _ => return None,
    };
    let s = utf16(raw);
    let s = s.trim_end_matches('\0').to_string();
    if s.is_empty() { return None; }
    let s = s.replace('\\', "/");
    let s = if s.len() > 2 && s.as_bytes()[1] == b':' { s[2..].trim_start_matches('/').to_string() } else { s };
    Some(s)
}

fn read_data(d: &mut Disk, data: &Data, max: u64) -> Vec<u8> {
    match data {
        Data::Inline(v) => v[..(max as usize).min(v.len())].to_vec(),
        Data::Runs(r) => {
            let mut out = Vec::new();
            for &(o, l) in r {
                let n = l.min(max - out.len() as u64) as usize;
                if o == u64::MAX { out.resize(out.len() + n, 0); } else { out.extend_from_slice(&d.bytes(o, n)); }
                if out.len() as u64 >= max { break; }
            }
            out
        }
    }
}

// ===================================================================== exFAT
#[derive(Clone)]
struct ExGeo { base: u64, cs: u64, fat_off: u64, heap_off: u64, nclus: u32, root: u32 }

impl ExGeo {
    fn parse(b: &[u8], base: u64) -> Option<ExGeo> {
        if detect_fs(b) != Some(Fs::ExFat) { return None; }
        let bps = 1u64 << b[108];
        let cs = bps << b[109];
        Some(ExGeo {
            base, cs,
            fat_off: base + le32(b, 80) as u64 * bps,
            heap_off: base + le32(b, 88) as u64 * bps,
            nclus: le32(b, 92),
            root: le32(b, 96),
        })
    }
    fn clus_off(&self, c: u32) -> u64 { self.heap_off + (c as u64 - 2) * self.cs }
    fn valid(&self, c: u32) -> bool { c >= 2 && c < self.nclus + 2 }
}

struct ExVol { g: ExGeo, fat: Vec<u32>, bitmap: Vec<u8> }

impl ExVol {
    fn chain(&self, start: u32, max: usize) -> Vec<u32> {
        let mut v = Vec::new();
        let mut c = start;
        while self.g.valid(c) && v.len() < max && (c as usize) < self.fat.len() {
            v.push(c);
            let n = self.fat[c as usize];
            if n >= 0xFFFF_FFF7 || n < 2 { break; }
            c = n;
        }
        v
    }
    fn used(&self, c: u32) -> bool {
        let i = (c - 2) as usize;
        self.bitmap.get(i / 8).map(|b| b & (1 << (i % 8)) != 0).unwrap_or(false)
    }
    fn data(&self, first: u32, len: u64, nofat: bool, deleted: bool, check_bitmap: bool) -> (Vec<(u64, u64)>, Cond, String) {
        if len == 0 { return (vec![], Cond::Good, String::new()); }
        if !self.g.valid(first) { return (vec![], Cond::NoData, "no start cluster".into()); }
        let n = ((len + self.g.cs - 1) / self.g.cs) as usize;
        let mut note = String::new();
        let cl: Vec<u32> = if nofat {
            (first..first.saturating_add(n as u32)).take_while(|&c| self.g.valid(c)).collect()
        } else {
            let ch = self.chain(first, n + 1);
            if ch.len() == n { ch } else {
                note = "FAT chain gone, assumed contiguous".into();
                (first..first.saturating_add(n as u32)).take_while(|&c| self.g.valid(c)).collect()
            }
        };
        let mut r = Vec::new();
        for &c in &cl { push_run(&mut r, self.g.clus_off(c), self.g.cs); }
        let got: u64 = r.iter().map(|x| x.1).sum();
        if got < len { push_run(&mut r, u64::MAX, len - got); }
        trim_runs(&mut r, len);
        let reused = if deleted && check_bitmap { cl.iter().filter(|&&c| self.used(c)).count() } else { 0 };
        let cond = if reused > 0 {
            note = format!("{} of {} clusters reused", reused, cl.len());
            Cond::Overwritten
        } else if cl.len() < n { Cond::Overwritten } else if note.is_empty() { Cond::Good } else { Cond::Likely };
        (r, cond, note)
    }
}

struct ExEnt { name: String, dir: bool, first: u32, len: u64, nofat: bool, deleted: bool, mtime: Option<i64>, chk_ok: bool }

fn ex_checksum(set: &[u8]) -> u16 {
    let mut s: u16 = 0;
    for (i, &b) in set.iter().enumerate() {
        if i == 2 || i == 3 { continue; }
        s = (s >> 1 | (s & 1) << 15).wrapping_add(b as u16);
    }
    s
}

/// Parses one entry set starting at `e` (a 0x85/0x05 entry). Returns (entry, number of entries).
fn ex_parse_set(buf: &[u8], i: usize) -> Option<(ExEnt, usize)> {
    let e = &buf[i..];
    if e.len() < 96 { return None; }
    let t = e[0];
    if t & 0x7F != 0x05 { return None; }
    let sc = e[1] as usize;
    if !(2..=18).contains(&sc) || e.len() < (sc + 1) * 32 { return None; }
    if e[32] & 0x7F != 0x40 { return None; }
    let deleted = t & 0x80 == 0;
    for k in 2..=sc { if e[k * 32] & 0x7F != 0x41 { return None; } }
    let mut set = e[..(sc + 1) * 32].to_vec();
    for k in 0..=sc { set[k * 32] |= 0x80; }
    let chk_ok = ex_checksum(&set) == le16(e, 2);
    let s = &e[32..64];
    let name_len = s[3] as usize;
    if name_len == 0 || name_len > (sc - 1) * 15 { return None; }
    let mut w = Vec::new();
    for k in 2..=sc { for j in 0..15 { w.push(le16(e, k * 32 + 2 + j * 2)); } }
    w.truncate(name_len);
    if w.iter().any(|&c| c < 0x20 || c == b'/' as u16 || c == b'\\' as u16) { return None; }
    let ts = le32(e, 12);
    Some((ExEnt {
        name: String::from_utf16_lossy(&w),
        dir: le16(e, 4) & 0x10 != 0,
        first: le32(s, 20),
        len: le64(s, 24),
        nofat: s[1] & 2 != 0,
        deleted, mtime: dos_time((ts >> 16) as u16, ts as u16), chk_ok,
    }, sc + 1))
}

fn ex_parse_dir(buf: &[u8]) -> Vec<ExEnt> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 32 <= buf.len() {
        let t = buf[i];
        if t == 0 { break; }
        if let Some((e, n)) = ex_parse_set(buf, i) {
            out.push(e);
            i += n * 32;
        } else {
            i += 32;
        }
    }
    out
}

fn ex_load(d: &mut Disk, g: ExGeo) -> ExVol {
    let n = g.nclus as usize + 2;
    let fat_b = if n * 4 <= 512 << 20 { d.bytes(g.fat_off, n * 4) } else { Vec::new() };
    let fat: Vec<u32> = fat_b.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
    let mut v = ExVol { g, fat, bitmap: Vec::new() };
    // allocation bitmap from the root directory
    let root = v.chain(v.g.root, 4096);
    let mut buf = Vec::new();
    for &c in &root { buf.extend_from_slice(&d.bytes(v.g.clus_off(c), v.g.cs as usize)); }
    for e in buf.chunks_exact(32) {
        if e[0] == 0x81 {
            let first = le32(e, 20);
            let len = le64(e, 24);
            if v.g.valid(first) && len < 256 << 20 {
                let cl = v.chain(first, ((len + v.g.cs - 1) / v.g.cs) as usize);
                let mut b = Vec::new();
                for &c in &cl { b.extend_from_slice(&d.bytes(v.g.clus_off(c), v.g.cs as usize)); }
                b.truncate(len as usize);
                v.bitmap = b;
            }
            break;
        }
        if e[0] == 0 { break; }
    }
    v
}

fn exfat_walk(d: &mut Disk, vol: &VolRef, prefix: &str, w: &mut Walk) -> Option<String> {
    let g = ExGeo::parse(&vol.boot, vol.off)?;
    let ev = ex_load(d, g);
    let lost = vol.lost;
    let browse = vol.browse;
    let check = !lost && !ev.bitmap.is_empty();
    let root = ev.chain(ev.g.root, 1 << 16);
    let mut rr = Vec::new();
    for &c in &root { push_run(&mut rr, ev.g.clus_off(c), ev.g.cs); }
    let mut stack: Vec<(Vec<(u64, u64)>, String, bool)> = vec![(rr, String::new(), false)];
    let mut seen = HashSet::new();
    let mut dirs = 0;
    while let Some((runs, path, del_dir)) = stack.pop() {
        if runs.is_empty() || !seen.insert(runs[0].0) { continue; }
        dirs += 1;
        let mut buf = Vec::new();
        for &(o, l) in &runs {
            if !del_dir { w.covered.add(o, l); }
            buf.extend_from_slice(&d.bytes(o, l as usize));
        }
        let in_bin = path.to_ascii_uppercase().starts_with("$RECYCLE.BIN");
        for e in ex_parse_dir(&buf) {
            let p = if path.is_empty() { e.name.clone() } else { format!("{}/{}", path, e.name) };
            let deleted = e.deleted || del_dir;
            if e.dir {
                let (r, _, _) = ev.data(e.first, e.len.min(64 << 20), e.nofat, deleted, false);
                stack.push((r.into_iter().filter(|x| x.0 != u64::MAX).collect(), p, deleted));
                continue;
            }
            if in_bin && !deleted && e.name.starts_with("$I") && e.len < 4096 {
                let (r, _, _) = ev.data(e.first, e.len, e.nofat, false, false);
                if let Some(orig) = read_i_file(d, &Data::Runs(r), e.len) {
                    w.recycle_i.insert(format!("{}/{}", path, e.name).to_ascii_uppercase(), orig);
                }
            }
            if !deleted && !lost {
                let (r, _, _) = ev.data(e.first, e.len, e.nofat, false, false);
                for (o, l) in r { if o != u64::MAX { w.covered.add(o, l); } }
            }
            let want = deleted || lost || browse || (in_bin && !e.name.starts_with("$I") && !e.name.eq_ignore_ascii_case("desktop.ini"));
            if !want { continue; }
            let (r, mut cond, mut note) = ev.data(e.first, e.len, e.nofat, deleted, check);
            if deleted && !e.chk_ok && cond == Cond::Good { cond = Cond::Likely; note = "entry checksum mismatch".into(); }
            let how = if lost { "lost partition" } else if deleted { "deleted" } else if in_bin { "recycle bin" } else { "on disk" };
            w.items.push(Item { path: format!("{}{}", prefix, p), size: e.len, mtime: e.mtime, how, cond, note, data: Data::Runs(r) });
        }
    }
    Some(format!("{} directories", dirs))
}

// ===================================================================== NTFS
#[derive(Clone, Copy)]
struct NtGeo { base: u64, cs: u64, rec: u64, mft_lcn: u64, total: u64 }

impl NtGeo {
    fn parse(b: &[u8], base: u64) -> Option<NtGeo> {
        if detect_fs(b) != Some(Fs::Ntfs) { return None; }
        let bps = le16(b, 11) as u64;
        let spc = b[13];
        let cs = if spc <= 128 { spc as u64 * bps } else { 1u64 << (256 - spc as u32) };
        let cpr = b[64] as i8;
        let rec = if cpr < 0 { 1u64 << (-cpr as u32) } else { cpr as u64 * cs };
        if !(512..=65536).contains(&rec) { return None; }
        Some(NtGeo { base, cs, rec, mft_lcn: le64(b, 48), total: le64(b, 40) * bps })
    }
}

/// Applies the update sequence fixups in place. False if the record is torn.
fn ntfs_fixup(r: &mut [u8], sector: usize) -> bool {
    if r.len() < 48 { return false; }
    let uso = le16(r, 4) as usize;
    let usc = le16(r, 6) as usize;
    if usc < 2 || uso + usc * 2 > r.len() { return false; }
    let usn = [r[uso], r[uso + 1]];
    for i in 1..usc {
        let p = i * sector - 2;
        if p + 2 > r.len() { break; }
        if r[p] != usn[0] || r[p + 1] != usn[1] { return false; }
        r[p] = r[uso + i * 2];
        r[p + 1] = r[uso + i * 2 + 1];
    }
    true
}

fn decode_runs(b: &[u8], mut i: usize) -> Option<Vec<(Option<u64>, u64)>> {
    let mut out = Vec::new();
    let mut lcn: i64 = 0;
    while i < b.len() && b[i] != 0 {
        let h = b[i];
        let (ls, os) = ((h & 15) as usize, (h >> 4) as usize);
        if ls == 0 || ls > 8 || os > 8 || i + 1 + ls + os > b.len() { return None; }
        let mut len: u64 = 0;
        for k in 0..ls { len |= (b[i + 1 + k] as u64) << (8 * k); }
        if os == 0 {
            out.push((None, len));
        } else {
            let mut off: i64 = 0;
            for k in 0..os { off |= (b[i + 1 + ls + k] as i64) << (8 * k); }
            if b[i + ls + os] & 0x80 != 0 && os < 8 { off -= 1i64 << (8 * os); }
            lcn += off;
            if lcn < 0 { return None; }
            out.push((Some(lcn as u64), len));
        }
        i += 1 + ls + os;
    }
    Some(out)
}

#[derive(Default, Clone)]
struct NtRec {
    num: u64,
    seq: u16,
    in_use: bool,
    dir: bool,
    base_ref: u64,
    name: Option<(String, u8)>, // (name, namespace)
    parent: u64,
    parent_seq: u16,
    mtime: Option<i64>,
    size: u64,
    resident: Option<Vec<u8>>,
    runs: Vec<(u64, Vec<(Option<u64>, u64)>)>, // (start vcn, runs) of the unnamed $DATA
    has_data: bool,
    flags: u16,
    attr_list: bool,
}

fn ntfs_parse(rec: &mut [u8], sector: usize) -> Option<NtRec> {
    if &rec[0..4] != b"FILE" { return None; }
    if !ntfs_fixup(rec, sector) { return None; }
    let flags = le16(rec, 22);
    let mut r = NtRec {
        num: le32(rec, 44) as u64,
        seq: le16(rec, 16),
        in_use: flags & 1 != 0,
        dir: flags & 2 != 0,
        base_ref: le64(rec, 32) & 0xFFFF_FFFF_FFFF,
        ..Default::default()
    };
    let mut a = le16(rec, 20) as usize;
    let used = (le32(rec, 24) as usize).min(rec.len());
    while a + 16 <= used {
        let ty = le32(rec, a);
        if ty == 0xFFFF_FFFF { break; }
        let len = le32(rec, a + 4) as usize;
        if len < 16 || a + len > used { break; }
        let at = &rec[a..a + len];
        let nonres = at[8] != 0;
        let name_len = at[9];
        match ty {
            0x20 => r.attr_list = true,
            0x30 if !nonres && len >= 24 => {
                let co = le16(at, 20) as usize;
                let cl = le32(at, 16) as usize;
                if co + cl <= len && cl >= 66 {
                    let c = &at[co..co + cl];
                    let nl = c[64] as usize;
                    let ns = c[65];
                    if 66 + nl * 2 <= c.len() {
                        let better = match &r.name { None => true, Some((_, old)) => *old == 2 && ns != 2 };
                        if better {
                            r.name = Some((utf16(&c[66..66 + nl * 2]), ns));
                            let pr = le64(c, 0);
                            r.parent = pr & 0xFFFF_FFFF_FFFF;
                            r.parent_seq = (pr >> 48) as u16;
                            r.mtime = filetime(le64(c, 16));
                        }
                    }
                }
            }
            0x80 if name_len == 0 => {
                r.has_data = true;
                r.flags = le16(at, 12);
                if !nonres {
                    let co = le16(at, 20) as usize;
                    let cl = le32(at, 16) as usize;
                    if co + cl <= len {
                        r.size = cl as u64;
                        r.resident = Some(at[co..co + cl].to_vec());
                    }
                } else if len >= 64 {
                    let vcn = le64(at, 16);
                    if vcn == 0 { r.size = le64(at, 48); }
                    if let Some(runs) = decode_runs(at, le16(at, 32) as usize) { r.runs.push((vcn, runs)); }
                }
            }
            _ => {}
        }
        a += len;
    }
    Some(r)
}

struct NtVol { bitmap: Vec<u8> }

impl NtVol {
    fn used(&self, lcn: u64) -> bool {
        self.bitmap.get((lcn / 8) as usize).map(|b| b & (1 << (lcn % 8)) != 0).unwrap_or(false)
    }
}

fn nt_runs_to_data(g: &NtGeo, mut parts: Vec<(u64, Vec<(Option<u64>, u64)>)>, size: u64, bitmap: Option<&NtVol>) -> (Vec<(u64, u64)>, u64, u64) {
    parts.sort_by_key(|p| p.0);
    let mut out = Vec::new();
    let (mut reused, mut total) = (0u64, 0u64);
    let mut vcn = 0u64;
    for (start, runs) in parts {
        if start > vcn { push_run(&mut out, u64::MAX, (start - vcn) * g.cs); vcn = start; }
        if start < vcn { continue; }
        for (lcn, len) in runs {
            match lcn {
                None => push_run(&mut out, u64::MAX, len * g.cs),
                Some(l) => {
                    if l + len > g.total / g.cs + 1 { push_run(&mut out, u64::MAX, len * g.cs); vcn += len; continue; }
                    push_run(&mut out, g.base + l * g.cs, len * g.cs);
                    if let Some(bv) = bitmap {
                        total += len;
                        // sample up to 4096 clusters per run for speed
                        let step = (len / 4096).max(1);
                        let mut k = 0;
                        while k < len { if bv.used(l + k) { reused += step; } k += step; }
                    }
                }
            }
            vcn += len;
        }
    }
    let got: u64 = out.iter().map(|x| x.1).sum();
    if got < size { push_run(&mut out, u64::MAX, size - got); }
    trim_runs(&mut out, size);
    (out, reused.min(total), total)
}

/// Turns parsed MFT records into items. `recs` maps record number -> record.
fn nt_items(g: &NtGeo, recs: &HashMap<u64, NtRec>, ext: &HashMap<u64, Vec<(u64, Vec<(Option<u64>, u64)>)>>,
            bv: Option<&NtVol>, prefix: &str, how: &'static str, all: bool, items: &mut Vec<Item>, recycle: &mut HashMap<String, String>) {
    let path_of = |r: &NtRec| -> String {
        let mut parts = vec![r.name.as_ref().map(|x| x.0.clone()).unwrap_or_default()];
        let (mut p, mut ps) = (r.parent, r.parent_seq);
        let mut guard = 0;
        loop {
            if p == 5 { break; }
            guard += 1;
            match recs.get(&p) {
                Some(pr) if guard < 64 && (pr.dir || !pr.in_use) && !pr.has_data && (pr.seq == ps || ps == 0 || (!pr.in_use && pr.seq == ps.wrapping_add(1))) && pr.name.is_some() => {
                    parts.push(pr.name.as_ref().unwrap().0.clone());
                    p = pr.parent;
                    ps = pr.parent_seq;
                }
                _ => { parts.push(format!("_orphan_dir_{}", p)); break; }
            }
        }
        parts.reverse();
        parts.join("/")
    };
    // Recycle Bin $I files
    for r in recs.values() {
        if !r.in_use || r.dir { continue; }
        let Some((n, _)) = &r.name else { continue };
        if !n.starts_with("$I") { continue; }
        let p = path_of(r);
        if !p.to_ascii_uppercase().starts_with("$RECYCLE.BIN/") { continue; }
        let data = match &r.resident { Some(v) => Data::Inline(v.clone()), None => continue };
        if let Some(o) = read_i_file_inline(&data) { recycle.insert(p.to_ascii_uppercase(), o); }
    }
    for r in recs.values() {
        if r.dir || r.num < 24 || r.base_ref != 0 || r.name.is_none() || !r.has_data { continue; }
        let p = path_of(r);
        let in_bin = r.in_use && p.to_ascii_uppercase().starts_with("$RECYCLE.BIN/");
        if !(all || !r.in_use || in_bin) { continue; }
        let n = &r.name.as_ref().unwrap().0;
        if in_bin && (n.starts_with("$I") || n.eq_ignore_ascii_case("desktop.ini")) { continue; }
        let how = if in_bin { "recycle bin" } else if r.in_use && how == "deleted" { "on disk" } else { how };
        let check = if r.in_use { None } else { bv };
        let (data, cond, note) = if let Some(v) = &r.resident {
            (Data::Inline(v.clone()), Cond::Good, "resident in MFT".to_string())
        } else if r.flags & 0x4000 != 0 {
            (Data::Runs(vec![]), Cond::NoData, "EFS encrypted".to_string())
        } else {
            let mut parts = r.runs.clone();
            if let Some(e) = ext.get(&r.num) { parts.extend(e.iter().cloned()); }
            let (runs, reused, total) = nt_runs_to_data(g, parts, r.size, check);
            let mut note = String::new();
            let mut cond = Cond::Good;
            if r.flags & 1 != 0 { note = "NTFS-compressed: saved raw (still compressed)".into(); cond = Cond::Likely; }
            if r.attr_list && !ext.contains_key(&r.num) && r.runs.iter().map(|x| x.1.iter().map(|y| y.1).sum::<u64>()).sum::<u64>() * g.cs < r.size {
                note = "extent records missing; tail zero-filled".into(); cond = Cond::Overwritten;
            }
            if reused > 0 { cond = Cond::Overwritten; note = format!("~{}% of clusters reused", (reused * 100 / total.max(1)).max(1)); }
            if r.size > 0 && runs.iter().all(|x| x.0 == u64::MAX) { cond = Cond::NoData; }
            (Data::Runs(runs), cond, note)
        };
        items.push(Item { path: format!("{}{}", prefix, p), size: r.size, mtime: r.mtime, how, cond, note, data });
    }
}

fn read_i_file_inline(data: &Data) -> Option<String> {
    let Data::Inline(b) = data else { return None };
    if b.len() < 28 { return None; }
    let raw = match le64(b, 0) {
        1 if b.len() >= 544 => &b[24..544],
        2 => { let n = le32(b, 24) as usize * 2; &b[28..(28 + n).min(b.len())] }
        _ => return None,
    };
    let s = utf16(raw).trim_end_matches('\0').replace('\\', "/");
    if s.len() > 2 && s.as_bytes()[1] == b':' { Some(s[2..].trim_start_matches('/').to_string()) } else if s.is_empty() { None } else { Some(s) }
}

fn ntfs_walk(d: &mut Disk, vol: &VolRef, prefix: &str, w: &mut Walk, progress: &mut dyn FnMut(u64, u64) -> bool) -> Option<String> {
    let g = NtGeo::parse(&vol.boot, vol.off)?;
    let sector = le16(&vol.boot, 11) as usize;
    let mut r0 = d.bytes(g.base + g.mft_lcn * g.cs, g.rec as usize);
    let m = ntfs_parse(&mut r0, sector)?;
    let (mft_runs, _, _) = nt_runs_to_data(&g, m.runs.clone(), m.size, None);
    if mft_runs.is_empty() { return None; }
    // $Bitmap (record 6)
    let mut bitmap = Vec::new();
    {
        let mut off6 = 6 * g.rec;
        let mut pos = None;
        for &(o, l) in &mft_runs { if off6 < l { pos = Some(o + off6); break; } off6 -= l; }
        if let Some(p) = pos {
            let mut r6 = d.bytes(p, g.rec as usize);
            if let Some(b) = ntfs_parse(&mut r6, sector) {
                if b.size < 1 << 30 {
                    let (runs, _, _) = nt_runs_to_data(&g, b.runs.clone(), b.size, None);
                    bitmap = read_data(d, &Data::Runs(runs), b.size);
                }
            }
        }
    }
    let nv = NtVol { bitmap };
    let mut recs: HashMap<u64, NtRec> = HashMap::new();
    let mut ext: HashMap<u64, Vec<(u64, Vec<(Option<u64>, u64)>)>> = HashMap::new();
    let total = m.size;
    let mut done = 0u64;
    let mut idx = 0u64;
    let chunk = (4 << 20) / g.rec * g.rec;
    for &(o, l) in &mft_runs {
        if o == u64::MAX { idx += l / g.rec; done += l; continue; }
        w.covered.add(o, l);
        let mut p = 0;
        while p < l {
            let n = chunk.min(l - p);
            let mut buf = vec![0u8; n as usize];
            d.read(o + p, &mut buf);
            for rb in buf.chunks_exact_mut(g.rec as usize) {
                if let Some(mut r) = ntfs_parse(rb, sector) {
                    r.num = idx; // trust the position, not the header (older NTFS has no number field)
                    if r.base_ref != 0 {
                        if !r.runs.is_empty() { ext.entry(r.base_ref).or_default().extend(r.runs.iter().cloned()); }
                    } else {
                        recs.insert(idx, r);
                    }
                }
                idx += 1;
            }
            p += n;
            done += n;
            if !progress(done, total) { return Some("stopped".into()); }
        }
    }
    let lost = vol.lost;
    if !lost {
        for r in recs.values() {
            if !r.in_use || r.dir || !r.has_data || r.resident.is_some() || r.base_ref != 0 { continue; }
            let mut parts = r.runs.clone();
            if let Some(e) = ext.get(&r.num) { parts.extend(e.iter().cloned()); }
            let (runs, _, _) = nt_runs_to_data(&g, parts, r.size, None);
            for (o, l) in runs { if o != u64::MAX { w.covered.add(o, l); } }
        }
    }
    nt_items(&g, &recs, &ext, if lost { None } else { Some(&nv) }, prefix, if lost { "lost partition" } else { "deleted" }, lost || vol.browse, w.items, &mut w.recycle_i);
    Some(format!("{} MFT records", recs.len()))
}

// ===================================================================== quick scan

fn vol_prefix(i: usize, v: &VolRef) -> String {
    format!("vol{}_{}{}/", i + 1, v.fs.map(|f| f.name()).unwrap_or_else(|| "raw".into()), if v.lost { "_lost" } else { "" })
}

pub fn scan_volume(d: &mut Disk, idx: usize, v: &VolRef, items: &mut Vec<Item>, covered: &mut Covered,
                   progress: &mut dyn FnMut(u64, u64) -> bool) -> Option<String> {
    let prefix = vol_prefix(idx, v);
    let start = items.len();
    let mut w = Walk { items, covered, recycle_i: HashMap::new() };
    let r = match v.fs? {
        Fs::Fat(_) => fat_walk(d, v, &prefix, &mut w),
        Fs::ExFat => exfat_walk(d, v, &prefix, &mut w),
        Fs::Ntfs => ntfs_walk(d, v, &prefix, &mut w, progress),
    };
    // Recycle Bin: $Rxxxx[.ext][/sub/path] -> RecycleBin/<original path>[/sub/path]
    let map = std::mem::take(&mut w.recycle_i);
    for it in w.items[start..].iter_mut() {
        if it.how != "recycle bin" { continue; }
        let rel = &it.path[prefix.len()..];
        let parts: Vec<&str> = rel.split('/').collect();
        if let Some(k) = parts.iter().enumerate().position(|(i, p)| i >= 1 && p.starts_with("$R") && !p.eq_ignore_ascii_case("$RECYCLE.BIN")) {
            let dir = parts[..k].join("/");
            let key = format!("{}/$I{}", dir, &parts[k][2..]).to_ascii_uppercase();
            if let Some(orig) = map.get(&key) {
                let rest = parts[k + 1..].join("/");
                it.path = format!("{}RecycleBin/{}{}{}", prefix, orig, if rest.is_empty() { "" } else { "/" }, rest);
                it.note = if it.note.is_empty() { "original path from $I".into() } else { it.note.clone() };
            }
        }
    }
    r
}

// ===================================================================== deep scan
/// Volume start for an NTFS boot sector: itself when its MFT is where it says, or the volume it
/// is the backup of (the backup boot sector is the last sector of an NTFS volume).
fn ntfs_base_of_vbr(d: &mut Disk, o: u64, b: &[u8]) -> Option<u64> {
    let g = NtGeo::parse(b, o)?;
    let mft = g.mft_lcn.checked_mul(g.cs)?;
    if o.checked_add(mft).map(|x| x < d.size).unwrap_or(false) && &d.bytes(o + mft, 4)[..] == b"FILE" { return Some(o); }
    let bb = o.checked_sub(g.total)?;
    if bb + mft < d.size && &d.bytes(bb + mft, 4)[..] == b"FILE" { return Some(bb); }
    None
}

struct DeepFat { off: u64, ents: Vec<FatEnt> }
struct DeepEx { off: u64, ent: ExEnt }

pub struct DeepStats { pub carved: usize, pub vbrs: usize, pub mft: usize, pub fat_dirs: usize, pub ex_sets: usize, pub new_vols: usize, pub bytes: u64, pub stopped: bool }

fn plausible_fat_sector(s: &[u8]) -> bool {
    // fast pre-check: first entry must look like a directory entry
    let a = s[11];
    let f = s[0];
    if f == 0 { return false; }
    if a & 0xC0 != 0 { return false; }
    if a & 0x3F == 0x0F { return true; }
    if f != 0xE5 && f != b'.' && !sfn_char_ok(f) { return false; }
    true
}

/// One sequential pass over [from, to). Returns new items (not already in `known`).
pub fn deep_scan(d: &mut Disk, vols: &mut Vec<VolRef>, covered: &Covered, known: &[Item],
                 progress: &mut dyn FnMut(u64, u64) -> bool) -> (Vec<Item>, DeepStats) {
    let mut st = DeepStats { carved: 0, vbrs: 0, mft: 0, fat_dirs: 0, ex_sets: 0, new_vols: 0, bytes: 0, stopped: false };
    let mut vbrs: Vec<(u64, Fs, Vec<u8>)> = Vec::new();
    let mut ntrecs: Vec<(u64, NtRec)> = Vec::new();
    let mut fat: Vec<DeepFat> = Vec::new();
    let mut ex: Vec<DeepEx> = Vec::new();
    const CH: u64 = 4 << 20;
    const OV: u64 = 64 << 10;
    let size = d.size;
    let mut buf = vec![0u8; (CH + OV) as usize];
    let mut off = 0u64;
    let mut last_ex_end = 0u64;
    let mut carves: Vec<(u64, Carve)> = Vec::new();
    while off < size {
        let len = (CH + OV).min(size - off);
        let len_al = ((len + d.sector - 1) / d.sector * d.sector) as usize;
        let len_al = len_al.min(buf.len());
        d.read_chunk(off, &mut buf[..len_al]);
        let scan_len = CH.min(size - off) as usize;
        let mut i = 0usize;
        while i < scan_len {
            let abs = off + i as u64;
            let s = &buf[i..(i + 512).min(len_al)];
            if s.len() < 512 { break; }
            if covered.contains(abs) { i += 512; continue; }
            if let Some(k) = carve_sig(s) { carves.push((abs, k)); }
            if s[510] == 0x55 && s[511] == 0xAA {
                if let Some(fs) = detect_fs(s) { vbrs.push((abs, fs, s.to_vec())); st.vbrs += 1; }
            }
            if &s[0..4] == b"FILE" {
                let rs = le32(s, 28) as usize;
                if (1024..=4096).contains(&rs) && i + rs <= len_al {
                    let mut rb = buf[i..i + rs].to_vec();
                    if let Some(r) = ntfs_parse(&mut rb, 512) {
                        if r.base_ref == 0 || !r.runs.is_empty() { ntrecs.push((abs, r)); st.mft += 1; }
                    }
                    i += 512;
                    continue;
                }
            }
            if plausible_fat_sector(s) {
                if let Some(ents) = parse_fat_dir(s, true) {
                    let n_ok = ents.len();
                    let has_dot = s[0] == b'.' && s[11] & 0x10 != 0;
                    if n_ok >= 2 || has_dot {
                        fat.push(DeepFat { off: abs, ents });
                        st.fat_dirs += 1;
                        if has_dot {
                            // keep the "." entry's cluster for geometry inference
                            let c = ((le16(s, 20) as u32) << 16) | le16(s, 26) as u32;
                            fat.last_mut().unwrap().ents.push(FatEnt { name: ".".into(), attr: 0x10, clus: c, size: 0, deleted: false, mtime: None });
                        }
                    }
                }
            }
            // exFAT entry sets anywhere in this sector
            let mut j = 0;
            while j < 512 {
                let t = s[j];
                if (t == 0x85 || t == 0x05) && abs + j as u64 >= last_ex_end && i + j + 96 <= len_al {
                    if let Some((e, n)) = ex_parse_set(&buf[i + j..len_al.min(i + j + 19 * 32)], 0) {
                        if e.chk_ok {
                            last_ex_end = abs + j as u64 + n as u64 * 32;
                            ex.push(DeepEx { off: abs + j as u64, ent: e });
                            st.ex_sets += 1;
                        }
                    }
                }
                j += 32;
            }
            i += 512;
        }
        off += scan_len as u64;
        st.bytes = off;
        if !progress(off, size) { st.stopped = true; break; }
    }

    // drop backup boot sectors (FAT32 keeps one 6 sectors in, exFAT 12 sectors in)
    let copy: Vec<(u64, Vec<u8>)> = vbrs.iter().map(|v| (v.0, v.2.clone())).collect();
    vbrs.retain(|(o, fs, b)| {
        let back = match fs { Fs::ExFat => 12 * (1u64 << b[108]), Fs::Fat(32) => 6 * le16(b, 11) as u64, _ => return true };
        !copy.iter().any(|(o2, b2)| *o2 + back == *o && b2[..] == b[..])
    });
    st.vbrs = vbrs.len();

    let mut items = Vec::new();
    let mut known_keys: HashSet<(u64, u64)> = known.iter().map(|it| (it.first_off(), it.size)).collect();
    let mut push = |items: &mut Vec<Item>, it: Item| {
        let k = (it.first_off(), it.size);
        if it.size > 0 && it.first_off() != 0 && !known_keys.insert(k) { return; }
        items.push(it);
    };

    // ---- lost volumes: boot sectors not at a known volume start
    for (o, fs, b) in &vbrs {
        let base = match fs {
            Fs::Ntfs => match ntfs_base_of_vbr(d, *o, b) { Some(x) => x, None => continue },
            _ => *o,
        };
        // same start as a volume we already walked with this file system: nothing new
        if vols.iter().any(|v| v.off == base && (v.fs == Some(*fs) || *fs != Fs::Ntfs)) { continue; }
        // a boot sector inside a live volume is file content (an image file, a VM disk...)
        if vols.iter().any(|v| base > v.off && base < v.off + v.len && v.fs.is_some()) { continue; }
        let len = match fs {
            Fs::Ntfs => NtGeo::parse(b, base).map(|g| g.total).unwrap_or(0),
            Fs::ExFat => le64(b, 72) << b[108],
            Fs::Fat(_) => { let t = if le16(b, 19) != 0 { le16(b, 19) as u64 } else { le32(b, 32) as u64 }; t * le16(b, 11) as u64 }
        };
        if len == 0 || base + len > size + (1 << 20) { continue; }
        if vols.iter().any(|v| v.lost && v.off == base) { continue; }
        let how = if vols.iter().any(|v| v.off == base) { "old file system under a reformatted volume" } else { "lost volume" };
        vols.push(VolRef { off: base, len, fs: Some(*fs), origin: format!("{} {} at {}", how, fs.name(), fmt_bytes(base)), boot: b.clone(), lost: true, browse: false });
        st.new_vols += 1;
    }

    // ---- walk the lost volumes like normal ones; their structures are then not reported twice
    let mut lost_cov = Covered::default();
    for i in 0..vols.len() {
        if !vols[i].lost { continue; }
        let v = vols[i].clone();
        let mut tmp = Vec::new();
        if scan_volume(d, i, &v, &mut tmp, &mut lost_cov, &mut |_, _| true).is_some() {
            for it in tmp { push(&mut items, it); }
        }
    }
    lost_cov.finish();
    ntrecs.retain(|(o, _)| !lost_cov.contains(*o));
    fat.retain(|f| !lost_cov.contains(f.off));
    ex.retain(|e| !lost_cov.contains(e.off));

    // ---- NTFS records outside live MFTs
    if !ntrecs.is_empty() {
        let mut geos: Vec<NtGeo> = Vec::new();
        for v in vols.iter() { if v.fs == Some(Fs::Ntfs) { if let Some(g) = NtGeo::parse(&v.boot, v.off) { geos.push(g); } } }
        for (o, fs, b) in &vbrs {
            if *fs != Fs::Ntfs { continue; }
            let base = ntfs_base_of_vbr(d, *o, b).unwrap_or(*o);
            if let Some(g) = NtGeo::parse(b, base) { if !geos.iter().any(|x| x.base == g.base) { geos.push(g); } }
        }
        // $MFT record 0 tells where the old volume started
        let mut extra = Vec::new();
        for (o, r) in &ntrecs {
            if r.num == 0 && r.name.as_ref().map(|n| n.0 == "$MFT").unwrap_or(false) {
                if let Some((_, runs)) = r.runs.first() {
                    if let Some((Some(lcn), _)) = runs.first() {
                        let cs_list: Vec<u64> = if geos.is_empty() { vec![4096] } else { geos.iter().map(|g| g.cs).collect() };
                        for cs in cs_list {
                            if let Some(base) = o.checked_sub(lcn * cs) {
                                if !geos.iter().any(|g| g.base == base) && !extra.iter().any(|g: &NtGeo| g.base == base) {
                                    extra.push(NtGeo { base, cs, rec: 1024, mft_lcn: *lcn, total: size - base });
                                }
                            }
                        }
                    }
                }
            }
        }
        geos.extend(extra);
        if geos.is_empty() { geos.push(NtGeo { base: 0, cs: 4096, rec: 1024, mft_lcn: 0, total: size }); }
        geos.sort_by_key(|g| g.base);
        let mut groups: HashMap<u64, (NtGeo, HashMap<u64, NtRec>, HashMap<u64, Vec<(u64, Vec<(Option<u64>, u64)>)>>)> = HashMap::new();
        for (o, r) in ntrecs {
            let g = *geos.iter().rev().find(|g| g.base <= o).unwrap_or(&geos[0]);
            let e = groups.entry(g.base).or_insert_with(|| (g, HashMap::new(), HashMap::new()));
            if r.base_ref != 0 {
                e.2.entry(r.base_ref).or_default().extend(r.runs.iter().cloned());
            } else {
                let keep = match e.1.get(&r.num) { Some(old) => !old.in_use && r.in_use || old.name.is_none(), None => true };
                if keep { e.1.insert(r.num, r); }
            }
        }
        let mut gi = 0;
        let mut keys: Vec<u64> = groups.keys().cloned().collect();
        keys.sort();
        for k in keys {
            let (g, recs, ext) = &groups[&k];
            gi += 1;
            let mut tmp = Vec::new();
            let mut rb = HashMap::new();
            let prefix = format!("deep_ntfs{}/", gi);
            nt_items(g, recs, ext, None, &prefix, "MFT record (deep)", true, &mut tmp, &mut rb);
            for mut it in tmp {
                if it.cond == Cond::Good && it.note.is_empty() { it.note = format!("volume start assumed at {}", fmt_bytes(g.base)); }
                push(&mut items, it);
            }
        }
    }

    // ---- FAT directory sectors
    if !fat.is_empty() {
        // geometry: vote on (data start, cluster size) from "." entries; else use a FAT boot sector
        let mut votes: HashMap<(u64, u64), usize> = HashMap::new();
        for df in &fat {
            for e in &df.ents {
                if e.name == "." && e.clus >= 2 {
                    for k in 0..8 {
                        let cs = 512u64 << k;
                        if let Some(ds) = df.off.checked_sub((e.clus as u64 - 2) * cs) { *votes.entry((ds, cs)).or_default() += 1; }
                    }
                }
            }
        }
        let mut geos: Vec<(u64, u64)> = votes.iter().filter(|(_, &n)| n >= 2).map(|(k, _)| *k).collect();
        geos.sort_by_key(|k| std::cmp::Reverse(votes[k]));
        geos.truncate(4);
        for v in vols.iter() { if let Some(Fs::Fat(_)) = v.fs { if let Some(g) = FatGeo::parse(&v.boot, v.off) { geos.push((g.data_off, g.cs)); } } }
        for (o, fs, b) in &vbrs { if let Fs::Fat(_) = fs { if let Some(g) = FatGeo::parse(b, *o) { geos.push((g.data_off, g.cs)); } } }
        if let Some(&(ds, cs)) = geos.first() {
            // directory name map: cluster offset -> (name, parent cluster offset)
            let mut dir_name: HashMap<u64, String> = HashMap::new();
            let mut parent_of: HashMap<u64, u64> = HashMap::new();
            let clus_of = |off: u64| -> u64 { if off < ds { 0 } else { (off - ds) / cs * cs + ds } };
            for df in &fat {
                let me = clus_of(df.off);
                for e in &df.ents {
                    if e.attr & 0x10 != 0 && e.clus >= 2 && e.name != "." {
                        let child = ds + (e.clus as u64 - 2) * cs;
                        dir_name.entry(child).or_insert_with(|| e.name.clone());
                        parent_of.entry(child).or_insert(me);
                    }
                }
            }
            let path_of = |mut c: u64| -> String {
                let mut parts = Vec::new();
                for _ in 0..32 {
                    match dir_name.get(&c) {
                        Some(n) => { parts.push(n.clone()); c = parent_of.get(&c).cloned().unwrap_or(0); if c == 0 { break; } }
                        None => { parts.push(format!("lost_folder_{:X}", c)); break; }
                    }
                }
                parts.reverse();
                parts.join("/")
            };
            for df in &fat {
                let dir = path_of(clus_of(df.off));
                for e in &df.ents {
                    if e.attr & 0x10 != 0 || e.name == "." { continue; }
                    let size = e.size as u64;
                    let (data, cond, note) = if e.clus < 2 || size == 0 {
                        (Data::Runs(vec![]), if size == 0 { Cond::Good } else { Cond::NoData }, String::new())
                    } else {
                        let o = ds + (e.clus as u64 - 2) * cs;
                        if o + size > size_limit(d) { (Data::Runs(vec![]), Cond::NoData, "start cluster past end of disk".into()) } else {
                            (Data::Runs(vec![(o, size)]), Cond::Likely, "assumed contiguous".into())
                        }
                    };
                    push(&mut items, Item { path: format!("deep_fat/{}/{}", dir, e.name), size, mtime: e.mtime, how: "orphan FAT dir (deep)", cond, note, data });
                }
            }
        }
    }

    // ---- exFAT entry sets
    if !ex.is_empty() {
        let mut geos: Vec<ExGeo> = Vec::new();
        for v in vols.iter() { if v.fs == Some(Fs::ExFat) { if let Some(g) = ExGeo::parse(&v.boot, v.off) { geos.push(g); } } }
        for (o, fs, b) in &vbrs { if *fs == Fs::ExFat { if let Some(g) = ExGeo::parse(b, *o) { if !geos.iter().any(|x| x.base == g.base) { geos.push(g); } } } }
        geos.sort_by_key(|g| g.heap_off);
        if !geos.is_empty() {
            let pick = |o: u64| -> ExGeo { geos.iter().rev().find(|g| g.heap_off <= o).unwrap_or(&geos[0]).clone() };
            let mut dir_name: HashMap<u64, String> = HashMap::new();
            let mut parent_of: HashMap<u64, u64> = HashMap::new();
            for de in &ex {
                let g = pick(de.off);
                if de.ent.dir && g.valid(de.ent.first) {
                    let child = g.clus_off(de.ent.first);
                    let me = if de.off >= g.heap_off { (de.off - g.heap_off) / g.cs * g.cs + g.heap_off } else { 0 };
                    dir_name.entry(child).or_insert_with(|| de.ent.name.clone());
                    parent_of.entry(child).or_insert(me);
                }
            }
            for de in &ex {
                if de.ent.dir { continue; }
                let g = pick(de.off);
                let me = if de.off >= g.heap_off { (de.off - g.heap_off) / g.cs * g.cs + g.heap_off } else { 0 };
                let mut parts = Vec::new();
                let mut c = me;
                for _ in 0..32 {
                    match dir_name.get(&c) {
                        Some(n) => { parts.push(n.clone()); c = parent_of.get(&c).cloned().unwrap_or(0); }
                        None => { if c != 0 && !geos.iter().any(|g2| g2.clus_off(g2.root) == c) { parts.push(format!("lost_folder_{:X}", c)); } break; }
                    }
                }
                parts.reverse();
                let dir = parts.join("/");
                let ev = ExVol { g: g.clone(), fat: vec![], bitmap: vec![] };
                let (r, cond, note) = ev.data(de.ent.first, de.ent.len, true, false, false);
                let cond = if cond == Cond::Good && !de.ent.nofat { Cond::Likely } else { cond };
                let path = if dir.is_empty() { format!("deep_exfat/{}", de.ent.name) } else { format!("deep_exfat/{}/{}", dir, de.ent.name) };
                push(&mut items, Item { path, size: de.ent.len, mtime: de.ent.mtime, how: if de.ent.deleted { "deleted exFAT entry (deep)" } else { "orphan exFAT entry (deep)" }, cond, note: if de.ent.nofat { note } else { "assumed contiguous".into() }, data: Data::Runs(r) });
            }
        }
    }

    // ---- signature carving: files whose directory entries are gone (formatted with another
    // file system, overwritten root, ...). Skips starts that a named file already covers.
    let named: HashSet<u64> = known.iter().chain(items.iter()).map(|it| it.first_off()).collect();
    let mut taken_end = 0u64;
    let mut n_carved = 0usize;
    for (o, k) in carves {
        if o < taken_end || named.contains(&o) { continue; }
        let Some(len) = carve_len(d, o, k) else { continue };
        taken_end = o + len;
        n_carved += 1;
        let ext = if k == Carve::Zip {
            // Office Open XML documents are zips: name them by what is inside
            let h = d.bytes(o, 8192);
            let has = |n: &[u8]| h.windows(n.len()).any(|w| w == n);
            if has(b"word/") { "docx" } else if has(b"xl/") { "xlsx" } else if has(b"ppt/") { "pptx" } else { "zip" }
        } else { k.ext() };
        items.push(Item { path: format!("carved/{}/f{:010}.{}", ext, o / 512, ext), size: len, mtime: None, how: "carved (signature)",
            cond: Cond::Likely, note: "no name: found by file signature, assumed contiguous".into(), data: Data::Runs(vec![(o, len)]) });
    }
    st.carved = n_carved;
    (items, st)
}

fn size_limit(d: &Disk) -> u64 { d.size }

// ===================================================================== signature carving
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Carve { Jpeg, Png, Pdf, Zip, Mp4, Gif }

impl Carve {
    fn ext(&self) -> &'static str {
        match self { Carve::Jpeg => "jpg", Carve::Png => "png", Carve::Pdf => "pdf", Carve::Zip => "zip", Carve::Mp4 => "mp4", Carve::Gif => "gif" }
    }
}

/// File type whose header starts this sector, if any.
fn carve_sig(s: &[u8]) -> Option<Carve> {
    if s[0] == 0xFF && s[1] == 0xD8 && s[2] == 0xFF && (s[3] == 0xE0 || s[3] == 0xE1 || s[3] == 0xDB || s[3] == 0xEE) { return Some(Carve::Jpeg); }
    if &s[0..8] == b"\x89PNG\r\n\x1a\n" { return Some(Carve::Png); }
    if &s[0..5] == b"%PDF-" { return Some(Carve::Pdf); }
    if &s[0..4] == b"PK\x03\x04" { return Some(Carve::Zip); }
    if &s[4..8] == b"ftyp" && s[8..12].iter().all(|c| c.is_ascii_alphanumeric() || *c == b' ') && (8..=256).contains(&u32::from_be_bytes([s[0], s[1], s[2], s[3]])) { return Some(Carve::Mp4); }
    if &s[0..6] == b"GIF89a" || &s[0..6] == b"GIF87a" { return Some(Carve::Gif); }
    None
}

/// Length of a carved file from its own structure (None = not a plausible file).
fn carve_len(d: &mut Disk, o: u64, k: Carve) -> Option<u64> {
    const MAX: u64 = 4 << 30;
    let lim = (d.size - o).min(MAX);
    // reads forward in 1 MiB windows; f(window, window_offset) returns Some(end) when done
    let scan = |d: &mut Disk, start: u64, f: &mut dyn FnMut(&[u8], u64) -> Option<Option<u64>>| -> Option<u64> {
        let mut p = start;
        while p < lim {
            let w = d.bytes(o + p, ((1u64 << 20) + 16).min(lim - p) as usize);
            if let Some(r) = f(&w, p) { return r; }
            p += 1 << 20;
        }
        None
    };
    match k {
        Carve::Jpeg => {
            // walk segments to the start of scan, then find EOI (FF D9) in the entropy-coded data
            let mut p = 2u64;
            loop {
                let h = d.bytes(o + p, 4);
                if h[0] != 0xFF { return None; }
                let m = h[1];
                if m == 0xD8 || (0xD0..=0xD7).contains(&m) || m == 0x01 { p += 2; continue; }
                let len = u16::from_be_bytes([h[2], h[3]]) as u64;
                if len < 2 { return None; }
                p += 2 + len;
                if m == 0xDA { break; }
                if p > lim { return None; }
            }
            scan(d, p, &mut |w, wo| {
                for i in 0..w.len().saturating_sub(1).min(1 << 20) {
                    if w[i] == 0xFF && w[i + 1] == 0xD9 { return Some(Some(wo + i as u64 + 2)); }
                }
                None
            })
        }
        Carve::Png => {
            let mut p = 8u64;
            loop {
                let h = d.bytes(o + p, 8);
                let len = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as u64;
                if !h[4..8].iter().all(|c| c.is_ascii_alphabetic()) || len > lim { return None; }
                p += 12 + len;
                if &h[4..8] == b"IEND" { return Some(p); }
                if p > lim { return None; }
            }
        }
        Carve::Mp4 => {
            let mut p = 0u64;
            let mut boxes = 0;
            loop {
                let h = d.bytes(o + p, 16);
                let mut len = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as u64;
                let ty = &h[4..8];
                if !ty.iter().all(|c| c.is_ascii_alphanumeric() || *c == b' ' || *c == 0xA9) { break; }
                if len == 1 { len = u64::from_be_bytes(h[8..16].try_into().unwrap()); }
                if len < 8 || p + len > lim { break; }
                p += len;
                boxes += 1;
            }
            if boxes >= 2 { Some(p) } else { None }
        }
        Carve::Pdf => scan(d, 0, &mut |w, wo| {
            let n = w.len().min(1 << 20);
            (0..n.saturating_sub(5)).find(|&i| &w[i..i + 5] == b"%%EOF").map(|i| {
                let mut e = wo + i as u64 + 5;
                while e < lim && matches!(d_peek(w, (e - wo) as usize), Some(b'\r') | Some(b'\n')) { e += 1; }
                Some(e)
            })
        }),
        Carve::Zip => scan(d, 0, &mut |w, wo| {
            let n = w.len().min(1 << 20);
            (0..n.saturating_sub(22)).find(|&i| &w[i..i + 4] == b"PK\x05\x06").map(|i| Some(wo + i as u64 + 22 + u16::from_le_bytes([w[i + 20], w[i + 21]]) as u64))
        }),
        Carve::Gif => scan(d, 6, &mut |w, wo| {
            let n = w.len().min(1 << 20);
            (0..n.saturating_sub(2)).find(|&i| w[i] == 0x00 && w[i + 1] == 0x3B).map(|i| Some(wo + i as u64 + 2))
        }),
    }
}

fn d_peek(w: &[u8], i: usize) -> Option<u8> { w.get(i).copied() }

// ===================================================================== writing recovered files
fn sanitize(component: &str) -> String {
    let mut s: String = component.chars().map(|c| if c < ' ' || "<>:\"|?*\\".contains(c) { '_' } else { c }).collect();
    while s.ends_with('.') || s.ends_with(' ') { s.pop(); }
    if s.is_empty() || s == "." || s == ".." { s = "_".into(); }
    let up = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    if ["CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "LPT1", "LPT2", "LPT3"].contains(&up.as_str()) { s = format!("_{}", s); }
    if s.len() > 200 { s = s.chars().take(200).collect(); }
    s
}

fn unique(p: PathBuf) -> PathBuf {
    if !p.exists() { return p; }
    let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let ext = p.extension().map(|s| format!(".{}", s.to_string_lossy())).unwrap_or_default();
    for n in 1.. {
        let q = p.with_file_name(format!("{} ({}){}", stem, n, ext));
        if !q.exists() { return q; }
    }
    unreachable!()
}

pub struct RecoverStats { pub files: u64, pub bytes: u64, pub failed: u64, pub stopped: bool }

pub fn recover_items(d: &mut Disk, items: &[&Item], out: &Path, progress: &mut dyn FnMut(u64, u64) -> bool) -> io::Result<RecoverStats> {
    fs::create_dir_all(out)?;
    let mut report = File::create(out.join("recovery_report.csv"))?;
    writeln!(report, "file,size,condition,found_by,modified,note,source_offset")?;
    let total: u64 = items.iter().map(|i| i.size).sum();
    let mut st = RecoverStats { files: 0, bytes: 0, failed: 0, stopped: false };
    let mut buf = vec![0u8; 1 << 20];
    'outer: for it in items {
        let mut p = out.to_path_buf();
        let comps: Vec<&str> = it.path.split('/').filter(|c| !c.is_empty()).collect();
        for c in &comps { p.push(sanitize(c)); }
        let p = unique(p);
        let res: io::Result<()> = (|| {
            if let Some(par) = p.parent() { fs::create_dir_all(par)?; }
            let mut f = File::create(&p)?;
            match &it.data {
                Data::Inline(v) => f.write_all(&v[..(it.size as usize).min(v.len())])?,
                Data::Runs(r) => {
                    for &(o, l) in r {
                        let mut left = l;
                        let mut pos = o;
                        while left > 0 {
                            let n = left.min(buf.len() as u64) as usize;
                            if o == u64::MAX { buf[..n].fill(0); } else { d.read(pos, &mut buf[..n]); pos += n as u64; }
                            f.write_all(&buf[..n])?;
                            left -= n as u64;
                            st.bytes += n as u64;
                            if !progress(st.bytes, total) { return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped")); }
                        }
                    }
                }
            }
            if let Some(t) = it.mtime { let _ = f.set_modified(UNIX_EPOCH + Duration::from_secs(t.max(0) as u64)); }
            Ok(())
        })();
        let rel = p.strip_prefix(out).map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
        match res {
            Ok(()) => st.files += 1,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => { st.stopped = true; let _ = fs::remove_file(&p); break 'outer; }
            Err(e) => { st.failed += 1; bad(&format!("{}: {}", rel, e)); }
        }
        let q = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
        writeln!(report, "{},{},{},{},{},{},{}", q(&rel), it.size, it.cond.label(), q(it.how),
            it.mtime.map(fmt_time).unwrap_or_default(), q(&it.note), it.first_off())?;
    }
    Ok(st)
}

// ===================================================================== interactive session
fn progress_printer(label: &'static str) -> impl FnMut(u64, u64) -> bool {
    let start = Instant::now();
    let mut last = 0.0f64;
    move |done, total| {
        let t = start.elapsed().as_secs_f64();
        if t - last >= 0.5 || done >= total {
            last = t;
            let pct = if total > 0 { done as f64 * 100.0 / total as f64 } else { 100.0 };
            let rate = done as f64 / t.max(0.001);
            let eta = if rate > 0.0 && total > done { (total - done) as f64 / rate } else { 0.0 };
            print!("\r  {} {:5.1}%  {} of {}  {:.1} MB/s  ETA {}:{:02}   ", label, pct, fmt_bytes(done), fmt_bytes(total), rate / 1e6, eta as u64 / 60, eta as u64 % 60);
            let _ = io::stdout().flush();
            if done >= total { println!(); }
        }
        if user_abort() { println!(); warn("Stopped (Esc)."); return false; }
        true
    }
}

fn matches(it: &Item, f: &str) -> bool {
    if f.is_empty() { return true; }
    let p = it.path.to_ascii_lowercase();
    f.split(|c| c == ',' || c == ' ').filter(|x| !x.is_empty()).any(|t| {
        let t = t.to_ascii_lowercase();
        if let Some(ext) = t.strip_prefix("*.") { it.ext() == ext } else if !t.contains('/') && !t.contains('.') && t.len() <= 5 && it.ext() == t { true } else { p.contains(&t) }
    })
}

fn parse_numbers(s: &str, max: usize) -> Option<Vec<usize>> {
    let mut v = Vec::new();
    for part in s.split(|c| c == ',' || c == ' ').filter(|x| !x.is_empty()) {
        if let Some((a, b)) = part.split_once('-') {
            let (a, b): (usize, usize) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
            if a == 0 || b < a || b > max { return None; }
            v.extend(a..=b);
        } else {
            let n: usize = part.trim().parse().ok()?;
            if n == 0 || n > max { return None; }
            v.push(n);
        }
    }
    if v.is_empty() { None } else { Some(v) }
}

fn stamp() -> String {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    format!("{}{:02}", fmt_time(t).replace(['-', ':'], "").replace(' ', "_"), t.rem_euclid(60))
}

/// Full interactive undelete session. `dest_ok` checks the output folder is not on the source.
pub fn session(d: &mut Disk, dest_ok: &dyn Fn(&Path) -> Result<(), String>) { session_mode(d, dest_ok, false) }

/// Browse what is on a disk, straight from the raw sectors: works when Windows shows the volume
/// as RAW, has no letter for it, or does not mount it at all. Live and deleted files are listed;
/// any of them can be copied out.
pub fn browse(d: &mut Disk, dest_ok: &dyn Fn(&Path) -> Result<(), String>) { session_mode(d, dest_ok, true) }

fn session_mode(d: &mut Disk, dest_ok: &dyn Fn(&Path) -> Result<(), String>, browse: bool) {
    println!();
    if browse {
        head(&format!("Files on {} ({}), read from the raw sectors. The disk is opened read-only.", d.label, fmt_bytes(d.size)));
    } else {
        head(&format!("Recover deleted files from {} ({}). The source is opened read-only.", d.label, fmt_bytes(d.size)));
    }
    let mut vols = find_volumes(d);
    for v in vols.iter_mut() { v.browse = browse; }
    if vols.is_empty() { warn("No partition table and no file system at sector 0 (blank, wiped or RAW)."); }
    for (i, v) in vols.iter().enumerate() {
        info(&format!("Volume {}: {} at {}  {}  {}", i + 1, v.fs.map(|f| f.name()).unwrap_or_else(|| "unknown/RAW".into()), fmt_bytes(v.off), fmt_bytes(v.len), v.origin));
    }
    let mut items: Vec<Item> = Vec::new();
    let mut covered = Covered::default();
    let t0 = Instant::now();
    for i in 0..vols.len() {
        let v = vols[i].clone();
        if v.fs.is_none() { continue; }
        let before = items.len();
        let mut pr = progress_printer("Reading MFT");
        match scan_volume(d, i, &v, &mut items, &mut covered, &mut pr) {
            Some(s) => info(&format!("Volume {}: scanned {}, {} {}", i + 1, s, items.len() - before, if browse { "files" } else { "deleted/recycled files" })),
            None => warn(&format!("Volume {}: file system structures unreadable; the deep scan may still find files.", i + 1)),
        }
    }
    covered.finish();
    dim(&format!("quick scan took {:.1} s", t0.elapsed().as_secs_f64()));
    let formatted_hint = items.is_empty() || vols.iter().all(|v| v.fs.is_none());
    let skip_deep = browse && !vols.iter().all(|v| v.fs.is_none());
    if !skip_deep {
        println!();
        info("Deep scan reads the whole disk once and finds files from before a format, deleted partitions,");
        info("and old MFT records/directories, and carves photos/videos/documents by signature.");
        info("Takes about as long as the read surface scan.");
    }
    let deep = if skip_deep { false }
        else if formatted_hint { !matches!(prompt("Run deep scan? [Y/n]").as_deref(), Some(s) if s.to_ascii_lowercase().starts_with('n')) } else { no_default("Run deep scan? [y/N]") };
    if deep {
        while user_abort() {}
        let mut pr = progress_printer("Deep scan");
        let nv = vols.len();
        let (found, st) = deep_scan(d, &mut vols, &covered, &items, &mut pr);
        info(&format!("Deep scan: {} boot sectors, {} MFT records, {} FAT dir sectors, {} exFAT entry sets, {} carved by signature -> {} new files",
            st.vbrs, st.mft, st.fat_dirs, st.ex_sets, st.carved, found.len()));
        items.extend(found);
        for v in &vols[nv..] {
            good(&format!("Found a lost {} volume at {} ({}); its files are in the list as 'lost partition'.", v.fs.map(|f| f.name()).unwrap_or_default(), fmt_bytes(v.off), fmt_bytes(v.len)));
        }
    }
    if d.bad_sectors > 0 { warn(&format!("{} unreadable sectors were zero-filled. Consider imaging the disk first.", d.bad_sectors)); }
    if items.is_empty() {
        warn("Nothing recoverable found. Try PhotoRec (signature carving) from the recovery menu.");
        return;
    }
    items.sort_by(|a, b| a.path.to_ascii_lowercase().cmp(&b.path.to_ascii_lowercase()));
    if browse {
        let live = items.iter().filter(|i| i.how == "on disk").count();
        println!();
        head(&format!("{} files on the disk, {} deleted / recycled / lost. Folders:", live, items.len() - live));
        let mut dirs: Vec<(String, usize, u64)> = Vec::new();
        for it in &items {
            // <volume prefix>/<up to two folder levels>/
            let parts: Vec<&str> = it.path.split('/').collect();
            let dirs_n = parts.len().saturating_sub(2).min(2);
            let key = if dirs_n == 0 { format!("{}/ (files at the top level)", parts[0]) } else { format!("{}/{}/", parts[0], parts[1..1 + dirs_n].join("/")) };
            match dirs.iter_mut().find(|x| x.0 == key) { Some(x) => { x.1 += 1; x.2 += it.size; } None => dirs.push((key, 1, it.size)) }
        }
        for (k, n, b) in dirs.iter().take(30) { info(&format!("  {:<50} {:>6} files  {:>10}", k, n, fmt_bytes(*b))); }
        if dirs.len() > 30 { dim(&format!("... {} more folders", dirs.len() - 30)); }
    }

    let mut filter = String::new();
    loop {
        let sel: Vec<&Item> = items.iter().filter(|i| matches(i, &filter)).collect();
        println!();
        let count = |c: Cond| sel.iter().filter(|i| i.cond == c).count();
        head(&format!("{} files{} ({}):  good {}  likely {}  overwritten {}  no data {}",
            sel.len(), if filter.is_empty() { String::new() } else { format!(" matching '{}'", filter) },
            fmt_bytes(sel.iter().map(|i| i.size).sum()), count(Cond::Good), count(Cond::Likely), count(Cond::Overwritten), count(Cond::NoData)));
        let mut exts: HashMap<String, usize> = HashMap::new();
        for i in &sel { *exts.entry(i.ext()).or_default() += 1; }
        let mut ev: Vec<_> = exts.into_iter().collect();
        ev.sort_by(|a, b| b.1.cmp(&a.1));
        dim(&format!("types: {}", ev.iter().take(10).map(|(e, n)| format!("{} {}", if e.is_empty() { "(none)" } else { e }, n)).collect::<Vec<_>>().join(", ")));
        for (n, it) in sel.iter().enumerate().take(40) {
            let c = match it.cond { Cond::Good => crate::paint("92", "good  "), Cond::Likely => crate::paint("96", "likely"), Cond::Overwritten => crate::paint("91", "overwr"), Cond::NoData => crate::paint("90", "nodata") };
            let tag = if !browse { "" } else if it.how == "on disk" { "      " } else { "[del] " };
            println!("  {:>4}  {}  {}{:>10}  {:<16}  {}", n + 1, c, tag, fmt_bytes(it.size), it.mtime.map(fmt_time).unwrap_or_default(), it.path);
        }
        if sel.len() > 40 { dim(&format!("... {} more (narrow with a filter)", sel.len() - 40)); }
        println!();
        info("Filter: text in the path or an extension (jpg, *.mp4, DCIM, \"jpg png\").  Blank filter = all.");
        info(&format!("{}: A = all matching files, G = matching good/likely only, or numbers from the list like 3,7-9.", if browse { "Copy out" } else { "Recover" }));
        let Some(ans) = prompt("F <filter> / A / G / numbers / Q") else { return };
        let a = ans.trim();
        let up = a.to_ascii_uppercase();
        let chosen: Vec<&Item> = if up == "Q" {
            return;
        } else if up == "F" || up.starts_with("F ") {
            filter = a[1..].trim().to_string();
            continue;
        } else if up == "A" {
            sel.iter().filter(|i| i.cond != Cond::NoData).cloned().collect()
        } else if up == "G" {
            sel.iter().filter(|i| i.cond == Cond::Good || i.cond == Cond::Likely).cloned().collect()
        } else if let Some(ns) = parse_numbers(a, sel.len().min(40)) {
            ns.into_iter().map(|n| sel[n - 1]).collect()
        } else if a.is_empty() {
            filter.clear();
            continue;
        } else {
            filter = a.to_string();
            continue;
        };
        if chosen.is_empty() { warn("Nothing selected."); continue; }
        let need: u64 = chosen.iter().map(|i| i.size).sum();
        info(&format!("{} files, {} to write.", chosen.len(), fmt_bytes(need)));
        let Some(dest) = prompt("Output folder on a DIFFERENT drive (e.g. D:\\Recovered)") else { return };
        let dest = dest.trim().trim_matches('"');
        if dest.is_empty() { continue; }
        let base = PathBuf::from(dest);
        if let Err(e) = dest_ok(&base) { bad(&e); continue; }
        let out = base.join(format!("DriveDoctor_Recovered_{}", stamp()));
        while user_abort() {}
        let mut pr = progress_printer("Recovering");
        match recover_items(d, &chosen, &out, &mut pr) {
            Ok(st) => {
                good(&format!("Recovered {} files ({}) to {}", st.files, fmt_bytes(st.bytes), out.display()));
                if st.failed > 0 { warn(&format!("{} files could not be written.", st.failed)); }
                info("recovery_report.csv in that folder lists the condition and source of every file.");
                if chosen.iter().any(|i| i.cond == Cond::Likely) {
                    dim("'likely' files assume the data was stored contiguously (normal on cards). If one is corrupt, try PhotoRec.");
                }
            }
            Err(e) => bad(&format!("Could not write to {}: {}", out.display(), e)),
        }
    }
}

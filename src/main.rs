//! DriveDoctor - diagnostic and repair tool for SD cards and USB thumb drives (Windows).
//!
//! Single executable, no external crates. Only disks on the USB, SD or MMC bus are accepted;
//! the disk holding Windows, a page file, or this program is always refused, and every
//! destructive action needs "ERASE <disk number>" typed in.
//!
//!   1  List removable drives
//!   2  Details and health report
//!   3  Clear read-only / bring online
//!   4  Repair file system (chkdsk /f)                      keeps data
//!   5  Read surface scan                                   keeps data
//!   6  Quick fake-capacity probe                           ERASES
//!   7  Full write + verify of every sector (H2testw / f3)  ERASES
//!   8  Wipe, repartition (MBR, 4 MiB aligned), format      ERASES
//!   9  Recover deleted / lost files (any disk, read-only): built-in undelete for
//!      FAT/exFAT/NTFS with a deep scan for formatted drives, plus launchers for
//!      Windows File Recovery, PhotoRec and TestDisk, and disk imaging
//!
//!   T  Windows built-in disk tools: Storage cmdlets, fsutil, chkdsk, winsat, robocopy,
//!      cipher /w, convert, Optimize-Volume, pnputil, manage-bde, format /P
//!
//! Command line: `drivedoctor --list` prints the drive list and exits;
//! `drivedoctor --undelete-image <file>` runs the undelete on a disk image.

#![cfg_attr(not(windows), allow(dead_code, unused_imports))]
#![allow(non_snake_case, clippy::upper_case_acronyms)]

use std::collections::hash_map::RandomState;
use std::ffi::c_void;
use std::fs::OpenOptions;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, BufRead, Write};
use std::process::Command;
use std::ptr::{null, null_mut};
use std::time::Instant;

mod recover;
mod tui;
mod diag;
mod devinfo;
#[cfg(not(windows))]
mod sim;
#[cfg(not(windows))]
use sim::*;

// ===================================================================== Win32 FFI
type HANDLE = *mut c_void;
type BOOL = i32;
const INVALID_HANDLE_VALUE: HANDLE = -1isize as HANDLE;

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const FILE_SHARE_READ: u32 = 1;
const FILE_SHARE_WRITE: u32 = 2;
const OPEN_EXISTING: u32 = 3;
const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;
const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const MEM_RELEASE: u32 = 0x8000;
const PAGE_READWRITE: u32 = 4;
const STD_INPUT_HANDLE: u32 = -10i32 as u32;
const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 4;
const KEY_EVENT: u16 = 1;
const VK_ESCAPE: u16 = 0x1B;

const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;
const IOCTL_STORAGE_GET_DEVICE_NUMBER: u32 = 0x002D_1080;
const IOCTL_DISK_GET_LENGTH_INFO: u32 = 0x0007_405C;
const IOCTL_DISK_GET_DRIVE_GEOMETRY_EX: u32 = 0x0007_00A0;
const IOCTL_DISK_GET_DRIVE_LAYOUT_EX: u32 = 0x0007_0050;
const IOCTL_DISK_IS_WRITABLE: u32 = 0x0007_0024;
const IOCTL_DISK_GET_DISK_ATTRIBUTES: u32 = 0x0007_00F0;

const ERROR_WRITE_PROTECT: u32 = 19;
const TOKEN_QUERY: u32 = 8;
const TOKEN_ELEVATION_CLASS: u32 = 20;
const RRF_RT_REG_DWORD: u32 = 0x18;
const REG_DWORD: u32 = 4;
const HKEY_LOCAL_MACHINE: isize = 0x8000_0002u32 as i32 as isize;
const INVALID_FILE_ATTRIBUTES: u32 = 0xFFFF_FFFF;

const BUS_USB: u32 = 7;
const BUS_SD: u32 = 0xC;
const BUS_MMC: u32 = 0xD;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct InputRecord {
    event_type: u16,
    _pad: u16,
    key_down: i32,
    repeat: u16,
    vk: u16,
    scan: u16,
    ch: u16,
    ctrl: u32,
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn CreateFileW(name: *const u16, access: u32, share: u32, sa: *mut c_void, disp: u32, flags: u32, tmpl: HANDLE) -> HANDLE;
    fn CloseHandle(h: HANDLE) -> BOOL;
    fn ReadFile(h: HANDLE, buf: *mut c_void, n: u32, done: *mut u32, ov: *mut c_void) -> BOOL;
    fn WriteFile(h: HANDLE, buf: *const c_void, n: u32, done: *mut u32, ov: *mut c_void) -> BOOL;
    fn SetFilePointerEx(h: HANDLE, dist: i64, newpos: *mut i64, method: u32) -> BOOL;
    fn FlushFileBuffers(h: HANDLE) -> BOOL;
    fn DeviceIoControl(h: HANDLE, code: u32, inb: *const c_void, insz: u32, outb: *mut c_void, outsz: u32, ret: *mut u32, ov: *mut c_void) -> BOOL;
    fn GetLastError() -> u32;
    fn VirtualAlloc(addr: *mut c_void, size: usize, ty: u32, prot: u32) -> *mut c_void;
    fn VirtualFree(addr: *mut c_void, size: usize, ty: u32) -> BOOL;
    fn GetStdHandle(n: u32) -> HANDLE;
    fn GetConsoleMode(h: HANDLE, mode: *mut u32) -> BOOL;
    fn SetConsoleMode(h: HANDLE, mode: u32) -> BOOL;
    fn GetNumberOfConsoleInputEvents(h: HANDLE, n: *mut u32) -> BOOL;
    fn ReadConsoleInputW(h: HANDLE, buf: *mut InputRecord, len: u32, read: *mut u32) -> BOOL;
    fn GetVolumeInformationW(root: *const u16, name: *mut u16, namesz: u32, serial: *mut u32, maxcomp: *mut u32, flags: *mut u32, fs: *mut u16, fssz: u32) -> BOOL;
    fn GetDiskFreeSpaceExW(root: *const u16, avail: *mut u64, total: *mut u64, free: *mut u64) -> BOOL;
    fn GetFileAttributesW(name: *const u16) -> u32;
    fn GetCurrentProcess() -> HANDLE;
    fn GetLogicalDrives() -> u32;
    fn GetWindowsDirectoryW(buf: *mut u16, size: u32) -> u32;
    fn SetConsoleTitleW(title: *const u16) -> BOOL;
    fn GetConsoleScreenBufferInfo(h: HANDLE, info: *mut c_void) -> BOOL;
    fn FlushConsoleInputBuffer(h: HANDLE) -> BOOL;
    fn GetConsoleWindow() -> *mut c_void;
}

#[cfg(windows)]
#[link(name = "advapi32")]
extern "system" {
    fn OpenProcessToken(p: HANDLE, access: u32, tok: *mut HANDLE) -> BOOL;
    fn GetTokenInformation(tok: HANDLE, class: u32, info: *mut c_void, len: u32, ret: *mut u32) -> BOOL;
    fn RegGetValueW(hkey: isize, sub: *const u16, val: *const u16, flags: u32, ty: *mut u32, data: *mut c_void, len: *mut u32) -> i32;
    fn RegSetKeyValueW(hkey: isize, sub: *const u16, val: *const u16, ty: u32, data: *const c_void, len: u32) -> i32;
}

#[cfg(windows)]
#[link(name = "shell32")]
extern "system" {
    fn SHFormatDrive(hwnd: *mut c_void, drive: u32, fmt_id: u32, options: u32) -> u32;
    fn SHObjectProperties(hwnd: *mut c_void, kind: u32, name: *const u16, page: *const u16) -> BOOL;
    fn ShellExecuteW(hwnd: *mut c_void, op: *const u16, file: *const u16, params: *const u16, dir: *const u16, show: i32) -> isize;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

// ===================================================================== console output
static mut COLOR: bool = false;

fn enable_colors() {
    unsafe {
        let h = GetStdHandle(STD_OUTPUT_HANDLE);
        let mut mode = 0u32;
        if GetConsoleMode(h, &mut mode) != 0 && SetConsoleMode(h, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0 {
            COLOR = true;
        }
    }
}

fn paint(code: &str, s: &str) -> String {
    if unsafe { COLOR } { format!("\x1b[{}m{}\x1b[0m", code, s) } else { s.to_string() }
}
fn info(s: &str) { println!("  {}", s); }
fn good(s: &str) { println!("  {}", paint("92", s)); }
fn warn(s: &str) { println!("  {}", paint("93", s)); }
fn bad(s: &str) { println!("  {}", paint("91", s)); }
fn head(s: &str) { println!("  {}", paint("96", s)); }
fn dim(s: &str) { println!("    {}", paint("90", s)); }

/// Returns None on end of input.
fn prompt(msg: &str) -> Option<String> {
    print!("  {}: ", msg);
    let _ = io::stdout().flush();
    let mut s = String::new();
    match io::stdin().lock().read_line(&mut s) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(s.trim().to_string()),
    }
}

fn yes_default(msg: &str) -> bool {
    !matches!(prompt(msg).as_deref().map(|s| s.to_ascii_lowercase()), Some(ref s) if s.starts_with('n'))
}
fn no_default(msg: &str) -> bool {
    matches!(prompt(msg).as_deref().map(|s| s.to_ascii_lowercase()), Some(ref s) if s.starts_with('y'))
}

/// True if Esc was pressed since the last call. Drains pending console input events.
fn user_abort() -> bool {
    unsafe {
        let h = GetStdHandle(STD_INPUT_HANDLE);
        let mut n = 0u32;
        while GetNumberOfConsoleInputEvents(h, &mut n) != 0 && n > 0 {
            let mut rec = InputRecord::default();
            let mut read = 0u32;
            if ReadConsoleInputW(h, &mut rec, 1, &mut read) == 0 || read == 0 {
                return false;
            }
            if rec.event_type == KEY_EVENT && rec.key_down != 0 && rec.vk == VK_ESCAPE {
                return true;
            }
        }
    }
    false
}

fn fmt_bytes(b: u64) -> String {
    let f = b as f64;
    if f >= 1e12 { format!("{:.2} TB", f / 1e12) }
    else if f >= 1e9 { format!("{:.2} GB", f / 1e9) }
    else if f >= 1e6 { format!("{:.1} MB", f / 1e6) }
    else { format!("{} bytes", b) }
}

fn group(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 { out.push(','); }
        out.push(c);
    }
    out
}

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;
const LARGE_DISK_WARN: u64 = 512 * GIB;
/// Disks that report fixed (non-removable) media and are larger than this are treated as
/// external HDDs/SSDs and refused unless started with --allow-large-fixed.
const FIXED_MEDIA_LIMIT: u64 = 256 * GIB;
static mut ALLOW_LARGE_FIXED: bool = false;
/// Disks the user unlocked in this session with "OVERRIDE <n>": (number, serial, size).
static OVERRIDES: std::sync::Mutex<Vec<(u32, String, u64)>> = std::sync::Mutex::new(Vec::new());

fn overridden(d: &DiskInfo) -> bool {
    OVERRIDES.lock().map(|v| v.iter().any(|(n, s, z)| *n == d.num && *s == d.serial && *z == d.size)).unwrap_or(false)
}

/// The 256 GiB fixed-media refusal can be lifted for one disk, after a full data-loss warning.
/// The Windows disk, page files, Windows installs and the running exe are never overridable.
fn overridable(n: u32) -> bool {
    match get_disk(n) {
        Some(d) => d.size > 0 && allowed_bus(d.bus) && !d.is_removable() && d.size > FIXED_MEDIA_LIMIT && not_system_disk(d).is_ok(),
        None => false,
    }
}

fn offer_override(n: u32) -> bool {
    let Some(d) = get_disk(n) else { return false };
    println!();
    bad("################################################################################");
    bad("##   OVERRIDE: THIS LOOKS LIKE A HARD DRIVE / SSD, NOT A CARD OR THUMB DRIVE   ##");
    bad("################################################################################");
    bad(&format!("Disk {}: {}  [{}]  {}  serial {}", d.num, d.name(), bus_name(d.bus), fmt_bytes(d.size), if d.serial.is_empty() { "-" } else { &d.serial }));
    bad("It reports FIXED media and is larger than 256 GiB: external HDDs and SSDs look exactly like this,");
    bad("and they usually hold backups and projects.");
    let mut total_used = 0u64;
    if d.letters.is_empty() { bad("No mounted volumes (data may still be on it: browse it with B first)."); }
    for (l, _) in &d.letters {
        match volume_info(*l) {
            Some(v) if !v.fs.is_empty() => {
                let used = v.total.saturating_sub(v.free);
                total_used += used;
                bad(&format!("  {}:  {}  '{}'  {} OF DATA ({} total)", l, v.fs, v.label, fmt_bytes(used), fmt_bytes(v.total)));
            }
            _ => bad(&format!("  {}:  RAW / unreadable (may still hold data)", l)),
        }
    }
    if total_used > 0 { bad(&format!("ALL {} WILL BE PERMANENTLY DELETED by option 8 and the write tests 6/7.", fmt_bytes(total_used))); }
    bad("Erase tests overwrite every sector: nothing is recoverable afterwards, not even with the deep scan.");
    warn("The override lasts until DriveDoctor closes and only for this disk. You still type ERASE <n> later.");
    let expect = format!("OVERRIDE {}", n);
    let a = prompt(&format!("Type '{}' to unlock disk {} (anything else cancels)", expect, n)).unwrap_or_default();
    if a.trim() != expect { warn("Not unlocked."); return false; }
    if let Ok(mut v) = OVERRIDES.lock() { v.push((d.num, d.serial.clone(), d.size)); }
    bad(&format!("Disk {} UNLOCKED for this session.", n));
    true
}

// ===================================================================== handles and buffers
struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0); }
    }
}

fn open_path(path: &str, access: u32, flags: u32) -> Result<Handle, u32> {
    let w = wide(path);
    let h = unsafe { CreateFileW(w.as_ptr(), access, FILE_SHARE_READ | FILE_SHARE_WRITE, null_mut(), OPEN_EXISTING, flags, null_mut()) };
    if h == INVALID_HANDLE_VALUE { Err(unsafe { GetLastError() }) } else { Ok(Handle(h)) }
}

fn open_disk(n: u32, write: bool) -> Result<Handle, u32> {
    let access = GENERIC_READ | if write { GENERIC_WRITE } else { 0 };
    open_path(&format!(r"\\.\PhysicalDrive{}", n), access, FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH)
}

fn ioctl(h: &Handle, code: u32, input: &[u8], out: &mut [u8]) -> Result<u32, u32> {
    let mut ret = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            h.0, code,
            if input.is_empty() { null() } else { input.as_ptr() as *const c_void }, input.len() as u32,
            if out.is_empty() { null_mut() } else { out.as_mut_ptr() as *mut c_void }, out.len() as u32,
            &mut ret, null_mut(),
        )
    };
    if ok != 0 { Ok(ret) } else { Err(unsafe { GetLastError() }) }
}

fn rd_u32(b: &[u8], o: usize) -> u32 { u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) }
fn rd_u64(b: &[u8], o: usize) -> u64 { u64::from_le_bytes(b[o..o + 8].try_into().unwrap()) }

/// Page-aligned buffer (required for FILE_FLAG_NO_BUFFERING).
struct AlignedBuf { ptr: *mut u8, len: usize }
impl AlignedBuf {
    fn new(len: usize) -> AlignedBuf {
        let p = unsafe { VirtualAlloc(null_mut(), len, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) } as *mut u8;
        assert!(!p.is_null(), "VirtualAlloc failed");
        AlignedBuf { ptr: p, len }
    }
    fn words(&mut self, bytes: usize) -> &mut [u64] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr as *mut u64, bytes.min(self.len) / 8) }
    }
}
impl Drop for AlignedBuf {
    fn drop(&mut self) {
        unsafe { VirtualFree(self.ptr as *mut c_void, 0, MEM_RELEASE); }
    }
}

fn read_at(h: &Handle, off: u64, buf: &AlignedBuf, len: usize) -> Result<(), u32> {
    unsafe {
        if SetFilePointerEx(h.0, off as i64, null_mut(), 0) == 0 { return Err(GetLastError()); }
        let mut n = 0u32;
        if ReadFile(h.0, buf.ptr as *mut c_void, len as u32, &mut n, null_mut()) == 0 { return Err(GetLastError()); }
        if n as usize != len { return Err(23); }
    }
    Ok(())
}

fn write_at(h: &Handle, off: u64, buf: &AlignedBuf, len: usize) -> Result<(), u32> {
    unsafe {
        if SetFilePointerEx(h.0, off as i64, null_mut(), 0) == 0 { return Err(GetLastError()); }
        let mut n = 0u32;
        if WriteFile(h.0, buf.ptr as *const c_void, len as u32, &mut n, null_mut()) == 0 { return Err(GetLastError()); }
        if n as usize != len { return Err(29); }
    }
    Ok(())
}

// ===================================================================== disk enumeration
#[derive(Clone)]
struct Part {
    number: u32,
    offset: u64,
    length: u64,
}

#[derive(Clone)]
struct DiskInfo {
    num: u32,
    vendor: String,
    product: String,
    revision: String,
    serial: String,
    bus: u32,
    removable_media: bool,
    media_type: u32,
    size: u64,
    sector: u32,
    style: Option<u32>, // 0 MBR, 1 GPT, 2 RAW
    parts: Vec<Part>,
    read_only: bool,
    /// The device itself refuses writes (IOCTL_DISK_IS_WRITABLE): lock switch or locked controller.
    media_wp: bool,
    offline: bool,
    letters: Vec<(char, u32)>, // drive letter, partition number
}

impl DiskInfo {
    fn name(&self) -> String {
        let s = format!("{} {}", self.vendor, self.product);
        let s = s.trim();
        if s.is_empty() { "(unnamed)".into() } else { s.to_string() }
    }
    fn letters_str(&self) -> String {
        self.letters.iter().map(|(l, _)| format!("{}:", l)).collect::<Vec<_>>().join(" ")
    }
    fn style_str(&self) -> &'static str {
        match self.style { Some(0) => "MBR", Some(1) => "GPT", Some(2) => "RAW", _ => "?" }
    }
    fn is_removable(&self) -> bool { self.removable_media || self.media_type == 11 }
    fn blocked_as_fixed(&self) -> bool {
        !self.is_removable() && self.size > FIXED_MEDIA_LIMIT && !unsafe { ALLOW_LARGE_FIXED } && !overridden(self)
    }
    fn sector_size(&self) -> u64 {
        let s = self.sector as u64;
        if s < 512 || s % 512 != 0 { 512 } else { s }
    }
}

fn bus_name(b: u32) -> &'static str {
    match b {
        1 => "SCSI", 2 => "ATAPI", 3 => "ATA", 4 => "1394", 5 => "SSA", 6 => "Fibre", 7 => "USB", 8 => "RAID",
        9 => "iSCSI", 0xA => "SAS", 0xB => "SATA", 0xC => "SD", 0xD => "MMC", 0xE => "Virtual",
        0xF => "FileBacked", 0x10 => "Spaces", 0x11 => "NVMe", 0x12 => "SCM", 0x13 => "UFS", _ => "Unknown",
    }
}

fn allowed_bus(b: u32) -> bool { b == BUS_USB || b == BUS_SD || b == BUS_MMC }

fn cstr_at(buf: &[u8], off: u32) -> String {
    let o = off as usize;
    if o == 0 || o >= buf.len() { return String::new(); }
    let end = buf[o..].iter().position(|&c| c == 0).map(|p| o + p).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[o..end]).trim().to_string()
}

/// Map of drive letter -> (disk number, partition number) for every lettered volume.
fn letter_map() -> Vec<(char, u32, u32)> {
    let mut v = Vec::new();
    let mask = unsafe { GetLogicalDrives() };
    for i in 0..26u32 {
        if mask & (1 << i) == 0 { continue; }
        let l = (b'A' + i as u8) as char;
        if let Ok(h) = open_path(&format!(r"\\.\{}:", l), 0, 0) {
            let mut out = [0u8; 12];
            if ioctl(&h, IOCTL_STORAGE_GET_DEVICE_NUMBER, &[], &mut out).is_ok() {
                let dev_type = rd_u32(&out, 0);
                if dev_type == 7 { // FILE_DEVICE_DISK
                    v.push((l, rd_u32(&out, 4), rd_u32(&out, 8)));
                }
            }
        }
    }
    v
}

fn query_disk(n: u32, letters: &[(char, u32, u32)]) -> Option<DiskInfo> {
    let h = open_path(&format!(r"\\.\PhysicalDrive{}", n), GENERIC_READ, 0)
        .or_else(|_| open_path(&format!(r"\\.\PhysicalDrive{}", n), 0, 0))
        .ok()?;

    // StorageDeviceProperty, PropertyStandardQuery
    let q = [0u8; 12];
    let mut desc = vec![0u8; 1024];
    let mut d = DiskInfo {
        num: n, vendor: String::new(), product: String::new(), revision: String::new(), serial: String::new(),
        bus: 0, removable_media: false, media_type: 0, size: 0, sector: 512, style: None, parts: Vec::new(),
        read_only: false, media_wp: false, offline: false, letters: Vec::new(),
    };
    if ioctl(&h, IOCTL_STORAGE_QUERY_PROPERTY, &q, &mut desc).is_ok() {
        d.removable_media = desc[10] != 0;
        d.vendor = cstr_at(&desc, rd_u32(&desc, 12));
        d.product = cstr_at(&desc, rd_u32(&desc, 16));
        d.revision = cstr_at(&desc, rd_u32(&desc, 20));
        d.serial = cstr_at(&desc, rd_u32(&desc, 24));
        d.bus = rd_u32(&desc, 28);
    }

    let mut len = [0u8; 8];
    if ioctl(&h, IOCTL_DISK_GET_LENGTH_INFO, &[], &mut len).is_ok() {
        d.size = rd_u64(&len, 0);
    }
    let mut geo = [0u8; 256];
    if ioctl(&h, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, &[], &mut geo).is_ok() {
        d.media_type = rd_u32(&geo, 8);
        d.sector = rd_u32(&geo, 20);
        if d.size == 0 { d.size = rd_u64(&geo, 24); }
    }
    let mut layout = vec![0u8; 48 + 144 * 128];
    if ioctl(&h, IOCTL_DISK_GET_DRIVE_LAYOUT_EX, &[], &mut layout).is_ok() {
        let style = rd_u32(&layout, 0);
        let count = rd_u32(&layout, 4) as usize;
        d.style = Some(style);
        for i in 0..count.min(128) {
            let e = 48 + i * 144;
            let offset = rd_u64(&layout, e + 8);
            let length = rd_u64(&layout, e + 16);
            let number = rd_u32(&layout, e + 24);
            let mbr_type = layout[e + 32];
            if length == 0 || (style == 0 && mbr_type == 0) { continue; }
            d.parts.push(Part { number, offset, length });
        }
    }
    let mut attrs = [0u8; 16];
    if ioctl(&h, IOCTL_DISK_GET_DISK_ATTRIBUTES, &[], &mut attrs).is_ok() {
        let a = rd_u64(&attrs, 8);
        d.offline = a & 1 != 0;
        d.read_only = a & 2 != 0;
    }
    if d.size > 0 {
        if let Err(e) = ioctl(&h, IOCTL_DISK_IS_WRITABLE, &[], &mut []) {
            // with the software attribute set, IS_WRITABLE also fails: only blame the media when it is clear
            if e == ERROR_WRITE_PROTECT { d.media_wp = !d.read_only; d.read_only = true; }
        }
    }
    d.letters = letters.iter().filter(|(_, dn, _)| *dn == n).map(|(l, _, p)| (*l, *p)).collect();
    Some(d)
}

fn all_disks() -> Vec<DiskInfo> {
    let lm = letter_map();
    (0..64).filter_map(|n| query_disk(n, &lm)).collect()
}

fn candidate_disks() -> Vec<DiskInfo> {
    all_disks().into_iter().filter(|d| allowed_bus(d.bus)).collect()
}

fn get_disk(n: u32) -> Option<DiskInfo> {
    query_disk(n, &letter_map())
}

fn system_letter() -> char {
    let mut buf = [0u16; 260];
    let n = unsafe { GetWindowsDirectoryW(buf.as_mut_ptr(), 260) };
    if n > 0 { from_wide(&buf).chars().next().unwrap_or('C').to_ascii_uppercase() } else { 'C' }
}

fn file_exists(p: &str) -> bool {
    let w = wide(p);
    unsafe { GetFileAttributesW(w.as_ptr()) != INVALID_FILE_ATTRIBUTES }
}

/// Re-reads the disk and refuses anything that is not plainly a removable USB/SD/MMC disk.
fn assert_safe(n: u32) -> Result<DiskInfo, String> {
    let d = get_disk(n).ok_or(format!("Disk {} not found.", n))?;
    if d.blocked_as_fixed() {
        return Err(format!(
            "Disk {} ({}, {}) reports fixed media and is larger than 256 GiB: this looks like an external HDD/SSD, not a card or thumb drive. Refusing (it can be unlocked with OVERRIDE after a data-loss warning).",
            n, d.name(), fmt_bytes(d.size)));
    }
    if !allowed_bus(d.bus) {
        return Err(format!("Disk {} has bus type {}, not USB/SD/MMC. Refusing. (Hard disks: use 'Wipe a hard disk', H.)", n, bus_name(d.bus)));
    }
    not_system_disk(d)
}

/// For the hard-disk wipe: any bus and size, but never the Windows disk, a page file, a Windows
/// installation, the disk DriveDoctor runs from, a Storage Spaces member or a virtual disk.
fn assert_wipeable(n: u32) -> Result<DiskInfo, String> {
    let d = get_disk(n).ok_or(format!("Disk {} not found.", n))?;
    if d.size == 0 { return Err(format!("Disk {} has no media.", n)); }
    if matches!(d.bus, 0xE | 0xF | 0x10) {
        return Err(format!("Disk {} is a {} disk. Refusing (manage it with the tool that created it).", n, bus_name(d.bus)));
    }
    not_system_disk(d)
}

fn not_system_disk(d: DiskInfo) -> Result<DiskInfo, String> {
    let n = d.num;
    let sys = system_letter();
    if d.letters.iter().any(|(l, _)| *l == sys) {
        return Err(format!("Disk {} holds the Windows drive ({}:). Refusing.", n, sys));
    }
    if let Ok(exe) = std::env::current_exe() {
        let s = exe.to_string_lossy().to_string();
        let s = s.trim_start_matches(r"\\?\");
        let mut it = s.chars();
        if let (Some(l), Some(':')) = (it.next(), it.next()) {
            let l = l.to_ascii_uppercase();
            if d.letters.iter().any(|(x, _)| *x == l) {
                return Err(format!("DriveDoctor is running from disk {} ({}:). Copy it to another drive first.", n, l));
            }
        }
    }
    for (l, _) in &d.letters {
        if file_exists(&format!(r"{}:\pagefile.sys", l)) || file_exists(&format!(r"{}:\swapfile.sys", l)) {
            return Err(format!("Disk {} holds a page file ({}:). Refusing.", n, l));
        }
        if file_exists(&format!(r"{}:\Windows\System32\ntoskrnl.exe", l)) {
            return Err(format!("Disk {} has a Windows installation on {}:. Refusing.", n, l));
        }
    }
    Ok(d)
}

fn same_disk(a: &DiskInfo) -> bool {
    match get_disk(a.num) {
        Some(b) => b.product == a.product && b.vendor == a.vendor && b.serial == a.serial && b.size == a.size,
        None => false,
    }
}

// ===================================================================== UI: disk selection
fn show_disks() -> Vec<DiskInfo> {
    let disks = candidate_disks();
    if disks.is_empty() {
        warn("No USB/SD/MMC disks found. Insert the card/drive, wait a few seconds, try again.");
        warn("(Some PCIe card readers report as SCSI/NVMe; DriveDoctor deliberately ignores those. Use a USB reader.)");
        return disks;
    }
    println!();
    println!("  {:>4}  {:<30} {:<4} {:>10}  {:<5} {:<9} {:<8} {}", "Disk", "Name", "Bus", "Size", "Style", "ReadOnly", "Offline", "Letters");
    println!("  {:>4}  {:<30} {:<4} {:>10}  {:<5} {:<9} {:<8} {}", "----", "----", "---", "----", "-----", "--------", "-------", "-------");
    for d in &disks {
        let size = if d.size > 0 { fmt_bytes(d.size) } else { "no media".into() };
        let mut name = d.name();
        if name.len() > 30 { name.truncate(30); }
        println!("  {:>4}  {:<30} {:<4} {:>10}  {:<5} {:<9} {:<8} {}",
            d.num, name, bus_name(d.bus), size, d.style_str(), d.read_only, d.offline, d.letters_str());
        if d.blocked_as_fixed() {
            warn(&format!("      ^ disk {} reports fixed media and is over 256 GiB (external HDD/SSD?): refused unless you unlock it with OVERRIDE.", d.num));
        } else if !d.is_removable() {
            info(&format!("      ^ disk {} reports fixed media (normal for some USB sticks; external drives also look like this).", d.num));
        }
    }
    println!();
    disks
}

static mut PRESELECT_DISK: Option<u32> = None;
static mut PRESELECT_LETTER: Option<char> = None;

/// Points the next disk / volume prompt at a given disk (used by the diagnosis fixes).
fn preselect(disk: Option<u32>, letter: Option<char>) {
    unsafe { PRESELECT_DISK = disk; PRESELECT_LETTER = letter; }
}
fn take_preselected_disk() -> Option<u32> { unsafe { let v = PRESELECT_DISK; PRESELECT_DISK = None; v } }

fn select_disk() -> Option<DiskInfo> {
    if let Some(n) = take_preselected_disk() {
        return match safe_or_override(n) {
            Ok(d) => { info(&format!("Disk {}: {}  [{}]  {}  {}", d.num, d.name(), bus_name(d.bus), fmt_bytes(d.size), d.letters_str())); Some(d) }
            Err(e) => { bad(&e); None }
        };
    }
    if tui::available() {
        let disks = candidate_disks();
        if disks.is_empty() { show_disks(); return None; }
        // overridable disks stay pickable: choosing one opens the override warning
        let checks: Vec<(u32, Result<(), String>)> = disks.iter().map(|d| (d.num, if d.size == 0 { Err(format!("Disk {} has no media.", d.num)) } else if overridable(d.num) { Ok(()) } else { assert_safe(d.num).map(|_| ()) })).collect();
        let i = tui::pick_disk("Choose a removable disk (USB / SD / MMC)", &disks, &|d| checks.iter().find(|c| c.0 == d.num).map(|c| c.1.clone()).unwrap_or(Ok(())))?;
        let d = match safe_or_override(disks[i].num) { Ok(d) => d, Err(e) => { bad(&e); return None; } };
        info(&format!("Disk {}: {}  [{}]  {}  {}", d.num, d.name(), bus_name(d.bus), fmt_bytes(d.size), d.letters_str()));
        return Some(d);
    }
    let disks = show_disks();
    if disks.is_empty() { return None; }
    let ans = prompt("Disk number (blank = cancel)")?;
    if ans.is_empty() { return None; }
    let n: u32 = match ans.parse() { Ok(n) => n, Err(_) => { warn("Not a number."); return None; } };
    if !disks.iter().any(|d| d.num == n) { bad(&format!("Disk {} is not in the removable list. Refusing.", n)); return None; }
    match safe_or_override(n) {
        Ok(d) if d.size == 0 => { warn(&format!("Disk {} has no media.", n)); None }
        Ok(d) => Some(d),
        Err(e) => { bad(&e); None }
    }
}

/// assert_safe, but a refused large fixed disk gets the override warning instead of a flat no.
fn safe_or_override(n: u32) -> Result<DiskInfo, String> {
    match assert_safe(n) {
        Err(e) if overridable(n) => {
            bad(&e);
            if offer_override(n) { assert_safe(n) } else { Err("Cancelled.".into()) }
        }
        r => r,
    }
}

fn confirm_destructive(d: &DiskInfo, action: &str) -> bool {
    println!();
    bad(&format!("!!! {} ERASES EVERYTHING on this disk !!!", action));
    bad(&format!("Disk {}: {}  [{}]  {}  serial {}", d.num, d.name(), bus_name(d.bus), fmt_bytes(d.size), d.serial));
    for (l, _) in &d.letters {
        match volume_info(*l) {
            Some(v) => bad(&format!("Mounted as {}:  {}  '{}'  {} used of {}", l, v.fs, v.label,
                fmt_bytes(v.total.saturating_sub(v.free)), fmt_bytes(v.total))),
            None => bad(&format!("Mounted as {}:", l)),
        }
    }
    if d.size > LARGE_DISK_WARN {
        warn("This disk reports more than 512 GB. That is unusual for an SD card or thumb drive: it may be an");
        warn("external SSD/HDD, or a fake-capacity card (those often claim 1-2 TB). Double-check before continuing.");
    }
    if overridden(d) {
        bad("REMINDER: this disk was unlocked with OVERRIDE. It is not a card or thumb drive.");
    }
    let expect = format!("ERASE {}", d.num);
    let ans = prompt(&format!("Type '{}' to continue", expect)).unwrap_or_default();
    if !ans.eq_ignore_ascii_case(&expect) { warn("Cancelled."); return false; }
    if !same_disk(d) { bad("The disk changed since it was selected (removed or swapped). Cancelled."); return false; }
    true
}

// ===================================================================== diskpart / external tools
fn diskpart(lines: &[String]) -> i32 {
    let path = std::env::temp_dir().join(format!("dd_diskpart_{}.txt", std::process::id()));
    if let Err(e) = std::fs::write(&path, lines.join("\r\n") + "\r\n") {
        bad(&format!("Cannot write diskpart script: {}", e));
        return -1;
    }
    let out = Command::new("diskpart.exe").arg("/s").arg(&path).output();
    let _ = std::fs::remove_file(&path);
    match out {
        Ok(o) => {
            for l in String::from_utf8_lossy(&o.stdout).lines() {
                if !l.trim().is_empty() { dim(l.trim_end()); }
            }
            o.status.code().unwrap_or(-1)
        }
        Err(e) => { bad(&format!("Cannot run diskpart: {}", e)); -1 }
    }
}

fn dp_clean(n: u32) -> i32 {
    diskpart(&[format!("select disk {}", n), "clean".into()])
}

fn clean_for_raw_access(d: &DiskInfo) -> bool {
    if let Err(e) = assert_safe(d.num) { bad(&e); return false; }
    info("Removing partitions (diskpart clean)...");
    let code = diskpart(&[
        format!("select disk {}", d.num),
        "attributes disk clear readonly noerr".into(),
        "online disk noerr".into(),
        "clean".into(),
    ]);
    std::thread::sleep(std::time::Duration::from_secs(2));
    let d2 = get_disk(d.num);
    if code != 0 || d2.as_ref().map(|x| x.read_only).unwrap_or(true) {
        bad(&format!("Could not clean the disk (diskpart exit code {}).", code));
        warn("If it reports write protection: check the SD lock switch (also on microSD adapters) and try option 3.");
        warn("If it stays write-protected, the controller has locked the flash read-only (typical end of life). Replace it.");
        return false;
    }
    true
}

fn reg_write_protect() -> Option<u32> {
    let sub = wide(r"SYSTEM\CurrentControlSet\Control\StorageDevicePolicies");
    let val = wide("WriteProtect");
    let mut data = 0u32;
    let mut len = 4u32;
    let r = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, sub.as_ptr(), val.as_ptr(), RRF_RT_REG_DWORD, null_mut(), &mut data as *mut u32 as *mut c_void, &mut len) };
    if r == 0 { Some(data) } else { None }
}

fn reg_clear_write_protect() -> bool {
    let sub = wide(r"SYSTEM\CurrentControlSet\Control\StorageDevicePolicies");
    let val = wide("WriteProtect");
    let zero = 0u32;
    unsafe { RegSetKeyValueW(HKEY_LOCAL_MACHINE, sub.as_ptr(), val.as_ptr(), REG_DWORD, &zero as *const u32 as *const c_void, 4) == 0 }
}

struct VolInfo { fs: String, label: String, free: u64, total: u64 }

fn volume_info(l: char) -> Option<VolInfo> {
    let root = wide(&format!(r"{}:\", l));
    let mut name = [0u16; 261];
    let mut fs = [0u16; 261];
    let (mut serial, mut maxc, mut flags) = (0u32, 0u32, 0u32);
    let ok = unsafe { GetVolumeInformationW(root.as_ptr(), name.as_mut_ptr(), 261, &mut serial, &mut maxc, &mut flags, fs.as_mut_ptr(), 261) };
    if ok == 0 { return None; }
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    unsafe { GetDiskFreeSpaceExW(root.as_ptr(), &mut avail, &mut total, &mut free); }
    Some(VolInfo { fs: from_wide(&fs), label: from_wide(&name), free, total })
}

// ===================================================================== raw test engine
const CHUNK: usize = 4 * 1024 * 1024;
const MAX_CONSEC_CHUNK_FAILS: u32 = 16;
const MAX_BAD_SECTORS: u64 = 500_000;

#[derive(Default)]
struct TestResult {
    size: u64,
    bytes_written: u64,
    bytes_verified: u64,
    sectors_tested: u64,
    good_sectors: u64,
    bad_sectors: u64,      // I/O errors
    mismatch_sectors: u64, // read OK, data wrong
    alias_sectors: u64,    // wrong data that belongs to another offset (address wraparound)
    alias_period: u64,     // smallest wraparound distance seen
    first_bad: Option<u64>,
    write_mibps: f64,
    read_mibps: f64,
    aborted: bool,
    device_lost: bool,
    abort_reason: String,
    probe_offsets: Vec<u64>,
    probe_status: Vec<u8>, // 0 ok, 1 write err, 2 read err, 3 wrong data, 4 alias
}

impl TestResult {
    fn mark_bad(&mut self, off: u64) {
        if self.first_bad.map_or(true, |f| off < f) { self.first_bad = Some(off); }
    }
    fn abort(&mut self, why: String) {
        self.aborted = true;
        if self.abort_reason.is_empty() { self.abort_reason = why; }
    }
}

fn is_fatal(err: u32) -> bool {
    // not ready, device gone, no such device, device not connected, invalid handle
    matches!(err, 21 | 55 | 433 | 1167 | 6)
}

#[inline]
fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Pattern word at absolute byte position `pos`. The first word of every sector is
/// (offset XOR seed) so a misplaced sector reveals which offset it was written for.
#[inline]
fn pattern(pos: u64, sector_start: bool, seed: u64) -> u64 {
    if sector_start { pos ^ seed } else { mix(pos ^ seed) }
}

fn fill(w: &mut [u64], off: u64, seed: u64, wps: usize) {
    for (i, x) in w.iter_mut().enumerate() {
        *x = pattern(off + 8 * i as u64, i % wps == 0, seed);
    }
}

/// Compares a buffer read from `off` against the pattern. Returns (bad sectors, any alias).
fn compare(r: &mut TestResult, got: &[u64], off: u64, seed: u64, wps: usize, sector: u64, size: u64) -> (u64, bool) {
    let mut badn = 0;
    let mut any_alias = false;
    let mut b = 0;
    while b < got.len() {
        r.sectors_tested += 1;
        let so = off + 8 * b as u64;
        let ok = (0..wps).all(|k| got[b + k] == pattern(so + 8 * k as u64, k == 0, seed));
        if ok {
            r.good_sectors += 1;
        } else {
            badn += 1;
            r.mismatch_sectors += 1;
            r.mark_bad(so);
            let src = got[b] ^ seed;
            if src != so && src < size && src % sector == 0
                && (1..wps).all(|k| got[b + k] == mix((src + 8 * k as u64) ^ seed))
            {
                any_alias = true;
                r.alias_sectors += 1;
                let p = src.abs_diff(so);
                if r.alias_period == 0 || p < r.alias_period { r.alias_period = p; }
            }
        }
        b += wps;
    }
    (badn, any_alias)
}

struct Progress { start: Instant, last: f64, phase: &'static str }
impl Progress {
    fn new(phase: &'static str) -> Progress { Progress { start: Instant::now(), last: -10.0, phase } }
    fn secs(&self) -> f64 { self.start.elapsed().as_secs_f64().max(0.001) }
    fn show(&mut self, done: u64, total: u64, errors: u64, force: bool) {
        let t = self.start.elapsed().as_secs_f64();
        if !force && t - self.last < 1.0 { return; }
        self.last = t;
        let rate = done as f64 / MIB as f64 / self.secs();
        let pct = if total > 0 { 100.0 * done as f64 / total as f64 } else { 100.0 };
        let eta = if rate > 0.01 {
            let s = ((total - done) as f64 / MIB as f64 / rate) as u64;
            format!("{:02}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
        } else { "--:--:--".into() };
        print!("\r  {:<9} {:>6.2}%  {:>7.1} MiB/s  ETA {}  bad sectors {}     ", self.phase, pct, rate, eta, errors);
        let _ = io::stdout().flush();
    }
    fn done(&mut self, done: u64, total: u64, errors: u64) {
        self.show(done, total, errors, true);
        println!();
    }
}

fn read_scan(n: u32, size: u64, sector: u64) -> Result<TestResult, String> {
    let mut r = TestResult { size, ..Default::default() };
    let h = open_disk(n, false).map_err(|e| format!("Cannot open PhysicalDrive{} (Win32 error {})", n, e))?;
    let buf = AlignedBuf::new(CHUNK);
    let mut p = Progress::new("Reading");
    let mut consec = 0;
    let mut off = 0u64;
    while off < size {
        if user_abort() { r.abort("Stopped by user (Esc).".into()); break; }
        let len = (CHUNK as u64).min(size - off) as usize;
        let secs = len as u64 / sector;
        match read_at(&h, off, &buf, len) {
            Ok(()) => { consec = 0; r.good_sectors += secs; }
            Err(e) if is_fatal(e) => {
                r.device_lost = true;
                r.abort(format!("Device stopped responding (Win32 error {}) at byte {}.", e, off));
                break;
            }
            Err(_) => {
                consec += 1;
                if consec >= MAX_CONSEC_CHUNK_FAILS {
                    r.bad_sectors += secs; r.mark_bad(off);
                    r.abort(format!("Reads keep failing from about byte {}; stopping.", off));
                    break;
                }
                // isolate bad sectors one by one; inside a long bad run, probe 64 sectors ahead
                // and only go back to single sectors once a probe reads (bounded time, exact edges)
                let mut consec_sec = 0;
                let mut s = off;
                let end = off + len as u64;
                while s < end {
                    if consec_sec >= 64 {
                        let step = (64 * sector).min(end - s);
                        if read_at(&h, s + step - sector, &buf, sector as usize).is_err() {
                            r.bad_sectors += step / sector; r.mark_bad(s); s += step;
                            continue;
                        }
                        consec_sec = 0;
                    }
                    if read_at(&h, s, &buf, sector as usize).is_err() {
                        r.bad_sectors += 1; r.mark_bad(s); consec_sec += 1;
                    } else { consec_sec = 0; r.good_sectors += 1; }
                    s += sector;
                }
                if r.bad_sectors > MAX_BAD_SECTORS { r.abort("Too many bad sectors; stopping.".into()); break; }
            }
        }
        r.sectors_tested += secs;
        off += len as u64;
        r.bytes_verified = off;
        p.show(off, size, r.bad_sectors, false);
    }
    p.done(r.bytes_verified, size, r.bad_sectors);
    r.read_mibps = r.bytes_verified as f64 / MIB as f64 / p.secs();
    Ok(r)
}

fn write_verify(n: u32, size: u64, sector: u64, seed: u64) -> Result<TestResult, String> {
    let mut r = TestResult { size, ..Default::default() };
    let wps = (sector / 8) as usize;
    let h = open_disk(n, true).map_err(|e| format!("Cannot open PhysicalDrive{} for writing (Win32 error {})", n, e))?;
    let mut buf = AlignedBuf::new(CHUNK);

    // ---- write pass
    let mut p = Progress::new("Writing");
    let mut consec = 0;
    let mut off = 0u64;
    let mut user_stopped = false;
    while off < size {
        if user_abort() { r.abort("Stopped by user (Esc) during write pass.".into()); user_stopped = true; break; }
        let len = (CHUNK as u64).min(size - off) as usize;
        fill(buf.words(len), off, seed, wps);
        match write_at(&h, off, &buf, len) {
            Ok(()) => consec = 0,
            Err(e) if is_fatal(e) => {
                r.device_lost = true;
                r.abort(format!("Device stopped responding (Win32 error {}) while writing at byte {}.", e, off));
                break;
            }
            Err(_) => {
                r.bad_sectors += len as u64 / sector; r.mark_bad(off);
                consec += 1;
                if consec >= MAX_CONSEC_CHUNK_FAILS {
                    off += len as u64; r.bytes_written = off;
                    r.abort(format!("Writes keep failing from about byte {}; the device likely has less real capacity than it reports.",
                        off.saturating_sub(consec as u64 * CHUNK as u64)));
                    break;
                }
            }
        }
        off += len as u64;
        r.bytes_written = off;
        p.show(off, size, r.bad_sectors, false);
    }
    unsafe { FlushFileBuffers(h.0); }
    p.done(r.bytes_written, size, r.bad_sectors);
    r.write_mibps = r.bytes_written as f64 / MIB as f64 / p.secs();

    // ---- verify pass
    if !r.device_lost && !user_stopped {
        let limit = r.bytes_written;
        let mut p = Progress::new("Verifying");
        consec = 0;
        off = 0;
        while off < limit {
            if user_abort() { r.abort("Stopped by user (Esc) during verify pass.".into()); break; }
            let len = (CHUNK as u64).min(limit - off) as usize;
            match read_at(&h, off, &buf, len) {
                Ok(()) => {
                    consec = 0;
                    let got = buf.words(len);
                    compare(&mut r, got, off, seed, wps, sector, size);
                }
                Err(e) if is_fatal(e) => {
                    r.device_lost = true;
                    r.abort(format!("Device stopped responding (Win32 error {}) while verifying at byte {}.", e, off));
                    break;
                }
                Err(_) => {
                    r.bad_sectors += len as u64 / sector; r.sectors_tested += len as u64 / sector; r.mark_bad(off);
                    consec += 1;
                    if consec >= MAX_CONSEC_CHUNK_FAILS { r.abort("Reads keep failing during verify; stopping.".into()); break; }
                }
            }
            off += len as u64;
            r.bytes_verified = off;
            p.show(off, limit, r.bad_sectors + r.mismatch_sectors, false);
        }
        p.done(r.bytes_verified, limit, r.bad_sectors + r.mismatch_sectors);
        r.read_mibps = r.bytes_verified as f64 / MIB as f64 / p.secs();
    }
    Ok(r)
}

/// Writes 64 KiB blocks on a power-of-two grid (>= 256 points) across the reported size,
/// then reads them back. Catches devices that error out, return junk, or wrap high addresses
/// onto low ones when the wrap lands on another probe. Not a substitute for the full test.
fn quick_probe(n: u32, size: u64, sector: u64, seed: u64) -> Result<TestResult, String> {
    const BLOCK: u64 = 64 * 1024;
    let mut r = TestResult { size, ..Default::default() };
    let wps = (sector / 8) as usize;
    let mut step: u64 = GIB;
    while step > BLOCK && size / step < 256 { step >>= 1; }
    let mut offs = Vec::new();
    let mut o = 0u64;
    while o + BLOCK <= size { offs.push(o); o += step; }
    let last = (size - BLOCK) / sector * sector;
    if offs.last() != Some(&last) { offs.push(last); }
    r.probe_status = vec![0; offs.len()];
    r.probe_offsets = offs.clone();
    let total = offs.len() as u64 * BLOCK;

    let h = open_disk(n, true).map_err(|e| format!("Cannot open PhysicalDrive{} for writing (Win32 error {})", n, e))?;
    let mut buf = AlignedBuf::new(BLOCK as usize);

    let mut p = Progress::new("Writing");
    for (i, &o) in offs.iter().enumerate() {
        if user_abort() { r.abort("Stopped by user (Esc).".into()); return Ok(r); }
        fill(buf.words(BLOCK as usize), o, seed, wps);
        if let Err(e) = write_at(&h, o, &buf, BLOCK as usize) {
            if is_fatal(e) {
                r.device_lost = true;
                r.abort(format!("Device stopped responding (Win32 error {}) while writing probe at byte {}.", e, o));
                return Ok(r);
            }
            r.probe_status[i] = 1; r.bad_sectors += BLOCK / sector; r.mark_bad(o);
        }
        r.bytes_written += BLOCK;
        p.show((i as u64 + 1) * BLOCK, total, r.bad_sectors, false);
    }
    unsafe { FlushFileBuffers(h.0); }
    p.done(total, total, r.bad_sectors);

    let mut p = Progress::new("Verifying");
    for (i, &o) in offs.iter().enumerate() {
        if user_abort() { r.abort("Stopped by user (Esc).".into()); return Ok(r); }
        match read_at(&h, o, &buf, BLOCK as usize) {
            Err(e) if is_fatal(e) => {
                r.device_lost = true;
                r.abort(format!("Device stopped responding (Win32 error {}) while reading probe at byte {}.", e, o));
                return Ok(r);
            }
            Err(_) => {
                if r.probe_status[i] == 0 { r.probe_status[i] = 2; }
                r.bad_sectors += BLOCK / sector; r.mark_bad(o);
            }
            Ok(()) => {
                let got = buf.words(BLOCK as usize);
                let (badn, alias) = compare(&mut r, got, o, seed, wps, sector, size);
                if badn > 0 && r.probe_status[i] == 0 { r.probe_status[i] = if alias { 4 } else { 3 }; }
            }
        }
        r.bytes_verified += BLOCK;
        p.show((i as u64 + 1) * BLOCK, total, r.bad_sectors + r.mismatch_sectors, false);
    }
    p.done(total, total, r.bad_sectors + r.mismatch_sectors);
    Ok(r)
}

#[derive(PartialEq)]
enum Verdict { Pass, FakeWrap(u64), FakeTail(u64), Scattered, Incomplete }

fn seq_verdict(r: &TestResult, sector: u64) -> Verdict {
    if r.bad_sectors + r.mismatch_sectors == 0 && !r.aborted { return Verdict::Pass; }
    if r.alias_sectors > 0 { return Verdict::FakeWrap(r.good_sectors * sector); }
    if let Some(fb) = r.first_bad {
        let total = r.size / sector;
        let failed = total.saturating_sub(r.good_sectors);
        let tail = (r.size - fb) / sector;
        if tail > 0 && failed as f64 >= 0.9 * tail as f64 { return Verdict::FakeTail(fb); }
        return Verdict::Scattered;
    }
    Verdict::Incomplete
}

fn show_result(r: &TestResult, name: &str) {
    println!();
    head(&format!("---- {} result ----", name));
    info(&format!("Reported size        : {}  ({} bytes)", fmt_bytes(r.size), group(r.size)));
    if r.bytes_written > 0 { info(&format!("Written              : {}", fmt_bytes(r.bytes_written))); }
    info(&format!("Read back            : {}", fmt_bytes(r.bytes_verified)));
    if r.write_mibps > 0.0 { info(&format!("Write speed          : {:.1} MiB/s", r.write_mibps)); }
    if r.read_mibps > 0.0 { info(&format!("Read speed           : {:.1} MiB/s", r.read_mibps)); }
    info(&format!("I/O error sectors    : {}", group(r.bad_sectors)));
    if r.mismatch_sectors > 0 || r.bytes_written > 0 {
        info(&format!("Wrong-data sectors   : {}  (of which {} hold data written for another address)", group(r.mismatch_sectors), group(r.alias_sectors)));
    }
    if let Some(fb) = r.first_bad { info(&format!("First failure at     : byte {}  ({})", group(fb), fmt_bytes(fb))); }
    if r.aborted { warn(&format!("Stopped early: {}", r.abort_reason)); }
}

fn new_seed() -> u64 {
    // std seeds RandomState from the OS RNG
    let mut h = RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    h.finish()
}

// ===================================================================== menu actions
fn choose_fs(bytes: u64) -> &'static str {
    let default = if bytes <= 32 * GIB { "FAT32" } else { "exFAT" };
    info("1) FAT32  - widest compatibility, 4 GB max file size; Windows only formats it up to 32 GB");
    info("2) exFAT  - standard for SDXC (>32 GB), cameras, phones, consoles");
    info("3) NTFS   - Windows only");
    let mut fs = match prompt(&format!("File system [default {}]", default)).as_deref() {
        Some("1") => "FAT32", Some("2") => "exFAT", Some("3") => "NTFS", _ => default,
    };
    if fs == "FAT32" && bytes > 32 * GIB {
        warn("Windows refuses FAT32 above 32 GB; using exFAT instead. (Need FAT32 on a big card? Use a third-party formatter.)");
        fs = "exFAT";
    }
    fs
}

/// diskpart: clean (or clean all = zero every sector), new MBR/GPT table, one aligned partition,
/// format, assign a letter. Callers have already run their safety check and confirmation.
fn partition_and_format(d: &DiskInfo, gpt: bool, fs: &str, label: &str, zero: bool, max_bytes: u64) -> bool {
    let mut create = "create partition primary align=4096".to_string();
    if max_bytes > 0 {
        let mb = max_bytes / MIB;
        create = format!("create partition primary size={} align=4096", mb);
        warn(&format!("Partition limited to {} MiB (verified-good region).", group(mb)));
    }
    if zero {
        let hours = d.size as f64 / 150e6 / 3600.0;
        warn(&format!("Writing zeros to all {} first (diskpart clean all). At ~150 MB/s that is about {:.1} h; the window shows no progress until it finishes.", fmt_bytes(d.size), hours));
    }
    info(&format!("Partitioning ({}) and formatting as {}...", if gpt { "GPT" } else { "MBR" }, fs));
    let code = diskpart(&[
        format!("select disk {}", d.num),
        "attributes disk clear readonly noerr".into(),
        "online disk noerr".into(),
        if zero { "clean all".into() } else { "clean".into() },
        if gpt { "convert gpt".into() } else { "convert mbr".into() },
        create,
        format!("format fs={} label=\"{}\" quick", fs.to_lowercase(), label),
        "assign".into(),
    ]);
    std::thread::sleep(std::time::Duration::from_secs(2));
    if code != 0 {
        bad(&format!("diskpart failed (exit code {}). See the output above.", code));
        warn("Write protected -> lock switch / option 3. \"I/O device error\" or timeouts -> failing media or controller (hardware).");
        return false;
    }
    good("Format complete.");
    if let Some(d2) = get_disk(d.num) {
        for (l, _) in &d2.letters {
            if let Some(v) = volume_info(*l) {
                info(&format!("{}:  {}  label '{}'  free {}", l, v.fs, v.label, fmt_bytes(v.free)));
            }
        }
    }
    true
}

fn ask_label(default: &str) -> String {
    let raw = prompt(&format!("Volume label (max 11 chars, blank = {})", default)).unwrap_or_default();
    let mut label: String = raw.chars().filter(|c| c.is_ascii_alphanumeric() || " _-".contains(*c)).collect();
    label = label.trim().chars().take(11).collect::<String>().trim().to_string();
    if label.is_empty() { default.to_string() } else { label }
}

/// Menu action: wipe any non-Windows disk (internal or external HDD/SSD) and leave it formatted.
fn wipe_any_disk() { let _ = wipe_any_disk_inner(); }

fn wipe_any_disk_inner() -> Option<()> {
    let sys = system_letter();
    let disks: Vec<DiskInfo> = all_disks().into_iter().filter(|d| d.size > 0).collect();
    let ok: Vec<(u32, Result<(), String>)> = disks.iter().map(|d| (d.num, assert_wipeable(d.num).map(|_| ()))).collect();
    let pick = if tui::available() {
        tui::pick_disk("Wipe a disk: any disk except the Windows disk", &disks, &|d| ok.iter().find(|c| c.0 == d.num).map(|c| c.1.clone()).unwrap_or(Ok(())))?
    } else {
        println!();
        println!("  {:>4}  {:<30} {:<5} {:>10}  {:<5} {}", "Disk", "Name", "Bus", "Size", "Style", "Letters");
        for (d, c) in disks.iter().zip(&ok) {
            let tag = if d.letters.iter().any(|(l, _)| *l == sys) { "  (Windows disk)".to_string() } else if let Err(e) = &c.1 { format!("  refused: {}", e) } else { String::new() };
            println!("  {:>4}  {:<30} {:<5} {:>10}  {:<5} {}{}", d.num, d.name(), bus_name(d.bus), fmt_bytes(d.size), d.style_str(), d.letters_str(), paint("90", &tag));
        }
        println!();
        let n: u32 = prompt("Disk number to wipe (blank = cancel)")?.trim().parse().ok()?;
        disks.iter().position(|d| d.num == n)?
    };
    let d = match assert_wipeable(disks[pick].num) { Ok(d) => d, Err(e) => { bad(&e); return None; } };
    let internal = !matches!(d.bus, BUS_USB | BUS_SD | BUS_MMC | 4);
    println!();
    info("1) Quick wipe  - delete all partitions, new partition table, quick format (seconds). Data is recoverable");
    info("                 with the deep scan until overwritten.");
    info("2) Zero wipe   - also writes zeros over every sector first (diskpart clean all). Hours per TB. Data is gone.");
    info("3) Open the Windows Format window for one volume instead (keeps the partition layout).");
    let mode = prompt("Mode [1]").unwrap_or_default();
    if mode.trim() == "3" { if let Err(e) = tui::open_gui(tui::Gui::Format, d.letters.first().map(|x| x.0)) { bad(&e); } return None; }
    let zero = mode.trim() == "2";
    if internal {
        bad(&format!("Disk {} is an INTERNAL {} disk, not a USB drive.", d.num, bus_name(d.bus)));
        if !no_default("Wipe an internal disk? (y/N)") { warn("Cancelled."); return None; }
    }
    if !confirm_destructive(&d, if zero { "Zero wipe + repartition + format" } else { "Wipe + repartition + format" }) { return None; }
    let d = match assert_wipeable(d.num) { Ok(x) => x, Err(e) => { bad(&e); return None; } };
    let two_tib = 2 * 1024 * GIB;
    let gpt = if d.size > two_tib {
        info("Over 2 TiB: using GPT (MBR cannot address more than 2 TiB).");
        true
    } else {
        info("Partition table: 1) MBR - works everywhere, incl. TVs, cameras, old PCs   2) GPT - modern PCs, Windows default");
        prompt("Table [1]").map(|a| a.trim() == "2").unwrap_or(false)
    };
    info("File system: 1) NTFS - Windows   2) exFAT - Windows + macOS + TVs/consoles   3) FAT32 (32 GB max)");
    let fs = match prompt("File system [1]").unwrap_or_default().trim() { "2" => "exFAT", "3" if d.size <= 32 * GIB => "FAT32", "3" => { warn("Windows will not format FAT32 over 32 GB; using exFAT."); "exFAT" } _ => "NTFS" };
    let label = ask_label("DATA");
    partition_and_format(&d, gpt, fs, &label, zero, 0);
    Some(())
}

fn reformat(disk: Option<DiskInfo>, max_bytes: u64) {
    let d = match disk {
        Some(d) => d,
        None => {
            let Some(d) = select_disk() else { return };
            if !confirm_destructive(&d, "Wipe + repartition + format") { return; }
            d
        }
    };
    let d = match assert_safe(d.num) { Ok(x) => x, Err(e) => { bad(&e); return; } };
    let part_bytes = if max_bytes > 0 { max_bytes.min(d.size) } else { d.size };
    let fs = choose_fs(part_bytes);
    let label = ask_label("USBDRIVE");
    // MBR for cards and sticks (cameras need it); GPT only where MBR cannot address the disk
    let gpt = part_bytes > 2 * 1024 * GIB;
    partition_and_format(&d, gpt, fs, &label, false, max_bytes);
}

fn recent_disk_events(n: u32) -> Option<Vec<(u32, usize)>> {
    let q = "*[System[Provider[@Name='disk'] and TimeCreated[timediff(@SystemTime) <= 604800000]]]";
    let out = Command::new("wevtutil.exe")
        .args(["qe", "System", &format!("/q:{}", q), "/f:text", "/rd:true", "/c:1000"])
        .output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let needle = format!("\\Harddisk{}\\", n);
    let mut counts: Vec<(u32, usize)> = Vec::new();
    for block in text.split("Event[").skip(1) {
        if !block.contains(&needle) { continue; }
        let id = block.lines()
            .find_map(|l| l.trim().strip_prefix("Event ID:").map(|v| v.trim().parse::<u32>().unwrap_or(0)))
            .unwrap_or(0);
        match counts.iter_mut().find(|(i, _)| *i == id) {
            Some(c) => c.1 += 1,
            None => counts.push((id, 1)),
        }
    }
    Some(counts)
}

/// Any disk (internal ones too, and ones with no media): identity, IDs, SMART, layout, events.
fn details() {
    let Some(d) = select_any_disk(true) else { return };
    println!();
    let row = |k: &str, v: &str| info(&format!("{:<24}: {}", k, v));
    row("Disk number", &d.num.to_string());
    row("Vendor / product", &format!("{} / {}", d.vendor, d.product));
    row("Firmware revision", &d.revision);
    row("Serial number", if d.serial.is_empty() { "(not reported)" } else { &d.serial });
    row("Bus", bus_name(d.bus));
    row("Media", match d.media_type { 11 => "removable", 12 => "fixed", _ => "unknown" });
    row("Size", &if d.size > 0 { format!("{}  ({} bytes, {} sectors)", fmt_bytes(d.size), group(d.size), group(d.size / d.sector_size())) } else { "NO MEDIA (0 bytes)".into() });
    row("Sector size", &d.sector.to_string());
    row("Partition style", d.style_str());
    row("Read-only", &format!("{}{}", d.read_only, if d.media_wp { "  (the device itself refuses writes: lock switch or locked controller)" } else { "" }));
    row("Offline", &d.offline.to_string());
    for (k, v) in devinfo::id_lines(&devinfo::query(d.num)) { row(&k, &v); }
    if d.size == 0 {
        warn("No media: a card reader with no card detected, or a stick whose controller cannot reach its flash.");
        warn("Run 'Drive not showing up?' (N) or Diagnose (G) for what to do next.");
        return;
    }

    if d.parts.is_empty() {
        warn("No partitions: the disk is blank/RAW or its partition table is unreadable. Option 8 rebuilds it.");
    } else {
        println!();
        println!("  {:>4} {:>6} {:>14} {:>9} {:>10} {:<10} {:<12} {:>10}", "Part", "Letter", "Offset", "4MiB-algn", "Size", "FS", "Label", "Free");
        let mut misaligned = false;
        let mut raw = false;
        for p in &d.parts {
            let letter = d.letters.iter().find(|(_, pn)| *pn == p.number).map(|(l, _)| *l);
            let v = letter.and_then(volume_info);
            let aligned = p.offset % (4 * MIB) == 0;
            misaligned |= !aligned;
            let fs = match (&letter, &v) {
                (Some(_), Some(v)) if !v.fs.is_empty() => v.fs.clone(),
                (Some(_), _) => { raw = true; "RAW".into() }
                (None, _) => "(no letter)".into(),
            };
            println!("  {:>4} {:>6} {:>14} {:>9} {:>10} {:<10} {:<12} {:>10}",
                p.number, letter.map(|l| format!("{}:", l)).unwrap_or_default(), group(p.offset), aligned,
                fmt_bytes(p.length), fs, v.as_ref().map(|v| v.label.clone()).unwrap_or_default(),
                v.as_ref().map(|v| fmt_bytes(v.free)).unwrap_or_default());
        }
        println!();
        if misaligned { warn("A partition is not 4 MiB aligned. Flash erase blocks are typically 4 MiB; reformatting (option 8) fixes this and can improve write speed."); }
        if raw { warn("RAW volume: the file system is unreadable. Option 4 may fix minor damage; otherwise option 8."); }
        let used: u64 = d.parts.iter().map(|p| p.length).sum();
        if d.size > 0 && (used as f64) < 0.9 * d.size as f64 {
            warn(&format!("Partitions cover only {} of {}. Option 8 reclaims the rest.", fmt_bytes(used), fmt_bytes(d.size)));
        }
    }

    if reg_write_protect() == Some(1) {
        bad("Registry policy StorageDevicePolicies\\WriteProtect = 1: Windows blocks writes to ALL USB storage. Option 3 can clear it.");
    }

    match recent_disk_events(d.num) {
        Some(c) if !c.is_empty() => {
            let total: usize = c.iter().map(|x| x.1).sum();
            warn(&format!("{} disk driver events in the last 7 days mention Harddisk{} (disk numbers can be reused by other devices):", total, d.num));
            for (id, cnt) in c {
                let desc = match id { 7 => "bad block", 11 => "controller error", 51 => "error during paging", 153 => "I/O retried",
                    154 => "I/O failed (hardware)", 157 => "surprise removal", _ => "" };
                info(&format!("  event {:<4} x{:<5} {}", id, cnt, desc));
            }
        }
        Some(_) => good(&format!("No disk driver errors logged for Harddisk{} in the last 7 days.", d.num)),
        None => info("Could not read the System event log."),
    }

    println!();
    if d.read_only { bad("Disk is READ-ONLY. Try option 3. If it will not clear: lock switch, or the controller has locked itself (end of life)."); }
    if d.offline { warn("Disk is OFFLINE. Option 3 brings it online."); }
    if d.style == Some(2) { warn("Disk is uninitialized (RAW). Option 8 partitions and formats it."); }
    if d.size > LARGE_DISK_WARN { warn("Reported size is very large for removable flash; run option 6 or 7 to rule out a fake-capacity device."); }
}

fn clear_read_only() {
    let Some(d) = select_disk() else { return };
    if reg_write_protect() == Some(1)
        && no_default("Registry policy WriteProtect=1 blocks writes to ALL USB storage. Set it to 0? (y/N)")
    {
        if reg_clear_write_protect() { good("Policy cleared. Unplug and reinsert the drive afterwards."); }
        else { bad("Could not change the registry value."); }
    }
    let mut lines = vec![
        format!("select disk {}", d.num),
        "attributes disk clear readonly noerr".into(),
        "online disk noerr".into(),
    ];
    for (l, _) in &d.letters {
        lines.push(format!("select volume {}", l));
        lines.push("attributes volume clear readonly noerr".into());
        lines.push("attributes volume clear hidden noerr".into());
    }
    diskpart(&lines);
    std::thread::sleep(std::time::Duration::from_secs(1));
    let Some(d2) = get_disk(d.num) else { bad("Disk disappeared."); return };
    if d2.read_only {
        bad("Still read-only. Causes, most likely first:");
        info(" - SD / microSD-adapter lock switch is in the LOCK position (slide it toward the contacts).");
        info(" - The card controller has permanently switched to read-only. Flash controllers do this at end of life");
        info("   or after detecting too many failed blocks. Software cannot undo it; copy anything you need and replace it.");
        return;
    }
    good("Disk read-only flag is clear.");
    for (l, _) in &d2.letters {
        let path = format!(r"{}:\dd_write_test_{:016x}.tmp", l, new_seed());
        let res = (|| -> io::Result<()> {
            let mut f = OpenOptions::new().write(true).create_new(true).open(&path)?;
            f.write_all(b"DriveDoctor write test")?;
            f.sync_all()?;
            drop(f);
            std::fs::remove_file(&path)
        })();
        match res {
            Ok(()) => good(&format!("Write test on {}: OK.", l)),
            Err(e) => bad(&format!("Write test on {}: failed - {}", l, e)),
        }
    }
}

fn repair_fs() {
    let Some(d) = select_disk() else { return };
    if d.letters.is_empty() { warn("No mounted volumes. If the disk shows as RAW, its file system is gone: use option 8."); return; }
    for (l, _) in &d.letters {
        info(&format!("chkdsk {}: /f /x", l));
        let code = Command::new("chkdsk.exe").arg(format!("{}:", l)).args(["/f", "/x"]).status()
            .ok().and_then(|s| s.code()).unwrap_or(-1);
        match code {
            0 => good(&format!("{}: no errors found.", l)),
            1 => good(&format!("{}: errors found and fixed.", l)),
            2 => good(&format!("{}: cleanup performed, no errors.", l)),
            _ => bad(&format!("{}: chkdsk could not check or fix the volume (exit {}). Reformat with option 8.", l, code)),
        }
    }
}

fn surface_scan() {
    let Some(d) = select_disk() else { return };
    let ss = d.sector_size();
    info(&format!("Reading all {} - nothing is written. Press Esc to stop.", fmt_bytes(d.size)));
    let r = match read_scan(d.num, d.size, ss) { Ok(r) => r, Err(e) => { bad(&e); return; } };
    show_result(&r, "Read surface scan");
    if r.bad_sectors == 0 && !r.aborted {
        good("PASS: every sector is readable.");
    } else if r.bad_sectors > 0 {
        bad(&format!("FAIL: {} unreadable sectors. Flash with read errors keeps degrading; a full write test (7)", group(r.bad_sectors)));
        bad("can show whether the controller remaps them, but plan to replace this card.");
    }
    if r.read_mibps > 0.0 && r.read_mibps < 5.0 && !r.aborted {
        warn("Very low read speed: worn flash, a USB 1.1 port/hub, or a poor reader.");
    }
}

fn probe() {
    let Some(d) = select_disk() else { return };
    if !confirm_destructive(&d, "Quick fake-capacity probe") { return; }
    if !clean_for_raw_access(&d) { return; }
    let ss = d.sector_size();
    let r = match quick_probe(d.num, d.size, ss, new_seed()) { Ok(r) => r, Err(e) => { bad(&e); return; } };
    show_result(&r, "Quick probe");
    let n = r.probe_status.len();
    let bad_idx: Vec<usize> = (0..n).filter(|&i| r.probe_status[i] != 0).collect();
    if r.device_lost {
        bad("The device dropped off the bus during the probe. Typical of fakes and dying controllers.");
        return;
    }
    if !bad_idx.is_empty() {
        let first = bad_idx[0];
        let names = ["", "write error", "read error", "wrong data", "data from another address"];
        let mut parts = Vec::new();
        for s in 1..=4u8 {
            let c = r.probe_status.iter().filter(|&&x| x == s).count();
            if c > 0 { parts.push(format!("{} {}", c, names[s as usize])); }
        }
        bad(&format!("FAIL: {} of {} probe points bad ({}).", bad_idx.len(), n, parts.join(", ")));
        if r.alias_sectors > 0 {
            bad(&format!("Address wraparound detected (period {0}). This is a FAKE-CAPACITY device; real capacity is about {0} or less.", fmt_bytes(r.alias_period)));
        } else if bad_idx.len() == n - first {
            let good_to = if first > 0 { r.probe_offsets[first - 1] } else { 0 };
            bad(&format!("Everything from {} upward fails; the last good probe is at {}. Real capacity is about {} - likely a FAKE-CAPACITY device.",
                fmt_bytes(r.probe_offsets[first]), fmt_bytes(good_to), fmt_bytes(good_to)));
        } else {
            bad("Failures are scattered rather than a clean upper region: defective/worn flash rather than a fake.");
        }
        warn("Run option 7 next: it measures the exact usable capacity and can create a safe, smaller partition.");
        dp_clean(d.num);
        return;
    }
    if r.aborted { dp_clean(d.num); return; }
    good(&format!("PASS: all {} probe points across the full {} read back correctly.", n, fmt_bytes(r.size)));
    info("Not a crude fake. Option 7 tests every sector if you want certainty.");
    if yes_default("The disk is now blank. Partition and format it now? (Y/n)") {
        reformat(get_disk(d.num), 0);
    } else {
        dp_clean(d.num);
        info("Left blank (uninitialized).");
    }
}

fn full_test() {
    let Some(d) = select_disk() else { return };
    warn(&format!("This writes and then reads all {}. At 20 MB/s that is roughly {:.0} minutes per pass, two passes.",
        fmt_bytes(d.size), d.size as f64 / 20e6 / 60.0));
    if !confirm_destructive(&d, "Full write + verify test") { return; }
    if !clean_for_raw_access(&d) { return; }
    let ss = d.sector_size();
    let r = match write_verify(d.num, d.size, ss, new_seed()) { Ok(r) => r, Err(e) => { bad(&e); return; } };
    show_result(&r, "Full write + verify");
    let v = seq_verdict(&r, ss);
    let mut limit = 0u64;
    match v {
        Verdict::Pass => good("PASS: every sector held the data written to it. The full capacity is genuine and usable."),
        Verdict::FakeWrap(usable) => {
            bad(&format!("FAKE CAPACITY: high addresses wrap onto low ones (period {}).", fmt_bytes(r.alias_period)));
            bad(&format!("Real, usable capacity is about {} of the {} reported.", fmt_bytes(usable), fmt_bytes(r.size)));
            limit = (usable as f64 * 0.98) as u64;
        }
        Verdict::FakeTail(usable) => {
            bad(&format!("Everything from {0} upward fails. Usable capacity is about {0} of the {1} reported.", fmt_bytes(usable), fmt_bytes(r.size)));
            bad("If that is far below the label, the device is a FAKE-CAPACITY device.");
            limit = (usable as f64 * 0.98) as u64;
        }
        Verdict::Scattered => bad(&format!("FAIL: {} bad sectors scattered across the device. The flash is defective or worn out; replace it.",
            group(r.bad_sectors + r.mismatch_sectors))),
        Verdict::Incomplete => warn("Test did not complete; no verdict."),
    }
    if r.device_lost { bad("The device dropped off the bus during the test. Reinsert it before doing anything else."); return; }

    if limit > 8 * MIB {
        if yes_default(&format!("Create a partition limited to the verified-good {}? (Y/n)", fmt_bytes(limit))) {
            reformat(get_disk(d.num), limit);
            return;
        }
    } else if v == Verdict::Pass {
        if yes_default("The disk holds test data only. Partition and format it now? (Y/n)") {
            reformat(get_disk(d.num), 0);
            return;
        }
    } else if v == Verdict::Scattered
        && no_default("Format it anyway (not recommended - expect silent data corruption)? (y/N)")
    {
        reformat(get_disk(d.num), 0);
        return;
    }
    dp_clean(d.num);
    info("Disk left blank (uninitialized).");
}

// ===================================================================== file recovery (read-only)
const PHOTOREC_URL: &str = "https://www.cgsecurity.org/wiki/TestDisk_Download";

/// Any disk, internal ones included: recovery only reads the source.
fn select_source_disk() -> Option<DiskInfo> { select_any_disk(false) }

/// Any disk. `allow_empty` also offers disks that report no media / 0 bytes (a dead stick or an
/// empty card reader), for the read-only diagnosis and details screens.
fn select_any_disk(allow_empty: bool) -> Option<DiskInfo> {
    if let Some(n) = take_preselected_disk() {
        if let Some(d) = get_disk(n) { info(&format!("Disk {}: {}  [{}]  {}  {}", d.num, d.name(), bus_name(d.bus), fmt_bytes(d.size), d.letters_str())); return Some(d); }
    }
    let disks = all_disks();
    let sys = system_letter();
    if tui::available() {
        if disks.is_empty() { warn("Windows lists no disks at all."); return None; }
        let i = tui::pick_disk("Choose a disk (any disk, read-only use)", &disks, &|d| if d.size == 0 && !allow_empty { Err(format!("Disk {} has no media.", d.num)) } else { Ok(()) })?;
        let d = disks[i].clone();
        info(&format!("Disk {}: {}  [{}]  {}  {}", d.num, d.name(), bus_name(d.bus), fmt_bytes(d.size), d.letters_str()));
        if d.letters.iter().any(|(l, _)| *l == sys) {
            warn("This is the Windows disk: Windows keeps writing to it, so deleted data gets overwritten quickly.");
        }
        return Some(d);
    }
    println!();
    println!("  {:>4}  {:<30} {:<5} {:>10}  {:<5} {}", "Disk", "Name", "Bus", "Size", "Style", "Letters");
    println!("  {:>4}  {:<30} {:<5} {:>10}  {:<5} {}", "----", "----", "---", "----", "-----", "-------");
    for d in &disks {
        let mut name = d.name();
        if name.len() > 30 { name.truncate(30); }
        let size = if d.size > 0 { fmt_bytes(d.size) } else { "no media".into() };
        let tag = if d.letters.iter().any(|(l, _)| *l == sys) { paint("93", "  (Windows disk)") } else { String::new() };
        println!("  {:>4}  {:<30} {:<5} {:>10}  {:<5} {}{}", d.num, name, bus_name(d.bus), size, d.style_str(), d.letters_str(), tag);
    }
    println!();
    let ans = prompt("Source disk number (blank = cancel)")?;
    if ans.is_empty() { return None; }
    let n: u32 = match ans.parse() { Ok(n) => n, Err(_) => { warn("Not a number."); return None; } };
    match disks.into_iter().find(|d| d.num == n) {
        Some(d) if d.size == 0 && !allow_empty => { warn(&format!("Disk {} has no media.", n)); None }
        Some(d) => {
            if d.letters.iter().any(|(l, _)| *l == sys) {
                warn("This is the Windows disk: Windows keeps writing to it, so deleted data gets overwritten quickly.");
                warn("Stop using the PC as much as possible and save recovered files to another drive.");
            }
            Some(d)
        }
        None => { bad(&format!("Disk {} not found.", n)); None }
    }
}

/// Drive letter of an absolute path like `E:\x` (None for UNC/relative).
fn path_letter(p: &std::path::Path) -> Option<char> {
    let s = p.to_string_lossy();
    let s = s.trim_start_matches(r"\\?\");
    let mut it = s.chars();
    match (it.next(), it.next()) { (Some(l), Some(':')) if l.is_ascii_alphabetic() => Some(l.to_ascii_uppercase()), _ => None }
}

/// Refuses an output folder that lives on the source disk (or is the source image).
fn check_dest(dest: &std::path::Path, src_disk: Option<u32>, src_image: Option<&str>) -> Result<(), String> {
    let abs = if dest.is_absolute() || path_letter(dest).is_some() { dest.to_path_buf() } else { std::env::current_dir().map(|c| c.join(dest)).unwrap_or(dest.to_path_buf()) };
    if let Some(img) = src_image {
        if let (Ok(a), Ok(b)) = (std::fs::canonicalize(img), std::fs::canonicalize(&abs)) {
            if b.starts_with(&a) { return Err("The output folder cannot be the source image.".into()); }
        }
    }
    let Some(l) = path_letter(&abs) else {
        if abs.to_string_lossy().starts_with(r"\\") { return Ok(()); } // network share
        return Err("Give a full path with a drive letter, e.g. D:\\Recovered".into());
    };
    if !file_exists(&format!(r"{}:\", l)) { return Err(format!("Drive {}: does not exist.", l)); }
    if let Some(n) = src_disk {
        if let Some((_, dn, _)) = letter_map().into_iter().find(|(x, _, _)| *x == l) {
            if dn == n {
                return Err(format!("{}: is on the disk you are recovering from. Writing there would overwrite the deleted data. Pick another drive.", l));
            }
        }
    }
    std::fs::create_dir_all(&abs).map_err(|e| format!("Cannot create {}: {}", abs.display(), e))?;
    if let Some(v) = volume_info(l) { info(&format!("{}: has {} free.", l, fmt_bytes(v.free))); }
    Ok(())
}

fn open_source(d: &DiskInfo) -> Option<recover::Disk> {
    let label = format!("disk {} {}", d.num, d.name());
    match recover::Disk::open(&format!(r"\\.\PhysicalDrive{}", d.num), d.size, d.sector_size(), label) {
        Ok(x) => Some(x),
        Err(e) => { bad(&format!("Cannot open disk {} for reading: {}", d.num, e)); None }
    }
}

fn builtin_undelete() {
    let Some(d) = select_source_disk() else { return };
    let Some(mut src) = open_source(&d) else { return };
    let n = d.num;
    recover::session(&mut src, &|p| check_dest(p, Some(n), None));
}

/// Menu action: see what is on a drive. Mounted volumes can open in Explorer; the raw listing
/// works on any disk, including RAW volumes, missing letters and unmountable file systems.
fn browse_disk() {
    let Some(d) = select_source_disk() else { return };
    let mut readable = Vec::new();
    for (l, _) in &d.letters {
        match volume_info(*l) {
            Some(v) if !v.fs.is_empty() => { info(&format!("{}:  {}  '{}'  {} used of {}", l, v.fs, v.label, fmt_bytes(v.total.saturating_sub(v.free)), fmt_bytes(v.total))); readable.push(*l); }
            _ => warn(&format!("{}:  RAW: Windows cannot read this file system (the raw listing below still can).", l)),
        }
    }
    if d.letters.is_empty() { warn("No drive letter: Windows has not mounted anything on this disk. Using the raw listing."); }
    if let Some(&l) = readable.first() {
        info("E = open in Explorer   R = raw listing (also shows deleted files; works when Windows cannot read it)");
        let a = prompt("E / R [R]").unwrap_or_default();
        if a.trim().eq_ignore_ascii_case("e") {
            show_cmd(&format!("explorer.exe {}:\\", l));
            let _ = Command::new("explorer.exe").arg(format!("{}:\\", l)).spawn();
            return;
        }
    }
    let Some(mut src) = open_source(&d) else { return };
    let n = d.num;
    recover::browse(&mut src, &|p| check_dest(p, Some(n), None));
}

fn undelete_image(img: &str) {
    match recover::Disk::open(img, 0, 512, img.to_string()) {
        Ok(mut src) => {
            // the image may sit on any disk: only refuse writing next to/into the image's own disk
            let disk = path_letter(std::path::Path::new(img)).and_then(|l| letter_map().into_iter().find(|(x, _, _)| *x == l)).map(|x| x.1);
            if disk.is_some() { info("Recovered files may not go to the drive holding the image."); }
            recover::session(&mut src, &|p| check_dest(p, disk, Some(img)));
        }
        Err(e) => bad(&format!("Cannot open {}: {}", img, e)),
    }
}

fn undelete_image_prompt() {
    let Some(p) = prompt("Image file (full path)") else { return };
    let p = p.trim().trim_matches('"').to_string();
    if !p.is_empty() { undelete_image(&p); }
}

/// Finds a tool on PATH, next to drivedoctor.exe, or in a testdisk-* folder next to it.
fn find_tool(exe: &str) -> Option<std::path::PathBuf> {
    if let Ok(me) = std::env::current_exe() {
        if let Some(dir) = me.parent() {
            let p = dir.join(exe);
            if p.exists() { return Some(p); }
            if let Ok(rd) = std::fs::read_dir(dir) {
                for e in rd.flatten() {
                    let name = e.file_name().to_string_lossy().to_ascii_lowercase();
                    if name.starts_with("testdisk") && e.path().is_dir() {
                        let p = e.path().join(exe);
                        if p.exists() { return Some(p); }
                    }
                }
            }
        }
    }
    let out = Command::new("where.exe").arg(exe).output().ok()?;
    if !out.status.success() { return None; }
    let s = String::from_utf8_lossy(&out.stdout);
    s.lines().next().map(|l| std::path::PathBuf::from(l.trim()))
}

fn ask_dest(src: &DiskInfo) -> Option<std::path::PathBuf> {
    let p = prompt("Output folder on a DIFFERENT drive (e.g. D:\\Recovered)")?;
    let p = p.trim().trim_matches('"');
    if p.is_empty() { return None; }
    let pb = std::path::PathBuf::from(p);
    match check_dest(&pb, Some(src.num), None) { Ok(()) => Some(pb), Err(e) => { bad(&e); None } }
}

fn run_winfr() {
    let Some(tool) = find_tool("winfr.exe") else {
        warn("Windows File Recovery (winfr) is not installed. It is a free Microsoft Store app.");
        if yes_default("Open its Store page now? [Y/n]") {
            let _ = Command::new("cmd.exe").args(["/c", "start", "", "ms-windows-store://pdp/?ProductId=9N26S50LN705"]).status();
        }
        return;
    };
    let Some(d) = select_source_disk() else { return };
    if d.letters.is_empty() {
        warn("winfr needs a drive letter on the source. This disk has none (RAW/no partition): use the built-in undelete or PhotoRec.");
        return;
    }
    let l = if d.letters.len() == 1 { d.letters[0].0 } else {
        let Some(a) = prompt(&format!("Which volume ({})", d.letters_str())) else { return };
        match a.chars().next().map(|c| c.to_ascii_uppercase()) { Some(c) if d.letters.iter().any(|x| x.0 == c) => c, _ => { warn("Not one of the listed letters."); return; } }
    };
    let fs = volume_info(l).map(|v| v.fs).unwrap_or_default();
    let mode = if fs.eq_ignore_ascii_case("NTFS") {
        info("NTFS: /regular finds recently deleted files from the MFT; /extensive also scans for files after a format or corruption.");
        if no_default("Use /extensive? [y/N]") { "/extensive" } else { "/regular" }
    } else {
        info(&format!("{}: winfr only supports /extensive mode on FAT/exFAT (signature based; original names are mostly lost).", if fs.is_empty() { "RAW" } else { &fs }));
        "/extensive"
    };
    let Some(dest) = ask_dest(&d) else { return };
    let Some(dl) = path_letter(&dest) else { warn("winfr needs a destination drive letter."); return };
    let filter = prompt("Name filter, e.g. *.jpg or \\DCIM\\ (blank = everything)").unwrap_or_default();
    let mut cmd = Command::new(&tool);
    cmd.arg(format!("{}:", l)).arg(format!("{}:", dl)).arg(mode);
    if !filter.trim().is_empty() { cmd.arg("/n").arg(filter.trim()); }
    info(&format!("Running: winfr {}: {}: {}{}", l, dl, mode, if filter.trim().is_empty() { String::new() } else { format!(" /n {}", filter.trim()) }));
    info("winfr writes a Recovery_<date> folder on the destination drive. Ctrl+C stops it.");
    match cmd.status() {
        Ok(s) => info(&format!("winfr finished (exit {}).", s.code().unwrap_or(-1))),
        Err(e) => bad(&format!("Could not start winfr: {}", e)),
    }
}

fn testdisk_missing(exe: &str) {
    warn(&format!("{} not found. Download TestDisk & PhotoRec (free, open source) from:", exe));
    info(PHOTOREC_URL);
    info("Extract the zip next to drivedoctor.exe (the testdisk-7.x folder is found automatically) or put it on PATH.");
    if yes_default("Open the download page now? [Y/n]") {
        let _ = Command::new("cmd.exe").args(["/c", "start", "", PHOTOREC_URL]).status();
    }
}

fn run_photorec() {
    let Some(tool) = find_tool("photorec_win.exe") else { testdisk_missing("photorec_win.exe"); return };
    let Some(d) = select_source_disk() else { return };
    let Some(dest) = ask_dest(&d) else { return };
    let out = dest.join("recup_dir");
    info("PhotoRec finds files by their content signatures (JPEG, MP4, PDF, Office, RAW photos, ~480 types).");
    info("It works after a format or on a corrupted card, but file names and folders are not recovered.");
    info("In PhotoRec: pick the partition (or 'No partition' for the whole disk), then [Search]. It only reads the source.");
    let _ = prompt("Press Enter to start PhotoRec");
    let r = Command::new(&tool).current_dir(&dest)
        .args(["/log", "/d"]).arg(&out).arg(format!(r"\\.\PhysicalDrive{}", d.num)).status();
    match r {
        Ok(_) => info(&format!("PhotoRec closed. Files are in {}.N folders; photorec.log is in {}.", out.display(), dest.display())),
        Err(e) => bad(&format!("Could not start PhotoRec: {}", e)),
    }
}

fn run_testdisk() {
    let Some(tool) = find_tool("testdisk_win.exe") else { testdisk_missing("testdisk_win.exe"); return };
    let Some(d) = select_source_disk() else { return };
    warn("TestDisk can WRITE a new partition table. Analyse / Quick Search / list files (P) and copy (C) only read;");
    warn("only choose [Write] if you really want to restore the partition table on this disk.");
    let _ = prompt("Press Enter to start TestDisk");
    if let Err(e) = Command::new(&tool).args(["/log"]).arg(format!(r"\\.\PhysicalDrive{}", d.num)).status() {
        bad(&format!("Could not start TestDisk: {}", e));
    }
}

/// Copies the whole disk to an image file (unreadable sectors become zeros).
fn image_disk() {
    let Some(d) = select_source_disk() else { return };
    let Some(mut src) = open_source(&d) else { return };
    let Some(p) = prompt("Image file to create, on a DIFFERENT drive (e.g. D:\\card.img)") else { return };
    let p = std::path::PathBuf::from(p.trim().trim_matches('"'));
    if p.as_os_str().is_empty() { return; }
    if let Err(e) = p.parent().map(|x| check_dest(x, Some(d.num), None)).unwrap_or(Err("Bad path.".into())) { bad(&e); return; }
    if p.exists() && !no_default(&format!("{} exists. Overwrite? [y/N]", p.display())) { return; }
    let mut f = match std::fs::File::create(&p) { Ok(f) => f, Err(e) => { bad(&format!("{}", e)); return; } };
    info(&format!("Copying {} - the source is only read. Esc stops.", fmt_bytes(d.size)));
    while user_abort() {}
    let mut buf = vec![0u8; CHUNK];
    let mut pr = Progress::new("Imaging");
    let mut off = 0u64;
    while off < d.size {
        let n = (d.size - off).min(CHUNK as u64) as usize;
        src.read_chunk(off, &mut buf[..n]);
        if let Err(e) = f.write_all(&buf[..n]) { bad(&format!("Write failed: {}", e)); return; }
        off += n as u64;
        pr.show(off, d.size, src.bad_sectors, false);
        if user_abort() { warn("Stopped: the image is incomplete."); return; }
    }
    pr.done(off, d.size, src.bad_sectors);
    if src.bad_sectors > 0 {
        warn(&format!("{} unreadable sectors were written as zeros.", group(src.bad_sectors)));
    }
    good(&format!("Image written: {}. Use option 6 to recover from it.", p.display()));
}

fn recovery_menu() {
    if tui::available() { tui::run_menu("Recover files", &recovery_sections()); return; }
    loop {
        println!();
        head("Recover deleted / lost files. The source disk is only read, never written.");
        info("1  Built-in undelete: FAT12/16/32, exFAT, NTFS; keeps names and folders;");
        info("   deep scan finds files after a quick format and lost partitions");
        info("2  Windows File Recovery (winfr, Microsoft Store)");
        info("3  PhotoRec: signature carving, works on formatted or corrupted media (no names)");
        info("4  TestDisk: find lost partitions, browse deleted files");
        info("5  Image a failing disk to a file first");
        info("6  Built-in undelete from an image file");
        info("B  Back");
        let Some(c) = prompt("Choice") else { return };
        while user_abort() {}
        match c.to_ascii_uppercase().as_str() {
            "1" => builtin_undelete(),
            "2" => run_winfr(),
            "3" => run_photorec(),
            "4" => run_testdisk(),
            "5" => image_disk(),
            "6" => undelete_image_prompt(),
            "B" | "Q" | "" => return,
            _ => {}
        }
    }
}

// ===================================================================== Windows built-in disk tools
// Thin wrappers over commands that ship with Windows. Each prints the exact command first, so the
// menu doubles as a cheat sheet.

fn show_cmd(line: &str) { println!("  {}", paint("90", &format!("> {}", line))); }

fn run_tool(exe: &str, args: &[String]) -> i32 {
    show_cmd(&format!("{} {}", exe, args.join(" ")));
    match Command::new(exe).args(args).status() {
        Ok(s) => s.code().unwrap_or(-1),
        Err(e) => { bad(&format!("Could not start {}: {}", exe, e)); -1 }
    }
}

fn run_ps(script: &str) -> i32 {
    show_cmd(&format!("powershell: {}", script));
    match Command::new("powershell.exe").args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", script]).status() {
        Ok(s) => s.code().unwrap_or(-1),
        Err(e) => { bad(&format!("Could not start PowerShell: {}", e)); -1 }
    }
}

/// Picks one drive letter of a disk (asks when there are several).
fn pick_letter(d: &DiskInfo) -> Option<char> {
    if let Some(l) = unsafe { PRESELECT_LETTER } {
        if d.letters.iter().any(|x| x.0 == l) { return Some(l); }
    }
    if d.letters.is_empty() {
        warn("This disk has no mounted volume with a drive letter (use 'Assign a drive letter' first).");
        return None;
    }
    if d.letters.len() == 1 { return Some(d.letters[0].0); }
    let a = prompt(&format!("Which volume ({})", d.letters_str()))?;
    match a.chars().next().map(|c| c.to_ascii_uppercase()) {
        Some(c) if d.letters.iter().any(|x| x.0 == c) => Some(c),
        _ => { warn("Not one of the listed letters."); None }
    }
}

fn ps_quote(s: &str) -> String { format!("'{}'", s.replace('\'', "''")) }

fn wt_health() {
    let Some(d) = select_source_disk() else { return };
    let n = d.num;
    run_ps(&format!(
        "$p = Get-PhysicalDisk | Where-Object DeviceId -eq '{n}'; \
         if (-not $p) {{ 'Storage subsystem does not list disk {n}.'; exit }}; \
         $p | Format-List FriendlyName,SerialNumber,BusType,MediaType,HealthStatus,OperationalStatus,Size,LogicalSectorSize,PhysicalSectorSize,FirmwareVersion; \
         $r = $p | Get-StorageReliabilityCounter -ErrorAction SilentlyContinue; \
         if ($r) {{ $r | Format-List Temperature,TemperatureMax,Wear,ReadErrorsTotal,ReadErrorsUncorrected,WriteErrorsTotal,WriteErrorsUncorrected,PowerOnHours,StartStopCycleCount,LoadUnloadCycleCount }} \
         else {{ 'No reliability (SMART) counters exposed: normal for SD cards and most USB sticks.' }}"));
}

fn wt_fsinfo() {
    let Some(d) = select_source_disk() else { return };
    let Some(l) = pick_letter(&d) else { return };
    let v = format!("{}:", l);
    run_tool("fsutil.exe", &["fsinfo".into(), "volumeinfo".into(), v.clone()]);
    run_tool("fsutil.exe", &["fsinfo".into(), "sectorinfo".into(), v.clone()]);
    if volume_info(l).map(|x| x.fs.eq_ignore_ascii_case("NTFS")).unwrap_or(false) {
        run_tool("fsutil.exe", &["fsinfo".into(), "ntfsinfo".into(), v.clone()]);
        run_tool("fsutil.exe", &["repair".into(), "query".into(), v.clone()]);
    }
    run_tool("fsutil.exe", &["dirty".into(), "query".into(), v]);
}

fn wt_volumes() {
    run_ps("Get-Volume | Sort-Object DriveLetter | Format-Table -AutoSize DriveLetter,FileSystemLabel,FileSystem,DriveType,HealthStatus,@{n='Size';e={'{0:N1} GB' -f ($_.Size/1GB)}},@{n='Free';e={'{0:N1} GB' -f ($_.SizeRemaining/1GB)}},UniqueId");
    run_tool("mountvol.exe", &[]);
}

fn wt_check_readonly() {
    let Some(d) = select_source_disk() else { return };
    let Some(l) = pick_letter(&d) else { return };
    let ntfs = volume_info(l).map(|x| x.fs.eq_ignore_ascii_case("NTFS")).unwrap_or(false);
    // NTFS: /scan is an online check; FAT/exFAT: chkdsk without /f only reports
    let mut a = vec![format!("{}:", l)];
    if ntfs { a.push("/scan".into()); }
    let code = run_tool("chkdsk.exe", &a);
    if code == 0 { good("No problems found."); } else { warn(&format!("chkdsk exit code {}: problems found. 'Repair' fixes them.", code)); }
}

fn wt_chkdsk_r() {
    let Some(d) = select_disk() else { return };
    let Some(l) = pick_letter(&d) else { return };
    info("chkdsk /r checks the file system AND reads every cluster, moving data off unreadable ones. Slow on big cards.");
    if !no_default(&format!("Run chkdsk {}: /r /x (dismounts the volume)? [y/N]", l)) { return; }
    run_tool("chkdsk.exe", &[format!("{}:", l), "/r".into(), "/x".into()]);
}

fn wt_benchmark() {
    let Some(d) = select_source_disk() else { return };
    let Some(l) = pick_letter(&d) else { return };
    info("WinSAT disk test: sequential and random reads (it does not write to the volume).");
    run_tool("winsat.exe", &["disk".into(), "-drive".into(), l.to_string()]);
}

fn wt_optimize() {
    let Some(d) = select_source_disk() else { return };
    let Some(l) = pick_letter(&d) else { return };
    info("1  Analyze fragmentation    2  ReTrim (tell flash which blocks are free; SSDs, some cards)    3  Defragment");
    let Some(c) = prompt("Choice") else { return };
    let op = match c.as_str() { "1" => "-Analyze", "2" => "-ReTrim", "3" => "-Defrag", _ => return };
    run_ps(&format!("Optimize-Volume -DriveLetter {} {} -Verbose", l, op));
}

fn wt_reset_reader() {
    let Some(d) = select_source_disk() else { return };
    info("Restarts the disk's device node (like unplugging and replugging it). Close any open files on it first.");
    if !no_default(&format!("Restart device for disk {}? [y/N]", d.num)) { return; }
    run_ps(&format!(
        "$id = (Get-CimInstance Win32_DiskDrive -Filter 'Index={}').PNPDeviceID; \
         if (-not $id) {{ 'Device not found.'; exit 1 }}; \
         Write-Host \"pnputil /restart-device $id\"; pnputil /restart-device \"$id\"", d.num));
}

fn wt_robocopy() {
    let Some(d) = select_source_disk() else { return };
    let Some(l) = pick_letter(&d) else { return };
    info("Copies every file off the volume, retrying bad reads twice and skipping what stays unreadable.");
    let Some(dest) = ask_dest(&d) else { return };
    let log = dest.join("robocopy.log");
    let code = run_tool("robocopy.exe", &[format!("{}:\\", l), dest.display().to_string(), "/E".into(), "/R:2".into(), "/W:1".into(),
        "/COPY:DAT".into(), "/DCOPY:T".into(), "/XJ".into(), "/XD".into(), "$RECYCLE.BIN".into(), "System Volume Information".into(),
        "/NP".into(), "/TEE".into(), format!("/LOG:{}", log.display())]);
    // robocopy: 0-7 success (bit flags), 8+ some files failed
    if (0..8).contains(&code) { good(&format!("Done. Log: {}", log.display())); } else { warn(&format!("Some files could not be copied (exit {}). See {}", code, log.display())); }
}

fn wt_letter() {
    let Some(d) = select_disk() else { return };
    let n = d.num;
    run_ps(&format!("Get-Partition -DiskNumber {} | Format-Table -AutoSize PartitionNumber,DriveLetter,@{{n='Size';e={{'{{0:N1}} GB' -f ($_.Size/1GB)}}}},Type", n));
    let Some(p) = prompt("Partition number") else { return };
    let Ok(p) = p.trim().parse::<u32>() else { return };
    let Some(l) = prompt("New letter (blank = next free)") else { return };
    let l = l.trim().trim_end_matches(':').to_ascii_uppercase();
    if l.is_empty() {
        run_ps(&format!("Add-PartitionAccessPath -DiskNumber {} -PartitionNumber {} -AssignDriveLetter", n, p));
    } else if l.len() == 1 && l.chars().all(|c| c.is_ascii_alphabetic()) {
        run_ps(&format!("Set-Partition -DiskNumber {} -PartitionNumber {} -NewDriveLetter {}", n, p, l));
    } else { warn("Not a drive letter."); }
}

fn wt_label() {
    let Some(d) = select_disk() else { return };
    let Some(l) = pick_letter(&d) else { return };
    let Some(name) = prompt("New label (blank = remove label)") else { return };
    run_ps(&format!("Set-Volume -DriveLetter {} -NewFileSystemLabel {}", l, ps_quote(name.trim())));
}

fn wt_bitlocker() {
    let Some(d) = select_source_disk() else { return };
    let Some(l) = pick_letter(&d) else { return };
    run_tool("manage-bde.exe", &["-status".into(), format!("{}:", l)]);
}

fn wt_wipe_free() {
    let Some(d) = select_disk() else { return };
    let Some(l) = pick_letter(&d) else { return };
    warn("cipher /w overwrites all FREE space (0x00, 0xFF, random). Existing files stay; deleted files become");
    warn("unrecoverable for good. Takes as long as writing the whole free space three times.");
    if !no_default(&format!("Wipe free space on {}:? [y/N]", l)) { return; }
    run_tool("cipher.exe", &[format!("/w:{}:\\", l)]);
}

fn wt_convert() {
    let Some(d) = select_disk() else { return };
    let Some(l) = pick_letter(&d) else { return };
    let fs = volume_info(l).map(|v| v.fs).unwrap_or_default();
    if !fs.to_ascii_uppercase().starts_with("FAT") || fs.eq_ignore_ascii_case("exFAT") {
        warn(&format!("{}: is {}. convert only turns FAT/FAT32 into NTFS (exFAT is not supported).", l, if fs.is_empty() { "RAW" } else { &fs }));
        return;
    }
    info("Converts FAT32 -> NTFS in place, keeping the files. There is no way back except reformatting.");
    if !no_default(&format!("Convert {}: to NTFS? [y/N]", l)) { return; }
    run_tool("cmd.exe", &["/c".into(), format!("convert {}: /FS:NTFS /X", l)]);
}

fn wt_zero_format() {
    let Some(d) = select_disk() else { return };
    let Some(l) = pick_letter(&d) else { return };
    if !confirm_destructive(&d, &format!("Full format of {}: with a zero pass (format /P:1)", l)) { return; }
    info("A zero pass writes every sector once: roughly the card's size divided by its write speed.");
    let fs = choose_fs(d.size);
    let label = prompt("Label (blank = none)").unwrap_or_default();
    // format.com asks for the current label and Y/N on its own console prompts
    let mut a = vec!["/c".to_string(), format!("format {}: /FS:{} /P:1", l, fs)];
    if !label.trim().is_empty() { a[1].push_str(&format!(" /V:{}", label.trim().replace(' ', "_"))); }
    run_tool("cmd.exe", &a);
}

fn windows_tools_menu() {
    if tui::available() { tui::run_menu("Windows disk tools", &tools_sections()); return; }
    loop {
        println!();
        head("Windows built-in disk tools (each shows the command it runs)");
        info("Read-only, any disk:");
        info("  1  Health / reliability counters        Get-PhysicalDisk, Get-StorageReliabilityCounter");
        info("  2  File system details                  fsutil fsinfo, fsutil dirty query");
        info("  3  All volumes, incl. without letters   Get-Volume, mountvol");
        info("  4  Check file system, no changes        chkdsk /scan");
        info("  5  Read speed benchmark                 winsat disk");
        info("  6  BitLocker status                     manage-bde -status");
        info("  7  Copy all files off a flaky card      robocopy /R:2 /W:1");
        info("Changes something (USB/SD/MMC disks only for 8-11):");
        info("  8  Assign / change drive letter         Set-Partition, Add-PartitionAccessPath");
        info("  9  Change volume label                  Set-Volume");
        info(" 10  Repair + bad-sector scan             chkdsk /r");
        info(" 11  Convert FAT32 to NTFS, keeping files convert /FS:NTFS");
        info(" 12  Optimize: analyze / TRIM / defrag    Optimize-Volume");
        info(" 13  Restart the drive / card reader      pnputil /restart-device");
        warn(" 14  Wipe free space (deleted files)      cipher /w            destroys deleted data");
        warn(" 15  Full format with zero pass           format /P:1          ERASES");
        info("  B  Back");
        let Some(c) = prompt("Choice") else { return };
        while user_abort() {}
        match c.to_ascii_uppercase().as_str() {
            "1" => wt_health(),
            "2" => wt_fsinfo(),
            "3" => wt_volumes(),
            "4" => wt_check_readonly(),
            "5" => wt_benchmark(),
            "6" => wt_bitlocker(),
            "7" => wt_robocopy(),
            "8" => wt_letter(),
            "9" => wt_label(),
            "10" => wt_chkdsk_r(),
            "11" => wt_convert(),
            "12" => wt_optimize(),
            "13" => wt_reset_reader(),
            "14" => wt_wipe_free(),
            "15" => wt_zero_format(),
            "B" | "Q" | "" => return,
            _ => {}
        }
    }
}


// ===================================================================== TUI menu definitions
fn main_sections() -> Vec<tui::Section> {
    use tui::{item, Act, Gui, Risk, Section};
    vec![
        Section { title: "Drives", items: vec![
            item("G", "Diagnose a drive", Risk::Read, "state, write protection, partitions, file systems, dirty bit, health counters, event log, read sample",
                "Runs every read-only check on one disk, shows the raw results with OK / WARN / FAIL per check, then lists fixes for what it found. Tick the fixes you want and DriveDoctor runs them on that disk (anything that changes or erases data still asks first).", None, Act::Run(diag::diagnose)),
            item("N", "Drive not showing up?", Risk::Read, "disk list, Get-PnpDevice (status not OK), Device Manager problem codes",
                "For a stick or card that Windows does not list, lists as 'No Media', or as an Unknown USB Device. Says whether it is hardware (device, controller, flash, cable, port) or software (driver, setting), and what to try next.", Some(Gui::DeviceMgr), Act::Run(devinfo::device_check)),
            item("I", "Drive info (IDs, serial, VID/PID, SMART)", Risk::Read, "IOCTL_STORAGE_QUERY_PROPERTY, Win32_DiskDrive, PnP parent chain, Get-StorageReliabilityCounter, MSStorageDriver_FailurePredictStatus",
                "Any disk, internal ones included: vendor, model, firmware, serial, bus, PnP and USB instance IDs, USB VID:PID and controller maker, SD card CID fields (native SD readers), media type, health, SMART counters and failure prediction, partitions and recent disk errors.", Some(Gui::EventLog), Act::Run(details)),
            item("B", "Browse files on a drive", Risk::Read, "Explorer, or a raw FAT/exFAT/NTFS listing straight from the sectors",
                "See what is on any disk. Opens Explorer when Windows can read it; otherwise lists files from the raw sectors (RAW volumes, no drive letter, damaged table) and lets you copy any of them to another drive. Deleted files are shown too, marked [del].", None, Act::Run(browse_disk)),
            item("1", "List removable drives", Risk::Read, "IOCTL_STORAGE_QUERY_PROPERTY, IOCTL_DISK_GET_DRIVE_LAYOUT_EX",
                "USB, SD and MMC disks with size, partition style, read-only/offline state and drive letters.", Some(Gui::DisksSettings), Act::Run(|| { show_disks(); })),
            item("5", "Read surface scan", Risk::Read, "raw read of \\\\.\\PhysicalDriveN, 4 MiB chunks, per-sector retry",
                "Reads every sector and counts unreadable ones. Nothing is written. Esc stops.", None, Act::Run(surface_scan)),
        ]},
        Section { title: "Repair", items: vec![
            item("3", "Clear read-only / bring online", Risk::Change, "registry WriteProtect=0, diskpart attributes disk/volume clear readonly, online disk",
                "Clears every software write-protect flag Windows knows about, brings the disk online, then proves it with a real write test. A physical lock switch or a controller in permanent read-only mode cannot be fixed by software.", Some(Gui::DiskMgmt), Act::Run(clear_read_only)),
            item("4", "Repair file system", Risk::Change, "chkdsk X: /f /x",
                "Fixes file system errors on each volume of the disk. Files are kept; damaged entries may end up in FOUND.000.", Some(Gui::Properties), Act::Run(repair_fs)),
        ]},
        Section { title: "Test (erases the disk)", items: vec![
            item("6", "Quick fake-capacity probe (~1 min)", Risk::Erase, "64 KiB blocks on a power-of-two grid, write then read back",
                "Detects counterfeit cards that wrap high addresses onto low ones or drop writes past their real size.", Some(Gui::DiskMgmt), Act::Run(probe)),
            item("7", "Full write + verify (slow)", Risk::Erase, "every sector written with an offset-keyed pattern, then read back (H2testw / f3)",
                "Measures real capacity, write/read speed and bad sectors. Can then create a partition limited to the verified-good region.", Some(Gui::DiskMgmt), Act::Run(full_test)),
        ]},
        Section { title: "Format and partition", items: vec![
            item("8", "Wipe, repartition and format", Risk::Erase, "diskpart clean; create partition primary align=4096; format quick",
                "Removes every partition (hidden/OEM ones too), creates one 4 MiB-aligned MBR partition and formats it FAT32 / exFAT / NTFS.", Some(Gui::DiskMgmt), Act::Run(|| reformat(None, 0))),
            item("H", "Wipe a hard disk / SSD (internal or external)", Risk::Erase, "diskpart clean | clean all (zero every sector); convert mbr|gpt; create partition; format",
                "Any disk except the one Windows runs from (also refused: page file, Windows installs, the disk DriveDoctor runs from, Storage Spaces). Quick wipe or zero wipe, MBR or GPT (GPT forced over 2 TiB), NTFS or exFAT. Internal disks need an extra yes.", Some(Gui::DiskMgmt), Act::Run(wipe_any_disk)),
            item("P", "Partitions: Disk Management", Risk::Window, "diskmgmt.msc",
                "Windows' own partition editor: create, delete, shrink, extend, format, change letters, bring disks online.", None, Act::Gui(Gui::DiskMgmt)),
            item("F", "Format a drive (Windows Format dialog)", Risk::Window, "SHFormatDrive",
                "The same Format window as right-click > Format in Explorer. Untick Quick Format to have Windows write zeros to every sector.", None, Act::Gui(Gui::Format)),
            item("O", "Defragment / TRIM: Optimize Drives", Risk::Window, "dfrgui.exe",
                "Windows' Optimize Drives window: analyze, defragment hard disks, TRIM SSDs, and schedule it.", None, Act::Gui(Gui::Optimize)),
        ]},
        Section { title: "Recover", items: vec![
            item("9", "Recover deleted / lost files", Risk::Read, "built-in undelete (FAT/exFAT/NTFS), winfr, PhotoRec, TestDisk",
                "Any disk, internal ones included. The source is only read; recovered files go to another drive.", None, Act::Sub("Recover files", recovery_sections)),
        ]},
        Section { title: "More", items: vec![
            item("T", "Windows built-in disk tools", Risk::Read, "Storage cmdlets, fsutil, chkdsk, winsat, robocopy, cipher, convert, pnputil",
                "15 built-in Windows commands for disks and volumes, each shown before it runs.", None, Act::Sub("Windows disk tools", tools_sections)),
            item("D", "Device Manager", Risk::Window, "devmgmt.msc", "Driver and device state for card readers and USB controllers.", None, Act::Gui(Gui::DeviceMgr)),
            item("C", "Disk Cleanup", Risk::Window, "cleanmgr.exe /d X", "Windows' Disk Cleanup for one drive: temp files, Recycle Bin, old updates.", None, Act::Gui(Gui::Cleanup)),
            item("Q", "Quit", Risk::Read, "", "Leave DriveDoctor.", None, Act::Quit),
        ]},
    ]
}

fn recovery_sections() -> Vec<tui::Section> {
    use tui::{item, Act, Gui, Risk, Section};
    vec![
        Section { title: "Built-in (keeps names and folders)", items: vec![
            item("1", "Undelete from a disk", Risk::Read, "MFT / FAT / exFAT directory walk + optional deep scan of every sector",
                "Deleted files and folders on FAT12/16/32, exFAT and NTFS, Recycle Bin contents with their original paths. The deep scan finds files after a quick format and lost partitions. Output must be on another drive.", None, Act::Run(builtin_undelete)),
            item("6", "Undelete from an image file", Risk::Read, "same engine on a .img / .dd / .bin",
                "Use with option 5: image a failing card once, then recover from the image.", None, Act::Run(undelete_image_prompt)),
            item("5", "Image a failing disk to a file", Risk::Read, "sequential raw read, unreadable sectors written as zeros",
                "Reads the disk once and saves a raw image on another drive.", None, Act::Run(image_disk)),
        ]},
        Section { title: "External tools", items: vec![
            item("2", "Windows File Recovery", Risk::Read, "winfr X: D: /regular | /extensive [/n filter]",
                "Microsoft's command-line recovery (Store app). NTFS: regular or extensive. FAT/exFAT: extensive only (signature based, names mostly lost).", None, Act::Run(run_winfr)),
            item("3", "PhotoRec (signature carving)", Risk::Read, "photorec_win /d <dest>\\recup_dir \\\\.\\PhysicalDriveN",
                "Finds ~480 file types by content. Works after formats and on corrupted media; no names or folders.", Some(Gui::QPhotoRec), Act::Run(run_photorec)),
            item("4", "TestDisk (lost partitions)", Risk::Change, "testdisk_win /log \\\\.\\PhysicalDriveN",
                "Finds lost partitions and can browse deleted files. Its Write step rewrites the partition table.", Some(Gui::DiskMgmt), Act::Run(run_testdisk)),
            item("7", "QPhotoRec (PhotoRec window)", Risk::Window, "qphotorec_win.exe", "PhotoRec's graphical version, if it is next to drivedoctor.exe.", None, Act::Gui(Gui::QPhotoRec)),
        ]},
    ]
}

fn tools_sections() -> Vec<tui::Section> {
    use tui::{item, Act, Gui, Risk, Section};
    vec![
        Section { title: "Read-only, any disk", items: vec![
            item("1", "Health / reliability counters", Risk::Read, "Get-PhysicalDisk | Get-StorageReliabilityCounter",
                "Health status, temperature, wear, read/write error totals, power-on hours. SD cards and most USB sticks expose none.", Some(Gui::DisksSettings), Act::Run(wt_health)),
            item("2", "File system details", Risk::Read, "fsutil fsinfo volumeinfo / sectorinfo / ntfsinfo, fsutil dirty query",
                "Cluster and sector sizes (logical vs physical), MFT location, dirty bit, NTFS self-healing state.", None, Act::Run(wt_fsinfo)),
            item("3", "All volumes, incl. without letters", Risk::Read, "Get-Volume; mountvol", "Every volume Windows knows, with its GUID path.", Some(Gui::DiskMgmt), Act::Run(wt_volumes)),
            item("4", "Check file system (no changes)", Risk::Read, "chkdsk X: /scan  (NTFS)   chkdsk X:  (FAT/exFAT)", "Reports problems without fixing them.", Some(Gui::Properties), Act::Run(wt_check_readonly)),
            item("5", "Read speed benchmark", Risk::Read, "winsat disk -drive X", "Sequential and random read speed.", None, Act::Run(wt_benchmark)),
            item("6", "BitLocker status", Risk::Read, "manage-bde -status X:", "Encryption state and protectors.", Some(Gui::BitLocker), Act::Run(wt_bitlocker)),
            item("7", "Copy all files off a flaky card", Risk::Read, "robocopy X:\\ <dest> /E /R:2 /W:1 /COPY:DAT /DCOPY:T /XJ /LOG:",
                "File-level rescue copy that retries bad reads and keeps going.", None, Act::Run(wt_robocopy)),
        ]},
        Section { title: "Changes the disk", items: vec![
            item("8", "Assign / change drive letter", Risk::Change, "Set-Partition -NewDriveLetter; Add-PartitionAccessPath -AssignDriveLetter", "Gives a volume a letter, or a different one.", Some(Gui::DiskMgmt), Act::Run(wt_letter)),
            item("9", "Change volume label", Risk::Change, "Set-Volume -NewFileSystemLabel", "Renames the volume.", Some(Gui::Properties), Act::Run(wt_label)),
            item("A", "Repair + bad-sector scan", Risk::Change, "chkdsk X: /r /x", "Fixes the file system and reads every cluster, moving data off unreadable ones.", Some(Gui::Properties), Act::Run(wt_chkdsk_r)),
            item("B", "Convert FAT32 to NTFS", Risk::Change, "convert X: /FS:NTFS /X", "In place, files kept. No way back except reformatting.", Some(Gui::DiskMgmt), Act::Run(wt_convert)),
            item("C", "Optimize: analyze / TRIM / defrag", Risk::Change, "Optimize-Volume -Analyze | -ReTrim | -Defrag", "Same engine as the Optimize Drives window.", Some(Gui::Optimize), Act::Run(wt_optimize)),
            item("D", "Restart the drive / card reader", Risk::Change, "pnputil /restart-device <PNPDeviceID>", "Soft unplug/replug of the disk's device node.", Some(Gui::DeviceMgr), Act::Run(wt_reset_reader)),
        ]},
        Section { title: "Destroys data", items: vec![
            item("E", "Wipe free space (deleted files)", Risk::Erase, "cipher /w:X:\\", "Overwrites all free space three times: existing files stay, deleted files become unrecoverable.", Some(Gui::DiskMgmt), Act::Run(wt_wipe_free)),
            item("F", "Full format with zero pass", Risk::Erase, "format X: /FS:<fs> /P:1", "Writes zeros to every sector, then formats.", Some(Gui::Format), Act::Run(wt_zero_format)),
        ]},
    ]
}

// ===================================================================== elevation and main
fn is_elevated() -> bool {
    unsafe {
        let mut tok: HANDLE = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) == 0 { return false; }
        let tok = Handle(tok);
        let mut elev = 0u32;
        let mut ret = 0u32;
        GetTokenInformation(tok.0, TOKEN_ELEVATION_CLASS, &mut elev as *mut u32 as *mut c_void, 4, &mut ret) != 0 && elev != 0
    }
}

fn relaunch_elevated() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let file = wide(&exe.to_string_lossy());
    let args: Vec<String> = std::env::args().skip(1).collect();
    let params = wide(&args.join(" "));
    let op = wide("runas");
    let r = unsafe { ShellExecuteW(null_mut(), op.as_ptr(), file.as_ptr(), params.as_ptr(), null(), 1) };
    r > 32
}

fn pause_exit(code: i32) -> ! {
    let _ = prompt("Press Enter to close");
    std::process::exit(code)
}

fn main() {
    enable_colors();
    let title = wide(&format!("DriveDoctor {}", env!("CARGO_PKG_VERSION")));
    unsafe { SetConsoleTitleW(title.as_ptr()); }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h" || a == "/?") {
        println!("DriveDoctor {} - removable drive diagnostics and repair", env!("CARGO_PKG_VERSION"));
        println!("  drivedoctor          interactive menu (asks for administrator rights)");
        println!("  drivedoctor --list   print removable drives and exit");
        println!("  --allow-large-fixed  also accept fixed-media disks over 256 GiB (external HDD/SSD). Dangerous.");
        println!("  drivedoctor --undelete-image <file>   recover deleted files from a raw disk/partition image");
        return;
    }
    if let Some(i) = args.iter().position(|a| a == "--undelete-image") {
        match args.get(i + 1) {
            Some(img) => undelete_image(img),
            None => bad("--undelete-image needs a file name."),
        }
        pause_exit(0);
    }
    if args.iter().any(|a| a == "--allow-large-fixed") {
        unsafe { ALLOW_LARGE_FIXED = true; }
        warn("--allow-large-fixed: external HDD/SSD-sized fixed disks will NOT be refused.");
    }
    if args.iter().any(|a| a == "--list") {
        if !is_elevated() { warn("Not running as administrator: sizes and layouts may be missing."); }
        show_disks();
        return;
    }
    if !is_elevated() {
        warn("DriveDoctor needs administrator rights for raw disk access. Relaunching elevated...");
        if relaunch_elevated() { return; }
        bad("Elevation was refused or failed. Right-click drivedoctor.exe and choose 'Run as administrator'.");
        pause_exit(1);
    }

    if tui::available() {
        tui::enter();
        tui::run_menu("Main menu", &main_sections());
        tui::leave();
        return;
    }
    println!();
    head(&format!("DriveDoctor {} - removable drive diagnostics and repair", env!("CARGO_PKG_VERSION")));
    println!("  {}", paint("36", "Only USB / SD / MMC disks are listed; the Windows disk is always refused. Esc stops a running test."));

    loop {
        println!();
        info("1  List removable drives");
        info("N  Drive not showing up? (device-level check)");
        info("I  Drive info: IDs, serial, VID/PID, SMART (any disk)");
        info("B  Browse files on a drive (any disk, read-only)");
        info("3  Clear read-only / bring online");
        info("4  Repair file system (chkdsk /f)           keeps data");
        info("5  Read surface scan                         keeps data");
        warn("6  Quick fake-capacity probe (~1 min)        ERASES");
        warn("7  Full write + verify test (slow)           ERASES");
        warn("8  Wipe, repartition and format              ERASES");
        warn("H  Wipe a hard disk / SSD (internal or ext.) ERASES");
        info("P  Partitions: open Disk Management   F  Windows Format dialog");
        good("G  Diagnose a drive (report + pick fixes)    read-only");
        good("9  Recover deleted / lost files (any disk)  read-only");
        info("T  Windows built-in disk tools (health, fsutil, chkdsk, robocopy, cipher, ...)");
        info("Q  Quit");
        let Some(c) = prompt("Choice") else { break };
        // drain any keypresses typed before a test starts so a stray Esc does not abort it
        while user_abort() {}
        match c.to_ascii_uppercase().as_str() {
            "1" => { show_disks(); }
            "2" | "I" => details(),
            "N" => devinfo::device_check(),
            "B" => browse_disk(),
            "H" => wipe_any_disk(),
            "P" => { if let Err(e) = tui::open_gui(tui::Gui::DiskMgmt, None) { bad(&e); } }
            "F" => { if let Err(e) = tui::open_gui(tui::Gui::Format, None) { bad(&e); } }
            "3" => clear_read_only(),
            "4" => repair_fs(),
            "5" => surface_scan(),
            "6" => probe(),
            "7" => full_test(),
            "8" => reformat(None, 0),
            "9" => recovery_menu(),
            "G" => diag::diagnose(),
            "T" => windows_tools_menu(),
            "Q" => break,
            _ => {}
        }
    }
}

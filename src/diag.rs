//! "Diagnose a drive": runs read-only checks, shows the raw results with a verdict per check, and
//! offers a checklist of fixes that the user picks and runs (each fix is an existing DriveDoctor
//! action, pre-pointed at the diagnosed disk).

use super::*;
use tui::{Gui, Key, Risk};

const FSCTL_IS_VOLUME_DIRTY: u32 = 0x0009_0078;

#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum Sev { Ok, Info, Warn, Fail }

impl Sev {
    fn tag(&self) -> (&'static str, &'static str) {
        match self { Sev::Ok => (" OK ", "32"), Sev::Info => ("INFO", "36"), Sev::Warn => ("WARN", "33"), Sev::Fail => ("FAIL", "1;31") }
    }
}

struct Finding { sev: Sev, check: String, value: String, note: String }

#[derive(Clone, Copy, PartialEq)]
enum FixId {
    ClearRo, ResetReader, DevMgr, Recover, Reformat, DiskMgmt, ChkdskF, ChkdskR, Surface, Image,
    FullTest, Probe, AssignLetter, Cleanup, Benchmark,
}

struct Fix { id: FixId, title: &'static str, risk: Risk, why: String, removable_only: bool, picked: bool }

fn fix_info(id: FixId) -> (&'static str, Risk, bool) {
    match id {
        FixId::ClearRo => ("Clear read-only flags and bring online", Risk::Change, true),
        FixId::ResetReader => ("Restart the drive / card reader (pnputil)", Risk::Change, false),
        FixId::DevMgr => ("Open Device Manager", Risk::Window, false),
        FixId::Recover => ("Recover files first (built-in undelete)", Risk::Read, false),
        FixId::Reformat => ("Wipe, repartition (4 MiB aligned) and format", Risk::Erase, true),
        FixId::DiskMgmt => ("Open Disk Management", Risk::Window, false),
        FixId::ChkdskF => ("Repair file system (chkdsk /f)", Risk::Change, true),
        FixId::ChkdskR => ("Repair + bad-sector scan (chkdsk /r)", Risk::Change, true),
        FixId::Surface => ("Read surface scan of every sector", Risk::Read, true),
        FixId::Image => ("Image the disk to a file before it gets worse", Risk::Read, false),
        FixId::FullTest => ("Full write + verify test", Risk::Erase, true),
        FixId::Probe => ("Quick fake-capacity probe", Risk::Erase, true),
        FixId::AssignLetter => ("Assign a drive letter", Risk::Change, true),
        FixId::Cleanup => ("Disk Cleanup", Risk::Window, false),
        FixId::Benchmark => ("Read speed benchmark (winsat)", Risk::Read, false),
    }
}

fn add_fix(v: &mut Vec<Fix>, id: FixId, why: &str) {
    if let Some(f) = v.iter_mut().find(|f| f.id == id) {
        if !f.why.contains(why) { f.why.push_str("; "); f.why.push_str(why); }
        return;
    }
    let (title, risk, removable_only) = fix_info(id);
    v.push(Fix { id, title, risk, why: why.to_string(), removable_only, picked: false });
}

fn volume_dirty(l: char) -> Option<bool> {
    let h = open_path(&format!(r"\\.\{}:", l), GENERIC_READ, 0).ok()?;
    let mut out = [0u8; 4];
    ioctl(&h, FSCTL_IS_VOLUME_DIRTY, &[], &mut out).ok()?;
    Some(rd_u32(&out, 0) & 1 != 0)
}

/// Reads `points` 1 MiB chunks spread across the disk. Returns (bytes read, bad sectors, MB/s).
fn sample_read(n: u32, size: u64, sector: u64, points: u64) -> Result<(u64, u64, f64), String> {
    let h = open_disk(n, false).map_err(|e| format!("cannot open disk (error {})", e))?;
    let chunk = MIB.min(size / sector * sector) as usize;
    if chunk == 0 { return Err("disk reports 0 bytes".into()); }
    let buf = AlignedBuf::new(chunk);
    let last = (size - chunk as u64) / sector * sector;
    let (mut bytes, mut bad_s) = (0u64, 0u64);
    let t = Instant::now();
    for i in 0..points {
        let off = if points <= 1 { 0 } else { last / (points - 1) * i / sector * sector };
        match read_at(&h, off, &buf, chunk) {
            Ok(()) => bytes += chunk as u64,
            Err(_) => {
                let mut s = 0;
                while s < chunk {
                    if read_at(&h, off + s as u64, &buf, sector as usize).is_err() { bad_s += 1; } else { bytes += sector; }
                    s += sector as usize;
                }
            }
        }
        if user_abort() { break; }
    }
    let secs = t.elapsed().as_secs_f64().max(0.001);
    Ok((bytes, bad_s, bytes as f64 / 1e6 / secs))
}

fn ps_health(n: u32) -> Option<Vec<String>> {
    let script = format!(
        "$p = Get-PhysicalDisk | Where-Object DeviceId -eq '{n}'; if ($p) {{ $r = $p | Get-StorageReliabilityCounter -ErrorAction SilentlyContinue; \
         \"$($p.HealthStatus)|$($p.OperationalStatus)|$($r.ReadErrorsUncorrected)|$($r.WriteErrorsUncorrected)|$($r.Wear)|$($r.Temperature)\" }}");
    let out = Command::new("powershell.exe").args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &script]).output().ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { return None; }
    Some(s.split('|').map(|x| x.trim().to_string()).collect())
}

fn step(name: &str) { print!("  {} ... ", name); let _ = io::stdout().flush(); }
fn done(s: &str) { println!("{}", s); }

/// Runs every check. `thorough` adds a read-only chkdsk per volume and a bigger read sample.
fn run_checks(d: &DiskInfo, thorough: bool) -> (Vec<Finding>, Vec<Fix>) {
    let mut f: Vec<Finding> = Vec::new();
    let mut x: Vec<Fix> = Vec::new();
    let mut add = |sev, check: &str, value: String, note: &str| f.push(Finding { sev, check: check.into(), value, note: note.into() });

    head(&format!("Diagnosing disk {}: {} ({})", d.num, d.name(), fmt_bytes(d.size)));
    info("Everything here only reads. Esc stops the read sample.");
    println!();

    // --- identity and media
    add(Sev::Info, "Device", format!("{} {}  fw {}  serial {}", d.vendor, d.product, if d.revision.is_empty() { "-" } else { &d.revision }, if d.serial.is_empty() { "-" } else { &d.serial }), "");
    add(Sev::Info, "Bus / media", format!("{} / {}", bus_name(d.bus), match d.media_type { 11 => "removable", 12 => "fixed", _ => "unknown" }), "");
    if d.size == 0 {
        add(Sev::Fail, "Capacity", "0 bytes / no media".into(), "Reader sees no card, or the controller is dead.");
        add_fix(&mut x, FixId::ResetReader, "no media");
        add_fix(&mut x, FixId::DevMgr, "no media");
        return (f, x);
    }
    add(Sev::Info, "Capacity", format!("{}  ({} bytes, {}-byte sectors)", fmt_bytes(d.size), group(d.size), d.sector), "");
    if d.is_removable() && d.size > LARGE_DISK_WARN {
        add(Sev::Warn, "Capacity plausibility", format!("{} on removable flash", fmt_bytes(d.size)), "Fake cards often claim 1-2 TB.");
        add_fix(&mut x, FixId::Probe, "suspicious capacity");
    }

    // --- write protection and state
    step("Write protection and state");
    add(if d.read_only { Sev::Fail } else { Sev::Ok }, "Disk read-only", d.read_only.to_string(), if d.read_only { "Windows will not write to it." } else { "" });
    add(if d.offline { Sev::Warn } else { Sev::Ok }, "Disk offline", d.offline.to_string(), "");
    let wp = reg_write_protect();
    add(if wp == Some(1) { Sev::Fail } else { Sev::Ok }, "Registry WriteProtect policy", wp.map(|v| v.to_string()).unwrap_or_else(|| "not set".into()), if wp == Some(1) { "Blocks writes to ALL USB storage." } else { "" });
    if d.read_only || wp == Some(1) || d.offline { add_fix(&mut x, FixId::ClearRo, "read-only / offline"); }
    done("done");

    // --- partitions
    step("Partition table");
    let style = d.style_str();
    if d.parts.is_empty() {
        add(Sev::Fail, "Partition table", format!("{} with no partitions", style), "Blank, wiped or unreadable table.");
        add_fix(&mut x, FixId::Recover, "no partitions");
        add_fix(&mut x, FixId::Reformat, "no partitions");
    } else {
        add(Sev::Ok, "Partition table", format!("{}, {} partition(s)", style, d.parts.len()), "");
        let used: u64 = d.parts.iter().map(|p| p.length).sum();
        let mis: Vec<u32> = d.parts.iter().filter(|p| p.offset % (4 * MIB) != 0).map(|p| p.number).collect();
        add(if mis.is_empty() { Sev::Ok } else { Sev::Warn }, "4 MiB alignment",
            if mis.is_empty() { "all aligned".into() } else { format!("partition(s) {:?} misaligned", mis) },
            if mis.is_empty() { "" } else { "Misaligned writes straddle flash erase blocks: slower, more wear." });
        if !mis.is_empty() { add_fix(&mut x, FixId::Reformat, "misaligned partition"); }
        let pct = used as f64 * 100.0 / d.size as f64;
        add(if pct < 90.0 { Sev::Warn } else { Sev::Ok }, "Space in partitions", format!("{} of {} ({:.1}%)", fmt_bytes(used), fmt_bytes(d.size), pct),
            if pct < 90.0 { "Unallocated space: leftover from a fake-card fix, a resize or an OEM layout." } else { "" });
        if pct < 90.0 { add_fix(&mut x, FixId::DiskMgmt, "unallocated space"); add_fix(&mut x, FixId::Reformat, "unallocated space"); }
        if d.is_removable() && d.parts.len() > 1 {
            add(Sev::Info, "Partition count", format!("{} partitions on removable media", d.parts.len()), "Cameras and phones only see the first one.");
            add_fix(&mut x, FixId::Reformat, "several partitions");
        }
        let beyond: Vec<u32> = d.parts.iter().filter(|p| p.offset + p.length > d.size).map(|p| p.number).collect();
        if !beyond.is_empty() {
            add(Sev::Fail, "Partition extents", format!("partition(s) {:?} end past the disk", beyond), "Table written for a different (or fake) size.");
            add_fix(&mut x, FixId::Probe, "partition past end");
            add_fix(&mut x, FixId::Reformat, "partition past end");
        }
    }
    done("done");

    // --- volumes
    step("Volumes and file systems");
    for p in &d.parts {
        let letter = d.letters.iter().find(|(_, pn)| *pn == p.number).map(|(l, _)| *l);
        let Some(l) = letter else {
            add(Sev::Warn, &format!("Partition {}", p.number), format!("{} with no drive letter", fmt_bytes(p.length)), "Not reachable from Explorer.");
            add_fix(&mut x, FixId::AssignLetter, "partition without letter");
            continue;
        };
        match volume_info(l) {
            Some(v) if !v.fs.is_empty() => {
                let used = v.total.saturating_sub(v.free);
                let freep = if v.total > 0 { v.free as f64 * 100.0 / v.total as f64 } else { 0.0 };
                add(Sev::Ok, &format!("Volume {}:", l), format!("{}  '{}'  {} used of {}", v.fs, v.label, fmt_bytes(used), fmt_bytes(v.total)), "");
                if freep < 5.0 {
                    add(Sev::Warn, &format!("Volume {}: free space", l), format!("{:.1}% free", freep), "Nearly full: slow writes, failed copies.");
                    add_fix(&mut x, FixId::Cleanup, "volume nearly full");
                }
                if v.fs.eq_ignore_ascii_case("FAT32") && d.size > 32 * GIB {
                    add(Sev::Info, &format!("Volume {}: file system", l), "FAT32 on a card over 32 GB".into(), "4 GB file size limit; exFAT is the SDXC standard.");
                }
                match volume_dirty(l) {
                    Some(true) => { add(Sev::Fail, &format!("Volume {}: dirty bit", l), "set".into(), "Not cleanly unmounted or errors were detected."); add_fix(&mut x, FixId::ChkdskF, "dirty bit set"); }
                    Some(false) => add(Sev::Ok, &format!("Volume {}: dirty bit", l), "clear".into(), ""),
                    None => add(Sev::Info, &format!("Volume {}: dirty bit", l), "could not query".into(), ""),
                }
                if thorough {
                    let ntfs = v.fs.eq_ignore_ascii_case("NTFS");
                    let mut a = vec![format!("{}:", l)];
                    if ntfs { a.push("/scan".into()); }
                    let r = Command::new("chkdsk.exe").args(&a).output();
                    match r.ok().and_then(|o| o.status.code()) {
                        Some(0) => add(Sev::Ok, &format!("Volume {}: chkdsk (read-only)", l), "no problems".into(), ""),
                        Some(c) => { add(Sev::Fail, &format!("Volume {}: chkdsk (read-only)", l), format!("exit {}: problems found", c), "File system structures are damaged."); add_fix(&mut x, FixId::ChkdskF, "chkdsk found problems"); }
                        None => add(Sev::Info, &format!("Volume {}: chkdsk (read-only)", l), "could not run".into(), ""),
                    }
                }
            }
            _ => {
                add(Sev::Fail, &format!("Volume {}:", l), "RAW (file system unreadable)".into(), "Recover files first, then repair or reformat.");
                add_fix(&mut x, FixId::Recover, "RAW volume");
                add_fix(&mut x, FixId::ChkdskF, "RAW volume");
                add_fix(&mut x, FixId::Reformat, "RAW volume");
            }
        }
    }
    done("done");

    // --- health counters
    step("Health counters (Get-PhysicalDisk)");
    match ps_health(d.num) {
        Some(h) if h.len() >= 6 => {
            let healthy = h[0].eq_ignore_ascii_case("Healthy");
            add(if healthy { Sev::Ok } else { Sev::Warn }, "Health status", format!("{} / {}", h[0], h[1]), "");
            let rd: u64 = h[2].parse().unwrap_or(0);
            let wr: u64 = h[3].parse().unwrap_or(0);
            if h[2].is_empty() && h[3].is_empty() && h[4].is_empty() {
                add(Sev::Info, "Reliability counters", "not exposed".into(), "Normal for SD cards and most USB sticks.");
            } else {
                add(if rd + wr > 0 { Sev::Warn } else { Sev::Ok }, "Uncorrected read / write errors", format!("{} / {}", if h[2].is_empty() { "-" } else { &h[2] }, if h[3].is_empty() { "-" } else { &h[3] }), "");
                if !h[4].is_empty() { add(Sev::Info, "Wear", format!("{}%", h[4]), ""); }
                if !h[5].is_empty() { add(Sev::Info, "Temperature", format!("{} C", h[5]), ""); }
            }
            if !healthy || rd + wr > 0 { add_fix(&mut x, FixId::Image, "health warning"); add_fix(&mut x, FixId::Surface, "health warning"); }
        }
        _ => add(Sev::Info, "Health status", "not reported".into(), "The storage subsystem does not list this disk."),
    }
    done("done");

    // --- event log
    step("Disk errors in the System log (7 days)");
    match recent_disk_events(d.num) {
        Some(c) if !c.is_empty() => {
            let total: usize = c.iter().map(|x| x.1).sum();
            let list = c.iter().map(|(id, n)| format!("{}x{}", id, n)).collect::<Vec<_>>().join(" ");
            let hw = c.iter().any(|(id, _)| matches!(id, 7 | 11 | 51 | 153 | 154));
            add(if hw { Sev::Fail } else { Sev::Warn }, "Disk driver events", format!("{} events (id x count: {})", total, list),
                "7 bad block, 11 controller error, 51 paging error, 153 I/O retried, 154 I/O failed, 157 surprise removal. Disk numbers can be reused by other devices.");
            if hw { add_fix(&mut x, FixId::Image, "bad blocks / I/O errors logged"); add_fix(&mut x, FixId::Surface, "bad blocks / I/O errors logged"); add_fix(&mut x, FixId::ChkdskR, "bad blocks / I/O errors logged"); }
            if c.iter().any(|(id, _)| *id == 157) { add_fix(&mut x, FixId::ResetReader, "surprise removals (loose contact?)"); }
        }
        Some(_) => add(Sev::Ok, "Disk driver events", "none".into(), ""),
        None => add(Sev::Info, "Disk driver events", "could not read the log".into(), ""),
    }
    done("done");

    // --- read sample
    let points = if thorough { 1024 } else { 64 };
    step(&format!("Read sample ({} x 1 MiB across the disk)", points));
    while user_abort() {}
    match sample_read(d.num, d.size, d.sector_size(), points) {
        Ok((bytes, bad_s, mbps)) => {
            done(&format!("{:.1} MB/s", mbps));
            add(if bad_s > 0 { Sev::Fail } else { Sev::Ok }, "Read sample errors", format!("{} unreadable sectors in {}", bad_s, fmt_bytes(bytes + bad_s * d.sector_size())), if bad_s > 0 { "The media has unreadable areas." } else { "" });
            let slow = mbps < 5.0;
            add(if slow { Sev::Warn } else { Sev::Ok }, "Read speed (scattered 1 MiB)", format!("{:.1} MB/s", mbps), if slow { "Worn flash, a USB 1.1 port/hub or a poor reader." } else { "" });
            if bad_s > 0 { add_fix(&mut x, FixId::Image, "read errors"); add_fix(&mut x, FixId::Surface, "read errors"); add_fix(&mut x, FixId::ChkdskR, "read errors"); add_fix(&mut x, FixId::FullTest, "read errors"); }
            if slow { add_fix(&mut x, FixId::Benchmark, "slow reads"); }
        }
        Err(e) => { done("failed"); add(Sev::Fail, "Read sample", e, "Raw read access failed."); add_fix(&mut x, FixId::ResetReader, "raw read failed"); }
    }
    if x.is_empty() {
        add(Sev::Ok, "Verdict", "no problems found".into(), "Run the full write + verify test to check capacity and every sector (erases).");
        add_fix(&mut x, FixId::Surface, "full read check");
        add_fix(&mut x, FixId::FullTest, "full capacity check");
    }
    // pre-tick the non-destructive fixes for the worst findings
    for fx in x.iter_mut() { fx.picked = matches!(fx.risk, Risk::Read) && fx.id != FixId::Benchmark && fx.id != FixId::Surface; }
    (f, x)
}

fn run_fix(d: &DiskInfo, id: FixId) {
    let first_letter = d.letters.first().map(|x| x.0);
    preselect(Some(d.num), first_letter);
    match id {
        FixId::ClearRo => clear_read_only(),
        FixId::ResetReader => wt_reset_reader(),
        FixId::DevMgr => { let _ = tui::open_gui(Gui::DeviceMgr, None); }
        FixId::Recover => builtin_undelete(),
        FixId::Reformat => match assert_safe(d.num) {
            Ok(dd) => if confirm_destructive(&dd, "Wipe + repartition + format") { reformat(Some(dd), 0) },
            Err(e) => bad(&e),
        },
        FixId::DiskMgmt => { let _ = tui::open_gui(Gui::DiskMgmt, None); }
        FixId::ChkdskF => repair_fs(),
        FixId::ChkdskR => { for (l, _) in d.letters.clone() { preselect(Some(d.num), Some(l)); wt_chkdsk_r(); } }
        FixId::Surface => surface_scan(),
        FixId::Image => image_disk(),
        FixId::FullTest => full_test(),
        FixId::Probe => probe(),
        FixId::AssignLetter => wt_letter(),
        FixId::Cleanup => { if let Some(l) = first_letter { let _ = tui::open_gui(Gui::Cleanup, Some(l)); } }
        FixId::Benchmark => wt_benchmark(),
    }
    preselect(None, None);
}

fn report_text(d: &DiskInfo, f: &[Finding], x: &[Fix]) -> String {
    let mut s = format!("DriveDoctor {} diagnosis of disk {}: {} ({})\n\n", env!("CARGO_PKG_VERSION"), d.num, d.name(), fmt_bytes(d.size));
    for r in f { s.push_str(&format!("[{}] {:<32} {}\n", r.sev.tag().0, r.check, r.value)); if !r.note.is_empty() { s.push_str(&format!("       {}\n", r.note)); } }
    s.push_str("\nSuggested fixes:\n");
    for fx in x { s.push_str(&format!("  - {} ({}) - {}\n", fx.title, fx.risk_label(), fx.why)); }
    s
}

impl Fix {
    fn risk_label(&self) -> &'static str { match self.risk { Risk::Read => "read-only", Risk::Change => "changes", Risk::Erase => "ERASES", Risk::Window => "window" } }
}

fn save_report(d: &DiskInfo, text: &str) -> String {
    let mut dir = std::env::current_exe().ok().and_then(|p| p.parent().map(|x| x.join("logs"))).unwrap_or_default();
    if let Some(l) = path_letter(&dir) { if d.letters.iter().any(|x| x.0 == l) {
        dir = std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap_or_else(|_| "C:\\".into())).join("Documents");
    } }
    let _ = std::fs::create_dir_all(&dir);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|x| x.as_secs()).unwrap_or(0);
    let p = dir.join(format!("diagnosis_disk{}_{}.txt", d.num, t));
    match std::fs::write(&p, text) { Ok(()) => format!("Saved {}", p.display()), Err(e) => format!("Could not save: {}", e) }
}

/// Entry point (menu item).
pub fn diagnose() {
    let Some(d) = select_source_disk() else { return };
    let opts: Vec<String> = vec![
        "Quick (~15 s): state, partitions, file systems, event log, 64 MiB read sample".into(),
        "Thorough (minutes): adds read-only chkdsk per volume and a 1 GiB read sample".into(),
    ];
    let thorough = if tui::available() {
        match tui::choose("Diagnosis depth", &opts) { Some(1) => true, Some(0) => false, _ => return }
    } else {
        info(&format!("1  {}", opts[0])); info(&format!("2  {}", opts[1]));
        prompt("Depth [1]").map(|s| s.trim() == "2").unwrap_or(false)
    };
    let (mut findings, mut fixes) = run_checks(&d, thorough);
    loop {
        match report_screen(&d, &findings, &mut fixes) {
            Choice::Run => {
                let chosen: Vec<FixId> = fixes.iter().filter(|f| f.picked).map(|f| f.id).collect();
                if chosen.is_empty() { continue; }
                for id in chosen {
                    let (title, risk, _) = fix_info(id);
                    println!();
                    head(&format!("Fix: {}", title));
                    if matches!(risk, Risk::Erase) { bad("This fix ERASES the disk. You will be asked to type ERASE <n>."); }
                    if matches!(risk, Risk::Change | Risk::Erase) {
                        let gui = match id { FixId::ChkdskF | FixId::ChkdskR => Some(Gui::Properties), FixId::ResetReader => Some(Gui::DeviceMgr), _ => Some(Gui::DiskMgmt) };
                        let g = gui.unwrap();
                        let a = prompt(&format!("Run it on disk {}? Y = run here, W = open {} instead, N = skip [N]", d.num, g.name())).unwrap_or_default();
                        match a.trim().to_ascii_uppercase().as_str() {
                            "Y" => {}
                            "W" => { if let Err(e) = tui::open_gui(g, d.letters.first().map(|x| x.0)) { bad(&e); } continue; }
                            _ => { info("Skipped."); continue; }
                        }
                    }
                    run_fix(&d, id);
                }
                tui::any_key("Fixes finished. Press any key to re-run the diagnosis");
                let nd = get_disk(d.num).unwrap_or(d.clone());
                let r = run_checks(&nd, thorough);
                findings = r.0;
                fixes = r.1;
            }
            Choice::Rerun => { let r = run_checks(&d, thorough); findings = r.0; fixes = r.1; }
            Choice::Back => return,
        }
    }
}

enum Choice { Run, Rerun, Back }

fn report_screen(d: &DiskInfo, f: &[Finding], x: &mut [Fix]) -> Choice {
    if !tui::available() { return report_plain(d, f, x); }
    let allowed = assert_safe(d.num).is_ok();
    tui::enter();
    let mut sel = 0usize; // index into fixes
    let mut scroll = 0usize;
    let mut msg = String::new();
    let r = loop {
        let (w, h, _) = tui::term_size();
        let mut fr = tui::Frame::new();
        tui::title_bar(&mut fr, w, &format!("Diagnosis  >  disk {}: {}", d.num, d.name()));
        let worst = f.iter().map(|r| r.sev).fold(Sev::Ok, |a, b| if b > a { b } else { a });
        let (wt, wc) = worst.tag();
        let counts = |s: Sev| f.iter().filter(|r| r.sev == s).count();
        // results box
        let fix_h = (x.len() + 4).min(h / 2);
        let res_h = h.saturating_sub(fix_h + 2);
        tui::boxed(&mut fr, 1, 0, w, res_h, &format!("Raw results  [{}]  {} fail  {} warn  {} ok", wt.trim(), counts(Sev::Fail), counts(Sev::Warn), counts(Sev::Ok)), wc);
        let iw = w - 4;
        let mut lines: Vec<String> = Vec::new();
        for r in f {
            let (t, c) = r.sev.tag();
            let head = tui::fit(&format!("{:<30} {}", r.check, r.value), iw - 7);
            lines.push(format!("\x1b[{}m[{}]\x1b[0m {}", c, t, head));
            if !r.note.is_empty() { lines.push(format!("\x1b[90m{}\x1b[0m", tui::fit(&format!("       {}", r.note), iw))); }
        }
        let vis = res_h.saturating_sub(2);
        scroll = scroll.min(lines.len().saturating_sub(vis));
        for (i, l) in lines.iter().skip(scroll).take(vis).enumerate() { fr.at(2 + i, 2, l); }
        // fixes box
        let ft = 1 + res_h;
        tui::boxed(&mut fr, ft, 0, w, fix_h, "Fixes  (Space tick, Enter run ticked, R re-diagnose, S save report)", "36");
        let mut hits = Vec::new();
        for (i, fx) in x.iter().enumerate().take(fix_h.saturating_sub(2)) {
            let (b, c) = match fx.risk { Risk::Read => ("read-only", "32"), Risk::Change => ("changes", "33"), Risk::Erase => ("ERASES", "1;31"), Risk::Window => ("window", "36") };
            let blocked = fx.removable_only && !allowed;
            let mark = if blocked { "[-]" } else if fx.picked { "[x]" } else { "[ ]" };
            let text = tui::fit(&format!("{} {}  - {}", mark, fx.title, fx.why), iw.saturating_sub(11));
            let row = ft + 1 + i;
            let line = if i == sel { format!("\x1b[30;46m{}\x1b[0m \x1b[{}m{:>9}\x1b[0m", text, c, b) }
                else if blocked { format!("\x1b[90m{}\x1b[0m \x1b[90m{:>9}\x1b[0m", text, b) }
                else { format!("{} \x1b[{}m{:>9}\x1b[0m", text, c, b) };
            fr.at(row, 2, &line);
            hits.push((row, i));
        }
        let hint = if !msg.is_empty() { msg.clone() } else if !allowed { "Fixes marked [-] only work on USB/SD/MMC disks.   PgUp/PgDn scroll results   Esc back".into() }
            else { "Up/Down select   Space tick   Enter run ticked fixes   PgUp/PgDn scroll results   Esc back".into() };
        tui::status_bar(&mut fr, w, h, &hint);
        fr.flush();
        msg.clear();
        match tui::read_key() {
            Key::Up => sel = if sel == 0 { x.len().saturating_sub(1) } else { sel - 1 },
            Key::Down | Key::Tab => if !x.is_empty() { sel = (sel + 1) % x.len() },
            Key::PgUp => scroll = scroll.saturating_sub(vis.max(1)),
            Key::PgDn => scroll += vis.max(1),
            Key::Char(' ') => if let Some(fx) = x.get_mut(sel) { if !(fx.removable_only && !allowed) { fx.picked = !fx.picked; } },
            Key::Char(c) if c.eq_ignore_ascii_case(&'r') => break Choice::Rerun,
            Key::Char(c) if c.eq_ignore_ascii_case(&'s') => msg = save_report(d, &report_text(d, f, x)),
            Key::Enter => {
                if x.iter().any(|fx| fx.picked) { break Choice::Run; }
                msg = "Tick at least one fix with Space.".into();
            }
            Key::Click(_, y, dbl) => if let Some(&(_, i)) = hits.iter().find(|(r, _)| *r == y) {
                if i == sel || dbl { let fx = &mut x[i]; if !(fx.removable_only && !allowed) { fx.picked = !fx.picked; } }
                sel = i;
            },
            Key::Esc | Key::Char('q') | Key::Char('Q') => break Choice::Back,
            _ => {}
        }
    };
    tui::leave();
    // never run fixes that need a removable disk on a disk that is not one
    if !allowed { for fx in x.iter_mut() { if fx.removable_only { fx.picked = false; } } }
    r
}

fn report_plain(d: &DiskInfo, f: &[Finding], x: &mut [Fix]) -> Choice {
    println!();
    print!("{}", report_text(d, f, x));
    println!();
    for (i, fx) in x.iter().enumerate() { info(&format!("{:>2}  {} ({})", i + 1, fx.title, fx.risk_label())); }
    let Some(a) = prompt("Fix numbers to run (e.g. 1,3), R = re-diagnose, blank = back") else { return Choice::Back };
    if a.eq_ignore_ascii_case("r") { return Choice::Rerun; }
    if a.trim().is_empty() { return Choice::Back; }
    for fx in x.iter_mut() { fx.picked = false; }
    for p in a.split(',') { if let Ok(n) = p.trim().parse::<usize>() { if n >= 1 && n <= x.len() { x[n - 1].picked = true; } } }
    let allowed = assert_safe(d.num).is_ok();
    if !allowed { for fx in x.iter_mut() { if fx.removable_only { fx.picked = false; } } }
    Choice::Run
}

//! Full-screen terminal UI: sectioned menus with arrow keys and mouse clicks, a details pane that
//! shows what each action runs, a disk picker, and a confirmation dialog that offers the matching
//! Windows window (Disk Management, Optimize Drives, Format, drive Properties, ...) before any
//! action that changes or erases data. Plain VT escape sequences + ReadConsoleInputW, no crates.

use super::*;

// ===================================================================== console plumbing
const ENABLE_MOUSE_INPUT: u32 = 0x10;
const ENABLE_QUICK_EDIT_MODE: u32 = 0x40;
const ENABLE_EXTENDED_FLAGS: u32 = 0x80;
const MOUSE_EVENT: u16 = 2;
const WINDOW_BUFFER_SIZE_EVENT: u16 = 4;

static mut ACTIVE: bool = false;
static mut SAVED_IN_MODE: u32 = 0;

/// True while the TUI is in charge (pickers draw full-screen instead of printing a table).
pub fn active() -> bool { unsafe { ACTIVE } }

pub fn available() -> bool { unsafe { COLOR } }

fn out(s: &str) {
    let mut o = io::stdout().lock();
    let _ = o.write_all(s.as_bytes());
    let _ = o.flush();
}

pub fn enter() {
    unsafe {
        let h = GetStdHandle(STD_INPUT_HANDLE);
        let mut m = 0u32;
        if GetConsoleMode(h, &mut m) != 0 {
            SAVED_IN_MODE = m;
            SetConsoleMode(h, (m | ENABLE_MOUSE_INPUT | ENABLE_EXTENDED_FLAGS | 0x08) & !ENABLE_QUICK_EDIT_MODE);
        }
        ACTIVE = true;
    }
    out("\x1b[?1049h\x1b[?25l\x1b[2J");
}

pub fn leave() {
    out("\x1b[0m\x1b[2J\x1b[H\x1b[?25h\x1b[?1049l");
    unsafe {
        let h = GetStdHandle(STD_INPUT_HANDLE);
        if SAVED_IN_MODE != 0 { SetConsoleMode(h, SAVED_IN_MODE); }
        FlushConsoleInputBuffer(h);
        ACTIVE = false;
    }
}

/// Window size (columns, rows) and the buffer row the window starts at.
pub fn term_size() -> (usize, usize, i16) {
    let mut b = [0u8; 22];
    unsafe {
        let h = GetStdHandle(STD_OUTPUT_HANDLE);
        if GetConsoleScreenBufferInfo(h, b.as_mut_ptr() as *mut c_void) != 0 {
            let l = i16::from_le_bytes([b[10], b[11]]);
            let t = i16::from_le_bytes([b[12], b[13]]);
            let r = i16::from_le_bytes([b[14], b[15]]);
            let bo = i16::from_le_bytes([b[16], b[17]]);
            return (((r - l + 1).max(60)) as usize, ((bo - t + 1).max(20)) as usize, t);
        }
    }
    (100, 30, 0)
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Key { Up, Down, Left, Right, Enter, Esc, Tab, Home, End, PgUp, PgDn, Char(char), Click(usize, usize, bool), Resize }

pub fn read_key() -> Key {
    let (_, _, top) = term_size();
    unsafe {
        let h = GetStdHandle(STD_INPUT_HANDLE);
        loop {
            let mut rec = InputRecord::default();
            let mut n = 0u32;
            if ReadConsoleInputW(h, &mut rec, 1, &mut n) == 0 || n == 0 { return Key::Esc; }
            match rec.event_type {
                KEY_EVENT if rec.key_down != 0 => {
                    return match rec.vk {
                        0x26 => Key::Up, 0x28 => Key::Down, 0x25 => Key::Left, 0x27 => Key::Right,
                        0x0D => Key::Enter, 0x1B => Key::Esc, 0x09 => Key::Tab,
                        0x24 => Key::Home, 0x23 => Key::End, 0x21 => Key::PgUp, 0x22 => Key::PgDn,
                        _ => match char::from_u32(rec.ch as u32) { Some(c) if c != '\0' => Key::Char(c), _ => continue },
                    };
                }
                MOUSE_EVENT => {
                    // MOUSE_EVENT_RECORD overlays the key record: position, buttons, ctrl state, flags
                    let x = (rec.key_down as u32 & 0xFFFF) as i16;
                    let y = ((rec.key_down as u32) >> 16) as i16;
                    let buttons = rec.repeat as u32 | (rec.vk as u32) << 16;
                    let flags = rec.ctrl;
                    if buttons & 1 != 0 && (flags == 0 || flags == 2) {
                        return Key::Click(x.max(0) as usize, (y - top).max(0) as usize, flags == 2);
                    }
                    if flags == 4 { // wheel
                        return if (buttons as i32) < 0 { Key::Down } else { Key::Up };
                    }
                }
                WINDOW_BUFFER_SIZE_EVENT => return Key::Resize,
                _ => {}
            }
        }
    }
}

/// Waits for any key (used after an action finished in the normal screen).
pub fn any_key(msg: &str) {
    print!("\n  {} ", paint("90", msg));
    let _ = io::stdout().flush();
    unsafe { FlushConsoleInputBuffer(GetStdHandle(STD_INPUT_HANDLE)); }
    loop {
        let k = read_key();
        if !matches!(k, Key::Resize | Key::Click(..)) { break; }
    }
    println!();
}

// ===================================================================== drawing helpers
pub struct Frame { s: String }

impl Frame {
    pub fn new() -> Frame { Frame { s: String::from("\x1b[0m\x1b[H\x1b[2J") } }
    pub fn at(&mut self, row: usize, col: usize, text: &str) {
        self.s.push_str(&format!("\x1b[{};{}H{}", row + 1, col + 1, text));
    }
    pub fn flush(&self) { out(&self.s); }
}

fn width(s: &str) -> usize { s.chars().count() }

pub fn fit(s: &str, w: usize) -> String {
    let n = width(s);
    if n <= w { format!("{}{}", s, " ".repeat(w - n)) } else if w == 0 { String::new() } else {
        let mut t: String = s.chars().take(w.saturating_sub(1)).collect();
        t.push('~');
        t
    }
}

fn wrap(text: &str, w: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for para in text.split('\n') {
        let mut cur = String::new();
        for word in para.split(' ') {
            if !cur.is_empty() && width(&cur) + 1 + width(word) > w {
                lines.push(std::mem::take(&mut cur));
            }
            if !cur.is_empty() { cur.push(' '); }
            cur.push_str(word);
        }
        lines.push(cur);
    }
    lines
}

pub fn boxed(f: &mut Frame, top: usize, left: usize, w: usize, h: usize, title: &str, color: &str) {
    let inner = w.saturating_sub(2);
    let t = if title.is_empty() { "─".repeat(inner) } else {
        let tt = format!(" {} ", title);
        format!("{}{}", tt, "─".repeat(inner.saturating_sub(width(&tt))))
    };
    f.at(top, left, &format!("\x1b[{}m┌{}┐\x1b[0m", color, fit(&t, inner)));
    for r in 1..h.saturating_sub(1) {
        f.at(top + r, left, &format!("\x1b[{}m│\x1b[0m{}\x1b[{}m│\x1b[0m", color, " ".repeat(inner), color));
    }
    f.at(top + h - 1, left, &format!("\x1b[{}m└{}┘\x1b[0m", color, "─".repeat(inner)));
}

pub fn title_bar(f: &mut Frame, w: usize, crumb: &str) {
    let left = format!(" DriveDoctor {}  >  {}", env!("CARGO_PKG_VERSION"), crumb);
    let right = format!("{} ", if is_elevated() { "administrator" } else { "not elevated" });
    let lw = w.saturating_sub(width(&right));
    f.at(0, 0, &format!("\x1b[30;46m{}{}\x1b[0m", fit(&left, lw), right));
}

pub fn status_bar(f: &mut Frame, w: usize, h: usize, text: &str) {
    f.at(h - 1, 0, &format!("\x1b[30;47m{}\x1b[0m", fit(&format!(" {}", text), w)));
}

// ===================================================================== Windows windows
#[derive(Clone, Copy, PartialEq)]
pub enum Gui { DiskMgmt, Optimize, Format, Properties, DeviceMgr, BitLocker, DisksSettings, EventLog, Cleanup, QPhotoRec }

impl Gui {
    pub fn name(&self) -> &'static str {
        match self {
            Gui::DiskMgmt => "Disk Management",
            Gui::Optimize => "Optimize Drives",
            Gui::Format => "Format dialog",
            Gui::Properties => "Drive Properties > Tools",
            Gui::DeviceMgr => "Device Manager",
            Gui::BitLocker => "BitLocker Drive Encryption",
            Gui::DisksSettings => "Settings > Disks & volumes",
            Gui::EventLog => "Event Viewer (System log)",
            Gui::Cleanup => "Disk Cleanup",
            Gui::QPhotoRec => "QPhotoRec",
        }
    }
    fn exe(&self) -> &'static str {
        match self {
            Gui::DiskMgmt => "diskmgmt.msc", Gui::Optimize => "dfrgui.exe", Gui::Format => "SHFormatDrive",
            Gui::Properties => "SHObjectProperties", Gui::DeviceMgr => "devmgmt.msc",
            Gui::BitLocker => "control /name Microsoft.BitLockerDriveEncryption", Gui::DisksSettings => "ms-settings:disksandvolumes",
            Gui::EventLog => "eventvwr.msc /c:System", Gui::Cleanup => "cleanmgr.exe /d X", Gui::QPhotoRec => "qphotorec_win.exe",
        }
    }
}

fn start(cmd: &str, args: &[&str]) -> bool {
    Command::new(cmd).args(args).spawn().is_ok()
}

/// Opens the Windows window. Format/Properties/Cleanup need a drive letter: `letter` or ask.
pub fn open_gui(g: Gui, letter: Option<char>) -> Result<(), String> {
    let pick = |letter: Option<char>| -> Result<char, String> {
        if let Some(l) = letter { return Ok(l); }
        let lm = letter_map();
        let letters: Vec<char> = lm.iter().map(|x| x.0).collect();
        if letters.is_empty() { return Err("No lettered volumes.".into()); }
        if !available() {
            let a = prompt(&format!("Which drive ({})", letters.iter().map(|l| format!("{}:", l)).collect::<Vec<_>>().join(" "))).unwrap_or_default();
            return a.trim().chars().next().map(|c| c.to_ascii_uppercase()).filter(|c| letters.contains(c)).ok_or_else(|| "Cancelled.".to_string());
        }
        let labels: Vec<String> = lm.iter().map(|(l, dn, _)| {
            let v = volume_info(*l);
            format!("{}:  disk {}  {}  {}", l, dn, v.as_ref().map(|v| v.fs.as_str()).unwrap_or("?"), v.as_ref().map(|v| v.label.as_str()).unwrap_or(""))
        }).collect();
        match choose("Which drive?", &labels) { Some(i) => Ok(letters[i]), None => Err("Cancelled.".into()) }
    };
    let ok = match g {
        Gui::DiskMgmt => start("mmc.exe", &["diskmgmt.msc"]),
        Gui::DeviceMgr => start("mmc.exe", &["devmgmt.msc"]),
        Gui::Optimize => start("dfrgui.exe", &[]),
        Gui::EventLog => start("eventvwr.exe", &["/c:System"]),
        Gui::BitLocker => start("control.exe", &["/name", "Microsoft.BitLockerDriveEncryption"]),
        Gui::DisksSettings => start("cmd.exe", &["/c", "start", "", "ms-settings:disksandvolumes"]),
        Gui::Cleanup => { let l = pick(letter)?; start("cleanmgr.exe", &["/d", &l.to_string()]) }
        Gui::Properties => {
            let l = pick(letter)?;
            let path = wide(&format!("{}:\\", l));
            let page = wide("Tools");
            unsafe { SHObjectProperties(GetConsoleWindow(), 2, path.as_ptr(), page.as_ptr()) != 0 }
        }
        Gui::Format => {
            let l = pick(letter)?;
            // modal: returns when the dialog closes
            let drive = (l as u8 - b'A') as u32;
            unsafe { SHFormatDrive(GetConsoleWindow(), drive, 0xFFFF, 0); }
            true
        }
        Gui::QPhotoRec => match find_tool("qphotorec_win.exe") {
            Some(p) => Command::new(p).spawn().is_ok(),
            None => return Err("qphotorec_win.exe not found: extract TestDisk/PhotoRec next to drivedoctor.exe.".into()),
        },
    };
    if ok { Ok(()) } else { Err(format!("Could not open {}.", g.name())) }
}

// ===================================================================== menus
#[derive(Clone, Copy, PartialEq)]
pub enum Risk { Read, Change, Erase, Window }

impl Risk {
    fn badge(&self) -> (&'static str, &'static str) {
        match self {
            Risk::Read => ("read-only", "32"),
            Risk::Change => ("changes", "33"),
            Risk::Erase => ("ERASES", "1;31"),
            Risk::Window => ("window", "36"),
        }
    }
}

pub enum Act { Run(fn()), Sub(&'static str, fn() -> Vec<Section>), Gui(Gui), Quit }

pub struct Item {
    pub key: &'static str,
    pub title: &'static str,
    pub risk: Risk,
    pub cmd: &'static str,
    pub desc: &'static str,
    pub gui: Option<Gui>,
    pub act: Act,
}

pub struct Section { pub title: &'static str, pub items: Vec<Item> }

pub fn item(key: &'static str, title: &'static str, risk: Risk, cmd: &'static str, desc: &'static str, gui: Option<Gui>, act: Act) -> Item {
    Item { key, title, risk, cmd, desc, gui, act }
}

/// Runs a sectioned menu until Esc / Back / Quit. Returns true when the user chose Quit.
pub fn run_menu(crumb: &str, sections: &[Section]) -> bool {
    let root = crumb == "Main menu";
    let items: Vec<&Item> = sections.iter().flat_map(|s| s.items.iter()).collect();
    if items.is_empty() { return false; }
    let mut sel = 0usize;
    let mut msg = String::new();
    loop {
        let (w, h, _) = term_size();
        let rows = draw_menu(crumb, sections, sel, w, h, &msg);
        msg.clear();
        let k = read_key();
        let mut fire = false;
        match k {
            Key::Up => sel = if sel == 0 { items.len() - 1 } else { sel - 1 },
            Key::Down | Key::Tab => sel = (sel + 1) % items.len(),
            Key::Home | Key::PgUp => sel = 0,
            Key::End | Key::PgDn => sel = items.len() - 1,
            Key::Enter | Key::Right => fire = true,
            Key::Esc | Key::Left => { if root { msg = "Press Q to quit.".into(); } else { return false; } }
            Key::Click(_, y, dbl) => {
                if let Some(&(_, i)) = rows.iter().find(|(r, _)| *r == y) {
                    if i == sel || dbl { fire = true; }
                    sel = i;
                }
            }
            Key::Char(c) => {
                let c = c.to_ascii_uppercase();
                if c == 'W' {
                    if let Some(g) = items[sel].gui { if let Err(e) = open_gui(g, None) { msg = e; } else { msg = format!("Opened {}.", g.name()); } }
                    else { msg = "No Windows window for this item.".into(); }
                    continue;
                }
                if let Some(i) = items.iter().position(|it| it.key.eq_ignore_ascii_case(&c.to_string())) { sel = i; fire = true; }
                else if c == 'Q' { return true; }
            }
            Key::Resize => {}
        }
        if fire {
            let it = items[sel];
            match &it.act {
                Act::Quit => return true,
                Act::Sub(name, f) => {
                    let subs = f();
                    if run_menu(&format!("{}  >  {}", crumb, name), &subs) { return true; }
                }
                Act::Gui(g) => { match open_gui(*g, None) { Ok(()) => msg = format!("Opened {}.", g.name()), Err(e) => msg = e } }
                Act::Run(f) => {
                    if matches!(it.risk, Risk::Change | Risk::Erase) {
                        match gate(it) {
                            Gate::Continue => {}
                            Gate::Window(g) => { if let Err(e) = open_gui(g, None) { msg = e; } else { msg = format!("Opened {}.", g.name()); } continue; }
                            Gate::Cancel => continue,
                        }
                    }
                    leave();
                    out("\x1b[2J\x1b[3J\x1b[H");
                    println!();
                    head(&format!("{}   {}", it.title, paint("90", it.cmd)));
                    println!();
                    f();
                    any_key("Press any key to return to the menu");
                    enter();
                }
            }
        }
    }
}

/// Draws the menu; returns (screen row, item index) for mouse hit-testing.
fn draw_menu(crumb: &str, sections: &[Section], sel: usize, w: usize, h: usize, msg: &str) -> Vec<(usize, usize)> {
    let mut f = Frame::new();
    title_bar(&mut f, w, crumb);
    let lw = (w * 46 / 100).clamp(38, 58);
    let list_h = h.saturating_sub(3);
    // build lines: (text, item index or None)
    let mut lines: Vec<(Option<usize>, String)> = Vec::new();
    let mut idx = 0;
    for s in sections {
        if !lines.is_empty() { lines.push((None, String::new())); }
        lines.push((None, format!("\x1b[1;37m{}\x1b[0m", s.title.to_uppercase())));
        for _ in &s.items {
            lines.push((Some(idx), String::new()));
            idx += 1;
        }
    }
    let flat: Vec<&Item> = sections.iter().flat_map(|s| s.items.iter()).collect();
    // scroll so the selection is visible
    let sel_line = lines.iter().position(|l| l.0 == Some(sel)).unwrap_or(0);
    let first = if sel_line + 2 > list_h { sel_line + 2 - list_h } else { 0 };
    let mut hits = Vec::new();
    boxed(&mut f, 1, 0, lw, list_h + 1, "", "90");
    for (r, (ii, text)) in lines.iter().enumerate().skip(first).take(list_h.saturating_sub(1)) {
        let row = 2 + r - first;
        match ii {
            None => f.at(row, 2, &fit(text, lw - 4)),
            Some(i) => {
                let it = flat[*i];
                let (b, c) = it.risk.badge();
                let key = format!("{:>2}", it.key);
                let arrow = if it.gui.is_some() || matches!(it.act, Act::Gui(_)) { "*" } else if matches!(it.act, Act::Sub(..)) { ">" } else { " " };
                let tw = lw.saturating_sub(4 + 3 + 12);
                let title = fit(it.title, tw);
                let line = if *i == sel {
                    format!("\x1b[30;46m {} {}{} \x1b[0m\x1b[{}m{:>9}\x1b[0m ", key, title, arrow, c, b)
                } else {
                    format!(" \x1b[36m{}\x1b[0m {}{} \x1b[{}m{:>9}\x1b[0m ", key, title, arrow, c, b)
                };
                f.at(row, 1, &line);
                hits.push((row, *i));
            }
        }
    }
    // details pane
    let it = flat[sel];
    let dx = lw + 1;
    let dw = w.saturating_sub(dx);
    let (b, c) = it.risk.badge();
    boxed(&mut f, 1, dx, dw, list_h + 1, it.title, c);
    let iw = dw.saturating_sub(4);
    let mut r = 3;
    let risk_line = match it.risk {
        Risk::Read => "Only reads. Safe on any disk.",
        Risk::Change => "Changes the disk or volume. Files are kept.",
        Risk::Erase => "Erases data on the selected disk. Needs ERASE <n>.",
        Risk::Window => "Opens a Windows window.",
    };
    f.at(r, dx + 2, &format!("\x1b[{}m{}\x1b[0m", c, fit(&format!("* {}", risk_line), iw)));
    let _ = b;
    r += 2;
    for l in wrap(it.desc, iw) {
        if r >= list_h { break; }
        f.at(r, dx + 2, &fit(&l, iw));
        r += 1;
    }
    r += 1;
    if !it.cmd.is_empty() && r + 1 < list_h {
        f.at(r, dx + 2, "\x1b[90mRuns\x1b[0m");
        r += 1;
        for l in wrap(it.cmd, iw.saturating_sub(2)) {
            if r >= list_h { break; }
            f.at(r, dx + 2, &format!("\x1b[93m{}\x1b[0m", fit(&l, iw)));
            r += 1;
        }
        r += 1;
    }
    let gui = it.gui.or(match it.act { Act::Gui(g) => Some(g), _ => None });
    if let Some(g) = gui {
        if r + 1 < list_h {
            f.at(r, dx + 2, "\x1b[90mWindows window\x1b[0m");
            f.at(r + 1, dx + 2, &format!("\x1b[36m{}\x1b[0m", fit(&format!("* {}  (press W)", g.name()), iw)));
            if r + 2 < list_h { f.at(r + 2, dx + 2, &format!("\x1b[90m{}\x1b[0m", fit(&format!("  {}", g.exe()), iw))); }
        }
    }
    let hint = if !msg.is_empty() { msg.to_string() } else {
        "Up/Down select   Enter/click run   W Windows window   key = shortcut   Esc back   Q quit".to_string()
    };
    status_bar(&mut f, w, h, &hint);
    f.flush();
    hits
}

enum Gate { Continue, Window(Gui), Cancel }

/// Confirmation for anything that changes or erases data; the Windows window is the default.
fn gate(it: &Item) -> Gate {
    let g = it.gui;
    let mut opts: Vec<(String, Gate)> = Vec::new();
    if let Some(g) = g { opts.push((format!("Open {}", g.name()), Gate::Window(g))); }
    opts.push(("Continue in DriveDoctor".into(), Gate::Continue));
    opts.push(("Cancel".into(), Gate::Cancel));
    let mut sel = 0usize;
    loop {
        let (w, h, _) = term_size();
        let labels: Vec<String> = opts.iter().map(|o| format!(" {} ", o.0)).collect();
        let row_w = labels.iter().map(|l| width(l)).sum::<usize>() + 2 * (labels.len() - 1);
        // wide enough for the buttons on one row when the console allows it, else stack them
        let bw = (row_w + 8).max(64).min(w.saturating_sub(4));
        let stacked = row_w + 6 > bw;
        let text = if it.risk == Risk::Erase {
            "This ERASES data. DriveDoctor only accepts USB/SD/MMC disks for it and asks you to type ERASE <disk number> before anything is written."
        } else {
            "This changes the disk or a volume on it. Files are normally kept, but make sure you picked the right drive."
        };
        let mut lines = wrap(text, bw - 6);
        if let Some(g) = g {
            lines.push(String::new());
            lines.extend(wrap(&format!("Windows has its own window for this: {}. Use it if you would rather do this step in Windows itself.", g.name()), bw - 6));
        }
        let btn_rows = if stacked { labels.len() } else { 1 };
        // border, blank, text, blank, buttons, blank, border
        let bh = lines.len() + btn_rows + 5;
        let top = (h.saturating_sub(bh)) / 2;
        let left = (w.saturating_sub(bw)) / 2;
        let col = if it.risk == Risk::Erase { "1;31" } else { "33" };
        let mut f = Frame { s: String::new() };
        boxed(&mut f, top, left, bw, bh, it.title, col);
        for (i, l) in lines.iter().enumerate() { f.at(top + 2 + i, left + 3, &fit(l, bw - 6)); }
        let by0 = top + 3 + lines.len();
        let mut hits: Vec<(usize, usize, usize, usize)> = Vec::new(); // (row, x0, x1, index)
        let mut x = if stacked { left + 3 } else { left + (bw - row_w) / 2 };
        for (i, t) in labels.iter().enumerate() {
            let t = fit(t, bw - 6);
            let row = if stacked { by0 + i } else { by0 };
            let s = if i == sel { format!("\x1b[30;46m{}\x1b[0m", t) } else { format!("\x1b[97;100m{}\x1b[0m", t) };
            f.at(row, x, &s);
            hits.push((row, x, x + width(&t), i));
            if !stacked { x += width(&t) + 2; }
        }
        f.flush();
        match read_key() {
            Key::Left | Key::Up => sel = if sel == 0 { opts.len() - 1 } else { sel - 1 },
            Key::Right | Key::Down | Key::Tab => sel = (sel + 1) % opts.len(),
            Key::Enter => return std::mem::replace(&mut opts[sel].1, Gate::Cancel),
            Key::Esc => return Gate::Cancel,
            Key::Click(cx, cy, _) => {
                if let Some(&(_, _, _, i)) = hits.iter().find(|(r, a, b, _)| cy == *r && cx >= *a && cx < *b) {
                    return std::mem::replace(&mut opts[i].1, Gate::Cancel);
                }
            }
            _ => {}
        }
    }
}

// ===================================================================== pickers
/// Simple full-screen list chooser (used for drive letters). Works from inside or outside the TUI.
pub fn choose(title: &str, labels: &[String]) -> Option<usize> {
    if labels.is_empty() { return None; }
    let was = active();
    if !was { enter(); }
    let mut sel = 0;
    let r = loop {
        let (w, h, _) = term_size();
        let bw = (labels.iter().map(|l| width(l)).max().unwrap_or(20) + 8).clamp(40, w - 4);
        let bh = (labels.len() + 4).min(h - 2);
        let top = (h - bh) / 2;
        let left = (w - bw) / 2;
        let mut f = Frame { s: if was { String::new() } else { "\x1b[2J".into() } };
        boxed(&mut f, top, left, bw, bh, title, "36");
        let vis = bh - 4;
        let first = if sel >= vis { sel + 1 - vis } else { 0 };
        let mut hits = Vec::new();
        for (i, l) in labels.iter().enumerate().skip(first).take(vis) {
            let row = top + 2 + i - first;
            let t = fit(l, bw - 6);
            f.at(row, left + 3, &if i == sel { format!("\x1b[30;46m{}\x1b[0m", t) } else { t });
            hits.push((row, i));
        }
        f.flush();
        match read_key() {
            Key::Up => sel = if sel == 0 { labels.len() - 1 } else { sel - 1 },
            Key::Down | Key::Tab => sel = (sel + 1) % labels.len(),
            Key::Enter => break Some(sel),
            Key::Esc => break None,
            Key::Click(_, y, dbl) => if let Some(&(_, i)) = hits.iter().find(|(r, _)| *r == y) { if i == sel || dbl { break Some(i); } sel = i; },
            _ => {}
        }
    };
    if !was { leave(); }
    r
}

/// Full-screen disk picker with a details pane. `ok` tells whether a disk may be chosen.
pub fn pick_disk(title: &str, disks: &[DiskInfo], ok: &dyn Fn(&DiskInfo) -> Result<(), String>) -> Option<usize> {
    if disks.is_empty() { return None; }
    let was = active();
    if !was { enter(); }
    let sys = system_letter();
    let vols: Vec<Vec<(char, Option<VolInfo>)>> = disks.iter().map(|d| d.letters.iter().map(|(l, _)| (*l, volume_info(*l))).collect()).collect();
    let mut sel = 0;
    let mut msg = String::new();
    let r = loop {
        let (w, h, _) = term_size();
        let mut f = Frame::new();
        title_bar(&mut f, w, title);
        let lw = w;
        let th = disks.len() + 4;
        boxed(&mut f, 1, 0, lw, th, "Disks", "90");
        f.at(2, 2, &format!("\x1b[90m{}\x1b[0m", fit(&format!("{:>4}  {:<28} {:<5} {:>10}  {:<5} {:<10} {}", "Disk", "Name", "Bus", "Size", "Style", "Letters", ""), lw - 4)));
        let mut hits = Vec::new();
        for (i, d) in disks.iter().enumerate() {
            let size = if d.size > 0 { fmt_bytes(d.size) } else { "no media".into() };
            let mut flags = Vec::new();
            if d.letters.iter().any(|(l, _)| *l == sys) { flags.push("Windows"); }
            if d.read_only { flags.push("read-only"); }
            if d.offline { flags.push("offline"); }
            if !d.is_removable() { flags.push("fixed"); }
            let line = format!("{:>4}  {:<28} {:<5} {:>10}  {:<5} {:<10} {}", d.num, fit(&d.name(), 28), bus_name(d.bus), size, d.style_str(), d.letters_str(), flags.join(", "));
            let allowed = ok(d).is_ok();
            let t = fit(&line, lw - 4);
            let s = if i == sel { format!("\x1b[30;46m{}\x1b[0m", t) } else if allowed { t } else { format!("\x1b[90m{}\x1b[0m", t) };
            f.at(3 + i, 2, &s);
            hits.push((3 + i, i));
        }
        // details
        let d = &disks[sel];
        let dt = 1 + th;
        let dh = h.saturating_sub(dt + 1);
        boxed(&mut f, dt, 0, lw, dh.max(4), &format!("Disk {}: {}", d.num, d.name()), "36");
        let mut r = dt + 1;
        let lines = vec![
            format!("Serial {}   Firmware {}   Sector {} bytes   {} partition(s)", if d.serial.is_empty() { "-" } else { &d.serial }, if d.revision.is_empty() { "-" } else { &d.revision }, d.sector, d.parts.len()),
        ];
        for l in lines { f.at(r, 2, &fit(&l, lw - 4)); r += 1; }
        for (l, v) in &vols[sel] {
            if r + 1 >= dt + dh { break; }
            let s = match v {
                Some(v) => format!("{}:  {:<6} {:<20} {} used of {}", l, v.fs, fit(&format!("'{}'", v.label), 20), fmt_bytes(v.total.saturating_sub(v.free)), fmt_bytes(v.total)),
                None => format!("{}:  (unreadable / RAW)", l),
            };
            f.at(r, 2, &fit(&s, lw - 4));
            r += 1;
        }
        if vols[sel].is_empty() && r + 1 < dt + dh { f.at(r, 2, &format!("\x1b[90m{}\x1b[0m", fit("No mounted volumes (blank, RAW or unknown file system).", lw - 4))); r += 1; }
        if let Err(e) = ok(d) {
            if r + 1 < dt + dh { f.at(r + 1, 2, &format!("\x1b[31m{}\x1b[0m", fit(&e, lw - 4))); }
        }
        status_bar(&mut f, w, h, if msg.is_empty() { "Up/Down select   Enter/click choose   D Disk Management   Esc cancel" } else { &msg });
        f.flush();
        msg.clear();
        match read_key() {
            Key::Up => sel = if sel == 0 { disks.len() - 1 } else { sel - 1 },
            Key::Down | Key::Tab => sel = (sel + 1) % disks.len(),
            Key::Home => sel = 0,
            Key::End => sel = disks.len() - 1,
            Key::Enter => match ok(&disks[sel]) { Ok(()) => break Some(sel), Err(e) => msg = e },
            Key::Esc => break None,
            Key::Char(c) if c.eq_ignore_ascii_case(&'d') => { let _ = open_gui(Gui::DiskMgmt, None); msg = "Opened Disk Management.".into(); }
            Key::Char(c) if c.is_ascii_digit() => {
                if let Some(i) = disks.iter().position(|d| d.num == c.to_digit(10).unwrap()) { sel = i; }
            }
            Key::Click(_, y, dbl) => {
                if let Some(&(_, i)) = hits.iter().find(|(r, _)| *r == y) {
                    if i == sel || dbl { match ok(&disks[sel]) { Ok(()) => break Some(sel), Err(e) => msg = e } }
                    sel = i;
                }
            }
            _ => {}
        }
    };
    if !was { leave(); }
    r
}

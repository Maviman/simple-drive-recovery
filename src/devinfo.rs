//! Device identity (PnP IDs, USB VID/PID, SD card CID fields, SMART / reliability counters) and
//! the device-level check for drives that do not show up as a disk at all.

use super::*;
use std::collections::HashMap;

/// Where a problem most likely sits. Used by the diagnosis verdict.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Cause { None, Setting, Software, Hardware }

impl Cause {
    pub fn label(&self) -> &'static str {
        match self { Cause::None => "", Cause::Setting => "Windows setting", Cause::Software => "file system", Cause::Hardware => "hardware" }
    }
}

fn ps_lines(script: &str) -> Option<Vec<String>> {
    let out = Command::new("powershell.exe").args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", script]).output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect())
}

// ===================================================================== identity
/// KEY|value lines: PNP, PARENT (one per level, nearest first), LOC, MEDIA, SPIN, HEALTH, OPSTATUS,
/// POH, TEMP, WEAR, RERR, WERR, SSC, LUC, PREDICT. Missing keys = not exposed by the device.
pub fn query(n: u32) -> HashMap<String, String> {
    let script = format!(r#"#DDINFO {n}
$ErrorActionPreference = 'SilentlyContinue'
$d = Get-CimInstance Win32_DiskDrive -Filter 'Index={n}'
if ($d) {{
  "PNP|$($d.PNPDeviceID)"
  $id = $d.PNPDeviceID
  for ($i = 0; $i -lt 4; $i++) {{
    $id = (Get-PnpDeviceProperty -InstanceId $id -KeyName DEVPKEY_Device_Parent).Data
    if (-not $id) {{ break }}
    "PARENT|$id"
    if ($id -like 'USB\VID_*') {{ $loc = (Get-PnpDeviceProperty -InstanceId $id -KeyName DEVPKEY_Device_LocationInfo).Data; if ($loc) {{ "LOC|$loc" }}; break }}
  }}
}}
$p = Get-PhysicalDisk | Where-Object DeviceId -eq '{n}'
if ($p) {{
  "MEDIA|$($p.MediaType)"; "SPIN|$($p.SpindleSpeed)"; "HEALTH|$($p.HealthStatus)"; "OPSTATUS|$($p.OperationalStatus)"
  $r = $p | Get-StorageReliabilityCounter
  if ($r) {{ "POH|$($r.PowerOnHours)"; "TEMP|$($r.Temperature)"; "WEAR|$($r.Wear)"; "RERR|$($r.ReadErrorsUncorrected)"; "WERR|$($r.WriteErrorsUncorrected)"; "SSC|$($r.StartStopCycleCount)"; "LUC|$($r.LoadUnloadCycleCount)" }}
}}
if ($d) {{
  $f = Get-CimInstance -Namespace root\wmi -ClassName MSStorageDriver_FailurePredictStatus | Where-Object {{ $_.InstanceName -like ($d.PNPDeviceID + '*') }}
  if ($f) {{ "PREDICT|$($f.PredictFailure)" }}
}}"#);
    let mut m = HashMap::new();
    for l in ps_lines(&script).unwrap_or_default() {
        if let Some((k, v)) = l.split_once('|') {
            let v = v.trim();
            if v.is_empty() { continue; }
            if k == "PARENT" { m.entry("PARENT".to_string()).and_modify(|x: &mut String| { x.push('\n'); x.push_str(v); }).or_insert_with(|| v.to_string()); }
            else { m.insert(k.to_string(), v.to_string()); }
        }
    }
    m
}

/// Value of `KEY_` in a PnP ID like `USB\VID_0781&PID_5567\4C53...` (case-insensitive).
pub fn id_field(id: &str, key: &str) -> Option<String> {
    let up = id.to_ascii_uppercase();
    let k = format!("{}_", key);
    let mut from = 0;
    while let Some(i) = up[from..].find(&k) {
        let at = from + i;
        let ok_before = at == 0 || matches!(up.as_bytes()[at - 1], b'\\' | b'&');
        if ok_before {
            let rest = &id[at + k.len()..];
            let end = rest.find(['&', '\\']).unwrap_or(rest.len());
            return Some(rest[..end].to_string());
        }
        from = at + k.len();
    }
    None
}

fn usb_vendor(vid: &str) -> &'static str {
    match vid.to_ascii_uppercase().as_str() {
        "0781" => "SanDisk", "0951" => "Kingston", "13FE" => "Phison (Kingston/Patriot OEM)", "058F" => "Alcor Micro",
        "090C" => "Silicon Motion", "1F75" => "Innostor", "048D" => "ITE Tech", "0BDA" => "Realtek (card reader)",
        "05E3" => "Genesys Logic (card reader/hub)", "14CD" => "Super Top (card reader)", "8564" => "Transcend",
        "1058" => "Western Digital", "0BC2" => "Seagate", "0480" => "Toshiba", "0930" => "Toshiba", "04E8" => "Samsung",
        "125F" => "ADATA", "18A5" => "Verbatim", "152D" => "JMicron (SATA bridge)", "174C" => "ASMedia (SATA bridge)",
        "2537" => "Norelsys (SATA bridge)", "0BC3" => "Ipex", "054C" => "Sony", "05DC" => "Lexar", "346D" => "USB OEM (often counterfeit)",
        "1908" => "GEMBIRD (often counterfeit)", "0000" => "none: the device did not return a descriptor", _ => "",
    }
}

/// SD card manufacturer ID (CID MID), as Windows shows it in SD\VID_xx for native SD hosts.
fn sd_vendor(mid: &str) -> &'static str {
    match u8::from_str_radix(mid, 16).unwrap_or(0) {
        0x01 => "Panasonic", 0x02 => "Toshiba / Kioxia", 0x03 => "SanDisk", 0x1B => "Samsung", 0x1D => "ADATA",
        0x27 => "Phison", 0x28 => "Lexar", 0x31 => "Silicon Power", 0x41 => "Kingston", 0x74 => "Transcend",
        0x76 => "Patriot", 0x82 => "Sony", 0x9C => "Angelbird / Hoodman", 0x9F => "Kingston (budget)", _ => "",
    }
}

/// Lines for the details / diagnosis screens.
pub fn id_lines(m: &HashMap<String, String>) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = Vec::new();
    let pnp = m.get("PNP").cloned().unwrap_or_default();
    let parents: Vec<String> = m.get("PARENT").map(|p| p.lines().map(|s| s.to_string()).collect()).unwrap_or_default();
    if !pnp.is_empty() { v.push(("PnP device ID".into(), pnp.clone())); }
    if let Some(usb) = parents.iter().find(|p| p.to_ascii_uppercase().starts_with("USB\\VID_")) {
        let vid = id_field(usb, "VID").unwrap_or_default();
        let pid = id_field(usb, "PID").unwrap_or_default();
        let who = usb_vendor(&vid);
        v.push(("USB VID:PID".into(), format!("{}:{}{}", vid, pid, if who.is_empty() { String::new() } else { format!("  ({})", who) })));
        v.push(("USB instance ID".into(), usb.clone()));
        if let Some(l) = m.get("LOC") { v.push(("USB port".into(), l.clone())); }
    }
    if pnp.to_ascii_uppercase().starts_with("SD\\") {
        // native SD host: Windows puts the card's CID fields in the ID
        let mid = id_field(&pnp, "VID").unwrap_or_default();
        let who = sd_vendor(&mid);
        v.push(("SD card CID".into(), format!("MID 0x{}{}  OID {}  name {}  rev {}", mid, if who.is_empty() { String::new() } else { format!(" ({})", who) },
            id_field(&pnp, "OID").unwrap_or_default(), id_field(&pnp, "PID").unwrap_or_default(), id_field(&pnp, "REV").unwrap_or_default())));
    } else if let Some(ven) = id_field(&pnp, "VEN") {
        v.push(("Inquiry vendor / product".into(), format!("{} / {}", ven.replace('_', " "), id_field(&pnp, "PROD").unwrap_or_default().replace('_', " "))));
    }
    let g = |k: &str| m.get(k).cloned();
    if let Some(x) = g("MEDIA") {
        let spin = g("SPIN").and_then(|s| s.parse::<u32>().ok()).filter(|&s| s > 0 && s < 30000);
        v.push(("Media type".into(), format!("{}{}", x, spin.map(|s| format!(", {} rpm", s)).unwrap_or_default())));
    }
    if let Some(x) = g("HEALTH") { v.push(("Health (Windows)".into(), format!("{} / {}", x, g("OPSTATUS").unwrap_or_default()))); }
    if let Some(x) = g("PREDICT") { v.push(("SMART failure predicted".into(), x)); }
    let smart: Vec<(&str, &str, &str)> = vec![("POH", "Power-on hours", ""), ("TEMP", "Temperature", " C"), ("WEAR", "Wear", " %"),
        ("RERR", "Uncorrected read errors", ""), ("WERR", "Uncorrected write errors", ""), ("SSC", "Start/stop cycles", ""), ("LUC", "Head load/unload cycles", "")];
    let mut any = false;
    for (k, name, unit) in smart {
        if let Some(x) = g(k) { any = true; v.push((name.into(), format!("{}{}", x, unit))); }
    }
    if !any { v.push(("SMART counters".into(), "not exposed (normal for SD cards, USB sticks and many USB-SATA bridges)".into())); }
    v
}

// ===================================================================== problem devices
pub struct Problem { pub class: String, pub name: String, pub id: String, pub status: String, pub code: u32 }

/// Present USB / storage / card-reader devices that Windows reports as not OK.
pub fn problems() -> Option<Vec<Problem>> {
    let script = "#DDPNP\n$ErrorActionPreference = 'SilentlyContinue'\n\
        Get-PnpDevice -PresentOnly | Where-Object { $_.Status -ne 'OK' -and ($_.Class -in 'USB','DiskDrive','SDHost','SCSIAdapter','HDC','WPD','Volume','MTD' -or $_.InstanceId -like 'USB*' -or $_.InstanceId -like 'SD\\*') } | \
        ForEach-Object { \"$($_.Class)|$($_.FriendlyName)|$($_.InstanceId)|$($_.Status)|$([int]$_.ConfigManagerErrorCode)\" }";
    let lines = ps_lines(script)?;
    Some(lines.iter().filter_map(|l| {
        let p: Vec<&str> = l.split('|').collect();
        if p.len() < 5 { return None; }
        Some(Problem { class: p[0].into(), name: p[1].into(), id: p[2].into(), status: p[3].into(), code: p[4].trim().parse().unwrap_or(0) })
    }).collect())
}

/// (cause, meaning, what to do) for a Device Manager problem code.
pub fn explain(p: &Problem) -> (Cause, String, String) {
    let unknown_usb = id_field(&p.id, "VID").as_deref() == Some("0000");
    match p.code {
        43 if unknown_usb => (Cause::Hardware, "Code 43, device descriptor request failed: the USB device never answered enumeration.".into(),
            "Try another port (rear port, no hub) and another cable/adapter. If it fails on every port and PC, the stick's controller or its supply is dead (check for a cracked connector or solder joint). Data on it needs a chip-off recovery service.".into()),
        43 => (Cause::Hardware, "Code 43, the device reported a failure and Windows stopped it.".into(),
            "Unplug, wait 10 s, plug into a rear port. Repeats on every port = controller failure. If it works on another PC, reinstall the USB controller driver here.".into()),
        10 => (Cause::Hardware, "Code 10, the device cannot start.".into(),
            "Usually a device that stopped responding mid-enumeration (hardware) or a broken driver. Restart the device (fix list) or update the driver; if it repeats on another PC it is hardware.".into()),
        28 | 18 | 1 => (Cause::Software, format!("Code {}, no driver installed.", p.code),
            "Driver problem, not the drive: install/update the driver in Device Manager (Windows Update usually has it).".into()),
        22 => (Cause::Setting, "Code 22, the device is disabled.".into(), "Enable it in Device Manager.".into()),
        19 | 31 | 32 | 37 | 39 | 41 | 48 | 52 => (Cause::Software, format!("Code {}, the driver is missing, blocked or damaged.", p.code),
            "Uninstall the device in Device Manager (tick delete driver if offered), then unplug/replug or Scan for hardware changes.".into()),
        24 | 45 => (Cause::Hardware, format!("Code {}, the device is not present or not working.", p.code), "Reseat the device; check cable and power.".into()),
        _ => (Cause::Hardware, format!("Status {} (code {}).", p.status, p.code), "Check it in Device Manager.".into()),
    }
}

/// Menu action: what Windows can see at the device level, for drives that do not show up.
pub fn device_check() {
    println!();
    head("Device check: drives that do not show up, or show up wrong");
    info("Looks at the USB / card-reader devices themselves (Device Manager level), before any partition or file system.");
    println!();
    let disks = all_disks();
    let ext: Vec<&DiskInfo> = disks.iter().filter(|d| !d.letters.iter().any(|(l, _)| *l == system_letter())).collect();
    if ext.is_empty() { warn("Windows lists no disk except the Windows disk."); } else {
        info("Disks Windows lists (besides the Windows disk):");
        for d in &ext {
            let size = if d.size > 0 { fmt_bytes(d.size) } else { "NO MEDIA".into() };
            info(&format!("  disk {:<3} {:<30} {:<5} {:>10}  {}", d.num, d.name(), bus_name(d.bus), size, d.letters_str()));
        }
    }
    let mut verdicts: Vec<Cause> = Vec::new();
    for d in ext.iter().filter(|d| d.size == 0) {
        println!();
        let reader = d.bus == BUS_SD || d.bus == BUS_MMC || ["READER", "SD/MMC", "CARD", "MULTI", "MS/MS-PRO", "SD/MS"].iter().any(|k| d.name().to_ascii_uppercase().contains(k));
        if reader {
            bad(&format!("Disk {} ({}) is a card reader slot with no card detected.", d.num, d.name()));
            info("  Reseat the card (and the microSD adapter). Clean the contacts. Try the card in another reader or a phone.");
            info("  Detected nowhere = the card is dead (hardware). Detected elsewhere = this reader or its slot.");
        } else {
            bad(&format!("Disk {} ({}) answers on USB but reports NO MEDIA (0 bytes).", d.num, d.name()));
            info("  The USB controller works but cannot reach its flash: failed NAND, or a controller that lost its");
            info("  translation tables. Hardware. Software cannot repair it; a factory tool reflash (matching the");
            info("  controller's VID:PID below) sometimes revives the stick, but erases it. Data needs chip-off recovery.");
        }
        verdicts.push(Cause::Hardware);
        for (k, v) in id_lines(&query(d.num)) { if k.starts_with("USB") || k.starts_with("PnP") || k.starts_with("SD card") { dim(&format!("{:<24}: {}", k, v)); } }
    }
    println!();
    info("Problem devices (Get-PnpDevice, present, status not OK):");
    match problems() {
        None => warn("  Could not query Plug and Play (PowerShell unavailable)."),
        Some(p) if p.is_empty() => good("  none: no USB / storage / card-reader device is in an error state."),
        Some(p) => for x in &p {
            let (cause, what, todo) = explain(x);
            verdicts.push(cause);
            bad(&format!("  [{}] {}  ({})", cause.label().to_uppercase(), if x.name.is_empty() { "(no name)" } else { &x.name }, x.class));
            dim(&format!("{}", x.id));
            info(&format!("    {}", what));
            info(&format!("    Next: {}", todo));
        },
    }
    println!();
    match verdicts.iter().max() {
        Some(Cause::Hardware) => bad("Verdict: HARDWARE. The fault is below the file system: device, controller, flash, cable or port."),
        Some(Cause::Software) => warn("Verdict: SOFTWARE (driver). The drive itself may be fine."),
        Some(Cause::Setting) => warn("Verdict: Windows setting. The drive itself may be fine."),
        _ if ext.is_empty() => {
            warn("Verdict: nothing is detected at all. Windows sees no device, not even a failed one.");
            info("  Most likely: dead stick/card (no USB enumeration at all), a broken connector, or a dead port/hub.");
            info("  Check: another port, another PC. Watch Device Manager (D) while plugging in: no change at all = hardware.");
        }
        _ => good("No device-level problems. If a drive is listed but misbehaves, use Diagnose (G) on it."),
    }
}

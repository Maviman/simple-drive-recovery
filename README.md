# simple-drive-recovery: DriveDoctor

Diagnostic, repair and file recovery tool for SD cards, USB thumb drives and disks on Windows 10/11.
`drivedoctor.exe` is a single standalone Rust executable (no crates, no runtime). A PowerShell version with the same features is in `powershell/`.

## Build and run

    cargo build --release
    target\release\drivedoctor.exe          # interactive menu, asks for admin rights
    target\release\drivedoctor.exe --list   # print removable drives and exit (read-only)
    target\release\drivedoctor.exe --undelete-image card.img   # recover files from a disk image

Builds with the MSVC or GNU Windows toolchain. It's a terminal program: double-click `drivedoctor.exe` and it opens in its own console window, titled "DriveDoctor", with a retro thumb-drive icon. The icon and version info come from `resources/` (prebuilt, so no resource compiler is needed; regenerate with `resources/build-resources.sh`).

![icon](resources/icon-preview.png) Press **Esc** to stop a running test.

PowerShell version: double-click `powershell\DriveDoctor.cmd`. It also writes logs to `powershell\logs\`.

## Interface (2.x)

On Windows 10/11 consoles DriveDoctor runs as a full-screen terminal UI: sections on the left
(Drives, Repair, Test, Format and partition, Recover, More), a details pane on the right that shows
what the highlighted action does and the exact command or IOCTL it runs, and a status bar.

- **Up / Down / mouse wheel** move, **Enter** or **click** runs, the shortcut key (1-9, letters) jumps
  straight to an item, **Esc** goes back, **Q** quits.
- **\*** marks items that have a Windows window. **W** opens it for the highlighted item:
  Disk Management (partitions), Optimize Drives (defragment / TRIM), the Format dialog,
  drive Properties > Tools (error checking), Device Manager, BitLocker, Event Viewer, Disk Cleanup,
  Settings > Disks & volumes, QPhotoRec.
- Anything that **changes** or **erases** data first shows a dialog whose default button opens the
  matching Windows window; *Continue in DriveDoctor* goes on to the usual checks (`ERASE <n>`).
- Disks are chosen in a full-screen picker with a volume summary (file system, label, used space);
  disks DriveDoctor would refuse are greyed out with the reason.

Consoles without VT support fall back to the numbered menu of 1.x.

## What's new in 2.1

- **Diagnose works on any disk in any state**: sticks that report *No Media* (0 bytes) and card readers
  with no card are accepted (2.0 refused them), and a device whose every read fails is detected in
  seconds instead of retrying each sector.
- **Likely cause** line on top of every diagnosis: **HARDWARE** (device, controller, flash, cable,
  port), **SOFTWARE** (partition table / file system) or **WINDOWS SETTING** (write-protect policy,
  offline, read-only flag, no letter). Every WARN/FAIL row is tagged with its layer. A media
  write-protect (lock switch / controller locked read-only) is now told apart from Windows'
  clearable read-only attribute.
- **N  Drive not showing up?** Device-level check for sticks and cards Windows does not list or lists
  wrong: present devices with Device Manager problem codes (Code 43 *device descriptor request
  failed*, Code 10, missing/blocked drivers, disabled), readers with no card, sticks with no media,
  each with hardware/software verdict and next steps. Diagnose runs it automatically when no
  drive is listed.
- **I  Drive info**, any disk incl. internal: vendor, model, firmware, serial, bus, PnP device ID,
  USB instance ID and port, **USB VID:PID with the controller maker** (Alcor, Phison, SMI, Realtek
  reader, JMicron/ASMedia bridge...), the SD card's own **CID** fields (manufacturer, OEM, name,
  revision) in native SD slots, media type and rpm, health, **SMART counters** (power-on hours,
  temperature, wear, uncorrected errors, start/stop and load/unload cycles) and SMART failure
  prediction.
- **B  Browse files on a drive** (read-only, any disk): opens Explorer when Windows can read the
  volume; otherwise lists the files straight from the raw sectors (RAW volume, no drive letter,
  damaged table) with a folder summary, deleted files marked `[del]`, and copies any of them to
  another drive.
- **H  Wipe a hard disk / SSD** (internal or external): quick wipe or zero wipe (`diskpart clean all`),
  MBR or GPT (GPT forced over 2 TiB), NTFS / exFAT. Any disk except the Windows disk, page-file
  disks, Windows installs, the disk DriveDoctor runs from, Storage Spaces and virtual disks;
  internal disks need an extra yes, then `ERASE <n>`. Option 8 (cards and sticks) keeps its
  removable-only rules. **Partitioning stays in Windows**: P opens Disk Management, F the Format dialog.
- **Deep scan carves by signature**: JPEG, PNG, GIF, PDF, ZIP/DOCX/XLSX/PPTX and MP4/MOV are found
  by their structure when the directories are gone (for example a FAT32 card reformatted as exFAT).
  Only space not used by a live file is carved.
- **Surface scan bad-sector count is exact** (2.0 counted the rest of a 4 MiB chunk as bad after
  64 failures in a row; it now probes ahead and re-reads the edges).

## Testing without Windows

`sudo tests/sim/scenarios.sh` runs the real app on Linux against disk images through a Win32
simulation (`src/sim.rs`, compiled only on non-Windows hosts) with fake `diskpart`, `powershell`,
`wevtutil` and `chkdsk` (`tests/sim/bin`). Faults are injected per disk: no media, dead controller,
bad sector ranges, write protection, RAW volumes, Device Manager problem codes, SMART values. It
covers dead sticks, unrecognised and failing SD cards, HDD wipes, recovery after a wipe or a
reformat, browsing, partitioning hand-off and drive info. What it cannot cover: the full-screen UI
(needs a Windows console), the real PowerShell/diskpart output, and real hardware timing.
`sudo tools/test_undelete.sh` tests the recovery engine on real FAT/exFAT/NTFS images.

## Diagnose a drive (G)

Runs every read-only check on one disk and shows the raw results with **OK / INFO / WARN / FAIL**:
device identity, capacity plausibility, disk read-only/offline attributes, the registry WriteProtect
policy, partition table, 4 MiB alignment, unallocated space, partitions running past the end of the
disk, each volume's file system, free space and dirty bit (`FSCTL_IS_VOLUME_DIRTY`), health and
reliability counters (`Get-PhysicalDisk`), disk driver errors in the System log, and a scattered raw
read sample (64 MiB quick, 1 GiB thorough; thorough also runs a read-only `chkdsk` per volume).

Below the results is a checklist of fixes derived from the findings (clear read-only, chkdsk /f or /r,
recover files first, image the disk, surface scan, reformat, fake-capacity probe, assign a letter,
restart the reader...). Tick with **Space**, **Enter** runs the ticked ones on that disk, then the
diagnosis runs again. Fixes that change data ask Y / W (open the Windows window instead) / N first;
erasing fixes still need `ERASE <n>`; fixes that need a removable disk are disabled on internal ones.
**S** saves the report as text in `logs\`.

## Safety rails

- Only disks with bus type **USB, SD or MMC** are listed or accepted (except **H**, the hard-disk wipe, which takes any non-Windows disk with its own checks).
- Refuses boot/system disks, the disk holding the Windows drive, any page file, or the disk the script runs from.
- Destructive actions need you to type `ERASE <disk number>`, and abort if the disk's name, serial or size changed since you picked it.
- Refuses disks that report *fixed* media and are larger than 256 GiB: that is what USB external HDDs/SSDs look like. Override with `--allow-large-fixed` (PowerShell: `-AllowLargeFixed`).
- Warns when a disk reports more than 512 GB (fake cards often claim 1-2 TB), and the confirm screen shows how much data each mounted volume holds.

## Menu

| # | Action | Data |
|---|--------|------|
| 1 | List removable drives (size, partition style, status, read-only, offline, letters) | kept |
| 2 | Details and health: disk/partition/volume info, 4 MiB alignment, unallocated space, SMART counters (rarely exposed by flash), registry write-protect policy, `disk` driver errors in the System log for the last 7 days (bad block, I/O retried, surprise removal) | kept |
| 3 | Clear read-only: registry `StorageDevicePolicies\WriteProtect`, `Set-Disk`, diskpart disk + volume attributes, bring online, then a real write test | kept |
| 4 | `chkdsk /f /x` on each volume | kept |
| 5 | Raw read of every sector via `\\.\PhysicalDriveN` (unbuffered, 4 MiB chunks; failing chunks are re-read per sector to count bad sectors) | kept |
| 6 | Quick fake-capacity probe: 64 KiB blocks on a power-of-two grid (>= 256 points) across the reported size, written then read back | **erased** |
| 7 | Full write + verify of every sector (H2testw / f3 equivalent). Reports speed, bad sectors, and real capacity. Can then create a partition limited to the verified-good region | **erased** |
| 8 | diskpart `clean`, MBR, one primary partition aligned to 4 MiB, quick format FAT32 (<= 32 GB) / exFAT / NTFS, assign letter | **erased** |
| 9 | Recover deleted / lost files from **any** disk, internal ones included (see below) | read-only |
| N | Drive not showing up? Device-level check (problem codes, no media, readers with no card) | read-only |
| I | Drive info, any disk: IDs, serial, VID:PID, SD CID, SMART | read-only |
| B | Browse files on any disk (Explorer, or raw listing that works on RAW / unmounted volumes) | read-only |
| H | Wipe a hard disk / SSD, internal or external: quick or zero wipe, MBR/GPT, NTFS/exFAT | **erased** |
| P / F | Partitions: open Disk Management / Windows Format dialog | Windows |
| T | Windows built-in disk tools (see below) | depends |

## Windows built-in disk tools (option T)

Wrappers around commands that ship with Windows; each prints the exact command before running it.
Read-only items accept any disk; items that change something accept only USB/SD/MMC disks.

| # | What | Command |
|---|------|---------|
| 1 | Health and reliability counters (temperature, wear, read/write errors; SD/USB usually expose none) | `Get-PhysicalDisk`, `Get-StorageReliabilityCounter` |
| 2 | File system details: cluster/sector sizes, MFT, dirty bit, NTFS self-healing state | `fsutil fsinfo volumeinfo/sectorinfo/ntfsinfo`, `fsutil dirty query`, `fsutil repair query` |
| 3 | All volumes, including ones without a drive letter | `Get-Volume`, `mountvol` |
| 4 | File system check without changes | `chkdsk X: /scan` (NTFS) or `chkdsk X:` |
| 5 | Read benchmark | `winsat disk -drive X` |
| 6 | BitLocker status | `manage-bde -status X:` |
| 7 | Copy everything off a flaky card, retrying bad reads | `robocopy X:\ dest /E /R:2 /W:1 /COPY:DAT /DCOPY:T /XJ /LOG:` |
| 8 | Assign or change a drive letter | `Set-Partition -NewDriveLetter`, `Add-PartitionAccessPath -AssignDriveLetter` |
| 9 | Volume label | `Set-Volume -NewFileSystemLabel` |
| 10 | Repair plus bad-sector scan | `chkdsk X: /r /x` |
| 11 | FAT32 to NTFS in place, keeping files | `convert X: /FS:NTFS /X` |
| 12 | Analyze / TRIM / defragment | `Optimize-Volume -Analyze / -ReTrim / -Defrag` |
| 13 | Restart the drive or card reader (soft replug) | `pnputil /restart-device <PNPDeviceID>` |
| 14 | Overwrite free space so deleted files cannot be recovered | `cipher /w:X:\` |
| 15 | Full format with a zero pass (needs `ERASE <n>`) | `format X: /FS:<fs> /P:1` |

## File recovery (option 9)

The source disk is opened read-only (`GENERIC_READ`), and recovered files must go to a folder on a
different physical disk: DriveDoctor refuses an output path on the source disk, since writing there
overwrites the very clusters being recovered. Stop using the drive as soon as you notice the loss.

| # | Tool | Best for |
|---|------|----------|
| 1 | Built-in undelete | Deleted files and folders on FAT12/16/32, exFAT and NTFS **with their names and folder structure**, Recycle Bin contents with their original paths, and a deep scan for quick-formatted drives and deleted partitions |
| 2 | [Windows File Recovery](https://support.microsoft.com/en-us/help/4538642) (`winfr`, Microsoft Store) | NTFS `/regular` and `/extensive`. On FAT/exFAT it only has signature mode, so names are mostly lost |
| 3 | [PhotoRec](https://www.cgsecurity.org/wiki/TestDisk_Download) | Signature carving (~480 file types). Works on formatted, corrupted or RAW media. No names or folders |
| 4 | [TestDisk](https://www.cgsecurity.org/wiki/TestDisk_Download) | Finding and rewriting lost partition tables, browsing deleted files. *Write* changes the disk |
| 5 | Image a disk | Copies a failing card to an image file once (bad sectors become zeros), so the recovery reads the image instead of stressing the card |
| 6 | Built-in undelete on an image | Same as 1, on a `.img`/`.dd`/`.bin` raw image |

PhotoRec/TestDisk are found next to `drivedoctor.exe`, in an extracted `testdisk-7.x` folder next to
it, or on `PATH`; `winfr` is found on `PATH` (the Store app installs an alias). If missing, DriveDoctor
offers to open the download page.

### How the built-in undelete works

| File system | What deletion leaves behind | How DriveDoctor gets it back |
|---|---|---|
| FAT12/16/32 | Directory entry's first byte set to `0xE5`, FAT chain zeroed; long-name entries also marked `0xE5` | Rebuilds long names (the lost first character of the 8.3 name is recovered from the LFN checksum); reads `size` bytes from the start cluster, taking only clusters that are still free (the standard FAT undelete assumption: files on cards are almost always contiguous). Deleted folders are followed too |
| exFAT | InUse bit cleared in the entry set, allocation bitmap cleared; the FAT chain is untouched | Files flagged *NoFatChain* (most files on cards) come back exactly; others use the surviving FAT chain. Clusters the bitmap shows as reused are reported |
| NTFS | MFT record's in-use flag cleared, `$Bitmap` bits cleared; data runs stay in the record | Reads the whole `$MFT`, rebuilds paths from parent references (deleted folders included), follows the data runs (fragmented files work, extension records are merged), small files come straight from the MFT record. Reused clusters are checked against `$Bitmap` |
| Recycle Bin | `$RECYCLE.BIN\<SID>\$Rxxxxxx.ext` holds the file, `$Ixxxxxx.ext` its original path | Listed as `RecycleBin/<original path>` |

**Deep scan** (offered automatically when the quick scan finds nothing, or on request) reads the whole
disk once and looks at every sector for:

- boot sectors not covered by the partition table: deleted partitions, a wiped MBR, or an NTFS volume
  whose first sector is gone (found through the backup boot sector at the end of the volume). These
  volumes are walked like normal ones, live files included.
- NTFS FILE records outside the live MFT: what is left of the old MFT after a quick format.
- FAT directory sectors and exFAT directory entry sets that no longer belong to the live file system:
  after a quick format all subfolders (DCIM etc.) are usually still there. The old cluster geometry is
  inferred from the `.` entries, so it works even when the new format used a different cluster size.

Every file gets a condition: **good** (located with certainty), **likely** (contiguous assumption),
**overwritten** (some clusters now belong to other files; recovered anyway, expect damage) or **no data**.
The output folder gets `recovery_report.csv` with the condition, how it was found and the source offset.

Limits: a full (not quick) format or `diskpart clean all` zeroes everything; TRIM on SSDs erases
deleted blocks within seconds, so internal SSD recovery rarely works; files written in many fragments on
FAT come back wrong (use PhotoRec); NTFS-compressed files are saved raw; EFS-encrypted files are skipped.

The engine (`src/recover.rs`) is pure `std` and is tested on Linux against real FAT12/16/32, exFAT and
NTFS images with deleted files, deleted folders, quick formats and wiped boot sectors:
`sudo tools/test_undelete.sh`.

### How the fake-capacity detection works

Each 512-byte sector is written with word 0 = `offset XOR seed` and the rest from a
SplitMix64 stream keyed on the absolute byte offset and a random per-run seed. On readback,
a wrong sector whose header and body are a valid pattern for a *different* offset means the
controller aliases high addresses onto low ones (classic fake card); the distance gives the
wraparound period. Total verified-good bytes give the real capacity for both wraparound
fakes and fakes that drop/error writes past their real size. Scattered failures are reported
as worn/defective flash instead.

## What software can and cannot fix

Fixable: corrupt/RAW file systems, damaged or odd partition tables, leftover hidden/OEM
partitions, Windows read-only/offline flags, the registry write-protect policy, misaligned
partitions, fake cards (by limiting the partition to the real capacity).

Not fixable here: a physical lock switch (check microSD adapters too), a controller that
has put itself into permanent read-only mode (normal end-of-life behaviour for flash), a
card that disappears or reports 0 bytes / "No media" (dead controller; only vendor
mass-production tools can sometimes reflash it).

## Established alternatives

- **SD Memory Card Formatter** (SD Association): formats to the spec layout for SD/SDHC/SDXC. Best "make this card normal again" tool for SD.
- **H2testw** (heise): the standard Windows write/verify test for capacity and integrity, works through the file system.
- **f3** (`f3probe`, `f3write`/`f3read`, Linux/macOS): fast destructive fake-capacity probe; `f3fix` creates a correctly sized partition.
- **ValiDrive** (GRC): quick, free fake-capacity check for USB drives.
- **Rufus**: can run a multi-pass bad-block check while formatting.
- **ChipGenius / Flash Drive Information Extractor**: identifies the USB controller so you can find the vendor's mass-production tool for a stick that no longer formats.

## Rust vs PowerShell version

Same menu, safety rails and fake-capacity algorithm, except file recovery (option 9), which is in the Rust build only. The Rust build enumerates disks with IOCTLs
(`IOCTL_STORAGE_QUERY_PROPERTY`, `IOCTL_DISK_GET_DRIVE_LAYOUT_EX`, ...) instead of `Get-Disk`, also refuses
any disk with a volume containing `\Windows\System32\ntoskrnl.exe`, skips SMART counters (flash media
essentially never exposes them), and adds `--list`. Both still call diskpart, chkdsk and wevtutil.

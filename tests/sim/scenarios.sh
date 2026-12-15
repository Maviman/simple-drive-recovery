#!/bin/bash
# Real-world scenario tests for DriveDoctor, run on Linux against disk images through the Win32
# simulation in src/sim.rs (the real app code, plain-console mode, scripted keyboard input).
# Faults are injected per disk: no media, dead controller, bad sectors, write-protect, RAW volume,
# Device Manager problem codes, SMART counters. Fake diskpart/powershell/wevtutil/chkdsk live in
# tests/sim/bin.
#
#   sudo tests/sim/scenarios.sh            (root: losetup, ntfs-3g; needs dosfstools mtools
#                                           exfatprogs ntfs-3g python3)
set -u
R=$(cd "$(dirname "$0")/../.." && pwd)
(cd "$R" && cargo build -q 2>&1 | grep -E '^error' -A5) && exit 1
BIN=$R/target/debug/drivedoctor
W=$(mktemp -d /tmp/ddscen.XXXX); cd "$W"
export MTOOLS_SKIP_CHECK=1 PATH=$R/tests/sim/bin:$PATH
PASS=0; FAIL=0; RESULTS=()

mbr() { python3 - "$1" "$2" "${3:-8192}" <<'PY'
import sys, struct
f = open(sys.argv[1], 'r+b'); f.seek(0, 2); n = f.tell() // 512; s = int(sys.argv[3])
f.seek(440); f.write(struct.pack('<I', 0xCAFE1234)); f.seek(446)
f.write(bytes([0, 0, 0, 0, int(sys.argv[2], 16), 0, 0, 0]) + struct.pack('<II', s, n - s) + b'\0' * 48)
f.seek(510); f.write(b'\x55\xaa')
PY
}
# run <name> <cfg> <stdin lines...>  -> log in $W/<name>.log
run() { local n=$1 c=$2; shift 2; cp "$c" "$n.cfg"; printf '%s\n' "$@" | DD_SIM=$W/$n.cfg timeout 300 $BIN ${DDARGS:-} > "$n.log" 2>&1; }
# expect <name> <description> <pattern>... (all must match; a pattern starting with ! must not)
expect() {
  local n=$1 desc=$2 ok=1 miss=""; shift 2
  for p in "$@"; do
    if [[ $p == !* ]]; then grep -qE -- "${p:1}" "$n.log" && { ok=0; miss="$miss | found '${p:1}'"; }
    else grep -qE -- "$p" "$n.log" || { ok=0; miss="$miss | missing '$p'"; }; fi
  done
  if [ $ok = 1 ]; then PASS=$((PASS+1)); RESULTS+=("PASS  $n: $desc"); else FAIL=$((FAIL+1)); RESULTS+=("FAIL  $n: $desc$miss"); fi
}

# ---------------------------------------------------------------- images
python3 -I "$R/tests/sim/mkfiles.py" src   # 5 JPEG, 1 MP4, 1 DOCX, 1 TXT (8 files)
(cd src && find . -type f -exec md5sum {} \; | awk '{print $1}' | sort) > orig.sums
fat_card() { # img size
  rm -f $1; truncate -s $2 $1; mbr $1 0c; mkfs.vfat -F 32 -n CANON --offset 8192 $1 >/dev/null
  local M="$1@@$((8192*512))"; mmd -i $M ::DCIM ::DCIM/100CANON ::Documents
  (cd src && find . -type f | sed 's#^\./##') | while read -r f; do mcopy -i $M "src/$f" "::$f"; done
}
ntfs_disk() { # img size
  rm -f $1; truncate -s $2 $1; mbr $1 07 2048
  local L; L=$(losetup -f --show -o $((2048*512)) $1); mkntfs -Q -F -L BACKUP $L >/dev/null 2>&1
  mkdir -p m; ntfs-3g $L m && cp -r src/* m/ && sync && umount m; losetup -d $L
}
truncate -s 1G sys.img; mbr sys.img 07 2048
fat_card sd.img 1G
ntfs_disk hdd.img 600G
ntfs_disk hdd4.img 4G
truncate -s 256M dest.img; mbr dest.img 07 2048

BASE="sys C
disk 0 img=$W/sys.img vendor=Samsung product=\"SSD 980 PRO 1TB\" rev=5B2QGXA7 serial=S5GXNF0R123456 bus=NVMe removable=0 size=1000G media=SSD health=Healthy opstatus=OK poh=5120 temp=41 wear=3 rerr=0 werr=0 pnp=\"SCSI\\DISK&VEN_NVME&PROD_SAMSUNG_SSD_980\\5&2B3C&0&000000\"
vol C disk=0 part=1 windows=1 pagefile=1
disk 9 img=$W/dest.img vendor=Seagate product=\"Expansion HDD\" serial=NA9ABCDE bus=USB removable=0
vol D disk=9 part=1 label=RESCUE"
STICK='vendor=Generic product="Flash Disk" rev=8.07 serial=AA00000000011345 bus=USB removable=1 pnp="USBSTOR\DISK&VEN_GENERIC&PROD_FLASH_DISK&REV_8.07\AA00000000011345&0" parent="USB\VID_058F&PID_6387\AA00000000011345" loc="Port_#0003.Hub_#0001"'
READER='vendor=Generic product="SD/MMC Reader" rev=1.00 serial=000000000819 bus=USB removable=1 pnp="USBSTOR\DISK&VEN_GENERIC&PROD_SD/MMC_READER&REV_1.00\000000000819&0" parent="USB\VID_0BDA&PID_0158\000000000819"'
cfg() { printf '%s\n%s\n' "$BASE" "$1" > "$2"; }

# ================================================================ 1  dead thumb drive
cfg "disk 1 img=$W/sd.img $STICK nomedia=1" c1a
run 1a_devcheck c1a N Q
expect 1a_devcheck "stick shows as 'No Media': device check says hardware, names the controller VID:PID" "NO MEDIA" "cannot reach its flash" "058F:6387  \(Alcor Micro\)" "Verdict: HARDWARE"
run 1a_diag c1a G 1 1 "" Q
expect 1a_diag "Diagnose accepts the 0-byte stick (v2.0 refused it) and blames hardware" "Diagnosing disk 1" "0 bytes / no media" "Likely cause +HARDWARE" "!Disk 1 has no media"

printf '%s\n' "sys C" "disk 0 img=$W/sys.img vendor=Samsung product=SSD bus=NVMe removable=0" "vol C disk=0 part=1 windows=1" 'pnp "USB|Unknown USB Device (Device Descriptor Request Failed)|USB\VID_0000&PID_0002\5&1A2B3C&0&2|Error|43"' > c1b
run 1b_notlisted c1b G Q
expect 1b_notlisted "stick not enumerating at all (Code 43): Diagnose falls back to the device check" "device-level check instead" "Code 43, device descriptor request failed" "\[HARDWARE\]" "Verdict: HARDWARE"

cfg "disk 1 img=$W/sd.img $STICK dead=1
vol E disk=1 part=1" c1c
SECONDS=0; run 1c_deadmedia c1c G 1 1 "" Q; T1C=$SECONDS
expect 1c_deadmedia "stick reports a size but every read fails: diagnosis bails out fast, hardware ($T1C s)" "every read fails \(Win32 error 1117: I/O device error\)" "Likely cause +HARDWARE" "controller or flash failure"
[ $T1C -lt 60 ] || { FAIL=$((FAIL+1)); RESULTS+=("FAIL  1c_time: dead-media diagnosis took $T1C s"); }

cp sd.img sdraw.img; dd if=/dev/zero of=sdraw.img bs=512 count=1 seek=8192 conv=notrunc status=none
cfg "disk 1 img=$W/sdraw.img $STICK
vol E disk=1 part=1" c1d
run 1d_rawfs c1d G 1 1 "" Q
expect 1d_rawfs "stick with a wiped boot sector: RAW, reads clean, verdict software, recover first" "RAW \(file system unreadable\)" "Likely cause +SOFTWARE" "Recover files first" "!Likely cause +HARDWARE"

# ================================================================ 2  SD card
cfg "disk 1 img=$W/sd.img $READER nomedia=1" c2a
run 2a_reader_empty c2a N Q
expect 2a_reader_empty "card reader with no card detected: says reseat / try another reader, names the reader chip" "card reader slot with no card detected" "0BDA:0158  \(Realtek" "Verdict: HARDWARE"

cp sd.img sdbad.img
cfg "disk 1 img=$W/sdbad.img $READER bad=1000000-1000400,1500000-1500016 events=153:40,7:3 health=Healthy opstatus=OK
vol E disk=1 part=1 label=CANON dirty=1" c2b
run 2b_badsectors c2b G 1 2 "" Q
expect 2b_badsectors "card with bad blocks + dirty FS: thorough diagnosis finds unreadable sectors, hardware, FS damage blamed on it" "unreadable sectors in" "Disk driver events .*153x40 7x3" "Likely cause +HARDWARE" "most likely a result of them" "Image the disk"
run 2b_surface c2b 5 1 Q
expect 2b_surface "surface scan counts the injected 416 bad sectors exactly (v2.0 reported 7,056)" "I/O error sectors +: 416$"

cfg "disk 1 img=$W/sd.img $READER hwro=1
vol E disk=1 part=1 label=CANON" c2c
run 2c_locked c2c G 1 1 1 Y "" Q
expect 2c_locked "card locked read-only by switch/controller: hardware, clear-RO fix proves it cannot clear" "Media write-protected +true" "Likely cause +HARDWARE" "Still read-only" "lock switch"

cfg "regwp 1
disk 1 img=$W/sd.img $READER
vol E disk=1 part=1 label=CANON" c2d
run 2d_policy c2d G 1 1 1 Y Y "" Q
expect 2d_policy "Windows WriteProtect policy blocks every USB drive: verdict Windows setting, fix clears it" "Registry WriteProtect policy +1" "Likely cause +WINDOWS SETTING" "Policy cleared"
grep -q "regwp 0" 2d_policy.cfg && expect 2d_policy "registry value really changed" "Policy cleared" || { FAIL=$((FAIL+1)); RESULTS+=("FAIL  2d_policy: registry not changed"); }

cfg "disk 1 img=$W/sd.img vendor=\"\" product=\"SD Card\" bus=SD removable=1 serial=0x8b2c1f04 pnp=\"SD\\VID_03&OID_5344&PID_SC64G&REV_8.0\\5&3A1F2&0&1\"
vol E disk=1 part=1 label=CANON" c2e
run 2e_native_sd c2e I 1 Q
expect 2e_native_sd "card in a laptop's built-in SD slot: shows the card's own CID (maker, OEM, name, rev)" "SD card CID +: MID 0x03 \(SanDisk\)  OID 5344  name SC64G  rev 8.0" "Serial number +: 0x8b2c1f04"

# ================================================================ 3  wipe a hard disk
HDD="vendor=WD product=\"Elements 25A2\" rev=1021 serial=WX12D81ABCDE bus=USB removable=0 pnp=\"USBSTOR\\DISK&VEN_WD&PROD_ELEMENTS_25A2&REV_1021\\575831&0\" parent=\"USB\\VID_1058&PID_25A2\\575831\" media=HDD spin=5400 health=Healthy opstatus=OK poh=8123 temp=34 rerr=0 werr=0 ssc=1520 luc=40211 predict=False"
cp hdd.img hddq.img
cfg "disk 2 img=$W/hddq.img $HDD
vol F disk=2 part=1 label=BACKUP free=40" c3a
run 3a_old_refuses c3a 8 2 Q
expect 3a_old_refuses "option 8 on a 600 GB external HDD: refused with a data-loss warning, no unlock without OVERRIDE" "looks like an external HDD/SSD" "OVERRIDE: THIS LOOKS LIKE A HARD DRIVE" "OF DATA" "Not unlocked" "!Partitioning"
cp hdd.img hddo.img
cfg "disk 2 img=$W/hddo.img $HDD
vol F disk=2 part=1 label=BACKUP free=40" c3a2
run 3a_override c3a2 8 2 "OVERRIDE 2" "ERASE 2" 3 "" Q
expect 3a_override "option 8 override: OVERRIDE 2 unlocks, reminder at ERASE, then it formats" "UNLOCKED for this session" "REMINDER: this disk was unlocked" "Format complete"
run 3a_wipe_hdd c3a H 2 1 "ERASE 2" 2 1 MYDATA Q
expect 3a_wipe_hdd "wipe the external HDD from the app: quick wipe, GPT, NTFS, gets a letter" "Partitioning \(GPT\) and formatting as NTFS" "Format complete" "NTFS +label 'MYDATA'"
python3 -c "import sys;f=open('$W/hddq.img','rb');f.seek(512);h=f.read(8);f.seek(4<<20);b=f.read(11);sys.exit(0 if h==b'EFI PART' and b[3:11]==b'NTFS    ' else 1)" || { FAIL=$((FAIL+1)); RESULTS+=("FAIL  3a_layout: image does not hold GPT + NTFS at 4 MiB"); }

truncate -s 1T int.img; mbr int.img 07 2048
cfg "disk 3 img=$W/int.img vendor=\"\" product=\"ST1000DM010-2EP102\" rev=CC46 serial=ZN1ABCDE bus=SATA removable=0 media=HDD spin=7200 health=Healthy opstatus=OK poh=31877 temp=38 rerr=0 werr=0 predict=False" c3b
run 3b_internal_no c3b H 3 1 N Q
expect 3b_internal_no "internal SATA HDD: needs an extra yes, N cancels" "INTERNAL SATA disk" "Cancelled"
run 3b_internal_yes c3b H 3 1 y "ERASE 3" 1 2 "" Q
expect 3b_internal_yes "internal SATA HDD wiped to MBR + exFAT after the extra yes" "Partitioning \(MBR\) and formatting as exFAT" "Format complete"

run 3c_system c3b H 0 Q
expect 3c_system "the Windows disk is refused" "holds the Windows drive"

truncate -s 3T big.img
cfg "disk 4 img=$W/big.img vendor=Seagate product=\"Expansion Desk\" serial=NAAB1234 bus=USB removable=0" c3d
run 3d_3tb c3d H 4 1 "ERASE 4" 1 "" Q
expect 3d_3tb "3 TB disk: GPT forced (MBR tops out at 2 TiB)" "Over 2 TiB: using GPT" "Partitioning \(GPT\)" "Format complete"

fat_card zero.img 64M
cfg "disk 5 img=$W/zero.img $STICK
vol E disk=5 part=1" c3e
run 3e_zero c3e H 5 2 "ERASE 5" 1 2 "" Q
expect 3e_zero "zero wipe (diskpart clean all) on a stick" "Writing zeros to all" "Format complete"
grep -qa "DRIVEDOCTOR-MARKER" zero.img && { FAIL=$((FAIL+1)); RESULTS+=("FAIL  3e_zero_data: old data still on the image"); }

# ================================================================ 4  recover after a wipe/format
# same flow on a 4 GB NTFS disk (a 600 GB deep scan is just slower): wipe it with H, then recover
cfg "disk 6 img=$W/hdd4.img $HDD
vol G disk=6 part=1 label=BACKUP" c4a
run 4a_wipe c4a H 6 1 "ERASE 6" 1 1 MYDATA Q
cp 4a_wipe.cfg c4a2
run 4a_recover_after_wipe c4a2 9 1 6 Y A "D:\\Rec4a" "" Q
n=$( (find "D:\\Rec4a" -type f ! -name '*.csv' -exec md5sum {} \; 2>/dev/null | awk '{sub(/^\\/, "", $1); print $1}' | sort -u) | comm -12 orig.sums - | wc -l)
expect 4a_recover_after_wipe "HDD wiped by the app (H, quick wipe), then recovered with the deep scan: $n of 8 files byte-exact" "old file system under a reformatted volume|Found a lost NTFS volume" "Recovered [0-9]+ files"
[ "$n" -ge 8 ] || { FAIL=$((FAIL+1)); RESULTS+=("FAIL  4a_bytes: only $n/8 files byte-exact"); }

cp sd.img sdfmt.img; L=$(losetup -f --show -o $((8192*512)) sdfmt.img); mkfs.exfat -L NEWCARD $L >/dev/null; losetup -d $L
python3 -c "f=open('$W/sdfmt.img','r+b');f.seek(446+4);f.write(bytes([7]))"
cfg "disk 1 img=$W/sdfmt.img $READER
vol E disk=1 part=1 label=NEWCARD" c4b
run 4b_fat_to_exfat c4b 9 1 1 Y A "D:\\Rec4b" "" Q
n=$( (find "D:\\Rec4b" -type f ! -name '*.csv' -exec md5sum {} \; 2>/dev/null | awk '{sub(/^\\/, "", $1); print $1}' | sort -u) | comm -12 orig.sums - | wc -l)
expect 4b_fat_to_exfat "FAT32 card reformatted as exFAT: folders gone, photos/video/docx carved by signature: $n of 8 files byte-exact" "carved by signature" "carved/docx/" "Recovered [0-9]+ files"
# expected 6: the new exFAT metadata overwrites the head of one JPEG, and a .txt has no signature
[ "$n" -ge 6 ] || { FAIL=$((FAIL+1)); RESULTS+=("FAIL  4b_bytes: only $n/8 files byte-exact"); }

cfg "disk 5 img=$W/zero.img $STICK
vol E disk=5 part=1" c4c
run 4c_after_zero c4c 9 1 5 Y Q
expect 4c_after_zero "after a zero wipe nothing comes back, and the app says so" "Nothing recoverable found"

# ================================================================ 5  browse what is on a drive
cfg "disk 1 img=$W/sd.img $READER
vol E disk=1 part=1 label=CANON" c5a
run 5a_browse c5a B 1 R 3 "D:\\Rec5a" "" Q
expect 5a_browse "browse a card: folder summary, live files listed, copy one out" "8 files on the disk" "vol1_FAT32/DCIM/100CANON/ +6 files" "IMG_0003.JPG" "Recovered 1 files"

cfg "disk 2 img=$W/hdd.img $HDD" c5b
run 5b_browse_noletter c5b B 2 "" Q
expect 5b_browse_noletter "browse an NTFS HDD that Windows did not mount (no letter)" "No drive letter" "8 files on the disk" "thesis draft.docx"

cfg "disk 1 img=$W/sdraw.img $STICK
vol E disk=1 part=1" c5c
run 5c_browse_raw c5c B 1 Y "" Q
expect 5c_browse_raw "browse a stick whose volume shows as RAW (boot sector gone): deep scan finds the files" "RAW: Windows cannot read" "IMG_0005.JPG"

# ================================================================ 6  partitioning stays in Windows
cfg "disk 1 img=$W/sd.img $READER
vol E disk=1 part=1" c6
run 6_partition c6 P F E Q
expect 6_partition "P opens Disk Management, F the Windows Format dialog; no partition editor in the app" "\[sim\] mmc.exe diskmgmt.msc" "Windows Format dialog opened"

# ================================================================ 8  drive information
cfg "disk 1 img=$W/sd.img $STICK
vol E disk=1 part=1 label=CANON" c8a
run 8a_info_stick c8a I 1 Q
expect 8a_info_stick "thumb drive info: serial, firmware, PnP ID, USB VID:PID + controller, port, partitions" "Serial number +: AA00000000011345" "Firmware revision +: 8.07" "USB VID:PID +: 058F:6387  \(Alcor Micro\)" "USB port +: Port_#0003.Hub_#0001" "PnP device ID +: USBSTOR" "FAT32"
cfg "disk 2 img=$W/hdd.img $HDD
vol F disk=2 part=1 label=BACKUP" c8b
run 8b_info_hdd c8b I 2 Q
expect 8b_info_hdd "external HDD info: SMART counters and failure prediction" "Media type +: HDD, 5400 rpm" "Power-on hours +: 8123" "Head load/unload cycles +: 40211" "SMART failure predicted +: False" "USB VID:PID +: 1058:25A2  \(Western Digital\)"
run 8c_info_system c8b I 0 Q
expect 8c_info_system "internal NVMe (Windows disk) info is allowed, read-only" "Bus +: NVMe" "Wear +: 3 %" "Temperature +: 41 C"

# ================================================================ report
cd /; echo; printf '%s\n' "${RESULTS[@]}"; echo
echo "$PASS passed, $FAIL failed   (logs: $W)"
[ $FAIL = 0 ]

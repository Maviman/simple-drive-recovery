#!/bin/bash
# End-to-end test of the undelete engine (src/recover.rs) on synthetic disk images.
# Linux, run as root (loop devices + FUSE). Needs: rustc, python3, dosfstools, mtools,
# exfatprogs, exfat-fuse, ntfs-3g.   Usage: sudo tools/test_undelete.sh
set -e
REPO=$(cd "$(dirname "$0")/.." && pwd)
T=$(mktemp -d); cd "$T"
rustc -O --edition 2021 "$REPO/tools/undelete_harness.rs" -o uh
export MTOOLS_SKIP_CHECK=1
OFF=$((2048*512))

gen() { head -c $2 /dev/urandom > "$1"; }
mkdir -p src/DCIM/100CANON src/docs/deep/er
gen "src/DCIM/100CANON/IMG_0001.JPG" 300000
gen "src/DCIM/100CANON/IMG_0002.JPG" 1200000
gen "src/DCIM/100CANON/A very long file name with spaces.jpeg" 45000
gen "src/docs/report final v2.pdf" 70000
gen "src/docs/deep/er/notes.txt" 900
gen "src/docs/deep/er/tiny.bin" 10
gen "src/keep.txt" 5000
gen "src/video.mp4" 5000000
(cd src && find . -type f -exec md5sum {} \; | awk '{print $1}' | sort) > orig.sums

mbr() { python3 - "$1" "$2" <<'PY'
import sys, struct
f = open(sys.argv[1], 'r+b'); f.seek(0, 2); n = f.tell() // 512
f.seek(446); f.write(bytes([0, 0, 0, 0, int(sys.argv[2], 16), 0, 0, 0]) + struct.pack('<II', 2048, n - 2048) + b'\0' * 48)
f.seek(510); f.write(b'\x55\xaa')
PY
}
delete_set() { # $1 = mount dir
  rm "$1/DCIM/100CANON/IMG_0001.JPG" "$1/DCIM/100CANON/A very long file name with spaces.jpeg" "$1/video.mp4"; rm -r "$1/docs"; }

FAIL=0
check() { # image outdir expected [deep]
  rm -rf "$2"; ./uh "$1" "$2" $4 > "$2.log"
  (cd "$2" && find . -type f ! -name '*.csv' -exec md5sum {} \; | awk '{print $1}' | sort -u) > "$2.sums"
  local n; n=$(comm -12 orig.sums "$2.sums" | wc -l)
  if [ "$n" -ge "$3" ]; then echo "PASS $2: $n byte-exact (want $3)"; else echo "FAIL $2: $n byte-exact (want $3)"; FAIL=1; fi
}

fat_img() { # kind size [nodel]
  rm -f fat.img; truncate -s $2 fat.img; mbr fat.img 0c
  mkfs.vfat -F $1 --offset 2048 fat.img >/dev/null
  local M="fat.img@@$OFF"
  mmd -i $M ::DCIM ::DCIM/100CANON ::docs ::docs/deep ::docs/deep/er
  (cd src && find . -type f | sed 's#^\./##') | while read -r f; do mcopy -i $M "src/$f" "::$f"; done
  [ -n "$3" ] || { mdel -i $M "::DCIM/100CANON/IMG_0001.JPG" "::DCIM/100CANON/A very long file name with spaces.jpeg" ::video.mp4; mdeltree -i $M ::docs; }
}
for k in 12 16 32; do s=$([ $k = 12 ] && echo 12M || echo 128M); [ $k = 16 ] && s=64M
  fat_img $k $s; check fat.img fat$k 6
done
fat_img 32 128M nodel; mkfs.vfat -F 32 --offset 2048 fat.img >/dev/null; check fat.img fat32_formatted 6 deep
dd if=/dev/zero of=fat.img bs=512 count=1 conv=notrunc status=none; check fat.img fat32_no_mbr 6 deep

ex_img() { # [nodel]
  rm -f ex.img vol.img; truncate -s 256M ex.img; mbr ex.img 07; truncate -s 255M vol.img; mkfs.exfat vol.img >/dev/null
  mkdir -p m; local L; L=$(losetup -f --show vol.img); mount.exfat-fuse $L m
  cp -r src/* m/; [ -n "$1" ] || delete_set m; sync; umount m; losetup -d $L
  dd if=vol.img of=ex.img bs=1M seek=1 conv=notrunc status=none
}
quick_format_exfat() { # rewrite only what a quick format writes (boot region, FAT, bitmap, upcase, root)
  rm -f vol.img; truncate -s 255M vol.img; mkfs.exfat vol.img >/dev/null
  python3 - <<'PY'
import struct
v = open('vol.img', 'rb').read(1 << 20)
bps = 1 << v[108]; cs = bps << v[109]
end = struct.unpack_from('<I', v, 88)[0] * bps + (struct.unpack_from('<I', v, 96)[0] - 1) * cs
d = open('vol.img', 'rb').read(end); f = open('ex.img', 'r+b'); f.seek(1 << 20); f.write(d)
PY
}
ex_img; check ex.img exfat 6
ex_img nodel; quick_format_exfat; check ex.img exfat_formatted 6 deep

nt_img() { # [nodel]
  rm -f nt.img; truncate -s 256M nt.img; mbr nt.img 07
  local L; L=$(losetup -f --show -o $OFF nt.img); mkntfs -F -Q $L >/dev/null 2>&1
  mkdir -p m; ntfs-3g $L m; cp -r src/* m/; [ -n "$1" ] || delete_set m; sync; umount m; losetup -d $L
}
nt_img; check nt.img ntfs 6
nt_img nodel; L=$(losetup -f --show -o $OFF nt.img); mkntfs -F -Q $L >/dev/null 2>&1; losetup -d $L; check nt.img ntfs_formatted 8 deep
nt_img nodel; dd if=/dev/zero of=nt.img bs=512 count=1 conv=notrunc status=none; dd if=/dev/zero of=nt.img bs=512 count=1 seek=2048 conv=notrunc status=none
check nt.img ntfs_no_mbr_no_boot 8 deep

cd /; rm -rf "$T"
[ $FAIL = 0 ] && echo "ALL PASSED" || { echo "SOME FAILED"; exit 1; }

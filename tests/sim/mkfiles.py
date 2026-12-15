"""Writes test files with real container structure (so signature carving can find them):
camera-style JPEGs with an EXIF thumbnail, a DOCX (zip), an MP4, plus a plain text file."""
import os, sys, struct, random, zipfile, io
out = sys.argv[1]; random.seed(int(sys.argv[2]) if len(sys.argv) > 2 else 1)
def rnd(n):  # entropy-coded data: no bare 0xFF
    b = bytearray(os.urandom(n))
    return bytes(b).replace(b"\xff", b"\xff\x00")
def seg(m, body): return b"\xff" + bytes([m]) + struct.pack(">H", len(body) + 2) + body
def jpeg(n):
    thumb = b"\xff\xd8" + seg(0xDB, os.urandom(65)) + seg(0xDA, b"\x01\x01\x00\x00\x3f\x00") + rnd(3000) + b"\xff\xd9"
    exif = b"Exif\x00\x00II*\x00" + thumb
    return (b"\xff\xd8" + seg(0xE1, exif) + seg(0xDB, os.urandom(130)) + seg(0xC0, b"\x08\x0b\xb8\x0f\xa0\x03\x01\x22\x00\x02\x11\x01\x03\x11\x01")
            + seg(0xC4, os.urandom(400)) + seg(0xDA, b"\x03\x01\x00\x02\x11\x03\x11\x00\x3f\x00") + rnd(n) + b"\xff\xd9")
os.makedirs(f"{out}/DCIM/100CANON", exist_ok=True); os.makedirs(f"{out}/Documents", exist_ok=True)
for i in range(1, 6):
    open(f"{out}/DCIM/100CANON/IMG_000{i}.JPG", "wb").write(jpeg(150000 * i))
z = io.BytesIO()
with zipfile.ZipFile(z, "w", zipfile.ZIP_STORED) as zf:
    zf.writestr("[Content_Types].xml", "<Types/>"); zf.writestr("word/document.xml", "<w:document>" + "thesis " * 4000 + "</w:document>")
    zf.writestr("word/media/image1.bin", os.urandom(40000))
open(f"{out}/Documents/thesis draft.docx", "wb").write(z.getvalue())
mdat = os.urandom(900000)
open(f"{out}/DCIM/100CANON/MVI_0006.MP4", "wb").write(struct.pack(">I4s4sI8s", 24, b"ftyp", b"isom", 512, b"isomiso2")
    + struct.pack(">I4s", 8 + len(mdat), b"mdat") + mdat + struct.pack(">I4s", 8 + 2000, b"moov") + os.urandom(2000))
open(f"{out}/Documents/notes.txt", "w").write(f"DRIVEDOCTOR-MARKER-{os.getpid()}\n")

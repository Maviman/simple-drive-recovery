#!/bin/sh
# Regenerates the prebuilt resource objects that build.rs links into drivedoctor.exe.
# Needs Python 3 + Pillow and MinGW windres (e.g. apt install gcc-mingw-w64-x86-64).
set -e
cd "$(dirname "$0")"
python3 make_icon.py
x86_64-w64-mingw32-windres -i drivedoctor.rc -O coff -o drivedoctor-gnu.o   # GNU target (ld)
x86_64-w64-mingw32-windres -i drivedoctor.rc -O res  -o drivedoctor.res     # MSVC target (link.exe)

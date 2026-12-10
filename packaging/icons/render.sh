#!/usr/bin/env bash
# Regenerate Localith raster PNGs and Windows ICO.
#
# Usage:
#   packaging/icons/render.sh [--master <path-to-master.png>]
#
# When --master is provided, sizes 24..512 are downscaled cleanly from the
# high-resolution master PNG, and size 16 is rendered from the hand-simplified
# packaging/icons/localith-16.svg. Otherwise all sizes render from
# packaging/linux/localith.svg (byte-reproducible for packaging checks).
#
# Requires: ImageMagick (`magick`).
set -euo pipefail

resolve_dir() {
  ( unset CDPATH; cd -- "$1" && pwd -P )
}

script_dir="$(resolve_dir "$(dirname -- "$0")")"
repo_root="$(resolve_dir "$script_dir/../..")"

master_png=""
if [ "${1:-}" = "--master" ] && [ -n "${2:-}" ]; then
  master_png="$2"
fi

svg="$repo_root/packaging/linux/localith.svg"
svg16="$script_dir/localith-16.svg"
png_dir="$script_dir/png"
ico_out="$script_dir/localith.ico"

command -v magick >/dev/null 2>&1 || {
  echo "error: required tool not found: magick (ImageMagick)" >&2
  exit 1
}

[ -f "$svg" ] || {
  echo "error: SVG master not found: $svg" >&2
  exit 1
}

mkdir -p "$png_dir"

sizes=(16 24 32 48 64 128 256 512)
for size in "${sizes[@]}"; do
  out="$png_dir/localith-${size}.png"
  if [ "$size" -eq 16 ] && [ -f "$svg16" ]; then
    magick -background none -density 384 "$svg16" \
      -resize "16x16!" \
      -colorspace sRGB \
      -strip \
      -define png:exclude-chunk=date,time \
      -define png:color-type=6 \
      "PNG32:${out}"
  elif [ -n "$master_png" ]; then
    magick "$master_png" \
      -filter Lanczos \
      -resize "${size}x${size}!" \
      -colorspace sRGB \
      -strip \
      -define png:exclude-chunk=date,time \
      -define png:color-type=6 \
      "PNG32:${out}"
  else
    magick -background none -density 384 "$svg" \
      -resize "${size}x${size}!" \
      -colorspace sRGB \
      -strip \
      -define png:exclude-chunk=date,time \
      -define png:color-type=6 \
      "PNG32:${out}"
  fi
done

# Build Windows ICO with PNG-compressed entries (16, 24, 32, 48, 64, 128, 256).
python3 - "$png_dir" "$ico_out" <<'PY'
import struct, sys, os

png_dir, ico_out = sys.argv[1], sys.argv[2]
sizes = [16, 24, 32, 48, 64, 128, 256]
entries = []
for s in sizes:
    with open(os.path.join(png_dir, f"localith-{s}.png"), "rb") as f:
        entries.append((s, f.read()))

# ICONDIR: reserved(2)=0, type(2)=1 (ICO), count(2)
header = struct.pack("<HHH", 0, 1, len(entries))
offset = 6 + 16 * len(entries)
directory = bytearray()
payload = bytearray()
for s, data in entries:
    dim = 0 if s >= 256 else s
    # width, height, color_count, reserved, planes, bpp, size, offset
    directory += struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(data), offset)
    payload += data
    offset += len(data)

with open(ico_out, "wb") as f:
    f.write(header)
    f.write(directory)
    f.write(payload)
PY

echo "generated PNGs in $png_dir and ICO at $ico_out"

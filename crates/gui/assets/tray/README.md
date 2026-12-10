# System Tray Icon Assets

Pre-rasterized raw RGBA8 (`[r, g, b, a]` per pixel, sRGB, 8 bits per channel)
bitmaps embedded directly via `include_bytes!` so the GUI binary needs no
runtime PNG decoder and keeps idle RSS flat.

## Files

| File | Dimensions | Purpose |
|---|---|---|
| `localith-22.rgba` | 22×22 | Linux StatusNotifierItem 1× |
| `localith-24.rgba` | 24×24 | Linux StatusNotifierItem 1× |
| `localith-32.rgba` | 32×32 | Linux StatusNotifierItem 1× / Windows tray |
| `localith-44.rgba` | 44×44 | Linux StatusNotifierItem 2× HiDPI (22@2×) / macOS colour alert (22pt@2×) |
| `localith-48.rgba` | 48×48 | Linux StatusNotifierItem 2× HiDPI (24@2×) |
| `localith-64.rgba` | 64×64 | Linux StatusNotifierItem 2× HiDPI (32@2×) |
| `localith-template-44.rgba` | 44×44 | macOS menu bar monochrome template image (22pt@2× Retina) |
| `localith-template.svg` | 512×512 | Vector source for `localith-template-44.rgba` |

## Regeneration

Color bitmaps are downscaled with Lanczos filtering from the 2048px Localith
master PNG (matching `packaging/icons/render.sh --master`):

```sh
for size in 22 24 32 44 48 64; do
  magick "$MASTER_PNG" -filter Lanczos -resize "${size}x${size}!" \
    -colorspace sRGB -depth 8 "rgba:crates/gui/assets/tray/localith-${size}.rgba"
done

magick -background none -density 384 crates/gui/assets/tray/localith-template.svg \
  -resize 44x44! -colorspace sRGB -depth 8 \
  rgba:crates/gui/assets/tray/localith-template-44.rgba
```

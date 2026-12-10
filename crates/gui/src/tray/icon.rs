//! Platform-neutral system tray icon selection and status rendering.
//!
//! Uses pre-rasterized Localith app icons (`crates/gui/assets/tray/*.rgba`) so
//! the tray shows the brand mark across Linux (StatusNotifierItem multi-size +
//! HiDPI), Windows, and macOS (monochrome template image for idle/running,
//! colour alert badge on failure) without adding a runtime PNG decoder.
//!
//! Status readability across all three aggregate states:
//! - **Running** (any instance running or busy): full-colour app icon with a
//!   bottom-right Runtime Green badge (`#59A869`) framed by an Industrial Black
//!   cutout ring (`#17191C`). On macOS: full-opacity monochrome template glyph
//!   with a bottom-right solid indicator dot.
//! - **Stopped** (idle, no instance running or failed): desaturated and dimmed
//!   app icon with no badge. On macOS: dimmed (~45% alpha) monochrome template
//!   glyph. Changing saturation, opacity, and silhouette makes running vs
//!   stopped readable at a glance, including for colour-blind users.
//! - **Failed** (any instance failed): full-colour app icon with a bottom-right
//!   red alert badge (`#E06C75`) framed by an Industrial Black cutout ring. On
//!   macOS this switches off template mode so failures stand out in colour.

use localith_core::model::InstanceStatus;
use localith_core::service::InstanceView;

use super::aggregate_tray_status;

/// Standard and 2x HiDPI icon edges supplied to Linux StatusNotifierItem hosts.
pub const LINUX_TRAY_SIZES: &[u32] = &[22, 24, 32, 44, 48, 64];

/// Tray icon edge used on Windows (native 200% DPI, clean 2:1 downscale at 100%).
pub const WINDOWS_TRAY_SIZE: u32 = 32;

/// Tray icon edge used on macOS (22 pt at 2x Retina).
pub const MACOS_TRAY_SIZE: u32 = 44;

const ICON_22: &[u8] = include_bytes!("../../assets/tray/localith-22.rgba");
const ICON_24: &[u8] = include_bytes!("../../assets/tray/localith-24.rgba");
const ICON_32: &[u8] = include_bytes!("../../assets/tray/localith-32.rgba");
const ICON_44: &[u8] = include_bytes!("../../assets/tray/localith-44.rgba");
const ICON_48: &[u8] = include_bytes!("../../assets/tray/localith-48.rgba");
const ICON_64: &[u8] = include_bytes!("../../assets/tray/localith-64.rgba");
const TEMPLATE_44: &[u8] = include_bytes!("../../assets/tray/localith-template-44.rgba");

/// Industrial Black (`#17191C`) ring around corner status badges.
const BADGE_RING_RGBA: [u8; 4] = [0x17, 0x19, 0x1c, 0xff];

/// Runtime Green (`#59A869`) fill for the running status badge.
const BADGE_RUNNING_RGBA: [u8; 4] = [0x59, 0xa8, 0x69, 0xff];

/// Alert Red (`#E06C75`) fill for the failed status badge.
const BADGE_FAILED_RGBA: [u8; 4] = [0xe0, 0x6c, 0x75, 0xff];

/// Alpha multiplier (out of 255) for the dimmed idle colour tray icon (~62%).
const IDLE_COLOR_ALPHA_NUM: u16 = 158;

/// Luminance multiplier (out of 255) for the dimmed idle colour tray icon (~78%).
const IDLE_COLOR_LUMA_NUM: u16 = 200;

/// Alpha multiplier (out of 255) for the dimmed macOS idle template icon (~45%).
const IDLE_TEMPLATE_ALPHA_NUM: u16 = 115;

/// Visual variant of the aggregate system tray icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayIconVariant {
    /// At least one instance is running or transitioning.
    Running,
    /// No instance is running and none has failed.
    Stopped,
    /// At least one instance is in the failed state.
    Failed,
}

impl TrayIconVariant {
    /// Maps an aggregate [`InstanceStatus`] to its tray icon visual variant.
    pub fn from_status(status: InstanceStatus) -> Self {
        match status {
            InstanceStatus::Failed => Self::Failed,
            InstanceStatus::Running
            | InstanceStatus::Starting
            | InstanceStatus::Stopping
            | InstanceStatus::Provisioning
            | InstanceStatus::Initializing
            | InstanceStatus::Deleting => Self::Running,
            InstanceStatus::Stopped | _ => Self::Stopped,
        }
    }

    /// Computes the tray icon variant directly from live instance views.
    pub fn from_views(views: &[InstanceView]) -> Self {
        Self::from_status(aggregate_tray_status(views))
    }
}

/// One rasterized square tray icon in RGBA8 layout (`[r, g, b, a]` per pixel).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayPixmap {
    /// Edge length in pixels (`width == height == size`).
    pub size: u32,
    /// Pixel buffer of length `size * size * 4`.
    pub rgba: Vec<u8>,
}

impl TrayPixmap {
    /// Converts RGBA8 pixels to ARGB32 network byte order (`[a, r, g, b]`) for `ksni`.
    pub fn to_argb(&self) -> Vec<u8> {
        let mut argb = Vec::with_capacity(self.rgba.len());
        for px in self.rgba.chunks_exact(4) {
            argb.extend_from_slice(&[px[3], px[0], px[1], px[2]]);
        }
        argb
    }
}

/// Single tray icon payload for Windows and macOS (`tray-icon`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopTrayIcon {
    /// Edge length in pixels (`width == height == size`).
    pub size: u32,
    /// RGBA8 pixel buffer of length `size * size * 4`.
    pub rgba: Vec<u8>,
    /// Whether macOS should render this icon as an alpha-only template image.
    pub is_template: bool,
}

/// Returns the pre-rasterized full-colour Localith app icon for `size`.
///
/// Supports `22`, `24`, `32`, `44`, `48`, and `64`; any other size falls back
/// to nearest-neighbour scaling from the 64×64 base so callers never panic.
pub fn base_app_icon_rgba(size: u32) -> Vec<u8> {
    match size {
        22 => ICON_22.to_vec(),
        24 => ICON_24.to_vec(),
        32 => ICON_32.to_vec(),
        44 => ICON_44.to_vec(),
        48 => ICON_48.to_vec(),
        64 => ICON_64.to_vec(),
        other => scale_rgba_nearest(ICON_64, 64, other),
    }
}

/// Renders the colour tray icon for `status` at `size`×`size` in RGBA8.
pub fn tray_icon_rgba(status: InstanceStatus, size: u32) -> Vec<u8> {
    let mut rgba = base_app_icon_rgba(size);
    match TrayIconVariant::from_status(status) {
        TrayIconVariant::Running => {
            paint_corner_badge(&mut rgba, size, BADGE_RUNNING_RGBA, BADGE_RING_RGBA);
        }
        TrayIconVariant::Failed => {
            paint_corner_badge(&mut rgba, size, BADGE_FAILED_RGBA, BADGE_RING_RGBA);
        }
        TrayIconVariant::Stopped => {
            desaturate_and_dim(&mut rgba);
        }
    }
    rgba
}

/// Returns the full multi-resolution (1× and 2× HiDPI) icon set for Linux SNI.
pub fn linux_tray_pixmaps(status: InstanceStatus) -> Vec<TrayPixmap> {
    LINUX_TRAY_SIZES
        .iter()
        .map(|&size| TrayPixmap {
            size,
            rgba: tray_icon_rgba(status, size),
        })
        .collect()
}

/// Returns the Windows tray icon (`32×32`, full-colour + badge or dimmed idle).
pub fn windows_tray_icon(status: InstanceStatus) -> DesktopTrayIcon {
    DesktopTrayIcon {
        size: WINDOWS_TRAY_SIZE,
        rgba: tray_icon_rgba(status, WINDOWS_TRAY_SIZE),
        is_template: false,
    }
}

/// Returns the macOS tray icon (`44×44`, 22 pt @2× Retina).
///
/// Uses a monochrome template image for `Running` (full opacity + corner dot)
/// and `Stopped` (dimmed alpha, no dot), and switches to the colour icon with
/// a red badge for `Failed` so errors remain visible in the menu bar.
pub fn macos_tray_icon(status: InstanceStatus) -> DesktopTrayIcon {
    match TrayIconVariant::from_status(status) {
        TrayIconVariant::Running => {
            let mut rgba = TEMPLATE_44.to_vec();
            paint_template_dot(&mut rgba, MACOS_TRAY_SIZE);
            DesktopTrayIcon {
                size: MACOS_TRAY_SIZE,
                rgba,
                is_template: true,
            }
        }
        TrayIconVariant::Stopped => {
            let mut rgba = TEMPLATE_44.to_vec();
            scale_alpha(&mut rgba, IDLE_TEMPLATE_ALPHA_NUM);
            DesktopTrayIcon {
                size: MACOS_TRAY_SIZE,
                rgba,
                is_template: true,
            }
        }
        TrayIconVariant::Failed => DesktopTrayIcon {
            size: MACOS_TRAY_SIZE,
            rgba: tray_icon_rgba(InstanceStatus::Failed, MACOS_TRAY_SIZE),
            is_template: false,
        },
    }
}

/// Selects the desktop (`tray-icon`) payload for either macOS or Windows.
pub fn desktop_tray_icon(status: InstanceStatus, is_macos: bool) -> DesktopTrayIcon {
    if is_macos {
        macos_tray_icon(status)
    } else {
        windows_tray_icon(status)
    }
}

/// Converts every pixel to dimmed Rec. 601 grayscale with reduced opacity.
fn desaturate_and_dim(rgba: &mut [u8]) {
    for px in rgba.chunks_exact_mut(4) {
        let r = u16::from(px[0]);
        let g = u16::from(px[1]);
        let b = u16::from(px[2]);
        let a = u16::from(px[3]);
        let luma = (77 * r + 150 * g + 29 * b) >> 8;
        let dimmed = ((luma * IDLE_COLOR_LUMA_NUM) >> 8) as u8;
        px[0] = dimmed;
        px[1] = dimmed;
        px[2] = dimmed;
        px[3] = ((a * IDLE_COLOR_ALPHA_NUM) >> 8) as u8;
    }
}

/// Scales only the alpha channel (used for dimmed macOS template images).
fn scale_alpha(rgba: &mut [u8], num: u16) {
    for px in rgba.chunks_exact_mut(4) {
        px[3] = ((u16::from(px[3]) * num) >> 8) as u8;
    }
}

/// Geometry of the bottom-right corner status badge for a `size`×`size` icon.
pub(crate) struct BadgeGeometry {
    pub cx: f32,
    pub cy: f32,
    pub inner_radius: f32,
    pub outer_radius: f32,
}

/// Computes anti-aliased bottom-right badge bounds inside a `size`×`size` icon.
pub(crate) fn badge_geometry(size: u32) -> BadgeGeometry {
    let s = size as f32;
    let inner_radius = (s * 0.155).max(3.0);
    let ring = (s * 0.045).max(1.0);
    let outer_radius = inner_radius + ring;
    let center = s - outer_radius - 0.5;
    BadgeGeometry {
        cx: center,
        cy: center,
        inner_radius,
        outer_radius,
    }
}

/// Paints a circular status badge with a dark cutout ring in the bottom-right corner.
fn paint_corner_badge(rgba: &mut [u8], size: u32, fill: [u8; 4], ring: [u8; 4]) {
    let g = badge_geometry(size);
    for y in 0..size {
        for x in 0..size {
            let dist = ((x as f32 + 0.5 - g.cx).hypot(y as f32 + 0.5 - g.cy)).max(0.0);
            if dist >= g.outer_radius + 0.75 {
                continue;
            }
            let idx = ((y * size + x) * 4) as usize;
            let dst = [rgba[idx], rgba[idx + 1], rgba[idx + 2], rgba[idx + 3]];
            let ring_cov = coverage(dist, g.outer_radius);
            let fill_cov = coverage(dist, g.inner_radius);
            let with_ring = blend_over(dst, ring, ring_cov);
            let final_px = blend_over(with_ring, fill, fill_cov);
            rgba[idx..idx + 4].copy_from_slice(&final_px);
        }
    }
}

/// Paints a solid monochrome indicator dot with a transparent halo on a template icon.
fn paint_template_dot(rgba: &mut [u8], size: u32) {
    let g = badge_geometry(size);
    for y in 0..size {
        for x in 0..size {
            let dist = (x as f32 + 0.5 - g.cx).hypot(y as f32 + 0.5 - g.cy);
            if dist >= g.outer_radius + 0.75 {
                continue;
            }
            let idx = ((y * size + x) * 4) as usize;
            let halo_cov = coverage(dist, g.outer_radius);
            let dot_cov = coverage(dist, g.inner_radius);
            // Cut away the underlying glyph inside the halo, then draw the dot.
            let cleared_alpha = (f32::from(rgba[idx + 3]) * (1.0 - halo_cov)).round() as u8;
            let dot_alpha = (255.0 * dot_cov).round() as u8;
            let final_alpha = cleared_alpha.max(dot_alpha);
            rgba[idx..idx + 4].copy_from_slice(&[0, 0, 0, final_alpha]);
        }
    }
}

/// Smooth 1-pixel anti-aliased disc coverage in `[0.0, 1.0]`.
fn coverage(dist: f32, radius: f32) -> f32 {
    (radius + 0.5 - dist).clamp(0.0, 1.0)
}

/// Porter-Duff source-over composite of `src` (scaled by `cov`) onto `dst`.
fn blend_over(dst: [u8; 4], src: [u8; 4], cov: f32) -> [u8; 4] {
    if cov <= 0.0 {
        return dst;
    }
    let sa = (f32::from(src[3]) / 255.0) * cov;
    let da = f32::from(dst[3]) / 255.0;
    let out_a = sa + da * (1.0 - sa);
    if out_a <= 0.0 {
        return [0, 0, 0, 0];
    }
    let blend = |sc: u8, dc: u8| -> u8 {
        let v = (f32::from(sc) * sa + f32::from(dc) * da * (1.0 - sa)) / out_a;
        v.round().clamp(0.0, 255.0) as u8
    };
    [
        blend(src[0], dst[0]),
        blend(src[1], dst[1]),
        blend(src[2], dst[2]),
        (out_a * 255.0).round().clamp(0.0, 255.0) as u8,
    ]
}

/// Nearest-neighbour fallback scaler for non-standard icon sizes.
fn scale_rgba_nearest(src: &[u8], src_size: u32, dst_size: u32) -> Vec<u8> {
    if dst_size == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity((dst_size * dst_size * 4) as usize);
    for y in 0..dst_size {
        let sy = (y * src_size) / dst_size;
        for x in 0..dst_size {
            let sx = (x * src_size) / dst_size;
            let idx = ((sy * src_size + sx) * 4) as usize;
            out.extend_from_slice(&src[idx..idx + 4]);
        }
    }
    out
}

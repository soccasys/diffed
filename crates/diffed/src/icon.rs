use std::sync::{Arc, OnceLock};

use gpui::RenderImage;
use image::{Frame, RgbaImage};
use smallvec::SmallVec;

/// Canonical cross-platform application identifier (Wayland `app_id`, X11 `WM_CLASS`,
/// macOS `CFBundleIdentifier`, and Windows `AppUserModelId`).
pub const APP_ID: &str = "com.soccasys.diffed";

/// Human-readable application display name.
pub const APP_NAME: &str = "Diffed";

/// Tight-framed 128×128 RGBA PNG embedded for the in-app titlebar badge and X11 `_NET_WM_ICON`.
const APP_ICON_PNG: &[u8] = include_bytes!("../assets/icons/diffed-128.png");

/// Apple HIG-padded 256×256 RGBA PNG embedded on macOS so bare CLI / `cargo run`
/// launches display the Dock icon even outside a `Diffed.app` bundle.
#[cfg(target_os = "macos")]
const MACOS_DOCK_ICON_PNG: &[u8] = include_bytes!("../assets/icons/diffed-macos-256.png");

/// Decodes the embedded Diffed icon into a straight-RGBA `RgbaImage` suitable for
/// `gpui::WindowOptions::icon` (X11 `_NET_WM_ICON`).
pub fn window_icon_rgba() -> Option<Arc<RgbaImage>> {
    static CACHE: OnceLock<Option<Arc<RgbaImage>>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            image::load_from_memory(APP_ICON_PNG)
                .ok()
                .map(|img| Arc::new(img.to_rgba8()))
        })
        .clone()
}

/// Decodes the embedded Diffed icon into a straight-BGRA GPUI `RenderImage` for
/// the unified header brand badge.
pub fn titlebar_icon_image() -> Option<Arc<RenderImage>> {
    static CACHE: OnceLock<Option<Arc<RenderImage>>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            image::load_from_memory(APP_ICON_PNG).ok().map(|dyn_img| {
                let mut bgra = dyn_img.to_rgba8();
                for px_bytes in bgra.as_chunks_mut::<4>().0 {
                    px_bytes.swap(0, 2);
                }
                let frame = Frame::new(bgra);
                Arc::new(RenderImage::new(SmallVec::from_const([frame])))
            })
        })
        .clone()
}

/// Sets the macOS runtime Dock icon via `NSApplication::setApplicationIconImage:`
/// so launching the bare binary from a terminal or `cargo run` displays Diffed's icon.
#[cfg(target_os = "macos")]
pub fn apply_macos_dock_icon() {
    use objc2::{AnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;

    if let Some(mtm) = MainThreadMarker::new() {
        let data = NSData::with_bytes(MACOS_DOCK_ICON_PNG);
        if let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) {
            let app = NSApplication::sharedApplication(mtm);
            unsafe {
                app.setApplicationIconImage(Some(&image));
            }
        }
    }
}

/// No-op on non-macOS platforms (Windows loads Win32 resource ID `1` automatically;
/// Linux uses `WindowOptions::icon` on X11 and `WindowOptions::app_id` + `.desktop` on Wayland).
#[cfg(not(target_os = "macos"))]
pub fn apply_macos_dock_icon() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_app_icons_decode_cleanly() {
        let rgba = window_icon_rgba().expect("embedded diffed-128.png should decode");
        assert_eq!(rgba.dimensions(), (128, 128));
        // Outer corner must be fully transparent (zero residue).
        assert_eq!(rgba.get_pixel(0, 0).0[3], 0);
        // Center pixel inside the icon badge must be opaque.
        assert_eq!(rgba.get_pixel(64, 64).0[3], 255);

        assert!(titlebar_icon_image().is_some());
    }

    #[test]
    fn platform_icon_containers_and_metadata_are_valid() {
        let crate_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let repo_root = crate_dir
            .parent()
            .and_then(|p| p.parent())
            .expect("workspace root");

        let ico = std::fs::read(crate_dir.join("assets/icons/diffed.ico"))
            .expect("diffed.ico exists");
        assert!(ico.len() > 22);
        assert_eq!(&ico[0..4], &[0, 0, 1, 0]);
        let ico_count = u16::from_le_bytes([ico[4], ico[5]]);
        assert!(ico_count >= 5, "expected multi-size .ico, got {ico_count}");

        let icns = std::fs::read(crate_dir.join("assets/icons/diffed.icns"))
            .expect("diffed.icns exists");
        assert!(icns.len() > 16);
        assert_eq!(&icns[0..4], b"icns");
        let declared_len = u32::from_be_bytes([icns[4], icns[5], icns[6], icns[7]]) as usize;
        assert_eq!(declared_len, icns.len());

        let desktop = std::fs::read_to_string(repo_root.join("assets/linux/com.soccasys.diffed.desktop"))
            .expect(".desktop exists");
        assert!(desktop.contains(&format!("Icon={APP_ID}")));
        assert!(desktop.contains(&format!("StartupWMClass={APP_ID}")));

        let plist = std::fs::read_to_string(repo_root.join("assets/macos/Info.plist"))
            .expect("Info.plist exists");
        assert!(plist.contains(APP_ID));
        assert!(plist.contains("diffed.icns"));
    }
}

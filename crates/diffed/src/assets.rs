use std::borrow::Cow;

use gpui::{App, AssetSource, Result, SharedString};

/// Bundled open-licensed monospace font family name registered at startup.
pub const MONO_FONT_FAMILY: &str = "Liberation Mono";

const LIBERATION_MONO_REGULAR: &[u8] =
    include_bytes!("../assets/fonts/LiberationMono-Regular.ttf");
const LIBERATION_MONO_BOLD: &[u8] = include_bytes!("../assets/fonts/LiberationMono-Bold.ttf");

/// Embedded GPUI asset source serving the bundled Liberation Mono font.
pub struct DiffedAssets;

impl AssetSource for DiffedAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        match path {
            "fonts/LiberationMono-Regular.ttf" => Ok(Some(Cow::Borrowed(LIBERATION_MONO_REGULAR))),
            "fonts/LiberationMono-Bold.ttf" => Ok(Some(Cow::Borrowed(LIBERATION_MONO_BOLD))),
            _ => Ok(None),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        if path.is_empty() || path == "fonts" {
            Ok(vec![
                "fonts/LiberationMono-Regular.ttf".into(),
                "fonts/LiberationMono-Bold.ttf".into(),
            ])
        } else {
            Ok(Vec::new())
        }
    }
}

/// Registers the bundled monospace fonts with GPUI's text system so line metrics
/// remain identical across Linux, macOS, and Windows.
pub fn register_bundled_fonts(cx: &App) {
    let _ = cx.text_system().add_fonts(vec![
        Cow::Borrowed(LIBERATION_MONO_REGULAR),
        Cow::Borrowed(LIBERATION_MONO_BOLD),
    ]);
}

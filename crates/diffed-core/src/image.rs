use std::fmt;

use crate::diff::is_likely_binary;
use crate::types::{DiffOptions, RelPath};

/// Minimum zoom multiplier (5%).
pub const MIN_IMAGE_ZOOM: f32 = 0.05;
/// Maximum zoom multiplier (3200%).
pub const MAX_IMAGE_ZOOM: f32 = 32.0;
/// Multiplicative step applied by zoom in / zoom out actions.
pub const IMAGE_ZOOM_STEP: f32 = 1.25;
/// Default padding around each side-by-side image pane when computing Fit scale (in logical px).
pub const IMAGE_PANE_PADDING: f32 = 24.0;

/// Supported image formats rendered natively by `diffed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageFormatKind {
    Png,
    Jpeg,
    Webp,
    Gif,
    Svg,
    Bmp,
    Tiff,
    Ico,
    Pnm,
}

impl ImageFormatKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Png => "PNG",
            Self::Jpeg => "JPEG",
            Self::Webp => "WebP",
            Self::Gif => "GIF",
            Self::Svg => "SVG",
            Self::Bmp => "BMP",
            Self::Tiff => "TIFF",
            Self::Ico => "ICO",
            Self::Pnm => "PNM",
        }
    }

    pub const fn is_svg(self) -> bool {
        matches!(self, Self::Svg)
    }
}

/// Natural pixel dimensions of an image (`width × height`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ImageDimensions {
    pub width: u32,
    pub height: u32,
}

impl ImageDimensions {
    pub const fn new(width: u32, height: u32) -> Option<Self> {
        if width == 0 || height == 0 {
            None
        } else {
            Some(Self { width, height })
        }
    }

    pub const fn pixel_count(self) -> u64 {
        (self.width as u64) * (self.height as u64)
    }
}

impl fmt::Display for ImageDimensions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}×{}", self.width, self.height)
    }
}

/// Metadata and raw encoded payload for one valid image side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageSideData {
    pub format: ImageFormatKind,
    pub bytes: Vec<u8>,
    pub byte_len: usize,
    pub dimensions: Option<ImageDimensions>,
}

/// One side (Before or After) of a side-by-side image diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageSide {
    /// Side does not exist (newly added or deleted image).
    Missing,
    /// Recognized image payload ready for off-thread rasterization.
    Image(ImageSideData),
    /// Non-image or malformed payload on one side while the opposite side is an image.
    Invalid { byte_len: usize, reason: String },
}

impl ImageSide {
    pub fn byte_len(&self) -> Option<usize> {
        match self {
            Self::Missing => None,
            Self::Image(data) => Some(data.byte_len),
            Self::Invalid { byte_len, .. } => Some(*byte_len),
        }
    }

    pub fn dimensions(&self) -> Option<ImageDimensions> {
        match self {
            Self::Image(data) => data.dimensions,
            Self::Missing | Self::Invalid { .. } => None,
        }
    }

    pub fn format(&self) -> Option<ImageFormatKind> {
        match self {
            Self::Image(data) => Some(data.format),
            Self::Missing | Self::Invalid { .. } => None,
        }
    }
}

/// Complete image diff payload produced by `diffed-core`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageDiffData {
    pub left: ImageSide,
    pub right: ImageSide,
    pub identical: bool,
    /// True when at least one side is SVG (or the file has `.svg` extension),
    /// enabling the 1-click Image / Source toggle in the UI.
    pub is_svg: bool,
}

/// Result of classifying a file pair for image diffing.
#[derive(Debug, Clone)]
pub enum ImagePairClassification {
    /// Neither side is a supported image format.
    NotImage,
    /// File is an SVG and the caller requested XML Source diff mode.
    SvgPreferSource,
    /// Image exceeds safety byte or pixel/dimension limits (`NFR-5`).
    TooLarge {
        left_bytes: usize,
        right_bytes: usize,
        limit_bytes: usize,
        reason: String,
    },
    /// Valid side-by-side image diff payload.
    Image(ImageDiffData),
}

/// Transparency backdrop behind rendered images.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ImageBackdrop {
    #[default]
    Checkerboard,
    Dark,
    Light,
}

impl ImageBackdrop {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Checkerboard => "Check",
            Self::Dark => "Dark",
            Self::Light => "Light",
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Checkerboard => Self::Dark,
            Self::Dark => Self::Light,
            Self::Light => Self::Checkerboard,
        }
    }
}

/// Synchronized zoom mode shared across both image panes.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum ImageZoomMode {
    /// Automatically scale both panes using one shared proportional scale derived from
    /// the larger width and height across both sides (capped at `<= 1.0` so tiny icons
    /// are not blurred by upscaling).
    #[default]
    Fit,
    /// Explicit shared zoom factor (`1.0` = 100% / 1:1 native pixels).
    Custom(f32),
}

/// Synchronized viewport state (zoom, pan, transparency backdrop) shared by left & right panes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImageViewportState {
    pub zoom: ImageZoomMode,
    pub pan_x: f32,
    pub pan_y: f32,
    pub backdrop: ImageBackdrop,
}

impl Default for ImageViewportState {
    fn default() -> Self {
        Self {
            zoom: ImageZoomMode::Fit,
            pan_x: 0.0,
            pan_y: 0.0,
            backdrop: ImageBackdrop::Checkerboard,
        }
    }
}

impl ImageViewportState {
    /// Resets zoom to Fit and centers pan while preserving the user's backdrop choice.
    pub fn reset_for_new_file(&mut self) {
        self.zoom = ImageZoomMode::Fit;
        self.pan_x = 0.0;
        self.pan_y = 0.0;
    }

    /// Sets Fit mode and resets pan to center.
    pub fn set_fit(&mut self) {
        self.zoom = ImageZoomMode::Fit;
        self.pan_x = 0.0;
        self.pan_y = 0.0;
    }

    /// Sets 100% (1:1) native pixel scale and resets pan to center.
    pub fn set_actual_size(&mut self) {
        self.zoom = ImageZoomMode::Custom(1.0);
        self.pan_x = 0.0;
        self.pan_y = 0.0;
    }

    /// Toggles between Fit and 100% actual size.
    pub fn toggle_fit_or_actual(&mut self) {
        match self.zoom {
            ImageZoomMode::Fit => self.set_actual_size(),
            ImageZoomMode::Custom(_) => self.set_fit(),
        }
    }

    /// Zooms smoothly from the current effective scale by `factor`.
    pub fn zoom_by(&mut self, factor: f32, current_effective_scale: f32) {
        if !factor.is_finite() || factor <= 0.0 {
            return;
        }
        let base = match self.zoom {
            ImageZoomMode::Custom(z) => z,
            ImageZoomMode::Fit => {
                if current_effective_scale.is_finite() && current_effective_scale > 0.0 {
                    current_effective_scale
                } else {
                    1.0
                }
            }
        };
        let next = (base * factor).clamp(MIN_IMAGE_ZOOM, MAX_IMAGE_ZOOM);
        let ratio = next / base.max(MIN_IMAGE_ZOOM);
        self.zoom = ImageZoomMode::Custom(next);
        self.pan_x *= ratio;
        self.pan_y *= ratio;
    }

    pub fn zoom_in(&mut self, current_effective_scale: f32) {
        self.zoom_by(IMAGE_ZOOM_STEP, current_effective_scale);
    }

    pub fn zoom_out(&mut self, current_effective_scale: f32) {
        self.zoom_by(1.0 / IMAGE_ZOOM_STEP, current_effective_scale);
    }

    pub fn cycle_backdrop(&mut self) {
        self.backdrop = self.backdrop.next();
    }

    /// Computes the active scale shared identically across Before and After panes.
    pub fn effective_scale(
        &self,
        left_dims: Option<ImageDimensions>,
        right_dims: Option<ImageDimensions>,
        pane_width: f32,
        pane_height: f32,
        padding: f32,
    ) -> f32 {
        match self.zoom {
            ImageZoomMode::Fit => {
                compute_shared_fit_scale(left_dims, right_dims, pane_width, pane_height, padding)
            }
            ImageZoomMode::Custom(z) => z.clamp(MIN_IMAGE_ZOOM, MAX_IMAGE_ZOOM),
        }
    }

    /// Computes clamped `(pan_x, pan_y)` shared across both panes so neither side can be lost
    /// completely off-screen while still allowing full inspection of edges when zoomed in.
    pub fn clamped_pan(
        &self,
        left_dims: Option<ImageDimensions>,
        right_dims: Option<ImageDimensions>,
        pane_width: f32,
        pane_height: f32,
        padding: f32,
    ) -> (f32, f32) {
        let Some((ref_w, ref_h)) = shared_reference_dimensions(left_dims, right_dims) else {
            return (0.0, 0.0);
        };
        let scale = self.effective_scale(left_dims, right_dims, pane_width, pane_height, padding);
        let disp_w = (ref_w as f32) * scale;
        let disp_h = (ref_h as f32) * scale;
        let avail_w = (pane_width - 2.0 * padding).max(1.0);
        let avail_h = (pane_height - 2.0 * padding).max(1.0);

        let max_x = ((disp_w - avail_w) * 0.5).max(0.0);
        let max_y = ((disp_h - avail_h) * 0.5).max(0.0);
        (self.pan_x.clamp(-max_x, max_x), self.pan_y.clamp(-max_y, max_y))
    }

    /// Applies a relative `(dx, dy)` pan delta and clamps immediately against the viewport bounds.
    pub fn pan_by(
        &mut self,
        delta: (f32, f32),
        left_dims: Option<ImageDimensions>,
        right_dims: Option<ImageDimensions>,
        pane_size: (f32, f32),
        padding: f32,
    ) {
        self.pan_x += delta.0;
        self.pan_y += delta.1;
        let (cx, cy) = self.clamped_pan(left_dims, right_dims, pane_size.0, pane_size.1, padding);
        self.pan_x = cx;
        self.pan_y = cy;
    }
}

/// Returns `(max_width, max_height)` across whichever sides have known dimensions.
pub fn shared_reference_dimensions(
    left_dims: Option<ImageDimensions>,
    right_dims: Option<ImageDimensions>,
) -> Option<(u32, u32)> {
    match (left_dims, right_dims) {
        (Some(l), Some(r)) => Some((l.width.max(r.width), l.height.max(r.height))),
        (Some(l), None) => Some((l.width, l.height)),
        (None, Some(r)) => Some((r.width, r.height)),
        (None, None) => None,
    }
}

/// Computes one shared Fit scale for both Before and After panes so dimension changes between
/// images remain proportionally visible (`scale <= 1.0`, never upscaling small icons in Fit mode).
pub fn compute_shared_fit_scale(
    left_dims: Option<ImageDimensions>,
    right_dims: Option<ImageDimensions>,
    pane_width: f32,
    pane_height: f32,
    padding: f32,
) -> f32 {
    let Some((ref_w, ref_h)) = shared_reference_dimensions(left_dims, right_dims) else {
        return 1.0;
    };
    if pane_width <= 0.0 || pane_height <= 0.0 {
        return 1.0;
    }
    let avail_w = (pane_width - 2.0 * padding).max(1.0);
    let avail_h = (pane_height - 2.0 * padding).max(1.0);
    let sx = avail_w / (ref_w as f32);
    let sy = avail_h / (ref_h as f32);
    sx.min(sy).min(1.0).clamp(MIN_IMAGE_ZOOM, MAX_IMAGE_ZOOM)
}

/// Detects whether `bytes` (optionally aided by `path` extension) represents a supported image.
///
/// Raster formats are detected primarily by magic bytes so extensionless temporary files
/// (such as `git difftool` temp paths) are recognized reliably. Ambiguous ASCII headers
/// (`BM`, `P1`..`P6`) apply extra structural/extension guards so ordinary text is never
/// misclassified as an image.
pub fn detect_image_format(bytes: &[u8], path: Option<&RelPath>) -> Option<ImageFormatKind> {
    if bytes.is_empty() {
        return None;
    }

    // PNG: 8-byte signature
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some(ImageFormatKind::Png);
    }

    // JPEG: SOI + marker prefix
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some(ImageFormatKind::Jpeg);
    }

    // GIF87a / GIF89a
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some(ImageFormatKind::Gif);
    }

    // WebP: RIFF....WEBP
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(ImageFormatKind::Webp);
    }

    // TIFF: little-endian (II*\0) or big-endian (MM\0*)
    if bytes.len() >= 4
        && ((bytes[0] == b'I' && bytes[1] == b'I' && bytes[2] == 42 && bytes[3] == 0)
            || (bytes[0] == b'M' && bytes[1] == b'M' && bytes[2] == 0 && bytes[3] == 42))
    {
        return Some(ImageFormatKind::Tiff);
    }

    // ICO: reserved=0, type=1, count>=1, plus at least one 16-byte directory entry (6+16=22)
    if bytes.len() >= 22 && &bytes[..4] == b"\x00\x00\x01\x00" {
        let count = u16::from_le_bytes([bytes[4], bytes[5]]);
        if count > 0 {
            return Some(ImageFormatKind::Ico);
        }
    }

    // BMP: 'BM' + valid DIB header size + binary NUL guard so text starting with "BM" isn't matched
    if bytes.len() >= 26 && &bytes[..2] == b"BM" && is_likely_binary(bytes) {
        let dib_size = u32::from_le_bytes([bytes[14], bytes[15], bytes[16], bytes[17]]);
        if matches!(dib_size, 12 | 40 | 52 | 56 | 64 | 108 | 124) {
            return Some(ImageFormatKind::Bmp);
        }
    }

    let ext = path
        .and_then(|p| p.extension())
        .map(|e| e.to_ascii_lowercase());

    // PNM (P1..P6): require matching extension to avoid false positives on plain text.
    if matches!(ext.as_deref(), Some("pbm" | "pgm" | "ppm" | "pnm"))
        && bytes.len() >= 3
        && bytes[0] == b'P'
        && (b'1'..=b'6').contains(&bytes[1])
        && bytes[2].is_ascii_whitespace()
    {
        return Some(ImageFormatKind::Pnm);
    }

    // SVG: UTF-8/ASCII XML starting with `<svg` (optionally after BOM, XML prolog, DOCTYPE, comments).
    if looks_like_svg(bytes, ext.as_deref() == Some("svg")) {
        return Some(ImageFormatKind::Svg);
    }

    None
}

/// Returns true if the given path or either byte buffer represents an SVG image pair,
/// allowing the UI to expose the Image / Source toggle in both modes.
pub fn is_svg_pair(
    path: Option<&RelPath>,
    left_bytes: Option<&[u8]>,
    right_bytes: Option<&[u8]>,
) -> bool {
    let left_fmt = left_bytes.and_then(|b| detect_image_format(b, path));
    let right_fmt = right_bytes.and_then(|b| detect_image_format(b, path));
    matches!(left_fmt, Some(ImageFormatKind::Svg)) || matches!(right_fmt, Some(ImageFormatKind::Svg))
}

/// Probes natural image dimensions without decoding full pixel buffers.
pub fn probe_image_dimensions(format: ImageFormatKind, bytes: &[u8]) -> Option<ImageDimensions> {
    if format == ImageFormatKind::Svg {
        return probe_svg_dimensions(bytes);
    }
    let size = imagesize::blob_size(bytes).ok()?;
    let width = u32::try_from(size.width).ok()?;
    let height = u32::try_from(size.height).ok()?;
    ImageDimensions::new(width, height)
}

/// Classifies an optional left/right byte pair for image diffing, applying size and
/// decompression-bomb dimension guardrails (`NFR-5`, Core Invariant 6).
pub fn classify_image_pair(
    path: Option<&RelPath>,
    left_bytes: Option<&[u8]>,
    right_bytes: Option<&[u8]>,
    options: &DiffOptions,
) -> ImagePairClassification {
    let left_fmt = left_bytes.and_then(|b| detect_image_format(b, path));
    let right_fmt = right_bytes.and_then(|b| detect_image_format(b, path));

    if left_fmt.is_none() && right_fmt.is_none() {
        return ImagePairClassification::NotImage;
    }

    let is_svg = matches!(left_fmt, Some(ImageFormatKind::Svg))
        || matches!(right_fmt, Some(ImageFormatKind::Svg));

    if is_svg && !options.prefer_image_view {
        return ImagePairClassification::SvgPreferSource;
    }

    let left_len = left_bytes.map_or(0, |b| b.len());
    let right_len = right_bytes.map_or(0, |b| b.len());

    // Raw byte-size guardrail unless user explicitly opted in (`NFR-5`).
    if !options.force_large
        && (left_len > options.max_image_bytes || right_len > options.max_image_bytes)
    {
        return ImagePairClassification::TooLarge {
            left_bytes: left_len,
            right_bytes: right_len,
            limit_bytes: options.max_image_bytes,
            reason: format!(
                "Image exceeds safety byte limit ({} MiB)",
                options.max_image_bytes / (1024 * 1024)
            ),
        };
    }

    let left_dims = left_fmt.and_then(|fmt| probe_image_dimensions(fmt, left_bytes?));
    let right_dims = right_fmt.and_then(|fmt| probe_image_dimensions(fmt, right_bytes?));

    // Pixel-count / dimension guardrail protecting against decompression bombs before decoding.
    if !options.force_large {
        for dims in [left_dims, right_dims].into_iter().flatten() {
            if dims.width > options.max_image_dimension
                || dims.height > options.max_image_dimension
                || dims.pixel_count() > options.max_image_pixels
            {
                return ImagePairClassification::TooLarge {
                    left_bytes: left_len,
                    right_bytes: right_len,
                    limit_bytes: options.max_image_bytes,
                    reason: format!(
                        "Image dimensions {} exceed safety limit (max {} px / {:.0} MP)",
                        dims,
                        options.max_image_dimension,
                        options.max_image_pixels as f64 / 1_000_000.0
                    ),
                };
            }
        }
    }

    let left = build_image_side(left_bytes, left_fmt, left_dims);
    let right = build_image_side(right_bytes, right_fmt, right_dims);
    let identical = left_bytes == right_bytes;

    ImagePairClassification::Image(ImageDiffData {
        left,
        right,
        identical,
        is_svg,
    })
}

fn build_image_side(
    bytes: Option<&[u8]>,
    fmt: Option<ImageFormatKind>,
    dimensions: Option<ImageDimensions>,
) -> ImageSide {
    match (bytes, fmt) {
        (None, _) => ImageSide::Missing,
        (Some(raw), Some(format)) => ImageSide::Image(ImageSideData {
            format,
            bytes: raw.to_vec(),
            byte_len: raw.len(),
            dimensions,
        }),
        (Some(raw), None) => ImageSide::Invalid {
            byte_len: raw.len(),
            reason: if raw.is_empty() {
                "Empty file (0 B)".to_string()
            } else {
                "Unrecognized or corrupted image data".to_string()
            },
        },
    }
}

/// Checks whether `bytes` begins with an SVG document root element (`<svg`).
fn looks_like_svg(bytes: &[u8], has_svg_ext: bool) -> bool {
    if bytes.is_empty() || is_likely_binary(bytes) {
        return false;
    }
    let probe_len = bytes.len().min(8 * 1024);
    let Ok(head) = std::str::from_utf8(&bytes[..probe_len]) else {
        // Slice might cut a multi-byte UTF-8 sequence at `probe_len`; fall back to lossy prefix.
        let lossy = String::from_utf8_lossy(&bytes[..probe_len]);
        return check_svg_root(&lossy, has_svg_ext);
    };
    check_svg_root(head, has_svg_ext)
}

fn check_svg_root(head: &str, has_svg_ext: bool) -> bool {
    let mut s = head.trim_start_matches('\u{feff}').trim_start();

    // Skip leading XML declarations (`<?...?>`), comments (`<!--...-->`), and DOCTYPE (`<!DOCTYPE ...>`).
    loop {
        if let Some(rest) = s.strip_prefix("<?") {
            let Some(end) = rest.find("?>") else {
                return false;
            };
            s = rest[end + 2..].trim_start();
        } else if let Some(rest) = s.strip_prefix("<!--") {
            let Some(end) = rest.find("-->") else {
                return false;
            };
            s = rest[end + 3..].trim_start();
        } else if s
            .as_bytes()
            .get(..9)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"<!DOCTYPE"))
        {
            let Some(end) = s.find('>') else {
                return false;
            };
            s = s[end + 1..].trim_start();
        } else {
            break;
        }
    }

    if !s
        .as_bytes()
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"<svg"))
    {
        return false;
    }
    // Require `<svg` to be followed by whitespace, `>`, `/`, or `:` (namespace) so `<svgsomething>` is ignored.
    let next_ok = s
        .as_bytes()
        .get(4)
        .is_some_and(|b| b.is_ascii_whitespace() || matches!(*b, b'>' | b'/' | b':'));
    if !next_ok {
        return false;
    }

    // For extensionless files, require either an `xmlns` SVG hint or closing `>` in the tag header
    // to keep false positives near zero while still supporting `git difftool` temp files.
    if !has_svg_ext {
        return s.contains('>');
    }
    true
}

/// Extracts approximate natural logical dimensions from an `<svg ...>` opening tag's
/// `width`/`height` or `viewBox` attributes.
fn probe_svg_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
    let probe_len = bytes.len().min(16 * 1024);
    let head = String::from_utf8_lossy(&bytes[..probe_len]);
    let lower = head.to_ascii_lowercase();
    let svg_start = lower.find("<svg")?;
    let tag_slice = &head[svg_start..];
    let tag_end = tag_slice.find('>')?;
    let tag = &tag_slice[..tag_end];

    let width = extract_svg_attr(tag, "width").and_then(parse_svg_length);
    let height = extract_svg_attr(tag, "height").and_then(parse_svg_length);
    if let (Some(w), Some(h)) = (width, height) {
        return ImageDimensions::new(w.round().max(1.0) as u32, h.round().max(1.0) as u32);
    }

    if let Some(vb) = extract_svg_attr(tag, "viewBox") {
        let nums: Vec<f32> = vb
            .split(|c: char| c.is_ascii_whitespace() || c == ',')
            .filter(|tok| !tok.is_empty())
            .filter_map(|tok| tok.parse::<f32>().ok())
            .collect();
        if nums.len() == 4 && nums[2] > 0.0 && nums[3] > 0.0 {
            return ImageDimensions::new(
                nums[2].round().max(1.0) as u32,
                nums[3].round().max(1.0) as u32,
            );
        }
    }

    None
}

fn extract_svg_attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    // Compare using ASCII byte slices so multi-byte UTF-8 characters inside SVG attributes
    // can never cause invalid char-boundary slicing.
    let bytes = tag.as_bytes();
    let needle = name.as_bytes();
    if needle.is_empty() || bytes.len() < needle.len() {
        return None;
    }

    let mut i = 0usize;
    while i + needle.len() <= bytes.len() {
        if bytes[i..i + needle.len()].eq_ignore_ascii_case(needle) {
            let before_ok = i == 0 || bytes[i - 1].is_ascii_whitespace();
            let after_idx = i + needle.len();
            if before_ok && tag.is_char_boundary(after_idx) {
                let rest = tag[after_idx..].trim_start();
                if let Some(after_eq) = rest.strip_prefix('=') {
                    let val_start = after_eq.trim_start();
                    let quote = val_start.as_bytes().first().copied()?;
                    if quote == b'"' || quote == b'\'' {
                        let inner = &val_start[1..];
                        let end = inner.find(quote as char)?;
                        return Some(&inner[..end]);
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn parse_svg_length(raw: &str) -> Option<f32> {
    let s = raw.trim();
    if s.is_empty() || s.ends_with('%') {
        return None;
    }
    let numeric = s
        .strip_suffix("px")
        .or_else(|| s.strip_suffix("PX"))
        .unwrap_or(s)
        .trim();
    let val = numeric.parse::<f32>().ok()?;
    if val.is_finite() && val > 0.0 {
        Some(val)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal valid 1×1 PNG header (IHDR chunk).
    fn sample_png(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        out.extend_from_slice(&13u32.to_be_bytes());
        out.extend_from_slice(b"IHDR");
        out.extend_from_slice(&width.to_be_bytes());
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&[8, 6, 0, 0, 0]); // bit depth, RGBA, compression, filter, interlace
        out.extend_from_slice(&[0, 0, 0, 0]); // dummy CRC
        out
    }

    #[test]
    fn detects_raster_formats_by_magic_bytes_without_extension() {
        let png = sample_png(320, 240);
        assert_eq!(detect_image_format(&png, None), Some(ImageFormatKind::Png));
        assert_eq!(
            probe_image_dimensions(ImageFormatKind::Png, &png),
            ImageDimensions::new(320, 240)
        );

        let gif = b"GIF89a\x10\x00\x20\x00\x80\x00\x00";
        assert_eq!(detect_image_format(gif, None), Some(ImageFormatKind::Gif));
        assert_eq!(
            probe_image_dimensions(ImageFormatKind::Gif, gif),
            ImageDimensions::new(16, 32)
        );

        // Plain text starting with "BM" must NOT be misclassified as BMP.
        let text = b"BM is a plain text line with no NUL bytes at all.\n";
        assert_eq!(detect_image_format(text, None), None);

        // Plain HTML containing inline <svg> must NOT be misclassified as SVG.
        let html = b"<!DOCTYPE html><html><body><svg width=\"10\" height=\"10\"></svg></body></html>";
        assert_eq!(detect_image_format(html, Some(&RelPath::new("index.html"))), None);
    }

    #[test]
    fn detects_svg_and_extracts_dimensions_and_respects_source_toggle() {
        let svg = br#"<?xml version="1.0" encoding="UTF-8"?>
<!-- comment -->
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 128 64">
  <rect width="128" height="64" fill="red"/>
</svg>"#;

        assert_eq!(
            detect_image_format(svg, Some(&RelPath::new("icons/logo.svg"))),
            Some(ImageFormatKind::Svg)
        );
        assert_eq!(detect_image_format(svg, None), Some(ImageFormatKind::Svg));
        assert_eq!(
            probe_image_dimensions(ImageFormatKind::Svg, svg),
            ImageDimensions::new(128, 64)
        );

        let default_cls = classify_image_pair(
            Some(&RelPath::new("logo.svg")),
            Some(svg),
            Some(svg),
            &DiffOptions::default(),
        );
        assert!(matches!(
            default_cls,
            ImagePairClassification::Image(ImageDiffData { is_svg: true, .. })
        ));

        let source_opts = DiffOptions {
            prefer_image_view: false,
            ..Default::default()
        };
        let source_cls = classify_image_pair(
            Some(&RelPath::new("logo.svg")),
            Some(svg),
            Some(svg),
            &source_opts,
        );
        assert!(matches!(source_cls, ImagePairClassification::SvgPreferSource));
    }

    #[test]
    fn enforces_decompression_bomb_and_byte_limits_until_forced() {
        // Tiny PNG claiming 20,000 × 20,000 pixels (400 MP > 64 MP default limit).
        let bomb = sample_png(20_000, 20_000);
        let opts = DiffOptions::default();
        assert!(matches!(
            classify_image_pair(None, Some(&bomb), None, &opts),
            ImagePairClassification::TooLarge { .. }
        ));

        let forced = DiffOptions {
            force_large: true,
            ..opts
        };
        assert!(matches!(
            classify_image_pair(None, Some(&bomb), None, &forced),
            ImagePairClassification::Image(_)
        ));
    }

    #[test]
    fn handles_one_sided_and_corrupt_opposite_side_gracefully() {
        let valid = sample_png(64, 64);
        let corrupt = b"not an image at all";
        let ImagePairClassification::Image(diff) = classify_image_pair(
            Some(&RelPath::new("pic.png")),
            Some(&valid),
            Some(corrupt),
            &DiffOptions::default(),
        ) else {
            panic!("expected Image classification");
        };
        assert!(matches!(diff.left, ImageSide::Image(_)));
        assert!(matches!(diff.right, ImageSide::Invalid { .. }));
        assert!(!diff.identical);
    }

    #[test]
    fn shared_proportional_fit_scale_preserves_relative_sizes_and_clamps_pan() {
        let small = ImageDimensions::new(200, 200);
        let large = ImageDimensions::new(1000, 1000);

        // Available pane area: (548 - 48) = 500 px square -> ref 1000 fits at 0.5x.
        let scale = compute_shared_fit_scale(small, large, 548.0, 548.0, 24.0);
        assert!((scale - 0.5).abs() < 1e-4);
        // Left renders at 100×100, right renders at 500×500 — exact 1:5 ratio preserved!

        // Tiny icons are never upscaled past 100% in Fit mode.
        let icon = ImageDimensions::new(32, 32);
        let icon_scale = compute_shared_fit_scale(icon, icon, 600.0, 500.0, 24.0);
        assert!((icon_scale - 1.0).abs() < 1e-4);

        // Panning clamps cleanly at Fit (no overflow -> pan stays 0) and allows pan when zoomed.
        let mut vp = ImageViewportState::default();
        vp.pan_by((500.0, -500.0), small, large, (548.0, 548.0), 24.0);
        assert_eq!((vp.pan_x, vp.pan_y), (0.0, 0.0));

        vp.set_actual_size(); // 1000×1000 in 500×500 available -> max pan = 250 px
        vp.pan_by((400.0, -400.0), small, large, (548.0, 548.0), 24.0);
        assert!((vp.pan_x - 250.0).abs() < 1e-3);
        assert!((vp.pan_y + 250.0).abs() < 1e-3);
    }

    proptest::proptest! {
        // Core Invariant 6: Arbitrary hostile bytes never panic image sniffing or dimension probing.
        #[test]
        fn prop_hostile_bytes_never_panic_image_detection(
            data in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..256),
        ) {
            let path = RelPath::new("probe.svg");
            if let Some(fmt) = detect_image_format(&data, Some(&path)) {
                let _ = probe_image_dimensions(fmt, &data);
            }
            let _ = classify_image_pair(Some(&path), Some(&data), None, &DiffOptions::default());
        }
    }
}

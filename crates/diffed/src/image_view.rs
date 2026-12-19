use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use diffed_core::{
    IMAGE_PANE_PADDING, ImageBackdrop, ImageDiffData, ImageDimensions, ImageFormatKind, ImageSide,
    ImageViewportState, ImageZoomMode,
};
use gpui::{
    App, BorderStyle, Bounds, ContentMask, Corners, Image as GpuiImage,
    ImageFormat as GpuiImageFormat, IntoElement, Pixels, RenderImage, Styled as _, SvgRenderer,
    canvas, fill, outline, point, px, rgb, size,
};

use crate::theme::UiTheme;

/// Scale multiplier GPUI's `SvgRenderer::render_single_frame(..., 1.0)` applies internally.
const GPUI_SVG_SMOOTH_SCALE: f32 = 2.0;

/// Tile size (in logical px) for the transparency checkerboard backdrop.
const CHECKER_TILE_PX: f32 = 12.0;

/// Decoded GPU-ready state for one side (Before or After) of an image diff.
#[derive(Clone)]
pub enum DecodedImageSide {
    Missing,
    Ready {
        format: ImageFormatKind,
        byte_len: usize,
        dimensions: Option<ImageDimensions>,
        frame_count: usize,
        render_image: Arc<RenderImage>,
    },
    Invalid {
        byte_len: usize,
        reason: String,
    },
}

impl DecodedImageSide {
    pub fn dimensions(&self) -> Option<ImageDimensions> {
        match self {
            Self::Ready { dimensions, .. } => *dimensions,
            Self::Missing | Self::Invalid { .. } => None,
        }
    }

    pub fn byte_len(&self) -> Option<usize> {
        match self {
            Self::Missing => None,
            Self::Ready { byte_len, .. } | Self::Invalid { byte_len, .. } => Some(*byte_len),
        }
    }

    pub fn format(&self) -> Option<ImageFormatKind> {
        match self {
            Self::Ready { format, .. } => Some(*format),
            Self::Missing | Self::Invalid { .. } => None,
        }
    }

    pub fn render_image(&self) -> Option<&Arc<RenderImage>> {
        match self {
            Self::Ready { render_image, .. } => Some(render_image),
            Self::Missing | Self::Invalid { .. } => None,
        }
    }
}

/// Complete off-thread decoded image pair ready for GPUI rendering.
#[derive(Clone)]
pub struct DecodedImagePair {
    pub left: DecodedImageSide,
    pub right: DecodedImageSide,
    pub identical: bool,
    pub is_svg: bool,
}

impl DecodedImagePair {
    pub fn left_dimensions(&self) -> Option<ImageDimensions> {
        self.left.dimensions()
    }

    pub fn right_dimensions(&self) -> Option<ImageDimensions> {
        self.right.dimensions()
    }

    /// Releases uploaded GPU sprite-atlas textures when this file is replaced or closed.
    pub fn release_from_gpui(&self, cx: &mut App) {
        if let Some(img) = self.left.render_image() {
            cx.drop_image(img.clone(), None);
        }
        if let Some(img) = self.right.render_image() {
            cx.drop_image(img.clone(), None);
        }
    }
}

/// Maps `diffed-core`'s format enum to GPUI's native `ImageFormat`.
fn to_gpui_format(fmt: ImageFormatKind) -> GpuiImageFormat {
    match fmt {
        ImageFormatKind::Png => GpuiImageFormat::Png,
        ImageFormatKind::Jpeg => GpuiImageFormat::Jpeg,
        ImageFormatKind::Webp => GpuiImageFormat::Webp,
        ImageFormatKind::Gif => GpuiImageFormat::Gif,
        ImageFormatKind::Svg => GpuiImageFormat::Svg,
        ImageFormatKind::Bmp => GpuiImageFormat::Bmp,
        ImageFormatKind::Tiff => GpuiImageFormat::Tiff,
        ImageFormatKind::Ico => GpuiImageFormat::Ico,
        ImageFormatKind::Pnm => GpuiImageFormat::Pnm,
    }
}

/// Decodes both sides of an [`ImageDiffData`] off the UI thread using GPUI's image & SVG decoders.
pub fn decode_image_diff(data: &ImageDiffData, svg_renderer: &SvgRenderer) -> DecodedImagePair {
    DecodedImagePair {
        left: decode_side(&data.left, svg_renderer),
        right: decode_side(&data.right, svg_renderer),
        identical: data.identical,
        is_svg: data.is_svg,
    }
}

fn decode_side(side: &ImageSide, svg_renderer: &SvgRenderer) -> DecodedImageSide {
    match side {
        ImageSide::Missing => DecodedImageSide::Missing,
        ImageSide::Invalid { byte_len, reason } => DecodedImageSide::Invalid {
            byte_len: *byte_len,
            reason: reason.clone(),
        },
        ImageSide::Image(img_data) => {
            let gpui_img = GpuiImage::from_bytes(to_gpui_format(img_data.format), img_data.bytes.clone());
            match gpui_img.to_image_data(svg_renderer.clone()) {
                Ok(render_image) => {
                    let frame_count = render_image.frame_count();
                    let decoded_size = render_image.size(0);
                    let w = decoded_size.width.0.max(0) as u32;
                    let h = decoded_size.height.0.max(0) as u32;
                    let dimensions = if img_data.format.is_svg() {
                        img_data.dimensions.or_else(|| {
                            ImageDimensions::new(
                                ((w as f32) / GPUI_SVG_SMOOTH_SCALE).round().max(1.0) as u32,
                                ((h as f32) / GPUI_SVG_SMOOTH_SCALE).round().max(1.0) as u32,
                            )
                        })
                    } else {
                        // Prefer post-decode dimensions (respects EXIF orientation for JPEG/TIFF).
                        ImageDimensions::new(w, h).or(img_data.dimensions)
                    };
                    DecodedImageSide::Ready {
                        format: img_data.format,
                        byte_len: img_data.byte_len,
                        dimensions,
                        frame_count,
                        render_image,
                    }
                }
                Err(err) => DecodedImageSide::Invalid {
                    byte_len: img_data.byte_len,
                    reason: format!("Failed to decode {} image: {err}", img_data.format.label()),
                },
            }
        }
    }
}

/// Paints a single side-by-side image viewport canvas with shared proportional Fit scaling,
/// synchronized zoom/pan, clipped transparency backdrop, and a crisp 1 px image frame border.
#[allow(clippy::too_many_arguments)]
pub fn render_image_canvas(
    render_image: Arc<RenderImage>,
    side_dims: Option<ImageDimensions>,
    left_dims: Option<ImageDimensions>,
    right_dims: Option<ImageDimensions>,
    viewport: ImageViewportState,
    pane_size_cell: Rc<Cell<(f32, f32)>>,
    theme: UiTheme,
) -> impl IntoElement {
    canvas(
        move |bounds, _, _| {
            let w = f32::from(bounds.size.width);
            let h = f32::from(bounds.size.height);
            if w > 0.0 && h > 0.0 {
                pane_size_cell.set((w, h));
            }
        },
        move |bounds, _, window, _| {
            let pane_w = f32::from(bounds.size.width);
            let pane_h = f32::from(bounds.size.height);
            if pane_w <= 1.0 || pane_h <= 1.0 {
                return;
            }

            let raw_size = render_image.size(0);
            let nat_dims = side_dims.unwrap_or(ImageDimensions {
                width: raw_size.width.0.max(1) as u32,
                height: raw_size.height.0.max(1) as u32,
            });

            let scale = viewport.effective_scale(
                left_dims,
                right_dims,
                pane_w,
                pane_h,
                IMAGE_PANE_PADDING,
            );
            let (pan_x, pan_y) = viewport.clamped_pan(
                left_dims,
                right_dims,
                pane_w,
                pane_h,
                IMAGE_PANE_PADDING,
            );

            let disp_w = ((nat_dims.width as f32) * scale).max(1.0);
            let disp_h = ((nat_dims.height as f32) * scale).max(1.0);

            let origin_x = f32::from(bounds.origin.x) + (pane_w - disp_w) * 0.5 + pan_x;
            let origin_y = f32::from(bounds.origin.y) + (pane_h - disp_h) * 0.5 + pan_y;
            let img_bounds = Bounds::new(
                point(px(origin_x), px(origin_y)),
                size(px(disp_w), px(disp_h)),
            );

            let visible_bounds = bounds.intersect(&img_bounds);
            let border_color = theme.border_strong;

            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                if visible_bounds.size.width > Pixels::ZERO
                    && visible_bounds.size.height > Pixels::ZERO
                {
                    paint_backdrop(window, img_bounds, visible_bounds, viewport.backdrop);
                    let _ = window.paint_image(
                        bounds,
                        img_bounds,
                        Corners::default(),
                        render_image.clone(),
                        0,
                        false,
                    );
                }

                // Subtle 1 px frame around the image canvas so transparent or theme-matching edges stay crisp.
                let frame_bounds = Bounds::new(
                    point(px(origin_x - 1.0), px(origin_y - 1.0)),
                    size(px(disp_w + 2.0), px(disp_h + 2.0)),
                );
                window.paint_quad(outline(frame_bounds, border_color, BorderStyle::Solid));
            });
        },
    )
    .size_full()
}

fn paint_backdrop(
    window: &mut gpui::Window,
    img_bounds: Bounds<Pixels>,
    visible_bounds: Bounds<Pixels>,
    backdrop: ImageBackdrop,
) {
    match backdrop {
        ImageBackdrop::Dark => {
            window.paint_quad(fill(visible_bounds, rgb(0x14171d)));
        }
        ImageBackdrop::Light => {
            window.paint_quad(fill(visible_bounds, rgb(0xf8f9fb)));
        }
        ImageBackdrop::Checkerboard => {
            let light = rgb(0xd8dde6);
            let dark = rgb(0xb3bccb);
            window.paint_quad(fill(visible_bounds, light));

            let img_x0 = f32::from(img_bounds.origin.x);
            let img_y0 = f32::from(img_bounds.origin.y);
            let vis_x0 = f32::from(visible_bounds.origin.x);
            let vis_y0 = f32::from(visible_bounds.origin.y);
            let vis_x1 = vis_x0 + f32::from(visible_bounds.size.width);
            let vis_y1 = vis_y0 + f32::from(visible_bounds.size.height);

            let tile = CHECKER_TILE_PX;
            let col_start = ((vis_x0 - img_x0) / tile).floor().max(0.0) as i32;
            let col_end = ((vis_x1 - img_x0) / tile).ceil().max(0.0) as i32;
            let row_start = ((vis_y0 - img_y0) / tile).floor().max(0.0) as i32;
            let row_end = ((vis_y1 - img_y0) / tile).ceil().max(0.0) as i32;

            for row in row_start..row_end {
                let y0 = (img_y0 + (row as f32) * tile).max(vis_y0);
                let y1 = (img_y0 + ((row + 1) as f32) * tile).min(vis_y1);
                if y1 <= y0 {
                    continue;
                }
                for col in col_start..col_end {
                    if (row + col) & 1 == 0 {
                        continue;
                    }
                    let x0 = (img_x0 + (col as f32) * tile).max(vis_x0);
                    let x1 = (img_x0 + ((col + 1) as f32) * tile).min(vis_x1);
                    if x1 <= x0 {
                        continue;
                    }
                    window.paint_quad(fill(
                        Bounds::new(point(px(x0), px(y0)), size(px(x1 - x0), px(y1 - y0))),
                        dark,
                    ));
                }
            }
        }
    }
}

/// Formats a compact diff summary for the image toolbar (`format`, dimension transition, byte delta).
/// Returns `(summary_text, dimensions_changed)`.
pub fn format_image_diff_summary(pair: &DecodedImagePair) -> (String, bool) {
    let format_str = match (pair.left.format(), pair.right.format()) {
        (Some(l), Some(r)) if l == r => l.label().to_string(),
        (Some(l), Some(r)) => format!("{} → {}", l.label(), r.label()),
        (Some(l), None) => l.label().to_string(),
        (None, Some(r)) => r.label().to_string(),
        (None, None) => "Image".to_string(),
    };

    let (dims_str, dims_changed) = match (pair.left.dimensions(), pair.right.dimensions()) {
        (Some(l), Some(r)) if l == r => (Some(l.to_string()), false),
        (Some(l), Some(r)) => (Some(format!("{l} → {r}")), true),
        (Some(l), None) => (Some(l.to_string()), false),
        (None, Some(r)) => (Some(r.to_string()), false),
        (None, None) => (None, false),
    };

    let size_part = match (pair.left.byte_len(), pair.right.byte_len()) {
        (Some(l), Some(r)) if pair.identical => format!("{}  •  Identical", fmt_bytes_compact(r.max(l))),
        (Some(l), Some(r)) => format_byte_delta(l, r),
        (Some(l), None) => format!("−{}", fmt_bytes_compact(l)),
        (None, Some(r)) => format!("+{}", fmt_bytes_compact(r)),
        (None, None) => String::new(),
    };

    let mut parts = vec![format_str];
    if let Some(d) = dims_str {
        parts.push(d);
    }
    if !size_part.is_empty() {
        parts.push(size_part);
    }
    (parts.join("  •  "), dims_changed)
}

/// Formats per-pane metadata displayed on the right side of each Before / After header.
pub fn format_side_meta(side: &DecodedImageSide) -> String {
    match side {
        DecodedImageSide::Missing => "Not present".to_string(),
        DecodedImageSide::Invalid { byte_len, .. } => {
            format!("Invalid • {}", fmt_bytes_compact(*byte_len))
        }
        DecodedImageSide::Ready {
            format,
            byte_len,
            dimensions,
            frame_count,
            ..
        } => {
            let mut parts = vec![format.label().to_string()];
            if let Some(d) = dimensions {
                parts.push(d.to_string());
            }
            if *frame_count > 1 {
                parts.push(format!("{frame_count} frames"));
            }
            parts.push(fmt_bytes_compact(*byte_len));
            parts.join(" • ")
        }
    }
}

/// Formats the zoom readout label shown in the image toolbar (e.g., `"Fit (48%)"` or `"150%"`).
pub fn format_zoom_label(zoom: ImageZoomMode, effective_scale: f32) -> String {
    let pct = (effective_scale * 100.0).round().max(1.0) as u32;
    match zoom {
        ImageZoomMode::Fit => format!("Fit ({pct}%)"),
        ImageZoomMode::Custom(_) => format!("{pct}%"),
    }
}

fn format_byte_delta(left: usize, right: usize) -> String {
    if right == left {
        format!("{} (0 B)", fmt_bytes_compact(right))
    } else if right > left {
        format!("+{}", fmt_bytes_compact(right - left))
    } else {
        format!("−{}", fmt_bytes_compact(left - right))
    }
}

fn fmt_bytes_compact(n: usize) -> String {
    if n >= 1024 * 1024 {
        format!("{:.2} MiB", n as f64 / (1024.0 * 1024.0))
    } else if n >= 1024 {
        format!("{:.1} KiB", n as f64 / 1024.0)
    } else {
        format!("{n} B")
    }
}

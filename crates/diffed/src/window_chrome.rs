use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, Bounds, Decorations, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, Pixels, ResizeEdge, Styled as _, TitlebarOptions, Window, WindowBounds,
    WindowControlArea, WindowDecorations, WindowKind, WindowOptions, div, px, size,
};

use crate::icon::{APP_ID, window_icon_rgba};
use crate::theme::UiTheme;

/// Builds [`WindowOptions`] requesting native server-side decorations where supported
/// (X11, KDE/Sway Wayland, macOS, Windows), while ensuring clean client-side fallback
/// on Linux Wayland compositors such as GNOME/Mutter that do not support `xdg-decoration`.
pub fn main_window_options(title: &str, cx: &App) -> WindowOptions {
    let bounds = Bounds::centered(None, size(px(1360.0), px(860.0)), cx);
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some(title.to_string().into()),
            appears_transparent: false,
            traffic_light_position: None,
        }),
        focus: true,
        show: true,
        kind: WindowKind::Normal,
        is_movable: true,
        is_resizable: true,
        is_minimizable: true,
        app_id: Some(APP_ID.to_string()),
        icon: window_icon_rgba(),
        window_min_size: Some(size(px(720.0), px(480.0))),
        // Request Server decorations; on Wayland compositors without xdg-decoration
        // (e.g. GNOME/Mutter), GPUI keeps `Decorations::Client` and our unified header
        // integrates drag handling and minimize/maximize/close window controls.
        window_decorations: Some(WindowDecorations::Server),
        ..Default::default()
    }
}

/// Flexible middle spacer inside the unified header bar.
///
/// Under [`Decorations::Client`] (e.g. Linux/Wayland GNOME), acts as the native window drag
/// handle with double-click maximize and right-click window menu. Under [`Decorations::Server`],
/// acts as a plain flexible spacer.
pub fn render_header_drag_spacer(window: &Window) -> impl IntoElement {
    let is_client = matches!(window.window_decorations(), Decorations::Client { .. });

    div()
        .id("header-drag-spacer")
        .flex_1()
        .min_w(px(24.0))
        .h_full()
        .when(is_client, |el| {
            el.window_control_area(WindowControlArea::Drag)
                .on_mouse_down(MouseButton::Left, |event, window, _cx| {
                    if event.click_count >= 2 {
                        window.zoom_window();
                    } else {
                        window.start_window_move();
                    }
                })
                .on_mouse_down(MouseButton::Right, |event, window, _cx| {
                    window.show_window_menu(event.position);
                })
        })
}

/// Renders Minimize / Maximize / Close buttons inside the unified header bar whenever the
/// platform uses [`Decorations::Client`] (such as Linux/Wayland under GNOME/Mutter).
/// Returns `None` when the OS/compositor provides server-side decorations.
pub fn render_csd_window_controls(theme: &UiTheme, window: &Window) -> Option<impl IntoElement> {
    let Decorations::Client { .. } = window.window_decorations() else {
        return None;
    };

    let controls = window.window_controls();
    let max_glyph = if window.is_maximized() { "❐" } else { "□" };
    let text = theme.text;
    let border = theme.border;
    let hover = theme.hover_bg;
    let close_hover = theme.close_hover_bg;

    Some(
        div()
            .flex()
            .flex_row()
            .items_center()
            .h_full()
            .pl(px(4.0))
            .child(div().w(px(1.0)).h(px(18.0)).bg(border).mr(px(2.0)))
            .when(controls.minimize, |el| {
                el.child(
                    div()
                        .id("csd-btn-min")
                        .w(px(34.0))
                        .h_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_xs()
                        .text_color(text)
                        .hover(move |s| s.bg(hover))
                        .window_control_area(WindowControlArea::Min)
                        .on_mouse_down(MouseButton::Left, |_, window, cx| {
                            cx.stop_propagation();
                            window.minimize_window();
                        })
                        .child("—"),
                )
            })
            .when(controls.maximize, |el| {
                el.child(
                    div()
                        .id("csd-btn-max")
                        .w(px(34.0))
                        .h_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_xs()
                        .text_color(text)
                        .hover(move |s| s.bg(hover))
                        .window_control_area(WindowControlArea::Max)
                        .on_mouse_down(MouseButton::Left, |_, window, cx| {
                            cx.stop_propagation();
                            window.zoom_window();
                        })
                        .child(max_glyph),
                )
            })
            .child(
                div()
                    .id("csd-btn-close")
                    .w(px(36.0))
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_sm()
                    .text_color(text)
                    .hover(move |s| s.bg(close_hover).text_color(gpui::rgb(0xffffff)))
                    .window_control_area(WindowControlArea::Close)
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        cx.stop_propagation();
                        window.remove_window();
                    })
                    .child("×"),
            ),
    )
}

/// Optional thin edge resize strips when running in untiled Client-Side Decoration mode
/// on Linux Wayland so dragging window edges resizes smoothly.
pub fn apply_csd_outer_frame<E: IntoElement>(
    content: E,
    theme: UiTheme,
    window: &Window,
) -> impl IntoElement {
    let csd_tiling = match window.window_decorations() {
        Decorations::Client { tiling } => Some(tiling),
        Decorations::Server => None,
    };

    let border = theme.border_strong;
    let bg = theme.window_bg;

    let mut root = div()
        .size_full()
        .relative()
        .bg(bg)
        .flex()
        .flex_col()
        .overflow_hidden();

    if let Some(tiling) = csd_tiling {
        let is_max = window.is_maximized();
        if !is_max && !tiling.is_tiled() {
            root = root.border_1().border_color(border);
        }
    }

    root = root.child(content);

    // Add invisible 5px resize hit-zones along outer edges when floating under Wayland CSD.
    if let Some(tiling) = csd_tiling
        && !window.is_maximized()
    {
        let edge_px: Pixels = px(5.0);
        if !tiling.left {
            root = root.child(
                div()
                    .id("csd-resize-left")
                    .absolute()
                    .left_0()
                    .top(edge_px)
                    .bottom(edge_px)
                    .w(edge_px)
                    .cursor_ew_resize()
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        cx.stop_propagation();
                        window.start_window_resize(ResizeEdge::Left);
                    }),
            );
        }
        if !tiling.right {
            root = root.child(
                div()
                    .id("csd-resize-right")
                    .absolute()
                    .right_0()
                    .top(edge_px)
                    .bottom(edge_px)
                    .w(edge_px)
                    .cursor_ew_resize()
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        cx.stop_propagation();
                        window.start_window_resize(ResizeEdge::Right);
                    }),
            );
        }
        if !tiling.bottom {
            root = root.child(
                div()
                    .id("csd-resize-bottom")
                    .absolute()
                    .bottom_0()
                    .left(edge_px)
                    .right(edge_px)
                    .h(edge_px)
                    .cursor_ns_resize()
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        cx.stop_propagation();
                        window.start_window_resize(ResizeEdge::Bottom);
                    }),
            );
        }
        if !tiling.right && !tiling.bottom {
            root = root.child(
                div()
                    .id("csd-resize-br")
                    .absolute()
                    .right_0()
                    .bottom_0()
                    .w(px(10.0))
                    .h(px(10.0))
                    .cursor_nwse_resize()
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        cx.stop_propagation();
                        window.start_window_resize(ResizeEdge::BottomRight);
                    }),
            );
        }
    }

    root
}

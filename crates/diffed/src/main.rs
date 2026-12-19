use clap::Parser;
use gpui::{App, AppContext as _, QuitMode};

use diffed::assets::{DiffedAssets, register_bundled_fonts};
use diffed::cli::{CliArgs, LaunchConfig};
use diffed::icon::{APP_ID, APP_NAME, apply_macos_dock_icon};
use diffed::window_chrome::main_window_options;
use diffed::workspace::{WorkspaceView, register_keybindings};

fn main() {
    let args = CliArgs::parse();
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let config = LaunchConfig::from_cli(args, &cwd);

    let initial_title = config
        .initial_target
        .as_ref()
        .map(|t| format!("diffed — {}", t.short_title()))
        .unwrap_or_else(|| "diffed".to_string());

    gpui_platform::application()
        .with_quit_mode(QuitMode::LastWindowClosed)
        .with_assets(DiffedAssets)
        .run(move |cx: &mut App| {
            cx.set_app_identity(APP_ID, APP_NAME);
            apply_macos_dock_icon();
            register_bundled_fonts(cx);
            register_keybindings(cx);

            let options = main_window_options(&initial_title, cx);
            let opening = cx.open_window(options, move |window, cx| {
                cx.new(|cx| WorkspaceView::new(config, window, cx))
            });
            cx.spawn(async move |cx| {
                if let Err(err) = opening.await {
                    eprintln!("diffed: failed to open window: {err:#}");
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
            cx.activate(true);
        });
}

//! Entry point for the Shale desktop application.

extern crate gpui_kit as gpui;

use gpui_kit::{AppContext as _, TaskExt as _, TitlebarOptions, WindowOptions};
use shale_ui::ShaleRootView;

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(|cx| {
            gpui_kit::init(cx);

            let options = WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some("Shale".into()),
                    ..Default::default()
                }),
                ..Default::default()
            };

            gpui_kit::open_window(options, cx, |_, cx| cx.new(|_| ShaleRootView::new()))
                .detach_and_log_err(cx);
        });
}

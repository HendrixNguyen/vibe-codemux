use dioxus::desktop::{Config, LogicalSize, WindowBuilder};
use ui_app::{App, INITIAL_WINDOW_SIZE, MIN_WINDOW_SIZE, WINDOW_TITLE, styles};

fn main() {
    apply_launch_env();
    let (width, height) = INITIAL_WINDOW_SIZE;
    let (min_width, min_height) = MIN_WINDOW_SIZE;
    dioxus::LaunchBuilder::desktop()
        .with_cfg(
            Config::new()
                .with_menu(None)
                .with_custom_head(styles())
                .with_window(
                    WindowBuilder::new()
                        .with_title(WINDOW_TITLE)
                        .with_inner_size(LogicalSize::new(width, height))
                        .with_min_inner_size(LogicalSize::new(min_width, min_height)),
                ),
        )
        .launch(App);
}

fn apply_launch_env() {
    let updates = ui_app::launch_env::plan_launch_env(cfg!(target_os = "linux"), |key| {
        std::env::var_os(key).map(|value| value.to_string_lossy().into_owned())
    });
    for (key, value) in updates {
        // SAFETY: This runs on the main thread before Dioxus or GTK starts any threads.
        unsafe { std::env::set_var(key, value) };
    }
}

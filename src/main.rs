// Don't open a console window next to the GUI on Windows release builds.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod config;
mod pane;
mod remote;
mod sync;
mod util;

/// `ezscp [user@host[:port]]` pre-fills the login dialog.
fn parse_target(arg: &str) -> Option<config::Site> {
    let arg = arg.strip_prefix("sftp://").or_else(|| arg.strip_prefix("scp://")).unwrap_or(arg);
    let arg = arg.trim_end_matches('/');
    let (user, rest) = match arg.split_once('@') {
        Some((u, r)) => (u.to_string(), r),
        None => (String::new(), arg),
    };
    let (host, port) = match rest.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => (h, p.parse().ok()?),
        _ => (rest, 22),
    };
    if host.is_empty() {
        return None;
    }
    Some(config::Site { host: host.to_string(), port, user, ..config::Site::new() })
}

fn main() -> eframe::Result {
    let quick = match std::env::args().nth(1) {
        Some(a) if a == "-h" || a == "--help" => {
            println!("Usage: ezscp [user@host[:port]]");
            return Ok(());
        }
        Some(a) => match parse_target(&a) {
            Some(s) => Some(s),
            None => {
                eprintln!("ezscp: cannot parse '{a}' — expected user@host[:port]");
                std::process::exit(2);
            }
        },
        None => None,
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("ezscp")
            .with_inner_size([1180.0, 720.0])
            .with_min_inner_size([720.0, 420.0])
            .with_drag_and_drop(true)
            .with_icon(std::sync::Arc::new(
                eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon-256.png")).unwrap_or_default(),
            )),
        ..Default::default()
    };
    eframe::run_native("ezscp", options, Box::new(move |cc| Ok(Box::new(app::App::new(cc, quick)))))
}

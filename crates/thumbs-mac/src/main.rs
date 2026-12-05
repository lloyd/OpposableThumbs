use thumbs_mac::{app::App, launch, parse_args};

fn main() -> eframe::Result {
    let (url, session) =
        match parse_args(std::env::args().skip(1), std::env::var("THUMBS_URL").ok()) {
            Ok(v) => v,
            Err(msg) => {
                eprintln!("{msg}");
                std::process::exit(2);
            }
        };
    // Held until the window closes: dropping it stops a node this app started.
    let node = launch::ensure_node(&url);
    let note = node.describe();
    if !note.is_empty() {
        eprintln!("thumbs-mac: {note}");
    }
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Opposable Thumbs")
            .with_inner_size([860.0, 920.0])
            .with_min_inner_size([480.0, 420.0]),
        ..Default::default()
    };
    let result = eframe::run_native(
        "Opposable Thumbs",
        options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, url, session, note)))),
    );
    drop(node);
    result
}

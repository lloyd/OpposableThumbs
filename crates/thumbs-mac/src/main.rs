use thumbs_mac::{app::App, launch, parse_args};

fn main() -> eframe::Result {
    // `--view tools|sessions|models` and `--tool NAME` open the window
    // there, for a walkthrough or a bug report that starts where it matters.
    let mut rest = Vec::new();
    let (mut view, mut tool) = (None, None);
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--view" => view = args.next(),
            "--tool" => tool = args.next(),
            _ => rest.push(a),
        }
    }
    let (url, session) = match parse_args(rest, std::env::var("THUMBS_URL").ok()) {
        Ok(v) => v,
        Err(msg) => {
            eprintln!("{msg}");
            std::process::exit(2);
        }
    };
    // Starts the shared node if none answers; it outlives the window.
    let node = launch::ensure_node(&url);
    let note = node.describe();
    if !note.is_empty() {
        eprintln!("thumbs-mac: {note}");
    }
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("thumbs")
            // An empty icon keeps the bundle's; with none, eframe puts its own in the Dock.
            .with_icon(eframe::egui::IconData::default())
            // The content runs to the top, with the window's buttons over the sidebar.
            .with_fullsize_content_view(true)
            .with_titlebar_shown(false)
            .with_title_shown(false)
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([480.0, 420.0]),
        ..Default::default()
    };
    eframe::run_native(
        "thumbs",
        options,
        Box::new(move |cc| {
            let mut app = App::new(cc, url, session, note);
            if view.is_some() || tool.is_some() {
                app.open(view.as_deref().unwrap_or("tools"), tool);
            }
            Ok(Box::new(app))
        }),
    )
}

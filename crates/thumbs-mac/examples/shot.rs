//! Renders the real window offscreen against a live node and writes PNGs, so
//! the app can be checked when no one can look at the screen (a locked Mac,
//! CI).  It uses the same `App` and the same WebSocket link as `thumbs-mac`.
//!
//! cargo run -p thumbs-mac --example shot -- --out /tmp/mac.png
//!   --url URL      the node (default ws://127.0.0.1:7878/ws)
//!   --session ID   the session (default main)
//!   --secs N       how long to stay attached before the last shot (default 3)
//!   --every N      also write OUT-1.png, OUT-2.png, ... every N seconds
//!   --say TEXT     type TEXT into the composer and press Enter once live
//!   --view NAME    open ask, tools, sessions or models
//!   --tool NAME    in tools, pick this one
//!   --size WxH     the window in points (default 860x920)

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui::{self, Key};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use thumbs_mac::app::App;
use thumbs_mac::conn::Conn;

struct Args {
    url: String,
    session: String,
    out: PathBuf,
    secs: f32,
    every: Option<f32>,
    say: Option<String>,
    view: Option<String>,
    tool: Option<String>,
    size: (f32, f32),
}

fn parse() -> Args {
    let mut a = Args {
        url: thumbs_mac::DEFAULT_URL.into(),
        session: thumbs_proto::DEFAULT_SESSION.into(),
        out: PathBuf::from("/tmp/thumbs-mac.png"),
        secs: 3.0,
        every: None,
        say: None,
        view: None,
        tool: None,
        size: (860.0, 920.0),
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let value = it.next().unwrap_or_else(|| panic!("{flag} needs a value"));
        match flag.as_str() {
            "--url" => a.url = value,
            "--session" => a.session = value,
            "--out" => a.out = value.into(),
            "--secs" => a.secs = value.parse().expect("--secs takes seconds"),
            "--every" => a.every = Some(value.parse().expect("--every takes seconds")),
            "--say" => a.say = Some(value),
            "--view" => a.view = Some(value),
            "--tool" => a.tool = Some(value),
            "--size" => {
                let (w, h) = value.split_once('x').expect("--size takes WxH");
                a.size = (w.parse().expect("width"), h.parse().expect("height"));
            }
            other => panic!("unknown flag {other}"),
        }
    }
    a
}

fn save(h: &mut Harness<'_, App>, path: &Path) {
    let image = h
        .render()
        .expect("rendering offscreen needs a wgpu adapter");
    image.save(path).expect("writing the png");
    println!("{}", path.display());
}

fn numbered(out: &Path, n: u32) -> PathBuf {
    let stem = out.file_stem().and_then(|s| s.to_str()).unwrap_or("shot");
    out.with_file_name(format!("{stem}-{n}.png"))
}

fn main() {
    let args = parse();
    let ctx_slot: std::sync::Arc<std::sync::Mutex<Option<egui::Context>>> = Default::default();
    let wake_slot = ctx_slot.clone();
    let conn = Conn::spawn(args.url.clone(), args.session.clone(), move || {
        if let Some(ctx) = wake_slot.lock().unwrap().as_ref() {
            ctx.request_repaint();
        }
    });
    let mut app = App::with_conn(conn, args.url.clone(), args.session.clone());
    app.set_offset(thumbs_mac::clock::local_offset());
    let mut h = Harness::builder()
        .with_size(egui::vec2(args.size.0, args.size.1))
        .with_pixels_per_point(2.0)
        .wgpu()
        .build_ui_state(
            |ui, app: &mut App| {
                // The harness insets the ui by a margin eframe doesn't have,
                // so draw over the whole window as the real app does.
                let window = ui.ctx().content_rect();
                ui.scope_builder(egui::UiBuilder::new().max_rect(window), |ui| {
                    ui.set_clip_rect(window);
                    app.draw(ui)
                });
            },
            app,
        );
    thumbs_mac::app::style(&h.ctx);
    // A view is opened once the fonts it names are in.
    h.step();
    if let Some(v) = &args.view {
        h.state_mut().open(v, args.tool.clone());
    }
    *ctx_slot.lock().unwrap() = Some(h.ctx.clone());

    let start = Instant::now();
    let mut said = args.say.is_none();
    let mut next_shot = args.every;
    let mut n = 0;
    while start.elapsed().as_secs_f32() < args.secs {
        h.step();
        if !said && h.state().is_live() {
            let input = h.get_by_role(egui::accesskit::Role::MultilineTextInput);
            input.focus();
            h.step();
            h.get_by_role(egui::accesskit::Role::MultilineTextInput)
                .type_text(args.say.as_deref().unwrap_or_default());
            h.step();
            h.key_press(Key::Enter);
            h.step();
            said = true;
        }
        if let (Some(every), Some(at)) = (args.every, next_shot)
            && start.elapsed().as_secs_f32() >= at
        {
            n += 1;
            save(&mut h, &numbered(&args.out, n));
            next_shot = Some(at + every);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    h.step();
    save(&mut h, &args.out);
}

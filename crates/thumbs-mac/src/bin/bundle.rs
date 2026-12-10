//! Builds `target/OpposableThumbs.app` from the release `thumbs-mac` binary,
//! with the release `thumbs` binary inside so the app can start its own node.
//! Run it after `cargo build --release -p thumbs -p thumbs-mac`.

use std::path::{Path, PathBuf};

const USAGE: &str = "usage: thumbs-mac-bundle [--binary PATH] [--thumbs PATH | --no-node] [--out DIR] [--sign IDENTITY]";

fn main() {
    let mut args = std::env::args().skip(1);
    let mut binary = None;
    let mut thumbs = None;
    let mut with_node = true;
    let mut out = None;
    let mut identity = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--binary" => binary = args.next().map(PathBuf::from),
            "--thumbs" => thumbs = args.next().map(PathBuf::from),
            "--no-node" => with_node = false,
            "--out" => out = args.next().map(PathBuf::from),
            "--sign" if identity.is_none() => {
                identity = args.next();
                if identity.is_none() {
                    eprintln!("{USAGE}");
                    std::process::exit(2);
                }
            }
            _ => {
                eprintln!("{USAGE}");
                std::process::exit(2);
            }
        }
    }
    let workspace_target = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the crate sits two levels under the workspace root")
        .join("target");
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or(workspace_target.clone());
    // The bundler sits beside the binaries it bundles when they come from one `cargo build`.
    let here = std::env::current_exe()
        .ok()
        .and_then(|e| Some(e.parent()?.to_path_buf()));
    let built = |name: &str| {
        here.as_ref()
            .map(|d| d.join(name))
            .filter(|p| p.is_file())
            .unwrap_or_else(|| target.join("release").join(name))
    };
    let binary = binary.unwrap_or_else(|| built("thumbs-mac"));
    let mut extras = Vec::new();
    if with_node {
        let thumbs = thumbs.unwrap_or_else(|| built("thumbs"));
        if thumbs.is_file() {
            extras.push(thumbs);
        } else {
            eprintln!(
                "thumbs-mac-bundle: no node binary at {}, so the app can only join a node that's already running.  Build it with `cargo build --release -p thumbs`, or pass --thumbs PATH.",
                thumbs.display()
            );
        }
    }
    let fonts = target.join("fonts");
    let out = out.unwrap_or(workspace_target);
    let made = thumbs_mac::bundle::bundle(&binary, &extras, &out)
        .and_then(|app| thumbs_mac::bundle::add_icon(&app).map(|()| app))
        .inspect(|app| {
            // Without it, titles fall back to the Mac's own serif.
            if let Err(e) = thumbs_mac::bundle::add_fonts(app, &fonts) {
                eprintln!("thumbs-mac-bundle: no Fraunces: {e}");
            }
        })
        .and_then(|app| thumbs_mac::bundle::sign(&app, &extras, identity.as_deref()).map(|()| app));
    match made {
        Ok(app) => println!("{}", app.canonicalize().unwrap_or(app).display()),
        Err(e) => {
            eprintln!("thumbs-mac-bundle: bundling {}: {e}", binary.display());
            std::process::exit(1);
        }
    }
}

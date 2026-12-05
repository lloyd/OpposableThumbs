//! Builds `target/OpposableThumbs.app` from the release `thumbs-mac` binary.
//! Run it after `cargo build -p thumbs-mac --release`.

use std::path::{Path, PathBuf};

fn main() {
    let mut args = std::env::args().skip(1);
    let mut binary = None;
    let mut out = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--binary" => binary = args.next().map(PathBuf::from),
            "--out" => out = args.next().map(PathBuf::from),
            _ => {
                eprintln!("usage: thumbs-mac-bundle [--binary PATH] [--out DIR]");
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
    // The bundler sits beside the binary it bundles when both come from one `cargo build`.
    let beside = std::env::current_exe()
        .ok()
        .and_then(|e| Some(e.parent()?.join("thumbs-mac")));
    let binary = binary
        .or(beside.filter(|b| b.is_file()))
        .unwrap_or_else(|| target.join("release/thumbs-mac"));
    let out = out.unwrap_or(workspace_target);
    let built = thumbs_mac::bundle::bundle(&binary, &out)
        .and_then(|app| thumbs_mac::bundle::sign(&app).map(|()| app));
    match built {
        Ok(app) => println!("{}", app.canonicalize().unwrap_or(app).display()),
        Err(e) => {
            eprintln!("thumbs-mac-bundle: bundling {}: {e}", binary.display());
            std::process::exit(1);
        }
    }
}

//! Draws every session in a trace directory, and the index, into an output
//! directory, so real traces can be looked at without a node:
//! `cargo run -p thumbs-trace --example render -- <trace dir> <out dir>`.

use std::path::PathBuf;

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().unwrap_or_else(|| "/tmp/ot-traces".into()));
    let out = PathBuf::from(args.next().unwrap_or_else(|| "/tmp/ot-trace-html".into()));
    std::fs::create_dir_all(&out)?;
    for id in thumbs_trace::session_ids(&dir) {
        let path = out.join(format!("{id}.html"));
        std::fs::write(&path, thumbs_trace::render_session_html(&dir, &id)?)?;
        println!("{}", path.display());
    }
    let index = out.join("index.html");
    std::fs::write(&index, thumbs_trace::render_index_html(&dir)?)?;
    println!("{}", index.display());
    Ok(())
}

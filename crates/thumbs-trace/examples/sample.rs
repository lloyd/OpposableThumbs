//! Writes the synthetic sample traces to a directory and draws them, so the
//! HTML can be looked at in a browser: `cargo run -p thumbs-trace --example
//! sample -- <dir> <out.html>`.

use std::path::PathBuf;

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().unwrap_or_else(|| "/tmp/ot-trace-sample".into()));
    let out = PathBuf::from(
        args.next()
            .unwrap_or_else(|| "/tmp/ot-trace-sample.html".into()),
    );
    let _ = std::fs::remove_dir_all(&dir);
    let ids = thumbs_trace::synth::write_sample(&dir);
    std::fs::write(
        &out,
        thumbs_trace::render_session_html(&dir, thumbs_trace::synth::SAMPLE)?,
    )?;
    for id in &ids {
        std::fs::write(
            dir.join(format!("{id}.html")),
            thumbs_trace::render_session_html(&dir, id)?,
        )?;
    }
    std::fs::write(
        dir.join("index.html"),
        thumbs_trace::render_index_html(&dir)?,
    )?;
    println!("{}", out.display());
    println!("{}", dir.join("index.html").display());
    Ok(())
}

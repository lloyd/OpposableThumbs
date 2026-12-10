//! `mapbench fetch NAME URL`: reads a web app's code into the corpus.
//! `mapbench check NAME N`: maps it as `api_map` would and tries up to N reads
//! that need no input, signed out.

use std::sync::Arc;

fn corpus() -> std::path::PathBuf {
    std::env::var_os("OT_MAP_CORPUS")
        .expect("OT_MAP_CORPUS is the corpus folder")
        .into()
}

#[tokio::main]
async fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let net = Arc::new(thumbs_script::net::RealNet::new()?);
    let (name, url) = (&args[1], &args[2]);
    if args[0] == "check" {
        return check(net, name, url.parse().map_err(|_| "N is a number")?).await;
    }
    let t = std::time::Instant::now();
    let c = thumbs_script::crawl::crawl(net, url, &args[3..]).await?;
    let dir = corpus().join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    std::fs::write(dir.join("page.html"), &c.page).map_err(|e| e.to_string())?;
    let mut index = Vec::new();
    let mut bytes = 0;
    for (i, f) in c.files.iter().enumerate() {
        let file = format!("{i:04}.js");
        bytes += f.body.len();
        std::fs::write(dir.join(&file), &f.body).map_err(|e| e.to_string())?;
        index.push(serde_json::json!({"file": file, "url": f.url}));
    }
    let doc = serde_json::json!({"url": c.url, "files": index, "missed": c.missed});
    std::fs::write(dir.join("index.json"), doc.to_string()).map_err(|e| e.to_string())?;
    println!(
        "{name}: {} files, {} KB, {} missed, {:.1}s",
        c.files.len(),
        bytes / 1024,
        c.missed.len(),
        t.elapsed().as_secs_f32()
    );
    Ok(())
}

async fn check(
    net: Arc<dyn thumbs_script::connect::Net>,
    name: &str,
    n: usize,
) -> Result<(), String> {
    use thumbs_script::{api, connect::HttpRequest};
    let dir = corpus().join(name);
    let text = |f: &str| std::fs::read_to_string(dir.join(f)).map_err(|e| e.to_string());
    let index: serde_json::Value =
        serde_json::from_str(&text("index.json")?).map_err(|e| e.to_string())?;
    let files: Vec<(String, String)> = index["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| {
            Some((
                f["url"].as_str()?.to_string(),
                text(f["file"].as_str()?).ok()?,
            ))
        })
        .collect();
    let page = index["url"].as_str().unwrap_or("").to_string();
    let mut known = api::Known {
        graphql: api::endpoint(&files, &api::owner(api::host(&page))),
        apollo: files.iter().any(|f| f.1.contains("addTypename")),
        ops: thumbs_map::read(&files),
        page,
        ..api::Known::default()
    };
    let mut files = files;
    files.push(("page".into(), text("page.html")?));
    known.base = api::find_base(net.as_ref(), &known, &files).await;
    println!("base {:?}", known.base);
    let ops = api::operations(&known, name.len());
    let mut reads: Vec<_> = ops.iter().filter(|(k, o)| api::harmless(k, o)).collect();
    let step = (reads.len() / n.max(1)).max(1);
    reads = reads.into_iter().step_by(step).take(n).collect();
    let (mut data, mut shut, mut none) = (0, 0, 0);
    for (k, o) in &reads {
        let mut req = HttpRequest {
            method: o.method.clone(),
            url: format!("{}{}", o.base, o.path),
            headers: vec![],
            body: None,
        };
        if !o.graphql.is_empty() {
            req.headers
                .push(("Content-Type".into(), "application/json".into()));
            req.body = Some(serde_json::json!({"query": o.graphql, "variables": {}}).to_string());
        }
        let r = net.send(&req).await;
        let (status, body) = r.map_or((0, String::new()), |r| (r.status, r.body));
        let said = body.trim_start();
        let json = said.starts_with(['{', '[']) || said == "true" || said == "false";
        match status {
            200..=299 if json => data += 1,
            400 | 401 | 403 | 405 | 422 => shut += 1,
            _ => none += 1,
        }
        let what: String = said.chars().take(50).collect();
        println!("  {status} {k} {} {}", req.url, what.replace('\n', " "));
    }
    println!(
        "{name}: {} operations; of {} reads tried, {data} gave JSON, {shut} need a sign-in or input, {none} aren't there",
        ops.len(),
        reads.len()
    );
    Ok(())
}

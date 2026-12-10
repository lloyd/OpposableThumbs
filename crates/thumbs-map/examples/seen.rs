//! How much of what a browser was seen sending the code alone would have
//! given: `OT_MAP=dir seen SITE CAPTURE.jsonl...`.  A site needs no published
//! schema for this, only a recording.

use std::collections::BTreeMap;

use serde_json::Value as Json;
use thumbs_map::{Protocol, graphql};

fn main() {
    let dir = std::env::var("OT_MAP").expect("OT_MAP");
    let mut args = std::env::args().skip(1);
    let site = args.next().expect("a site");
    let index = std::fs::read_to_string(format!("{dir}/corpus/{site}/index.json")).expect("index");
    let index: Json = serde_json::from_str(&index).unwrap();
    let files: Vec<(String, String)> = index["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| {
            let p = format!("{dir}/corpus/{site}/{}", f["file"].as_str()?);
            Some((
                f["url"].as_str()?.to_string(),
                std::fs::read_to_string(p).ok()?,
            ))
        })
        .collect();
    let ops = thumbs_map::read(&files);
    let known: BTreeMap<&str, &thumbs_map::Op> = ops
        .iter()
        .filter(|o| o.protocol == Protocol::GraphQl)
        .map(|o| (o.name.as_str(), o))
        .collect();
    let mut sent: BTreeMap<String, String> = BTreeMap::new();
    for f in args {
        for line in std::fs::read_to_string(&f).unwrap_or_default().lines() {
            let Ok(ex) = serde_json::from_str::<Json>(line) else {
                continue;
            };
            let Some(b) = ex["request_body"]
                .as_str()
                .and_then(|b| serde_json::from_str::<Json>(b).ok())
            else {
                continue;
            };
            let Some(q) = b["query"].as_str() else {
                continue;
            };
            let words: Vec<&str> = q
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .filter(|w| !w.is_empty())
                .collect();
            if words.len() > 1 {
                let name = b["operationName"].as_str().unwrap_or(words[1]);
                sent.insert(name.to_string(), q.to_string());
            }
        }
    }
    let squash = |s: &str| s.split_whitespace().collect::<String>().replace(',', "");
    let (mut found, mut same, mut exact) = (0, 0, 0);
    for (name, q) in &sent {
        let Some(op) = known.get(name.as_str()) else {
            println!("  missing {name}");
            continue;
        };
        found += 1;
        let typed = graphql::print(&op.doc, true);
        let bare = graphql::print(&op.doc, false);
        let is_same = [&typed, &bare].iter().any(|t| squash(t) == squash(q));
        let is_exact = [&typed, &bare].iter().any(|t| t.trim() == q.trim());
        same += is_same as usize;
        exact += is_exact as usize;
        if !is_same && std::env::var("SHOW").is_ok() {
            println!("--- {name} sent\n{q}\n--- made\n{typed}");
        }
    }
    println!(
        "{site}: {} operations sent, {found} in the code, {same} the same but for spaces, {exact} to the letter",
        sent.len()
    );
}

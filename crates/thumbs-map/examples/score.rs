//! `score SITE...`: what the code of each site in the corpus gives, against
//! its published description when there is one.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde_json::Value as Json;

fn root() -> PathBuf {
    std::env::var_os("OT_MAP")
        .expect("OT_MAP is the bench folder")
        .into()
}

fn site(name: &str) -> Option<Vec<(String, String)>> {
    let dir = root().join("corpus").join(name);
    let index: Json =
        serde_json::from_str(&std::fs::read_to_string(dir.join("index.json")).ok()?).ok()?;
    Some(
        index["files"]
            .as_array()?
            .iter()
            .filter_map(|f| {
                let code = std::fs::read_to_string(dir.join(f["file"].as_str()?)).ok()?;
                Some((f["url"].as_str()?.to_string(), code))
            })
            .collect(),
    )
}

/// A path with its holes all alike, and the prefixes descriptions leave out gone.
fn plain(path: &str, strip: &[String]) -> String {
    let mut p = path.trim_end_matches('/').to_string();
    for s in strip {
        if let Some(r) = p.strip_prefix(s.as_str())
            && r.starts_with('/')
        {
            p = r.to_string();
            break;
        }
    }
    let p = p.strip_suffix(".json").unwrap_or(&p).to_string();
    p.split('/')
        .map(|s| {
            let mut out = String::new();
            let mut rest = s;
            while let Some(a) = rest.find('{') {
                out.push_str(&rest[..a]);
                out.push_str("{}");
                rest = rest[a..].find('}').map_or("", |b| &rest[a + b + 1..]);
            }
            out + rest
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn main() {
    let sites: Vec<String> = std::env::args().skip(1).collect();
    let show = std::env::var("SHOW").unwrap_or_default();
    for name in sites {
        let Some(files) = site(&name) else {
            println!("{name}: not in the corpus");
            continue;
        };
        let t = std::time::Instant::now();
        let ops = thumbs_map::read(&files);
        let took = t.elapsed().as_secs_f32();
        let kb: usize = files.iter().map(|f| f.1.len()).sum::<usize>() / 1024;
        let (gql, ops): (Vec<_>, Vec<_>) = ops
            .into_iter()
            .partition(|o| o.protocol == thumbs_map::Protocol::GraphQl);
        print!("{name:14} {kb:6} KB {took:5.1}s {:5} rest", ops.len());
        if !gql.is_empty() {
            let n = |k: &str| gql.iter().filter(|o| o.method == k).count();
            print!(
                " {} queries {} mutations {} broken",
                n("query"),
                n("mutation"),
                gql.iter().filter(|o| !o.missing.is_empty()).count()
            );
        }
        let truth = std::fs::read_to_string(root().join("truth").join(format!("{name}.json")))
            .ok()
            .and_then(|t| serde_json::from_str::<Json>(&t).ok());
        if let Some(doc) = truth {
            let server = doc["servers"][0]["url"]
                .as_str()
                .or(doc["basePath"].as_str())
                .unwrap_or("");
            let server = server
                .split_once("://")
                .map_or(server, |(_, r)| r.find('/').map_or("", |i| &r[i..]));
            let mut strip = vec![
                "/api/v1".to_string(),
                "/api/{version}".into(),
                "/api/v4".into(),
                "/api/0".into(),
                "/api".into(),
            ];
            if server.len() > 1 {
                strip.insert(0, server.trim_end_matches('/').into());
            }
            let mut want: BTreeSet<(String, String)> = BTreeSet::new();
            for (p, item) in doc["paths"].as_object().into_iter().flatten() {
                for m in ["get", "post", "put", "patch", "delete"] {
                    if item[m].is_object() && item[m]["deprecated"] != true {
                        want.insert((m.to_uppercase(), plain(p, &strip)));
                    }
                }
            }
            let got: BTreeMap<(String, String), &thumbs_map::Op> = ops
                .iter()
                .map(|o| ((o.method.clone(), plain(&o.path, &strip)), o))
                .collect();
            let hit: Vec<_> = want.iter().filter(|w| got.contains_key(w)).collect();
            // What the client could show: operations whose longest run of
            // fixed segments is somewhere in its code.
            let client: Vec<_> = want
                .iter()
                .filter(|(_, p)| {
                    let run = p.split("{}").max_by_key(|s| s.len()).unwrap_or("");
                    let run = run.trim_end_matches('/');
                    run.len() > 2
                        && files
                            .iter()
                            .any(|(_, c)| c.contains(run) || c.contains(&run.replace('/', "\\/")))
                })
                .collect();
            let in_client = client.iter().filter(|w| got.contains_key(*w)).count();
            let paths: BTreeSet<&String> = got.keys().map(|(_, p)| p).collect();
            let near = want.iter().filter(|w| paths.contains(&w.1)).count();
            let right = got.keys().filter(|g| want.contains(g)).count();
            print!(
                "  in client {:3}/{:3} {:3.0}%  of all {:3}/{:4} {:3.0}% (path {:.0}%)  precision {:.0}%",
                in_client,
                client.len(),
                100.0 * in_client as f32 / client.len().max(1) as f32,
                hit.len(),
                want.len(),
                100.0 * hit.len() as f32 / want.len() as f32,
                100.0 * near as f32 / want.len() as f32,
                100.0 * right as f32 / got.len().max(1) as f32
            );
            println!();
            if show.contains("miss") {
                for w in client.iter().filter(|w| !got.contains_key(*w)) {
                    println!("    - {} {}", w.0, w.1);
                }
            }
            if show.contains("extra") {
                for (g, o) in got.iter().filter(|(g, _)| !want.contains(g)) {
                    println!(
                        "    + {} {}  [{}] sure {} {}:{}",
                        g.0,
                        g.1,
                        o.base,
                        o.sure,
                        o.file.rsplit('/').next().unwrap_or(""),
                        o.at
                    );
                }
            }
        } else {
            println!();
        }
        if show.contains("all") {
            for o in &ops {
                println!(
                    "    {} {}{}  ?{} <{}",
                    o.method,
                    o.base,
                    o.path,
                    o.query.join(","),
                    o.body.join(",")
                );
            }
        }
    }
}

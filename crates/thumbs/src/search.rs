//! `thumbs search`: the bench for tool search, as `replay` is for edit
//! tools.  It reads `tool_search` requests, one JSON object a line, ranks a
//! node's tools for each with every variant asked for, and prints one line
//! per request and variant.  No model is called, so a searcher design is
//! scored over hundreds of requests in seconds.

use std::io::BufRead;

use clap::Args;
use serde_json::{Value, json};
use thumbs_core::search::{Bm25, SearchRequest, in_scope};
use thumbs_proto::ToolSpec;

use crate::config::{self, ConfigFlags, ModelFlags};
use crate::setup;

#[derive(Args, Debug)]
pub struct SearchArgs {
    #[command(flatten)]
    pub model: ModelFlags,
    /// A variant to rank with; repeat for several.  `list` names them.
    #[arg(long = "variant", default_value = "base")]
    pub variants: Vec<String>,
    /// How many names each line keeps
    #[arg(long, default_value_t = 50)]
    pub k: usize,
    /// BM25's term-frequency saturation; the searcher's own by default
    #[arg(long, default_value_t = thumbs_core::search::K1)]
    pub k1: f64,
    /// BM25's length normalization; the searcher's own by default
    #[arg(long, default_value_t = thumbs_core::search::B)]
    pub b: f64,
    /// Search-only text for tools, one `{"name", "text"}` object a line,
    /// added to their documents: how much expanding a tool's words is worth.
    #[arg(long)]
    pub extra: Option<std::path::PathBuf>,
}

/// How a variant turns a tool into a document and a request into a query.
struct Variant {
    name: &'static str,
    what: &'static str,
    doc: fn(&ToolSpec) -> String,
    query: fn(&Value) -> String,
}

fn s(v: &Value, k: &str) -> String {
    match &v[k] {
        Value::String(x) => x.clone(),
        Value::Array(a) => a
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

fn props(t: &ToolSpec, with_descriptions: bool) -> String {
    let Some(p) = t.input_schema["properties"].as_object() else {
        return String::new();
    };
    p.iter()
        .map(|(k, v)| {
            if with_descriptions {
                format!("{k} {}", v["description"].as_str().unwrap_or(""))
            } else {
                k.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The tool's name with its connection's words dropped, so a shared prefix
/// doesn't count as a match for every tool behind it.
fn own_name(t: &ToolSpec) -> &str {
    match &t.chest {
        Some(c) => t
            .name
            .strip_prefix(c.as_str())
            .map_or(t.name.as_str(), |r| r.trim_start_matches('_')),
        None => &t.name,
    }
}

/// Words with a plural `s` folded off, the cheapest stemming there is.
fn fold(text: &str) -> String {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| {
            let l = w.to_lowercase();
            match l.strip_suffix('s') {
                Some(r) if r.len() > 3 && !r.ends_with('s') => r.to_string(),
                _ => l,
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

const VARIANTS: &[Variant] = &[
    Variant {
        name: "core",
        what: "exactly what core's lexical searcher does, keywords fused in",
        doc: thumbs_core::search::search_text,
        query: |r| {
            format!(
                "{} {} {}",
                s(r, "looking_for"),
                s(r, "goal"),
                s(r, "domains")
            )
        },
    },
    Variant {
        name: "base",
        what: "core's lexical searcher: name, description and domains against looking_for, goal and domains",
        doc: |t| format!("{} {} {}", t.name, t.description, t.domains.join(" ")),
        query: |r| {
            format!(
                "{} {} {}",
                s(r, "looking_for"),
                s(r, "goal"),
                s(r, "domains")
            )
        },
    },
    Variant {
        name: "looking_for",
        what: "base, with looking_for alone as the query",
        doc: |t| format!("{} {} {}", t.name, t.description, t.domains.join(" ")),
        query: |r| s(r, "looking_for"),
    },
    Variant {
        name: "no_domains",
        what: "base, with looking_for and goal as the query",
        doc: |t| format!("{} {} {}", t.name, t.description, t.domains.join(" ")),
        query: |r| format!("{} {}", s(r, "looking_for"), s(r, "goal")),
    },
    Variant {
        name: "params",
        what: "base, plus the input schema's property names",
        doc: |t| {
            format!(
                "{} {} {} {}",
                t.name,
                t.description,
                t.domains.join(" "),
                props(t, false)
            )
        },
        query: |r| {
            format!(
                "{} {} {}",
                s(r, "looking_for"),
                s(r, "goal"),
                s(r, "domains")
            )
        },
    },
    Variant {
        name: "param_text",
        what: "base, plus the input schema's property names and descriptions",
        doc: |t| {
            format!(
                "{} {} {} {}",
                t.name,
                t.description,
                t.domains.join(" "),
                props(t, true)
            )
        },
        query: |r| {
            format!(
                "{} {} {}",
                s(r, "looking_for"),
                s(r, "goal"),
                s(r, "domains")
            )
        },
    },
    Variant {
        name: "name2",
        what: "base, with the tool's own name counted twice",
        doc: |t| {
            format!(
                "{} {} {} {}",
                t.name,
                own_name(t),
                t.description,
                t.domains.join(" ")
            )
        },
        query: |r| {
            format!(
                "{} {} {}",
                s(r, "looking_for"),
                s(r, "goal"),
                s(r, "domains")
            )
        },
    },
    Variant {
        name: "params_lf2",
        what: "params, with looking_for counted twice",
        doc: |t| {
            format!(
                "{} {} {} {}",
                t.name,
                t.description,
                t.domains.join(" "),
                props(t, false)
            )
        },
        query: |r| {
            format!(
                "{0} {0} {1} {2}",
                s(r, "looking_for"),
                s(r, "goal"),
                s(r, "domains")
            )
        },
    },
    Variant {
        name: "params_fold",
        what: "params, with plurals folded in documents and queries",
        doc: |t| {
            fold(&format!(
                "{} {} {} {}",
                t.name,
                t.description,
                t.domains.join(" "),
                props(t, false)
            ))
        },
        query: |r| {
            fold(&format!(
                "{} {} {}",
                s(r, "looking_for"),
                s(r, "goal"),
                s(r, "domains")
            ))
        },
    },
    Variant {
        name: "name2_params",
        what: "name2 plus property names",
        doc: |t| {
            format!(
                "{} {} {} {} {}",
                t.name,
                own_name(t),
                t.description,
                t.domains.join(" "),
                props(t, false)
            )
        },
        query: |r| {
            format!(
                "{} {} {}",
                s(r, "looking_for"),
                s(r, "goal"),
                s(r, "domains")
            )
        },
    },
];

/// Ranks the node's tools for each request on stdin with each variant.
pub async fn search(cf: &ConfigFlags, a: SearchArgs) -> anyhow::Result<()> {
    if a.variants.iter().any(|v| v == "list") {
        for v in VARIANTS {
            println!("{:14} {}", v.name, v.what);
        }
        return Ok(());
    }
    let settings = config::load(cf, &a.model)?;
    let mut tools = setup::tools(&settings).await;
    if settings.preset != Some(config::Preset::Pi) {
        tools.extend(thumbs_script::tool::tools(setup::adapters(&settings).await));
    }
    let specs: Vec<ToolSpec> = tools
        .iter()
        .map(|t| t.spec())
        .filter(|s| !settings.disabled_tools.contains(&s.name))
        .collect();
    let requests: Vec<Value> = std::io::stdin()
        .lock()
        .lines()
        .map_while(Result::ok)
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(&l))
        .collect::<Result<_, _>>()?;
    let mut extra = std::collections::HashMap::new();
    if let Some(path) = &a.extra {
        for line in std::fs::read_to_string(path)?.lines() {
            let v: Value = serde_json::from_str(line)?;
            if let (Some(n), Some(t)) = (v["name"].as_str(), v["text"].as_str()) {
                extra.insert(n.to_string(), t.to_string());
            }
        }
    }
    for name in &a.variants {
        let Some(v) = VARIANTS.iter().find(|v| v.name == name) else {
            anyhow::bail!("no variant {name}; `--variant list` names them");
        };
        if v.name == "core" {
            let shared: Vec<std::sync::Arc<ToolSpec>> =
                specs.iter().cloned().map(std::sync::Arc::new).collect();
            let index = thumbs_core::search::Lexical::new(&shared, a.k1, a.b);
            for (i, r) in requests.iter().enumerate() {
                let req: SearchRequest = serde_json::from_value(r.clone()).unwrap_or_default();
                let found: Vec<&str> = index
                    .rank_in(&(v.query)(r), &req.looking_for, in_scope(&req, &shared))
                    .into_iter()
                    .take(a.k)
                    .map(|j| specs[j].name.as_str())
                    .collect();
                let id = r.get("id").cloned().unwrap_or(json!(i));
                println!("{}", json!({"id": id, "variant": v.name, "found": found}));
            }
            continue;
        }
        let docs: Vec<String> = specs
            .iter()
            .map(|t| match extra.get(&t.name) {
                Some(x) => format!("{} {x}", (v.doc)(t)),
                None => (v.doc)(t),
            })
            .collect();
        let mut index = Bm25::new(&docs);
        (index.k1, index.b) = (a.k1, a.b);
        for (i, r) in requests.iter().enumerate() {
            let found: Vec<&str> = index
                .rank(&(v.query)(r))
                .into_iter()
                .take(a.k)
                .map(|j| specs[j].name.as_str())
                .collect();
            let id = r.get("id").cloned().unwrap_or(json!(i));
            println!("{}", json!({"id": id, "variant": v.name, "found": found}));
        }
    }
    Ok(())
}

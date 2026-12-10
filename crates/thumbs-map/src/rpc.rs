//! APIs whose calls are names rather than paths: tRPC, where `a.b.c.useQuery()`
//! is `GET /api/trpc/a.b.c`; XRPC, where a method's id is its path; and
//! Connect, where a service lists its methods.

use std::collections::BTreeMap;

use crate::eval::{Val, World};
use crate::ir::{Key, Kind, Node};
use crate::{Op, Protocol};

const ASKS: &[&str] = &[
    "useQuery",
    "useInfiniteQuery",
    "useSuspenseQuery",
    "useSuspenseInfiniteQuery",
    "query",
    "queryOptions",
    "prefetch",
    "fetch",
    "ensureData",
    "invalidate",
    "refetch",
    "getData",
    "setData",
    "usePrefetchQuery",
];
const CHANGES: &[&str] = &["useMutation", "mutate", "mutationOptions"];

/// `a.b.c` as its names, outermost last.
fn chain(w: &World, mut n: Node, out: &mut Vec<Box<str>>) -> Node {
    while let Kind::Member(o, k) = w.p.kind(n) {
        out.push(k.clone());
        n = *o;
    }
    out.reverse();
    n
}

pub fn find(w: &World) -> Vec<Op> {
    let mut out: BTreeMap<String, Op> = BTreeMap::new();
    let mut put = |w: &World, n: Node, protocol, method: &str, path: String, body: Vec<String>| {
        let at = w.p.at[n as usize];
        let op = out.entry(path.clone()).or_insert_with(|| Op {
            protocol,
            method: method.into(),
            path,
            file: w.p.files[at.0 as usize].url.clone(),
            at: at.1,
            sure: 2,
            ..Op::default()
        });
        if method == "POST" {
            op.method = "POST".into();
        }
        op.seen += 1;
        for b in body {
            if crate::find::word(&b) && !op.body.contains(&b) {
                op.body.push(b);
            }
        }
    };
    let mut base = None;
    let mut trpc = false;
    for k in &w.p.nodes {
        if let Kind::Str(s) = k {
            trpc |= &**s == "trpc" || s.contains("trpc_") || s.contains("trpc-");
            if s.contains("/trpc") && s.len() < 60 && base.is_none() && !s.contains("github") {
                base = Some(s.trim_end_matches('/').to_string());
            }
        }
    }
    let base = base.unwrap_or("/api/trpc".into());
    let mut found: Vec<(Node, bool, Vec<Box<str>>)> = Vec::new();
    for (n, _) in &w.p.calls {
        let Kind::Call(c, args) = w.p.kind(*n) else {
            continue;
        };
        let Kind::Member(o, last) = w.p.kind(*c) else {
            continue;
        };
        if trpc {
            let changes = CHANGES.contains(&&**last);
            if changes || ASKS.contains(&&**last) {
                let mut names = Vec::new();
                let root = chain(w, *o, &mut names);
                // What a minifier called the module and the proxy in it.
                let short = names.iter().take_while(|k| k.len() <= 2).count();
                names.drain(..short);
                if let Kind::Call(..) | Kind::Id(_) = w.p.kind(root)
                    && names.len() >= 2
                    && names
                        .iter()
                        .all(|k| k.len() > 1 && !k.starts_with('#') && &**k != "current")
                {
                    found.push((*n, changes, names));
                }
            }
        }
        // XRPC: x.query("app.site.thing.getIt", ...)
        if matches!(&**last, "query" | "procedure")
            && let Some(a) = args.first()
            && let Some(id) = w.ask(*a, &None).text()
            && id.split('.').count() >= 4
            && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '.')
        {
            let method = if &**last == "query" { "GET" } else { "POST" };
            put(w, *n, Protocol::Rest, method, format!("/xrpc/{id}"), vec![]);
        }
    }
    let sure = found.iter().any(|(_, c, _)| *c);
    if trpc && sure {
        for (n, changes, names) in found {
            let Kind::Call(_, args) = w.p.kind(n) else {
                continue;
            };
            let body = args
                .first()
                .map(|a| w.keys(&w.ask(*a, &None)))
                .unwrap_or_default()
                .into_iter()
                .map(|k| k.0)
                .filter(|k| {
                    !k.starts_with("on")
                        && ![
                            "enabled",
                            "staleTime",
                            "trpc",
                            "retry",
                            "refetchOnWindowFocus",
                        ]
                        .contains(&k.as_str())
                })
                .collect();
            let path = format!("{base}/{}", names.join("."));
            put(
                w,
                n,
                Protocol::Trpc,
                if changes { "POST" } else { "GET" },
                path,
                body,
            );
        }
    }
    for (n, _) in &w.p.objects {
        let Kind::Object(props) = w.p.kind(*n) else {
            continue;
        };
        let get = |k: &str| {
            props.iter().find_map(|p| match &p.key {
                Key::Name(x) if &**x == k => Some(p.value),
                _ => None,
            })
        };
        w.refuel();
        if let (Some(t), Some(m)) = (get("typeName"), get("methods"))
            && let Some(t) = w.ask(t, &None).text()
            && t.contains('.')
        {
            for (_, v, env) in w.keys(&w.ask(m, &None)) {
                let v = w.ask(v, &env);
                if let Val::Object(..) = &v
                    && let Some(name) = w.get(&v, "name", 0).text()
                {
                    put(
                        w,
                        *n,
                        Protocol::Connect,
                        "POST",
                        format!("/{t}/{name}"),
                        vec![],
                    );
                }
            }
        }
    }
    out.into_values().collect()
}

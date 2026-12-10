//! Mapping a published API into an adapter's operations, by rule rather than
//! by a model: one operation per method and path in an OpenAPI document.
//! This is the granular tier, the whole API as tools.  Saved tools are
//! the tier a model writes on top of it, in the same Lua.

use std::collections::BTreeMap;

use serde_json::Value as Json;

use crate::adapter::lua_str;

/// What an operation's description keeps: enough to search on, short
/// enough that a thousand of them stay cheap to list.
const DESCRIPTION: usize = 240;

/// The methods an operation can have, in the order OpenAPI lists them.
const METHODS: &[&str] = &["get", "post", "put", "patch", "delete"];

/// One mapped operation, before it becomes Lua.
#[derive(Clone, Debug, PartialEq)]
pub struct Mapped {
    pub name: String,
    pub method: String,
    pub path: String,
    pub query: Vec<String>,
    pub description: String,
}

/// The API's base URL and hosts, from its first server.
pub fn base(doc: &Json) -> Option<(String, String)> {
    let url = match doc["servers"][0]["url"].as_str() {
        Some(u) => u.trim_end_matches('/').to_string(),
        // Swagger 2.0: a host, a base path and schemes, https if offered.
        None => {
            let host = doc["host"].as_str()?;
            let schemes = doc["schemes"].as_array();
            let scheme = match schemes {
                Some(s) if !s.iter().any(|x| x == "https") => s[0].as_str().unwrap_or("https"),
                _ => "https",
            };
            let path = doc["basePath"].as_str().unwrap_or("").trim_end_matches('/');
            format!("{scheme}://{host}{path}")
        }
    };
    let url = url.as_str();
    let rest = url.split_once("://")?.1;
    let host = rest.split('/').next()?.to_string();
    (!host.is_empty()).then(|| (url.to_string(), host))
}

/// Every operation in `doc`, named from its operationId, or from its method
/// and path when it has none.  Names are letters, digits and _, unique, and
/// short enough to be a tool name after the adapter's prefix.
pub fn operations(doc: &Json, prefix_len: usize) -> Vec<Mapped> {
    let mut out = Vec::new();
    let mut seen = BTreeMap::<String, usize>::new();
    let Some(paths) = doc["paths"].as_object() else {
        return out;
    };
    for (path, item) in paths {
        let shared = item["parameters"].as_array().cloned().unwrap_or_default();
        for method in METHODS {
            let op = &item[*method];
            if !op.is_object() {
                continue;
            }
            let raw = op["operationId"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| format!("{method}_{path}"));
            let mut name = ident(&raw, 64 - prefix_len - 1);
            let n = seen.entry(name.clone()).or_default();
            *n += 1;
            if *n > 1 {
                name = format!("{}_{n}", ident(&raw, 64 - prefix_len - 4));
            }
            let mut query = Vec::new();
            for p in shared
                .iter()
                .chain(op["parameters"].as_array().into_iter().flatten())
            {
                let p = resolve(doc, p);
                if p["in"] == "query"
                    && let Some(q) = p["name"].as_str()
                    && !query.iter().any(|x| x == q)
                {
                    query.push(q.to_string());
                }
            }
            out.push(Mapped {
                name,
                method: method.to_ascii_uppercase(),
                path: path.clone(),
                query,
                description: describe(op),
            });
        }
    }
    out
}

/// A `$ref` to a parameter, followed one step, as most documents need.
fn resolve<'a>(doc: &'a Json, p: &'a Json) -> &'a Json {
    let Some(r) = p["$ref"].as_str() else {
        return p;
    };
    let mut v = doc;
    for part in r.trim_start_matches("#/").split('/') {
        v = &v[part];
    }
    v
}

/// The summary, then the description's first sentence, cut to size.
fn describe(op: &Json) -> String {
    let summary = op["summary"].as_str().unwrap_or("").trim();
    let more = op["description"].as_str().unwrap_or("").trim();
    let first = more
        .split("\n\n")
        .next()
        .unwrap_or("")
        .split(". ")
        .next()
        .unwrap_or("")
        .trim();
    let text = match (summary.is_empty(), first.is_empty()) {
        (false, false) if !summary.eq_ignore_ascii_case(first.trim_end_matches('.')) => {
            format!("{}. {}", summary.trim_end_matches('.'), first)
        }
        (false, _) => summary.to_string(),
        _ => first.to_string(),
    };
    let text = text.replace(['\n', '\r'], " ");
    match text.char_indices().nth(DESCRIPTION) {
        Some((i, _)) => format!("{}...", &text[..i]),
        None => text,
    }
}

/// `raw` as letters, digits and _, lowercased, at most `max` bytes.
pub(crate) fn ident(raw: &str, max: usize) -> String {
    let mut s = String::new();
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() {
            s.push(c.to_ascii_lowercase());
        } else if !s.ends_with('_') && !s.is_empty() {
            s.push('_');
        }
    }
    let s = s.trim_end_matches('_');
    s.chars()
        .take(max.max(8))
        .collect::<String>()
        .trim_end_matches('_')
        .to_string()
}

/// The adapter's manifest: Lua returning a table, with every operation.
pub fn manifest(
    name: &str,
    description: &str,
    base_url: &str,
    hosts: &[String],
    ops: &[Mapped],
    auth: Option<&str>,
) -> String {
    let mut out = String::new();
    out.push_str("-- Mapped from a published API description; edit by mapping again.\n");
    out.push_str("return {\n");
    out.push_str(&format!("  name = {},\n", lua_str(name)));
    out.push_str(&format!("  description = {},\n", lua_str(description)));
    let hosts: Vec<String> = hosts.iter().map(|h| lua_str(h)).collect();
    out.push_str(&format!("  hosts = {{{}}},\n", hosts.join(", ")));
    out.push_str(&format!("  base_url = {},\n", lua_str(base_url)));
    if let Some(a) = auth {
        out.push_str(&format!("  auth = {a},\n"));
    }
    out.push_str("  operations = {\n");
    for op in ops {
        let query: Vec<String> = op.query.iter().map(|q| lua_str(q)).collect();
        out.push_str(&format!(
            "    {} = {{method = {}, path = {}, query = {{{}}}, description = {}}},\n",
            op.name,
            lua_str(&op.method),
            lua_str(&op.path),
            query.join(", "),
            lua_str(&op.description),
        ));
    }
    out.push_str("  },\n}\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn doc() -> Json {
        json!({
            "servers": [{"url": "https://api.example.com/"}],
            "components": {"parameters": {"per-page": {"name": "per_page", "in": "query"}}},
            "paths": {
                "/repos/{owner}/{repo}/pulls": {
                    "parameters": [{"name": "owner", "in": "path"}, {"name": "repo", "in": "path"}],
                    "get": {
                        "operationId": "pulls/list",
                        "summary": "List pull requests",
                        "description": "Lists pull requests in a repository. More words here.",
                        "parameters": [{"name": "state", "in": "query"}, {"$ref": "#/components/parameters/per-page"}]
                    },
                    "post": {"operationId": "pulls/create", "summary": "Create a pull request"}
                },
                "/user": {"get": {"summary": "Get the authenticated user"}}
            }
        })
    }

    #[test]
    fn every_method_and_path_becomes_an_operation() {
        let ops = operations(&doc(), 6);
        let names: Vec<&str> = ops.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(names, ["pulls_list", "pulls_create", "get_user"]);
        assert_eq!(ops[0].query, ["state", "per_page"]);
        assert_eq!(ops[0].method, "GET");
        assert_eq!(
            ops[0].description,
            "List pull requests. Lists pull requests in a repository"
        );
        assert_eq!(
            base(&doc()).unwrap(),
            ("https://api.example.com".into(), "api.example.com".into())
        );
    }

    #[test]
    fn names_stay_unique_and_short() {
        let mut d = doc();
        d["paths"]["/a"] = json!({"get": {"operationId": "pulls/list"}});
        d["paths"]["/b"] = json!({"get": {"operationId": "x".repeat(200)}});
        let ops = operations(&d, 6);
        assert!(ops.iter().any(|o| o.name == "pulls_list_2"));
        assert!(ops.iter().all(|o| o.name.len() + 7 <= 64));
    }

    #[test]
    fn the_manifest_is_lua_the_adapter_loads() {
        let ops = operations(&doc(), 6);
        let lua = manifest(
            "github",
            "GitHub",
            "https://api.example.com",
            &["api.example.com".into()],
            &ops,
            None,
        );
        assert!(
            lua.contains("pulls_list = {method = \"GET\", path = \"/repos/{owner}/{repo}/pulls\"")
        );
        assert!(lua.contains("query = {\"state\", \"per_page\"}"));
    }
}

//! Tool search (rule 10): the `tool_search` and `tool_call` builtins' specs,
//! the `Searcher` trait and the two searchers core ships, `all` and `lexical`.

use std::collections::HashMap;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;
use thumbs_proto::ToolSpec;

pub const TOOL_SEARCH: &str = "tool_search";
pub const TOOL_CALL: &str = "tool_call";

const TOOL_SEARCH_DESC: &str = "Find tools you don't have yet. Say what you're looking for, the goal \
behind it, and any domains it touches (such as github.com). Found tools come back with their \
input schemas; call them with tool_call.";

const TOOL_CALL_DESC: &str = "Call a tool that tool_search found, by name, with its input as a JSON \
object matching the schema tool_search returned.";

/// What every `tool_search` call says about itself.
#[derive(Deserialize, Clone, Debug, Default)]
pub struct SearchRequest {
    pub looking_for: String,
    #[serde(default)]
    pub goal: String,
    #[serde(default)]
    pub domains: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct SearchResult {
    /// Tool names, best first.
    pub found: Vec<String>,
    /// Shown to the model under the results, such as why nothing matched.
    pub note: Option<String>,
}

/// Picks tools from `candidates`, the registry minus what the session has
/// loaded.  Async because a searcher may route to an agent or build a tool.
#[async_trait]
pub trait Searcher: Send + Sync {
    fn name(&self) -> String;
    async fn search(&self, req: &SearchRequest, candidates: &[ToolSpec]) -> SearchResult;
}

/// Returns every candidate.  The far end of rule 10's range.
pub struct AllSearcher;

#[async_trait]
impl Searcher for AllSearcher {
    fn name(&self) -> String {
        "all".into()
    }
    async fn search(&self, _req: &SearchRequest, candidates: &[ToolSpec]) -> SearchResult {
        SearchResult {
            found: candidates.iter().map(|t| t.name.clone()).collect(),
            note: None,
        }
    }
}

/// BM25 over each tool's name, description and domains, top 8.
pub struct LexicalSearcher;

const TOP_K: usize = 8;

#[async_trait]
impl Searcher for LexicalSearcher {
    fn name(&self) -> String {
        "lexical".into()
    }
    async fn search(&self, req: &SearchRequest, candidates: &[ToolSpec]) -> SearchResult {
        let query = format!("{} {} {}", req.looking_for, req.goal, req.domains.join(" "));
        let docs: Vec<String> = candidates
            .iter()
            .map(|t| format!("{} {} {}", t.name, t.description, t.domains.join(" ")))
            .collect();
        let found: Vec<String> = bm25(&query, &docs)
            .into_iter()
            .take(TOP_K)
            .map(|i| candidates[i].name.clone())
            .collect();
        let note = found
            .is_empty()
            .then(|| "No tools matched. Try other words.".to_string());
        SearchResult { found, note }
    }
}

/// Words, with camelCase split (`listAccounts` is list and accounts) and
/// plurals folded (accounts, account), so a name matches the words of a query.
fn tokens(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    for w in s
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        let mut word = String::new();
        let mut prev_lower = false;
        for c in w.chars() {
            if c.is_uppercase() && prev_lower {
                out.push(stem(&word));
                word.clear();
            }
            prev_lower = c.is_lowercase() || c.is_ascii_digit();
            word.extend(c.to_lowercase());
        }
        out.push(stem(&word));
    }
    out
}

fn stem(w: &str) -> String {
    if w.len() > 4 && w.ends_with("ies") {
        format!("{}y", &w[..w.len() - 3])
    } else if w.len() > 3 && w.ends_with('s') && !w.ends_with("ss") && !w.ends_with("us") {
        w[..w.len() - 1].to_string()
    } else {
        w.to_string()
    }
}

/// Indices of `docs` with a positive score for `query`, best first.
pub fn bm25(query: &str, docs: &[String]) -> Vec<usize> {
    const K1: f64 = 1.2;
    const B: f64 = 0.75;
    let docs: Vec<Vec<String>> = docs.iter().map(|d| tokens(d)).collect();
    let n = docs.len() as f64;
    let avg = docs.iter().map(Vec::len).sum::<usize>() as f64 / n.max(1.0);
    let mut df: HashMap<&str, f64> = HashMap::new();
    for d in &docs {
        let mut seen: Vec<&str> = d.iter().map(String::as_str).collect();
        seen.sort_unstable();
        seen.dedup();
        for t in seen {
            *df.entry(t).or_default() += 1.0;
        }
    }
    let mut q = tokens(query);
    q.sort_unstable();
    q.dedup();
    let mut scored: Vec<(usize, f64)> = docs
        .iter()
        .enumerate()
        .map(|(i, d)| {
            let len = d.len() as f64;
            let score = q
                .iter()
                .filter_map(|t| {
                    let tf = d.iter().filter(|w| *w == t).count() as f64;
                    let df = *df.get(t.as_str())?;
                    let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();
                    Some(idf * tf * (K1 + 1.0) / (tf + K1 * (1.0 - B + B * len / avg.max(1.0))))
                })
                .sum::<f64>();
            (i, score)
        })
        .filter(|(_, s)| *s > 0.0)
        .collect();
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    scored.into_iter().map(|(i, _)| i).collect()
}

pub fn tool_search_spec() -> ToolSpec {
    ToolSpec {
        name: TOOL_SEARCH.into(),
        description: TOOL_SEARCH_DESC.into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "looking_for": {"type": "string", "description": "What the tool should do"},
                "goal": {"type": "string", "description": "Why you need it: the task behind the search"},
                "domains": {"type": "array", "items": {"type": "string"},
                            "description": "Services or sites it touches, such as github.com"}
            },
            "required": ["looking_for", "goal"]
        }),
        version: 1,
        source: "builtin".into(),
        domains: vec![],
        chest: None,
    }
}

pub fn tool_call_spec() -> ToolSpec {
    ToolSpec {
        name: TOOL_CALL.into(),
        description: TOOL_CALL_DESC.into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "The found tool's name"},
                "input": {"type": "object", "description": "The tool's input"}
            },
            "required": ["name", "input"]
        }),
        version: 1,
        source: "builtin".into(),
        domains: vec![],
        chest: None,
    }
}

pub fn is_builtin(name: &str) -> bool {
    name == TOOL_SEARCH || name == TOOL_CALL
}

/// The text a search hands the model.  Inline loading carries each schema,
/// because the schema never enters the tool list (rule 11).
pub fn render(found: &[ToolSpec], note: Option<&str>, inline: bool) -> String {
    let mut out = if found.is_empty() {
        "Found no tools.".to_string()
    } else if inline {
        format!(
            "Found {} tool(s). Call one with tool_call {{\"name\": \"<name>\", \"input\": {{...}}}}.",
            found.len()
        )
    } else {
        format!(
            "Found {} tool(s). They are now in your tool list; call them directly.",
            found.len()
        )
    };
    for t in found {
        out.push_str(&format!("\n\n## {}\n{}", t.name, t.description));
        if !t.domains.is_empty() {
            out.push_str(&format!("\ndomains: {}", t.domains.join(", ")));
        }
        if inline {
            out.push_str(&format!("\ninput schema: {}", t.input_schema));
        }
    }
    if let Some(n) = note {
        out.push_str(&format!("\n\n{n}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(name: &str, desc: &str) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: desc.into(),
            input_schema: json!({"type": "object"}),
            version: 1,
            source: "builtin".into(),
            domains: vec![],
            chest: None,
        }
    }

    #[tokio::test]
    async fn lexical_ranks_the_matching_tool_first() {
        let tools = vec![
            spec("read", "Read a file from disk"),
            spec(
                "strava_rides",
                "List recent rides with distance and elevation",
            ),
            spec("bash", "Run a shell command"),
        ];
        let req = SearchRequest {
            looking_for: "recent rides with elevation".into(),
            goal: "summarize training".into(),
            domains: vec!["strava.com".into()],
        };
        let r = LexicalSearcher.search(&req, &tools).await;
        assert_eq!(r.found, vec!["strava_rides"]);
        let none = LexicalSearcher
            .search(
                &SearchRequest {
                    looking_for: "zebra".into(),
                    ..Default::default()
                },
                &tools,
            )
            .await;
        assert!(none.found.is_empty() && none.note.is_some());
    }

    #[test]
    fn camel_case_names_and_plurals_match_a_query_words() {
        assert_eq!(
            tokens("crm__listOpportunities"),
            ["crm", "list", "opportunity"]
        );
        let docs = vec![
            "crm__listOpportunities".to_string(),
            "crm__getAccount".to_string(),
        ];
        assert_eq!(bm25("list the opportunity", &docs), [0]);
        assert_eq!(bm25("accounts", &docs), [1]);
    }

    #[test]
    fn render_inline_has_schema() {
        let s = render(&[spec("x", "does x")], None, true);
        assert!(s.contains("tool_call") && s.contains("input schema"));
        assert!(!render(&[spec("x", "does x")], None, false).contains("input schema"));
    }
}

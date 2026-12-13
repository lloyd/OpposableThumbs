//! Tool search (rule 10): the `tool_search` and `tool_call` builtins' specs,
//! the `Searcher` trait and the two searchers core ships, `all` and `lexical`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;
use thumbs_proto::ToolSpec;

pub const TOOL_SEARCH: &str = "tool_search";
pub const TOOL_CALL: &str = "tool_call";

const TOOL_SEARCH_DESC: &str = "Find tools you don't have yet. Say what you're looking for, the goal \
behind it, and any domains it touches (such as github.com). Search for one kind of tool at a \
time: a task that needs two different lookups needs two searches, which can go in one turn. \
If you know the name of the tool or command you want, put it in looking_for. \
Found tools come back with their input schemas; call them with tool_call.";

const TOOL_CALL_DESC: &str = "Call a tool that tool_search found, by name, with its input as a JSON \
object matching the schema tool_search returned.";

/// What every `tool_search` call says about itself.
#[derive(Deserialize, Clone, Debug, Default)]
pub struct SearchRequest {
    pub looking_for: String,
    #[serde(default)]
    pub goal: String,
    #[serde(default, deserialize_with = "one_or_many")]
    pub domains: Vec<String>,
}

/// A list, or one string as a list of one: models often send a lone domain
/// bare, and refusing it costs a model call.
fn one_or_many<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Domains {
        One(String),
        Many(Vec<String>),
    }
    Ok(match Domains::deserialize(d)? {
        Domains::One(s) => vec![s],
        Domains::Many(v) => v,
    })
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
    async fn search(&self, req: &SearchRequest, candidates: &[Arc<ToolSpec>]) -> SearchResult;
}

/// Returns every candidate.  The far end of rule 10's range.
pub struct AllSearcher;

#[async_trait]
impl Searcher for AllSearcher {
    fn name(&self) -> String {
        "all".into()
    }
    async fn search(&self, _req: &SearchRequest, candidates: &[Arc<ToolSpec>]) -> SearchResult {
        SearchResult {
            found: candidates.iter().map(|t| t.name.clone()).collect(),
            note: None,
        }
    }
}

/// BM25 over each tool's name, description and domains, top 6, with k1 2
/// and b 1: on 157 real searches over 31,161 tools, labeled by hand, a right
/// tool made the top 8 76% of the time, against 73% at 1.2 and 0.75.
/// Adding input names helped on generated requests and hurt on real ones
/// (54%), so it doesn't (`thumbs search`).
pub struct LexicalSearcher;

/// Six, not eight: on 415 real searches the top 6 held a right tool 80% of
/// the time against 81% for the top 8, and sessions passed as many tasks with
/// 3-6% fewer tokens in.  Five made a weak model search again.
const TOP_K: usize = 6;

/// How many tools a search that names them puts first.
const NAMED_FIRST: usize = 3;

/// BM25's settings for tool text: k1 2 and b 1 put a right tool in the top
/// 8 for 76% of 157 real searches, against 73% at the usual 1.2 and 0.75.
pub const K1: f64 = 2.0;
pub const B: f64 = 1.0;

/// The last index built and the candidates it was built from, since
/// building one over tens of thousands of tools costs more than a search.
static INDEX: Mutex<Option<(u64, Arc<Lexical>)>> = Mutex::new(None);

/// The text a tool is found by.
pub fn search_text(t: &ToolSpec) -> String {
    format!("{} {} {}", t.name, t.description, t.domains.join(" "))
}

/// What the lexical searcher ranks with: BM25 over each tool's text, and
/// when tools carry keywords, BM25 over text and keywords too, the two
/// fused by reciprocal rank.  Keywords alone pull in tools a request words
/// differently but push down the exact match; fused, on 415 real searches
/// over 31,161 tools, a right tool came first 50% of the time (49% without
/// keywords) and made the top 3 70% of the time (59%).
///
/// Each index also ranks `looking_for` alone, and all four lists are fused:
/// what the tool should do then counts for more than the goal and domains
/// around it, whose words would otherwise outvote it.  On 3,292 real
/// searches a right tool made the top 3 78% of the time, against 75%
/// (72% against 69% without keywords), and on searches from tasks added
/// after it was chosen it was even at the depths a search shows.
///
/// Tools with the same description are one tool under several names (a
/// program keeps its old commands working), so a search shows only the first
/// that ranks and spends no more of its 6 on the others.
///
/// A search whose `looking_for` names a tool, every word of its name but the
/// first (`pulls list` for `github_pulls_list`), gets it first, up to three of
/// them, since agents name the commands they know.  On 3,292 real searches that put a
/// right tool in the top 3 75% of the time, against 72%.  Those whose name
/// is written out word for word go ahead of those whose words are scattered
/// through the request ("groups I am a member of" names `members list` too):
/// on searches from tasks nothing was tuned on, the top 3 went from 67% to 74%.
pub struct Lexical {
    plain: Bm25,
    with_keywords: Option<Bm25>,
    /// Each tool's first tool with the same description.
    same: Vec<u32>,
    /// Each tool's name words but the first, when there are two or more.
    names: Vec<Vec<String>>,
}

impl Lexical {
    pub fn new(tools: &[Arc<ToolSpec>], k1: f64, b: f64) -> Lexical {
        let bm25 = |docs: Vec<String>| {
            let mut idx = Bm25::new(&docs);
            (idx.k1, idx.b) = (k1, b);
            idx
        };
        let plain = bm25(tools.iter().map(|t| search_text(t)).collect());
        let with_keywords = tools.iter().any(|t| !t.keywords.is_empty()).then(|| {
            bm25(
                tools
                    .iter()
                    .map(|t| format!("{} {}", search_text(t), t.keywords))
                    .collect(),
            )
        });
        let mut first: HashMap<&str, u32> = HashMap::new();
        let same = tools
            .iter()
            .enumerate()
            .map(|(i, t)| match t.description.as_str() {
                "" => i as u32,
                d => *first.entry(d).or_insert(i as u32),
            })
            .collect();
        let names = tools
            .iter()
            .map(|t| tokens(&t.name).into_iter().skip(1).collect::<Vec<_>>())
            .map(|n| if n.len() >= 2 { n } else { vec![] })
            .collect();
        Lexical {
            plain,
            with_keywords,
            same,
            names,
        }
    }

    /// Indices of the tools that match `query`, best first, the first few
    /// that `naming` names ahead of the rest.
    pub fn rank(&self, query: &str, naming: &str) -> Vec<usize> {
        self.rank_in(query, naming, |_| true)
    }

    /// `rank` among only the tools `keep` allows, when it allows any of the
    /// matches.  Narrowing comes before naming, so a search inside one system
    /// fills the named places from that system, not from lookalikes elsewhere.
    pub fn rank_in(&self, query: &str, naming: &str, keep: impl Fn(usize) -> bool) -> Vec<usize> {
        let said = tokens(naming);
        let words: HashSet<&str> = said.iter().map(String::as_str).collect();
        let mut ranked = self.ranked(query, naming);
        if ranked.iter().any(|&i| keep(i)) {
            ranked.retain(|&i| keep(i));
        }
        let mut named: Vec<usize> = ranked
            .iter()
            .copied()
            .filter(|&i| {
                let n = &self.names[i];
                !n.is_empty() && n.iter().all(|w| words.contains(w.as_str()))
            })
            .collect();
        // A name written out word for word beats one whose words are scattered.
        named.sort_by_key(|&i| {
            !said
                .windows(self.names[i].len())
                .any(|w| w == self.names[i])
        });
        named.truncate(NAMED_FIRST);
        ranked.retain(|i| !named.contains(i));
        ranked.splice(0..0, named);
        let mut shown = HashSet::new();
        ranked
            .into_iter()
            .filter(|&i| shown.insert(self.same[i]))
            .collect()
    }

    /// Each index ranks the whole query and `naming` alone, and the lists
    /// are fused, so what the tool should do counts for more than the task
    /// around it without the task's words going unheard.
    fn ranked(&self, query: &str, naming: &str) -> Vec<usize> {
        let mut lists = vec![self.plain.rank(query), self.plain.rank(naming)];
        if let Some(kw) = &self.with_keywords {
            lists.extend([kw.rank(query), kw.rank(naming)]);
        }
        let mut score: HashMap<usize, f64> = HashMap::new();
        for ranked in lists {
            for (r, i) in ranked.into_iter().enumerate() {
                *score.entry(i).or_default() += 1.0 / (r as f64 + 1.0);
            }
        }
        let mut fused: Vec<(usize, f64)> = score.into_iter().collect();
        fused.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        fused.into_iter().map(|(i, _)| i).collect()
    }
}

fn index(candidates: &[Arc<ToolSpec>]) -> Arc<Lexical> {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for t in candidates {
        (&t.name, t.version).hash(&mut h);
    }
    let key = h.finish();
    let mut cache = INDEX.lock().unwrap();
    if let Some((k, idx)) = cache.as_ref()
        && *k == key
    {
        return idx.clone();
    }
    let idx = Arc::new(Lexical::new(candidates, K1, B));
    *cache = Some((key, idx.clone()));
    idx
}

#[async_trait]
impl Searcher for LexicalSearcher {
    fn name(&self) -> String {
        "lexical".into()
    }
    async fn search(&self, req: &SearchRequest, candidates: &[Arc<ToolSpec>]) -> SearchResult {
        let query = format!("{} {} {}", req.looking_for, req.goal, req.domains.join(" "));
        let found: Vec<String> = index(candidates)
            .rank_in(&query, &req.looking_for, in_scope(req, candidates))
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

/// Words, with camelCase split (`listAccounts` is list and accounts), so a
/// name matches the words of a query.  Folding plurals as well helped on 286
/// tools and hurt on 54,667, and on 415 real searches over 31,161 tools it
/// took the top 8 from 81% to 73%, so it doesn't.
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
                out.push(std::mem::take(&mut word));
            }
            prev_lower = c.is_lowercase() || c.is_ascii_digit();
            word.extend(c.to_lowercase());
        }
        out.push(word);
    }
    out
}

/// Indices of `docs` with a positive score for `query`, best first.
pub fn bm25(query: &str, docs: &[String]) -> Vec<usize> {
    Bm25::new(docs).rank(query)
}

/// A BM25 index over documents, built once and ranked against many queries,
/// since tokenizing tens of thousands of tools costs more than a search.  It
/// is inverted, each term listing the documents it's in, so a query only
/// touches the documents that share a word with it.
pub struct Bm25 {
    /// Term-frequency saturation and length normalization, 1.2 and 0.75
    /// unless a bench sets them.
    pub k1: f64,
    pub b: f64,
    terms: HashMap<String, u32>,
    /// Each term's documents, with how often it's in each.
    postings: Vec<Vec<(u32, u32)>>,
    lens: Vec<f32>,
    avg: f64,
}

impl Bm25 {
    pub fn new(docs: &[String]) -> Bm25 {
        let mut terms: HashMap<String, u32> = HashMap::new();
        let mut postings: Vec<Vec<(u32, u32)>> = Vec::new();
        let mut lens = Vec::with_capacity(docs.len());
        for (i, d) in docs.iter().enumerate() {
            let words = tokens(d);
            lens.push(words.len() as f32);
            let mut tf: HashMap<String, u32> = HashMap::new();
            for w in words {
                *tf.entry(w).or_default() += 1;
            }
            for (t, n) in tf {
                let next = terms.len() as u32;
                let id = *terms.entry(t).or_insert(next);
                if id as usize == postings.len() {
                    postings.push(Vec::new());
                }
                postings[id as usize].push((i as u32, n));
            }
        }
        let avg = lens.iter().map(|&l| l as f64).sum::<f64>() / (docs.len() as f64).max(1.0);
        Bm25 {
            k1: 1.2,
            b: 0.75,
            terms,
            postings,
            lens,
            avg,
        }
    }

    /// Indices of the documents with a positive score, best first.  A word
    /// the query says twice counts twice: a request's key word tends to be in
    /// both what it's looking for and its goal.  On 3,292 real searches that
    /// put a right tool in the top 3 80% of the time, against 78%, and on 725
    /// nothing was tuned on, 78% against 74%.
    pub fn rank(&self, query: &str) -> Vec<usize> {
        let (k1, b) = (self.k1, self.b);
        let n = self.lens.len() as f64;
        let mut scores: HashMap<u32, f64> = HashMap::new();
        for t in &tokens(query) {
            let Some(&id) = self.terms.get(t) else {
                continue;
            };
            let docs = &self.postings[id as usize];
            let df = docs.len() as f64;
            let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();
            for &(d, tf) in docs {
                let len = self.lens[d as usize] as f64;
                let tf = tf as f64;
                let norm = k1 * (1.0 - b + b * len / self.avg.max(1.0));
                *scores.entry(d).or_default() += idf * tf * (k1 + 1.0) / (tf + norm);
            }
        }
        let mut scored: Vec<(usize, f64)> = scores
            .into_iter()
            .filter(|(_, s)| *s > 0.0)
            .map(|(d, s)| (d as usize, s))
            .collect();
        scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        scored.into_iter().map(|(i, _)| i).collect()
    }
}

/// Past this many systems the list in tool_search costs more than it tells.
const MAX_SYSTEMS: usize = 100;

/// The system a tool comes from: its adapter or its MCP server.
fn system(t: &ToolSpec) -> Option<&str> {
    t.chest.as_deref().or_else(|| t.source.strip_prefix("mcp:"))
}

/// The systems tools come from, sorted.
pub fn systems(specs: &[Arc<ToolSpec>]) -> Vec<String> {
    let mut out: Vec<String> = specs
        .iter()
        .filter_map(|t| system(t).map(Into::into))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The named systems a search's domains pick, lowercased, when tool_search
/// names them: a search for one of them shows only its tools.
fn within(req: &SearchRequest, candidates: &[Arc<ToolSpec>]) -> HashSet<String> {
    if req.domains.is_empty() {
        return HashSet::new();
    }
    let named = systems(candidates);
    if !(2..=MAX_SYSTEMS).contains(&named.len()) {
        return HashSet::new();
    }
    req.domains
        .iter()
        .map(|d| d.to_lowercase())
        .filter(|d| named.iter().any(|s| s.to_lowercase() == *d))
        .collect()
}

/// Whether a candidate is in a system the request names, for `rank_in`.
pub fn in_scope(req: &SearchRequest, candidates: &[Arc<ToolSpec>]) -> impl Fn(usize) -> bool {
    let within = within(req, candidates);
    move |i| {
        within.is_empty()
            || system(&candidates[i]).is_some_and(|s| within.contains(&s.to_lowercase()))
    }
}

/// tool_search, naming the connected systems when there are few enough to
/// read, each with what it says it holds when it says, so a model can tell
/// the system it wants from lookalikes.
pub fn tool_search_spec(systems: &[String], about: &BTreeMap<String, String>) -> ToolSpec {
    let mut description = TOOL_SEARCH_DESC.to_string();
    if (2..=MAX_SYSTEMS).contains(&systems.len()) {
        description += " Connected systems (put one in domains to search only it):";
        if systems.iter().any(|s| about.contains_key(s)) {
            for s in systems {
                description += &match about.get(s) {
                    Some(a) => format!("\n- {s}: {a}"),
                    None => format!("\n- {s}"),
                };
            }
        } else {
            description += &format!(" {}.", systems.join(", "));
        }
    }
    ToolSpec {
        name: TOOL_SEARCH.into(),
        description,
        input_schema: json!({
            "type": "object",
            "properties": {
                "looking_for": {"type": "string", "description": "The one thing the tool should do"},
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
        keywords: String::new(),
    }
}

/// Adds to tool_search's description the tools this session starts without,
/// by name under their system: a model that can't see a lookup it would use
/// makes do by paging through a list instead.
pub fn with_known(mut spec: ToolSpec, known: &[Arc<ToolSpec>]) -> ToolSpec {
    if known.is_empty() {
        return spec;
    }
    let mut by: std::collections::BTreeMap<&str, Vec<&str>> = Default::default();
    for t in known {
        let sys = system(t).unwrap_or("");
        let name = match sys {
            "" => t.name.as_str(),
            s => t
                .name
                .strip_prefix(s)
                .map_or(t.name.as_str(), |n| n.trim_start_matches('_')),
        };
        by.entry(sys).or_default().push(name);
    }
    spec.description += " Other tools connected, not in your list (search by name to get one):";
    for (sys, mut names) in by {
        names.sort();
        names.dedup();
        spec.description += &match sys {
            "" => format!("\n- {}", names.join(", ")),
            s => format!("\n- {s}: {}", names.join(", ")),
        };
    }
    spec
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
        keywords: String::new(),
    }
}

pub fn is_builtin(name: &str) -> bool {
    name == TOOL_SEARCH || name == TOOL_CALL
}

/// The text a search hands the model.  Inline loading carries each schema,
/// because the schema never enters the tool list (rule 11).
/// A search's answer.  The first `schemas` tools carry their input schema
/// and are called with `tool_call`; with none, the tools joined the tool
/// list (`loading = "list"`).
pub fn render(found: &[ToolSpec], note: Option<&str>, schemas: usize) -> String {
    let mut out = if found.is_empty() {
        "Found no tools.".to_string()
    } else if schemas > 0 {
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
    for (i, t) in found.iter().enumerate() {
        out.push_str(&format!("\n\n## {}\n{}", t.name, t.description));
        if !t.domains.is_empty() {
            out.push_str(&format!("\ndomains: {}", t.domains.join(", ")));
        }
        if i < schemas {
            out.push_str(&format!("\ninput schema: {}", t.input_schema));
        }
    }
    if schemas > 0 && found.len() > schemas {
        out.push_str(&format!(
            "\n\nOnly the first {schemas} show their input schema; search for another's exact name to see its own."
        ));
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
            keywords: String::new(),
        }
    }

    #[test]
    fn tool_search_names_the_systems_when_there_are_few() {
        let from = |source: &str, chest: Option<&str>| {
            Arc::new(ToolSpec {
                source: source.into(),
                chest: chest.map(Into::into),
                ..spec("t", "")
            })
        };
        let tools = [
            from("mcp:tracker", None),
            from("mcp:tracker", None),
            from("lua", Some("people")),
            from("builtin", None),
        ];
        let named = systems(&tools);
        assert_eq!(named, ["people", "tracker"]);
        let none = BTreeMap::new();
        assert!(
            tool_search_spec(&named, &none)
                .description
                .ends_with("search only it): people, tracker.")
        );
        let about = BTreeMap::from([("tracker".to_string(), "Tickets and projects.".to_string())]);
        assert!(
            tool_search_spec(&named, &about)
                .description
                .ends_with("it):\n- people\n- tracker: Tickets and projects.")
        );
        assert_eq!(
            tool_search_spec(&named[..1], &none).description,
            TOOL_SEARCH_DESC
        );
        let many: Vec<String> = (0..=MAX_SYSTEMS).map(|i| format!("s{i}")).collect();
        assert_eq!(tool_search_spec(&many, &none).description, TOOL_SEARCH_DESC);
    }

    #[tokio::test]
    async fn a_search_for_a_named_system_shows_only_its_tools() {
        let from = |server: &str, name: &str, desc: &str| {
            Arc::new(ToolSpec {
                source: format!("mcp:{server}"),
                ..spec(name, desc)
            })
        };
        let tools = vec![
            from(
                "lookalike",
                "lookalike__list_invoices",
                "List invoices by project",
            ),
            from("billing", "billing__invoices_list", "Invoices, filtered"),
        ];
        let search = |domains: Vec<&str>| SearchRequest {
            looking_for: "list invoices by project".into(),
            domains: domains.into_iter().map(Into::into).collect(),
            ..Default::default()
        };
        let none = LexicalSearcher.search(&search(vec![]), &tools).await.found;
        assert_eq!(none[0], "lookalike__list_invoices");
        let one = LexicalSearcher
            .search(&search(vec!["Billing"]), &tools)
            .await
            .found;
        assert_eq!(one, ["billing__invoices_list"]);
        let other = LexicalSearcher
            .search(&search(vec!["nowhere"]), &tools)
            .await
            .found;
        assert_eq!(other.len(), 2);
    }

    #[tokio::test]
    async fn a_search_inside_a_system_names_its_own_tools_first() {
        let from = |server: &str, name: &str, desc: &str| {
            Arc::new(ToolSpec {
                source: format!("mcp:{server}"),
                ..spec(name, desc)
            })
        };
        let mut tools = vec![
            from("a", "a__list_tickets", "List tickets in a."),
            from("b", "b__list_tickets", "List tickets in b."),
            from("c", "c__list_tickets", "List tickets in c."),
            from("tracker", "tracker__list_tickets", ""),
            from(
                "tracker",
                "tracker__search_tickets",
                "Search by text in the title, ignoring case, up to 20 at a time; pass the cursor back for more.",
            ),
        ];
        for verb in [
            "count", "export", "archive", "close", "open", "assign", "tag",
        ] {
            tools.push(from(
                "tracker",
                &format!("tracker__{verb}_tickets"),
                &format!("{verb} tickets list"),
            ));
        }
        let req = SearchRequest {
            looking_for: "search or list tickets".into(),
            domains: vec!["tracker".into()],
            ..Default::default()
        };
        let found = LexicalSearcher.search(&req, &tools).await.found;
        assert!(
            found[..3].contains(&"tracker__search_tickets".to_string()),
            "{found:?}"
        );
    }

    #[test]
    fn a_lone_domain_is_a_list_of_one() {
        let r: SearchRequest =
            serde_json::from_value(json!({"looking_for": "x", "domains": "github.com"})).unwrap();
        assert_eq!(r.domains, ["github.com"]);
        let r: SearchRequest = serde_json::from_value(json!({"looking_for": "x"})).unwrap();
        assert!(r.domains.is_empty());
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
        ]
        .into_iter()
        .map(Arc::new)
        .collect::<Vec<_>>();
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
    fn a_search_that_names_a_tool_gets_it_first() {
        let tools: Vec<Arc<ToolSpec>> = [
            spec("hub_members_list", "List members of a group, with roles"),
            spec("hub_group_list", "Groups"),
            spec("rides", "List rides"),
        ]
        .into_iter()
        .map(Arc::new)
        .collect();
        let idx = Lexical::new(&tools, K1, B);
        assert_eq!(idx.rank("list members of my group", "")[0], 0);
        let q = "hub.group list of my groups, members";
        assert_eq!(idx.rank(q, q)[0], 1);
        assert_eq!(
            idx.rank(q, "members list")[0],
            0,
            "what looking_for names, not the rest of the query"
        );
        assert_eq!(
            idx.rank("rides list", "rides list")[0],
            2,
            "a one-word name is never named"
        );
    }

    #[test]
    fn a_word_said_twice_counts_twice() {
        let docs = [
            "list the calendar's events".to_string(),
            "list a person's timezone".to_string(),
        ];
        let idx = Bm25::new(&docs);
        assert_eq!(
            idx.rank("list events timezone")[0],
            0,
            "a tie goes to the first"
        );
        assert_eq!(idx.rank("list events timezone, in their timezone")[0], 1);
    }

    #[test]
    fn a_name_written_out_beats_one_whose_words_are_scattered() {
        let tools: Vec<Arc<ToolSpec>> = [
            spec(
                "hub_member_list",
                "List my groups' members, a member at a time",
            ),
            spec(
                "hub_group_member_list",
                "List a group's members: am I a member of my groups",
            ),
            spec("hub_group_member", "Is a member in my groups"),
            spec("hub_group_list", "Groups"),
        ]
        .into_iter()
        .map(Arc::new)
        .collect();
        let idx = Lexical::new(&tools, K1, B);
        let ask = "hub.group list my groups (groups I am a member of)";
        assert_eq!(
            idx.ranked(ask, ask).iter().position(|&i| i == 3),
            Some(3),
            "on words alone it comes last, behind three tools the request also names"
        );
        assert_eq!(idx.rank(ask, ask)[0], 3);
    }

    #[test]
    fn what_the_tool_should_do_outweighs_the_task_around_it() {
        let tools: Vec<Arc<ToolSpec>> = [
            spec(
                "chat_post",
                "Post a chat message to a team channel about deploys",
            ),
            spec("pulls_list", "List open pull requests"),
        ]
        .into_iter()
        .map(Arc::new)
        .collect();
        let idx = Lexical::new(&tools, K1, B);
        let (looking_for, goal) = (
            "list open pull requests",
            "post a chat message to the team about deploys",
        );
        let query = format!("{looking_for} {goal}");
        assert_eq!(
            idx.plain.rank(&query)[0],
            0,
            "the task's words alone pick the chat tool"
        );
        assert_eq!(idx.rank(&query, looking_for)[0], 1);
    }

    #[test]
    fn one_tool_under_several_names_is_shown_once() {
        let tools: Vec<Arc<ToolSpec>> = [
            spec("rides_get", "List recent rides with distance"),
            spec("rides_view", "List recent rides with distance"),
            spec("runs", "List recent runs"),
            spec("a", ""),
            spec("b", ""),
        ]
        .into_iter()
        .map(Arc::new)
        .collect();
        let idx = Lexical::new(&tools, K1, B);
        assert_eq!(idx.rank("recent rides view", ""), [1, 2]);
        assert_eq!(
            idx.rank("a b", ""),
            [3, 4],
            "no description is no one's twin"
        );
    }

    #[test]
    fn camel_case_names_match_a_query_words() {
        assert_eq!(
            tokens("crm__listOpportunities"),
            ["crm", "list", "opportunities"]
        );
        let docs = vec![
            "crm__listOpportunities".to_string(),
            "crm__getAccount".to_string(),
        ];
        assert_eq!(bm25("list the opportunities", &docs), [0]);
        assert_eq!(bm25("get an account", &docs), [1]);
    }

    #[test]
    fn render_inline_has_schema() {
        let s = render(&[spec("x", "does x")], None, usize::MAX);
        assert!(s.contains("tool_call") && s.contains("input schema"));
        assert!(!render(&[spec("x", "does x")], None, 0).contains("input schema"));
    }

    #[test]
    fn only_the_first_few_carry_a_schema() {
        let found = [
            spec("a", "does a"),
            spec("b", "does b"),
            spec("c", "does c"),
        ];
        let s = render(&found, None, 1);
        assert_eq!(s.matches("\ninput schema: ").count(), 1);
        assert!(s.contains("## b\ndoes b") && s.contains("search for another's exact name"));
        assert!(!render(&found, None, 3).contains("exact name"));
    }

    /// Tools a learned start leaves behind search are still named in
    /// tool_search, under their system, so a lookup isn't made from a list.
    #[test]
    fn tool_search_names_the_tools_left_behind() {
        let t = |name: &str, src: &str| {
            Arc::new(ToolSpec {
                name: name.into(),
                description: String::new(),
                input_schema: json!({"type": "object"}),
                version: 1,
                source: src.into(),
                domains: vec![],
                chest: None,
                keywords: String::new(),
            })
        };
        let base = tool_search_spec(&[], &BTreeMap::new());
        assert_eq!(with_known(base.clone(), &[]).description, base.description);
        let d = with_known(
            base,
            &[
                t("tracker__search_tickets", "mcp:tracker"),
                t("tracker__get_user", "mcp:tracker"),
                t("my_script", "script"),
            ],
        )
        .description;
        assert!(d.contains("\n- tracker: get_user, search_tickets"), "{d}");
        assert!(d.contains("\n- my_script"), "{d}");
    }
}

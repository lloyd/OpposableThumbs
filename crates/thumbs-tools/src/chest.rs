//! Tool chests (E3, E4): the registry's tools in groups, each group one
//! text tool (rule 9) on the first tier.  Calling one asks a tier-two
//! agent that holds the group's tools and nothing else to do the job, and
//! its reply is the result.  How tools are grouped is the experiment: by
//! the server or adapter they came from (E3), or by domain (E4).

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::json;
use thumbs_core::sources::text_tool;
use thumbs_core::{Tool, ToolResult};
use thumbs_proto::ToolSpec;

/// The prompt every tier-two agent runs with (rule 17).
pub const TIER_TWO: &str = "You are the agent for one group of tools, and another agent asks \
you for things in words. Do what it asks with your tools, then reply with exactly what it said \
it wants back, and nothing more: no plan, no narration. Include ids and values exactly as the \
tools gave them. If your tools can't do it, say so in one sentence and say why. Change nothing \
you weren't asked to change.

Current date: {date}";

/// How the first tier's tools are grouped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChestsBy {
    /// One chest per MCP server or adapter.
    Source,
    /// One chest per a tool's first domain, falling back to its source.
    Domain,
}

impl ChestsBy {
    pub fn parse(s: &str) -> Option<ChestsBy> {
        match s {
            "source" | "server" => Some(ChestsBy::Source),
            "domain" => Some(ChestsBy::Domain),
            _ => None,
        }
    }
}

/// The chest a tool goes in, or None for a builtin, which stays out.
fn key(t: &ToolSpec, by: ChestsBy) -> Option<String> {
    let source = t
        .chest
        .clone()
        .or_else(|| t.source.strip_prefix("mcp:").map(str::to_string))?;
    Some(match by {
        ChestsBy::Domain => t.domains.first().cloned().unwrap_or(source),
        ChestsBy::Source => source,
    })
}

/// A chest's tool name: `chest_` and the key as letters, digits and _.
fn chest_name(key: &str) -> String {
    let mut s = String::from("chest_");
    for c in key.chars() {
        s.push(if c.is_ascii_alphanumeric() { c } else { '_' });
    }
    s.chars().take(64).collect()
}

/// The members of each chest, by chest name, from `specs`.
pub fn groups(specs: &[ToolSpec], by: ChestsBy) -> BTreeMap<String, (String, Vec<ToolSpec>)> {
    let mut out: BTreeMap<String, (String, Vec<ToolSpec>)> = BTreeMap::new();
    for t in specs {
        if let Some(k) = key(t, by) {
            out.entry(chest_name(&k))
                .or_insert_with(|| (k, Vec::new()))
                .1
                .push(t.clone());
        }
    }
    out
}

/// One text tool per chest.  `model` is the tier-two session's model
/// config, or None for the node's default.
pub fn chests(
    specs: &[ToolSpec],
    by: ChestsBy,
    model: Option<serde_json::Value>,
) -> Vec<Arc<dyn Tool>> {
    let mut out = Vec::new();
    for (name, (key, members)) in groups(specs, by) {
        let names: Vec<String> = members.iter().map(|t| t.name.clone()).collect();
        let shown: Vec<&str> = names
            .iter()
            .map(|n| n.split_once("__").map_or(n.as_str(), |(_, t)| t))
            .collect();
        let description = format!(
            "Ask the agent that holds the {key} tools to do something, in words: say what you \
             need, with any ids or values it needs, and in respond_with what you want back. Its \
             {} tools: {}.",
            names.len(),
            shown.join(", ")
        );
        let mut config = json!({
            "tools": {"start": names},
            "system_prompt": TIER_TWO,
            "budget": {"turns": 1},
        });
        if let Some(m) = &model {
            config["model"] = m.clone();
        }
        let agent = name.clone();
        out.push(text_tool(
            &name,
            &description,
            move |cx, text, respond_with| {
                let (agent, config) = (agent.clone(), config.clone());
                async move {
                    let task = if respond_with.is_empty() {
                        text
                    } else {
                        format!("{text}\n\nReply with: {respond_with}")
                    };
                    match cx
                        .host
                        .ask_agent(&cx.session, &agent, &task, Some(config))
                        .await
                    {
                        Ok(reply) => ToolResult::ok(reply),
                        Err(e) => ToolResult::err(e.to_string()),
                    }
                }
            },
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(name: &str, source: &str, domains: &[&str]) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: String::new(),
            input_schema: json!({"type": "object"}),
            version: 1,
            source: source.into(),
            domains: domains.iter().map(|d| d.to_string()).collect(),
            chest: None,
            keywords: String::new(),
        }
    }

    #[test]
    fn tools_group_by_source_or_domain_and_builtins_stay_out() {
        let specs = vec![
            spec("crm__find", "mcp:crm", &["sales.example"]),
            spec("crm__list", "mcp:crm", &["sales.example"]),
            spec("billing__invoices", "mcp:billing", &["sales.example"]),
            spec("read", "builtin", &[]),
        ];
        let by_source = groups(&specs, ChestsBy::Source);
        assert_eq!(
            by_source.keys().collect::<Vec<_>>(),
            ["chest_billing", "chest_crm"]
        );
        assert_eq!(by_source["chest_crm"].1.len(), 2);
        let by_domain = groups(&specs, ChestsBy::Domain);
        assert_eq!(
            by_domain.keys().collect::<Vec<_>>(),
            ["chest_sales_example"]
        );
        assert_eq!(by_domain["chest_sales_example"].1.len(), 3);
        let tools = chests(&specs, ChestsBy::Source, None);
        let crm = tools.iter().find(|t| t.spec().name == "chest_crm").unwrap();
        assert!(crm.spec().description.contains("Its 2 tools: find, list."));
    }
}

//! The live tool registry (rule 8).  A call grabs the tool's `Arc` when it
//! starts, so a replace mid-call leaves that call on the version it began with.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use thumbs_proto::ToolSpec;

use crate::tool::Tool;

#[derive(Clone)]
pub struct Entry {
    /// The tool's spec with the registry's version stamped on it, shared,
    /// since a search reads every one and a node can have tens of thousands.
    pub spec: Arc<ToolSpec>,
    pub tool: Arc<dyn Tool>,
    /// `spec` is the slim copy of a tool whose spec is made on demand.
    slim: bool,
}

impl Entry {
    /// The whole spec, made again by the tool when the registry keeps it slim.
    pub fn full_spec(&self) -> ToolSpec {
        if !self.slim {
            return (*self.spec).clone();
        }
        let mut s = self.tool.spec();
        s.version = self.spec.version;
        s
    }
}

/// `spec` with no input schema, which search doesn't read.
fn slim(spec: &ToolSpec) -> ToolSpec {
    ToolSpec {
        input_schema: serde_json::Value::Null,
        ..spec.clone()
    }
}

#[derive(Default)]
pub struct Registry {
    tools: RwLock<BTreeMap<String, Entry>>,
}

/// What a `put` did, for the `tools.changed` event.
pub enum Change {
    Added,
    Replaced,
}

impl Change {
    pub fn as_str(&self) -> &'static str {
        match self {
            Change::Added => "added",
            Change::Replaced => "replaced",
        }
    }
}

impl Registry {
    /// Adds or replaces a tool.  Versions only go up, whatever the tool claims.
    pub fn put(&self, tool: Arc<dyn Tool>) -> (ToolSpec, Change) {
        let mut spec = tool.spec();
        let mut tools = self.tools.write().unwrap();
        let change = match tools.get(&spec.name) {
            Some(old) => {
                spec.version = old.spec.version + 1;
                Change::Replaced
            }
            None => {
                spec.version = spec.version.max(1);
                Change::Added
            }
        };
        let slim_it = tool.spec_on_demand();
        let kept = if slim_it { slim(&spec) } else { spec.clone() };
        tools.insert(
            spec.name.clone(),
            Entry {
                spec: Arc::new(kept),
                tool,
                slim: slim_it,
            },
        );
        (spec, change)
    }

    pub fn drop_tool(&self, name: &str) -> Option<ToolSpec> {
        self.tools
            .write()
            .unwrap()
            .remove(name)
            .map(|e| e.full_spec())
    }

    pub fn get(&self, name: &str) -> Option<Entry> {
        self.tools.read().unwrap().get(name).cloned()
    }

    /// Every tool's whole spec, made again where the registry keeps it slim.
    pub fn full_specs(&self) -> Vec<ToolSpec> {
        self.tools
            .read()
            .unwrap()
            .values()
            .map(Entry::full_spec)
            .collect()
    }

    /// The specs search reads, slim where the tool makes its own on demand.
    pub fn specs(&self) -> Vec<Arc<ToolSpec>> {
        self.tools
            .read()
            .unwrap()
            .values()
            .map(|e| e.spec.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::{ToolCx, ToolResult};
    use async_trait::async_trait;
    use serde_json::{Value, json};

    struct Lazy;

    #[async_trait]
    impl Tool for Lazy {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "lazy".into(),
                description: "makes its spec on demand".into(),
                input_schema: json!({"type": "object", "properties": {
                    "team": {"type": "string", "description": "a long description"}
                }, "required": ["team"]}),
                version: 1,
                source: "test".into(),
                domains: vec![],
                chest: None,
                keywords: String::new(),
            }
        }
        async fn call(&self, _: ToolCx, _: Value) -> ToolResult {
            ToolResult::ok("")
        }
        fn spec_on_demand(&self) -> bool {
            true
        }
    }

    #[test]
    fn a_tool_that_makes_its_spec_on_demand_is_kept_slim() {
        let r = Registry::default();
        r.put(Arc::new(Lazy));
        let (_, change) = r.put(Arc::new(Lazy));
        assert!(matches!(change, Change::Replaced));
        let e = r.get("lazy").unwrap();
        assert!(e.spec.input_schema.is_null());
        let full = e.full_spec();
        assert_eq!(full.version, 2);
        assert_eq!(full.input_schema["required"], json!(["team"]));
        assert_eq!(r.full_specs()[0], full);
    }
}

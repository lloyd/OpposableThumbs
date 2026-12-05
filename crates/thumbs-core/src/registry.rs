//! The live tool registry (rule 8).  A call grabs the tool's `Arc` when it
//! starts, so a replace mid-call leaves that call on the version it began with.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use thumbs_proto::ToolSpec;

use crate::tool::Tool;

#[derive(Clone)]
pub struct Entry {
    /// The tool's spec with the registry's version stamped on it.
    pub spec: ToolSpec,
    pub tool: Arc<dyn Tool>,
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
        tools.insert(
            spec.name.clone(),
            Entry {
                spec: spec.clone(),
                tool,
            },
        );
        (spec, change)
    }

    pub fn drop_tool(&self, name: &str) -> Option<ToolSpec> {
        self.tools.write().unwrap().remove(name).map(|e| e.spec)
    }

    pub fn get(&self, name: &str) -> Option<Entry> {
        self.tools.read().unwrap().get(name).cloned()
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools
            .read()
            .unwrap()
            .values()
            .map(|e| e.spec.clone())
            .collect()
    }
}

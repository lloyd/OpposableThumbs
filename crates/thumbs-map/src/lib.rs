//! Finds a web app's API in its code and its traffic.  Nothing here knows
//! any one site, and nothing here reaches the network: it is given what
//! was read and says what it found.

pub mod eval;
pub mod find;
pub mod graphql;
pub mod ir;
pub mod rpc;

use std::collections::BTreeMap;

#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    #[default]
    Rest,
    GraphQl,
    /// `input` as JSON, in the query or the body.
    Trpc,
    /// Protocol buffers' JSON form, posted.
    Connect,
}

/// One call a site's API takes.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Op {
    pub protocol: Protocol,
    pub method: String,
    /// The host it's on, `{hole}` when the code keeps it elsewhere.
    pub base: String,
    pub path: String,
    pub query: Vec<String>,
    pub body: Vec<String>,
    pub headers: BTreeMap<String, String>,
    /// Where in the code.
    pub file: String,
    pub at: u32,
    pub sure: u8,
    /// A GraphQL operation's name, text, variables by type, and the
    /// fragments it uses that weren't in the code.
    pub name: String,
    pub doc: String,
    pub vars: Vec<(String, String)>,
    pub missing: Vec<String>,
    pub seen: u32,
}

/// The API a web app's code calls.
pub fn read(files: &[(String, String)]) -> Vec<Op> {
    deep(|| {
        let mut p = ir::Program_::default();
        for (url, code) in files {
            p.add(url, code);
        }
        let w = eval::World::new(p);
        let mut ops = find::find(&w);
        ops.extend(graphql::find(&w));
        ops.extend(rpc::find(&w));
        ops
    })
    .unwrap_or_default()
}

/// Runs `f` with the room deep code takes.
fn deep<T: Send>(f: impl FnOnce() -> T + Send) -> Option<T> {
    std::thread::scope(|s| {
        std::thread::Builder::new()
            .stack_size(512 << 20)
            .spawn_scoped(s, f)
            .ok()?
            .join()
            .ok()
    })
}

/// The chunks a bundler's runtime in `code` can load: the path it puts in
/// front of them, when that's in the code, and their names.
pub fn chunks(code: &str) -> Vec<(Option<String>, String)> {
    if !code.contains(".u=") && !code.contains(".u =") {
        return vec![];
    }
    deep(|| {
        let mut p = ir::Program_::default();
        p.add("", code);
        eval::World::new(p).chunks()
    })
    .unwrap_or_default()
}

//! Lua extensions on Lantern (README goal 5, rules 27 to 29).  A run gets a
//! fresh VM on a thread of its own, since a VM can't move between threads.
//! The script reads as straight-line code: each host call suspends its
//! coroutine, the request crosses to tokio, and the reply resumes it.  The
//! harness enforces the budget around the VM's own fuel and memory limits.

pub mod adapter;
pub mod api;
pub mod auth;
pub mod capture;
pub mod code;
pub mod connect;
pub mod crawl;
pub mod fake;
mod json;
pub mod learn;
pub mod map;
pub mod net;
pub mod openapi;
pub mod packed;
pub mod research;
pub mod scan;
mod sched;
pub mod sealed;
pub mod teach;
pub mod testsite;
pub mod tool;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value as Json;
use tokio_util::sync::CancellationToken;

pub use json::State;

/// `src` in Lantern's one layout, so every script a person opens reads the
/// same way. Source the formatter can't vouch for is kept as written.
pub fn tidy(src: &str) -> String {
    lantern::format(src.as_bytes(), &lantern::Style::default()).unwrap_or_else(|_| src.to_string())
}

/// What one run may spend.
#[derive(Clone, Copy, Debug)]
pub struct Budget {
    /// Lantern instructions, with byte work charged at its rate.
    pub fuel: u64,
    pub wall: Duration,
    pub memory: usize,
    /// Host calls.
    pub requests: u32,
}

impl Default for Budget {
    /// Placeholders until the demo adapter's runs are measured.
    fn default() -> Self {
        Budget {
            fuel: 50_000_000,
            wall: Duration::from_secs(30),
            memory: 64 << 20,
            requests: 50,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    Fuel,
    Wall,
    Memory,
    Requests,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ScriptError {
    OutOfBudget(Limit),
    Cancelled,
    Syntax(String),
    /// The script raised an error, or its result has no JSON form.
    Runtime(String),
}

impl std::fmt::Display for ScriptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ScriptError::OutOfBudget(l) => {
                write!(f, "out of budget: {}", format!("{l:?}").to_lowercase())
            }
            ScriptError::Cancelled => f.write_str("cancelled"),
            ScriptError::Syntax(m) | ScriptError::Runtime(m) => f.write_str(m),
        }
    }
}

/// What a run spent.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Used {
    pub fuel: u64,
    pub memory_peak: usize,
    pub requests: u32,
    pub wall: Duration,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    pub value: Json,
    /// Lines the script printed.
    pub output: Vec<String>,
    pub used: Used,
    /// The ids of the host replies each scheduling point delivered, in order.
    /// `replay` with these, and the same replies, gives the same run.
    pub batches: Vec<Vec<u64>>,
}

/// The harness's side of every host call a script makes.  A call that fails
/// returns the message the script's error will carry.
#[async_trait]
pub trait HostFns: Send + Sync + 'static {
    async fn call(&self, name: &str, args: Json) -> Result<Json, String>;
    /// How long its calls have spent waiting on a person so far.  A run's
    /// wall budget doesn't count it: the script isn't what's slow.
    fn waited(&self) -> Duration {
        Duration::ZERO
    }
}

/// Why the VM thread must stop, shared with its slice check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Stop {
    Go = 0,
    Wall = 1,
    Cancelled = 2,
}

/// Runs `src` with `args` as the global `args`, returning what it returns.
pub async fn run(
    src: &str,
    args: Json,
    host: Arc<dyn HostFns>,
    budget: Budget,
    cancel: CancellationToken,
) -> Result<Run, ScriptError> {
    sched::run(src, args, host, budget, cancel, None).await
}

/// Runs `src` again, delivering host replies in the batches a recorded run
/// delivered them, so the script sees them in the same order.
pub async fn replay(
    src: &str,
    args: Json,
    host: Arc<dyn HostFns>,
    budget: Budget,
    cancel: CancellationToken,
    batches: Vec<Vec<u64>>,
) -> Result<Run, ScriptError> {
    sched::run(src, args, host, budget, cancel, Some(batches)).await
}

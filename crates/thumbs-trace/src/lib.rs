//! Reading traces (README rules 14 and 15): load, list and search them,
//! walk a session's causes, find patterns across many sessions, draw them
//! as script-free HTML, and hand all of it to the agent as tools.

mod analyze;
mod html;
mod read;
mod search;
pub mod synth;
mod time;
mod tools;

pub use analyze::{
    Call, Count, NGram, Retry, Stats, ToolStat, Turn, calls, describe, explain, line, model_steps,
    render_at, render_calls, render_list, render_stats, render_summary, render_tree, render_why,
    stats, turns, why,
};
pub use html::{
    render_index_html, render_index_html_with, render_session_html, render_session_html_with,
};
pub use read::{
    SessionSummary, Trace, blob, list, load, load_all, session_ids, summarize, trace_path,
};
pub use search::{Hit, TraceQuery, render_hits, search};
pub use time::{format_ms, human_ms, parse_ms};
pub use tools::{TraceList, TraceSearch, TraceShow, TraceStats, TraceWhy, tools};

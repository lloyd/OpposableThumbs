//! The engine: a node that owns sessions, each with an inbox and a loop, a
//! live tool registry, tool search and the trace writer.  It defines the
//! `Tool`, `Host` and `Model` traits and implements none of the sources.

pub mod model;
pub mod tool;

pub use model::{ChatMessage, ChatRequest, ChatResponse, Model, Role, ToolCall, Usage};
pub use tool::{Host, Tool, ToolCx, ToolResult};

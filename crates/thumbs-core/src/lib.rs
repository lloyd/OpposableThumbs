//! The engine: a node that owns sessions, each with an inbox and a loop, a
//! live tool registry, tool search and the trace writer.  It defines the
//! `Tool`, `Host`, `Model` and `Searcher` traits and implements none of the
//! sources.

pub mod config;
pub mod model;
pub mod node;
pub mod prompt;
pub mod registry;
mod resume;
pub mod search;
mod session;
pub mod sources;
pub mod tool;
pub mod trace;
mod verify;

pub use config::{
    BashOutput, Budget, Builtins, EditMode, Guards, Loading, ModelConfig, OnLength, Reasoning,
    Scope, SessionConfig, StartMode, ToolStart, ToolText, ToolWords, ToolsConfig, Verify,
    VerifyScore,
};
pub use model::{
    ChatMessage, ChatRequest, ChatResponse, Model, Role, StreamBroke, ToolCall, Usage,
};
pub use node::{AccountHook, HistoryHook, ModelFactory, Node, NodeOptions, PutHook, TurnSummary};
pub use search::{SearchRequest, SearchResult, Searcher};
pub use session::{preview, truncate};
pub use sources::text_tool;
pub use tool::{Effect, FILE_TOOLS, Host, SecretAsk, Tool, ToolCx, ToolResult};

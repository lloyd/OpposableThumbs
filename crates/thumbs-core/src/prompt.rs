//! The system prompt lives in the tree (rule 17).  Short on purpose: E1
//! compares harnesses, and Pi's prompt is short.

/// `{cwd}` and `{date}` are filled in when a session opens.  The prompt hash
/// is taken before they are, so the same code hashes the same everywhere.
pub const SYSTEM_PROMPT: &str = "You are a coding agent. You help the user with software tasks by \
reading files, running commands, editing code and writing new files, using your tools.

Guidelines:
- Read the relevant files before changing them.
- Make the smallest change that does the job, then check that it works.
- Prefer your tools over guessing. Run commands to verify claims.
- Be concise. Name file paths plainly. Don't narrate what you're about to do; do it.
- When the task is done, say what you changed in a sentence or two.";

/// Added when the session has `tool_search`, so a session without it isn't
/// told about a tool it can't call.
pub const SEARCH_HINT: &str = "
- When you need a tool you don't have, call tool_search with what you're looking for, the goal \
behind it and any domains, then call what it finds with tool_call.";

pub const CONTEXT: &str = "

Current working directory: {cwd}
Current date: {date}";

/// The template a session runs with, before `{cwd}` and `{date}`.
pub fn template(custom: Option<&str>, has_search: bool) -> String {
    match custom {
        Some(c) => c.to_string(),
        None if has_search => format!("{SYSTEM_PROMPT}{SEARCH_HINT}{CONTEXT}"),
        None => format!("{SYSTEM_PROMPT}{CONTEXT}"),
    }
}

pub fn render(template: &str, cwd: &str, date: &str) -> String {
    template.replace("{cwd}", cwd).replace("{date}", date)
}

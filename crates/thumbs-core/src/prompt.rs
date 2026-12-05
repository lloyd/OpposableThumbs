//! The system prompt lives in the tree (rule 17).  Short on purpose: E1
//! compares harnesses, and Pi's prompt is short.  The two rules are for
//! failures a small local model showed on the bench: code pasted into a
//! reply instead of written to the file, and a final message that repeats
//! the whole file.  Telling it to run the tests and fix what fails was
//! tried and dropped: on gemma-4-e4b it cost several times Pi's tokens per
//! task on the bench's dev subset, with tests passed within noise.

/// `{cwd}` and `{date}` are filled in when a session opens.  The prompt hash
/// is taken before they are, so the same code hashes the same everywhere.
pub const SYSTEM_PROMPT: &str = "You are a coding agent. You work on the user's project with your \
tools: you read files, run commands and change files.

Guidelines:
- Read a file before you change it.
- Change files only with your tools. Code you show in a reply is not saved anywhere.
- When you're done, say what you changed in one or two sentences. Don't paste code into the \
reply.";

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

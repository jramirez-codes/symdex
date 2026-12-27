//! The library's error type. The CLI (`cli.rs`) is the only place that turns it into text.

/// Everything that can go wrong in symdex.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// The index couldn't be encoded for writing.
    #[error("encoding the index: {0}")]
    Encode(String),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    /// A tags query that doesn't compile against its grammar.
    #[error("tree-sitter query for {lang}: {msg}")]
    Query { lang: &'static str, msg: String },
    /// A file tree-sitter couldn't parse at all.
    #[error("parsing {path}: {msg}")]
    Parse { path: String, msg: String },
    /// Bad tool or CLI arguments.
    #[error("invalid arguments: {0}")]
    InvalidArgs(String),
    /// Files that changed, went, or appeared since they were indexed, so what the index says
    /// about them can't be trusted. The MCP dispatcher updates them and runs the call again.
    #[error("changed since indexed: {}", files.join(", "))]
    Stale { files: Vec<String> },
    /// An edit refused because `file` on disk is no longer what was indexed: the caller's view
    /// of it may be out of date, so nothing was written. Unlike `Stale`, the dispatcher does not
    /// refresh and retry: the caller fetches the symbol again and decides.
    #[error("{file} changed since it was indexed, so nothing was written: fetch the symbol again (get_symbol_source) and retry")]
    EditStale { file: String },
    /// An edit refused because the range indexed for the symbol may hold other code too.
    #[error(
        "nothing was written: lines {}-{} of {file}, indexed as {symbol}, may not be exactly that symbol: {why}. Replacing them could delete other code: edit the file directly",
        lines.0, lines.1
    )]
    UnsafeEdit { symbol: String, file: String, lines: (u32, u32), why: &'static str },
    #[error("not found: {0}")]
    NotFound(String),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

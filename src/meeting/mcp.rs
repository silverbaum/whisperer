//! `whisperer mcp`: a read-only MCP server (newline-delimited JSON-RPC on stdio) over `query`.
//!
//! Must never use `capture` or `meeting::cli`, and writes only JSON-RPC to its output.

use std::io::{self, BufRead, Write};

use crate::config::Paths;

/// Answer requests until end of file.
pub fn serve(_paths: &Paths, _input: impl BufRead, _output: impl Write) -> io::Result<()> {
    todo!()
}

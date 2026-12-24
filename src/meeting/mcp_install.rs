//! `whisperer mcp install`: register the meetings MCP server with Claude Code and/or Claude
//! Desktop.

use crate::config::Env;

/// Register with every target ("claude", "desktop"; empty: claude), saying what happened through
/// `out`. Returns the exit code.
pub fn install(_env: &Env, _targets: &[String], _out: &mut dyn FnMut(&str)) -> i32 {
    todo!()
}

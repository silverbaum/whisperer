//! `whisperer meetings`: record (`start`), browse, re-run and delete meetings.

use crate::config::Config;

/// The arguments of `whisperer meetings`.
#[derive(clap::Args, Debug)]
pub struct MeetingsArgs {
    // TODO(meetcli): the action as an optional clap subcommand; without one, list the meetings
}

/// Runs the action and returns the exit code.
pub fn run(_config: &Config, _args: MeetingsArgs) -> i32 {
    todo!()
}

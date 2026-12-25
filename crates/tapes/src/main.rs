mod cli;
mod commands;
mod guide;
mod integration;
mod liveness;
mod prices;
mod remote;
mod remote_cli;
mod render;
mod self_token;
mod t3_reference;

use anyhow::Result;
use clap::{CommandFactory, FromArgMatches};

fn main() -> Result<()> {
    reset_sigpipe();
    // `--version` names the reader build on a second line; its first line
    // stays the version alone.
    let long_version: &'static str = Box::leak(
        format!(
            "{}\nreader: {}",
            env!("CARGO_PKG_VERSION"),
            agent_tapes_core::reader::describe()
        )
        .into_boxed_str(),
    );
    let matches = cli::Cli::command().long_version(long_version).get_matches();
    let result = commands::dispatch(cli::Cli::from_arg_matches(&matches)?);
    if let Err(error) = &result {
        if error.downcast_ref::<MisuseError>().is_some() {
            eprintln!("Error: {error}");
            std::process::exit(MISUSE_EXIT);
        }
        if agent_tapes_core::transient::is_transient(error) {
            eprintln!("Error: {error:?}");
            std::process::exit(TRANSIENT_EXIT);
        }
    }
    result
}

/// The exit status of a read that failed for a reason that can pass,
/// sysexits' EX_TEMPFAIL.
const TRANSIENT_EXIT: i32 = 75;
/// The exit status for CLI invocation misuse (incompatible flags, unsupported
/// flag/source combinations, or invalid range syntax).
const MISUSE_EXIT: i32 = 2;

#[derive(Debug)]
struct MisuseError(String);

impl std::fmt::Display for MisuseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for MisuseError {}

pub(crate) fn misuse(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(MisuseError(message.into()))
}

fn reset_sigpipe() {
    const SIGPIPE: i32 = 13;
    const SIG_DFL: usize = 0;

    extern "C" {
        fn signal(signum: i32, handler: usize) -> usize;
    }

    unsafe {
        signal(SIGPIPE, SIG_DFL);
    }
}

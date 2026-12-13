mod git;
mod locate;
mod update;
mod verify;
mod workspace;

use clap::{Parser, Subcommand};
use std::process::ExitCode;

#[derive(Parser)]
#[command(name = "cargo", bin_name = "cargo")]
enum CargoCli {
    /// Manage Tripline locks on Rust items.
    Tripline {
        #[command(subcommand)]
        command: Cmd,
    },
}

#[derive(Subcommand)]
enum Cmd {
    /// Preview pending changes or update explicitly selected locks with --human-confirmed.
    Update {
        /// Exact lock keys (e.g. demo::order or demo::parse#sig). No keys means preview only.
        #[arg(value_name = "KEY")]
        keys: Vec<String>,
        /// Confirm a human approved the selected changes.
        #[arg(long)]
        human_confirmed: bool,
        /// Extra `cargo check` arguments, such as `--all-features`.
        #[arg(last = true)]
        cargo_args: Vec<String>,
    },
    /// Compare tripline.lock with a Git commit and check that every lock is still in the source.
    Verify {
        /// Git revision to compare with the working tree (e.g. main or HEAD~1).
        #[arg(default_value = "HEAD")]
        base: String,
        /// Extra `cargo check` arguments, such as `--all-features`.
        #[arg(last = true)]
        cargo_args: Vec<String>,
    },
}

fn main() -> ExitCode {
    let CargoCli::Tripline { command } = CargoCli::parse();
    let result = match command {
        Cmd::Update {
            keys,
            human_confirmed,
            cargo_args,
        } => update::run(human_confirmed, &keys, &cargo_args),
        Cmd::Verify { base, cargo_args } => verify::run(&base, &cargo_args),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("tripline: {error}");
            ExitCode::FAILURE
        }
    }
}

//! `hyprdwell`: the dashboard and CLI. Read-only over the daemon's database.

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Without a subcommand, opens the dashboard.
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Print where your time went, for scripts and status bars.
    Summary {
        /// Only today.
        #[arg(long)]
        today: bool,
        /// Print JSON instead of plain text.
        #[arg(long)]
        json: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        None => bail!("the dashboard isn't implemented yet (milestone 2)"),
        Some(Command::Summary { .. }) => bail!("`summary` isn't implemented yet (milestone 2)"),
    }
}

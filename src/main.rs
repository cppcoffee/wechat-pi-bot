mod bridge;
mod command;
mod config;
mod ilink;
mod logging;
mod pi;
mod state;
mod workspace;

use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(version, about = "Bridge WeChat direct messages to Pi")]
struct Cli {
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Link a WeChat account by scanning a QR code.
    Login,
    /// Give the bound WeChat account access to the local Pi Agent.
    Run,
}

fn report_migration(lock: &state::Lock) {
    if lock.migrated_entries > 0 {
        println!(
            "Moved {} state entries from {} to {}.",
            lock.migrated_entries,
            state::LEGACY_STATE_DIR,
            state::STATE_DIR
        );
    }
    if lock.leftover_entries > 0 {
        eprintln!(
            "{} entries remain in {} because the destination already exists; review them manually.",
            lock.leftover_entries,
            state::LEGACY_STATE_DIR
        );
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let lock = state::lock()?;
    let client = ilink::client()?;
    match cli.command {
        Action::Login => {
            report_migration(&lock);
            let credentials = ilink::login(&client).await?;
            state::save(&state::State::new(credentials))?;
            println!("WeChat account linked. Run wechat-pi-bot run to start receiving messages.");
            Ok(())
        }
        Action::Run => {
            let config = config::Config::load()?;
            let _log = logging::start(&config.log)?;
            if lock.migrated_entries > 0 {
                log::info!(
                    "Moved {} state entries from {} to {}",
                    lock.migrated_entries,
                    state::LEGACY_STATE_DIR,
                    state::STATE_DIR
                );
            }
            if lock.leftover_entries > 0 {
                log::warn!(
                    "{} entries remain in {} because the destination already exists; review them manually",
                    lock.leftover_entries,
                    state::LEGACY_STATE_DIR
                );
            }
            async { bridge::run(&client, state::load()?, &config.pi).await }
                .await
                .inspect_err(|error| log::error!("Bot stopped: {error:#}"))
        }
    }
}

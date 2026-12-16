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

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let _lock = state::lock()?; // held for the whole process: one bot per state directory
    let client = ilink::client()?;
    match cli.command {
        Action::Login => {
            let credentials = ilink::login(&client).await?;
            state::save(&state::State::new(credentials))?;
            println!("WeChat account linked. Run wechat-pi-bot run to start receiving messages.");
            Ok(())
        }
        Action::Run => {
            let config = config::Config::load()?;
            let _log = logging::start(&config.log)?;
            async { bridge::run(&client, state::load()?, &config.pi).await }
                .await
                .inspect_err(|error| log::error!("Bot stopped: {error:#}"))
        }
    }
}

use std::{
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    time::Instant,
};

use anyhow::{Context, Result, ensure};
use reqwest::Client;
use uuid::Uuid;

use crate::{
    command::{self, Command},
    config::PiConfig,
    ilink::Session,
    pi,
    state::{self, State},
    workspace,
};

const PI_FALLBACK_REPLY: &str = "Pi did not return a usable reply. \
    Check whether your request made changes before retrying.";

const BUSY_REPLY: &str = "Pi is still working. Send /esc to abort.";
const RESTART_REPLY: &str = "Restarting the bot.";

pub(crate) async fn run(client: &Client, mut state: State, config: &PiConfig) -> Result<()> {
    let mut cwd = match &state.working_directory {
        Some(path) => path.clone(),
        None => config.working_directory()?,
    };
    let session = Session::new(client, state.credentials.clone())?;

    log::info!(
        "Listening for direct messages from the bound WeChat account with Pi Agent. Press Ctrl+C to stop."
    );

    loop {
        for (context, text) in next_messages(&session, &mut state).await? {
            match Command::parse(&text) {
                Some(Command::Restart) => {
                    session.send_reply(&context, RESTART_REPLY).await?;
                    log::info!("Restart requested from WeChat");
                    // execve keeps the PID and drops the state lock (the fd is close-on-exec),
                    // so the new image takes it over with no hand-off race.
                    let error = std::process::Command::new(std::env::current_exe()?)
                        .arg("run")
                        .exec();
                    return Err(error).context("Could not restart the bot");
                }
                Some(command) => {
                    let reply = command_reply(command, &mut state, &mut cwd)?;
                    session.send_reply(&context, &limit_reply(&reply)).await?;
                    log::info!("WeChat accepted the command reply");
                }
                None => ask(&session, &mut state, &cwd, config, &context, &text).await?,
            }
        }
    }
}

/// Claims one batch of messages before any work runs, so a failed reply cannot replay side effects.
async fn next_messages(session: &Session<'_>, state: &mut State) -> Result<Vec<(String, String)>> {
    let updates = session.poll(&state.cursor).await?;
    let messages = updates
        .messages
        .iter()
        .filter_map(|message| session.owner_text(message))
        .map(|(context, text)| (context.to_owned(), text))
        .collect::<Vec<_>>();
    match updates
        .cursor
        .filter(|cursor| !cursor.is_empty() && *cursor != state.cursor)
    {
        Some(cursor) => {
            state.cursor = cursor;
            state::save(state)?;
        }
        None => ensure!(
            messages.is_empty(),
            "Cannot process WeChat messages without a new cursor"
        ),
    }
    Ok(messages)
}

fn command_reply(command: Command, state: &mut State, cwd: &mut PathBuf) -> Result<String> {
    Ok(match command {
        Command::Help => command::HELP.to_owned(),
        Command::Esc => "Pi is not running anything.".to_owned(),
        Command::List => {
            workspace::list(cwd).unwrap_or_else(|error| format!("Could not list files: {error:#}"))
        }
        Command::Change(name) => match workspace::change(cwd, name) {
            Ok(path) if path == *cwd => format!("Already in: {}", cwd.display()),
            Ok(path) => {
                *cwd = path;
                state.working_directory = Some(cwd.clone());
                start_new(state)?;
                format!(
                    "Working directory: {}\nStarted a new Pi conversation.",
                    cwd.display()
                )
            }
            Err(error) => format!("Could not change directory: {error:#}"),
        },
        Command::Clear => {
            let cleared = pi::clear_conversation(state.pi_session)
                .map(|removed| format!("Removed {removed} stored Pi session file(s)."))
                .unwrap_or_else(|error| format!("Could not remove stored Pi history: {error:#}"));
            start_new(state)?;
            format!(
                "Conversation cleared. {cleared}\nMessages in the WeChat app cannot be deleted by the bot.\nStarted a new Pi conversation."
            )
        }
        Command::New => {
            start_new(state)?;
            "New conversation started.".to_owned()
        }
        Command::Restart => "Restarting the bot.".to_owned(),
        Command::Quit => {
            start_new(state)?;
            "Conversation ended. Your next message will start a new one.".to_owned()
        }
    })
}

/// Runs one Pi turn and keeps listening, so `/esc` reaches Pi while it is still working.
async fn ask(
    session: &Session<'_>,
    state: &mut State,
    cwd: &Path,
    config: &PiConfig,
    context: &str,
    text: &str,
) -> Result<()> {
    let mut run = pi::start(cwd, state.pi_session, text, config.timeout()).await?;
    let started = Instant::now();
    log::info!("Received a private text message; requesting a Pi reply");

    let (answer, fallback) = session
        .with_typing(context, async {
            loop {
                tokio::select! {
                    reply = run.wait() => {
                        break Ok::<_, anyhow::Error>(reply.map(|answer| (answer, false)).unwrap_or_else(|error| {
                            log::warn!("Pi reply failed: {error:#}");
                            (PI_FALLBACK_REPLY.to_owned(), true)
                        }));
                    }
                    messages = next_messages(session, state) => {
                        for (context, text) in messages? {
                            match Command::parse(&text) {
                                Some(Command::Esc) => run.abort().await?,
                                _ => session.send_reply(&context, BUSY_REPLY).await?,
                            }
                        }
                    }
                }
            }
        })
        .await?;

    session.send_reply(context, &limit_reply(&answer)).await?;
    log::info!(
        "WeChat accepted the reply (fallback={fallback}, elapsed_ms={})",
        started.elapsed().as_millis()
    );
    Ok(())
}

fn start_new(state: &mut State) -> Result<()> {
    state.pi_session = Uuid::new_v4();
    state::save(state)
}

fn limit_reply(text: &str) -> String {
    const LIMIT: usize = 4000;
    if text.len() <= LIMIT {
        return text.to_owned();
    }
    let suffix = "\n[Reply truncated]";
    // On a split code point, the standard UTF-8 decoder gives us the valid prefix length.
    let prefix = &text.as_bytes()[..LIMIT - suffix.len()];
    let end = std::str::from_utf8(prefix).map_or_else(|error| error.valid_up_to(), str::len);
    format!("{}{suffix}", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_replies_keep_utf8_and_length_limit() {
        assert_eq!(limit_reply("Hello"), "Hello");
        let emoji = "\u{1f44b}";
        let at_limit = emoji.repeat(1000);
        assert_eq!(limit_reply(&at_limit), at_limit);

        let answer = limit_reply(&emoji.repeat(1001));
        assert_eq!(answer, format!("{}\n[Reply truncated]", emoji.repeat(995)));
    }
}

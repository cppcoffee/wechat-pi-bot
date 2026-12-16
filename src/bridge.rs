use std::time::Instant;

use anyhow::{Result, ensure};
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

pub(crate) async fn run(client: &Client, mut state: State, config: &PiConfig) -> Result<()> {
    let mut cwd = match &state.working_directory {
        Some(path) => path.clone(),
        None => config.working_directory()?,
    };
    let mut session = Session::new(client, state.credentials.clone())?;

    log::info!(
        "Listening for direct messages from the bound WeChat account with Pi Agent. Press Ctrl+C to stop."
    );

    loop {
        let updates = session.poll(&state.cursor).await?;
        let next_cursor = updates
            .cursor
            .filter(|c| !c.is_empty() && *c != state.cursor);
        let messages = updates
            .messages
            .iter()
            .filter_map(|message| session.owner_text(message));

        // Claim the batch before running tools so a failed reply won't replay side effects.
        if let Some(cursor) = next_cursor {
            state.cursor = cursor;
            state::save(&state)?;
        } else {
            ensure!(
                messages.clone().next().is_none(),
                "Cannot process WeChat messages without a new cursor"
            );
        }

        for (context, text) in messages {
            if let Some(command) = Command::parse(&text) {
                let reply = match command {
                    Command::Help => command::HELP.to_owned(),
                    Command::List => workspace::list(&cwd)
                        .unwrap_or_else(|error| format!("Could not list files: {error:#}")),
                    Command::Change(name) => match workspace::change(&cwd, name) {
                        Ok(path) if path == cwd => format!("Already in: {}", cwd.display()),
                        Ok(path) => {
                            cwd = path;
                            state.working_directory = Some(cwd.clone());
                            start_new(&mut state)?;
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
                            .unwrap_or_else(|error| {
                                format!("Could not remove stored Pi history: {error:#}")
                            });
                        start_new(&mut state)?;
                        format!(
                            "Conversation cleared. {cleared}\nMessages in the WeChat app cannot be deleted by the bot.\nStarted a new Pi conversation."
                        )
                    }
                    Command::New => {
                        start_new(&mut state)?;
                        "New conversation started.".to_owned()
                    }
                    Command::Quit => {
                        start_new(&mut state)?;
                        "Conversation ended. Your next message will start a new one.".to_owned()
                    }
                };
                session.send_reply(context, &limit_reply(&reply)).await?;
                log::info!("WeChat accepted the command reply");
                continue;
            }

            let started = Instant::now();
            log::info!("Received a private text message; requesting a Pi reply");
            let (answer, fallback) = session
                .with_typing(
                    context,
                    pi::ask(&cwd, state.pi_session, &text, config.timeout()),
                )
                .await
                .map(|answer| (answer, false))
                .unwrap_or_else(|error| {
                    log::warn!("Pi reply failed: {error:#}");
                    (PI_FALLBACK_REPLY.to_owned(), true)
                });

            // shortcut: one reply per message; split opaquely if long answers become a regular use case.
            session.send_reply(context, &limit_reply(&answer)).await?;

            log::info!(
                "WeChat accepted the reply (fallback={fallback}, elapsed_ms={})",
                started.elapsed().as_millis()
            );
        }
    }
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

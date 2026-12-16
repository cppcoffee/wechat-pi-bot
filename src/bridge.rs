use std::{os::unix::process::CommandExt, path::Path, time::Instant};

use anyhow::{Context, Result, ensure};
use reqwest::Client;

use crate::{
    command::{self, Command},
    config::PiConfig,
    ilink::Session,
    pi,
    state::{self, State},
};

const PI_FALLBACK_REPLY: &str = "Pi did not return a usable reply. \
    Check whether your request made changes before retrying.";

const BUSY_REPLY: &str = "Pi is still working. Send /esc to abort.";
const RESTART_REPLY: &str = "Restarting the bot.";
const TOO_LONG_REPLY: &str = "Message too long (limit 10000 bytes).";
const TOO_MANY_REPLY: &str = "Too many messages at once. Send them again.";
const MAX_MESSAGE_BYTES: usize = 10_000;
const MAX_BATCH: usize = 10;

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
            if text.len() > MAX_MESSAGE_BYTES {
                session.send_reply(&context, TOO_LONG_REPLY).await?;
                continue;
            }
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
                Some(Command::Skill(argument)) => {
                    let (name, args) = argument
                        .split_once(char::is_whitespace)
                        .map_or((argument, ""), |(name, args)| (name, args.trim()));
                    let reply = match pi::skills(&cwd).await {
                        Err(error) => format!("Could not load skills: {error:#}"),
                        Ok(skills) if argument.is_empty() => {
                            if skills.is_empty() {
                                "No skills found.".to_owned()
                            } else {
                                format!("Skills:\n{}", skills.join("\n"))
                            }
                        }
                        Ok(skills) if !skills.iter().any(|skill| skill == name) => {
                            format!("Unknown skill: {name}. Send /skill to list all skills.")
                        }
                        Ok(_) => {
                            let prompt = if args.is_empty() {
                                format!("/skill:{name}")
                            } else {
                                format!("/skill:{name} {args}")
                            };
                            ask(&session, &mut state, &cwd, config, &context, &prompt).await?;
                            continue;
                        }
                    };
                    session.send_reply(&context, &limit_reply(&reply)).await?;
                }
                Some(command) => {
                    let reply = command::reply(command, &mut state, &mut cwd)?;
                    session.send_reply(&context, &limit_reply(&reply)).await?;
                    log::info!("WeChat accepted the command reply");
                }
                None => {
                    let prompt = format!("WeChat message:\n{text}");
                    ask(&session, &mut state, &cwd, config, &context, &prompt).await?;
                }
            }
        }
    }
}

/// Claims one batch of messages before any work runs, so a failed reply cannot replay side effects.
async fn next_messages(session: &Session<'_>, state: &mut State) -> Result<Vec<(String, String)>> {
    let updates = session.poll(&state.cursor).await?;
    let mut messages = updates
        .messages
        .iter()
        .filter_map(|message| session.owner_text(message))
        .map(|(context, text)| (context.to_owned(), text))
        .collect::<Vec<_>>();
    for (context, _) in messages.split_off(messages.len().min(MAX_BATCH)) {
        session.send_reply(&context, TOO_MANY_REPLY).await?;
    }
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

/// Runs one Pi turn and keeps listening, so `/esc` reaches Pi while it is still working.
async fn ask(
    session: &Session<'_>,
    state: &mut State,
    cwd: &Path,
    config: &PiConfig,
    context: &str,
    prompt: &str,
) -> Result<()> {
    let mut run = pi::start(cwd, state.pi_session, prompt, config.timeout()).await?;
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

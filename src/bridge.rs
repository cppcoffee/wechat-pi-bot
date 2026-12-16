use std::time::Instant;

use anyhow::{Result, ensure};
use reqwest::Client;
use uuid::Uuid;

use crate::{
    ilink::Session,
    pi,
    state::{self, State},
};

const PI_FALLBACK_REPLY: &str = "Pi did not return a usable reply. \
    Check whether your request made changes before retrying.";

pub(crate) async fn run(client: &Client, mut state: State) -> Result<()> {
    let mut session = Session::new(client, &state.credentials)?;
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
            if let Some(reply) = reset_conversation(&text, &mut state.pi_session) {
                state::save(&state)?;
                session.send_reply(context, reply).await?;
                log::info!("WeChat accepted the conversation command reply");
                continue;
            }

            let started = Instant::now();
            log::info!("Received a private text message; requesting a Pi reply");
            let (answer, fallback) = session
                .with_typing(context, pi::ask(state.pi_session, &text))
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

fn reset_conversation(text: &str, session: &mut Uuid) -> Option<&'static str> {
    let reply = match text.trim() {
        "/new" => "New conversation started.",
        "/quit" | "/exit" => "Conversation ended. Your next message will start a new one.",
        _ => return None,
    };
    *session = Uuid::new_v4();
    Some(reply)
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
    fn conversation_commands_replace_the_session() {
        let mut session = Uuid::new_v4();
        for command in [" /new ", "/quit", "/exit"] {
            let previous = session;
            assert!(reset_conversation(command, &mut session).is_some());
            assert_ne!(session, previous);
        }
    }

    #[test]
    fn ordinary_messages_leave_the_session_unchanged() {
        let original = Uuid::new_v4();
        let mut session = original;
        for text in ["Hello", "What does /new do?", "/exit now", "/new\nHello"] {
            assert!(reset_conversation(text, &mut session).is_none());
            assert_eq!(session, original);
        }
    }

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

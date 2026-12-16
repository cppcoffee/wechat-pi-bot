use std::path::PathBuf;

use anyhow::Result;
use uuid::Uuid;

use crate::{
    pi,
    state::{self, State},
    workspace,
};

pub(crate) const HELP: &str = "Commands:
/help, /h - show commands
/ls - list files
/cd <dir> - change working directory (new conversation, unique name prefix ok)
/clear - delete stored history
/new, /n - new conversation
/restart, /r - restart the bot
/esc, /e - abort current reply
/quit, /q, /exit - end conversation
/skill - list skills
/skill <name> [args] - use a skill";

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Command<'a> {
    Help,
    List,
    Change(&'a str),
    Clear,
    New,
    Restart,
    Esc,
    Quit,
    Skill(&'a str),
}

impl<'a> Command<'a> {
    pub(crate) fn parse(text: &'a str) -> Option<Self> {
        let text = text.trim();
        match text {
            "/h" | "/help" => Some(Self::Help),
            "/ls" => Some(Self::List),
            "/clear" => Some(Self::Clear),
            "/new" | "/n" => Some(Self::New),
            "/restart" | "/r" => Some(Self::Restart),
            "/esc" | "/e" => Some(Self::Esc),
            "/quit" | "/q" | "/exit" => Some(Self::Quit),
            _ => {
                let argument = |prefix| {
                    text.strip_prefix(prefix)
                        .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
                        .map(str::trim)
                };
                if let Some(name) = argument("/cd") {
                    Some(Self::Change(name))
                } else {
                    argument("/skill").map(Self::Skill)
                }
            }
        }
    }
}

/// Handles commands that only need local state; `/restart` is handled by the bridge.
pub(crate) fn reply(command: Command, state: &mut State, cwd: &mut PathBuf) -> Result<String> {
    Ok(match command {
        Command::Help => HELP.to_owned(),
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
        Command::Skill(_) => "Use /skill <name> to use a skill.".to_owned(),
    })
}

fn start_new(state: &mut State) -> Result<()> {
    state.pi_session = Uuid::new_v4();
    state::save(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_commands_are_recognised_including_surrounding_whitespace() {
        for (text, expected) in [
            ("/h", Command::Help),
            (" /help ", Command::Help),
            ("/ls", Command::List),
            ("/clear", Command::Clear),
            ("/new", Command::New),
            ("/n", Command::New),
            ("/restart", Command::Restart),
            ("/r", Command::Restart),
            ("/esc", Command::Esc),
            ("/e", Command::Esc),
            ("/quit", Command::Quit),
            ("/q", Command::Quit),
            ("/exit", Command::Quit),
            ("/cd Project Files", Command::Change("Project Files")),
            ("/cd\u{3000}子目录", Command::Change("子目录")),
            ("/cd", Command::Change("")),
            ("/skill", Command::Skill("")),
            ("/skill demo", Command::Skill("demo")),
        ] {
            assert_eq!(Command::parse(text), Some(expected), "{text}");
        }
    }

    #[test]
    fn ordinary_messages_and_malformed_commands_go_to_pi() {
        for text in [
            "Hello",
            "What does /new do?",
            "/exit now",
            "/ls extra",
            "/cdata",
            "/clear everything",
            "explain /cd",
        ] {
            assert_eq!(Command::parse(text), None, "{text}");
        }
    }
}

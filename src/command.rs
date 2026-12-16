pub(crate) const HELP: &str = "Commands:
/ls - list files and directories in the current directory
/cd <directory> - switch the Pi working directory (starts a new conversation)
/clear - delete this conversation's stored Pi history and start over; messages in the WeChat app cannot be deleted by the bot
/new - start a new conversation
/restart - stop this bot and start it again
/esc - abort the reply Pi is working on
/quit, /q or /exit - end the conversation
/help or /h - show this help";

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
}

impl<'a> Command<'a> {
    pub(crate) fn parse(text: &'a str) -> Option<Self> {
        let text = text.trim();
        match text {
            "/h" | "/help" => Some(Self::Help),
            "/ls" => Some(Self::List),
            "/clear" => Some(Self::Clear),
            "/new" => Some(Self::New),
            "/restart" => Some(Self::Restart),
            "/esc" => Some(Self::Esc),
            "/quit" | "/q" | "/exit" => Some(Self::Quit),
            _ => text
                .strip_prefix("/cd")
                .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
                .map(|rest| Self::Change(rest.trim())),
        }
    }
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
            ("/restart", Command::Restart),
            ("/esc", Command::Esc),
            ("/quit", Command::Quit),
            ("/q", Command::Quit),
            ("/exit", Command::Quit),
            ("/cd Project Files", Command::Change("Project Files")),
            ("/cd\u{3000}子目录", Command::Change("子目录")),
            ("/cd", Command::Change("")),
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

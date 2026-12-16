use std::{fs, path::Path, process::Stdio, time::Duration};

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use tokio::{io::AsyncWriteExt, process::Command, time::timeout};
use uuid::Uuid;

use crate::state::STATE_DIR;

const AGENT_SESSION_DIR: &str = "pi-agent-sessions";

const AGENT_SYSTEM_PROMPT: &str = "You are a Pi coding agent replying to the project owner in WeChat. \
Use the available tools when needed and respond in the user's language. \
Do not expose credentials in replies. Return only the final user-facing response, not raw tool-call markup.";

pub(crate) async fn ask(
    cwd: &Path,
    session: Uuid,
    text: &str,
    reply_timeout: Duration,
) -> Result<String> {
    let session_dir = std::env::current_dir()?
        .join(STATE_DIR)
        .join(AGENT_SESSION_DIR);
    ask_in(cwd, &session_dir, session, text, reply_timeout).await
}

pub(crate) fn clear_conversation(session: Uuid) -> Result<usize> {
    let dir = std::env::current_dir()?
        .join(STATE_DIR)
        .join(AGENT_SESSION_DIR);
    clear_conversation_in(&dir, session)
}

fn clear_conversation_in(dir: &Path, session: Uuid) -> Result<usize> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error).context("Could not read the Pi session directory"),
    };
    let suffix = format!("_{session}.jsonl");
    let mut removed = 0;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_string_lossy().ends_with(&suffix) && entry.file_type()?.is_file() {
            fs::remove_file(entry.path())?;
            removed += 1;
        }
    }
    Ok(removed)
}

async fn ask_in(
    cwd: &Path,
    session_dir: &Path,
    session: Uuid,
    text: &str,
    reply_timeout: Duration,
) -> Result<String> {
    let mut child = Command::new("pi")
        .current_dir(cwd)
        .args([
            "--print",
            "--mode",
            "json",
            "--append-system-prompt",
            AGENT_SYSTEM_PROMPT,
            "--session-dir",
        ])
        .arg(session_dir)
        .arg("--session-id")
        .arg(session.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("Could not start Pi. Make sure pi is on your PATH")?;
    let mut stdin = child
        .stdin
        .take()
        .context("Could not open Pi's standard input")?;
    // Send chat as data, separate from CLI flags, @file arguments and slash commands.
    let prompt = format!("WeChat message:\n{text}");
    let output = timeout(reply_timeout, async {
        let (written, output) = tokio::join!(
            async move { stdin.write_all(prompt.as_bytes()).await },
            child.wait_with_output()
        );
        let output = output?;
        ensure!(
            output.status.success(),
            "Pi failed ({}). Check whether its default model is available on this machine",
            output.status
        );
        written?;
        Ok::<_, anyhow::Error>(output)
    })
    .await
    .context("Timed out waiting for Pi to reply")??;
    final_reply(&String::from_utf8(output.stdout).context("Pi output was not valid UTF-8")?)
}

fn final_reply(output: &str) -> Result<String> {
    // A retry can emit its own agent_end before the final attempt finishes.
    let end = output
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|event| event["type"] == "agent_end")
        .context("Pi did not emit a final response event")?;
    ensure!(end["willRetry"] != true, "Pi did not finish retrying");

    let message = end["messages"]
        .as_array()
        .and_then(|messages| messages.last())
        .filter(|message| message["role"] == "assistant")
        .context("Pi did not return a final assistant message")?;
    ensure!(
        message["stopReason"] == "stop",
        "Pi did not finish its reply normally"
    );

    let text: String = message["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str())
        .collect();
    let text = text.trim();
    ensure!(!text.is_empty(), "Pi returned no final reply text");
    ensure!(
        !has_dsml_marker(text),
        "Pi reply blocked: contains DeepSeek tool-call markup"
    );
    Ok(text.to_owned())
}

fn has_dsml_marker(text: &str) -> bool {
    const BARS: [char; 2] = ['|', '\u{ff5c}'];
    text.split('<').skip(1).any(|after_lt| {
        let tag = after_lt.strip_prefix('/').unwrap_or(after_lt);
        let name = tag.trim_start_matches(BARS);
        name.len() < tag.len()
            && name
                .strip_prefix("DSML")
                .is_some_and(|rest| rest.starts_with(BARS))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_final_assistant_text_becomes_the_reply() {
        let output = r#"Pi startup banner
{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"partial answer"}}
{"type":"agent_end","willRetry":true,"messages":[{"role":"assistant","stopReason":"error"}]}
{"type":"agent_end","willRetry":false,"messages":[{"role":"user","content":[{"type":"text","text":"prompt"}]},{"role":"assistant","stopReason":"stop","content":[{"type":"thinking","thinking":"internal reasoning"},{"type":"text","text":" First line\n"},{"type":"text","text":"Second line "}]}]}
{"type":"agent_settled","aborted":false}
"#;
        assert_eq!(final_reply(output).unwrap(), "First line\nSecond line");
    }

    #[test]
    fn unfinished_or_empty_replies_are_rejected() {
        for output in [
            r#"{"type":"message_end","message":{"role":"assistant","stopReason":"stop"}}"#,
            r#"{"type":"agent_end","willRetry":true,"messages":[{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"old reply"}]}]}"#,
            r#"{"type":"agent_end","messages":[{"role":"assistant","stopReason":"error","content":[{"type":"text","text":"partial reply"}]}]}"#,
            r#"{"type":"agent_end","messages":[{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"old reply"}]},{"role":"user"}]}"#,
            r#"{"type":"agent_end","messages":[{"role":"assistant","stopReason":"stop","content":[{"type":"thinking","thinking":"only reasoning"}]}]}"#,
        ] {
            assert!(final_reply(output).is_err(), "{output}");
        }
    }

    #[test]
    fn tool_markup_in_final_text_is_rejected() {
        for text in [
            "<\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c} calls>\n<\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c} invoke name=\"example\">",
            "Some ordinary text\n</|DSML|function_calls>",
        ] {
            let event = serde_json::json!({
                "type": "agent_end",
                "messages": [{"role": "assistant", "stopReason": "stop",
                              "content": [{"type": "text", "text": text}]}],
            });
            let error = final_reply(&event.to_string()).unwrap_err();
            assert_eq!(
                error.to_string(),
                "Pi reply blocked: contains DeepSeek tool-call markup"
            );
        }
    }

    #[test]
    fn ordinary_mentions_of_dsml_are_allowed() {
        let output = r#"{"type":"agent_end","messages":[{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"DSML differs from <xml>."}]}]}"#;
        assert_eq!(final_reply(output).unwrap(), "DSML differs from <xml>.");
    }

    #[test]
    fn clearing_a_conversation_removes_only_its_own_session_files() {
        let dir = tempfile::tempdir().unwrap();
        let session = Uuid::new_v4();
        let other = Uuid::new_v4();
        for (name, session) in [
            ("2026-01-01T00-00-00-000Z", session),
            ("2026-01-02T00-00-00-000Z", session),
            ("2026-01-02T00-00-00-000Z", other),
        ] {
            fs::write(dir.path().join(format!("{name}_{session}.jsonl")), "{}").unwrap();
        }
        let directory = dir.path().join(format!("{session}.jsonl"));
        fs::create_dir(&directory).unwrap();

        assert_eq!(clear_conversation_in(dir.path(), session).unwrap(), 2);
        assert!(directory.is_dir());
        let remaining = fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(remaining, 2, "the other session and the directory stay");
    }

    #[test]
    fn clearing_a_conversation_without_stored_history_is_a_no_op() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        assert_eq!(clear_conversation_in(&missing, Uuid::new_v4()).unwrap(), 0);
    }

    #[tokio::test]
    #[ignore = "requires Pi and sends synthetic prompts to the configured model"]
    async fn real_pi_returns_only_final_text_and_resumes_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let session = Uuid::new_v4();
        let first = ask_in(
            dir.path(),
            dir.path(),
            session,
            "Remember the code PI_REPLY_7294. Reply with exactly PI_REPLY_7294 and nothing else.",
            Duration::from_secs(120),
        )
        .await
        .unwrap();
        assert_eq!(first, "PI_REPLY_7294");
        let second = ask_in(
            dir.path(),
            dir.path(),
            session,
            "Reply with exactly the code from the previous turn, without any other text.",
            Duration::from_secs(120),
        )
        .await
        .unwrap();
        assert_eq!(second, "PI_REPLY_7294");
    }

    #[tokio::test]
    #[ignore = "requires Pi and calls the configured model with temporary synthetic files"]
    async fn real_pi_agent_reads_and_writes_files() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.txt");
        let output = dir.path().join("output.txt");
        std::fs::write(&input, "PI_AGENT_FILE_4521\n").unwrap();
        let prompt = format!(
            "Use the read tool on {} and the write tool to copy its contents to {}. \
             Read and write only those files. Then reply with exactly the token you copied.",
            input.display(),
            output.display()
        );
        let reply = ask_in(
            dir.path(),
            dir.path(),
            Uuid::new_v4(),
            &prompt,
            Duration::from_secs(120),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(output).unwrap(),
            "PI_AGENT_FILE_4521\n"
        );
        assert!(reply.contains("PI_AGENT_FILE_4521"));
    }
}

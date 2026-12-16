use std::{fs, path::Path, process::Stdio};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::oneshot,
    time::{Duration, Instant, timeout, timeout_at},
};
use uuid::Uuid;

use crate::state::STATE_DIR;

const AGENT_SESSION_DIR: &str = "pi-agent-sessions";

const SHORT_REPLY_PROMPT: &str = "Keep replies as short as possible for a WeChat chat window.";

/// What Pi's own interface shows after an aborted turn.
pub(crate) const ABORTED_REPLY: &str = "Operation aborted";

/// One Pi turn in RPC mode: the prompt is on stdin, so `abort` can interrupt it like Esc.
pub(crate) struct Run {
    _child: Child,
    stdin: ChildStdin,
    reply: oneshot::Receiver<Result<String>>,
    deadline: Instant,
}

impl Run {
    pub(crate) async fn wait(&mut self) -> Result<String> {
        timeout_at(self.deadline, &mut self.reply)
            .await
            .context("Timed out waiting for Pi to reply")?
            .context("Pi stopped before replying")?
    }

    pub(crate) async fn abort(&mut self) -> Result<()> {
        self.stdin
            .write_all(b"{\"type\":\"abort\"}\n")
            .await
            .context("Could not ask Pi to abort")
    }
}

/// Lists skills Pi itself loads for this working directory.
pub(crate) async fn skills(cwd: &Path) -> Result<Vec<String>> {
    let mut child = Command::new("pi")
        .current_dir(cwd)
        .args(["--mode", "rpc", "--no-session"])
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
    let stdout = child
        .stdout
        .take()
        .context("Could not read Pi's standard output")?;
    stdin
        .write_all(b"{\"id\":\"skills\",\"type\":\"get_commands\"}\n")
        .await
        .context("Could not ask Pi for its commands")?;
    let mut lines = BufReader::new(stdout).lines();
    let names = timeout(Duration::from_secs(30), async {
        loop {
            let line = lines
                .next_line()
                .await
                .context("Could not read Pi's output")?
                .context("Pi closed its output before listing skills")?;
            let event = serde_json::from_str::<Value>(&line).unwrap_or(Value::Null);
            if event["type"] == "response" && event["command"] == "get_commands" {
                ensure!(event["success"] == true, "Pi could not list its commands");
                break Ok(event["data"]["commands"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|command| {
                        command["source"] == "skill" && command["sourceInfo"]["scope"] == "user"
                    })
                    .filter_map(|command| {
                        command["name"]
                            .as_str()?
                            .strip_prefix("skill:")
                            .map(str::to_owned)
                    })
                    .collect());
            }
        }
    })
    .await
    .context("Timed out waiting for Pi to list skills")??;
    drop(stdin);
    Ok(names)
}

pub(crate) async fn start(
    cwd: &Path,
    session: Uuid,
    text: &str,
    reply_timeout: Duration,
) -> Result<Run> {
    let session_dir = std::env::current_dir()?
        .join(STATE_DIR)
        .join(AGENT_SESSION_DIR);
    start_in(cwd, &session_dir, session, text, reply_timeout).await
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

async fn start_in(
    cwd: &Path,
    session_dir: &Path,
    session: Uuid,
    prompt: &str,
    reply_timeout: Duration,
) -> Result<Run> {
    let mut child = Command::new("pi")
        .current_dir(cwd)
        .args([
            "--mode",
            "rpc",
            "--append-system-prompt",
            SHORT_REPLY_PROMPT,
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
    let stdout = child
        .stdout
        .take()
        .context("Could not read Pi's standard output")?;
    // Send chat as data, separate from CLI flags, @file arguments and slash commands.
    let prompt = json!({"id": "1", "type": "prompt", "message": prompt});
    stdin
        .write_all(format!("{prompt}\n").as_bytes())
        .await
        .context("Could not send the message to Pi")?;

    let (sender, reply) = oneshot::channel();
    tokio::spawn(async move {
        let _ = sender.send(collect_reply(BufReader::new(stdout)).await);
    });
    Ok(Run {
        _child: child,
        stdin,
        reply,
        deadline: Instant::now() + reply_timeout,
    })
}

/// Reads one turn's event stream until `agent_settled`, then keeps only the final reply.
async fn collect_reply<R: tokio::io::AsyncBufRead + Unpin>(reader: R) -> Result<String> {
    let mut lines = reader.lines();
    let mut output = String::new();
    loop {
        let line = lines
            .next_line()
            .await
            .context("Could not read Pi's output")?
            .context("Pi closed its output before replying")?;
        output.push_str(&line);
        output.push('\n');
        let event = serde_json::from_str::<Value>(&line).unwrap_or(Value::Null);
        if event["type"] == "agent_settled" {
            return if event["aborted"] == true {
                Ok(ABORTED_REPLY.to_owned())
            } else {
                final_reply(&output)
            };
        }
    }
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

    /// Tests that need a real Pi reuse the temporary directory as its session directory.
    async fn one_turn(dir: &Path, session: Uuid, text: &str) -> String {
        let prompt = format!("WeChat message:\n{text}");
        let mut run = start_in(dir, dir, session, &prompt, Duration::from_secs(120))
            .await
            .unwrap();
        run.wait().await.unwrap()
    }

    /// Feeds a synthetic event stream through the same reader Pi's stdout goes through.
    async fn reply_from(stream: &str) -> Result<String> {
        collect_reply(BufReader::new(stream.as_bytes())).await
    }

    fn turn(text: &str) -> String {
        serde_json::json!({
            "type": "agent_end",
            "messages": [{"role": "assistant", "stopReason": "stop",
                          "content": [{"type": "text", "text": text}]}],
        })
        .to_string()
    }

    #[tokio::test]
    async fn an_aborted_turn_reports_the_same_text_as_pi() {
        let stream = format!(
            "{{ \"type\": \"message_end\", \"message\": {{}} }}\n{}\n{{\"type\":\"agent_settled\",\"aborted\":true}}\n",
            serde_json::json!({"type": "agent_end", "messages": []})
        );
        assert_eq!(reply_from(&stream).await.unwrap(), ABORTED_REPLY);
    }

    #[tokio::test]
    async fn a_settled_turn_returns_only_its_final_text() {
        let stream = format!(
            "{{\"type\":\"agent_end\",\"willRetry\":true,\"messages\":[]}}\n{}\n{{\"type\":\"agent_settled\",\"aborted\":false}}\n",
            turn("done")
        );
        assert_eq!(reply_from(&stream).await.unwrap(), "done");
    }

    #[tokio::test]
    async fn a_stream_that_ends_before_settling_is_an_error() {
        assert!(reply_from(&format!("{}\n", turn("half"))).await.is_err());
    }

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
    #[ignore = "requires Pi and aborts a real model turn"]
    async fn aborting_a_turn_returns_the_same_text_as_pi() {
        let dir = tempfile::tempdir().unwrap();
        let session = Uuid::new_v4();
        let mut run = start_in(
            dir.path(),
            dir.path(),
            session,
            "Use the bash tool to run: sleep 30; echo done. Then reply with the output.",
            Duration::from_secs(120),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
        run.abort().await.unwrap();
        assert_eq!(run.wait().await.unwrap(), ABORTED_REPLY);
        // The session stays usable after an abort.
        assert!(
            !one_turn(dir.path(), session, "Reply with exactly OK.")
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    #[ignore = "requires Pi and sends synthetic prompts to the configured model"]
    async fn real_pi_returns_only_final_text_and_resumes_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let session = Uuid::new_v4();
        let first = one_turn(
            dir.path(),
            session,
            "Remember the code PI_REPLY_7294. Reply with exactly PI_REPLY_7294 and nothing else.",
        )
        .await;
        assert_eq!(first, "PI_REPLY_7294");
        let second = one_turn(
            dir.path(),
            session,
            "Reply with exactly the code from the previous turn, without any other text.",
        )
        .await;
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
        let reply = one_turn(dir.path(), Uuid::new_v4(), &prompt).await;
        assert_eq!(
            std::fs::read_to_string(output).unwrap(),
            "PI_AGENT_FILE_4521\n"
        );
        assert!(reply.contains("PI_AGENT_FILE_4521"));
    }
}

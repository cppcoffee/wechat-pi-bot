use std::{collections::VecDeque, fs, path::Path, process::Stdio};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::{Duration, timeout},
};
use uuid::Uuid;

use crate::state::STATE_DIR;

const AGENT_SESSION_DIR: &str = "pi-agent-sessions";
const RPC_TIMEOUT: Duration = Duration::from_secs(15);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const ABORTED_REPLY: &str = "Operation aborted.";
pub(crate) const DIALOG_NOTICE: &str = "Pi requested an interactive dialog. This dialog was cancelled because WeChat does not support it yet.";

pub(crate) struct Rpc {
    child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    events: VecDeque<Value>,
}

impl Rpc {
    pub(crate) fn start(cwd: &Path, session: Uuid) -> Result<Self> {
        Self::spawn(cwd, &session_dir()?, session, &[])
    }

    fn spawn(cwd: &Path, dir: &Path, session: Uuid, extra: &[&str]) -> Result<Self> {
        let mut child = Command::new("pi")
            .current_dir(cwd)
            .args(["--mode", "rpc", "--session-dir"])
            .arg(dir)
            .arg("--session-id")
            .arg(session.to_string())
            .args([
                "--append-system-prompt",
                "The user reads on a phone. Reply in their language with at most 3 short sentences or bullets. Give only the result or next action; no preamble, recap, or offers. For coding tasks, remove unnecessary changes and keep only what is necessary; report only the key points.",
            ])
            .args(extra)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // Do not forward provider errors or tool output to the service's log.
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("Could not start Pi. Make sure pi is on your PATH")?;
        let stdin = child.stdin.take().context("Could not open Pi's input")?;
        let stdout =
            BufReader::new(child.stdout.take().context("Could not open Pi's output")?).lines();
        Ok(Self {
            child,
            stdin,
            stdout,
            events: VecDeque::new(),
        })
    }

    pub(crate) async fn shutdown(self) -> Result<()> {
        let Self {
            mut child,
            stdin,
            stdout,
            ..
        } = self;
        drop(stdin);
        let mut stdout = stdout.into_inner();
        let mut sink = tokio::io::sink();
        let exit = timeout(SHUTDOWN_TIMEOUT, async {
            tokio::select! {
                result = child.wait() => result,
                _ = tokio::io::copy(&mut stdout, &mut sink) => child.wait().await,
            }
        })
        .await;
        match exit {
            Ok(result) => {
                result.context("Could not wait for Pi to exit")?;
            }
            Err(_) => {
                log::warn!("Pi did not exit after stdin closed; killing it");
                child.kill().await.context("Could not kill Pi")?;
            }
        }
        Ok(())
    }

    async fn write(&mut self, record: &Value) -> Result<()> {
        self.stdin
            .write_all(format!("{record}\n").as_bytes())
            .await
            .context("Could not write to Pi")
    }

    pub(crate) async fn call(&mut self, mut command: Value) -> Result<Value> {
        let id = Uuid::new_v4().to_string();
        command["id"] = json!(id);
        timeout(RPC_TIMEOUT, async {
            self.write(&command).await?;
            loop {
                let event = self.read().await?;
                if event["type"] == "response" {
                    if event["id"] == id {
                        ensure!(
                            event["command"] == command["type"],
                            "Pi returned the wrong RPC command"
                        );
                        return Ok(event);
                    }
                } else {
                    if event["type"] == "extension_ui_request" {
                        self.dismiss_dialog(&event).await?;
                    }
                    self.events.push_back(event);
                }
            }
        })
        .await
        .context("Pi did not respond to an RPC command")?
    }

    pub(crate) fn buffered(&mut self) -> Option<Value> {
        self.events.pop_front()
    }

    pub(crate) async fn next(&mut self) -> Result<Value> {
        match self.buffered() {
            Some(event) => Ok(event),
            None => self.read().await,
        }
    }

    async fn read(&mut self) -> Result<Value> {
        loop {
            let line = self
                .stdout
                .next_line()
                .await
                .context("Could not read Pi's output")?
                .context("Pi closed its output")?;
            let Ok(event) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            match event["type"].as_str() {
                Some("extension_ui_request")
                    if matches!(
                        event["method"].as_str(),
                        Some("select" | "confirm" | "input" | "editor")
                    ) =>
                {
                    // Write from call/next, not a cancellable `select!` read. Return the record first.
                    return Ok(event);
                }
                Some("response" | "agent_settled" | "message_end" | "extension_error") => {
                    return Ok(event);
                }
                _ => (),
            }
        }
    }

    pub(crate) async fn dismiss_dialog(&mut self, event: &Value) -> Result<()> {
        let id = event["id"].as_str().context("Pi dialog had no ID")?;
        timeout(
            RPC_TIMEOUT,
            self.write(&json!({"type": "extension_ui_response", "id": id, "cancelled": true})),
        )
        .await
        .context("Timed out cancelling a Pi dialog")?
    }
}

fn session_dir() -> Result<std::path::PathBuf> {
    Ok(std::env::current_dir()?
        .join(STATE_DIR)
        .join(AGENT_SESSION_DIR))
}

pub(crate) fn clear_conversation(session: Uuid) -> Result<usize> {
    clear_conversation_in(&session_dir()?, session)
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
        if entry.file_name().to_string_lossy().ends_with(&suffix) && entry.file_type()?.is_file() {
            fs::remove_file(entry.path())?;
            removed += 1;
        }
    }
    Ok(removed)
}

pub(crate) fn assistant_text(event: &Value) -> Option<String> {
    let msg = &event["message"];
    if event["type"] != "message_end"
        || msg["role"] != "assistant"
        || !matches!(msg["stopReason"].as_str(), Some("stop" | "toolUse"))
    {
        return None;
    }
    let text: String = msg["content"]
        .as_array()?
        .iter()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str())
        .collect();
    let text = text.trim();
    (!text.is_empty() && !has_dsml_marker(text)).then(|| text.to_owned())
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
    fn only_finished_visible_assistant_text_is_forwarded() {
        let mut event = json!({"type":"message_end","message":{"role":"assistant","stopReason":"toolUse","content":[
            {"type":"thinking","thinking":"private"},{"type":"text","text":"Visible"}]}});
        assert_eq!(assistant_text(&event).as_deref(), Some("Visible"));
        event["message"]["stopReason"] = json!("error");
        assert!(assistant_text(&event).is_none());
        event["message"]["stopReason"] = json!("stop");
        event["message"]["content"][1]["text"] = json!("ordinary DSML note");
        assert_eq!(
            assistant_text(&event).as_deref(),
            Some("ordinary DSML note")
        );
        event["message"]["content"][1]["text"] = json!("</|DSML|function_calls>");
        assert!(assistant_text(&event).is_none());
    }

    #[test]
    fn clearing_a_conversation_removes_only_its_own_session_files() {
        let dir = tempfile::tempdir().unwrap();
        let session = Uuid::new_v4();
        for id in [session, Uuid::new_v4()] {
            fs::write(dir.path().join(format!("example_{id}.jsonl")), "{}").unwrap();
        }
        assert_eq!(clear_conversation_in(dir.path(), session).unwrap(), 1);
        assert_eq!(clear_conversation_in(dir.path(), session).unwrap(), 0);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    #[ignore = "requires Pi and a configured model; aborts a synthetic prompt"]
    async fn real_pi_queues_and_aborts_without_running_pending_input() {
        let dir = tempfile::tempdir().unwrap();
        let mut rpc = Rpc::spawn(dir.path(), dir.path(), Uuid::new_v4(), &[]).unwrap();
        let response = rpc.call(json!({"type":"prompt","message":"Write a detailed explanation of how a dictionary is organized."})).await.unwrap();
        assert_eq!(response["data"]["disposition"], "started");
        for (behavior, text) in [
            ("steer", "QUEUE_STEER_SYNTHETIC"),
            ("followUp", "QUEUE_FOLLOWUP_SYNTHETIC"),
        ] {
            let response = rpc
                .call(json!({"type":"prompt","message":text,"streamingBehavior":behavior}))
                .await
                .unwrap();
            assert_eq!(response["data"]["disposition"], "queued");
        }
        let cleared = rpc.call(json!({"type":"clear_queue"})).await.unwrap();
        assert_eq!(
            cleared["data"]["steering"],
            json!(["QUEUE_STEER_SYNTHETIC"])
        );
        assert_eq!(
            cleared["data"]["followUp"],
            json!(["QUEUE_FOLLOWUP_SYNTHETIC"])
        );
        assert_eq!(
            rpc.call(json!({"type":"abort"})).await.unwrap()["success"],
            true
        );
        let settled = timeout(Duration::from_secs(5), async {
            loop {
                let event = rpc.next().await.unwrap();
                if event["type"] == "agent_settled" {
                    break event;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(settled["aborted"], true);
        let response = rpc.call(json!({"type":"get_messages"})).await.unwrap();
        let messages = response["data"]["messages"].to_string();
        assert!(messages.contains("dictionary"));
        assert!(!messages.contains("QUEUE_STEER_SYNTHETIC"));
        assert!(!messages.contains("QUEUE_FOLLOWUP_SYNTHETIC"));
    }

    #[tokio::test]
    #[ignore = "requires Pi and a configured model to answer synthetic prompts"]
    async fn real_pi_reuses_the_process_and_restores_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let session = Uuid::new_v4();
        let mut rpc = Rpc::spawn(dir.path(), dir.path(), session, &[]).unwrap();
        let pid = rpc.child.id();
        async fn ask(rpc: &mut Rpc, text: &str) -> String {
            let response = rpc
                .call(json!({"type":"prompt","message":text}))
                .await
                .unwrap();
            assert_eq!(response["data"]["disposition"], "started");
            timeout(Duration::from_secs(90), async {
                let mut last = String::new();
                loop {
                    let event = rpc.next().await.unwrap();
                    if let Some(text) = assistant_text(&event) {
                        last = text;
                    }
                    if event["type"] == "agent_settled" {
                        return last;
                    }
                }
            })
            .await
            .unwrap()
        }
        let marker = format!("PI_TEST_{}", Uuid::new_v4().simple());
        let first = ask(
            &mut rpc,
            &format!("Remember this exact marker: {marker}. Reply with the marker."),
        )
        .await;
        assert!(first.contains(&marker), "Pi did not acknowledge the marker");
        let second = ask(
            &mut rpc,
            "Repeat the exact marker I gave you in the previous message.",
        )
        .await;
        assert!(second.contains(&marker), "Pi did not recall the marker");
        assert_eq!(rpc.child.id(), pid);
        rpc.shutdown().await.unwrap();
        let mut rpc = Rpc::spawn(dir.path(), dir.path(), session, &[]).unwrap();
        let response = rpc.call(json!({"type":"get_state"})).await.unwrap();
        assert_eq!(response["data"]["sessionId"], session.to_string());
        assert!(response["data"]["messageCount"].as_u64().unwrap() >= 4);
        let created = rpc.call(json!({"type":"new_session"})).await.unwrap();
        assert_eq!(created["data"]["cancelled"], false);
        let fresh = rpc.call(json!({"type":"get_state"})).await.unwrap();
        let new_id = Uuid::parse_str(fresh["data"]["sessionId"].as_str().unwrap()).unwrap();
        assert_ne!(new_id, session);
        assert_eq!(fresh["data"]["messageCount"], 0);
    }
}

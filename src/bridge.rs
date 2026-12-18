use std::{
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use reqwest::Client;
use serde_json::{Value, json};
use tokio::{
    sync::watch,
    time::{Duration, Instant, sleep, sleep_until},
};
use uuid::Uuid;

use crate::{
    command::{self, Command},
    config::PiConfig,
    ilink::Session,
    pi::{self, Rpc},
    state::{self, Delivery, Outgoing, Phase, State},
};

const PI_FALLBACK_REPLY: &str =
    "Pi did not return a usable reply. Check whether your request made changes before retrying.";
const INTERRUPTED_REPLY: &str = "The bot restarted before recording a reply. This request will not be run again automatically. Check whether it made changes before retrying.";
const RESTART_REPLY: &str = "Restarting the bot.";
const MAX_MESSAGE_BYTES: usize = 10_000;
const PAUSE_POLL_AT: usize = 64;
const REPLY_LIMIT: usize = 4000;

struct Active {
    members: Vec<Uuid>,
    context: String,
    finished_text: bool,
}

struct Bridge {
    state: State,
    cwd: PathBuf,
    configured_cwd: PathBuf,
    rpc: Option<Rpc>,
    active: Option<Active>,
    idle_timeout: Duration,
    typing: watch::Sender<Option<String>>,
}

pub(crate) async fn run(client: &Client, state: State, config: &PiConfig) -> Result<()> {
    let configured_cwd = config.working_directory()?;
    let cwd = state
        .working_directory
        .clone()
        .unwrap_or_else(|| configured_cwd.clone());
    let session = Session::new(client, state.credentials.clone())?;
    let (typing, mut contexts) = watch::channel(None::<String>);
    let mut bridge = Bridge {
        state,
        cwd,
        configured_cwd,
        rpc: None,
        active: None,
        idle_timeout: config.idle_timeout(),
        typing,
    };
    bridge.recover()?;
    log::info!(
        "Listening for WeChat messages (inbox={}, outbox={})",
        bridge.state.inbox.len(),
        bridge.state.outbox.len()
    );
    tokio::select! {
        result = bridge.drive(&session) => result,
        () = async {
            while contexts.changed().await.is_ok() {
                let context = contexts.borrow_and_update().clone();
                if let Some(context) = context {
                    session.with_typing(&context, contexts.changed()).await.ok();
                    // `changed` consumed notification, but not the latest context; re-read it.
                    contexts.mark_changed();
                }
            }
        } => Ok(()),
    }
}

impl Bridge {
    fn recover(&mut self) -> Result<()> {
        // Keep existing queued messages and migrate older persisted replies in order.
        let ids: Vec<_> = self
            .state
            .inbox
            .iter()
            .filter(|entry| !matches!(entry.phase, Phase::Queued))
            .map(|entry| entry.id)
            .collect();
        if ids.is_empty() {
            return Ok(());
        }
        for id in ids {
            let entry = self.remove(id);
            let (answer, restart) = match entry.phase {
                Phase::Running => (INTERRUPTED_REPLY.to_owned(), false),
                Phase::Reply(answer) => {
                    let restart = answer == RESTART_REPLY
                        && Command::parse(&entry.text) == Some(Command::Restart);
                    (answer, restart)
                }
                Phase::Queued => unreachable!(),
            };
            self.enqueue(entry.id, &entry.context, &answer, restart);
        }
        state::save(&self.state)
    }

    async fn drive(&mut self, session: &Session) -> Result<()> {
        let mut poll = None;
        let mut send = None;
        let mut send_retry = None;
        let mut idle_deadline = None;
        loop {
            if poll.is_none() && self.state.inbox.len() + self.state.outbox.len() < PAUSE_POLL_AT {
                let cursor = self.state.cursor.clone();
                poll = Some(Box::pin(async move { session.poll(&cursor).await }));
            }
            if send.is_none()
                && send_retry.is_none()
                && let Some(entry) = self.state.outbox.front()
            {
                let (id, context, text) = (entry.id, entry.context.clone(), entry.text.clone());
                send = Some(Box::pin(async move {
                    session.send_reply(id, &context, &text).await
                }));
            }
            if let Some(event) = self.rpc.as_mut().and_then(Rpc::buffered) {
                if let Err(error) = self.event(event, true).await {
                    self.pi_failed(error)?;
                }
                continue;
            }
            let choice = self.next_input();
            if self.rpc.is_some() && self.active.is_none() && self.state.inbox.is_empty() {
                idle_deadline.get_or_insert_with(|| Instant::now() + self.idle_timeout);
            } else {
                idle_deadline = None;
            }
            tokio::select! {
                // Keep HTTP futures across iterations: processing an event does not cancel a send or a poll.
                biased;
                _ = async { send_retry.as_mut().unwrap().await }, if send_retry.is_some() => {
                    send_retry = None;
                }
                result = async { send.as_mut().unwrap().await }, if send.is_some() => {
                    send = None;
                    if let Err(error) = result {
                        log::warn!("WeChat rejected reply {}; retrying in 60s: {error:#}", self.state.outbox.front().unwrap().id);
                        send_retry = Some(Box::pin(sleep(Duration::from_secs(60))));
                        continue;
                    }
                    let entry = self.state.outbox.pop_front().unwrap();
                    state::save(&self.state)?;
                    log::info!("WeChat accepted reply {} (outbox={})", entry.id, self.state.outbox.len());
                    if entry.restart {
                        self.recycle_pi("bot restart").await?;
                        let error = std::process::Command::new(std::env::current_exe()?).arg("run").exec();
                        return Err(error).context("Could not restart the bot");
                    }
                }
                event = async { self.rpc.as_mut().unwrap().next().await }, if self.rpc.is_some() => {
                    let result = match event { Ok(event) => self.event(event, false).await, Err(error) => Err(error) };
                    if let Err(error) = result { self.pi_failed(error)?; }
                }
                _ = async {}, if choice.is_some() => self.dispatch(choice.unwrap()).await?,
                updates = async { poll.as_mut().unwrap().await }, if poll.is_some() => {
                    poll = None;
                    receive(session, &mut self.state, updates?)?;
                }
                _ = async { sleep_until(idle_deadline.unwrap()).await }, if idle_deadline.is_some() => {
                    self.recycle_pi("idle timeout").await?;
                }
            }
        }
    }

    fn next_input(&self) -> Option<Uuid> {
        if self.state.outbox.iter().any(|e| e.restart) {
            return None;
        }
        if self.state.outbox.len() >= PAUSE_POLL_AT {
            return None;
        }
        let queued = || {
            self.state
                .inbox
                .iter()
                .filter(|e| matches!(e.phase, Phase::Queued))
        };
        if self.active.is_some()
            && let Some(esc) = queued().find(|e| Command::parse(&e.text) == Some(Command::Esc))
        {
            return Some(esc.id);
        }
        if let Some(local) = queued().find(|e| is_local_command(&e.text)) {
            return Some(local.id);
        }
        let next = queued().next()?;
        if self.active.is_some()
            && !matches!(
                Command::parse(&next.text),
                None | Some(
                    Command::Later(_) | Command::Skill(_) | Command::Status | Command::Drop(_)
                )
            )
        {
            return None;
        }
        Some(next.id)
    }

    fn remove(&mut self, id: Uuid) -> Delivery {
        let index = self
            .state
            .inbox
            .iter()
            .position(|entry| entry.id == id)
            .unwrap();
        self.state.inbox.remove(index).unwrap()
    }

    fn enqueue(&mut self, id: Uuid, context: &str, text: &str, restart: bool) {
        for (index, part) in reply_parts(text).enumerate() {
            self.state.outbox.push_back(Outgoing {
                id: if index == 0 { id } else { Uuid::new_v4() },
                context: context.to_owned(),
                text: part.to_owned(),
                restart,
            });
        }
    }

    fn complete(&mut self, id: Uuid, answer: &str, restart: bool) -> Result<()> {
        let entry = self.remove(id);
        self.enqueue(id, &entry.context, answer, restart);
        state::save(&self.state)
    }

    async fn recycle_pi(&mut self, reason: &str) -> Result<()> {
        if let Some(rpc) = self.rpc.take() {
            rpc.shutdown().await?;
            log::info!("Pi process closed ({reason})");
        }
        Ok(())
    }

    fn use_configured_directory(&mut self) {
        self.cwd = self.configured_cwd.clone();
        self.state.working_directory = None;
    }

    async fn call(&mut self, command: Value) -> Result<Value> {
        if self.rpc.is_none() {
            self.rpc = Some(Rpc::start(&self.cwd, self.state.pi_session)?);
        }
        self.rpc.as_mut().unwrap().call(command).await
    }

    async fn dispatch(&mut self, id: Uuid) -> Result<()> {
        let entry = self.state.inbox.iter_mut().find(|e| e.id == id).unwrap();
        entry.phase = Phase::Running;
        let text = entry.text.clone();
        let context = entry.context.clone();
        state::save(&self.state)?;
        log::info!("Handling message {id} (pending={})", self.state.inbox.len());
        let command = Command::parse(&text);
        let previous_session = self.state.pi_session;
        let result = match command {
            Some(Command::Esc) if self.active.is_some() => self.interrupt(id).await,
            Some(Command::Restart) => return self.complete(id, RESTART_REPLY, true),
            Some(Command::Later("")) => return self.complete(id, "Use /later <text>.", false),
            Some(Command::Later(message)) if message.starts_with('/') => {
                return self.complete(id, "/later accepts task text, not commands.", false);
            }
            Some(Command::Later(message)) => self.prompt(id, context, message, "followUp").await,
            None => self.prompt(id, context, &text, "steer").await,
            Some(Command::Skill(arg)) if !arg.is_empty() => {
                self.prompt(id, context, &format!("/skill:{arg}"), "steer")
                    .await
            }
            Some(Command::New) => {
                if self.rpc.is_some() {
                    match self.control(Command::New, &context).await {
                        Ok(answer) => {
                            let changed = self.state.pi_session != previous_session;
                            if changed {
                                self.use_configured_directory();
                            }
                            self.complete(id, &answer, false)?;
                            if changed {
                                self.recycle_pi("/new").await?;
                            }
                            return Ok(());
                        }
                        Err(error) => Err(error),
                    }
                } else {
                    self.state.pi_session = Uuid::new_v4();
                    self.use_configured_directory();
                    return self.complete(
                        id,
                        "New Pi session selected. Send a message to start it.",
                        false,
                    );
                }
            }
            Some(Command::Status) => self
                .status()
                .await
                .and_then(|answer| self.complete(id, &answer, false)),
            Some(Command::Drop(prefix)) => self
                .drop_queue(prefix)
                .await
                .and_then(|answer| self.complete(id, &answer, false)),
            Some(
                cmd @ (Command::Session
                | Command::Model(_)
                | Command::Thinking(_)
                | Command::Commands
                | Command::Skill(_)),
            ) => self
                .control(cmd, &context)
                .await
                .and_then(|answer| self.complete(id, &answer, false)),
            Some(cmd) => {
                let reason = match cmd {
                    Command::Change(_) => "/cd",
                    Command::Clear => "/clear",
                    _ => "/quit",
                };
                let reset_directory = matches!(cmd, Command::Clear | Command::Quit);
                if cmd == Command::Clear {
                    self.recycle_pi(reason).await?;
                }
                let reply = command::reply(cmd, &mut self.state, &mut self.cwd)?;
                if reset_directory {
                    self.use_configured_directory();
                }
                if self.state.pi_session != previous_session {
                    self.recycle_pi(reason).await?;
                }
                return self.complete(id, &reply, false);
            }
        };
        if let Err(error) = result {
            self.pi_failed(error)?;
            if self.state.inbox.iter().any(|e| e.id == id) {
                self.complete(id, PI_FALLBACK_REPLY, false)?;
            }
        }
        Ok(())
    }

    async fn prompt(
        &mut self,
        id: Uuid,
        context: String,
        text: &str,
        behavior: &str,
    ) -> Result<()> {
        let reply = self
            .call(json!({"type":"prompt","message":text,"streamingBehavior":behavior}))
            .await?;
        let disposition = reply["data"]["disposition"].as_str();
        if reply["success"] != true {
            self.flush_events(&context).await?;
            return self.complete(id, "Pi rejected the input. Check the model configuration or try again when Pi is idle.", false);
        }
        match disposition {
            Some("started") => {
                // An earlier run can settle during prompt preflight, before this one starts.
                self.flush_events(&context).await?;
                ensure!(
                    self.active.is_none(),
                    "Pi started a run before the previous run settled"
                );
                self.typing.send_replace(Some(context.clone()));
                self.active = Some(Active {
                    members: vec![id],
                    context,
                    finished_text: false,
                });
            }
            Some("queued") => {
                self.active
                    .as_mut()
                    .context("Pi queued input without an active run")?
                    .members
                    .push(id);
                // A failed status read must not cost the queued task; the next read reports it.
                let pending = match self.call(json!({"type":"get_state"})).await {
                    Ok(response) if response["success"] == true => {
                        response["data"]["pendingMessageCount"].as_u64()
                    }
                    _ => None,
                };
                let answer = match pending {
                    Some(pending) => format!("Queued ({pending} pending)."),
                    None => "Queued.".to_owned(),
                };
                self.enqueue(Uuid::new_v4(), &context, &answer, false);
                state::save(&self.state)?;
                self.flush_events(&context).await?;
            }
            Some("handled") => {
                self.flush_events(&context).await?;
                self.complete(id, "Pi handled the input.", false)?;
            }
            _ => anyhow::bail!("Pi returned an unknown prompt disposition"),
        }
        Ok(())
    }

    async fn flush_events(&mut self, context: &str) -> Result<()> {
        while let Some(event) = self.rpc.as_mut().and_then(Rpc::buffered) {
            if event["type"] == "extension_ui_request" && self.active.is_none() {
                self.enqueue(Uuid::new_v4(), context, pi::DIALOG_NOTICE, false);
                state::save(&self.state)?;
            } else {
                self.event(event, true).await?;
            }
        }
        Ok(())
    }

    async fn event(&mut self, event: Value, dismissed: bool) -> Result<()> {
        let kind = event["type"].as_str();
        if kind == Some("extension_ui_request") {
            if !dismissed {
                self.rpc.as_mut().unwrap().dismiss_dialog(&event).await?;
            }
            if let Some(context) = self.active.as_ref().map(|a| a.context.clone()) {
                self.enqueue(Uuid::new_v4(), &context, pi::DIALOG_NOTICE, false);
                state::save(&self.state)?;
            }
        } else if kind == Some("extension_error") {
            log::warn!("Pi reported an extension error");
        } else if kind == Some("agent_settled") {
            self.finish_active(if event["aborted"] == true {
                Some(pi::ABORTED_REPLY)
            } else {
                None
            })?;
        } else if kind == Some("message_end")
            && event["message"]["role"] == "assistant"
            && let Some(active) = &mut self.active
        {
            let text = pi::assistant_text(&event);
            active.finished_text = text.is_some() && event["message"]["stopReason"] == "stop";
            if let Some(text) = text {
                let context = active.context.clone();
                self.enqueue(Uuid::new_v4(), &context, &text, false);
                state::save(&self.state)?;
            }
        }
        Ok(())
    }

    fn finish_active(&mut self, notice: Option<&str>) -> Result<()> {
        if let Some(active) = self.active.take() {
            self.typing.send_replace(None);
            if let Some(text) = notice.or((!active.finished_text).then_some(PI_FALLBACK_REPLY)) {
                self.enqueue(Uuid::new_v4(), &active.context, text, false);
            }
            self.state
                .inbox
                .retain(|entry| !active.members.contains(&entry.id));
            state::save(&self.state)?;
        }
        Ok(())
    }

    fn pi_failed(&mut self, error: anyhow::Error) -> Result<()> {
        if error.is::<state::SaveError>() {
            return Err(error);
        }
        log::warn!("Pi RPC failed: {error:#}");
        self.rpc = None;
        self.finish_active(Some(PI_FALLBACK_REPLY))
    }

    async fn status(&mut self) -> Result<String> {
        let unsent = self
            .state
            .inbox
            .iter()
            .filter(|entry| matches!(entry.phase, Phase::Queued))
            .count();
        let data = if self.rpc.is_some() {
            let response = self.call(json!({"type":"get_state"})).await?;
            ensure!(
                response["success"] == true,
                "Pi could not report its status"
            );
            Some(response["data"].clone())
        } else {
            None
        };
        Ok(status_text(
            &self.cwd,
            self.state.pi_session,
            unsent,
            self.state.outbox.len(),
            data.as_ref(),
        ))
    }

    async fn drop_queue(&mut self, prefix: &str) -> Result<String> {
        if self.active.is_none() || self.rpc.is_none() {
            return Ok("Nothing is queued.".into());
        }
        let cleared = self.call(json!({"type":"clear_queue"})).await?;
        ensure!(cleared["success"] == true, "Pi could not report its queue");
        let items: Vec<(&str, &str)> = [("steering", "steer"), ("followUp", "followUp")]
            .into_iter()
            .flat_map(|(field, behavior)| {
                cleared["data"][field]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(move |text| (behavior, text))
            })
            .collect();
        let query = prefix.trim();
        let choice = query_drop(&items, query);
        let dropped = match choice {
            DropChoice::Dropped(index) => Some(index),
            _ => None,
        };
        let kept: Vec<(&str, &str)> = items
            .iter()
            .enumerate()
            .filter(|(index, _)| Some(*index) != dropped)
            .map(|(_, item)| *item)
            .collect();
        // Re-send directly, not through prompt(), so restoring the queue sends no ack for each item.
        // shortcut: a run that settles while these are re-sent drops that run's reply text, one RPC round trip wide.
        for (behavior, text) in &kept {
            let reply = self
                .call(json!({"type":"prompt","message":text,"streamingBehavior":behavior}))
                .await?;
            ensure!(reply["success"] == true, "Pi rejected a queued message");
        }
        let queue = queue_list(&kept);
        Ok(match choice {
            DropChoice::Dropped(index) => format!("Dropped: {}\n{queue}", short(items[index].1)),
            DropChoice::Listed => queue,
            DropChoice::OutOfRange(number) => {
                format!("No queued message number {number}.\n{queue}")
            }
            DropChoice::NoPrefix => format!("No queued message starts with {query:?}.\n{queue}"),
            DropChoice::Ambiguous(count) => {
                format!(
                    "{count} queued messages start with {query:?}. Use a longer prefix.\n{queue}"
                )
            }
        })
    }

    async fn interrupt(&mut self, id: Uuid) -> Result<()> {
        let cleared = self.call(json!({"type":"clear_queue"})).await?;
        ensure!(cleared["success"] == true, "Pi could not clear its queue");
        let result = self.call(json!({"type":"abort"})).await?;
        ensure!(result["success"] == true, "Pi could not abort its run");
        let mut returned = Vec::new();
        let mut expanded = 0;
        for field in ["steering", "followUp"] {
            for text in cleared["data"][field]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                // Do not echo resource-expanded templates or input injected by an extension.
                if self.active.as_ref().is_some_and(|a| {
                    self.state
                        .inbox
                        .iter()
                        .any(|e| a.members.contains(&e.id) && input_text(&e.text) == text)
                }) {
                    returned.push(text.to_owned());
                } else {
                    expanded += 1;
                }
            }
        }
        let context = self
            .state
            .inbox
            .iter()
            .find(|e| e.id == id)
            .unwrap()
            .context
            .clone();
        self.flush_events(&context).await?;
        let mut before_escape = true;
        self.state.inbox.retain(|entry| {
            if entry.id == id {
                before_escape = false;
            }
            if before_escape
                && matches!(entry.phase, Phase::Queued)
                && matches!(
                    Command::parse(&entry.text),
                    None | Some(Command::Later(_) | Command::Skill(_))
                )
            {
                returned.push(input_text(&entry.text).to_owned());
                false
            } else {
                true
            }
        });
        let mut answer = "Abort confirmed.".to_owned();
        if !returned.is_empty() {
            answer.push_str(&format!(
                "\nPending input returned (not run):\n{}",
                returned.join("\n")
            ));
        }
        if expanded != 0 {
            answer.push_str(&format!(
                "\nAlso removed {expanded} expanded or extension-generated input(s)."
            ));
        }
        self.complete(id, &answer, false)
    }

    async fn control(&mut self, cmd: Command<'_>, context: &str) -> Result<String> {
        let (request, field) = match cmd {
            Command::New => (json!({"type":"new_session"}), "new_session"),
            Command::Session => (json!({"type":"get_state"}), "session"),
            Command::Model("") => (json!({"type":"get_available_models"}), "models"),
            Command::Model(name) => {
                let Some((provider, model)) = name.split_once('/') else {
                    return Ok("Use /model <provider/model>. Send /model to list models.".into());
                };
                (
                    json!({"type":"set_model","provider":provider,"modelId":model}),
                    "model",
                )
            }
            Command::Thinking("") => (json!({"type":"get_state"}), "thinking"),
            Command::Thinking(level) => {
                let levels = self
                    .call(json!({"type":"get_available_thinking_levels"}))
                    .await?;
                if !levels["data"]["levels"]
                    .as_array()
                    .is_some_and(|levels| levels.iter().any(|v| v == level))
                {
                    return Ok("Thinking level not supported by the current model.".into());
                }
                (
                    json!({"type":"set_thinking_level","level":level}),
                    "set_thinking",
                )
            }
            Command::Commands => (json!({"type":"get_commands"}), "commands"),
            Command::Skill(_) => (json!({"type":"get_commands"}), "skills"),
            _ => unreachable!(),
        };
        let response = self.call(request).await?;
        self.flush_events(context).await?;
        if response["success"] != true {
            return Ok("Pi rejected this command.".into());
        }
        let data = &response["data"];
        Ok(match field {
            "new_session" if data["cancelled"] == true => "Pi cancelled the session change.".into(),
            "new_session" => {
                let response = self.call(json!({"type":"get_state"})).await?;
                self.flush_events(context).await?;
                ensure!(
                    response["success"] == true,
                    "Pi could not report the new session"
                );
                let id = response["data"]["sessionId"]
                    .as_str()
                    .context("Pi did not return a session ID")?;
                self.state.pi_session =
                    Uuid::parse_str(id).context("Pi returned an invalid session ID")?;
                "New Pi session started.".into()
            }
            "session" => format!(
                "Session: {}\nModel: {}\nThinking: {}\nMessages: {}\nDirectory: {}",
                data["sessionId"].as_str().unwrap_or("unknown"),
                model_name(&data["model"]),
                data["thinkingLevel"].as_str().unwrap_or("unknown"),
                data["messageCount"].as_u64().unwrap_or(0),
                self.cwd.display()
            ),
            "models" => list_values(&data["models"], model_name, "No models available."),
            "model" => format!("Model: {}", model_name(data)),
            "thinking" => format!(
                "Thinking: {}",
                data["thinkingLevel"].as_str().unwrap_or("unknown")
            ),
            "set_thinking" => "Thinking level updated.".into(),
            "commands" | "skills" => list_values(
                &data["commands"],
                |command| {
                    if field == "skills" && command["source"] != "skill" {
                        return String::new();
                    }
                    command["name"]
                        .as_str()
                        .map(|name| format!("/{name}"))
                        .unwrap_or_default()
                },
                "No matching Pi commands.",
            ),
            _ => unreachable!(),
        })
    }
}

fn is_local_command(text: &str) -> bool {
    matches!(Command::parse(text), Some(Command::Help | Command::List(_)))
}

fn input_text(text: &str) -> &str {
    if let Some(Command::Later(text)) = Command::parse(text) {
        text
    } else {
        text
    }
}

fn short(text: &str) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(40).collect();
    if chars.next().is_some() {
        head + "…"
    } else {
        head
    }
}

#[derive(Debug, PartialEq, Eq)]
enum DropChoice {
    Listed,
    Dropped(usize),
    OutOfRange(String),
    NoPrefix,
    Ambiguous(usize),
}

fn query_drop(items: &[(&str, &str)], query: &str) -> DropChoice {
    if query.is_empty() {
        return DropChoice::Listed;
    }
    if query.bytes().all(|byte| byte.is_ascii_digit()) {
        let index = query
            .parse::<usize>()
            .ok()
            .and_then(|number| number.checked_sub(1))
            .filter(|&index| index < items.len());
        return match index {
            Some(index) => DropChoice::Dropped(index),
            None => DropChoice::OutOfRange(query.to_owned()),
        };
    }
    let matched: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, (_, text))| text.starts_with(query))
        .map(|(index, _)| index)
        .collect();
    match matched.as_slice() {
        [] => DropChoice::NoPrefix,
        [index] => DropChoice::Dropped(*index),
        _ => DropChoice::Ambiguous(matched.len()),
    }
}

fn queue_list(items: &[(&str, &str)]) -> String {
    if items.is_empty() {
        return "Queue: empty".into();
    }
    let mut text = format!("Queue: {}", items.len());
    for (index, (behavior, body)) in items.iter().enumerate() {
        text.push_str(&format!("\n{}. [{behavior}] {}", index + 1, short(body)));
    }
    text
}

fn status_text(
    cwd: &Path,
    session: Uuid,
    unsent: usize,
    replies: usize,
    data: Option<&Value>,
) -> String {
    let mut text = format!(
        "Directory: {}\nSession: {session}\nPi: {}\nPending: {unsent} input, {replies} replies",
        cwd.display(),
        if data.is_some() {
            "running"
        } else {
            "not running"
        },
    );
    if let Some(data) = data {
        text.push_str(&format!(
            "\nRun: {}   Queue: {}\nModel: {}   Thinking: {}   Messages: {}",
            if data["isStreaming"] == true {
                "streaming"
            } else {
                "idle"
            },
            data["pendingMessageCount"].as_u64().unwrap_or(0),
            model_name(&data["model"]),
            data["thinkingLevel"].as_str().unwrap_or("unknown"),
            data["messageCount"].as_u64().unwrap_or(0),
        ));
    }
    text
}

fn model_name(model: &Value) -> String {
    match (model["provider"].as_str(), model["id"].as_str()) {
        (Some(provider), Some(id)) => format!("{provider}/{id}"),
        _ => "none".into(),
    }
}

fn list_values(value: &Value, render: impl Fn(&Value) -> String, empty: &str) -> String {
    let lines: Vec<_> = value
        .as_array()
        .into_iter()
        .flatten()
        .map(render)
        .filter(|v| !v.is_empty())
        .collect();
    if lines.is_empty() {
        empty.into()
    } else {
        lines.join("\n")
    }
}

fn reply_parts(mut text: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        if text.is_empty() {
            return None;
        }
        let mut end = text.len().min(REPLY_LIMIT);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let (part, rest) = text.split_at(end);
        text = rest;
        Some(part)
    })
}
fn receive(session: &Session, state: &mut State, updates: crate::ilink::Updates) -> Result<()> {
    let messages = updates
        .messages
        .iter()
        .filter_map(|message| session.owner_text(message));
    commit_batch(state, updates.cursor, messages, state::save)
}

// The cursor and the whole inbox must be committed in the same atomic write.
fn commit_batch<'a>(
    state: &mut State,
    cursor: Option<String>,
    messages: impl Iterator<Item = (&'a str, String)>,
    save: impl FnOnce(&State) -> Result<()>,
) -> Result<()> {
    let mut messages = messages.peekable();
    let Some(cursor) = cursor.filter(|cursor| !cursor.is_empty() && *cursor != state.cursor) else {
        ensure!(
            messages.peek().is_none(),
            "Cannot process WeChat messages without a new cursor"
        );
        return Ok(());
    };
    let mut count = 0;
    for (context, text) in messages {
        let id = Uuid::new_v4();
        let context = context.to_owned();
        if text.len() > MAX_MESSAGE_BYTES {
            state.outbox.push_back(Outgoing {
                id,
                context,
                text: "Message too long (limit 10000 bytes).".to_owned(),
                restart: false,
            });
        } else {
            state.inbox.push_back(Delivery {
                id,
                context,
                text,
                phase: Phase::Queued,
            });
        }
        count += 1;
    }
    state.cursor = cursor;
    save(state)?;
    if count != 0 {
        log::info!(
            "Saved incoming batch (messages={count}, pending={})",
            state.inbox.len()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bridge_with_queue(texts: &[&str], active: bool) -> (Bridge, Vec<Uuid>) {
        let state: State = serde_json::from_value(json!({
            "base": "https://ilinkai.weixin.qq.com",
            "token": "test-token",
            "owner": "owner",
            "pi_session": "12345678-1234-4234-8234-123456789abc",
            "cursor": "last-batch",
        }))
        .unwrap();
        let mut state = State::new(state.credentials);
        let ids = texts
            .iter()
            .map(|text| {
                let id = Uuid::new_v4();
                state.inbox.push_back(Delivery {
                    id,
                    context: "context".into(),
                    text: (*text).into(),
                    phase: Phase::Queued,
                });
                id
            })
            .collect();
        let (typing, _) = watch::channel(None);
        let cwd = PathBuf::from("/work");
        (
            Bridge {
                state,
                cwd: cwd.clone(),
                configured_cwd: cwd,
                rpc: None,
                active: active.then(|| Active {
                    members: Vec::new(),
                    context: "context".into(),
                    finished_text: false,
                }),
                idle_timeout: Duration::from_secs(60),
                typing,
            },
            ids,
        )
    }

    #[test]
    fn local_commands_respond_immediately_ahead_of_queued_input() {
        let (bridge, ids) = bridge_with_queue(&["/new", "/ls src", "later"], true);
        assert_eq!(bridge.next_input(), Some(ids[1]));
        let (bridge, ids) = bridge_with_queue(&["/help"], true);
        assert_eq!(bridge.next_input(), Some(ids[0]));
        let (bridge, ids) = bridge_with_queue(&["later", "/help"], false);
        assert_eq!(bridge.next_input(), Some(ids[1]));
        let (bridge, _) = bridge_with_queue(&["/new"], true);
        assert_eq!(bridge.next_input(), None);
        let (bridge, ids) = bridge_with_queue(&["/help", "/esc"], true);
        assert_eq!(bridge.next_input(), Some(ids[1]));
        for command in ["/ls", "/ls ..", "/help", "/h"] {
            assert!(is_local_command(command), "{command}");
        }
        for command in ["/cd ..", "/status", "/drop 1", "/new", "/huh", "hello"] {
            assert!(!is_local_command(command), "{command}");
        }
    }

    #[test]
    fn drop_selects_by_number_or_unique_prefix() {
        let items = [
            ("steer", "alpha"),
            ("followUp", "beta"),
            ("steer", "alpine"),
        ];
        assert_eq!(query_drop(&items, ""), DropChoice::Listed);
        assert_eq!(query_drop(&items, "2"), DropChoice::Dropped(1));
        assert_eq!(query_drop(&items, "3"), DropChoice::Dropped(2));
        assert_eq!(query_drop(&items, "0"), DropChoice::OutOfRange("0".into()));
        assert_eq!(query_drop(&items, "4"), DropChoice::OutOfRange("4".into()));
        assert_eq!(query_drop(&items, "bet"), DropChoice::Dropped(1));
        assert_eq!(query_drop(&items, "alpha"), DropChoice::Dropped(0));
        assert_eq!(query_drop(&items, "al"), DropChoice::Ambiguous(2));
        assert_eq!(query_drop(&items, "missing"), DropChoice::NoPrefix);
    }

    #[test]
    fn queue_list_truncates_long_input_and_counts() {
        assert_eq!(queue_list(&[]), "Queue: empty");
        let long = "字".repeat(41);
        let text = queue_list(&[("steer", "启动了吗"), ("followUp", long.as_str())]);
        assert!(
            text.starts_with("Queue: 2\n1. [steer] 启动了吗\n2. [followUp] 字"),
            "{text}"
        );
        assert!(text.ends_with('…'), "{text}");
        assert_eq!(short("abc"), "abc");
        assert_eq!(short(&"a".repeat(40)), "a".repeat(40));
        assert_eq!(short(&"a".repeat(41)), format!("{}…", "a".repeat(40)));
    }

    #[test]
    fn status_reports_local_and_pi_counts() {
        let cwd = PathBuf::from("/work");
        let session = Uuid::nil();

        let idle = status_text(&cwd, session, 1, 2, None);
        assert!(idle.contains("Pi: not running"), "{idle}");
        assert!(idle.contains("Pending: 1 input, 2 replies"), "{idle}");
        assert!(!idle.contains("Queue:"), "{idle}");

        let data = json!({"isStreaming": true, "pendingMessageCount": 3, "messageCount": 7,
            "thinkingLevel": "high", "model": {"provider": "p", "id": "m"}});
        let running = status_text(&cwd, session, 0, 0, Some(&data));
        assert!(running.contains("Pi: running"), "{running}");
        assert!(running.contains("Run: streaming   Queue: 3"), "{running}");
        assert!(
            running.contains("Model: p/m   Thinking: high   Messages: 7"),
            "{running}"
        );
        assert!(running.contains("Pending: 0 input, 0 replies"), "{running}");
    }

    #[test]
    fn reply_chunks_preserve_unicode_and_all_text() {
        let text = format!("{}{}\nlast", "a".repeat(3999), "👋".repeat(1001));
        let parts: Vec<_> = reply_parts(&text).collect();
        assert_eq!(parts.len(), 3);
        assert!(parts.iter().all(|part| part.len() <= REPLY_LIMIT));
        assert_eq!(parts.concat(), text);
    }

    #[test]
    fn a_new_cursor_is_committed_with_the_whole_batch() {
        let mut state = State::new(
            serde_json::from_value(serde_json::json!({
                "base": "https://ilinkai.weixin.qq.com", "token": "fake", "owner": "fake"
            }))
            .unwrap(),
        );
        commit_batch(
            &mut state,
            Some("next".into()),
            [
                ("context", "one".into()),
                ("context", "two".into()),
                ("oversize", "x".repeat(MAX_MESSAGE_BYTES + 1)),
            ]
            .into_iter(),
            |snapshot| {
                let reloaded: State = toml::from_str(&toml::to_string(snapshot)?)?;
                assert_eq!(reloaded.cursor, "next");
                assert_eq!(reloaded.outbox[0].context, "oversize");
                assert!(reloaded.outbox[0].text.contains("too long"));
                assert_eq!(
                    reloaded
                        .inbox
                        .iter()
                        .map(|entry| entry.text.as_str())
                        .collect::<Vec<_>>(),
                    ["one", "two"]
                );
                assert!(
                    reloaded
                        .inbox
                        .iter()
                        .all(|entry| matches!(entry.phase, Phase::Queued))
                );
                Ok(())
            },
        )
        .unwrap();
        assert!(
            commit_batch(
                &mut state,
                Some("next".into()),
                [("context", "replay".into())].into_iter(),
                |_| unreachable!()
            )
            .is_err()
        );
    }
}

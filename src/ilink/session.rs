use std::{
    cell::Cell,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use reqwest::{Client, RequestBuilder, Url};
use serde::Deserialize;
use serde_json::json;
use tokio::time::{MissedTickBehavior, interval, sleep};
use uuid::Uuid;

use super::client::{
    ApiStatus, Credentials, Message, Updates, base_info, decode, endpoint, post, typing_payload,
};

fn temporary(error: &reqwest::Error) -> bool {
    error.is_timeout()
        || error.is_connect()
        || error.is_body()
        || error
            .status()
            .is_some_and(|s| s.is_server_error() || s.as_u16() == 429)
}

#[derive(Deserialize)]
struct BotConfig {
    #[serde(flatten)]
    status: ApiStatus,
    typing_ticket: Option<String>,
}

const POLL_MARGIN_MS: u64 = 15_000;
// Refresh the typing ticket every 30 seconds; WeChat tickets are short-lived.
const TICKET_REFRESH_TICKS: u32 = 6;

pub(crate) struct Session {
    client: Client,
    credentials: Credentials,
    updates_url: Url,
    poll_ms: Cell<u64>,
    last_poll_log: Cell<Instant>,
}

impl Session {
    pub(crate) fn new(client: &Client, credentials: Credentials) -> Result<Self> {
        Ok(Self {
            client: client.clone(),
            updates_url: endpoint(&credentials.base, "ilink/bot/getupdates")?,
            credentials,
            poll_ms: Cell::new(35_000),
            last_poll_log: Cell::new(Instant::now()),
        })
    }

    pub(crate) async fn poll(&self, cursor: &str) -> Result<Updates> {
        loop {
            let timeout_ms = self.poll_ms.get() + POLL_MARGIN_MS;
            let started = Instant::now();
            let request = self
                .post(self.updates_url.clone())
                .timeout(Duration::from_millis(timeout_ms))
                .json(&json!({"get_updates_buf": cursor, "base_info": base_info()}));
            let updates: Updates = match decode(request).await {
                Ok(updates) => updates,
                Err(error) if temporary(&error) => {
                    log::warn!(
                        "WeChat poll failed (elapsed_ms={}, timeout_ms={timeout_ms}): {error}; retrying in 3s",
                        started.elapsed().as_millis(),
                    );
                    sleep(Duration::from_secs(3)).await;
                    continue;
                }
                Err(error) => return Err(error).context("WeChat long polling failed"),
            };
            updates.status.check()?;
            if !updates.messages.is_empty()
                || self.last_poll_log.get().elapsed() >= Duration::from_secs(60)
            {
                log::info!(
                    "WeChat poll OK (messages={}, elapsed_ms={}, timeout_ms={timeout_ms})",
                    updates.messages.len(),
                    started.elapsed().as_millis()
                );
                self.last_poll_log.set(Instant::now());
            }
            self.poll_ms.set(
                updates
                    .longpolling_timeout_ms
                    .filter(|ms| *ms > 0)
                    .unwrap_or(self.poll_ms.get())
                    .clamp(1000, 120_000),
            );
            return Ok(updates);
        }
    }

    pub(crate) fn owner_text<'message>(
        &self,
        message: &'message Message,
    ) -> Option<(&'message str, String)> {
        message.owner_text(&self.credentials.owner)
    }

    pub(crate) async fn with_typing<T>(&self, context: &str, task: impl Future<Output = T>) -> T {
        let mut ticket = None;
        let result = tokio::select! {
            result = task => result,
            () = self.refresh_typing(context, &mut ticket) => unreachable!("typing never completes"),
        };
        if let Some(ticket) = ticket {
            match tokio::time::timeout(Duration::from_secs(1), self.send_typing(&ticket, 2)).await {
                Ok(Ok(())) => (),
                Ok(Err(error)) => {
                    log::warn!("Could not clear the WeChat typing indicator: {error:#}")
                }
                Err(_) => log::warn!("Timed out clearing the WeChat typing indicator"),
            }
        }
        result
    }

    async fn refresh_typing(&self, context: &str, ticket: &mut Option<String>) {
        let mut timer = interval(Duration::from_secs(5));
        timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut sent = 0u32;
        loop {
            timer.tick().await;
            // Tickets expire, and a failed send must not silence typing for the rest of the run.
            if ticket.is_none() || sent.is_multiple_of(TICKET_REFRESH_TICKS) {
                *ticket = match self.fetch_typing_ticket(context).await {
                    Ok(ticket) => ticket,
                    Err(error) => {
                        log::warn!("Could not get a WeChat typing ticket: {error:#}");
                        None
                    }
                };
            }
            let Some(current) = ticket.clone() else {
                continue;
            };
            match self.send_typing(&current, 1).await {
                Ok(()) => sent += 1,
                Err(error) => {
                    log::warn!("Could not show the WeChat typing indicator: {error:#}");
                    *ticket = None;
                }
            }
        }
    }

    pub(crate) async fn send_reply(&self, id: Uuid, context: &str, answer: &str) -> Result<()> {
        let url = endpoint(&self.credentials.base, "ilink/bot/sendmessage")?;
        let payload = json!({
            "base_info": base_info(),
            "msg": {
                "from_user_id": "",
                "to_user_id": self.credentials.owner,
                "client_id": id.to_string(),
                "message_type": 2,
                "message_state": 2,
                "context_token": context,
                "item_list": [{"type": 1, "text_item": {"text": answer}}],
            },
        });
        loop {
            match decode::<ApiStatus>(self.post(url.clone()).json(&payload)).await {
                Ok(status) => return status.check(),
                Err(error) if temporary(&error) => {
                    log::warn!("WeChat reply {id} failed temporarily; retrying in 3s: {error}");
                    sleep(Duration::from_secs(3)).await;
                }
                Err(error) => return Err(error).context("Could not send the WeChat reply"),
            }
        }
    }

    async fn fetch_typing_ticket(&self, context: &str) -> Result<Option<String>> {
        let config: BotConfig = decode(
            self.post(endpoint(&self.credentials.base, "ilink/bot/getconfig")?)
                .timeout(Duration::from_secs(10))
                .json(&json!({
                    "ilink_user_id": self.credentials.owner,
                    "context_token": context,
                    "base_info": base_info(),
                })),
        )
        .await
        .context("Could not get the WeChat typing indicator settings")?;
        config.status.check()?;
        Ok(config
            .typing_ticket
            .filter(|ticket| !ticket.trim().is_empty()))
    }

    async fn send_typing(&self, ticket: &str, state: u8) -> Result<()> {
        let status: ApiStatus = decode(
            self.post(endpoint(&self.credentials.base, "ilink/bot/sendtyping")?)
                .timeout(Duration::from_secs(10))
                .json(&typing_payload(&self.credentials.owner, ticket, state)),
        )
        .await
        .context("Could not update the WeChat typing indicator")?;
        status.check()
    }

    fn post(&self, url: Url) -> RequestBuilder {
        post(&self.client, url).bearer_auth(&self.credentials.token)
    }
}

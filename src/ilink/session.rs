use std::{cell::Cell, time::Duration};

use anyhow::{Context, Result};
use reqwest::{Client, RequestBuilder, Url};
use serde::Deserialize;
use serde_json::json;
use tokio::time::{MissedTickBehavior, interval, sleep};
use uuid::Uuid;

use super::client::{
    ApiStatus, Credentials, Message, Updates, base_info, decode, endpoint, post, typing_payload,
};

#[derive(Deserialize)]
struct BotConfig {
    #[serde(flatten)]
    status: ApiStatus,
    typing_ticket: Option<String>,
}

pub(crate) struct Session {
    client: Client,
    credentials: Credentials,
    updates_url: Url,
    poll_ms: Cell<u64>,
}

impl Session {
    pub(crate) fn new(client: &Client, credentials: Credentials) -> Result<Self> {
        Ok(Self {
            client: client.clone(),
            updates_url: endpoint(&credentials.base, "ilink/bot/getupdates")?,
            credentials,
            poll_ms: Cell::new(35_000),
        })
    }

    pub(crate) async fn poll(&self, cursor: &str) -> Result<Updates> {
        loop {
            let request = self
                .post(self.updates_url.clone())
                .timeout(Duration::from_millis(self.poll_ms.get()))
                .json(&json!({"get_updates_buf": cursor, "base_info": base_info()}));
            let updates: Updates = match decode(request).await {
                Ok(updates) => updates,
                Err(error) if error.is_timeout() => continue,
                Err(error)
                    if error.is_connect()
                        || error.is_body()
                        || error
                            .status()
                            .is_some_and(|s| s.is_server_error() || s.as_u16() == 429) =>
                {
                    log::warn!(
                        "WeChat long polling failed temporarily. Retrying in 3 seconds: {error}"
                    );
                    sleep(Duration::from_secs(3)).await;
                    continue;
                }
                Err(error) => return Err(error).context("WeChat long polling failed"),
            };
            updates.status.check()?;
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
        let ticket = self
            .fetch_typing_ticket(context)
            .await
            .unwrap_or_else(|error| {
                log::warn!("{error:#}");
                None
            });
        let Some(ticket) = ticket.as_deref() else {
            log::warn!("WeChat returned no typing ticket; sending without the typing indicator");
            return task.await;
        };
        tokio::pin!(task);
        if let Err(error) = self.send_typing(ticket, 1).await {
            log::warn!("Could not show the WeChat typing indicator: {error:#}");
            return task.await;
        }
        let mut interval = interval(Duration::from_secs(5));
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        interval.tick().await;
        let result = loop {
            tokio::select! {
                result = &mut task => break result,
                _ = interval.tick() => {
                    if let Err(error) = self.send_typing(ticket, 1).await {
                        log::warn!("Could not refresh the WeChat typing indicator: {error:#}");
                    }
                }
            }
        };
        if let Err(error) = self.send_typing(ticket, 2).await {
            log::warn!("Could not clear the WeChat typing indicator: {error:#}");
        }
        result
    }

    pub(crate) async fn send_reply(&self, context: &str, answer: &str) -> Result<()> {
        let url = endpoint(&self.credentials.base, "ilink/bot/sendmessage")?;
        let payload = json!({
            "base_info": base_info(),
            "msg": {
                "from_user_id": "",
                "to_user_id": self.credentials.owner,
                "client_id": Uuid::new_v4().to_string(),
                "message_type": 2,
                "message_state": 2,
                "context_token": context,
                "item_list": [{"type": 1, "text_item": {"text": answer}}],
            },
        });
        let status: ApiStatus = decode(self.post(url).json(&payload))
            .await
            .context("Could not send the WeChat reply")?;
        status.check()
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

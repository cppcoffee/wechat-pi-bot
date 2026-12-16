use std::{cell::Cell, future::Future, time::Duration};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{Client, RequestBuilder, Url, redirect::Policy};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::time::{MissedTickBehavior, interval, sleep};
use uuid::Uuid;

pub(super) const BASE: &str = "https://ilinkai.weixin.qq.com";
const ALLOWED_HOSTS: [&str; 1] = ["ilinkai.weixin.qq.com"];
const CHANNEL_VERSION: &str = "2.4.10";
const CLIENT_VERSION: &str = "132106"; // iLink packs major, minor and patch into three bytes.
const BASE_INFO: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Credentials {
    pub(super) base: String,
    pub(super) token: String,
    pub(super) owner: String,
}

impl Credentials {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            nonempty(Some(&self.owner)).is_some() && nonempty(Some(&self.token)).is_some(),
            "WeChat credentials are incomplete. Run wechat-pi-bot login again"
        );
        Ok(())
    }
}

pub(crate) fn client() -> Result<Client> {
    Ok(Client::builder()
        .https_only(true)
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        .default_headers(
            [
                (
                    reqwest::header::HeaderName::from_static("ilink-app-id"),
                    "bot".parse()?,
                ),
                (
                    reqwest::header::HeaderName::from_static("ilink-app-clientversion"),
                    CLIENT_VERSION.parse()?,
                ),
            ]
            .into_iter()
            .collect(),
        )
        .build()?)
}

#[derive(Deserialize)]
struct ApiStatus {
    ret: Option<i32>,
    errcode: Option<i32>,
}

impl ApiStatus {
    fn check(&self) -> Result<()> {
        let (ret, code) = (self.ret.unwrap_or(0), self.errcode.unwrap_or(0));
        ensure!(
            ret != -14 && code != -14,
            "WeChat authorization is no longer valid. Run wechat-pi-bot login to scan a new QR code"
        );
        ensure!(
            ret == 0 && code == 0,
            "iLink rejected the request (ret={ret}, errcode={code})"
        );
        Ok(())
    }
}

#[derive(Deserialize)]
pub(crate) struct Updates {
    #[serde(flatten)]
    status: ApiStatus,
    #[serde(rename = "get_updates_buf")]
    pub(crate) cursor: Option<String>,
    longpolling_timeout_ms: Option<u64>,
    #[serde(default, rename = "msgs")]
    pub(crate) messages: Vec<Message>,
}

#[derive(Deserialize)]
pub(crate) struct Message {
    from_user_id: Option<String>,
    group_id: Option<String>,
    message_type: Option<u8>,
    context_token: Option<String>,
    #[serde(default)]
    item_list: Vec<Item>,
}

#[derive(Deserialize)]
struct Item {
    #[serde(rename = "type")]
    kind: Option<u8>,
    text_item: Option<TextItem>,
}

#[derive(Deserialize)]
struct TextItem {
    text: Option<String>,
}

impl Message {
    fn owner_text(&self, owner: &str) -> Option<(&str, String)> {
        if self.from_user_id.as_deref() != Some(owner)
            || self.message_type != Some(1)
            || self.group_id.as_deref().is_some_and(|id| !id.is_empty())
        {
            return None;
        }
        let context = nonempty(self.context_token.as_deref())?;
        let text = self
            .item_list
            .iter()
            .filter(|item| item.kind == Some(1))
            .filter_map(|item| nonempty(item.text_item.as_ref()?.text.as_deref()))
            .collect::<Vec<_>>()
            .join("\n");
        (!text.is_empty()).then_some((context, text))
    }
}

#[derive(Deserialize)]
struct BotConfig {
    #[serde(flatten)]
    status: ApiStatus,
    typing_ticket: Option<String>,
}

pub(crate) struct Session<'a> {
    client: &'a Client,
    credentials: Credentials,
    updates_url: Url,
    poll_ms: Cell<u64>,
}

impl<'a> Session<'a> {
    pub(crate) fn new(client: &'a Client, credentials: Credentials) -> Result<Self> {
        Ok(Self {
            client,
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

    async fn send_typing(&self, ticket: &str, status: u8) -> Result<()> {
        self.post(endpoint(&self.credentials.base, "ilink/bot/sendtyping")?)
            .timeout(Duration::from_secs(10))
            .json(&typing_payload(&self.credentials.owner, ticket, status))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(reqwest::Error::without_url)?;
        Ok(())
    }

    fn post(&self, url: Url) -> RequestBuilder {
        post(self.client, url).bearer_auth(&self.credentials.token)
    }
}

pub(super) fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

pub(super) fn endpoint(base: &str, path: &str) -> Result<Url> {
    let base = Url::parse(base).context("iLink returned an invalid server address")?;
    let host = base.host_str().unwrap_or_default();
    ensure!(
        base.scheme() == "https"
            && ALLOWED_HOSTS.contains(&host)
            && base.port().is_none()
            && base.username().is_empty()
            && base.password().is_none()
            && base.path() == "/"
            && base.query().is_none()
            && base.fragment().is_none(),
        "Refusing to connect to a server that is not a WeChat iLink HTTPS endpoint"
    );
    Ok(base.join(path)?)
}

pub(super) fn post(client: &Client, url: Url) -> RequestBuilder {
    client
        .post(url)
        .header("AuthorizationType", "ilink_bot_token")
        .header(
            "X-WECHAT-UIN",
            STANDARD.encode(rand::random::<u32>().to_string()),
        )
}

pub(super) async fn decode<T: DeserializeOwned>(
    request: RequestBuilder,
) -> Result<T, reqwest::Error> {
    // Strip URL query parameters, which can contain QR credentials or verification codes.
    let result = async { request.send().await?.error_for_status()?.json().await }.await;
    result.map_err(reqwest::Error::without_url)
}

fn base_info() -> Value {
    json!({"channel_version": CHANNEL_VERSION, "bot_agent": BASE_INFO})
}

fn typing_payload(owner: &str, ticket: &str, status: u8) -> Value {
    json!({
        "ilink_user_id": owner,
        "typing_ticket": ticket,
        "status": status,
        "base_info": base_info(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_bound_users_private_text_reaches_pi() {
        let mut data = json!({"from_user_id": "owner", "message_type": 1,
        "context_token": "current", "item_list": [
            {"type": 2, "text_item": {"text": "ignore"}},
            {"type": 1, "text_item": {"text": "Hello"}}
        ]});
        let parse = |data: &Value| serde_json::from_value::<Message>(data.clone()).unwrap();
        assert_eq!(
            parse(&data).owner_text("owner"),
            Some(("current", "Hello".into()))
        );
        assert!(parse(&data).owner_text("other").is_none());
        data["group_id"] = json!("group");
        assert!(parse(&data).owner_text("owner").is_none());
        data["group_id"] = Value::Null;
        data["context_token"] = Value::Null;
        assert!(parse(&data).owner_text("owner").is_none());
    }

    #[test]
    fn credentials_never_go_to_an_untrusted_api_host() {
        for base in [
            "http://ilinkai.weixin.qq.com",
            "https://ilinkai.weixin.qq.com.example.org",
            "https://ilinkai.weixin.qq.com@evil.test",
            "https://evil.test/?a=weixin.qq.com",
            "https://evil.weixin.qq.com",
        ] {
            assert!(endpoint(base, "ilink/bot/getupdates").is_err(), "{base}");
        }
        assert!(endpoint(BASE, "ilink/bot/getupdates").is_ok());
    }

    #[test]
    fn typing_requests_identify_contact_ticket_and_state() {
        let payload = typing_payload("owner", "ticket-value", 1);
        assert_eq!(payload["ilink_user_id"], "owner");
        assert_eq!(payload["typing_ticket"], "ticket-value");
        assert_eq!(payload["status"], 1);
        assert_eq!(typing_payload("owner", "ticket-value", 2)["status"], 2);
    }
}

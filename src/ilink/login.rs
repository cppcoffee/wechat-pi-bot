use std::{
    io::{self, Write},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use qrcode::{QrCode, render::unicode};
use reqwest::Client;
use serde::Deserialize;
use serde_json::json;
use tokio::time::sleep;

use super::client::{BASE, Credentials, decode, endpoint, nonempty, post};

#[derive(Deserialize)]
struct Qr {
    qrcode: String,
    qrcode_img_content: String,
}

#[derive(Deserialize)]
struct QrStatus {
    status: String,
    bot_token: Option<String>,
    ilink_user_id: Option<String>,
    baseurl: Option<String>,
    redirect_host: Option<String>,
}

pub(crate) async fn login(client: &Client) -> Result<Credentials> {
    let qr: Qr = decode(
        post(client, endpoint(BASE, "ilink/bot/get_bot_qrcode")?)
            .query(&[("bot_type", "3")])
            .json(&json!({"local_token_list": []})),
    )
    .await
    .context("Could not get the WeChat login QR code")?;
    let qr_code = QrCode::new(qr.qrcode_img_content.as_bytes())
        .context("Could not render the login QR code")?;

    println!(
        "Scan this QR code with WeChat and confirm authorization:\n{}",
        qr_code.render::<unicode::Dense1x2>().build()
    );

    let mut base = BASE.to_owned();
    let mut verify = String::new();
    let deadline = Instant::now() + Duration::from_secs(300);

    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        let mut request = client
            .get(endpoint(&base, "ilink/bot/get_qrcode_status")?)
            .query(&[("qrcode", qr.qrcode.as_str())])
            .timeout(remaining.min(Duration::from_secs(35)));
        if !verify.is_empty() {
            request = request.query(&[("verify_code", verify.trim())]);
        }

        let status: QrStatus = match decode(request).await {
            Ok(status) => status,
            Err(error)
                if error.is_timeout() || error.status().is_some_and(|s| s.is_server_error()) =>
            {
                sleep(Duration::from_secs(1)).await;
                continue;
            }
            Err(error) => return Err(error).context("Could not check the WeChat login status"),
        };

        match status.status.as_str() {
            "wait" => (),
            "scaned" => verify.clear(),
            "scaned_but_redirect" => {
                let host = nonempty(status.redirect_host.as_deref())
                    .context("The WeChat login redirect did not include a server address")?;
                base = format!("https://{host}");
            }
            "need_verifycode" => {
                print!("Enter the pairing code shown in WeChat: ");
                io::stdout().flush()?;
                verify.clear();
                io::stdin().read_line(&mut verify)?;
                let code = verify.trim();
                ensure!(
                    !code.is_empty() && code.bytes().all(|b| b.is_ascii_digit()),
                    "The pairing code must contain only digits. Please scan again"
                );
            }
            "confirmed" => {
                let base = nonempty(status.baseurl.as_deref())
                    .unwrap_or(&base)
                    .to_owned();
                endpoint(&base, "ilink/bot/getupdates")?;
                return Ok(Credentials {
                    base,
                    token: nonempty(status.bot_token.as_deref())
                        .context("WeChat did not return a bot_token")?
                        .to_owned(),
                    owner: nonempty(status.ilink_user_id.as_deref())
                        .context("WeChat did not identify the user who scanned the QR code. Cannot safely link the account")?
                        .to_owned(),
                });
            }
            "expired" | "verify_code_blocked" => {
                bail!("The QR code is no longer valid. Run wechat-pi-bot login again")
            }
            "binded_redirect" => bail!(
                "The bot is already linked. Unlink it in the WeChat mobile app before authorizing again"
            ),
            _ => bail!("WeChat returned an unsupported QR login status"),
        }
        sleep(Duration::from_secs(1)).await;
    }
    bail!("WeChat QR login timed out. Run wechat-pi-bot login again")
}

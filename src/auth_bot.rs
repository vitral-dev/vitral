//! Bot protection for sign-up and password recovery: Cloudflare Turnstile, or any HTTP verifier
//! that speaks the same `siteverify` protocol. Off unless `auth.config.json` has
//! `native.botProtection`.
//!
//! The browser solves the challenge and sends its token as `botToken`. The engine posts it with
//! the secret to the verifier and only goes on when the answer is `success: true`. When it is on
//! it fails closed: no secret, no answer in time, or an unreadable answer rejects the request.
//! Neither the secret, the token, nor the client IP is written to the log.

use std::net::IpAddr;
use std::time::Duration;

use axum::http::{StatusCode, header};
use serde::Deserialize;
use serde_json::Value;

/// The verifier's secret. An environment variable of the process and never a key of
/// `auth.config.json`. The name is fixed: the config, which is deployed with the scenes, chooses
/// the URL, so it must not also choose which variable of the process is sent there.
pub const SECRET_VAR: &str = "VITRAL_BOT_PROTECTION_SECRET";
pub const TURNSTILE_URL: &str = "https://challenges.cloudflare.com/turnstile/v0/siteverify";
/// The whole exchange, connection included. Below the 6 s after which the browser client gives up.
pub const VERIFY_TIMEOUT: Duration = Duration::from_secs(3);
/// Turnstile tokens are at most 2048 characters. The rest is room for other verifiers, under the
/// 16 KiB of the whole request body.
const MAX_TOKEN_BYTES: usize = 8192;
const MAX_ANSWER_BYTES: usize = 64 * 1024;
const USER_AGENT: &str = "vitral-auth";

const MSG_REQUIRED: &str = "bot check required";
const MSG_FAILED: &str = "bot check failed";
const MSG_UNAVAILABLE: &str = "bot check unavailable";

/// `native.botProtection` in `auth.config.json`. `{}` is Turnstile.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct BotFile {
    #[serde(default)]
    verify_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotProtection {
    verify_url: String,
}

impl BotProtection {
    /// `url_ok` is the rule for every URL of the config: `https`, or `http` to this machine.
    pub(crate) fn from_file(file: BotFile, url_ok: fn(&str) -> bool) -> Result<Self, String> {
        let verify_url = file.verify_url.unwrap_or_else(|| TURNSTILE_URL.to_string());
        if !url_ok(&verify_url) {
            return Err("native.botProtection.verifyUrl must be https:// (http:// only for localhost)".into());
        }
        let bare = reqwest::Url::parse(&verify_url).is_ok_and(|url| url.username().is_empty() && url.password().is_none());
        if !bare {
            return Err("native.botProtection.verifyUrl cannot carry credentials".into());
        }
        Ok(Self { verify_url })
    }

    /// One line at startup when it is on and cannot work.
    pub(crate) fn warn_if_unusable(&self, secret: Option<&str>) {
        if secret.is_none() {
            eprintln!(
                "vitral: auth bot check: native.botProtection is on but {SECRET_VAR} is missing: sign-up and recovery are rejected"
            );
        }
    }

    /// `secret` is the engine's `AuthAdminConfig::bot_secret`. `token` is the request's `botToken`.
    /// `remote_ip` is the client's address only when a trusted
    /// proxy named it.
    pub(crate) async fn check(
        &self,
        secret: Option<&str>,
        token: Option<&Value>,
        remote_ip: Option<IpAddr>,
    ) -> Result<(), BotFail> {
        let token = match token {
            None | Some(Value::Null) => return Err(BotFail::Required),
            Some(Value::String(token)) if token.is_empty() => return Err(BotFail::Required),
            Some(Value::String(token)) => token,
            Some(_) => return Err(BotFail::Rejected),
        };
        if token.len() > MAX_TOKEN_BYTES || token.chars().any(char::is_control) {
            return Err(BotFail::Rejected);
        }
        let Some(secret) = secret else {
            eprintln!("vitral: auth bot check: {SECRET_VAR} is missing");
            return Err(BotFail::Unavailable);
        };
        let answer = self.ask(secret, token, remote_ip).await?;
        judge(&answer)
    }

    async fn ask(&self, secret: &str, token: &str, remote_ip: Option<IpAddr>) -> Result<Value, BotFail> {
        let body = form_body(secret, token, remote_ip);
        let client = reqwest::Client::builder()
            .timeout(VERIFY_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| unavailable("could not create the client"))?;
        let mut response = client
            .post(&self.verify_url)
            .header(header::USER_AGENT, USER_AGENT)
            .header(header::ACCEPT, "application/json")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .map_err(|err| unavailable(if err.is_timeout() { "the verifier timed out" } else { "no answer from the verifier" }))?;
        if !response.status().is_success() {
            eprintln!("vitral: auth bot check: the verifier answered {}", response.status().as_u16());
            return Err(BotFail::Unavailable);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| unavailable("the verifier's answer was cut off"))? {
            if bytes.len() + chunk.len() > MAX_ANSWER_BYTES {
                return Err(unavailable("the verifier's answer is too large"));
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).map_err(|_| unavailable("the verifier's answer is not JSON"))
    }
}

fn form_body(secret: &str, token: &str, remote_ip: Option<IpAddr>) -> String {
    let mut form = form_urlencoded::Serializer::new(String::new());
    form.append_pair("secret", secret).append_pair("response", token);
    if let Some(ip) = remote_ip {
        form.append_pair("remoteip", &ip.to_string());
    }
    form.finish()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BotFail {
    /// The request has no `botToken`.
    Required,
    /// The verifier says the token is not good: wrong, expired, or already used.
    Rejected,
    /// The check could not be made. The caller did nothing wrong and can retry.
    Unavailable,
}

impl BotFail {
    pub(crate) const fn status(self) -> StatusCode {
        match self {
            Self::Required => StatusCode::BAD_REQUEST,
            Self::Rejected => StatusCode::FORBIDDEN,
            Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    pub(crate) const fn message(self) -> &'static str {
        match self {
            Self::Required => MSG_REQUIRED,
            Self::Rejected => MSG_FAILED,
            Self::Unavailable => MSG_UNAVAILABLE,
        }
    }
}

/// Only these fixed texts reach the log: a client error may quote the URL.
fn unavailable(what: &'static str) -> BotFail {
    eprintln!("vitral: auth bot check: {what}");
    BotFail::Unavailable
}

/// `success` decides. With `false`, a code that blames the secret or the verifier is an outage of
/// the check, not a bad token.
fn judge(answer: &Value) -> Result<(), BotFail> {
    match answer.get("success").and_then(Value::as_bool) {
        Some(true) => Ok(()),
        Some(false) => {
            let has = |codes: &[&str]| {
                answer
                    .get("error-codes")
                    .and_then(Value::as_array)
                    .is_some_and(|list| list.iter().filter_map(Value::as_str).any(|code| codes.contains(&code)))
            };
            if has(&["missing-input-secret", "invalid-input-secret"]) {
                return Err(unavailable("the verifier does not accept the secret"));
            }
            if has(&["internal-error", "bad-request"]) {
                return Err(unavailable("the verifier could not check the token"));
            }
            Err(BotFail::Rejected)
        }
        None => Err(unavailable("the verifier's answer has no success field")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn judge_fails_closed() {
        assert_eq!(judge(&json!({"success": true})), Ok(()));
        for rejected in [
            json!({"success": false}),
            json!({"success": false, "error-codes": ["invalid-input-response"]}),
            json!({"success": false, "error-codes": ["timeout-or-duplicate"]}),
        ] {
            assert_eq!(judge(&rejected), Err(BotFail::Rejected), "{rejected}");
        }
        for broken in [
            json!({}),
            json!([]),
            json!({"success": "true"}),
            json!({"success": 1}),
            json!({"success": false, "error-codes": ["invalid-input-secret"]}),
            json!({"success": false, "error-codes": ["internal-error"]}),
        ] {
            assert_eq!(judge(&broken), Err(BotFail::Unavailable), "{broken}");
        }
    }

    #[tokio::test]
    async fn a_token_that_cannot_be_good_is_not_sent() {
        // Nothing listens on port 1: reaching the network would be `Unavailable`.
        let bot = BotProtection { verify_url: "http://127.0.0.1:1/".into() };
        for missing in [None, Some(json!(null)), Some(json!(""))] {
            assert_eq!(bot.check(Some("secret"), missing.as_ref(), None).await, Err(BotFail::Required));
        }
        for bad in [json!(7), json!({"a": 1}), json!("a\nb"), json!("x".repeat(MAX_TOKEN_BYTES + 1))] {
            assert_eq!(bot.check(Some("secret"), Some(&bad), None).await, Err(BotFail::Rejected));
        }
        // Without the secret a good-looking token is not sent either.
        assert_eq!(bot.check(None, Some(&json!("token")), None).await, Err(BotFail::Unavailable));
    }
}

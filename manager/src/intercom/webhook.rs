use super::{config::Config, str_field};
use serde_json::{json, Value};
use std::time::Duration;

pub(super) async fn webhook(
    c: &Config,
    target: &str,
    origin: &str,
    body: &str,
    mid: &str,
) -> Result<String, String> {
    let ep = super::endpoints::local(c, target).ok_or("unknown endpoint")?;
    post_webhook(
        c, &ep.url, &ep.secret, &ep.auth, &ep.name, origin, body, mid,
    )
    .await
}
#[allow(clippy::too_many_arguments)] // Keep the explicit webhook protocol fields.
pub(super) async fn post_webhook(
    c: &Config,
    url: &str,
    secret: &str,
    auth: &str,
    name: &str,
    origin: &str,
    body: &str,
    mid: &str,
) -> Result<String, String> {
    let endpoint = super::config::Endpoint {
        name: name.into(),
        url: url.into(),
        secret: secret.into(),
        auth: auth.into(),
        relay_plaintext: false,
    };
    let message = WebhookMessage {
        id: mid,
        from: origin,
        reply_to: origin,
        body,
    };
    post_webhook_message(c, &endpoint, &message, &crate::clock::Clock::from_env()).await
}
pub(super) struct WebhookMessage<'a> {
    pub(super) id: &'a str,
    pub(super) from: &'a str,
    pub(super) reply_to: &'a str,
    pub(super) body: &'a str,
}
pub(super) fn webhook_timestamp(ms: u64) -> String {
    let seconds = ms / 1000;
    let z = (seconds / 86400) as i64 + 719468;
    let era = z / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        seconds / 3600 % 24,
        seconds / 60 % 60,
        seconds % 60
    )
}
fn webhook_client(one_shot: bool) -> Result<reqwest::Client, String> {
    let roots = super::tls::native_roots();
    let provider = std::sync::Arc::new(super::mesh::pqc_kx::pqc_ring_provider());
    let tls = rustls::ClientConfig::builder_with_provider(provider)
    .with_safe_default_protocol_versions()
    .map_err(|error| error.to_string())?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let builder = super::config::http_client();
    let builder = if one_shot {
        // No library-level retries either: classification is for one POST.
        builder.retry(reqwest::retry::never())
    } else {
        builder
    };
    builder.use_preconfigured_tls(tls)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|error| error.to_string())
}
pub(super) async fn post_webhook_message(
    _c: &Config,
    endpoint: &super::config::Endpoint,
    message: &WebhookMessage<'_>,
    clock: &crate::clock::Clock,
) -> Result<String, String> {
    post(endpoint, message, clock, 3).await.map_err(|err| match err.may_have_arrived {
        true => format!("injection outcome unknown: {}", err.detail),
        false => err.detail,
    })
}

struct PostError {
    pre_transmission: bool,
    /// Some attempt may have had its effect: it was sent and the endpoint did
    /// not refuse it.
    may_have_arrived: bool,
    detail: String,
}

impl From<String> for PostError {
    fn from(detail: String) -> Self {
        Self { pre_transmission: true, may_have_arrived: false, detail }
    }
}

pub(super) enum ClaimedOutcome {
    Delivered,
    Dropped,
    Unknown,
}

/// The relay inbox owns redelivery. A claimed item gets one HTTP attempt;
/// retrying an ambiguous transport failure could repeat the external effect.
pub(super) async fn post_claimed_webhook(
    endpoint: &super::config::Endpoint,
    message: &WebhookMessage<'_>,
    clock: &crate::clock::Clock,
) -> ClaimedOutcome {
    match post(endpoint, message, clock, 1).await {
        Ok(_) => ClaimedOutcome::Delivered,
        Err(err) if err.pre_transmission => ClaimedOutcome::Dropped,
        Err(_) => ClaimedOutcome::Unknown,
    }
}

async fn post(
    endpoint: &super::config::Endpoint,
    message: &WebhookMessage<'_>,
    clock: &crate::clock::Clock,
    attempts: usize,
) -> Result<String, PostError> {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    super::config::webhook_url_allowed(&endpoint.url, &endpoint.secret)
        .map_err(|error| format!("endpoint {}: {error}", endpoint.name))?;
    let mid = if message.id.is_empty() {
        uuid::Uuid::new_v4().to_string()
    } else {
        message.id.into()
    };
    let from = if message.from.is_empty() {
        "pi-famulus"
    } else {
        message.from
    };
    let mut payload = json!({"event":"message.created","event_type":"message.created","message":{"id":mid,"from":from,"to":endpoint.name,"body":message.body,"created_at":webhook_timestamp(crate::proto::now_ms())}});
    if !message.reply_to.is_empty() {
        payload["message"]["from_session"] = json!(message.reply_to);
    }
    let raw = payload.to_string();
    let client = webhook_client(attempts == 1)?;
    let mut request = client
        .post(&endpoint.url)
        .timeout(Duration::from_secs(10))
        .header("Content-Type", "application/json")
        .header("X-GitHub-Event", "message.created")
        .header("X-Request-ID", &mid);
    if !endpoint.secret.is_empty() {
        if endpoint.auth == "bearer" {
            request = request.bearer_auth(&endpoint.secret);
        } else {
            let mut mac = Hmac::<Sha256>::new_from_slice(endpoint.secret.as_bytes())
                .map_err(|e| e.to_string())?;
            mac.update(raw.as_bytes());
            let signature: String = mac
                .finalize()
                .into_bytes()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            request = request
                .header("X-Intercom-Signature", format!("sha256={signature}"))
                .header("X-Hub-Signature-256", format!("sha256={signature}"));
        }
    }
    let request = request
        .body(raw)
        .build()
        .map_err(|e| format!("endpoint {}: {e}", endpoint.name))?;
    let mut error = PostError::from(String::new());
    let mut may_have_arrived = false;
    for attempt in 0..attempts {
        if attempt > 0 {
            clock
                .sleep(
                    "intercom_webhook_retry",
                    Duration::from_secs(if attempt == 1 { 1 } else { 3 }),
                )
                .await;
        }
        let request = request
            .try_clone()
            .ok_or_else(|| "webhook request body cannot be replayed".to_owned())?;
        match client.execute(request).await {
            Err(failure) => {
                // reqwest's Display omits the cause (TLS, refused, timeout).
                let mut detail = failure.to_string();
                let mut source = std::error::Error::source(&failure);
                while let Some(cause) = source {
                    detail.push_str(&format!(": {cause}"));
                    source = cause.source();
                }
                let pre_transmission = failure.is_connect() && !failure.is_timeout();
                may_have_arrived |= !pre_transmission;
                error = PostError {
                    pre_transmission,
                    may_have_arrived,
                    detail: format!("endpoint {}: {detail}", endpoint.name),
                };
            }
            Ok(mut response) => {
                let status = response.status();
                if !status.is_success() {
                    may_have_arrived |= status.is_server_error();
                    error = PostError {
                        pre_transmission: false,
                        may_have_arrived,
                        detail: format!("endpoint {}: HTTP {}", endpoint.name, status.as_u16()),
                    };
                    if !status.is_server_error() && status != reqwest::StatusCode::TOO_MANY_REQUESTS
                    {
                        return Err(error);
                    }
                    continue;
                }
                let mut bytes = Vec::new();
                while bytes.len() < 8 << 10 {
                    match response.chunk().await {
                        Ok(Some(chunk)) => bytes
                            .extend_from_slice(&chunk[..chunk.len().min((8 << 10) - bytes.len())]),
                        Err(_) if attempts == 1 => return Err(PostError {
                            pre_transmission: false,
                            may_have_arrived: true,
                            detail: format!("endpoint {}: incomplete response", endpoint.name),
                        }),
                        _ => break,
                    }
                }
                if serde_json::from_slice::<Value>(&bytes)
                    .ok()
                    .is_some_and(|value| str_field(&value, "status") == "ignored")
                {
                    return Err(PostError {
                        pre_transmission: false,
                        may_have_arrived,
                        detail: format!("endpoint {}: ignored", endpoint.name),
                    });
                }
                return Ok("delivered".into());
            }
        }
    }
    Err(error)
}

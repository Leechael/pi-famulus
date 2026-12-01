#[cfg(test)]
mod tests;
#[cfg(test)]
use super::config::Identity;
#[cfg(test)]
use super::webhook::{post_webhook, post_webhook_message, webhook_timestamp, WebhookMessage};
use super::{
    config::Config,
    str_field, Runtime, Shared,
};
use serde_json::{json, Value};
use std::time::Duration;

#[allow(unused_imports)]
pub(super) use super::delivery::{delivery_lanes, deliver_target, send_receipt, Lanes, LaneCaps, REMOTE_REFUSED};
#[allow(unused_imports)]
pub(super) use super::link_rpc::{
    call, call_machine, call_on, call_on_link, enqueue_control_on, is_control, missing_link, park_controls,
    send_on, snapshot_rows, snapshot_rows_with_webhooks, spawn_remote_op, status_from_call_error,
    take_parked_controls, REMOTE_OP_TASKS,
};

pub(crate) const BACKOFF_MIN: Duration = Duration::from_secs(1);
pub(crate) const BACKOFF_MAX: Duration = Duration::from_secs(30);

pub(super) fn describe_conflicts(conflicts: &[Value]) -> String {
    conflicts
        .iter()
        .map(|v| match str_field(v, "owner") {
            "" => format!("{} (not listed)", str_field(v, "id")),
            owner => format!("{} (owned by {owner})", str_field(v, "id")),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn next_backoff(cur: Duration) -> (Duration, Duration) {
    let cur = cur.clamp(BACKOFF_MIN, BACKOFF_MAX);
    let bytes = *uuid::Uuid::new_v4().as_bytes();
    let random = u64::from_le_bytes(bytes[..8].try_into().unwrap()) as f64 / u64::MAX as f64;
    (
        Duration::from_secs_f64(cur.as_secs_f64() * (0.75 + random * 0.5)),
        (cur * 2).min(BACKOFF_MAX),
    )
}

#[cfg(test)]
mod webhook_tests {
    use super::*;
    use super::super::tls;
    use serde_json::Value;
    use tokio::sync::{mpsc, oneshot};

    #[tokio::test]
    async fn webhook_tls_uses_native_roots_and_standard_verification_not_relay_insecure() {
        if let Ok(url) = std::env::var("PI_FAMULUS_WEBHOOK_TLS_URL") {
            let config = Config {
                tls_insecure: true,
                ..Config::default()
            };
            let result = post_webhook(
                &config, &url, "secret", "hmac", "hermes", "sender", "body", "tls-id",
            )
            .await;
            if std::env::var("PI_FAMULUS_WEBHOOK_TLS_CASE").unwrap() == "trusted" {
                assert_eq!(
                    result.unwrap_or_else(|error| panic!(
                        "{error}; trust store held {} roots from SSL_CERT_FILE={:?}",
                        super::super::tls::native_roots().len(),
                        std::env::var_os("SSL_CERT_FILE")
                    )),
                    "delivered"
                );
            } else {
                assert!(
                    result.is_err(),
                    "messaging.tlsInsecure disabled webhook certificate validation"
                );
            }
            return;
        }
        let directory = StateDir::new();
        std::fs::create_dir(&directory.0).unwrap();
        // An explicit config: OpenSSL 1.1's default v3_ca section would
        // duplicate basicConstraints alongside -addext, which webpki rejects.
        std::fs::write(directory.0.join("root.cnf"), "[req]\ndistinguished_name=dn\nx509_extensions=root\nprompt=no\n[dn]\nCN=Webhook fixture root\n[root]\nbasicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\nsubjectKeyIdentifier=hash\n").unwrap();
        std::fs::write(directory.0.join("leaf.cnf"), "basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:localhost,IP:127.0.0.1\n").unwrap();
        for args in [
            vec![
                "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", "root.key", "-out",
                "root.pem", "-days", "1", "-config", "root.cnf",
            ],
            vec![
                "req",
                "-new",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                "leaf.key",
                "-out",
                "leaf.csr",
                "-subj",
                "/CN=localhost",
            ],
            vec![
                "x509",
                "-req",
                "-in",
                "leaf.csr",
                "-CA",
                "root.pem",
                "-CAkey",
                "root.key",
                "-CAcreateserial",
                "-out",
                "leaf.pem",
                "-days",
                "1",
                "-extfile",
                "leaf.cnf",
            ],
            vec![
                "x509", "-in", "leaf.pem", "-outform", "DER", "-out", "leaf.der",
            ],
            vec![
                "pkcs8",
                "-topk8",
                "-nocrypt",
                "-in",
                "leaf.key",
                "-outform",
                "DER",
                "-out",
                "leaf-key.der",
            ],
        ] {
            let output = crate::sys::command_std("openssl")
                .args(args)
                .current_dir(&directory.0)
                .output()
                .expect("OpenSSL certificate fixture is required");
            assert!(
                output.status.success(),
                "OpenSSL fixture failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        for trusted in [true, false] {
            let versions: &[&rustls::SupportedProtocolVersion] = if trusted {
                &[&rustls::version::TLS12]
            } else {
                &[&rustls::version::TLS13]
            };
            let tls = rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_protocol_versions(versions)
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![rustls::pki_types::CertificateDer::from(
                    std::fs::read(directory.0.join("leaf.der")).unwrap(),
                )],
                rustls::pki_types::PrivateKeyDer::Pkcs8(
                    std::fs::read(directory.0.join("leaf-key.der"))
                        .unwrap()
                        .into(),
                ),
            )
            .unwrap();
            let tls = std::sync::Arc::new(tls);
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stopping = stop.clone();
            let worker = std::thread::spawn(move || {
                use std::io::{BufRead as _, Read as _, Write as _};
                let mut accepted = 0;
                let mut requests = 0;
                while !stopping.load(std::sync::atomic::Ordering::Acquire) {
                    let stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                            continue;
                        }
                        Err(error) => panic!("TLS fixture accept: {error}"),
                    };
                    accepted += 1;
                    // BSD-derived systems inherit O_NONBLOCK from the listener.
                    stream.set_nonblocking(false).unwrap();
                    // Only a wedged-fixture guard, as long as the client's own
                    // 10s timeout: a shorter one turns a slow client into a
                    // retry and a second accept.
                    stream
                        .set_read_timeout(Some(Duration::from_secs(10)))
                        .unwrap();
                    stream
                        .set_write_timeout(Some(Duration::from_secs(10)))
                        .unwrap();
                    let stream = rustls::StreamOwned::new(
                        rustls::ServerConnection::new(tls.clone()).unwrap(),
                        stream,
                    );
                    let mut reader = std::io::BufReader::new(stream);
                    let mut length = 0;
                    let mut complete = false;
                    loop {
                        let mut line = String::new();
                        if !matches!(reader.read_line(&mut line), Ok(count) if count > 0) {
                            break;
                        }
                        if line == "\r\n" {
                            complete = true;
                            break;
                        }
                        if let Some(value) =
                            line.to_ascii_lowercase().strip_prefix("content-length:")
                        {
                            length = value.trim().parse().unwrap();
                        }
                    }
                    if complete {
                        let mut body = vec![0; length];
                        reader.read_exact(&mut body).unwrap();
                        requests += 1;
                        reader.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").unwrap();
                        reader.get_mut().flush().unwrap();
                    }
                }
                (accepted, requests)
            });
            let output = crate::sys::command_std(std::env::current_exe().unwrap())
                .args(["--exact", "intercom::relay::webhook_tests::webhook_tls_uses_native_roots_and_standard_verification_not_relay_insecure", "--nocapture"])
                .env("PI_FAMULUS_WEBHOOK_TLS_URL", format!("https://{address}/hook"))
                .env("PI_FAMULUS_WEBHOOK_TLS_CASE", if trusted { "trusted" } else { "untrusted" })
                .env("SSL_CERT_FILE", directory.0.join(if trusted { "root.pem" } else { "absent.pem" }))
                .env("SSL_CERT_DIR", directory.0.join("absent-dir"))
                .env_remove("PI_FAMULUS_TEST_CLOCK")
                .output().unwrap();
            stop.store(true, std::sync::atomic::Ordering::Release);
            let (accepted, requests) = worker.join().unwrap();
            if !output.status.success() {
                let describe = |args: &[&str]| {
                    crate::sys::command_std("openssl")
                        .args(args)
                        .current_dir(&directory.0)
                        .output()
                        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                        .unwrap_or_default()
                };
                panic!(
                    "TLS case trusted={trusted} failed:\n{}\n{}\n{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                    describe(&["version"]),
                    describe(&["x509", "-in", "root.pem", "-noout", "-text"])
                );
            }
            assert_eq!(accepted, if trusted { 1 } else { 3 });
            assert_eq!(requests, usize::from(trusted));
        }
    }

    async fn redirect_peer(
        status: u16,
        location: String,
    ) -> (
        String,
        oneshot::Receiver<(String, Vec<u8>)>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut headers = String::new();
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                headers.push_str(&line);
            }
            let mut raw = vec![0; length];
            reader.read_exact(&mut raw).await.unwrap();
            tx.send((headers, raw)).unwrap();
            reader.get_mut().write_all(format!("HTTP/1.1 {status} Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
        });
        (format!("http://{address}/redirect"), rx, task)
    }
    async fn redirected_webhook(status: u16) {
        let (target, mut delivered, target_task) = http_peer(vec![(200, "{}")]).await;
        let (url, first, redirect_task) = redirect_peer(status, target).await;
        let result = post_webhook(
            &Config::default(),
            &url,
            "secret",
            "hmac",
            "hermes",
            "sender",
            "body",
            "redirect-id",
        )
        .await;
        assert!(
            result
                .as_ref()
                .unwrap_err()
                .contains(&format!("HTTP {status}")),
            "{result:?}"
        );
        assert!(first.await.unwrap().0.starts_with("POST /redirect "));
        redirect_task.await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(200), delivered.recv())
                .await
                .is_err(),
            "signed webhook body was replayed to the redirect target"
        );
        target_task.abort();
    }
    #[tokio::test]
    async fn webhook_307_redirect_is_final_and_not_replayed() {
        redirected_webhook(307).await;
    }
    #[tokio::test]
    async fn webhook_308_redirect_is_final_and_not_replayed() {
        redirected_webhook(308).await;
    }
    #[tokio::test]
    async fn webhook_302_redirect_is_final_and_not_followed() {
        redirected_webhook(302).await;
    }
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    struct StateDir(std::path::PathBuf);
    impl StateDir {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!("famulus-listen-{}", uuid::Uuid::new_v4())))
        }
    }
    impl Drop for StateDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    async fn http_peer(
        responses: Vec<(u16, &'static str)>,
    ) -> (
        String,
        mpsc::UnboundedReceiver<(String, Vec<u8>)>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            for (status, body) in responses {
                let (stream, _) = tokio::time::timeout(Duration::from_secs(6), listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
                let mut reader = BufReader::new(stream);
                let mut headers = String::new();
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    headers.push_str(&line);
                }
                let mut raw = vec![0; length];
                reader.read_exact(&mut raw).await.unwrap();
                tx.send((headers, raw)).unwrap();
                if status > 0 {
                    reader.get_mut().write_all(format!("HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                }
            }
        });
        (format!("http://{address}/hook"), rx, task)
    }

    #[tokio::test]
    async fn webhook_created_at_is_rfc3339_and_empty_secret_adds_no_signature() {
        let (url, mut posts, http) = http_peer(vec![(200, "{}")]).await;
        post_webhook(
            &Config::default(),
            &url,
            "",
            "hmac",
            "hermes",
            "sender",
            "body",
            "fixed-id",
        )
        .await
        .unwrap();
        let (headers, raw) = posts.recv().await.unwrap();
        http.await.unwrap();
        let payload: Value = serde_json::from_slice(&raw).unwrap();
        assert!(
            payload["message"]["created_at"].is_string(),
            "Go webhook created_at is RFC3339, not integer milliseconds"
        );
        assert!(!headers
            .to_ascii_lowercase()
            .contains("x-intercom-signature"));
        assert!(!headers.to_ascii_lowercase().contains("x-hub-signature-256"));
    }

    #[tokio::test]
    async fn webhook_retries_transient_http_errors_with_identical_body_id_and_signature() {
        let (url, mut posts, http) = http_peer(vec![
            (500, "{}"),
            (429, "{}"),
            (200, "{\"status\":\"duplicate\"}"),
        ])
        .await;
        let result = post_webhook(
            &Config::default(),
            &url,
            "secret",
            "hmac",
            "hermes",
            "sender",
            "body",
            "fixed-id",
        )
        .await;
        assert_eq!(result.unwrap(), "delivered");
        let first = posts.recv().await.unwrap();
        for _ in 0..2 {
            assert_eq!(posts.recv().await.unwrap(), first);
        }
        http.await.unwrap();
    }

    #[tokio::test]
    async fn webhook_client_errors_and_ignored_are_final_without_retry() {
        // No wall-clock bound: the peer answers once and closes, so a retry
        // (after a >=1s backoff) would end in a connect error, not `expected`.
        for (status, body, expected) in [
            (400, "{}", "HTTP 400"),
            (200, "{\"status\":\"ignored\"}", "ignored"),
        ] {
            let (url, mut posts, http) = http_peer(vec![(status, body)]).await;
            let result = post_webhook(
                &Config::default(),
                &url,
                "secret",
                "hmac",
                "hermes",
                "sender",
                "body",
                "fixed-id",
            )
            .await;
            let error = result.unwrap_err();
            assert!(
                error.contains(expected),
                "final response scheduled a retry: {error}"
            );
            assert!(posts.recv().await.is_some());
            http.await.unwrap();
            assert!(posts.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn webhook_network_failure_retries_and_generated_wire_identity_is_stable() {
        let (url, mut posts, http) = http_peer(vec![(0, ""), (200, "{}")]).await;
        post_webhook(
            &Config::default(),
            &url,
            "secret",
            "bearer",
            "hermes",
            "",
            "body",
            "",
        )
        .await
        .unwrap();
        let first = posts.recv().await.unwrap();
        assert_eq!(posts.recv().await.unwrap(), first);
        http.await.unwrap();
        let payload: Value = serde_json::from_slice(&first.1).unwrap();
        let mid = payload["message"]["id"].as_str().unwrap();
        assert!(uuid::Uuid::parse_str(mid).is_ok());
        assert!(first
            .0
            .to_ascii_lowercase()
            .contains(&format!("x-request-id: {mid}")));
        assert_eq!(payload["message"]["from"], "pi-famulus");
        assert!(payload["message"].get("from_session").is_none());
        assert!(first
            .0
            .to_ascii_lowercase()
            .contains("authorization: bearer secret"));
        assert!(!first.0.to_ascii_lowercase().contains("signature"));
        assert_eq!(webhook_timestamp(951827696123), "2000-02-29T12:34:56Z");
    }

    #[cfg(feature = "test-clock")]
    async fn wait_timer(clock: &crate::clock::Clock, label: &str) -> u64 {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(timer) = clock
                .manual()
                .unwrap()
                .status()
                .pending
                .into_iter()
                .find(|timer| timer.label == label && timer.due_in_ms > 0)
            {
                return timer.due_in_ms;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timer never armed: {label}"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    #[cfg(feature = "test-clock")]
    #[tokio::test]
    async fn manual_webhook_retry_waits_one_then_three_seconds_and_cancellation_releases_timer() {
        let clock = crate::clock::Clock::manual_for_test();
        let (url, mut posts, http) = http_peer(vec![(500, "{}"), (429, "{}"), (200, "{}")]).await;
        let timer = clock.clone();
        let task = tokio::spawn(async move {
            let endpoint = super::super::config::Endpoint {
                name: "hermes".into(),
                url,
                secret: "secret".into(),
                auth: "hmac".into(),
            };
            let message = WebhookMessage {
                id: "fixed-id",
                from: "Display label",
                reply_to: "pi/reply-target",
                body: "body",
            };
            post_webhook_message(&Config::default(), &endpoint, &message, &timer).await
        });
        let first = posts.recv().await.unwrap();
        assert_eq!(wait_timer(&clock, "intercom_webhook_retry").await, 1000);
        clock.manual().unwrap().advance(999);
        tokio::task::yield_now().await;
        assert!(posts.try_recv().is_err());
        clock.manual().unwrap().advance(1);
        assert_eq!(posts.recv().await.unwrap(), first);
        assert_eq!(wait_timer(&clock, "intercom_webhook_retry").await, 3000);
        clock.manual().unwrap().advance(2999);
        tokio::task::yield_now().await;
        assert!(posts.try_recv().is_err());
        clock.manual().unwrap().advance(1);
        assert_eq!(posts.recv().await.unwrap(), first);
        assert_eq!(task.await.unwrap().unwrap(), "delivered");
        http.await.unwrap();
        assert!(clock.manual().unwrap().status().pending.is_empty());
        let (url, mut posts, http) = http_peer(vec![(500, "{}"), (200, "{}")]).await;
        let timer = clock.clone();
        let task = tokio::spawn(async move {
            let endpoint = super::super::config::Endpoint {
                name: "hermes".into(),
                url,
                secret: String::new(),
                auth: "hmac".into(),
            };
            post_webhook_message(
                &Config::default(),
                &endpoint,
                &WebhookMessage {
                    id: "cancelled",
                    from: "sender",
                    reply_to: "",
                    body: "body",
                },
                &timer,
            )
            .await
        });
        posts.recv().await.unwrap();
        assert_eq!(wait_timer(&clock, "intercom_webhook_retry").await, 1000);
        task.abort();
        let _ = task.await;
        http.abort();
        assert!(clock.manual().unwrap().status().pending.is_empty());
    }
}

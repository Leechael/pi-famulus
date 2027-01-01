use super::{
    drive, e2ee, list, publish, Client, Crypto, Directory, Handle, Invalid, LinkConfig, Shared,
};
use crate::{
    intercom::{
        config::RelaySection,
        mesh::identity::{self, MeshIdentity},
    },
    relay::{client::DialError, manifest},
};
use serde_json::{json, Value};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{mpsc, watch},
    time::Instant,
};

#[derive(Clone, Default)]
pub(in crate::intercom) struct LinkStatus {
    pub(in crate::intercom) state: &'static str,
    pub(in crate::intercom) reason: &'static str,
    pub(in crate::intercom) retry_at: Option<u64>,
    pub(in crate::intercom) tls_kx: String,
    pub(in crate::intercom) rtt_ms: Option<u64>,
    pub(in crate::intercom) transport: String,
}

impl LinkStatus {
    pub(in crate::intercom) fn report(&self) -> Value {
        json!({"status":self.state,"reason":self.reason,"retryAt":self.retry_at,"tlsKx":self.tls_kx,"rttMs":self.rtt_ms,"transport":self.transport})
    }
}

fn status(rt: &Shared, state: &'static str, reason: &'static str, delay: Option<Duration>) {
    status_with_kx(rt, state, reason, delay, String::new());
}

fn status_with_transport(
    rt: &Shared,
    state: &'static str,
    reason: &'static str,
    delay: Option<Duration>,
    tls_kx: String,
    transport_override: Option<String>,
) {
    let transport = transport_override.unwrap_or_else(|| match &rt.cfg.relay {
        Some(crate::intercom::config::RelaySection::Valid(r)) => match r.transport() {
            "https" => "https-ws",
            "ohttp" => "ohttp",
            _ => "rpk-ws",
        }
        .to_string(),
        _ => String::new(),
    });
    rt.state.lock().unwrap().incoming.replay.relay_status = LinkStatus {
        state,
        reason,
        retry_at: delay.map(|d| rt.clock.now_ms().saturating_add(d.as_millis() as u64)),
        tls_kx,
        rtt_ms: None,
        transport,
    };
}

fn status_with_kx(
    rt: &Shared,
    state: &'static str,
    reason: &'static str,
    delay: Option<Duration>,
    tls_kx: String,
) {
    status_with_transport(rt, state, reason, delay, tls_kx, None);
}

pub(in crate::intercom) fn start(rt: &Shared) -> Option<tokio::task::JoinHandle<()>> {
    let relay = rt.cfg.relay.as_ref()?;
    let RelaySection::Valid(relay) = relay else {
        status(
            rt,
            "disabled",
            "InvalidRelayConfig: use wss://host[:port]/relay/v1 and a SHA-256 SPKI pin",
            None,
        );
        return None;
    };
    let (url, pin) = relay.endpoint()?;
    if rt.cfg.local_only {
        status(rt, "disabled", "local_only", None);
        return None;
    }
    status(rt, "starting", "waiting for mesh Member identity", None);
    let rt = rt.clone();
    Some(tokio::spawn(async move {
        let mut closing = rt.closing.subscribe();
        if !*closing.borrow() {
            // Do not cancel an active generation from here: drive owns its
            // writer and explicitly joins all in-flight ingress tasks.
            supervise(&rt, &url, pin, &mut closing).await;
        }
        status(&rt, "stopped", "", None);
    }))
}

async fn supervise(
    rt: &Shared,
    url: &reqwest::Url,
    pin: [u8; 32],
    closing: &mut watch::Receiver<bool>,
) {
    const SHORT: Duration = Duration::from_secs(1);
    const UNAVAILABLE: &str = "relay connection or protocol unavailable";
    let dir = rt.cfg.state_dir.join("mesh");
    let mut backoff = SHORT;
    let mut last_stamp = None;
    let mut failures = 0u32;
    while !*closing.borrow() {
        let stamp = identity::mesh_stamp(&rt.cfg.state_dir);
        if last_stamp.as_ref() != Some(&stamp) {
            last_stamp = Some(stamp.clone());
            backoff = SHORT;
            failures = 0;
        }
        let mut seen = asked(rt);
        let attempt = open(rt, &dir, &stamp, url, pin);
        let result = tokio::select! {
            biased;
            _ = closing.changed() => break,
            result = attempt => result,
        };
        let refused = matches!(
            result,
            Err(Failure::Dial(DialError::Pin | DialError::Admission))
        );
        let (state, reason, delay) = match result {
            Ok((handle, client, inbox)) => {
                if !handle.active_config(rt) {
                    continue;
                }
                rt.state.lock().unwrap().incoming.replay.relay = Some(handle.clone());
                status_with_transport(
                    rt,
                    "connected",
                    "",
                    None,
                    client.tls_kx().to_string(),
                    Some(client.transport_label().to_string()),
                );
                super::report_overflow(rt, &handle);
                let (_running, stopped) = watch::channel(false);
                let connected = Instant::now();
                // The sender is retained across drive; its loss is not a stop.
                drive(rt.clone(), handle, client, inbox, stopped).await;
                if *closing.borrow() {
                    break;
                }
                if stamp != identity::mesh_stamp(&rt.cfg.state_dir) {
                    continue;
                }
                if connected.elapsed() >= Duration::from_secs(10) {
                    backoff = SHORT;
                    failures = 0;
                }
                failures = failures.saturating_add(1);
                (
                    "retrying",
                    "relay connection lost",
                    next_delay(&mut backoff, failures),
                )
            }
            Err(Failure::Onboarded) => {
                backoff = SHORT;
                failures = 0;
                continue;
            }
            Err(Failure::Local(reason)) => ("disabled", reason, SHORT),
            Err(Failure::RootOffline) => (
                "retrying",
                "waiting for mesh root to come online on relay",
                next_delay(&mut backoff, failures),
            ),
            Err(Failure::Renewal) => (
                "retrying",
                "mesh Member expired; waiting for renewal",
                SHORT,
            ),
            Err(Failure::Dial(DialError::Pin)) => (
                "retrying",
                "relay SPKI pin mismatch",
                Duration::from_secs(300),
            ),
            Err(Failure::Dial(DialError::Admission)) => (
                "retrying",
                "relay refused mesh Member admission",
                Duration::from_secs(300),
            ),
            Err(Failure::Dial(error @ (DialError::Transport | DialError::Clock))) => {
                failures = failures.saturating_add(1);
                let reason = if matches!(error, DialError::Clock) {
                    "relay refused a mistimed or repeated request; check this device's clock"
                } else {
                    UNAVAILABLE
                };
                ("retrying", reason, next_delay(&mut backoff, failures))
            }
            Err(Failure::Protocol) => {
                failures = failures.saturating_add(1);
                (
                    "retrying",
                    UNAVAILABLE,
                    next_delay(&mut backoff, failures),
                )
            }
        };
        status(rt, state, reason, Some(delay));
        let until = Instant::now() + delay;
        loop {
            if *closing.borrow() {
                return;
            }
            if identity::mesh_stamp(&rt.cfg.state_dir) != stamp
                || asked_again(refused, &mut seen, asked(rt))
            {
                break;
            }
            let now = Instant::now();
            if now >= until {
                break;
            }
            tokio::select! {
                _ = closing.changed() => return,
                _ = tokio::time::sleep((until - now).min(SHORT)) => {},
            }
        }
    }
}

/// The (reconnect, wake) counts.
fn asked(rt: &Shared) -> (u64, u64) {
    let state = rt.state.lock().unwrap();
    (state.mesh.reconnect_epoch, state.mesh.wake_epoch)
}

/// Whether a wait between attempts ends now because it was asked to, given the
/// (reconnect, wake) counts when it started and now.
fn asked_again(refused: bool, seen: &mut (u64, u64), now: (u64, u64)) -> bool {
    if now.0 == seen.0 {
        return false;
    }
    // After a refusal, waking is no reason to knock again any sooner.
    if refused && now.1 != seen.1 {
        *seen = now;
        return false;
    }
    true
}

fn next_delay(backoff: &mut Duration, failures: u32) -> Duration {
    let max = Duration::from_secs(if failures < 5 { 20 } else { 60 });
    let delay = (*backoff).min(max);
    *backoff = (*backoff * 2).min(Duration::from_secs(60));
    crate::intercom::engine::jitter(delay)
}

enum Failure {
    Onboarded,
    RootOffline,
    Local(&'static str),
    Renewal,
    Dial(DialError),
    Protocol,
}

async fn open(
    rt: &Shared,
    dir: &std::path::Path,
    stamp: &identity::MeshStamp,
    url: &reqwest::Url,
    pin: [u8; 32],
) -> Result<(Handle, Client, mpsc::Receiver<super::Command>), Failure> {
    let loaded = match identity::load_mesh(dir) {
        MeshIdentity::Ready(loaded) => loaded,
        MeshIdentity::Absent => {
            return Err(Failure::Local("mesh identity missing; enroll this device"))
        }
        MeshIdentity::Corrupt(_) => {
            return Err(Failure::Local(
                "mesh identity unreadable; repair enrollment",
            ))
        }
    };
    let (relay_transport, ohttp_relay, ohttp_gateway, ohttp_streaming) = match &rt.cfg.relay {
        Some(crate::intercom::config::RelaySection::Valid(r)) => (
            r.transport().to_string(),
            r.ohttp_relay().map(str::to_string),
            r.ohttp_gateway().map(str::to_string),
            r.ohttp_streaming().to_string(),
        ),
        _ => ("rpk".into(), None, None, "auto".into()),
    };
    let https = relay_transport == "https";
    let now =
        e2ee::local_now(rt).map_err(|_| Failure::Local("private ingress ledger unavailable"))?;
    if loaded.kind == identity::CredentialKind::First {
        if now >= loaded.not_after {
            return Err(Failure::Local("mesh invite expired before admission"));
        }
        status(
            rt,
            "connecting",
            "requesting mesh Member admission via relay",
            None,
        );
        let cred_bytes = if relay_transport == "ohttp" {
            let or = ohttp_relay
                .as_deref()
                .ok_or(Failure::Local("missing ohttpRelay config"))?;
            Client::request_credential_ohttp(
                url,
                pin,
                &loaded.root_spki,
                &loaded.device,
                loaded.presentation.as_bytes(),
                "first",
                or,
                ohttp_gateway.as_deref(),
            )
            .await
        } else {
            Client::request_credential(
                url,
                pin,
                &loaded.root_spki,
                &loaded.device,
                loaded.presentation.as_bytes(),
                "first",
                https,
            )
            .await
        }
        .map_err(|e| match e {
            crate::relay::client::OnboardingError::Pin => Failure::Dial(DialError::Pin),
            crate::relay::client::OnboardingError::RootOffline => Failure::RootOffline,
            crate::relay::client::OnboardingError::Refused(_) => {
                Failure::Dial(DialError::Admission)
            }
            crate::relay::client::OnboardingError::Transport => Failure::Dial(DialError::Transport),
            crate::relay::client::OnboardingError::Clock => Failure::Dial(DialError::Clock),
        })?;
        identity::install_own_member(
            dir,
            &loaded.root_spki,
            loaded.device.spki(),
            &cred_bytes,
            now,
            0,
        )
        .map_err(|_| Failure::Local("relay returned invalid Member credential"))?;
        return Err(Failure::Onboarded);
    }
    if now >= loaded.not_after {
        if loaded.root.is_some() {
            let mut root = identity::RootAuthority::load(dir)
                .map_err(|_| Failure::Local("mesh root authority unavailable for self-renewal"))?;
            let cred = root
                .renew(
                    loaded.presentation.as_bytes(),
                    loaded.device.spki(),
                    now,
                    crate::intercom::mesh::commands::DEFAULT_MEMBER_VALIDITY_MS,
                )
                .map_err(|_| Failure::Renewal)?;
            identity::install_own_member(
                dir,
                &loaded.root_spki,
                loaded.device.spki(),
                cred.as_bytes(),
                now,
                0,
            )
            .map_err(|_| Failure::Renewal)?;
            return Err(Failure::Onboarded);
        }
        status(
            rt,
            "connecting",
            "renewing expired mesh Member via relay",
            None,
        );
        let cred_bytes = if relay_transport == "ohttp" {
            let or = ohttp_relay
                .as_deref()
                .ok_or(Failure::Local("missing ohttpRelay config"))?;
            Client::request_credential_ohttp(
                url,
                pin,
                &loaded.root_spki,
                &loaded.device,
                loaded.presentation.as_bytes(),
                "renew",
                or,
                ohttp_gateway.as_deref(),
            )
            .await
        } else {
            Client::request_credential(
                url,
                pin,
                &loaded.root_spki,
                &loaded.device,
                loaded.presentation.as_bytes(),
                "renew",
                https,
            )
            .await
        }
        .map_err(|e| match e {
            crate::relay::client::OnboardingError::Pin => Failure::Dial(DialError::Pin),
            crate::relay::client::OnboardingError::RootOffline => Failure::Renewal,
            crate::relay::client::OnboardingError::Refused(_) => {
                Failure::Dial(DialError::Admission)
            }
            crate::relay::client::OnboardingError::Transport => Failure::Dial(DialError::Transport),
            crate::relay::client::OnboardingError::Clock => Failure::Dial(DialError::Clock),
        })?;
        identity::install_own_member(
            dir,
            &loaded.root_spki,
            loaded.device.spki(),
            &cred_bytes,
            now,
            0,
        )
        .map_err(|_| Failure::Renewal)?;
        return Err(Failure::Onboarded);
    }
    let is_root = loaded.root.is_some();
    let config = Arc::new(LinkConfig {
        root: loaded.root_spki,
        device: Arc::new(loaded.device),
        credential: loaded.presentation.as_bytes().to_vec(),
    });
    let member = manifest::member(&config.root, config.credential.clone(), now)
        .map_err(|_| Failure::Local("mesh Member invalid or not yet current"))?;
    if member.spki != config.device.spki() {
        return Err(Failure::Local("mesh Member key mismatch"));
    }
    let scope = format!(
        "{}@{}/{}/{}",
        super::base64_encode(&pin),
        url,
        identity::fingerprint(&config.root),
        identity::fingerprint(config.device.spki())
    );
    let keys = e2ee::Keys::load(dir, &config)
        .map_err(|_| Failure::Local("private relay prekey state unavailable"))?;
    // On a partial restore, the greatest persisted local floor still wins.
    let now = rt
        .with_ingress(|db| db.floor(keys.observed_now(now)))
        .map_err(|_| Failure::Local("private ingress ledger unavailable"))?
        .map_err(|_| Failure::Local("private ingress ledger unavailable"))?;
    if now >= loaded.not_after {
        return Err(Failure::Renewal);
    }
    let directory = Directory::open(
        &config.root,
        dir,
        identity::load_issued(dir).into_values().collect(),
    )
    .map_err(|_| Failure::Local("verified relay directory state unavailable"))?;
    let (commands, inbox) = mpsc::channel(8);
    let generation = {
        let mut state = rt.state.lock().unwrap();
        let replay = &mut state.incoming.replay;
        replay.relay_generation = replay
            .relay_generation
            .checked_add(1)
            .ok_or(Failure::Protocol)?;
        replay.relay_generation
    };
    let handle = Handle {
        config,
        crypto: Crypto::Hpke(Arc::new(keys)),
        directory: Arc::new(Mutex::new(directory)),
        published: Default::default(),
        listing: Default::default(),
        identity_stamp: stamp.clone(),
        scope,
        generation,
        commands,
    };
    status(rt, "connecting", "authenticating pinned relay", None);
    let p = &handle.config;
    let mut client = match relay_transport.as_str() {
        "https" => {
            Client::dial_https_with_authority(url, pin, &p.root, &p.device, &p.credential, is_root)
                .await
        }
        "ohttp" => {
            let or = ohttp_relay
                .as_deref()
                .ok_or(Failure::Local("missing ohttpRelay config"))?;
            Client::dial_ohttp(
                url,
                pin,
                &p.root,
                Arc::clone(&p.device),
                &p.credential,
                is_root,
                or,
                ohttp_gateway.as_deref(),
                &ohttp_streaming,
            )
            .await
        }
        _ => {
            Client::dial_with_authority(url, pin, &p.root, &p.device, &p.credential, is_root).await
        }
    }
    .map_err(Failure::Dial)?;
    let result = async {
        super::flow(&mut client).await?;
        publish(rt, &handle, &mut client).await?;
        list(rt, &handle, &mut client).await
    };
    result.await.map_err(|_: Invalid| Failure::Protocol)?;
    Ok((handle, client, inbox))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waking_does_not_cut_the_wait_after_a_refusal_short() {
        let mut seen = (3, 1);
        // A wake counts as a reconnect, and as a wake.
        assert!(!asked_again(true, &mut seen, (4, 2)));
        assert!(!asked_again(true, &mut seen, (4, 2)));
        // Asked for by hand afterwards.
        assert!(asked_again(true, &mut seen, (5, 2)));
        assert!(asked_again(false, &mut (3, 1), (4, 2)));
    }

    #[test]
    fn retries_are_spread_over_a_quarter_either_way() {
        let delays: Vec<_> = (0..64)
            .map(|_| next_delay(&mut Duration::from_secs(8), 0).as_secs_f64())
            .collect();
        assert!(delays.iter().all(|delay| (6.0..=10.0).contains(delay)), "{delays:?}");
        assert!(delays.iter().any(|delay| (delay - delays[0]).abs() > 0.5), "{delays:?}");
    }
}

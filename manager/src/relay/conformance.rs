//! Test-clock-only seam for the external conformance adapter. The manager
//! never calls this listener; it is bound to a private loopback port.
use super::{
    admission::Roots,
    client::{Client, DialError},
    manifest::{self, Publisher, Row},
    policy::{EnrolledTenants, InNetwork, MemberAuthenticator, RelayPolicy},
    serve::{self, Observer, Options},
    store::{
        recipient_receipt::{Binding, Status},
        sqlite::SqliteStore,
        Policy,
    },
    submission::{self, Routing, Submission},
    wire::{Outcome, Push, Request, VERSION},
};
use crate::{
    clock::Clock,
    intercom::{
        envelope::{self, VerifiedDevice},
        mesh::{
            handshake::base64_encode,
            identity::{self, DeviceIdentity},
        },
        prekey::{self, PrekeyRing},
    },
};
use ring::{rand::SystemRandom, signature::Ed25519KeyPair};
use rustls::{pki_types::PrivatePkcs8KeyDer, sign::CertifiedKey};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    net::TcpListener,
    sync::oneshot,
    task::JoinHandle,
    time::timeout,
};

const LIMIT: Duration = Duration::from_secs(10);

pub struct Listener {
    url: reqwest::Url,
    pin: [u8; 32],
    clock: Clock,
    stop: oneshot::Sender<()>,
    task: JoinHandle<std::io::Result<()>>,
}

impl Listener {
    pub async fn start(path: &Path, roots: Vec<Vec<u8>>, now: u64) -> Self {
        assert_eq!(
            std::env::var("PI_FAMULUS_RELAY_CONFORMANCE").as_deref(),
            Ok("1")
        );
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        let key = crate::intercom::mesh::pqc_kx::pqc_ring_provider()
            .key_provider
            .load_private_key(PrivatePkcs8KeyDer::from(pkcs8.as_ref().to_vec()).into())
            .unwrap();
        let spki = key.public_key().unwrap().as_ref().to_vec();
        let pin = identity::mesh_id(&spki);
        let certified = Arc::new(CertifiedKey::new(vec![spki.into()], key));
        let clock = Clock::manual_for_test();
        clock.resume_at(now);
        let store = SqliteStore::open(path, clock.clone(), Policy::default())
            .await
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = reqwest::Url::parse(&format!(
            "wss://{}/relay/v1",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let mut tenants = EnrolledTenants::default();
        for root in &roots {
            tenants.enroll(root, identity::fingerprint(root)).unwrap();
        }
        let admission = (
            Roots::new(roots).unwrap_or_else(|_| panic!("invalid conformance roots")),
            RelayPolicy::new(MemberAuthenticator, InNetwork, tenants),
        );
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(serve::run(
            listener,
            certified,
            admission,
            store,
            clock.clone(),
            (Observer::default(), Options::default()),
            stopped,
        ));
        Self {
            url,
            pin,
            clock,
            stop,
            task,
        }
    }

    pub fn now(&self) -> u64 {
        self.clock.now_ms()
    }

    pub fn tick(&self, duration: Duration) {
        self.clock
            .manual()
            .unwrap()
            .advance(duration.as_millis().try_into().unwrap());
    }

    pub async fn stop(self) {
        let _ = self.stop.send(());
        timeout(LIMIT, self.task)
            .await
            .expect("relay shutdown timed out")
            .unwrap()
            .unwrap();
    }

    // Even the unauthenticated probe negotiates pinned TLS; the server must
    // reject the missing Member after the client proves possession of its key.
    pub async fn connect(
        &self,
        root: &[u8],
        device: &DeviceIdentity,
        member: &[u8],
    ) -> Result<Socket, AdmissionFailure> {
        Client::dial(&self.url, self.pin, root, device, member)
            .await
            .map(Socket)
            .map_err(|err| match err {
                DialError::Admission => AdmissionFailure::Rejected,
                DialError::Pin => AdmissionFailure::Pin,
                DialError::Transport | DialError::Clock => AdmissionFailure::Transport,
            })
    }
}

#[derive(Debug)]
pub enum AdmissionFailure {
    Rejected,
    Pin,
    Transport,
}

pub struct Peer {
    state: PathBuf,
    root: Vec<u8>,
    device: DeviceIdentity,
    member: Vec<u8>,
    keys: Mutex<PrekeyRing>,
}

impl Peer {
    pub fn new(state: PathBuf, root: Vec<u8>, device: DeviceIdentity, member: Vec<u8>) -> Self {
        Self {
            state,
            root,
            device,
            member,
            keys: Mutex::default(),
        }
    }

    pub async fn connect(
        &self,
        listener: &Listener,
        member: &[u8],
    ) -> Result<Socket, AdmissionFailure> {
        listener.connect(&self.root, &self.device, member).await
    }

    fn announcement(&self, now: u64) -> Vec<u8> {
        self.keys
            .lock()
            .unwrap()
            .current_or_rotate(&self.device, &self.member, &self.root, now)
            .unwrap()
    }

    pub fn prepare(
        &self,
        recipient: &Peer,
        now: u64,
        id: &str,
        session: &str,
        body: &str,
    ) -> Prepared {
        let sender = VerifiedDevice::verify(&self.root, &self.member, now).unwrap();
        let inner =
            envelope::Routing::new(session, "", "", "prompting", id, now, sender.not_after_ms())
                .unwrap();
        let key = prekey::verify_announcement(&recipient.root, &recipient.announcement(now), now)
            .unwrap();
        let routing = Routing {
            message_id: id.into(),
            expected_recipient_device_id: identity::fingerprint(recipient.device.spki()),
            to_session: session.into(),
            from_session: None,
            reply_to: None,
            from_mode: inner.from_mode.clone(),
            created_at_ms: inner.created_at_ms,
            expires_at_ms: inner.expires_at_ms,
        };
        let mut plaintext = manifest::digest(body.as_bytes()).to_vec();
        plaintext.extend_from_slice(body.as_bytes());
        let opaque = envelope::seal(
            &self.device,
            &sender,
            prekey::device_id(recipient.device.spki()),
            &key,
            now,
            inner,
            &plaintext,
        )
        .unwrap();
        let submission = Submission::sign(
            &self.root,
            &self.device,
            &self.member,
            routing,
            opaque.as_bytes(),
        )
        .unwrap();
        let bytes = manifest::strict_base64(&submission.opaque).unwrap();
        Prepared {
            binding: Binding {
                root: identity::fingerprint(&self.root),
                origin_device_id: identity::fingerprint(self.device.spki()),
                recipient_device_id: identity::fingerprint(recipient.device.spki()),
                to_session: session.into(),
                message_id: id.into(),
                envelope_commitment: manifest::digest(&bytes),
            },
            submission,
        }
    }
}

pub struct Prepared {
    submission: Submission,
    binding: Binding,
}

pub enum Event {
    Delivery { message_id: String, body: String },
    Receipt { message_id: String, status: String },
}

#[derive(Debug)]
pub struct Failure {
    pub code: String,
    pub message: String,
}

pub struct Socket(Client);

fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}

impl Socket {
    async fn call(&mut self, request: Request) -> Result<Outcome, Failure> {
        let reply = timeout(LIMIT, self.0.call(request))
            .await
            .expect("relay RPC timed out")
            .expect("invalid relay RPC reply");
        match reply {
            Outcome::Error { code, message } => Err(Failure { code, message }),
            result => Ok(result),
        }
    }

    pub async fn advertise(&mut self, peer: &Peer, now: u64, session: &str) {
        let publisher = Publisher {
            state: &peer.state,
            root: &peer.root,
            device: &peer.device,
            credential: &peer.member,
        };
        let manifest = publisher
            .publish_e2ee(
                now,
                vec![Row {
                    id: session.into(),
                    harness: "pi".into(),
                    name: None,
                    cwd: None,
                    plaintext: None,
                    endpoint: None,
                }],
                &peer.announcement(now),
            )
            .unwrap();
        let reply = self
            .call(Request::Snapshot {
                v: VERSION,
                id: id(),
                member: base64_encode(&peer.member),
                manifest: base64_encode(&manifest),
            })
            .await
            .unwrap();
        assert!(
            matches!(reply, Outcome::Snapshot { applied, conflicts } if applied == [session] && conflicts.is_empty())
        );
    }

    pub async fn list(&mut self, peer: &Peer, now: u64) -> Vec<String> {
        let Outcome::List { manifests, .. } = self
            .call(Request::List {
                v: VERSION,
                id: id(),
                revision: None,
                watch: false,
            })
            .await
            .unwrap()
        else {
            unreachable!("request/reply pairing checked by client");
        };
        let mut sessions = Vec::new();
        for listing in manifests {
            let manifest = manifest::verify(
                &peer.root,
                manifest::strict_base64(&listing.manifest).unwrap(),
                manifest::strict_base64(&listing.member).unwrap(),
                now,
            )
            .expect("relay returned an invalid or foreign manifest");
            for session in listing.online {
                assert!(manifest.rows().iter().any(|row| row.id == session));
                sessions.push(session);
            }
        }
        sessions.sort();
        sessions
    }

    pub async fn send(&mut self, message: &Prepared) -> Result<(String, String), Failure> {
        let reply = self
            .call(Request::Send {
                v: VERSION,
                id: id(),
                submission: Submission {
                    member: message.submission.member.clone(),
                    opaque: message.submission.opaque.clone(),
                },
            })
            .await?;
        let Outcome::Accepted {
            message_id, status, ..
        } = reply
        else {
            unreachable!("request/reply pairing checked by client");
        };
        Ok((message_id, status))
    }

    pub async fn acknowledge(
        &mut self,
        peer: &Peer,
        message: &Prepared,
        status: &str,
    ) -> Result<(), Failure> {
        let status = match status {
            "delivered" => Status::Delivered,
            "read" => Status::Read,
            "refused" => Status::Refused,
            _ => panic!("unexpected conformance receipt status: {status}"),
        };
        // An unauthorized actor cannot make a recipient proof. Still send an
        // RPC so that the relay, not the harness, must reject the role lookup.
        let proof = message
            .binding
            .sign(&peer.device, status)
            .unwrap_or_default();
        let reply = self
            .call(Request::Receipt {
                v: VERSION,
                id: id(),
                origin_device_id: message.binding.origin_device_id.clone(),
                message_id: message.binding.message_id.clone(),
                status: status.as_str().into(),
                proof: base64_encode(&proof),
            })
            .await?;
        assert!(matches!(reply, Outcome::ReceiptAck { .. }));
        Ok(())
    }

    pub async fn receive(&mut self, peer: &Peer, now: u64, wait: Duration) -> Option<Event> {
        match timeout(wait, self.0.next_push())
            .await
            .ok()?
            .expect("invalid relay push")
        {
            Push::Deliver(delivery) => {
                let member = manifest::strict_base64(&delivery.member).unwrap();
                let verified = manifest::member(&peer.root, member.clone(), now).unwrap();
                let opaque = manifest::strict_base64(&delivery.opaque).unwrap();
                let (routing, bytes) =
                    submission::open(&peer.root, &verified, &opaque, now).unwrap();
                assert!(routing == delivery.routing);
                assert_eq!(
                    delivery.origin_device_id,
                    identity::fingerprint(&verified.spki)
                );
                assert_eq!(
                    routing.expected_recipient_device_id,
                    identity::fingerprint(peer.device.spki())
                );
                let sender = VerifiedDevice::verify(&peer.root, &member, now).unwrap();
                let opened = envelope::open_with_gate(
                    bytes,
                    prekey::device_id(peer.device.spki()),
                    &sender,
                    &mut peer.keys.lock().unwrap(),
                    now,
                    || true,
                )
                .expect("decrypt relay delivery");
                assert_eq!(opened.routing.message_id, routing.message_id);
                assert_eq!(opened.routing.to, routing.to_session);
                let (digest, body) = opened.plaintext.split_at(32);
                assert_eq!(digest, manifest::digest(body));
                Some(Event::Delivery {
                    message_id: routing.message_id,
                    body: String::from_utf8(body.to_vec()).unwrap(),
                })
            }
            Push::Receipt(receipt) => Some(Event::Receipt {
                message_id: receipt.message_id,
                status: receipt.status,
            }),
            Push::AuthorityRequest(_) | Push::Directory(_) => None,
        }
    }
}

use std::time::Duration;

#[derive(Clone, Debug)]
pub struct Identity {
    pub tenant: String,
    pub device: String,
    pub credential: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delivery {
    pub message_id: String,
    pub body: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Receipt {
    pub message_id: String,
    pub status: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelayEvent {
    Delivery(Delivery),
    Receipt(Receipt),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayFailure {
    pub code: String,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectFailure {
    Unauthenticated,
    Other(RelayFailure),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendOutcome {
    pub message_id: String,
    pub status: String,
}

#[allow(async_fn_in_trait)]
pub trait RelayUnderTest {
    type Client;

    async fn create_tenant(&mut self) -> String;
    async fn enroll(&mut self, tenant: &str, device: &str) -> Identity;
    async fn connect(&mut self, identity: &Identity) -> Result<Self::Client, ConnectFailure>;
    async fn disconnect(&mut self, client: Self::Client);
    async fn advertise(&mut self, client: &mut Self::Client, session: &str);
    async fn wait_until_offline(&mut self, tenant: &str, device: &str);
    async fn list_sessions(&mut self, client: &mut Self::Client) -> Vec<String>;
    async fn send(
        &mut self,
        client: &mut Self::Client,
        message_id: &str,
        to: &str,
        body: &str,
    ) -> Result<SendOutcome, RelayFailure>;
    async fn receive(&mut self, client: &mut Self::Client, timeout: Duration)
        -> Option<RelayEvent>;
    async fn acknowledge(
        &mut self,
        client: &mut Self::Client,
        message_id: &str,
        status: &str,
    ) -> Result<(), RelayFailure>;
    async fn ensure_later_submission_time(&mut self, tenant: &str, earlier_message_id: &str);
    async fn advance_clock(&mut self, duration: Duration);
}

pub async fn queueing<R: RelayUnderTest>(relay: &mut R) {
    let tenant = relay.create_tenant().await;
    let sender_id = relay.enroll(&tenant, "queue-sender").await;
    let recipient_id = relay.enroll(&tenant, "queue-recipient").await;
    let mut sender = relay.connect(&sender_id).await.expect("connect sender");
    let mut recipient = relay
        .connect(&recipient_id)
        .await
        .expect("connect recipient");
    relay.advertise(&mut recipient, "pi/queue-recipient").await;
    relay.disconnect(recipient).await;
    relay
        .wait_until_offline(&tenant, &recipient_id.device)
        .await;

    let accepted = relay
        .send(
            &mut sender,
            "queue-message",
            "pi/queue-recipient",
            "stored while offline",
        )
        .await
        .expect("offline send must be accepted");
    assert_eq!(accepted.message_id, "queue-message");
    assert_eq!(accepted.status, "queued");

    let mut recipient = relay
        .connect(&recipient_id)
        .await
        .expect("reconnect recipient");
    relay.advertise(&mut recipient, "pi/queue-recipient").await;
    assert_eq!(
        relay.receive(&mut recipient, Duration::from_secs(5)).await,
        Some(RelayEvent::Delivery(Delivery {
            message_id: "queue-message".into(),
            body: "stored while offline".into(),
        }))
    );
}

pub async fn expiry<R: RelayUnderTest>(relay: &mut R) {
    const TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
    const BEFORE_MARGIN: Duration = Duration::from_secs(60 * 60);

    let tenant = relay.create_tenant().await;
    let sender_id = relay.enroll(&tenant, "expiry-sender").await;
    let recipient_id = relay.enroll(&tenant, "expiry-recipient").await;
    let mut sender = relay.connect(&sender_id).await.expect("connect sender");
    let mut recipient = relay
        .connect(&recipient_id)
        .await
        .expect("connect recipient");
    relay.advertise(&mut recipient, "pi/expiry-recipient").await;
    relay.disconnect(recipient).await;
    relay
        .wait_until_offline(&tenant, &recipient_id.device)
        .await;

    assert_eq!(
        relay
            .send(
                &mut sender,
                "before-expiry-boundary",
                "pi/expiry-recipient",
                "still deliverable before seven days",
            )
            .await
            .expect("queue pre-boundary message")
            .status,
        "queued"
    );
    relay.advance_clock(TTL - BEFORE_MARGIN).await;

    let mut sender = relay
        .connect(&sender_id)
        .await
        .expect("reconnect sender before boundary");
    let mut recipient = relay
        .connect(&recipient_id)
        .await
        .expect("reconnect recipient before boundary");
    relay.advertise(&mut recipient, "pi/expiry-recipient").await;
    assert_eq!(
        relay.receive(&mut recipient, Duration::from_secs(5)).await,
        Some(RelayEvent::Delivery(Delivery {
            message_id: "before-expiry-boundary".into(),
            body: "still deliverable before seven days".into(),
        })),
        "a queued message expired before the seven-day boundary"
    );
    relay
        .acknowledge(&mut recipient, "before-expiry-boundary", "delivered")
        .await
        .expect("finish pre-boundary delivery");
    relay.disconnect(recipient).await;
    relay
        .wait_until_offline(&tenant, &recipient_id.device)
        .await;

    assert_eq!(
        relay
            .send(
                &mut sender,
                "after-expiry-boundary",
                "pi/expiry-recipient",
                "must expire after seven days",
            )
            .await
            .expect("queue post-boundary message")
            .status,
        "queued"
    );
    relay.advance_clock(TTL + Duration::from_secs(1)).await;

    let mut sender = relay
        .connect(&sender_id)
        .await
        .expect("reconnect sender after boundary");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let event = relay.receive(&mut sender, Duration::from_millis(500)).await;
        if event
            == Some(RelayEvent::Receipt(Receipt {
                message_id: "after-expiry-boundary".into(),
                status: "expired".into(),
            }))
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "expiry was not visible to the sender after seven days; last event: {event:?}"
        );
    }

    let mut recipient = relay
        .connect(&recipient_id)
        .await
        .expect("reconnect recipient after boundary");
    relay.advertise(&mut recipient, "pi/expiry-recipient").await;
    assert_eq!(
        relay
            .receive(&mut recipient, Duration::from_millis(500))
            .await,
        None,
        "expired message was dispatched"
    );
}

pub async fn receipt_backfill<R: RelayUnderTest>(relay: &mut R) {
    let tenant = relay.create_tenant().await;
    let sender_id = relay.enroll(&tenant, "receipt-sender").await;
    let recipient_id = relay.enroll(&tenant, "receipt-recipient").await;
    let mut sender = relay.connect(&sender_id).await.expect("connect sender");
    let mut recipient = relay
        .connect(&recipient_id)
        .await
        .expect("connect recipient");
    relay
        .advertise(&mut recipient, "pi/receipt-recipient")
        .await;
    relay.disconnect(recipient).await;
    relay
        .wait_until_offline(&tenant, &recipient_id.device)
        .await;
    relay
        .send(
            &mut sender,
            "receipt-message",
            "pi/receipt-recipient",
            "receipt after reconnect",
        )
        .await
        .expect("queue receipt message");
    relay.disconnect(sender).await;
    relay.wait_until_offline(&tenant, &sender_id.device).await;

    let mut recipient = relay
        .connect(&recipient_id)
        .await
        .expect("reconnect recipient");
    relay
        .advertise(&mut recipient, "pi/receipt-recipient")
        .await;
    assert_eq!(
        relay.receive(&mut recipient, Duration::from_secs(5)).await,
        Some(RelayEvent::Delivery(Delivery {
            message_id: "receipt-message".into(),
            body: "receipt after reconnect".into(),
        }))
    );
    relay
        .acknowledge(&mut recipient, "receipt-message", "delivered")
        .await
        .expect("recipient receipt");

    let mut sender = relay.connect(&sender_id).await.expect("reconnect sender");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let event = relay.receive(&mut sender, Duration::from_millis(500)).await;
        if event
            == Some(RelayEvent::Receipt(Receipt {
                message_id: "receipt-message".into(),
                status: "delivered".into(),
            }))
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "sender did not receive the durable delivered receipt; last event: {event:?}"
        );
    }
}

pub async fn backlog_cap<R: RelayUnderTest>(relay: &mut R) {
    let tenant = relay.create_tenant().await;
    let sender_id = relay.enroll(&tenant, "cap-sender").await;
    let recipient_id = relay.enroll(&tenant, "cap-recipient").await;
    let mut sender = relay.connect(&sender_id).await.expect("connect sender");
    let mut recipient = relay
        .connect(&recipient_id)
        .await
        .expect("connect recipient");
    relay.advertise(&mut recipient, "pi/cap-recipient").await;
    relay.disconnect(recipient).await;
    relay
        .wait_until_offline(&tenant, &recipient_id.device)
        .await;

    for index in 0..1000 {
        let message_id = format!("cap-{index:04}");
        let outcome = relay
            .send(
                &mut sender,
                &message_id,
                "pi/cap-recipient",
                &format!("body-{index:04}"),
            )
            .await
            .unwrap_or_else(|error| panic!("message {index} rejected early: {error:?}"));
        assert_eq!(outcome.message_id, message_id);
        assert_eq!(outcome.status, "queued");
    }
    assert_eq!(
        relay
            .send(
                &mut sender,
                "cap-1000",
                "pi/cap-recipient",
                "must be rejected",
            )
            .await,
        Err(RelayFailure {
            code: "unavailable".into(),
            message: "session message capacity reached".into(),
        })
    );

    let mut recipient = relay
        .connect(&recipient_id)
        .await
        .expect("reconnect capped recipient");
    relay.advertise(&mut recipient, "pi/cap-recipient").await;
    assert_eq!(
        relay.receive(&mut recipient, Duration::from_secs(10)).await,
        Some(RelayEvent::Delivery(Delivery {
            message_id: "cap-0000".into(),
            body: "body-0000".into(),
        })),
        "rejecting the 1001st message must retain the oldest queued entry"
    );
}

pub async fn ordering_and_dedup<R: RelayUnderTest>(relay: &mut R) {
    let tenant = relay.create_tenant().await;
    let sender_id = relay.enroll(&tenant, "order-sender").await;
    let recipient_id = relay.enroll(&tenant, "order-recipient").await;
    let mut sender = relay.connect(&sender_id).await.expect("connect sender");
    let mut recipient = relay
        .connect(&recipient_id)
        .await
        .expect("connect recipient");
    relay.advertise(&mut recipient, "pi/order-recipient").await;
    relay.disconnect(recipient).await;
    relay
        .wait_until_offline(&tenant, &recipient_id.device)
        .await;

    let first = relay
        .send(&mut sender, "order-z-first", "pi/order-recipient", "first")
        .await
        .expect("send first");
    assert_eq!(first.message_id, "order-z-first");
    assert_eq!(first.status, "queued");

    let duplicate = relay
        .send(&mut sender, "order-z-first", "pi/order-recipient", "first")
        .await
        .expect("identical retry is a dedup hit");
    assert_eq!(duplicate.message_id, "order-z-first");
    assert_eq!(duplicate.status, "queued");
    assert_eq!(
        relay
            .send(
                &mut sender,
                "order-z-first",
                "pi/order-recipient",
                "conflicting retry",
            )
            .await,
        Err(RelayFailure {
            code: "invalid_argument".into(),
            message: "invalid message request".into(),
        })
    );

    relay
        .ensure_later_submission_time(&tenant, "order-z-first")
        .await;
    let mut recipient = relay
        .connect(&recipient_id)
        .await
        .expect("reconnect ordered recipient");
    relay.advertise(&mut recipient, "pi/order-recipient").await;
    let second = relay
        .send(
            &mut sender,
            "order-a-second",
            "pi/order-recipient",
            "second",
        )
        .await
        .expect("send second while recipient is online");
    assert_eq!(second.message_id, "order-a-second");
    assert_eq!(
        second.status, "queued",
        "online submission overtook the older undelivered message"
    );
    assert_eq!(
        relay.receive(&mut recipient, Duration::from_secs(5)).await,
        Some(RelayEvent::Delivery(Delivery {
            message_id: "order-z-first".into(),
            body: "first".into(),
        }))
    );
    assert_eq!(
        relay.receive(&mut recipient, Duration::from_secs(5)).await,
        Some(RelayEvent::Delivery(Delivery {
            message_id: "order-a-second".into(),
            body: "second".into(),
        }))
    );
    assert_eq!(
        relay
            .receive(&mut recipient, Duration::from_millis(500))
            .await,
        None,
        "dedup retry produced a third delivery"
    );
}

pub async fn directory_lifecycle<R: RelayUnderTest>(relay: &mut R) {
    let tenant = relay.create_tenant().await;
    let observer_id = relay.enroll(&tenant, "directory-observer").await;
    let target_id = relay.enroll(&tenant, "directory-target").await;
    let mut observer = relay
        .connect(&observer_id)
        .await
        .expect("connect directory observer");
    let mut target = relay
        .connect(&target_id)
        .await
        .expect("connect directory target");

    relay.advertise(&mut target, "pi/directory-old").await;
    assert_eq!(
        relay.list_sessions(&mut observer).await,
        vec!["pi/directory-old".to_owned()]
    );
    relay.advertise(&mut target, "pi/directory-new").await;
    assert_eq!(
        relay.list_sessions(&mut observer).await,
        vec!["pi/directory-new".to_owned()],
        "a new snapshot must upsert the directory and remove stale rows"
    );

    relay.disconnect(target).await;
    relay.wait_until_offline(&tenant, &target_id.device).await;
    assert!(
        relay.list_sessions(&mut observer).await.is_empty(),
        "offline sessions must disappear from the caller-visible directory"
    );
}

pub async fn auth_boundary<R: RelayUnderTest>(relay: &mut R) {
    let unauthenticated = Identity {
        tenant: String::new(),
        device: "unauthenticated".into(),
        credential: String::new(),
    };
    assert_eq!(
        relay.connect(&unauthenticated).await.err(),
        Some(ConnectFailure::Unauthenticated)
    );

    let tenant_a = relay.create_tenant().await;
    let sender_id = relay.enroll(&tenant_a, "auth-sender").await;
    let target_id = relay.enroll(&tenant_a, "auth-target").await;
    let bystander_id = relay.enroll(&tenant_a, "auth-bystander").await;
    let mut sender = relay
        .connect(&sender_id)
        .await
        .expect("connect auth sender");
    let mut target = relay
        .connect(&target_id)
        .await
        .expect("connect auth target");
    let mut bystander = relay
        .connect(&bystander_id)
        .await
        .expect("connect same-tenant bystander");
    relay.advertise(&mut target, "pi/auth-target").await;

    let tenant_b = relay.create_tenant().await;
    let intruder_id = relay.enroll(&tenant_b, "auth-intruder").await;
    let mut intruder = relay
        .connect(&intruder_id)
        .await
        .expect("connect wrong-tenant client");
    assert!(
        !relay
            .list_sessions(&mut intruder)
            .await
            .contains(&"pi/auth-target".to_owned()),
        "wrong tenant read a foreign directory row"
    );
    assert_eq!(
        relay
            .send(
                &mut intruder,
                "foreign-enqueue",
                "pi/auth-target",
                "must not enqueue",
            )
            .await,
        Err(RelayFailure {
            code: "not_found".into(),
            message: "unknown session".into(),
        })
    );

    let accepted = relay
        .send(
            &mut sender,
            "auth-message",
            "pi/auth-target",
            "legitimate delivery",
        )
        .await
        .expect("legitimate send");
    assert_eq!(accepted.message_id, "auth-message");
    assert_eq!(accepted.status, "accepted");
    for unauthorized in [&mut intruder, &mut bystander] {
        assert_eq!(
            relay
                .acknowledge(unauthorized, "auth-message", "delivered")
                .await,
            Err(RelayFailure {
                code: "not_found".into(),
                message: "unknown session".into(),
            })
        );
    }
    assert_eq!(
        relay.receive(&mut target, Duration::from_secs(5)).await,
        Some(RelayEvent::Delivery(Delivery {
            message_id: "auth-message".into(),
            body: "legitimate delivery".into(),
        })),
        "unauthorized acknowledgement consumed the legitimate delivery"
    );
    assert_eq!(
        relay
            .receive(&mut intruder, Duration::from_millis(250))
            .await,
        None,
        "wrong tenant received another tenant's message"
    );
    assert_eq!(
        relay
            .receive(&mut bystander, Duration::from_millis(250))
            .await,
        None,
        "same-tenant bystander received another pair's message"
    );

    relay
        .acknowledge(&mut target, "auth-message", "delivered")
        .await
        .expect("target acknowledges its message");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let event = relay.receive(&mut sender, Duration::from_millis(500)).await;
        if event
            == Some(RelayEvent::Receipt(Receipt {
                message_id: "auth-message".into(),
                status: "delivered".into(),
            }))
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "sender did not receive its receipt; last event: {event:?}"
        );
    }
    assert_eq!(
        relay
            .receive(&mut intruder, Duration::from_millis(250))
            .await,
        None,
        "wrong tenant received another tenant's receipt"
    );
    assert_eq!(
        relay
            .receive(&mut bystander, Duration::from_millis(250))
            .await,
        None,
        "same-tenant bystander received another pair's receipt"
    );
}

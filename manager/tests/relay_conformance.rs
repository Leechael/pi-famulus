#[path = "relay_conformance/go.rs"]
mod go;
#[path = "relay_conformance/suite.rs"]
mod suite;

fn require_opt_in() {
    assert_eq!(
        std::env::var("PI_FAMULUS_RELAY_CONFORMANCE").as_deref(),
        Ok("1"),
        "set PI_FAMULUS_RELAY_CONFORMANCE=1 before running the ignored relay suite"
    );
}

#[tokio::test]
#[ignore = "requires local PostgreSQL and ~/workshop/agent-intercom"]
async fn go_relay_queues_for_offline_recipients() {
    require_opt_in();
    let mut relay = go::GoRelay::start().await;
    suite::queueing(&mut relay).await;
}

#[tokio::test]
#[ignore = "requires local PostgreSQL and ~/workshop/agent-intercom"]
async fn go_relay_expires_queued_messages_after_seven_days() {
    require_opt_in();
    let mut relay = go::GoRelay::start().await;
    suite::expiry(&mut relay).await;
}

#[tokio::test]
#[ignore = "requires local PostgreSQL and ~/workshop/agent-intercom"]
async fn go_relay_backfills_receipts_when_sender_reconnects() {
    require_opt_in();
    let mut relay = go::GoRelay::start().await;
    suite::receipt_backfill(&mut relay).await;
}

#[tokio::test]
#[ignore = "requires local PostgreSQL and ~/workshop/agent-intercom"]
async fn go_relay_rejects_the_1001st_message_without_dropping_oldest() {
    require_opt_in();
    let mut relay = go::GoRelay::start().await;
    suite::backlog_cap(&mut relay).await;
}

#[tokio::test]
#[ignore = "requires local PostgreSQL and ~/workshop/agent-intercom"]
async fn go_relay_preserves_causal_fifo_and_deduplicates_message_ids() {
    require_opt_in();
    let mut relay = go::GoRelay::start().await;
    suite::ordering_and_dedup(&mut relay).await;
}

#[tokio::test]
#[ignore = "requires local PostgreSQL and ~/workshop/agent-intercom"]
async fn go_relay_upserts_lists_and_removes_directory_rows() {
    require_opt_in();
    let mut relay = go::GoRelay::start().await;
    suite::directory_lifecycle(&mut relay).await;
}

#[tokio::test]
#[ignore = "requires local PostgreSQL and ~/workshop/agent-intercom"]
async fn go_adapter_preserves_reference_http_auth_error() {
    require_opt_in();
    let relay = go::GoRelay::start().await;
    assert_eq!(
        relay.unauthenticated_http_failure().await,
        suite::RelayFailure {
            code: "401".into(),
            message: "server upgraded: please upgrade client and run enroll".into(),
        }
    );
}

#[tokio::test]
#[ignore = "requires local PostgreSQL and ~/workshop/agent-intercom"]
async fn go_relay_enforces_authentication_and_tenant_boundaries() {
    require_opt_in();
    let mut relay = go::GoRelay::start().await;
    suite::auth_boundary(&mut relay).await;
}

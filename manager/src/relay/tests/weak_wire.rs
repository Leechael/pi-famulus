//! The relay client over a link with seconds of latency.
use super::Fixture;
use crate::{
    intercom::weak_link,
    relay::client::{Client, DialError},
};
use std::time::Duration;

async fn dial(fixture: &Fixture, one_way: Duration) -> Result<Client, DialError> {
    let link = weak_link::start(fixture.addr, one_way, 0).await;
    let url = reqwest::Url::parse(&format!("wss://{}/relay/v1", link.addr)).unwrap();
    Client::dial(
        &url,
        fixture.pin,
        fixture.mesh.authority.root_spki(),
        &fixture.mesh.device,
        fixture.mesh.credential.as_bytes(),
    )
    .await
}

#[tokio::test]
async fn dial_succeeds_with_one_second_round_trips() {
    let fixture = Fixture::start().await;
    assert!(dial(&fixture, Duration::from_millis(500)).await.is_ok());
}

#[tokio::test]
async fn dial_has_the_fifteen_seconds_the_design_gives_it() {
    let fixture = Fixture::start().await;
    // TLS, upgrade and hello: three round trips of 2.5 s.
    assert!(dial(&fixture, Duration::from_millis(1250)).await.is_ok());
}

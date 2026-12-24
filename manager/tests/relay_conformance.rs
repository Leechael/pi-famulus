#[path = "relay_conformance/rust.rs"]
mod rust;
#[path = "relay_conformance/suite.rs"]
mod suite;

fn require_opt_in() {
    assert_eq!(
        std::env::var("PI_FAMULUS_RELAY_CONFORMANCE").as_deref(),
        Ok("1"),
        "set PI_FAMULUS_RELAY_CONFORMANCE=1 before running the ignored relay suite"
    );
}

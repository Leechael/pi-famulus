// Reuse the spawn guard without hermetic re-exec: Go conformance needs the
// opt-in, host toolchain, and AGENT_INTERCOM_REPO / HOME from its caller.
#[path = "common/command.rs"]
mod common;

mod go {
    // Keep the portable Go reference adapter byte-identical. Its
    // std::process import resolves to this local facade; Child is still
    // std's owned handle, so the adapter's PID and cleanup logic is unchanged.
    mod std {
        pub use ::std::*;

        pub mod process {
            pub use ::std::process::{id, Child, Output, Stdio};
            use ::std::{ffi::OsStr, io, path::Path};

            pub struct Command(::std::process::Command);

            impl Command {
                pub fn new(program: impl AsRef<OsStr>) -> Self {
                    let mut command = crate::common::command(program);
                    if let Some(path) = ::std::env::var_os("PATH") {
                        command.env("PATH", path);
                    } else {
                        command.env_remove("PATH");
                    }
                    Self(command)
                }

                pub fn arg(&mut self, arg: impl AsRef<OsStr>) -> &mut Self {
                    self.0.arg(arg);
                    self
                }

                pub fn args(
                    &mut self,
                    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
                ) -> &mut Self {
                    self.0.args(args);
                    self
                }

                pub fn current_dir(&mut self, dir: impl AsRef<Path>) -> &mut Self {
                    self.0.current_dir(dir);
                    self
                }

                pub fn env(
                    &mut self,
                    key: impl AsRef<OsStr>,
                    value: impl AsRef<OsStr>,
                ) -> &mut Self {
                    self.0.env(key, value);
                    self
                }

                pub fn stdout(&mut self, output: Stdio) -> &mut Self {
                    self.0.stdout(output);
                    self
                }

                pub fn stderr(&mut self, output: Stdio) -> &mut Self {
                    self.0.stderr(output);
                    self
                }

                pub fn spawn(&mut self) -> io::Result<Child> {
                    self.0.spawn()
                }

                pub fn output(&mut self) -> io::Result<Output> {
                    self.0.output()
                }
            }
        }
    }

    include!("relay_conformance/go.rs");
}
#[cfg(feature = "test-clock")]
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

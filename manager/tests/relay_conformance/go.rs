use super::suite::*;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs::{self, File};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};
use uuid::Uuid;

const TARGET_DIR: &str = "target/relay-conformance";

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub struct GoClient {
    socket: Socket,
    pending: VecDeque<RelayEvent>,
}

pub struct GoRelay {
    root: PathBuf,
    database_url: String,
    server_url: String,
    server_binary: PathBuf,
    agent_repo: PathBuf,
    relay: Option<Child>,
    postgres_pid: u32,
}

impl GoRelay {
    pub async fn start() -> Self {
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let target = manifest.join(TARGET_DIR);
        fs::create_dir_all(target.join("runs")).expect("create relay conformance target");
        let root = target
            .join("runs")
            .join(format!("{}-{}", std::process::id(), Uuid::new_v4()));
        fs::create_dir_all(&root).expect("create relay conformance run directory");
        let agent_repo = agent_repo();
        let server_binary = build_server(&manifest, &agent_repo);
        let pgdata = root.join("pgdata");
        let pglog = root.join("postgres.log");
        run_checked(
            Command::new(tool("initdb"))
                .args([
                    "--no-locale",
                    "--encoding=UTF8",
                    "--auth=trust",
                    "--username=postgres",
                    "-D",
                ])
                .arg(&pgdata),
            "initdb",
        );
        let pg_port = free_port();
        let database_url =
            format!("postgresql://postgres@127.0.0.1:{pg_port}/relay_conformance?sslmode=disable");
        let server_port = free_port();
        let server_url = format!("http://127.0.0.1:{server_port}");
        run_checked(
            Command::new(tool("pg_ctl"))
                .args(["start", "-w", "-D"])
                .arg(&pgdata)
                .arg("-l")
                .arg(&pglog)
                .arg("-o")
                .arg(format!(
                    "-h 127.0.0.1 -p {pg_port} -c unix_socket_directories=''"
                )),
            "pg_ctl start",
        );
        // Construct the owner immediately after pg_ctl succeeds so every later
        // failure unwinds through Drop and stops the private cluster.
        let mut relay = Self {
            root,
            database_url,
            server_url,
            server_binary,
            agent_repo,
            relay: None,
            postgres_pid: 0,
        };
        relay.postgres_pid = fs::read_to_string(pgdata.join("postmaster.pid"))
            .expect("read postmaster.pid")
            .lines()
            .next()
            .expect("postmaster.pid has pid")
            .parse()
            .expect("parse postmaster pid");
        fs::write(
            relay.root.join("postgres.pid"),
            format!("{}\n", relay.postgres_pid),
        )
        .expect("record postgres pid");
        run_checked(
            Command::new(tool("createdb")).args([
                "--host",
                "127.0.0.1",
                "--port",
                &pg_port.to_string(),
                "--username",
                "postgres",
                "relay_conformance",
            ]),
            "createdb",
        );
        relay.start_relay().await;
        relay
    }

    fn stop_relay(&mut self) {
        if let Some(mut relay) = self.relay.take() {
            let recorded = fs::read_to_string(self.root.join("relay.pid"))
                .ok()
                .and_then(|v| v.trim().parse::<u32>().ok());
            if recorded != Some(relay.id()) {
                eprintln!("relay conformance: recorded relay PID does not match child");
            }
            let _ = relay.kill();
            let _ = relay.wait();
        }
    }

    async fn start_relay(&mut self) {
        let log = File::options()
            .create(true)
            .append(true)
            .open(self.root.join("relay.log"))
            .expect("open relay log");
        let child = Command::new(&self.server_binary)
            .current_dir(&self.agent_repo)
            .args(["--config"])
            .arg(self.root.join("missing-server.toml"))
            .args(["--database-url", &self.database_url])
            .args(["--listen", self.server_url.trim_start_matches("http://")])
            .args(["--metrics-listen", "127.0.0.1:0", "--plain-http"])
            .stdout(Stdio::from(log.try_clone().expect("clone relay log")))
            .stderr(Stdio::from(log))
            .spawn()
            .expect("start Go relay");
        let pid = child.id();
        self.relay = Some(child);
        fs::write(self.root.join("relay.pid"), format!("{pid}\n")).expect("record relay pid");
        let client = reqwest::Client::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = self
                .relay
                .as_mut()
                .expect("relay child")
                .try_wait()
                .expect("inspect relay")
            {
                panic!(
                    "Go relay exited during startup with {status}; see {}",
                    self.root.join("relay.log").display()
                );
            }
            if let Ok(response) = client
                .get(format!("{}/healthz", self.server_url))
                .send()
                .await
            {
                if response.status().is_success() {
                    break;
                }
            }
            assert!(
                Instant::now() < deadline,
                "Go relay health check timed out; see {}",
                self.root.join("relay.log").display()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn operator_json(&self, args: &[&str]) -> Value {
        let output = Command::new(&self.server_binary)
            .current_dir(&self.agent_repo)
            .args(["--config"])
            .arg(self.root.join("missing-server.toml"))
            .args(["--database-url", &self.database_url, "--json"])
            .args(args)
            .output()
            .expect("run agent-intercom operator command");
        assert_output(output, "agent-intercom operator command")
    }

    fn query_scalar(&self, sql: &str) -> String {
        let output = Command::new(tool("psql"))
            .args([&self.database_url, "-At", "-c", sql])
            .output()
            .expect("run psql");
        String::from_utf8(assert_success(output, "psql").stdout)
            .expect("psql UTF-8")
            .trim()
            .to_owned()
    }

    async fn read_value(client: &mut GoClient, timeout: Duration) -> Option<Value> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let next = tokio::time::timeout_at(deadline, client.socket.next())
                .await
                .ok()??;
            match next {
                Ok(Message::Text(text)) => {
                    let value: Value =
                        serde_json::from_str(text.as_ref()).expect("relay JSON frame");
                    return Some(value);
                }
                Ok(Message::Binary(bytes)) => {
                    let value: Value = serde_json::from_slice(&bytes).expect("relay JSON frame");
                    return Some(value);
                }
                Ok(Message::Ping(payload)) => {
                    client
                        .socket
                        .send(Message::Pong(payload))
                        .await
                        .expect("reply websocket pong");
                }
                Ok(Message::Pong(_)) => {}
                Ok(Message::Close(_)) | Err(_) => return None,
                Ok(_) => {}
            }
        }
    }

    fn event(value: &Value) -> Option<RelayEvent> {
        match value.get("type").and_then(Value::as_str) {
            Some("deliver") => Some(RelayEvent::Delivery(Delivery {
                message_id: field(value, "message_id"),
                body: field(value, "body"),
            })),
            Some("receipt") => Some(RelayEvent::Receipt(Receipt {
                message_id: field(value, "message_id"),
                status: field(value, "status"),
            })),
            _ => None,
        }
    }

    pub async fn unauthenticated_http_failure(&self) -> RelayFailure {
        let request = format!("ws{}/v1/relay", self.server_url.trim_start_matches("http"))
            .into_client_request()
            .expect("websocket request");
        match connect_async(request).await {
            Err(WsError::Http(response)) => RelayFailure {
                code: response.status().as_str().to_owned(),
                message: response
                    .body()
                    .as_ref()
                    .map(|body| String::from_utf8_lossy(body).trim().to_owned())
                    .unwrap_or_default(),
            },
            Ok(_) => panic!("unauthenticated Go relay connection succeeded"),
            Err(err) => panic!("unauthenticated Go relay connection: {err}"),
        }
    }

    async fn barrier(client: &mut GoClient) -> Value {
        let id = Uuid::new_v4().to_string();
        client
            .socket
            .send(Message::Text(
                json!({"type":"list","id":id}).to_string().into(),
            ))
            .await
            .expect("write list barrier");
        loop {
            let value = Self::read_value(client, Duration::from_secs(10))
                .await
                .expect("list barrier response");
            if value.get("type") == Some(&Value::String("list".into()))
                && value.get("id").and_then(Value::as_str) == Some(id.as_str())
            {
                return value;
            }
            if let Some(event) = Self::event(&value) {
                client.pending.push_back(event);
            }
        }
    }
}

impl RelayUnderTest for GoRelay {
    type Client = GoClient;

    async fn create_tenant(&mut self) -> String {
        self.operator_json(&[
            "tenant",
            "create",
            &format!("conformance-{}", Uuid::new_v4()),
        ])["id"]
            .as_str()
            .expect("tenant id")
            .to_owned()
    }

    async fn enroll(&mut self, tenant: &str, device: &str) -> Identity {
        let token = self.operator_json(&[
            "enroll-token",
            "create",
            "--tenant",
            tenant,
            "--uses",
            "1",
            "--note",
            device,
        ])["token"]
            .as_str()
            .expect("enroll token")
            .to_owned();
        let response = reqwest::Client::new()
            .post(format!("{}/v1/enroll", self.server_url))
            .json(&json!({"token":token,"device_id":device,"name":device,"client_version":"relay-conformance"}))
            .send()
            .await
            .expect("enroll request");
        assert_eq!(response.status(), reqwest::StatusCode::CREATED);
        let value: Value = response.json().await.expect("enroll response JSON");
        Identity {
            tenant: field(&value, "tenant_id"),
            device: field(&value, "device_id"),
            credential: field(&value, "credential"),
        }
    }

    async fn connect(&mut self, identity: &Identity) -> Result<Self::Client, ConnectFailure> {
        let mut request = format!("ws{}/v1/relay", self.server_url.trim_start_matches("http"))
            .into_client_request()
            .expect("websocket request");
        request.headers_mut().insert(
            "Authorization",
            format!("Bearer {}", identity.credential)
                .parse()
                .expect("authorization header"),
        );
        let (socket, _) = match connect_async(request).await {
            Ok(pair) => pair,
            Err(WsError::Http(response)) => {
                let failure = RelayFailure {
                    code: response.status().as_str().to_owned(),
                    message: response
                        .body()
                        .as_ref()
                        .map(|body| String::from_utf8_lossy(body).trim().to_owned())
                        .unwrap_or_default(),
                };
                return Err(if response.status().as_u16() == 401 {
                    ConnectFailure::Unauthenticated
                } else {
                    ConnectFailure::Other(failure)
                });
            }
            Err(err) => panic!("connect Go relay: {err}"),
        };
        let mut client = GoClient {
            socket,
            pending: VecDeque::new(),
        };
        client
            .socket
            .send(Message::Text(
                json!({"type":"register","device_id":identity.device,"machine_id":identity.device,"machine_name":identity.device})
                    .to_string()
                    .into(),
            ))
            .await
            .expect("write register");
        let welcome = Self::read_value(&mut client, Duration::from_secs(10))
            .await
            .expect("welcome frame");
        if welcome.get("type").and_then(Value::as_str) == Some("error") {
            let failure = failure(&welcome);
            return Err(if failure.code == "unauthenticated" {
                ConnectFailure::Unauthenticated
            } else {
                ConnectFailure::Other(failure)
            });
        }
        assert_eq!(welcome.get("type").and_then(Value::as_str), Some("welcome"));
        assert_eq!(field(&welcome, "tenant_id"), identity.tenant);
        Ok(client)
    }

    async fn disconnect(&mut self, mut client: Self::Client) {
        let _ = client.socket.close(None).await;
    }

    async fn advertise(&mut self, client: &mut Self::Client, session: &str) {
        client
            .socket
            .send(Message::Text(
                json!({"type":"snapshot","sessions":[{"id":session,"name":session,"harness":"pi"}]})
                    .to_string()
                    .into(),
            ))
            .await
            .expect("write snapshot");
        Self::barrier(client).await;
    }

    async fn wait_until_offline(&mut self, tenant: &str, device: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let tenant = sql_literal(tenant);
        let device = sql_literal(device);
        loop {
            let value = self.query_scalar(&format!(
                "SELECT COALESCE((SELECT NOT online FROM devices WHERE tenant_id={tenant} AND id={device}),false)"
            ));
            if value == "t" {
                return;
            }
            assert!(Instant::now() < deadline, "device did not become offline");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn list_sessions(&mut self, client: &mut Self::Client) -> Vec<String> {
        let value = Self::barrier(client).await;
        let mut sessions = value
            .get("sessions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|session| session.get("id").and_then(Value::as_str))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        sessions.sort();
        sessions
    }

    async fn send(
        &mut self,
        client: &mut Self::Client,
        message_id: &str,
        to: &str,
        body: &str,
    ) -> Result<SendOutcome, RelayFailure> {
        let request_id = Uuid::new_v4().to_string();
        client
            .socket
            .send(Message::Text(
                json!({"type":"send","id":request_id,"message_id":message_id,"to":to,"body":body})
                    .to_string()
                    .into(),
            ))
            .await
            .expect("write send");
        loop {
            let value = Self::read_value(client, Duration::from_secs(10))
                .await
                .expect("send response");
            if value.get("id").and_then(Value::as_str) == Some(request_id.as_str()) {
                match value.get("type").and_then(Value::as_str) {
                    Some("send") => {
                        let outcome = SendOutcome {
                            message_id: field(&value, "message_id"),
                            status: field(&value, "status"),
                        };
                        Self::barrier(client).await;
                        return Ok(outcome);
                    }
                    Some("error") => return Err(failure(&value)),
                    _ => {}
                }
            }
            if let Some(event) = Self::event(&value) {
                client.pending.push_back(event);
            }
        }
    }

    async fn receive(
        &mut self,
        client: &mut Self::Client,
        timeout: Duration,
    ) -> Option<RelayEvent> {
        if let Some(event) = client.pending.pop_front() {
            return Some(event);
        }
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let value = Self::read_value(client, remaining).await?;
            if let Some(event) = Self::event(&value) {
                return Some(event);
            }
        }
    }

    async fn acknowledge(
        &mut self,
        client: &mut Self::Client,
        message_id: &str,
        status: &str,
    ) -> Result<(), RelayFailure> {
        let receipt_id = Uuid::new_v4().to_string();
        let barrier_id = Uuid::new_v4().to_string();
        client
            .socket
            .send(Message::Text(
                json!({"type":"receipt","id":receipt_id,"message_id":message_id,"status":status})
                    .to_string()
                    .into(),
            ))
            .await
            .expect("write receipt");
        client
            .socket
            .send(Message::Text(
                json!({"type":"list","id":barrier_id}).to_string().into(),
            ))
            .await
            .expect("write receipt barrier");
        loop {
            let value = Self::read_value(client, Duration::from_secs(10))
                .await
                .expect("receipt barrier response");
            if value.get("type").and_then(Value::as_str) == Some("error")
                && value.get("id").and_then(Value::as_str) == Some(receipt_id.as_str())
            {
                return Err(failure(&value));
            }
            if value.get("type").and_then(Value::as_str) == Some("list")
                && value.get("id").and_then(Value::as_str) == Some(barrier_id.as_str())
            {
                return Ok(());
            }
            if let Some(event) = Self::event(&value) {
                client.pending.push_back(event);
            }
        }
    }

    async fn ensure_later_submission_time(&mut self, tenant: &str, earlier_message_id: &str) {
        let shifted = self.query_scalar(&format!(
            "WITH shifted AS (UPDATE messages SET created_at=clock_timestamp()-interval '1 hour' WHERE tenant_id={} AND id={} RETURNING 1) SELECT count(*) FROM shifted",
            sql_literal(tenant),
            sql_literal(earlier_message_id)
        ));
        assert_eq!(
            shifted, "1",
            "earlier message timestamp barrier was not installed"
        );
    }

    async fn advance_clock(&mut self, duration: Duration) {
        self.stop_relay();
        let seconds = duration.as_secs_f64();
        self.query_scalar(&format!(
            "WITH updated AS (UPDATE messages SET expires_at=expires_at-({seconds} * interval '1 second') RETURNING 1) SELECT count(*) FROM updated"
        ));
        self.start_relay().await;
    }
}

impl Drop for GoRelay {
    fn drop(&mut self) {
        self.stop_relay();
        let recorded = fs::read_to_string(self.root.join("postgres.pid"))
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok());
        if self.postgres_pid != 0 && recorded != Some(self.postgres_pid) {
            eprintln!("relay conformance: recorded PostgreSQL PID does not match postmaster");
        }
        let stopped = Command::new(tool("pg_ctl"))
            .args(["stop", "-w", "-m", "fast", "-D"])
            .arg(self.root.join("pgdata"))
            .output()
            .is_ok_and(|output| output.status.success());
        if stopped {
            let _ = fs::remove_dir_all(&self.root);
        } else {
            eprintln!(
                "relay conformance: PostgreSQL did not stop cleanly; retaining {}",
                self.root.display()
            );
        }
    }
}

fn build_server(manifest: &Path, repo: &Path) -> PathBuf {
    static SERVER: OnceLock<PathBuf> = OnceLock::new();
    SERVER
        .get_or_init(|| {
            let target = manifest.join(TARGET_DIR);
            let binary = target.join("agent-intercom-server");
            let cache = target.join("go-cache");
            fs::create_dir_all(&cache).expect("create Go cache");
            run_checked(
                Command::new("go")
                    .current_dir(repo)
                    .env("GOCACHE", &cache)
                    .args(["build", "-o"])
                    .arg(&binary)
                    .arg("./cmd/server"),
                "build agent-intercom server",
            );
            binary
        })
        .clone()
}

fn agent_repo() -> PathBuf {
    if let Some(path) = std::env::var_os("AGENT_INTERCOM_REPO") {
        return PathBuf::from(path);
    }
    let home = std::env::var_os("HOME").expect("HOME for agent-intercom path");
    PathBuf::from(home).join("workshop/agent-intercom")
}

fn tool(name: &str) -> PathBuf {
    let homebrew = PathBuf::from("/opt/homebrew/bin").join(name);
    if homebrew.exists() {
        homebrew
    } else {
        PathBuf::from(name)
    }
}

fn free_port() -> u16 {
    TcpListener::bind(("127.0.0.1", 0))
        .expect("bind ephemeral port")
        .local_addr()
        .expect("ephemeral local address")
        .port()
}

fn run_checked(command: &mut Command, what: &str) {
    let output = command
        .output()
        .unwrap_or_else(|err| panic!("{what}: {err}"));
    let _ = assert_success(output, what);
}

fn assert_success(output: Output, what: &str) -> Output {
    assert!(
        output.status.success(),
        "{what} failed with {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn assert_output(output: Output, what: &str) -> Value {
    let output = assert_success(output, what);
    serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "{what} returned invalid JSON: {err}\n{}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

fn field(value: &Value, name: &str) -> String {
    value[name]
        .as_str()
        .unwrap_or_else(|| panic!("missing string field {name} in {value}"))
        .to_owned()
}

fn failure(value: &Value) -> RelayFailure {
    RelayFailure {
        code: value
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        message: value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
    }
}

fn sql_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const DEFAULT_MESH_PORT: u16 = 7447;
pub const DEFAULT_MESH_LISTEN: &str = "0.0.0.0:7447";
/// Set by test harnesses (`hermetic.rs` sets it for every test binary and so
/// for the daemons it starts): the mesh listen address of a configuration
/// that names none, in place of [`DEFAULT_MESH_LISTEN`]. With that default a
/// test daemon would bind every interface on the port a live daemon on the
/// machine uses and advertise the machine's addresses on it, and the test's
/// other daemons would then dial the live one. An empty value is ignored:
/// as an address it would mean no listener at all.
pub const MESH_LISTEN_ENV: &str = "PI_FAMULUS_TEST_MESH_LISTEN";

/// The mesh listen address of a configuration that names none.
fn default_mesh_listen() -> &'static str {
    static LISTEN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    LISTEN.get_or_init(|| mesh_listen_or_default(std::env::var(MESH_LISTEN_ENV).ok()))
}

fn mesh_listen_or_default(harness: Option<String>) -> String {
    harness
        .filter(|listen| !listen.is_empty())
        .unwrap_or_else(|| DEFAULT_MESH_LISTEN.into())
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct Config {
    /// The former on/off switch. Accepted so that a config.json written for
    /// it still loads, and its value is never read: messaging is always on,
    /// and neither `true` nor `false` changes another setting (see
    /// [`Config::leftover_enabled`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    pub server: String,
    pub token: String,
    pub name: String,
    pub tls_insecure: bool,
    pub sock: PathBuf,
    pub state_dir: PathBuf,
    pub mcp_listen: String,
    pub mcp_token: String,
    pub mcp_allow_non_loopback: bool,
    pub remote_messages: String,
    pub local_only: bool,
    /// The size of the bridge's former in-memory event log. Accepted so that
    /// a config.json written for it still loads, and never read (see
    /// [`Config::leftover_event_log_size`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_log_size: Option<usize>,
    pub endpoints: Vec<Endpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mesh: Option<MeshConfig>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "relay_section"
    )]
    pub relay: Option<RelaySection>,
}

#[derive(Clone, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum RelaySection {
    Valid(RelayConfig),
    Invalid(serde_json::Value),
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RelayConfig {
    url: String,
    key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transport: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "ohttpRelay"
    )]
    ohttp_relay: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "ohttpGateway"
    )]
    ohttp_gateway: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "ohttpStreaming"
    )]
    ohttp_streaming: Option<String>,
}

impl RelayConfig {
    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn transport(&self) -> &str {
        self.transport.as_deref().unwrap_or("rpk")
    }

    pub fn ohttp_relay(&self) -> Option<&str> {
        self.ohttp_relay.as_deref()
    }

    pub fn ohttp_gateway(&self) -> Option<&str> {
        self.ohttp_gateway.as_deref()
    }

    pub fn ohttp_streaming(&self) -> &str {
        self.ohttp_streaming.as_deref().unwrap_or("auto")
    }

    pub(super) fn endpoint(&self) -> Option<(reqwest::Url, [u8; 32])> {
        if !self.valid() {
            return None;
        }
        Some((
            reqwest::Url::parse(&self.url).ok()?,
            hex_decode(&self.key).ok()?.try_into().ok()?,
        ))
    }

    fn valid_https_url(raw: &str) -> bool {
        reqwest::Url::parse(raw).is_ok_and(|url| {
            url.scheme() == "https"
                && url.host_str().is_some_and(|h| !h.is_empty())
                && url.port_or_known_default().is_some_and(|port| port != 0)
                && url.username().is_empty()
                && url.password().is_none()
                && url.fragment().is_none()
        })
    }

    fn valid(&self) -> bool {
        let transport = self.transport();
        if !matches!(transport, "rpk" | "https" | "ohttp") {
            return false;
        }
        if !matches!(self.ohttp_streaming(), "auto" | "chunked" | "poll") {
            return false;
        }
        if transport == "ohttp" {
            if self
                .ohttp_relay
                .as_deref()
                .is_none_or(|u| !Self::valid_https_url(u))
            {
                return false;
            }
            if self
                .ohttp_gateway
                .as_deref()
                .is_some_and(|u| !Self::valid_https_url(u))
            {
                return false;
            }
        } else if self.ohttp_relay.is_some()
            || self.ohttp_gateway.is_some()
            || self.ohttp_streaming.is_some()
        {
            return false;
        }
        super::mesh::identity::is_fingerprint(&self.key)
            && reqwest::Url::parse(&self.url).is_ok_and(|url| {
                let (scheme_ok, path_ok) = if transport == "ohttp" {
                    (url.scheme() == "https", url.path() == "/relay/v2")
                } else {
                    (url.scheme() == "wss", url.path() == "/relay/v1")
                };
                scheme_ok
                    && url.host_str().is_some()
                    && url.port_or_known_default().is_some_and(|port| port != 0)
                    && url.username().is_empty()
                    && url.password().is_none()
                    && path_ok
                    && url.query().is_none()
                    && url.fragment().is_none()
            })
    }
}

impl std::fmt::Debug for RelaySection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RelaySection(<redacted>)")
    }
}

fn relay_section<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<Option<RelaySection>, D::Error> {
    let value = serde_json::Value::deserialize(de)?;
    if value.is_null() {
        return Ok(None);
    }
    let section = match serde_json::from_value::<RelayConfig>(value.clone()) {
        Ok(config) if value.is_object() && config.valid() => RelaySection::Valid(config),
        _ => RelaySection::Invalid(value),
    };
    Ok(Some(section))
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct MeshConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<MeshPeer>,
    #[serde(default = "default_true", rename = "lanDiscovery")]
    pub lan_discovery: bool,
}

impl Default for MeshConfig {
    fn default() -> Self {
        Self {
            listen: None,
            peers: Vec::new(),
            lan_discovery: true,
        }
    }
}

impl MeshConfig {
    pub fn effective_listen(&self) -> &str {
        match self.listen.as_deref() {
            Some("") | Some("off") => "",
            Some(addr) => addr,
            None => default_mesh_listen(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MeshPeer {
    pub address: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Endpoint {
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub secret: String,
    #[serde(default = "hmac_auth")]
    pub auth: String,
    #[serde(default, rename = "relayPlaintext")]
    pub relay_plaintext: bool,
}
fn hmac_auth() -> String {
    "hmac".into()
}

impl Default for Config {
    fn default() -> Self {
        let home = home();
        #[cfg(not(test))]
        let sock = std::env::var_os("XDG_RUNTIME_DIR")
            .map(|v| PathBuf::from(v).join("pi-famulus/client.sock"))
            .unwrap_or_else(|| {
                #[cfg(unix)]
                let uid = unsafe { libc::getuid() };
                #[cfg(not(unix))]
                let uid = 0;
                std::env::temp_dir().join(format!("pi-famulus-{uid}/client.sock"))
            });
        // The default above is where this machine's own client daemon
        // listens (tests keep TMPDIR); a test's default is in its HOME.
        #[cfg(test)]
        let sock = home.join("pi-famulus/client.sock");
        Self {
            enabled: None,
            server: String::new(),
            token: String::new(),
            name: String::new(),
            tls_insecure: false,
            sock,
            state_dir: home.join(".pi/agent/pi-famulus/messaging"),
            mcp_listen: String::new(),
            mcp_token: String::new(),
            mcp_allow_non_loopback: false,
            remote_messages: "allow".into(),
            local_only: false,
            event_log_size: None,
            endpoints: Vec::new(),
            mesh: None,
            relay: None,
        }
    }
}

pub fn loopback_listen(listen: &str) -> bool {
    if let Ok(address) = listen.parse::<std::net::SocketAddr>() {
        return address.ip().is_loopback();
    }
    listen
        .rsplit_once(':')
        .is_some_and(|(host, _)| host.eq_ignore_ascii_case("localhost"))
}
/// A webhook secret (bearer token or HMAC key) may only travel over TLS,
/// except to this host's own loopback listeners.
pub fn webhook_url_allowed(url: &str, secret: &str) -> Result<(), String> {
    if secret.is_empty() {
        return Ok(());
    }
    let parsed = reqwest::Url::parse(url).map_err(|error| format!("invalid url: {error}"))?;
    let loopback = parsed.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost")
            || host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    });
    if parsed.scheme() == "https" || loopback {
        Ok(())
    } else {
        Err(format!(
            "refusing to send a webhook secret to non-https URL {url}; use https:// or a loopback host"
        ))
    }
}
fn validate_mesh(mesh: &MeshConfig) -> Result<(), String> {
    if let Some(listen) = mesh.listen.as_deref() {
        if !listen.is_empty() && listen != "off" && host_port(listen).is_none() {
            return Err(format!(
                "mesh.listen {listen:?} must be host:port (or \"off\" / \"\")"
            ));
        }
    }
    for (index, peer) in mesh.peers.iter().enumerate() {
        if host_port(&peer.address).is_none_or(|port| port == 0) {
            return Err(format!(
                "mesh.peers[{index}].address must be host:port with a nonzero port"
            ));
        }
        if mesh
            .peers
            .iter()
            .take(index)
            .any(|other| other.address == peer.address)
        {
            return Err(format!("mesh.peers[{index}].address is duplicated"));
        }
        if !peer.key.is_empty() && !valid_peer_key(&peer.key) {
            return Err(format!(
                "mesh.peers[{index}].key must be a 64-character SHA-256 fingerprint or an Ed25519 SPKI hex string"
            ));
        }
    }
    Ok(())
}

fn host_port(value: &str) -> Option<u16> {
    let (host, port) = value.rsplit_once(':')?;
    if !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let port = port.parse().ok()?;
    if value.parse::<std::net::SocketAddr>().is_ok()
        || (!host.is_empty()
            && !host.contains([':', '[', ']', '/', '\\', '@'])
            && !host.contains(|c: char| c.is_whitespace() || c.is_control()))
    {
        Some(port)
    } else {
        None
    }
}

fn valid_peer_key(key: &str) -> bool {
    let Ok(bytes) = hex_decode(key) else {
        return false;
    };
    bytes.len() == 32 || crate::intercom::mesh::identity::raw_from_spki(&bytes).is_some()
}

fn hex_decode(text: &str) -> Result<Vec<u8>, ()> {
    if text.is_empty() || !text.len().is_multiple_of(2) || !text.is_ascii() {
        return Err(());
    }
    if !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(());
    }
    let text = text.to_ascii_lowercase();
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).map_err(|_| ()))
        .collect()
}

/// What `config get|set messaging.enabled` answers.
pub const ENABLED_KEY_REMOVED: &str = "messaging.enabled was removed: messaging is always on. \
     An \"enabled\" key left in config.json is ignored whatever its value; \
     to keep messaging on this machine only, set \"localOnly\": true";

impl Config {
    /// Whether an `enabled` is left in the file. Its value is not read;
    /// `doctor` and the bridge's status report say that the key is ignored.
    pub fn leftover_enabled(&self) -> bool {
        self.enabled.is_some()
    }

    /// Whether an `eventLogSize` is left in the file. The bridge keeps no
    /// event log; `doctor` and the bridge's status report say so.
    pub fn leftover_event_log_size(&self) -> bool {
        self.event_log_size.is_some()
    }

    pub fn effective_mesh_listen(&self) -> &str {
        if self.local_only {
            return "";
        }
        match &self.mesh {
            Some(mesh) => mesh.effective_listen(),
            None => default_mesh_listen(),
        }
    }

    pub fn lan_discovery_enabled(&self) -> bool {
        !self.local_only && self.mesh.as_ref().is_none_or(|mesh| mesh.lan_discovery)
    }

    /// The configured device name, or the hostname when none is set.
    pub fn display_name(&self) -> String {
        if self.name.is_empty() {
            hostname()
        } else {
            self.name.clone()
        }
    }

    /// The name a device gets in a mesh when none is passed to `mesh init`,
    /// `mesh join` or `mesh import-root`: `messaging.name` as written, else
    /// the hostname without one trailing `.local`.
    pub fn default_device_name(&self) -> String {
        if self.name.is_empty() {
            without_dot_local(&hostname()).to_string()
        } else {
            self.name.clone()
        }
    }
}

/// `host` without one trailing `.local`, in whatever case it is written,
/// unless that is all there is.
fn without_dot_local(host: &str) -> &str {
    let split = host.len().saturating_sub(".local".len());
    match host.get(split..) {
        Some(suffix) if split > 0 && suffix.eq_ignore_ascii_case(".local") => &host[..split],
        _ => host,
    }
}

pub fn hostname() -> String {
    // Black-box tests name the host themselves, as they set the clock.
    #[cfg(feature = "test-clock")]
    if let Ok(name) = std::env::var("PI_FAMULUS_TEST_HOSTNAME") {
        return name;
    }
    #[cfg(unix)]
    {
        let mut bytes = [0u8; 256];
        if unsafe { libc::gethostname(bytes.as_mut_ptr().cast(), bytes.len()) } == 0 {
            let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
            return String::from_utf8_lossy(&bytes[..end]).into_owned();
        }
    }
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "localhost".into())
}
/// Every HTTP client starts here (guarded by
/// `every_http_client_starts_at_http_client`). Under test it ignores
/// `HTTP_PROXY` & co.: the servers tests talk to are local, and a proxy in
/// the developer's or the runner's environment must not decide whether they
/// are reached. (Unix test binaries also start without those variables, see
/// `hermetic.rs`; Windows ones do not.)
pub fn http_client() -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder();
    #[cfg(test)]
    let builder = builder.no_proxy();
    builder
}
pub fn home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}
pub fn unified_path(home: &Path) -> PathBuf {
    home.join("config.json")
}
fn read_json(path: &Path) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let value: serde_json::Value = serde_json::from_str(&text)
                .map_err(|e| format!("parse {}: {e}", path.display()))?;
            value
                .as_object()
                .cloned()
                .ok_or_else(|| format!("{} must contain a JSON object", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(serde_json::Map::new()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}
/// Atomically persist the shared JSON file without discarding unrelated
/// Famulus settings. Configuration may contain relay and MCP bearer tokens.
pub fn write_json(
    path: &Path,
    values: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let dir = target.parent().ok_or("config file parent required")?;
    private_dir(dir)?;
    let tmp = dir.join(format!(".config-{}.tmp", uuid::Uuid::new_v4()));
    let mut bytes = serde_json::to_vec_pretty(values).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    private_write(&tmp, &bytes)?;
    if let Err(error) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("write {}: {error}", target.display()));
    }
    Ok(())
}

impl Config {
    pub fn leftover_relay_keys(&self) -> Vec<&'static str> {
        let mut keys = Vec::new();
        if !self.server.is_empty() {
            keys.push("server");
        }
        if !self.token.is_empty() {
            keys.push("token");
        }
        if self.tls_insecure {
            keys.push("tlsInsecure");
        }
        keys
    }

    pub fn load(home: &Path, opts: &super::cli::Options) -> Result<Self, String> {
        let path = unified_path(home);
        let values = read_json(&path)?;
        let mut c = if let Some(messaging) = values.get("messaging") {
            serde_json::from_value(messaging.clone())
                .map_err(|e| format!("parse {} messaging: {e}", path.display()))?
        } else {
            Self::default()
        };
        if c.state_dir == Self::default().state_dir {
            c.state_dir = home.join("messaging");
        }
        if let Some(v) = &opts.sock {
            c.sock = v.clone();
        }
        if c.sock.is_relative() || c.state_dir.is_relative() {
            let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
            if c.sock.is_relative() {
                c.sock = cwd.join(&c.sock);
            }
            if c.state_dir.is_relative() {
                c.state_dir = cwd.join(&c.state_dir);
            }
        }
        c.validate()?;
        Ok(c)
    }
    pub fn validate(&self) -> Result<(), String> {
        if !["allow", "refuse"].contains(&self.remote_messages.as_str()) {
            return Err("remote_messages must be allow or refuse".into());
        }
        if self.sock.as_os_str().is_empty() || self.state_dir.as_os_str().is_empty() {
            return Err("socket and state directory must not be empty".into());
        }
        if !self.mcp_listen.is_empty() && !loopback_listen(&self.mcp_listen) {
            if !self.mcp_allow_non_loopback {
                return Err(format!(
                    "mcp_listen {:?} is not a loopback address; MCP is plain HTTP, so its bearer token \
                     and every message would cross the network unencrypted. Set \
                     mcp_allow_non_loopback = true only on a trusted network or behind a TLS proxy",
                    self.mcp_listen
                ));
            }
            if self.mcp_token.trim().is_empty() {
                return Err(format!(
                    "mcp_listen {:?} is not a loopback address; set mcp_token to expose MCP beyond this host",
                    self.mcp_listen
                ));
            }
        }
        if let Some(mesh) = &self.mesh {
            validate_mesh(mesh)?;
        }
        for endpoint in &self.endpoints {
            if !crate::daemon::valid_session_id(&endpoint.name) {
                return Err(format!(
                    "endpoint name {:?} must be 1-128 letters, digits, '-', '_' or '.'",
                    endpoint.name
                ));
            }
            webhook_url_allowed(&endpoint.url, &endpoint.secret)
                .map_err(|error| format!("endpoint {}: {error}", endpoint.name))?;
        }
        Ok(())
    }
}

pub const MCP_TOKEN_FILE: &str = "mcp-token";
/// The MCP bearer token used when none is configured: generated once, kept
/// owner-only in the state directory, and reused across restarts so client
/// registrations stay valid.
pub fn generated_mcp_token(dir: &Path) -> Result<String, String> {
    private_dir(dir)?;
    let path = dir.join(MCP_TOKEN_FILE);
    if !path.exists() {
        let token = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let tmp = dir.join(format!(".mcp-token-{}", uuid::Uuid::new_v4()));
        private_write(&tmp, token.as_bytes())?;
        let result = std::fs::hard_link(&tmp, &path);
        let _ = std::fs::remove_file(&tmp);
        if let Err(e) = result {
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(e.to_string());
            }
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        if !m.is_file() || m.uid() != unsafe { libc::getuid() } || m.mode() & 0o077 != 0 {
            return Err(format!(
                "{} must be a regular file owned by this user with mode 0600",
                path.display()
            ));
        }
    }
    let token = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let token = token.trim();
    if token.len() < 32 {
        return Err(format!("{} holds no usable token", path.display()));
    }
    Ok(token.into())
}
pub(crate) fn private_dir(path: &Path) -> Result<(), String> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).map_err(|error| error.to_string())
}
pub(crate) fn private_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
        .and_then(|mut f| f.write_all(bytes))
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_null_relay_is_unset() {
        let config: Config = serde_json::from_value(serde_json::json!({"relay": null})).unwrap();
        assert!(config.relay.is_none());
        assert!(serde_json::to_value(config).unwrap().get("relay").is_none());
    }

    #[test]
    fn unknown_config_keys_are_rejected_instead_of_ignored() {
        let error = toml::from_str::<Config>("mcp_tokne = 'typo'\n").unwrap_err();
        assert!(error.to_string().contains("mcp_tokne"), "{error}");
        let error = toml::from_str::<Config>(
            "[[endpoints]]\nname = 'hook'\nurl = 'https://x'\nsecrte = 's'\n",
        )
        .unwrap_err();
        assert!(error.to_string().contains("secrte"), "{error}");
        let parsed: Config = toml::from_str(
            "localOnly = true\nmcpListen = ''\n[[endpoints]]\nname = 'hook'\nurl = 'https://x'\n",
        )
        .unwrap();
        assert_eq!(parsed.endpoints[0].auth, "hmac");
        assert!(!parsed.endpoints[0].relay_plaintext);
        let opts_in: Endpoint = serde_json::from_value(serde_json::json!({
            "name":"hook","url":"https://x","relayPlaintext":true
        }))
        .unwrap();
        assert!(opts_in.relay_plaintext);
        let wire = serde_json::to_value(Config::default()).unwrap();
        assert_eq!(
            serde_json::from_value::<Config>(wire).unwrap(),
            Config::default()
        );
    }

    #[test]
    fn an_unset_name_displays_as_the_hostname() {
        let mut config = Config::default();
        assert_eq!(config.display_name(), hostname());
        assert!(!config.display_name().is_empty());
        config.name = "workstation".into();
        assert_eq!(config.display_name(), "workstation");
    }

    #[test]
    fn a_default_device_name_is_the_hostname_without_one_trailing_dot_local() {
        for (host, name) in [
            ("Cube.local", "Cube"),
            ("leaf.LOCAL", "leaf"),
            ("nas.local.local", "nas.local"),
            ("minis", "minis"),
            ("local", "local"),
            (".local", ".local"),
            ("", ""),
        ] {
            assert_eq!(without_dot_local(host), name, "host {host:?}");
        }
        let mut config = Config::default();
        assert_eq!(config.default_device_name(), without_dot_local(&hostname()));
        config.name = "Desk.local".into();
        assert_eq!(config.default_device_name(), "Desk.local");
    }

    #[test]
    fn messaging_is_loaded_from_the_shared_json_file() {
        let home = std::env::temp_dir().join(format!("famulus-config-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("config.json"),
            "{\"foregroundBudgetMs\":1234,\"messaging\":{\"name\":\"workstation\",\"localOnly\":true,\"mcpListen\":\"127.0.0.1:9\",\"endpoints\":[{\"name\":\"hook\",\"url\":\"https://example.test/hook\"}]}}\n",
        )
        .unwrap();
        let loaded = Config::load(&home, &super::super::cli::Options::without_overrides()).unwrap();
        assert_eq!(loaded.name, "workstation");
        assert!(loaded.local_only);
        assert_eq!(loaded.mcp_listen, "127.0.0.1:9");
        assert_eq!(loaded.endpoints.len(), 1);
        assert_eq!(loaded.state_dir, home.join("messaging"));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn non_loopback_mcp_listen_requires_an_explicit_opt_in_and_a_token() {
        let config = |listen: &str, token: &str, allow: bool| Config {
            mcp_listen: listen.into(),
            mcp_token: token.into(),
            mcp_allow_non_loopback: allow,
            ..Config::default()
        };
        for listen in [
            "0.0.0.0:18790",
            "[::]:18790",
            "192.0.2.1:0",
            "example.com:80",
        ] {
            let error = config(listen, "secret", false).validate().unwrap_err();
            assert!(
                error.contains("mcp_allow_non_loopback"),
                "{listen}: {error}"
            );
            assert!(error.contains("unencrypted"), "{listen}: {error}");
            let error = config(listen, "", true).validate().unwrap_err();
            assert!(error.contains("mcp_token"), "{listen}: {error}");
            assert!(config(listen, "  ", true).validate().is_err(), "{listen}");
            assert!(
                config(listen, "secret", true).validate().is_ok(),
                "{listen}"
            );
        }
        for listen in [
            "",
            "127.0.0.1:0",
            "127.1.2.3:9",
            "[::1]:18790",
            "localhost:18790",
        ] {
            assert!(config(listen, "", false).validate().is_ok(), "{listen}");
        }
        let parsed: Config = toml::from_str("mcpAllowNonLoopback = true\n").unwrap();
        assert!(parsed.mcp_allow_non_loopback);
    }

    #[test]
    fn webhook_secrets_require_https_except_on_loopback() {
        let config = |url: &str, secret: &str| Config {
            endpoints: vec![Endpoint {
                name: "hook".into(),
                url: url.into(),
                secret: secret.into(),
                auth: "bearer".into(),
                relay_plaintext: false,
            }],
            ..Config::default()
        };
        for url in [
            "http://hooks.example.com/x",
            "http://192.0.2.1/x",
            "ftp://x/y",
        ] {
            let error = config(url, "s").validate().unwrap_err();
            assert!(error.contains("non-https"), "{url}: {error}");
            assert!(config(url, "").validate().is_ok(), "{url} without a secret");
        }
        for url in [
            "https://hooks.example.com/x",
            "http://127.0.0.1:9/x",
            "http://127.9.9.9/x",
            "http://[::1]:9/x",
            "http://LOCALHOST:9/x",
        ] {
            assert!(config(url, "s").validate().is_ok(), "{url}");
        }
        assert!(webhook_url_allowed("http://localhost.evil.test/", "s").is_err());
    }

    #[test]
    fn endpoint_names_must_be_valid_reply_origins() {
        let config = |name: &str| Config {
            endpoints: vec![Endpoint {
                name: name.into(),
                url: "https://hooks.example.com/x".into(),
                secret: String::new(),
                auth: "bearer".into(),
                relay_plaintext: false,
            }],
            ..Config::default()
        };
        for name in ["my hook", "a/b", "", "hook\n"] {
            assert!(config(name).validate().is_err(), "{name:?}");
        }
        assert!(config("hook-1.prod_x").validate().is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn generated_mcp_token_is_private_random_and_stable() {
        use std::os::unix::fs::PermissionsExt;
        let root =
            std::env::temp_dir().join(format!("intercom-mcp-token-{}", uuid::Uuid::new_v4()));
        let dir = root.join("state");
        let first = generated_mcp_token(&dir).unwrap();
        assert_eq!(first.len(), 64);
        assert_eq!(generated_mcp_token(&dir).unwrap(), first);
        let path = dir.join(MCP_TOKEN_FILE);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let other = generated_mcp_token(&root.join("other")).unwrap();
        assert_ne!(other, first);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let error = generated_mcp_token(&dir).unwrap_err();
        assert!(error.contains("0600"), "{error}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn every_http_client_starts_at_http_client() {
        fn scan(dir: &std::path::Path, hits: &mut Vec<String>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    scan(&p, hits);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    let text = std::fs::read_to_string(&p).unwrap();
                    for (i, line) in text.lines().enumerate() {
                        let line = line.trim();
                        let allowed = p.ends_with("intercom/config.rs")
                            && line == concat!("let builder = reqwest::Client", "::builder();");
                        let client = [
                            concat!("reqwest::Client", "::builder("),
                            concat!("reqwest::Client", "::new("),
                            concat!("ClientBuilder", "::new("),
                        ]
                        .iter()
                        .any(|needle| line.contains(needle));
                        if client && !allowed {
                            hits.push(format!("{}:{}: {}", p.display(), i + 1, line));
                        }
                    }
                }
            }
        }
        let mut hits = Vec::new();
        scan(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut hits,
        );
        assert!(
            hits.is_empty(),
            "build HTTP clients with intercom::config::http_client:\n{}",
            hits.join("\n")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_http_clients_ignore_proxy_variables() {
        // The test process has no proxy variables (hermetic.rs), so the
        // check runs in a child that has them and skips the re-exec, as a
        // Windows test binary would.
        const CHILD: &str = "PI_FAMULUS_TEST_PROXY_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let direct = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/", direct.local_addr().unwrap());
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let (mut stream, _) = direct.accept().await.unwrap();
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let reply =
                    b"HTTP/1.1 200 OK\r\ncontent-length: 6\r\nconnection: close\r\n\r\ndirect";
                stream.write_all(reply).await.unwrap();
            });
            let response = http_client().build().unwrap().get(&url).send().await;
            let body = response.unwrap().text().await.unwrap();
            assert_eq!(body, "direct");
            return;
        }
        // Port 9 refuses connections: a client that took the proxy fails.
        let proxy = "http://127.0.0.1:9";
        let output = crate::sys::command_std(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "intercom::config::tests::test_http_clients_ignore_proxy_variables",
            ])
            .env(CHILD, "1")
            .env(crate::hermetic::MARKER_ENV, "1")
            .envs(
                [
                    "HTTP_PROXY",
                    "HTTPS_PROXY",
                    "ALL_PROXY",
                    "http_proxy",
                    "https_proxy",
                    "all_proxy",
                ]
                .map(|k| (k, proxy)),
            )
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("1 passed"),
            "the child ran no test:\n{stdout}"
        );
        assert!(
            output.status.success(),
            "an HTTP client under test went through the environment's proxy:\n{}\n{}",
            stdout,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn reviewed_config_detects_explicit_legacy_server_even_at_its_old_default() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "server": "https://127.0.0.1:8443",
            "token": "legacy",
            "tlsInsecure": true
        }))
        .unwrap();
        assert_eq!(
            config.leftover_relay_keys(),
            ["server", "token", "tlsInsecure"]
        );
        assert!(Config::default().leftover_relay_keys().is_empty());
    }

    #[test]
    fn reviewed_config_requires_numeric_ports_and_brackets_around_ipv6() {
        for address in [
            "::1",
            "2001:db8::1",
            "https://host:7443",
            "has space:7443",
            "host:+7443",
            "[host]:7443",
            "host:65536",
        ] {
            let listen: Config = serde_json::from_value(serde_json::json!({
                "mesh": {"listen": address}
            }))
            .unwrap();
            assert!(
                listen.validate().unwrap_err().contains("mesh.listen"),
                "{address}"
            );
            let peer: Config = serde_json::from_value(serde_json::json!({
                "mesh": {"peers": [{"address": address}]}
            }))
            .unwrap();
            assert!(
                peer.validate()
                    .unwrap_err()
                    .contains("mesh.peers[0].address"),
                "{address}"
            );
        }
        for (listen, peer) in [
            ("", "router.lan:7443"),
            ("localhost:0", "127.0.0.1:7443"),
            ("[::1]:0", "[::1]:7443"),
        ] {
            let config: Config = serde_json::from_value(serde_json::json!({
                "mesh": {"listen": listen, "peers": [{"address": peer}]}
            }))
            .unwrap();
            assert!(config.validate().is_ok(), "{listen}, {peer}");
        }
        let peer_zero: Config = serde_json::from_value(serde_json::json!({
            "mesh": {"peers": [{"address": "[::1]:0"}]}
        }))
        .unwrap();
        assert!(peer_zero
            .validate()
            .unwrap_err()
            .contains("mesh.peers[0].address"));
    }

    #[test]
    fn mesh_unknown_keys_and_invalid_fields_are_named() {
        let error = serde_json::from_value::<Config>(serde_json::json!({
            "mesh": { "listen": "127.0.0.1:9", "unknown": true }
        }))
        .unwrap_err();
        assert!(error.to_string().contains("unknown"), "{error}");

        let mut config = Config {
            mesh: Some(MeshConfig {
                listen: Some("not-an-address".into()),
                ..MeshConfig::default()
            }),
            ..Config::default()
        };
        let error = config.validate().unwrap_err();
        assert!(error.contains("mesh.listen"), "{error}");

        config.mesh = Some(MeshConfig {
            listen: Some("127.0.0.1:7443".into()),
            peers: vec![MeshPeer {
                address: String::new(),
                key: String::new(),
            }],
            ..MeshConfig::default()
        });
        let error = config.validate().unwrap_err();
        assert!(error.contains("mesh.peers[0].address"), "{error}");

        config.mesh = Some(MeshConfig {
            listen: Some(String::new()),
            peers: vec![MeshPeer {
                address: "192.0.2.1:9".into(),
                key: "zz".into(),
            }],
            ..MeshConfig::default()
        });
        let error = config.validate().unwrap_err();
        assert!(error.contains("mesh.peers[0].key"), "{error}");

        config.mesh = Some(MeshConfig {
            listen: Some("127.0.0.1:7443".into()),
            peers: vec![MeshPeer {
                address: "192.0.2.1:9".into(),
                key: String::new(),
            }],
            ..MeshConfig::default()
        });
        assert!(config.validate().is_ok());
        assert!(Config::default().mesh.is_none());
    }

    #[test]
    fn mesh_peer_keys_are_strict_hex_and_addresses_are_unique_host_ports() {
        let error = serde_json::from_value::<MeshPeer>(serde_json::json!({
            "address": "192.0.2.1:9",
            "extra": true
        }))
        .unwrap_err();
        assert!(error.to_string().contains("extra"), "{error}");
        assert!(hex_decode("+0").is_err());
        assert!(hex_decode("éé").is_err());
        assert!(hex_decode("AB").is_ok());
        let long_key = "aa".repeat(33);
        let short_key = "a".repeat(63);
        for key in [long_key.as_str(), short_key.as_str()] {
            let config = Config {
                mesh: Some(MeshConfig {
                    listen: Some(String::new()),
                    peers: vec![MeshPeer {
                        address: "host:9".into(),
                        key: key.into(),
                    }],
                    ..MeshConfig::default()
                }),
                ..Config::default()
            };
            let error = config.validate().unwrap_err();
            assert!(error.contains("mesh.peers[0].key"), "{key}: {error}");
        }
        let mut config = Config {
            mesh: Some(MeshConfig {
                listen: Some(String::new()),
                peers: vec![
                    MeshPeer {
                        address: "host:9".into(),
                        key: String::new(),
                    },
                    MeshPeer {
                        address: "host:9".into(),
                        key: String::new(),
                    },
                ],
                ..MeshConfig::default()
            }),
            ..Config::default()
        };
        let error = config.validate().unwrap_err();
        assert!(error.contains("duplicated"), "{error}");
        config.mesh.as_mut().unwrap().peers[1].address = "host".into();
        let error = config.validate().unwrap_err();
        assert!(error.contains("host:port"), "{error}");
    }

    #[test]
    fn an_enabled_key_is_accepted_and_reported_as_leftover() {
        for (value, leftover) in [
            (serde_json::json!({}), false),
            (serde_json::json!({"enabled": null}), false),
            (serde_json::json!({"enabled": true}), true),
            (serde_json::json!({"enabled": false}), true),
        ] {
            let config: Config = serde_json::from_value(value.clone())
                .unwrap_or_else(|error| panic!("{value}: {error}"));
            assert_eq!(config.leftover_enabled(), leftover, "{value}");
            // Leftover relay keys are a separate list.
            assert!(config.leftover_relay_keys().is_empty(), "{value}");
        }
        assert!(!Config::default().leftover_enabled());
    }

    #[test]
    fn an_event_log_size_is_accepted_and_reported_as_leftover() {
        let config: Config =
            serde_json::from_value(serde_json::json!({"eventLogSize": 4096})).unwrap();
        assert!(config.leftover_event_log_size());
        assert!(!config.leftover_enabled());
        assert!(config.leftover_relay_keys().is_empty());
        assert!(!Config::default().leftover_event_log_size());
        let written = serde_json::to_value(Config::default()).unwrap();
        assert!(written.get("eventLogSize").is_none(), "{written}");
        // `null` is an unset key, as it is for `enabled` and `relay`: there
        // is no value to call ignored.
        let unset: Config =
            serde_json::from_value(serde_json::json!({"eventLogSize": null, "enabled": null}))
                .unwrap();
        assert!(!unset.leftover_event_log_size());
        assert!(!unset.leftover_enabled());
        // What never was a size is still refused.
        for value in [
            serde_json::json!("big"),
            serde_json::json!(-1),
            serde_json::json!(1.5),
        ] {
            let error =
                serde_json::from_value::<Config>(serde_json::json!({"eventLogSize": value}))
                    .unwrap_err();
            assert!(error.to_string().contains("invalid"), "{value}: {error}");
        }
    }

    #[test]
    fn a_leftover_enabled_key_loads_without_changing_local_only() {
        let opts = crate::intercom::cli::Options::without_overrides();
        for (messaging, local_only) in [
            (serde_json::json!({}), false),
            (serde_json::json!({"enabled": false}), false),
            (serde_json::json!({"enabled": true}), false),
            (serde_json::json!({"enabled": null}), false),
            (
                serde_json::json!({"enabled": false, "localOnly": false}),
                false,
            ),
            // `localOnly` is the setting, whatever `enabled` says beside it.
            (
                serde_json::json!({"enabled": false, "localOnly": true}),
                true,
            ),
            (
                serde_json::json!({"enabled": true, "localOnly": true}),
                true,
            ),
        ] {
            let dir = crate::relay::tests::TempDir::new();
            std::fs::write(
                dir.0.join("config.json"),
                serde_json::json!({ "messaging": messaging }).to_string(),
            )
            .unwrap();
            let config = Config::load(&dir.0, &opts).unwrap();
            assert_eq!(config.local_only, local_only, "{messaging}");
            assert_eq!(
                config.effective_mesh_listen().is_empty(),
                local_only,
                "{messaging}"
            );
        }
    }

    #[test]
    fn mesh_listen_defaults_to_7447_and_can_be_turned_off() {
        assert_eq!(mesh_listen_or_default(None), "0.0.0.0:7447");
        assert_eq!(
            mesh_listen_or_default(Some("127.0.0.1:0".into())),
            "127.0.0.1:0"
        );
        // An empty value names no address. Taken as one, it would turn the
        // listener off, as an empty `mesh.listen` does.
        assert_eq!(mesh_listen_or_default(Some(String::new())), "0.0.0.0:7447");
        assert_eq!(MESH_LISTEN_ENV, crate::hermetic::MESH_LISTEN_ENV);
        let mut cfg = Config::default();
        // Unix test binaries start in the environment `hermetic.rs` builds,
        // which names a loopback address. Windows ones keep the host's.
        if cfg!(unix) {
            assert_eq!(
                mesh_listen_or_default(std::env::var(MESH_LISTEN_ENV).ok()),
                crate::hermetic::MESH_LISTEN
            );
            assert_eq!(cfg.effective_mesh_listen(), crate::hermetic::MESH_LISTEN);
        }
        cfg.mesh = Some(MeshConfig::default());
        assert_eq!(cfg.effective_mesh_listen(), default_mesh_listen());

        cfg.mesh = Some(MeshConfig {
            listen: Some("off".into()),
            ..MeshConfig::default()
        });
        assert_eq!(cfg.effective_mesh_listen(), "");
    }
}

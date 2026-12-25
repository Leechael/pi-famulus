//! The `pi-famulus` command-line contract, declared with usage-rs.

use std::path::PathBuf;

use crate::VERSION;

/// Process management daemon for pi-famulus.
// usage-rs emits a literal spec version; runtime `VERSION` also carries the git SHA.
#[derive(usage::Cli)]
#[usage(
    bin = "pi-famulus",
    version = VERSION,
    version_spec = "0.1.0",
    about = "Process management daemon for pi-famulus",
    unknown_flags = "error",
    args_override_self = false,
    completion
)]
pub struct Cli {
    /// Base directory (`--home` > `PI_FAMULUS_HOME` > `~/.pi/agent/pi-famulus`).
    #[usage(long, global, display_order = 1)]
    pub home: Option<PathBuf>,
    /// Never page output (else `PI_FAMULUS_PAGER` / `PAGER` / `less -FRX` on a TTY).
    #[usage(long, global, display_order = 2)]
    pub no_pager: bool,
    /// Override the messaging bridge Unix socket path.
    #[usage(long, global, hide)]
    pub sock: Option<PathBuf>,
    #[usage(subcommand)]
    pub cmd: Sub,
}

#[derive(usage::Subcommands)]
pub enum RelayRootAction {
    /// List enrolled mesh roots.
    #[usage(alias = "ls")]
    List {
        /// Relay data directory (default `<home>/relay`).
        #[usage(long)]
        dir: Option<PathBuf>,
    },
    /// Enroll a mesh root public key (file path, `pi-mesh-root-pub-v1...`, or `local`).
    Add {
        spec: String,
        /// Optional tenant name (default: root fingerprint).
        #[usage(long)]
        tenant: Option<String>,
        /// Relay data directory (default `<home>/relay`).
        #[usage(long)]
        dir: Option<PathBuf>,
    },
    /// Remove an enrolled mesh root by fingerprint prefix or tenant.
    Rm {
        target: String,
        /// Relay data directory (default `<home>/relay`).
        #[usage(long)]
        dir: Option<PathBuf>,
    },
}

#[derive(usage::Subcommands)]
pub enum RelayAction {
    /// Run a standalone pinned-TLS relay (zero-config by default; does not start the manager).
    Serve {
        /// Optional relay JSON configuration file (overrides zero-config defaults).
        #[usage(long)]
        config: Option<PathBuf>,
        /// Relay data directory (default `<home>/relay`).
        #[usage(long)]
        dir: Option<PathBuf>,
        /// Listen address (default `0.0.0.0:7443`).
        #[usage(long)]
        bind: Option<String>,
        /// Enroll mesh root(s) on startup (`pi-mesh-root-pub-v1...`, DER file, or `local`).
        #[usage(long = "root")]
        roots: Vec<String>,
        /// Allow plaintext webhook endpoints over the relay.
        #[usage(long = "plaintext-endpoints")]
        plaintext_endpoints: bool,
        /// Listener mode: `rpk` (default), `proxy`, or `dual`.
        #[usage(long)]
        transport: Option<String>,
        /// Plain HTTP/WS bind for proxy/dual (default `127.0.0.1:7444`).
        #[usage(long = "http-bind")]
        http_bind: Option<String>,
        /// Permit proxy HTTP bind on a non-loopback address.
        #[usage(long = "allow-non-loopback-http")]
        allow_non_loopback_http: bool,
        /// Enable the origin OHTTP gateway (`/.well-known/ohttp-gateway` and `/ohttp`).
        #[usage(long = "ohttp-gateway")]
        ohttp_gateway: bool,
    },
    /// Initialize relay keys and directory without starting the listener.
    Init {
        /// Relay data directory (default `<home>/relay`).
        #[usage(long)]
        dir: Option<PathBuf>,
        /// Default listen address to record (default `0.0.0.0:7443`).
        #[usage(long)]
        bind: Option<String>,
        /// Enroll mesh root(s) (`pi-mesh-root-pub-v1...`, DER file, or `local`).
        #[usage(long = "root")]
        roots: Vec<String>,
    },
    /// Manage enrolled mesh roots for the zero-config relay.
    Root {
        #[usage(subcommand)]
        action: RelayRootAction,
    },
    /// Show relay SPKI pin, enrolled roots, and client connect command.
    Info {
        /// Relay data directory (default `<home>/relay`).
        #[usage(long)]
        dir: Option<PathBuf>,
        /// Machine-readable JSON on stdout.
        #[usage(long)]
        json: bool,
    },
}

#[derive(usage::Subcommands)]
pub enum ConfigAction {
    /// Read a setting.
    Get { key: String },
    /// Persist and immediately apply a setting.
    Set { key: String, value: String },
}

impl Sub {
    /// Listings and dumps a person reads; not a follow, not an action.
    pub fn pages(&self) -> bool {
        match self {
            Sub::Sessions { .. } | Sub::List { .. } | Sub::Show { .. } | Sub::Stats { .. } => true,
            Sub::Top { json, once, .. } => !crate::top::wants_interactive(*json, *once),
            Sub::Agent { follow, .. } | Sub::Events { follow, .. } | Sub::Log { follow, .. } => {
                !follow
            }
            _ => false,
        }
    }

    /// Whether the command talks to the messaging bridge over its client
    /// socket, the one `--sock` names. `status` does for the bridge's own
    /// report only. Of `service`, `status` asks the bridge and `install`
    /// refuses a socket other than the one the launch agent will bind; the
    /// other actions act on the configured socket whatever the flag says.
    pub fn talks_to_bridge(&self) -> bool {
        use crate::intercom::cli::ServiceCommand;
        match self {
            Sub::Agents { .. }
            | Sub::Send { .. }
            | Sub::NotifyIdle { .. }
            | Sub::IdleStatus { .. }
            | Sub::Session { .. }
            | Sub::Workspace { .. }
            | Sub::Message { .. } => true,
            Sub::Service { action } => {
                matches!(action, ServiceCommand::Status | ServiceCommand::Install)
            }
            Sub::Status { machine, tools, .. } => *tools || machine.is_some(),
            _ => false,
        }
    }
}

/// What `--sock` is answered with on a command that does not talk to the
/// bridge, where the flag would change nothing.
pub const SOCK_UNUSED: &str = "--sock has no effect on this command; the commands that talk to \
    the messaging bridge take it: agents, send, notify-idle, idle-status, session, workspace, \
    message, service status, service install, status --tools, status --machine";

// Help sections follow docs/cli.md. `completion` stays with the built-in
// `help` under Commands: a heading equal to that default title would merge
// into it, and the ungrouped section is always rendered first.
// usage flatten requires CommandArgs, which is not implemented for Box<T>.
#[allow(clippy::large_enum_variant)]
#[derive(usage::Subcommands)]
pub enum Sub {
    /// Local mesh identity, invites, peers, and status.
    #[usage(display_order = 148, help_heading = "Network")]
    Mesh {
        #[usage(subcommand)]
        action: crate::intercom::cli::MeshCommand,
    },
    /// External device messaging relay.
    #[usage(display_order = 149, help_heading = "Network")]
    Relay {
        #[usage(subcommand)]
        action: RelayAction,
    },
    /// Reachable local and remote agent sessions.
    #[usage(display_order = 150, help_heading = "Agents")]
    Agents {
        query: Option<String>,
        #[usage(long)]
        json: bool,
        #[usage(long)]
        offline: bool,
        #[usage(long)]
        harness: Option<String>,
        /// Only sessions on the named machine. Case and a trailing `.local` are ignored.
        #[usage(long)]
        machine: Option<String>,
        #[usage(long)]
        cwd: Option<String>,
    },
    /// Send a message to a local or remote agent session.
    #[usage(display_order = 151, help_heading = "Agents")]
    Send {
        to: String,
        message: Vec<String>,
        #[usage(long)]
        reply_to: Option<String>,
    },
    /// Subscribe to a session's idle transition.
    #[usage(display_order = 152, help_heading = "Agents")]
    NotifyIdle {
        to: String,
        #[usage(long = "from")]
        from: Option<String>,
    },
    /// Check an idle-notification subscription status.
    #[usage(display_order = 153, help_heading = "Agents")]
    IdleStatus { subscription_id: String },
    /// Manage published sessions and Herdr agent panes.
    #[usage(display_order = 154, help_heading = "Agents")]
    Session {
        #[usage(subcommand)]
        action: crate::intercom::cli::SessionCommand,
    },
    /// Manage Herdr workspaces.
    #[usage(display_order = 155, help_heading = "Agents")]
    Workspace {
        #[usage(subcommand)]
        action: crate::intercom::cli::WorkspaceCommand,
    },
    /// Codex integration hook and setup.
    #[usage(display_order = 156, help_heading = "Agents")]
    Codex {
        #[usage(subcommand)]
        action: crate::intercom::cli::CodexCommand,
    },
    /// Latest delivery status of a message sent from this machine, by id.
    #[usage(display_order = 157, help_heading = "Agents")]
    Message { id: String },
    /// Read or update runtime daemon configuration (`max-load`, `load-policy`, `mesh.listen`, `relay.url`, ...).
    #[usage(display_order = 165, help_heading = "Daemon")]
    Config {
        #[usage(subcommand)]
        action: ConfigAction,
    },
    /// Manage the background system service (launchd / systemd).
    #[usage(display_order = 166, help_heading = "Daemon")]
    Service {
        #[usage(subcommand)]
        action: crate::intercom::cli::ServiceCommand,
    },
    /// Hot-reload mesh and relay configuration in the running daemon.
    #[usage(display_order = 167, help_heading = "Daemon")]
    Reload,
    /// Version, protocol, uptime, sessions, task and agent counts.
    ///
    /// Never starts the daemon ("pi-famulus is not running", exit 1).
    #[usage(display_order = 10, help_heading = "Inspection")]
    Status {
        /// Machine-readable JSON on stdout.
        #[usage(long)]
        json: bool,
        /// Query a remote machine's status report.
        #[usage(long)]
        machine: Option<String>,
        /// Show tool-probe and messaging bridge status report.
        #[usage(long)]
        tools: bool,
    },
    /// Connected pi sessions (and gone ones that still run work).
    ///
    /// Gone sessions' records are kept for `goneSessionRetention` (config.json,
    /// default 24h) and stay reachable via show/agent/events.
    #[usage(display_order = 20, help_heading = "Inspection")]
    Sessions {
        /// Machine-readable JSON on stdout.
        #[usage(long)]
        json: bool,
    },
    /// Running tasks and agents, newest first. Alias: `ls`.
    ///
    /// `--all` adds finished work of connected sessions after the running
    /// group. An agent's time is its last transcript message.
    #[usage(alias = "ls", display_order = 30, help_heading = "Inspection")]
    List {
        /// Also list finished work of connected sessions.
        #[usage(short, long)]
        all: bool,
        /// Only sessions whose id starts with this prefix.
        #[usage(long)]
        session: Option<String>,
        /// Only work whose cwd is this directory or below it.
        #[usage(long)]
        cwd: Option<String>,
        /// Only work active within this long (e.g. 30s, 10m, 2h, 1d).
        #[usage(long)]
        since: Option<String>,
        /// Machine-readable JSON on stdout.
        #[usage(long)]
        json: bool,
    },
    /// Everything about one task, monitor, agent (ch_…) or run (run_…).
    #[usage(display_order = 40, help_heading = "Inspection")]
    Show {
        /// Task, monitor, agent, or run id (fuzzy match ok).
        id: String,
        /// Machine-readable JSON on stdout.
        #[usage(long)]
        json: bool,
    },
    /// Interactive live view of sessions, agents, tasks, and CPU (like top).
    ///
    /// On a TTY this opens a refreshable dashboard. `--once` or a pipe prints
    /// the plain-text snapshot instead. 100% NOW equals one CPU core. The
    /// interactive view supervises the manager like `serve` (starting it if
    /// none runs); `--once` and `--json` never start it.
    #[usage(display_order = 43, help_heading = "Inspection")]
    Top {
        /// Machine-readable JSON on stdout.
        #[usage(long)]
        json: bool,
        /// Print one snapshot and exit (also the mode when stdout is not a TTY).
        #[usage(long)]
        once: bool,
        /// Refresh interval (500ms, 1s, 2s, 5s). Default 1s. Ignored with --once/--json.
        #[usage(long, default = "1s")]
        interval: String,
        /// Only sessions whose id starts with this prefix.
        #[usage(long)]
        session: Option<String>,
        /// Only work whose cwd is this directory or below it.
        #[usage(long)]
        cwd: Option<String>,
    },
    /// Retained tasks' wall time and CPU, grouped by agent and/or work kind.
    ///
    /// Covers every retained task record, finished work of gone sessions
    /// included. AGENT is the subagent that ran the task (`main <session>`
    /// for the parent); KIND is the command's work kind (test-suite, test,
    /// build, lint/type, git, read/search, other, monitor), not shell/monitor.
    /// CPU sums measured tasks only; UNMEASURED counts the rest.
    #[usage(display_order = 45, help_heading = "Inspection")]
    Stats {
        /// Group by: agent, kind, or agent,kind.
        #[usage(long, default = "agent")]
        by: String,
        /// Only sessions whose id starts with this prefix.
        #[usage(long)]
        session: Option<String>,
        /// Only work whose cwd is this directory or below it.
        #[usage(long)]
        cwd: Option<String>,
        /// Only tasks running at some point within this long (e.g. 10m, 2h, 1d).
        #[usage(long)]
        since: Option<String>,
        /// Machine-readable JSON on stdout.
        #[usage(long)]
        json: bool,
    },
    /// Render an agent's transcript (preamble hidden unless --full).
    #[usage(display_order = 50, help_heading = "Inspection")]
    Agent {
        /// Agent id (`ch_…`; fuzzy match ok).
        id: String,
        /// Include the system prompt / agent preamble.
        #[usage(long)]
        full: bool,
        /// Keep following the transcript.
        #[usage(short = 'f', long)]
        follow: bool,
    },
    /// Event log, merged and time-ordered across sessions.
    #[usage(display_order = 60, help_heading = "Inspection")]
    Events {
        /// Keep following new events.
        #[usage(short = 'f', long)]
        follow: bool,
        /// Only sessions whose id starts with this prefix.
        #[usage(long)]
        session: Option<String>,
        /// Only events about this task/agent id.
        #[usage(long)]
        id: Option<String>,
        /// Only events within this long (e.g. 30s, 10m, 2h).
        #[usage(long)]
        since: Option<String>,
        /// One raw JSON object per line.
        #[usage(long)]
        json: bool,
    },
    /// Tail manager.log, or a task's output when an id is given.
    ///
    /// With an id: follows the merged `.output` file (use --stderr for the
    /// stderr-only sibling). Without: tails manager.log.
    #[usage(display_order = 70, help_heading = "Inspection")]
    Log {
        /// Optional task id; when set, tails that task's output instead of manager.log.
        task_id: Option<String>,
        /// Keep following new lines.
        #[usage(short = 'f', long)]
        follow: bool,
        /// Trailing lines to print before following (or as the whole dump).
        #[usage(short = 'n', long, default = "100")]
        lines: usize,
        /// Tail `<task>.stderr` instead of the merged output (requires a task id).
        #[usage(long)]
        stderr: bool,
    },
    /// Follow a task's output (shortcut for `log -f <id>`).
    ///
    /// `-f` is accepted for muscle memory (`tail -f ID`) and is always on.
    #[usage(display_order = 80, help_heading = "Inspection")]
    Tail {
        /// Task id (fuzzy match ok).
        task_id: String,
        /// Accepted and ignored (follow is always on for `tail`).
        #[usage(short = 'f', long)]
        follow: bool,
        /// Trailing lines to print before following.
        #[usage(short = 'n', long, default = "100")]
        lines: usize,
        /// Tail stderr only (`<task>.stderr`).
        #[usage(long)]
        stderr: bool,
    },
    /// Read a task's output through the protocol; -f follows.
    ///
    /// For an agent id, prints its result.
    #[usage(display_order = 90, help_heading = "Acting on tasks")]
    Output {
        /// Task or agent id (fuzzy match ok).
        task_id: String,
        /// Follow the output stream.
        #[usage(short = 'f', long)]
        follow: bool,
        /// Print at most this many bytes in total.
        #[usage(long)]
        max_bytes: Option<u64>,
    },
    /// Budget-wait on a task's exit.
    #[usage(display_order = 100, help_heading = "Acting on tasks")]
    Wait {
        /// Task id (fuzzy match ok).
        task_id: String,
        /// Milliseconds to wait before giving up (default 20000).
        #[usage(long, default = "20000")]
        budget_ms: u64,
    },
    /// Print a shell completion script (bash, zsh, or fish).
    #[usage(display_order = 110)]
    Completion {
        /// Which shell to generate for.
        #[usage(long, choices("bash", "zsh", "fish"))]
        shell: String,
    },
    /// Stop a task (SIGTERM group → 2s → SIGKILL).
    #[usage(display_order = 120, help_heading = "Acting on tasks")]
    Stop {
        /// Task id (fuzzy match ok).
        task_id: String,
    },
    /// Stop all running tasks of a session.
    #[usage(display_order = 130, help_heading = "Acting on tasks")]
    KillSession {
        /// Session id.
        session_id: String,
    },
    /// Start a task (scripting / smoke tests; extension-style session binding).
    #[usage(display_order = 140, help_heading = "Acting on tasks")]
    Start {
        /// Session that owns the task.
        #[usage(long, default = "cli")]
        session: String,
        /// Task kind: shell | monitor.
        #[usage(long, default = "shell")]
        kind: String,
        /// Working directory for the command.
        #[usage(long)]
        cwd: Option<String>,
        /// Hard kill ceiling in ms (omit for no limit).
        #[usage(long)]
        timeout_ms: Option<u64>,
        /// Semantic marker only; manager behaviour is unchanged.
        #[usage(long)]
        background: bool,
        /// Shell command string (run via `sh -c`).
        #[usage(double_dash = "automatic")]
        command: String,
    },
    /// Open `top` on one hosted subagent, with a live transcript and an input line.
    #[usage(display_order = 145, help_heading = "Acting on tasks")]
    Attach {
        /// Hosted child id (`ch_…`). A pi session id is not a child id.
        target: String,
    },
    /// Health checks; fixes stale socket/pid files. Exit 1 on any failure.
    ///
    /// Covers daemon, socket, config, protocol, stale records, orphan pids, disk use.
    #[usage(display_order = 150, help_heading = "Inspection")]
    Doctor,
    /// Gracefully shut the manager down (kills remaining tasks).
    ///
    /// A running `serve` or interactive `top` starts a fresh manager at once;
    /// stop those first to keep it down.
    #[usage(display_order = 160, help_heading = "Daemon")]
    Shutdown,
    /// Replace the running manager in place with the binary now on disk.
    ///
    /// Same pid, every task keeps running, clients reconnect. The daemon also
    /// does this by itself when that file changes.
    #[usage(display_order = 170, help_heading = "Daemon")]
    Upgrade,
    /// Keep the manager supervised until this command exits.
    ///
    /// Starts the manager if none runs and holds a supervision lease: the
    /// manager stays up without pi sessions and also runs the Codex adapters
    /// and MCP (when `mcp_listen` is configured). Exiting, or being killed,
    /// returns it to its self-managed lifetime. The launchd service runs this.
    #[usage(display_order = 175, help_heading = "Daemon")]
    Serve,
    /// Run the manager daemon in the foreground (what clients spawn).
    #[usage(display_order = 180, help_heading = "Daemon")]
    Daemon {
        /// Also log to stderr (for debugging).
        #[usage(long)]
        foreground: bool,
        /// Internal: continue an in-place upgrade from this handover file.
        #[usage(long, hide)]
        handover: Option<PathBuf>,
    },
}

#[cfg(test)]
mod tests {
    use super::{Cli, Sub, SOCK_UNUSED};
    use std::ffi::OsStr;
    use std::path::Path;

    /// `--sock` is read by the commands that talk to the bridge and refused
    /// by every other one, so each command has to be one or the other.
    #[test]
    fn every_command_either_talks_to_the_bridge_or_does_not() {
        let samples: &[(&[&str], bool)] = &[
            (&["agents"], true),
            (&["send", "pi/target", "hello"], true),
            (&["notify-idle", "pi/target"], true),
            (&["idle-status", "id"], true),
            (&["session", "ls"], true),
            (&["workspace", "ls"], true),
            (&["message", "id"], true),
            (&["service", "status"], true),
            (&["service", "install"], true),
            (&["status", "--tools"], true),
            (&["status", "--machine", "minis"], true),
            (&["status"], false),
            (&["status", "--json"], false),
            (&["service", "print"], false),
            (&["service", "start"], false),
            (&["service", "restart"], false),
            (&["service", "stop"], false),
            (&["service", "uninstall"], false),
            (&["service", "logs"], false),
            (&["mesh", "status"], false),
            (&["relay", "info"], false),
            (&["codex", "hook"], false),
            (&["config", "get", "max-load"], false),
            (&["reload"], false),
            (&["sessions"], false),
            (&["list"], false),
            (&["show", "id"], false),
            (&["top"], false),
            (&["stats"], false),
            (&["agent", "id"], false),
            (&["events"], false),
            (&["log"], false),
            (&["tail", "id"], false),
            (&["output", "id"], false),
            (&["wait", "id"], false),
            (&["completion", "--shell", "bash"], false),
            (&["stop", "id"], false),
            (&["kill-session", "id"], false),
            (&["start", "--", "true"], false),
            (&["attach", "ch_1"], false),
            (&["doctor"], false),
            (&["shutdown"], false),
            (&["upgrade"], false),
            (&["serve"], false),
            (&["daemon"], false),
        ];
        for (argv, talks) in samples {
            let args: Vec<&OsStr> = argv.iter().map(OsStr::new).collect();
            let cli = Cli::parse_from(&args).unwrap_or_else(|error| panic!("{argv:?}: {error:?}"));
            assert_eq!(cli.cmd.talks_to_bridge(), *talks, "{argv:?}");
        }
        // A command added later has to be decided here too.
        for command in Cli::command().subcommands {
            assert!(
                samples.iter().any(|(argv, _)| argv[0] == command.name),
                "say above whether `{}` talks to the bridge",
                command.name
            );
        }
        // The refusal lists exactly the forms that take the flag: a command
        // alone when every form of it does, else each form that does.
        let (_, listed) = SOCK_UNUSED.rsplit_once(": ").expect("a list of commands");
        let listed: Vec<&str> = listed.split(", ").collect();
        let partly = |name: &str| samples.iter().any(|(argv, talks)| argv[0] == name && !talks);
        let mut taking: Vec<String> = samples
            .iter()
            .filter(|(_, talks)| *talks)
            .map(|(argv, _)| {
                if partly(argv[0]) {
                    argv[..2].join(" ")
                } else {
                    argv[0].to_string()
                }
            })
            .collect();
        taking.dedup();
        assert_eq!(listed, taking);
    }

    #[test]
    fn global_options_and_visible_alias_parse_with_usage() {
        let argv = ["--home", "/tmp/pi-famulus", "ls", "-a", "--json"].map(OsStr::new);
        let cli = Cli::parse_from(&argv).expect("valid list invocation");

        assert_eq!(cli.home.as_deref(), Some(Path::new("/tmp/pi-famulus")));
        assert!(matches!(
            cli.cmd,
            Sub::List {
                all: true,
                json: true,
                ..
            }
        ));
    }

    #[test]
    fn tail_accepts_dash_f_and_wait_keeps_its_budget_default() {
        // `tail -f` is muscle memory from `tail -f ID`: the flag must parse
        // even though tail always follows.
        let cli = Cli::parse_from(&[OsStr::new("tail"), OsStr::new("-f"), OsStr::new("task_1")])
            .expect("valid tail invocation");
        let Sub::Tail {
            task_id,
            lines,
            stderr,
            ..
        } = cli.cmd
        else {
            panic!("tail should be selected");
        };
        assert_eq!(task_id, "task_1");
        assert_eq!(lines, 100);
        assert!(!stderr);

        let cli = Cli::parse_from(&[OsStr::new("wait"), OsStr::new("task_1")])
            .expect("valid wait invocation");
        let Sub::Wait { budget_ms, .. } = cli.cmd else {
            panic!("wait should be selected");
        };
        assert_eq!(budget_ms, 20000);
    }

    #[test]
    fn start_keeps_its_single_shell_command_and_defaults() {
        let argv = ["start", "--", "-nasty command"].map(OsStr::new);
        let cli = Cli::parse_from(&argv).expect("valid start invocation");

        let Sub::Start {
            session,
            kind,
            command,
            ..
        } = cli.cmd
        else {
            panic!("start should be selected");
        };
        assert_eq!(session, "cli");
        assert_eq!(kind, "shell");
        assert_eq!(command, "-nasty command");
    }

    #[test]
    fn top_accepts_once_interval_and_scope_flags() {
        let cli = Cli::parse_from(&[
            OsStr::new("top"),
            OsStr::new("--once"),
            OsStr::new("--interval"),
            OsStr::new("2s"),
            OsStr::new("--session"),
            OsStr::new("abc"),
            OsStr::new("--cwd"),
            OsStr::new("/tmp"),
        ])
        .expect("valid top invocation");
        let Sub::Top {
            json,
            once,
            interval,
            session,
            cwd,
        } = cli.cmd
        else {
            panic!("top should be selected");
        };
        assert!(!json);
        assert!(once);
        assert_eq!(interval, "2s");
        assert_eq!(session.as_deref(), Some("abc"));
        assert_eq!(cwd.as_deref(), Some("/tmp"));
        assert!(Sub::Top {
            json: false,
            once: true,
            interval: "1s".into(),
            session: None,
            cwd: None,
        }
        .pages());
    }
}

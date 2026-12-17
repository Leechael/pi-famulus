mod common;

use std::path::Path;
use std::process::Output;

const BIN: &str = env!("CARGO_BIN_EXE_pi-famulus");

fn run(args: &[&str]) -> Output {
    famulus_command(BIN)
        .args(args)
        .output()
        .expect("run pi-famulus")
}

fn run_with_home(home: &std::path::Path, args: &[&str]) -> Output {
    famulus_command(BIN)
        .arg("--home")
        .arg(home)
        .args(args)
        .output()
        .expect("run pi-famulus")
}

/// Body of one help section, from the heading through the blank line before the next.
fn help_section<'a>(help: &'a str, heading: &str) -> &'a str {
    let marker = format!("\n{heading}:\n");
    let start = help
        .find(&marker)
        .unwrap_or_else(|| panic!("{heading} missing from help:\n{help}"));
    let body = &help[start + marker.len()..];
    let end = body.find("\n\n").unwrap_or(body.len());
    &body[..end]
}

fn section_has_command(section: &str, name: &str) -> bool {
    section.lines().any(|line| {
        let rest = line.trim_start().strip_prefix(name);
        rest.is_some_and(|rest| rest.is_empty() || rest.starts_with(|c: char| c.is_whitespace()))
    })
}

#[test]
fn intercom_subcommand_is_removed() {
    let output = run(&["intercom", "--help"]);
    assert!(!output.status.success(), "intercom subcommand must be removed");
}

#[test]
fn relay_serve_accepts_zero_config_flags_and_rejects_missing_config_file() {
    let help = run(&["relay", "serve", "--help"]);
    assert!(help.status.success(), "{}", String::from_utf8_lossy(&help.stderr));
    let text = String::from_utf8_lossy(&help.stdout);
    assert!(text.contains("--bind"), "{text}");
    assert!(text.contains("--root"), "{text}");

    let missing = run(&["relay", "serve", "--config", "/nonexistent/relay.json"]);
    assert!(!missing.status.success());
    assert!(!String::from_utf8_lossy(&missing.stderr).is_empty());
}

#[test]
fn concurrent_max_load_config_sets_preserve_fields_and_valid_json() {
    let home = std::env::temp_dir().join(format!("pi-famulus-config-race-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("config.json"), r#"{"managerPath":"/tmp/manager","goneSessionRetention":"2h","unrelated":{"keep":true},"maxAgents":9}"#).unwrap();
    let workers: Vec<_> = (1..=16)
        .map(|n| {
            let home = home.clone();
            std::thread::spawn(move || {
                let mut command = famulus_command(BIN);
                command
                    .arg("--home")
                    .arg(&home)
                    .args(["config", "set", "max-load"])
                    .arg(n.to_string())
                    .output()
                    .unwrap()
            })
        })
        .collect();
    for worker in workers {
        let output = worker.join().unwrap();
        assert!(
            output.status.success(),
            "config set failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.join("config.json")).unwrap()).unwrap();
    let load = config["maxLoad"]
        .as_f64()
        .or_else(|| config["maxLoad"].as_u64().map(|n| n as f64))
        .unwrap();
    assert!((1.0..=16.0).contains(&load));
    assert_eq!(config["managerPath"], "/tmp/manager");
    assert_eq!(config["goneSessionRetention"], "2h");
    assert_eq!(config["unrelated"]["keep"], true);
    assert_eq!(config["maxAgents"], 9, "legacy keys are left in place");
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn max_load_round_trips_auto_off_and_float() {
    let home =
        std::env::temp_dir().join(format!("pi-famulus-maxload-config-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("config.json"),
        r#"{"maxAgents":9,"unrelated":true}"#,
    )
    .unwrap();
    let get_auto = run_with_home(&home, &["config", "get", "max-load"]);
    assert!(
        get_auto.status.success(),
        "{}",
        String::from_utf8_lossy(&get_auto.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&get_auto.stdout).trim(), "auto");
    for (value, expected) in [("8", "8"), ("2.5", "2.5"), ("auto", "auto"), ("off", "off")] {
        let set = run_with_home(&home, &["config", "set", "max-load", value]);
        assert!(
            set.status.success(),
            "{value}: {}",
            String::from_utf8_lossy(&set.stderr)
        );
        let get = run_with_home(&home, &["config", "get", "max-load"]);
        assert_eq!(String::from_utf8_lossy(&get.stdout).trim(), expected);
    }
    let config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.join("config.json")).unwrap()).unwrap();
    assert_eq!(config["maxAgents"], 9);
    assert_eq!(config["unrelated"], true);
    let bad = run_with_home(&home, &["config", "set", "max-load", "-1"]);
    assert!(!bad.status.success());
    let unknown = run_with_home(&home, &["config", "get", "max-does-not-exist"]);
    assert!(!unknown.status.success());
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn help_and_version_are_served_by_the_cli_framework() {
    let help = run(&["--help"]);
    assert!(
        help.status.success(),
        "{}",
        String::from_utf8_lossy(&help.stderr)
    );
    let help = String::from_utf8_lossy(&help.stdout);
    assert!(help.contains("Process management daemon for pi-famulus"));
    assert!(help.contains("PI_FAMULUS_HOME"), "{help}");
    assert!(help.contains("~/.pi/agent/pi-famulus"), "{help}");
    assert!(help.contains("PI_FAMULUS_PAGER"), "{help}");
    assert!(help.contains("completion"));
    assert!(help.contains("list"));
    assert!(
        help.contains("ls"),
        "the list alias should be discoverable: {help}"
    );
    let commands = help_section(&help, "Commands");
    let inspection = help_section(&help, "Inspection");
    let acting = help_section(&help, "Acting on tasks");
    let network = help_section(&help, "Network");
    let agents = help_section(&help, "Agents");
    let daemon = help_section(&help, "Daemon");
    assert!(
        commands.contains("completion") && commands.contains("help"),
        "ungrouped commands stay with the built-in help: {help}"
    );
    for name in ["mesh", "relay"] {
        assert!(
            section_has_command(network, name),
            "{name} should be under Network: {help}"
        );
    }
    for name in ["agents", "send", "notify-idle", "idle-status", "session", "workspace", "codex"] {
        assert!(
            section_has_command(agents, name),
            "{name} should be under Agents: {help}"
        );
    }
    for name in [
        "status", "sessions", "list", "show", "top", "stats", "agent", "events", "log", "tail",
        "doctor",
    ] {
        assert!(
            section_has_command(inspection, name),
            "{name} should be under Inspection: {help}"
        );
    }
    for name in ["output", "wait", "stop", "kill-session", "start"] {
        assert!(
            section_has_command(acting, name),
            "{name} should be under Acting on tasks: {help}"
        );
    }
    for name in ["config", "service", "reload", "shutdown", "upgrade", "daemon"] {
        assert!(
            section_has_command(daemon, name),
            "{name} should be under Daemon: {help}"
        );
    }
    let top_help = run(&["top", "--help"]);
    assert!(
        top_help.status.success(),
        "{}",
        String::from_utf8_lossy(&top_help.stderr)
    );
    let top_help = String::from_utf8_lossy(&top_help.stdout);
    for flag in ["--once", "--interval", "--session", "--cwd", "--json"] {
        assert!(
            top_help.contains(flag),
            "{flag} missing from top --help: {top_help}"
        );
    }

    let status_at = inspection.find("status").expect("status");
    let doctor_at = inspection.find("doctor").expect("doctor");
    assert!(status_at < doctor_at, "inspection order: {help}");
    assert!(
        help.find("\nCommands:\n").unwrap() < help.find("\nInspection:\n").unwrap()
            && help.find("\nInspection:\n").unwrap() < help.find("\nActing on tasks:\n").unwrap()
            && help.find("\nActing on tasks:\n").unwrap() < help.find("\nDaemon:\n").unwrap(),
        "section order: {help}"
    );
    assert!(
        !help.contains("goneSessionRetention"),
        "top-level help should stay short; details belong on subcommand --help: {help}"
    );
    let daemon_help = run(&["daemon", "--help"]);
    assert!(
        daemon_help.status.success(),
        "{}",
        String::from_utf8_lossy(&daemon_help.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&daemon_help.stdout).contains("--handover"),
        "internal flags stay hidden"
    );

    let subcommand_help = run(&["help", "list"]);
    assert!(subcommand_help.status.success());
    assert!(String::from_utf8_lossy(&subcommand_help.stdout).contains("--all"));

    let version = run(&["--version"]);
    assert!(version.status.success());
    let expected_prefix = format!("pi-famulus {}+", env!("CARGO_PKG_VERSION"));
    assert!(String::from_utf8_lossy(&version.stdout).starts_with(&expected_prefix));
}

#[test]
fn generated_completion_script_is_available() {
    let output = run(&["completion", "--shell", "fish"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).starts_with("# @generated by usage-argv"));
    for shell in ["bash", "zsh", "fish"] {
        let output = run(&["completion", "--shell", shell]);
        assert!(output.status.success());
        let script = String::from_utf8_lossy(&output.stdout);
        assert!(script.contains("pi-famulus"), "{shell}: {script}");
    }

    let unsupported = run(&["completion", "--shell", "powershell"]);
    assert_eq!(
        unsupported.status.code(),
        Some(2),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&unsupported.stdout),
        String::from_utf8_lossy(&unsupported.stderr)
    );
}

#[test]
fn subcommands_are_required_and_flags_stay_command_scoped() {
    let bare = run(&[]);
    assert_eq!(
        bare.status.code(),
        Some(2),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&bare.stdout),
        String::from_utf8_lossy(&bare.stderr)
    );

    let output = run(&["sessions", "-a"]);
    assert_eq!(
        output.status.code(),
        Some(2),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn handover_check_uses_the_exact_product_marker() {
    let output = run(&["__handover-check"]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    let fields: Vec<_> = text.split_whitespace().collect();
    assert_eq!(fields.len(), 3, "{text}");
    assert_eq!(fields[0], "pi-famulus-handover");
    assert_eq!(fields[1], "1");
    assert!(fields[2].starts_with(concat!(env!("CARGO_PKG_VERSION"), "+")));
}

#[test]
fn doctor_resolves_the_new_home_and_environment_contract() {
    let root = std::env::temp_dir().join(format!("pi-famulus-cli-home-{}", std::process::id()));
    let env_home = root.join("env");
    let flag_home = root.join("flag");
    let doctor = |home_env: Option<&str>, flag: bool| {
        let mut cmd = famulus_command(BIN);
        // resolve_home uses USERPROFILE on Windows, HOME on Unix.
        cmd.env("HOME", &root)
            .env("USERPROFILE", &root)
            .env_remove("PI_FAMULUS_HOME");
        if let Some(value) = home_env {
            cmd.env("PI_FAMULUS_HOME", value);
        }
        if flag {
            cmd.arg("--home").arg(&flag_home);
        }
        cmd.arg("doctor").output().unwrap()
    };
    // Same join shape as lifecycle::resolve_home.
    let expected_default = root.join(".pi").join("agent").join("pi-famulus");
    for (home_env, flag, expected) in [
        (None, false, &expected_default),
        (Some(""), false, &expected_default),
        (Some(env_home.to_str().unwrap()), false, &env_home),
        (Some(env_home.to_str().unwrap()), true, &flag_home),
    ] {
        let output = doctor(home_env, flag);
        assert_eq!(output.status.code(), Some(1));
        let text = String::from_utf8(output.stdout).unwrap();
        // Windows text-mode stdout turns \n into \r\n; compare via lines().
        let home_line = text.lines().next().expect("doctor prints a home line");
        let printed = home_line
            .strip_prefix("home:   ")
            .unwrap_or_else(|| panic!("unexpected home line: {home_line:?}\n{text}"));
        assert_eq!(Path::new(printed), expected.as_path(), "{text}");
        assert!(text.contains("PI_FAMULUS_HOME"), "{text}");
        assert!(
            !expected.exists(),
            "doctor must not create or start a manager"
        );
    }
}

#[test]
fn unknown_flags_remain_errors() {
    let output = run(&["list", "--definitely-unknown"]);
    assert_eq!(
        output.status.code(),
        Some(2),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("--definitely-unknown"));
}

/// The manager binary without the messaging bridge: these tests do not use
/// it, and it would bind the shared default intercom socket and publish into
/// the real `~/.claude/sessions`.
fn famulus_command(bin: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    let mut command = common::command(bin);
    command.env("PI_FAMULUS_NO_INTERCOM", "1");
    command
}

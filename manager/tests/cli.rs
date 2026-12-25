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

    let get_policy = run_with_home(&home, &["config", "get", "load-policy"]);
    assert!(
        get_policy.status.success(),
        "{}",
        String::from_utf8_lossy(&get_policy.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&get_policy.stdout).trim(), "hybrid");
    for policy in ["managed", "host", "hybrid"] {
        let set = run_with_home(&home, &["config", "set", "load-policy", policy]);
        assert!(
            set.status.success(),
            "{policy}: {}",
            String::from_utf8_lossy(&set.stderr)
        );
        let get = run_with_home(&home, &["config", "get", "load-policy"]);
        assert_eq!(String::from_utf8_lossy(&get.stdout).trim(), policy);
    }
    let bad_policy = run_with_home(&home, &["config", "set", "load-policy", "invalid"]);
    assert!(!bad_policy.status.success());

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

// ---------------------------------------------------------------------------
// Text that names a command
// ---------------------------------------------------------------------------

type CliCommand = usage::Command<'static>;

/// The command among `commands` that answers to `name`.
fn named(commands: &[&'static CliCommand], name: &str) -> Option<&'static CliCommand> {
    commands
        .iter()
        .copied()
        .find(|command| command.name == name || command.aliases.contains(&name))
}

/// What `pi-famulus <name>` runs, from the CLI's own definition.
fn top_level(name: &str) -> Option<&'static CliCommand> {
    named(pi_famulus::cli::Cli::command().subcommands, name)
}

/// A word shaped like a command name.
fn is_name(word: &str) -> bool {
    let mut chars = word.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

const OPENING: [char; 5] = ['"', '\'', '`', '[', '('];

/// A token without the quoting and punctuation around it: `"status"],` is
/// `status`.
fn bare(token: &str) -> &str {
    token
        .trim_start_matches(OPENING)
        .trim_end_matches(['"', '\'', '`', ']', ')', ',', ';', ':', '.'])
}

/// What `token` holds before the binary's name, if it ends in that name: the
/// binary on a command line, by name or by path, with whatever opens the
/// text it stands in (`Err("pi-famulus`). `` `pi-famulus` `` and
/// `pi-famulus:` are the name inside a sentence, `'pi-famulus',` is the name
/// as a value, and `npm:pi-famulus` is a package.
fn before_binary(token: &str) -> Option<&str> {
    let before = token.strip_suffix("pi-famulus")?;
    let part_of_a_longer_name =
        |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '@');
    (!before.ends_with(part_of_a_longer_name)).then_some(before)
}

/// A `--flag` or a `<placeholder>`: what follows a command, not a sentence.
fn is_argument(token: &str) -> bool {
    let token = token.trim_start_matches(['"', '\'']);
    let flag = token.trim_start_matches('-');
    (flag.len() < token.len() && flag.starts_with(|c: char| c.is_ascii_alphabetic()))
        || (token.starts_with('<') && token.contains('>'))
}

/// The global flag of the binary that `token` spells, from the CLI's own
/// definition: `--home`, `"--home",` or `--home=<dir>`.
fn global_flag(token: &str) -> Option<&'static usage::Flag<'static>> {
    let name = bare(token).strip_prefix("--")?.split('=').next()?;
    pi_famulus::cli::Cli::command()
        .flags
        .iter()
        .copied()
        .find(|flag| flag.global && flag.longs.contains(&name))
}

/// What `--home` is given on a command line: a path, a variable or a
/// placeholder, never a plain word of a sentence.
fn is_home_value(token: &str) -> bool {
    let value = bare(token);
    value.len() > 1
        && (value.starts_with(['$', '/', '~', '<', '{'])
            || value.chars().any(|c| c.is_ascii_uppercase() || c == '.' || c == '_'))
}

/// The words that say which command runs: what follows the binary once the
/// global flags and their values are passed over.
fn past_global_flags<'a, 'b>(mut tokens: &'b [&'a str]) -> &'b [&'a str] {
    while let Some(flag) = tokens.first().and_then(|first| global_flag(first)) {
        let own_value = flag.takes_value && !tokens[0].contains('=');
        tokens = &tokens[(1 + usize::from(own_value)).min(tokens.len())..];
    }
    tokens
}

/// Whether a quotation mark closes `token` right after the word it holds:
/// the end of a quoted command, or of one argument in a list.
fn closes_quote(token: &str) -> bool {
    token.trim_start_matches(OPENING)[bare(token).len()..].starts_with(['"', '\'', '`'])
}

/// Whether `rest` goes on as a command line does after a word that is no
/// command: with a command that does exist, as in `intercom send`. A
/// sentence can do that too ("will list the tasks"), so what comes after
/// that command decides: a subcommand of it or anything that is not a plain
/// word (a flag, a placeholder, a path, `|`) is a command line, another plain
/// word is a sentence. Where nothing comes after it, the text has to end
/// there as a command does: with the quotation mark around it, or at the
/// end of a line that `ends_at_line_end` says is a command line.
fn goes_on_with_a_command(rest: &[&str], ends_at_line_end: bool) -> bool {
    let Some(command) = rest.first().and_then(|next| top_level(bare(next))) else {
        return false;
    };
    match rest.get(1).map(|after| bare(after)) {
        None => ends_at_line_end || closes_quote(rest[0]),
        Some(after) => {
            after.is_empty()
                || !after.chars().all(|c| c.is_ascii_lowercase())
                || named(command.subcommands, after).is_some()
        }
    }
}

/// The words one line of text uses as a `pi-famulus` command although the
/// CLI has no such command.
///
/// Text names a command by putting a word after the binary's name. A
/// sentence does that too ("pi-famulus is not running"), so a word that is
/// no command counts only where what surrounds it is a command line.
///
/// After the binary's name, with its global flags passed over, the word
/// counts when:
/// - a command that does exist follows it and the text goes on as a command
///   line (see `goes_on_with_a_command`): `pi-famulus intercom send <id>` is
///   a command under a prefix the CLI does not have;
/// - a flag or a placeholder follows it. One of the binary's own global
///   flags does not count: "pi-famulus accepts --home" is about the binary;
/// - it ends a command quoted in `'…'` or in a code span:
///   `'pi-famulus enroll'`;
/// - it ends a line that starts with the binary, as a line of a shell
///   example does.
///
/// A command quoted in a sentence ends where its quotation mark closes, so
/// the words of the sentence after it are not read as its arguments.
///
/// Scripts and argument lists hold the binary in a variable and say which
/// command they run after `--home <value>`. The word after such a value
/// counts when it ends the line or a quoted argument (`"inbox"]`), or when a
/// flag, a placeholder or a command that goes on as a command line follows
/// it. "Start one with --home /tmp/other and compare" is a sentence.
fn unknown_commands(line: &str) -> Vec<&str> {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    let mut unknown = Vec::new();
    for (at, token) in tokens.iter().enumerate() {
        let binary = before_binary(token);
        let rest = if let Some(before) = binary {
            let rest = &tokens[at + 1..];
            let quote = before.chars().next_back().filter(|c| matches!(c, '"' | '\'' | '`'));
            let end = quote
                .and_then(|quote| rest.iter().position(|token| token.contains(quote)))
                .map_or(rest.len(), |closing| closing + 1);
            past_global_flags(&rest[..end])
        } else if bare(token) == "--home"
            && !token.contains('`')
            && tokens.get(at + 1).is_some_and(|value| is_home_value(value))
        {
            past_global_flags(&tokens[at..])
        } else {
            continue;
        };
        let Some(first) = rest.first() else { continue };
        let word = bare(first);
        if !is_name(word) || word == "help" || top_level(word).is_some() {
            continue;
        }
        let used_as_command = if let Some(before) = binary {
            let starts_line = before.is_empty() && (at == 0 || (at == 1 && tokens[0] == "$"));
            match rest.get(1) {
                None => starts_line || (before.ends_with(['\'', '`']) && closes_quote(first)),
                Some(next) => {
                    (is_argument(next) && global_flag(next).is_none())
                        || goes_on_with_a_command(&rest[1..], starts_line)
                }
            }
        } else {
            match rest.get(1) {
                None => true,
                Some(next) => {
                    closes_quote(first)
                        || is_argument(next)
                        || goes_on_with_a_command(&rest[1..], true)
                }
            }
        };
        if used_as_command && !unknown.contains(&word) {
            unknown.push(word);
        }
    }
    unknown
}

#[test]
fn the_command_scan_tells_a_missing_command_from_a_sentence() {
    // The list of commands comes from the definition the binary parses with.
    for name in ["status", "ls", "list", "send", "service", "mesh", "kill-session"] {
        assert!(top_level(name).is_some(), "{name} is a command");
    }
    for name in ["intercom", "enroll", "device", "listen", "inbox"] {
        assert!(top_level(name).is_none(), "{name} is no command");
    }
    let mut wrong = Vec::new();
    for (line, word) in [
        ("(CLI fallback: pi-famulus intercom send --reply-to a b <message>).", "intercom"),
        ("json!(\"untrusted; run pi-famulus intercom codex setup\");", "intercom"),
        ("\"service is not installed; run `pi-famulus intercom service install` first\"", "intercom"),
        ("执行 `pi-famulus intercom session add --name t1 --cwd <repo> --agent pi`（herdr", "intercom"),
        ("out = subprocess.run([BIN, \"--home\", PFH, \"intercom\", \"status\"], text=True)", "intercom"),
        ("\"$BIN\" --home \"$PFH\" intercom status 2>/dev/null | grep -q running", "intercom"),
        ("spawnSync(mgr, [\"--home\", sb.famulusHome, \"inbox\"], { encoding: \"utf8\" })", "inbox"),
        ("start it with 'pi-famulus listen'", "listen"),
        ("run `pi-famulus enroll <token>` on the new machine", "enroll"),
        ("pi-famulus device --json", "device"),
        ("$ pi-famulus inbox", "inbox"),
        // A removed command in a code span of a sentence, on a line of a
        // shell block, and after `--home <dir>`.
        ("Run `pi-famulus intercom status` to see what the bridge reports.", "intercom"),
        ("pi-famulus intercom status", "intercom"),
        ("\"$BIN\" --home /tmp/other inbox", "inbox"),
        ("mgr --home /tmp/other intercom agents --json", "intercom"),
    ] {
        if unknown_commands(line) != [word] {
            wrong.push(format!("missed `{word}` in: {line}"));
        }
    }
    for line in [
        "None => Err(\"pi-famulus is not running\".into()),",
        "notify(`pi-famulus intercom active as \"${sessionName}\"`, \"info\");",
        "updateMessagingError(`pi-famulus messaging status unavailable: ${message}`)",
        "stderr: `pi-famulus: pi-famulus is not running`, exit 1",
        "\"pi-famulus daemon is not running; start it with 'pi-famulus serve'\"",
        "(CLI fallback: pi-famulus send --reply-to a b <message>).",
        "the `pi-famulus` binary and front ends such as `gui/`",
        "(`pi-famulus --home X daemon`); never rely on the environment",
        "let argv = [\"--home\", \"/tmp/pi-famulus\", \"ls\", \"-a\", \"--json\"].map(OsStr::new);",
        "\"$BIN\" --home \"$PFH\" status --tools | grep -q running",
        "/// Priority: --home flag > PI_FAMULUS_HOME env > ~/.pi/agent/pi-famulus.",
        "(nothing has run with this --home / PI_FAMULUS_HOME)",
        "strip_deleted_suffix(PathBuf::from(\"/tmp/pi-famulus (deleted)\")),",
        "artifact('pi-famulus', 'bin', false, '/t/debug/pi-famulus'),",
        "pi-famulus help list",
        "pi-famulus",
        // Sentences that put a word where a command would stand.
        "Start a second one with --home /tmp/other and compare",
        "Start a second one with --home /tmp/other and list the tasks of both.",
        "pi-famulus accepts --home",
        "pi-famulus reads --home first, then PI_FAMULUS_HOME.",
        "Check what pi-famulus will list.",
        "See what pi-famulus will list, then stop it.",
    ] {
        let found = unknown_commands(line);
        if !found.is_empty() {
            wrong.push(format!("took {found:?} for a command in: {line}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The files whose text names commands: what the binary and the extension
/// print or tell the model, the docs, the evals and the scripts. Tracked
/// files only, where this is a git checkout.
fn text_files(repo: &Path) -> Vec<std::path::PathBuf> {
    const ROOTS: [&str; 9] = [
        "manager/src",
        "manager/TESTING.md",
        "extension/src",
        "extension/prompts",
        "docs",
        "eval",
        "scripts",
        "README.md",
        "README_CN.md",
    ];
    fn walk(path: &Path, files: &mut Vec<std::path::PathBuf>) {
        let name = path.file_name().and_then(|name| name.to_str()).unwrap_or("");
        if path.is_file() {
            files.push(path.to_path_buf());
        } else if !name.starts_with('.') && !matches!(name, "node_modules" | "target" | "dist") {
            for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
                walk(&entry.path(), files);
            }
        }
    }
    let tracked = common::command("git")
        .arg("-C")
        .arg(repo)
        .args(["ls-files", "-z", "--"])
        .args(ROOTS)
        .output()
        .ok()
        .filter(|output| output.status.success() && !output.stdout.is_empty());
    let mut files = Vec::new();
    match tracked {
        Some(output) => files.extend(
            String::from_utf8_lossy(&output.stdout)
                .split('\0')
                .filter(|path| !path.is_empty())
                .map(|path| repo.join(path)),
        ),
        None => ROOTS.iter().for_each(|root| walk(&repo.join(root), &mut files)),
    }
    files.sort();
    files
}

/// Text the scan would report and that stays as it is, each with the file it
/// is in and the reason.
const KEPT: [(&str, &str); 1] = [
    // The comment that heads the launchd plist still names `intercom`.
    // `service start` rewrites the installed plist and restarts the agent
    // whenever the rendered text differs, so changing this comment alone
    // would restart every installed agent once. It goes the next time the
    // plist changes for another reason.
    (
        "src/intercom/service.rs",
        "<!-- Generated by pi-famulus intercom service print. -->",
    ),
];

/// Nothing tells a user, a model or a script to run a command the CLI does
/// not have. `pi-famulus intercom …` was one: the subcommand is gone and its
/// commands are top-level now.
#[test]
fn no_text_names_a_command_the_cli_does_not_have() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("the repository");
    // Proposals name commands that do not exist yet, and dated records the
    // ones that existed then.
    let not_current = repo.join("docs").join("plans");
    let files = text_files(repo);
    assert!(
        files.iter().any(|file| file.ends_with("src/intercom/native.rs"))
            && files.iter().any(|file| file.ends_with("docs/cli.md")),
        "the text to check was not found under {}",
        repo.display()
    );
    let mut stale = Vec::new();
    let mut kept = [0; KEPT.len()];
    for file in files {
        if file.starts_with(&not_current) {
            continue;
        }
        // A file that is not text names no command.
        let Ok(text) = std::fs::read_to_string(&file) else { continue };
        for (number, line) in text.lines().enumerate() {
            let known = |(path, text): &(&str, &str)| file.ends_with(path) && line.contains(text);
            if let Some(entry) = KEPT.iter().position(known) {
                kept[entry] += 1;
                continue;
            }
            for word in unknown_commands(line) {
                let shown: String = line.trim().chars().take(160).collect();
                stale.push(format!(
                    "{}:{}: `{word}` is not a pi-famulus command: {shown}",
                    file.strip_prefix(repo).unwrap_or(&file).display(),
                    number + 1
                ));
            }
        }
    }
    assert!(
        stale.is_empty(),
        "text names commands the CLI does not have. Name the command that exists. If a line \
         is a sentence and not a command, reword it so that the word is not followed by a \
         command, a flag or a placeholder; if the text has to stay as it is, add it to KEPT \
         with the reason.\n{}",
        stale.join("\n")
    );
    for ((path, text), seen) in KEPT.iter().zip(kept) {
        assert_eq!(seen, 1, "{path} no longer holds {text:?} once: remove it from KEPT");
    }
}

/// The manager binary without the messaging bridge: these tests do not use
/// it, and it would bind the shared default intercom socket and publish into
/// the real `~/.claude/sessions`.
fn famulus_command(bin: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    let mut command = common::command(bin);
    command.env("PI_FAMULUS_NO_INTERCOM", "1");
    command
}

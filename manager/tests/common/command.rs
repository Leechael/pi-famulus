use std::fs;
#[cfg(unix)]
use std::path::Path;
use std::process::Command;

/// The host coding tools the manager probes with `--version` on PATH
/// (`tool_versions` in src/intercom/mod.rs). Tests never run the host's
/// copies; see [`tool_free_path`].
pub const HOST_TOOLS: [&str; 4] = ["claude", "pi", "herdr", "codex"];

/// The test process's PATH with no `claude`, `pi`, `herdr` or `codex` on
/// it, and every other program still where it was. [`command`] gives it to
/// every child, so the manager's tool probe finds only what a test puts on
/// PATH itself: without this, each suite run executed the developer's real
/// tools hundreds of times, and status assertions depended on what was
/// installed and how fast it answered. A test that wants host tools sets
/// PATH from `hermetic::host_path` explicitly. On Unix the test binary
/// already starts with such a PATH (see `src/hermetic.rs`); this keeps
/// Windows, where it does not, covered.
///
/// A PATH directory holding one of those names is replaced, in place, by a
/// per-process directory of symlinks to everything else in it. Dropping
/// the directory instead would also drop what the tests and the manager
/// need beside the tool (`sh`, `python3`, `ps`, `openssl`... in
/// /usr/bin or /opt/homebrew/bin, where a package may well have put `pi`).
/// Names match case-insensitively, as on the default macOS file system.
/// Windows: symlinks need a privilege CI lacks, so such a directory is
/// dropped; there the tools live in their own install directories.
pub fn tool_free_path() -> &'static std::ffi::OsStr {
    static PATH: std::sync::OnceLock<std::ffi::OsString> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        let host = std::env::var_os("PATH").unwrap_or_default();
        #[cfg(unix)]
        let mirrors = std::env::temp_dir().join(format!("pi-famulus-path-{}", std::process::id()));
        #[cfg(unix)]
        remove_dead_path_mirrors(&mirrors);
        let is_tool = |name: &std::ffi::OsStr| {
            name.to_str().is_some_and(|name| {
                HOST_TOOLS
                    .iter()
                    .any(|tool| name.eq_ignore_ascii_case(tool))
            })
        };
        let mut dirs = Vec::new();
        for (index, dir) in std::env::split_paths(&host).enumerate() {
            let entries: Vec<std::ffi::OsString> = match fs::read_dir(&dir) {
                Ok(entries) => entries.flatten().map(|e| e.file_name()).collect(),
                Err(_) => {
                    dirs.push(dir);
                    continue;
                }
            };
            if !entries.iter().any(|name| is_tool(name)) {
                dirs.push(dir);
                continue;
            }
            #[cfg(unix)]
            if dir.is_absolute() {
                let mirror = mirrors.join(index.to_string());
                fs::create_dir_all(&mirror).expect("create tool-free PATH directory");
                for name in entries.iter().filter(|name| !is_tool(name)) {
                    let _ = std::os::unix::fs::symlink(dir.join(name), mirror.join(name));
                }
                dirs.push(mirror);
            }
            #[cfg(not(unix))]
            let _ = index;
        }
        std::env::join_paths(dirs).expect("rebuild PATH")
    })
}

#[cfg(unix)]
/// kill(pid, 0); EPERM counts as alive. Zombies count as alive too, so callers
/// that own the child must reap it (test-owned daemons are reaped via
/// `wait_child` or `Home`'s reaper; task processes are children of the
/// daemon, not of the test).
pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid as i32, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Mirrors [`tool_free_path`] left by test processes that have exited.
#[cfg(unix)]
fn remove_dead_path_mirrors(own: &Path) {
    let (Some(parent), Some(own_name)) = (own.parent(), own.file_name()) else {
        return;
    };
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|n| n.strip_prefix("pi-famulus-path-"))
        else {
            continue;
        };
        let Ok(pid) = pid.parse::<u32>() else {
            continue;
        };
        if name != own_name && !pid_alive(pid) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// Every process a test spawns goes through here (enforced by
/// `h1b_every_test_spawn_goes_through_common_command` in lifecycle_adversarial.rs): the child
/// inherits only stdin, stdout and stderr, and has [`tool_free_path`] for
/// PATH unless the caller sets another.
///
/// Tests run in parallel threads of one process. On macOS std creates pipes
/// and sockets close-on-exec in two steps (`pipe()`, then `fcntl`), so a
/// child another thread spawns inside that window keeps a copy. A copied
/// stdout pipe write end means the reader sees no EOF until that unrelated
/// child exits: d2's `wait_with_output` on darwin-x64 CI blocked 14s, until
/// d8c's delayed CLI exited, and the daemon it was about to check idled out
/// meanwhile. Linux uses `pipe2(O_CLOEXEC)`, so it cannot happen there.
/// The production spawns guard the same window (`sys::command_std`).
pub fn command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(program);
    cmd.env("PATH", tool_free_path());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Upper bound computed before fork: fds are allocated lowest-first,
        // so one opened concurrently lands just above the highest one now.
        let highest = fs::read_dir("/dev/fd")
            .ok()
            .and_then(|d| {
                d.flatten()
                    .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
                    .max()
            })
            .unwrap_or(1024);
        let limit = highest + 1 + 256;
        // SAFETY: the closure runs between fork and exec and calls only
        // `fcntl`, which is async-signal-safe; it captures an integer and
        // allocates nothing. Marking (not closing) keeps std's own exec-error
        // pipe working. Hooks a caller adds later run after this one, so a
        // descriptor a test passes on purpose (t14's dup2) still reaches
        // the child.
        unsafe {
            cmd.pre_exec(move || {
                for fd in 3..limit {
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags >= 0 && flags & libc::FD_CLOEXEC == 0 {
                        libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                    }
                }
                Ok(())
            });
        }
    }
    cmd
}

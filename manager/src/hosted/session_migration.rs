//! Hosted-child Pi session files. Children started before `--session-dir` have
//! theirs in pi's default per-cwd directories; they belong in
//! `<home>/agents/sessions/`.

use std::fs;
use std::path::{Path, PathBuf};

/// The flat directory the extension passes as `--session-dir`.
pub fn archive_dir(home: &Path) -> PathBuf {
    home.join("agents").join("sessions")
}

/// The archived session file of child `id` (`<timestamp>_<id>.jsonl`).
fn archived_file(archive: &Path, id: &str) -> Option<PathBuf> {
    let suffix = format!("_{id}.jsonl");
    fs::read_dir(archive)
        .ok()?
        .flatten()
        .find(|e| e.file_name().to_string_lossy().ends_with(&suffix))
        .map(|e| e.path())
}

/// Point a child's stored or old-extension argv at its archived session.
/// Without this pi would not find the session and would start an empty one.
///
/// `--session-id X` without `--session-dir` gets the archive as its directory
/// when it holds X. `--session <path>` that is gone follows the file there.
/// `cwd` resolves a relative path.
pub fn normalize_argv(mut argv: Vec<String>, cwd: &str, archive: &Path) -> Vec<String> {
    let value_of = |flag: &str, argv: &[String]| {
        argv.iter()
            .position(|a| a == flag)
            .filter(|i| i + 1 < argv.len())
            .map(|i| i + 1)
    };
    if let Some(at) = value_of("--session", &argv) {
        let path = Path::new(cwd).join(&argv[at]);
        let moved = path.file_name().map(|name| archive.join(name));
        if let Some(moved) = moved.filter(|m| !path.exists() && m.exists()) {
            argv[at] = moved.to_string_lossy().into_owned();
        }
    } else if let Some(at) = value_of("--session-id", &argv) {
        if !argv.iter().any(|a| a == "--session-dir") && archived_file(archive, &argv[at]).is_some()
        {
            let dir = archive.to_string_lossy().into_owned();
            argv.splice(at + 1..at + 1, ["--session-dir".to_string(), dir]);
        }
    }
    argv
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pi-famulus-migrate-{tag}-{}-{}",
            std::process::id(),
            crate::proto::now_ms()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn argv_follows_an_archived_session() {
        let home = temp("argv");
        let archive = archive_dir(&home);
        fs::create_dir_all(&archive).unwrap();
        let moved = archive.join("2026-01-01_ch_0000000a.jsonl");
        fs::write(&moved, "{}").unwrap();
        let dir = archive.to_str().unwrap();
        let moved = moved.to_str().unwrap();
        let gone = home.join("old/2026-01-01_ch_0000000a.jsonl");
        let gone = gone.to_str().unwrap();
        let run = |parts: &[&str]| normalize_argv(argv(parts), "/w", &archive);

        // Stored or old-extension argv: the id, no directory.
        assert_eq!(
            run(&["pi", "--session-id", "ch_0000000a", "--name", "n"]),
            argv(&[
                "pi",
                "--session-id",
                "ch_0000000a",
                "--session-dir",
                dir,
                "--name",
                "n"
            ])
        );
        // A path to where the file was.
        assert_eq!(
            run(&["pi", "--session", gone]),
            argv(&["pi", "--session", moved])
        );
        // Nothing archived for them: unchanged.
        for parts in [
            vec!["pi", "--session-id", "ch_0000000b"],
            vec!["pi", "--session", "/nowhere/2026_ch_0000000b.jsonl"],
            vec![
                "pi",
                "--session-dir",
                "/elsewhere",
                "--session-id",
                "ch_0000000a",
            ],
        ] {
            assert_eq!(run(&parts), argv(&parts));
        }
        // A path that still exists is left alone.
        fs::create_dir_all(home.join("old")).unwrap();
        fs::write(gone, "{}").unwrap();
        assert_eq!(
            run(&["pi", "--session", gone]),
            argv(&["pi", "--session", gone])
        );
        let _ = fs::remove_dir_all(&home);
    }
}

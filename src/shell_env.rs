//! Gives the app the user's shell `PATH` when it was launched from the GUI.
//!
//! An app started from Finder, the Dock or Spotlight is spawned by
//! `launchd`, not by a shell, so it inherits launchd's minimal environment:
//! `PATH=/usr/bin:/bin:/usr/sbin:/sbin`. The agent CLIs are spawned by name
//! (`claude`, `pi`) and live in places like `~/.local/bin`, Homebrew's
//! prefix or an npm global prefix — and `pi` is a Node script whose
//! `#!/usr/bin/env node` shebang also needs `node` on `PATH`. None of those
//! are on launchd's `PATH`, so an installed app could not find either agent
//! while a `cargo run` from a terminal could. Linux desktop launchers have
//! the same problem whenever the `PATH` is set up in shell rc files.
//!
//! The fix is the one most GUI editors use: ask the user's login shell for
//! its `PATH` once at startup and adopt it. A few well-known install
//! directories are appended as a fallback for when the shell can't be asked.

use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Marks the `PATH` in the shell's output, so whatever the rc files print
/// (banners, `motd`, prompt setup) is ignored.
const MARKER: &str = "__MULTICODER_PATH__";

/// How long a slow rc file may delay startup before the probe is abandoned.
const TIMEOUT: Duration = Duration::from_secs(5);

/// Extends this process's `PATH` with the login shell's and common install
/// directories.
///
/// Must be called first thing in `main`, before any thread is spawned:
/// `set_var` is unsound while another thread might read the environment.
pub fn import_login_path() {
    // Started from a terminal (`cargo run`, or the binary run by hand): the
    // inherited `PATH` is already the shell's, so don't pay for a probe.
    if std::io::stdin().is_terminal() {
        return;
    }

    let current = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push = |dir: PathBuf| {
        if !dir.as_os_str().is_empty() && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    };

    if let Some(shell_path) = login_shell_path() {
        std::env::split_paths(&shell_path).for_each(&mut push);
    }
    std::env::split_paths(&current).for_each(&mut push);
    if let Some(home) = std::env::home_dir() {
        for rel in [
            ".local/bin",
            ".npm-global/bin",
            ".bun/bin",
            ".volta/bin",
            ".cargo/bin",
        ] {
            push(home.join(rel));
        }
    }
    for dir in ["/opt/homebrew/bin", "/usr/local/bin"] {
        push(PathBuf::from(dir));
    }

    if let Ok(joined) = std::env::join_paths(&dirs) {
        // SAFETY: called at the very start of `main`, before GPUI, tokio or
        // any other thread exists, so nothing can read the environment
        // concurrently.
        unsafe { std::env::set_var("PATH", joined) };
    }
}

/// Runs the user's shell as an interactive login shell — so both profile
/// and rc files are sourced, wherever the user set `PATH` — and reads the
/// `PATH` it ends up with. `None` if the shell fails or takes too long.
fn login_shell_path() -> Option<String> {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
    let script = format!("printf '{MARKER}%s{MARKER}' \"$PATH\"");
    let mut child = Command::new(&shell)
        .args(["-l", "-i", "-c", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let deadline = Instant::now() + TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }

    let mut out = String::new();
    child.stdout.take()?.read_to_string(&mut out).ok()?;
    parse_marked(&out)
}

/// Extracts the text between the first pair of markers.
fn parse_marked(out: &str) -> Option<String> {
    let start = out.find(MARKER)? + MARKER.len();
    let len = out[start..].find(MARKER)?;
    Some(out[start..start + len].to_owned()).filter(|path| !path.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rc_file_noise_around_the_path_is_ignored() {
        let out = format!("Welcome!\n{MARKER}/a/bin:/b/bin{MARKER}\nbye");
        assert_eq!(parse_marked(&out).as_deref(), Some("/a/bin:/b/bin"));
    }

    #[test]
    fn missing_or_empty_path_is_none() {
        assert_eq!(parse_marked("no markers here"), None);
        assert_eq!(parse_marked(&format!("{MARKER}{MARKER}")), None);
    }
}

//! A pane that records the raw bytes typed or pasted into it, for byte-exact
//! delivery tests. On whatever socket dir the caller's executor is pinned to
//! (tests pin a throwaway one), never the developer's server.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::TmuxExecutor;

/// Start the tmux session `name` whose pane writes every byte it receives to
/// the returned file, and wait until it is ready to: its terminal is raw (no
/// echo, CR kept as CR) and it has asked for bracketed paste, so
/// `paste-buffer -p` brackets what it pastes. The bracketed-paste request is
/// printed after `stty`, so seeing it is the readiness signal.
pub(crate) async fn start_recorder(tmux: &TmuxExecutor, dir: &Path, name: &str) -> PathBuf {
    start(tmux, dir, name, true).await
}

/// [`start_recorder`], but for a program that never asks for bracketed
/// paste. Ready once the output file exists: the shell opens `cat`'s
/// redirection only after `stty` has returned, and anything typed before
/// `cat` starts waits in the pane's terminal for it. (Polling
/// `#{pane_current_command}` for `cat` instead never matched on the macOS
/// CI runner, so it is not used.)
pub(crate) async fn start_plain_recorder(tmux: &TmuxExecutor, dir: &Path, name: &str) -> PathBuf {
    start(tmux, dir, name, false).await
}

async fn start(tmux: &TmuxExecutor, dir: &Path, name: &str, bracketed: bool) -> PathBuf {
    let out = dir.join(format!("{name}.received"));
    let request = if bracketed {
        "printf \"\\033[?2004h\"; "
    } else {
        ""
    };
    // The path is the inner script's `$0`, its own single-quoted word, so a
    // space or quote in it stays part of the path.
    let recorder = format!(
        "sh -c 'stty raw -echo; {request}exec cat > \"$0\"' '{}'",
        super::shell_escape_single_quote(&out.display().to_string())
    );
    tmux.create_session(name, dir, Some(&recorder))
        .await
        .expect("the isolated tmux server should accept a new session");
    for _ in 0..50 {
        let ready = if bracketed {
            tmux.display_format(name, "#{bracket_paste_flag}")
                .await
                .unwrap()
                .trim()
                == "1"
        } else {
            out.exists()
        };
        if ready {
            return out;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the recorder pane {name} never became ready");
}

/// Start the tmux session `name` whose program exits at once, and wait until
/// its pane is dead — kept open by `remain-on-exit`, with nothing reading it.
pub(crate) async fn start_exited(tmux: &TmuxExecutor, dir: &Path, name: &str) {
    tmux.create_session(name, dir, Some("true"))
        .await
        .expect("the isolated tmux server should accept a new session");
    for _ in 0..50 {
        if tmux.is_pane_dead(name).await.unwrap() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the pane {name}'s program never exited");
}

/// What the recorder writing to `out` has received once it holds at least
/// `len` bytes (or after five seconds, whatever it holds then), as text.
pub(crate) async fn received(out: &Path, len: usize) -> String {
    let mut bytes = Vec::new();
    for _ in 0..50 {
        bytes = std::fs::read(out).unwrap_or_default();
        if bytes.len() >= len {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// An executor on a throwaway socket dir under `dir`.
pub(crate) fn isolated(dir: &Path) -> TmuxExecutor {
    let sockets = dir.join("tmux");
    std::fs::create_dir_all(&sockets).unwrap();
    TmuxExecutor::new().with_tmux_tmpdir(Some(sockets))
}

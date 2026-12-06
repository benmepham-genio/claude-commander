//! Async tmux command executor with semaphore-controlled concurrency
//!
//! Provides non-blocking tmux command execution with:
//! - Semaphore to limit concurrent commands (default: 16)
//! - Timeout handling
//! - Structured output parsing

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::process::Command;
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tracing::{debug, instrument, warn};

use crate::error::{Result, TmuxError};
use crate::tmux::isolation::TmuxTmpdir;

/// Default maximum concurrent tmux commands
pub const DEFAULT_MAX_CONCURRENT: usize = 16;

/// Default command timeout
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// How many rounds [`TmuxExecutor::ready_for_input`] spends leaving a pane's
/// modes. One `copy-mode -q` leaves them all; the rest cover the fallback,
/// which leaves one at a time.
const MAX_MODE_EXITS: usize = 4;

/// What [`TmuxExecutor::execute_with_text`] records in place of the text it
/// sends.
const MESSAGE_PLACEHOLDER: &str = "<message>";

/// What [`TmuxExecutor::create_session`] records in place of the command it
/// launches, which carries the session's prompt.
const LAUNCH_COMMAND_PLACEHOLDER: &str = "<command>";

/// The tmux format [`TmuxExecutor::ready_for_input`] reads, parsed by
/// [`parse_pane_state`]. The fields are joined by `:` rather than spaces
/// because tmux expands a format variable it does not know to nothing:
/// `#{bracket_paste_flag}` is new in tmux 3.7, and on 3.6a this reads `0:0:`,
/// where a space-separated form collapses to two fields.
const PANE_STATE_FORMAT: &str = "#{pane_dead}:#{pane_in_mode}:#{bracket_paste_flag}";

/// What the readiness probe read from a pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PaneState {
    /// `#{pane_dead}` is set: the pane's program has exited. Or no pane
    /// matched the target, so every field is empty.
    Gone,
    /// `#{pane_in_mode}` counts at least one mode.
    InMode,
    /// Live and in no mode, with what its paste flag read.
    Ready { bracketed_paste: BracketedPaste },
}

/// What a pane's `#{bracket_paste_flag}` says about its program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BracketedPaste {
    /// The program has asked for bracketed paste.
    Requested,
    /// The program has not asked for it.
    NotRequested,
    /// The flag read empty: tmux before 3.7 has no such flag, so whether the
    /// program asked cannot be told.
    Unreported,
}

impl BracketedPaste {
    /// Whether a paste would reach the program bracketed. Only a flag that
    /// is set says so; an unreported one is treated as not.
    pub fn requested(self) -> bool {
        self == Self::Requested
    }
}

/// [`PANE_STATE_FORMAT`] as expanded by tmux, or `None` for output that is
/// not three `:`-separated fields of the expected shape.
fn parse_pane_state(shown: &str) -> Option<PaneState> {
    let mut fields = shown.trim_end_matches(['\r', '\n']).split(':');
    let (dead, in_mode, flag) = (fields.next()?, fields.next()?, fields.next()?);
    if fields.next().is_some() {
        return None;
    }
    let bracketed_paste = match flag {
        "1" => BracketedPaste::Requested,
        "0" => BracketedPaste::NotRequested,
        "" => BracketedPaste::Unreported,
        _ => return None,
    };
    // `#{pane_dead}` exists in every tmux, so an empty one means no pane was
    // found: tmux 3.7c answers `display-message -p -t '=missing:'` with exit
    // status 0 and every field empty (`::`).
    if dead == "1" || (dead.is_empty() && in_mode.is_empty() && flag.is_empty()) {
        return Some(PaneState::Gone);
    }
    match (dead, in_mode.parse::<u32>().ok()?) {
        ("0", 0) => Some(PaneState::Ready { bracketed_paste }),
        ("0", _) => Some(PaneState::InMode),
        _ => None,
    }
}

/// `args` with its last element replaced by `placeholder`: how a command
/// whose last argument must not be recorded is shown (see
/// [`TmuxExecutor::run`]).
fn last_replaced<'a>(args: &[&'a str], placeholder: &'a str) -> Vec<&'a str> {
    match args.split_last() {
        Some((_, head)) => head.iter().copied().chain([placeholder]).collect(),
        None => Vec::new(),
    }
}

/// Whether a session's pane can take input, from
/// [`TmuxExecutor::ready_for_input`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneReadiness {
    /// Nothing is running to read it: the pane's program has exited (panes
    /// are kept with `remain-on-exit`, so a dead one lingers, and tmux drops
    /// keys sent to it without an error), or the session itself is gone.
    Gone,
    /// The pane is out of every mode and its program is running.
    /// `bracketed_paste` is whether that program has asked for bracketed
    /// paste, as far as the tmux can tell.
    Ready { bracketed_paste: BracketedPaste },
}

/// Tries [`TmuxExecutor::execute_past_server_exit`] makes when it catches the
/// tmux server mid-shutdown, and the pause between them. A server exits within
/// milliseconds of losing its last session, so 10 × 50ms is ample.
const SERVER_EXIT_ATTEMPTS: u32 = 10;
const SERVER_EXIT_RETRY_DELAY: Duration = Duration::from_millis(50);

/// Async tmux command executor
///
/// Uses a semaphore to limit concurrent tmux commands, preventing
/// resource exhaustion when managing many sessions.
#[derive(Clone)]
pub struct TmuxExecutor {
    /// Semaphore for concurrency control
    semaphore: Arc<Semaphore>,
    /// Command timeout
    timeout: Duration,
    /// When set, every spawned tmux command is pinned onto this socket dir
    /// (`TMUX_TMPDIR=<dir>`, `$TMUX`/`$TMUX_PANE` stripped) so it hits a
    /// throwaway per-test server rather than the real one. `None` in normal use
    /// leaves the environment untouched. See [`Config::tmux_tmpdir`](crate::config::Config::tmux_tmpdir).
    tmux_tmpdir: Option<PathBuf>,
}

impl TmuxExecutor {
    /// Create a new executor with default settings
    pub fn new() -> Self {
        Self::with_max_concurrent(DEFAULT_MAX_CONCURRENT)
    }

    /// Create an executor with custom concurrency limit
    pub fn with_max_concurrent(max_concurrent: usize) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(max_concurrent)),
            timeout: DEFAULT_TIMEOUT,
            tmux_tmpdir: None,
        }
    }

    /// Set the command timeout
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Isolate every spawned tmux command onto `dir` (for hermetic tests/e2e).
    /// `None` (the default) leaves the environment untouched.
    pub fn with_tmux_tmpdir(mut self, dir: Option<PathBuf>) -> Self {
        self.tmux_tmpdir = dir;
        self
    }

    /// Build a `tmux` command, applying socket-dir isolation when configured.
    /// The single construction seam every spawn goes through, so the isolation
    /// env trio can never be applied inconsistently (CLAUDE.md: minimise
    /// duplication).
    fn command(&self) -> Command {
        Command::new("tmux").with_tmux_tmpdir(self.tmux_tmpdir.as_deref())
    }

    /// Check if tmux is installed and accessible
    pub async fn check_installed(&self) -> Result<()> {
        let output = self
            .command()
            .arg("-V")
            .output()
            .await
            .map_err(|_| TmuxError::NotInstalled)?;

        if output.status.success() {
            let version = String::from_utf8_lossy(&output.stdout);
            debug!("tmux version: {}", version.trim());
            Ok(())
        } else {
            Err(TmuxError::NotInstalled.into())
        }
    }

    /// Execute a tmux command and return its output
    pub async fn execute(&self, args: &[&str]) -> Result<String> {
        self.run(args, args).await
    }

    /// [`Self::execute`] for a command whose last argument is text meant for
    /// a pane (a message, which may be a pasted secret). The text is left out
    /// of everything recorded about the command — the error's `command` and
    /// the tracing span's `args` — and [`MESSAGE_PLACEHOLDER`] stands in for
    /// it, so a failed delivery never reads the message back.
    async fn execute_with_text(&self, args: &[&str]) -> Result<String> {
        self.run(args, &last_replaced(args, MESSAGE_PLACEHOLDER))
            .await
    }

    /// Run `tmux args`, recording it as `tmux shown` in its span and in any
    /// error it returns.
    #[instrument(skip_all, fields(args = ?shown))]
    async fn run(&self, args: &[&str], shown: &[&str]) -> Result<String> {
        // Acquire semaphore permit
        let _permit = self
            .semaphore
            .acquire()
            .await
            .map_err(|_| TmuxError::SemaphoreError)?;

        // Build command
        let mut cmd = self.command();
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        // Execute with timeout
        let result = timeout(self.timeout, cmd.output()).await;

        match result {
            Ok(Ok(output)) => {
                if output.status.success() {
                    Ok(String::from_utf8_lossy(&output.stdout).to_string())
                } else {
                    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
                    Err(TmuxError::CommandFailed {
                        command: format!("tmux {}", shown.join(" ")),
                        stderr,
                    }
                    .into())
                }
            }
            Ok(Err(e)) => {
                warn!("tmux command failed to execute: {}", e);
                Err(TmuxError::ExecFailed {
                    command: format!("tmux {}", shown.join(" ")),
                    reason: e.to_string(),
                }
                .into())
            }
            Err(_) => Err(TmuxError::Timeout(self.timeout).into()),
        }
    }

    /// [`Self::execute`], retried briefly while the tmux server is shutting down.
    ///
    /// `kill-session` on a server's last session returns while that server is
    /// still exiting, and a command that connects in that window fails with
    /// "server exited unexpectedly" (see [`stderr_means_server_exiting`]) instead
    /// of running. The server signals nothing a client could await, so this
    /// polls: once it has gone, the next attempt gets a real answer (or starts a
    /// fresh server, for a command chain beginning `start-server`). Any other
    /// failure, or one that outlasts the retries, is returned as is.
    async fn execute_past_server_exit(&self, args: &[&str]) -> Result<String> {
        self.run_past_server_exit(args, args).await
    }

    /// [`Self::execute_past_server_exit`], recording the command as `shown`
    /// (see [`Self::run`]).
    async fn run_past_server_exit(&self, args: &[&str], shown: &[&str]) -> Result<String> {
        let mut attempt = 1;
        loop {
            match self.run(args, shown).await {
                Err(crate::error::Error::Tmux(TmuxError::CommandFailed { stderr, .. }))
                    if stderr_means_server_exiting(&stderr) && attempt < SERVER_EXIT_ATTEMPTS =>
                {
                    debug!(attempt, ?shown, "tmux server was exiting; retrying");
                    tokio::time::sleep(SERVER_EXIT_RETRY_DELAY).await;
                    attempt += 1;
                }
                result => return result,
            }
        }
    }

    /// Check if a tmux session exists
    pub async fn session_exists(&self, session_name: &str) -> Result<bool> {
        // Past a server exit: a probe straight after the server's last session
        // was killed (every revive path probes first) otherwise reports "server
        // exited unexpectedly" rather than an answer. Pinned by the integration
        // test `probing_the_only_session_survives_server_shutdown`.
        let result = self
            .execute_past_server_exit(&["has-session", "-t", &exact_target(session_name)])
            .await;
        match result {
            Ok(_) => Ok(true),
            // `has-session` exits non-zero both when the session is genuinely
            // gone AND when tmux itself hits a transient failure (e.g. the
            // server crashes, or a sibling command exhausted file descriptors
            // and left the server in a bad state). Only the former means the
            // session doesn't exist. Treating the latter as "absent" makes the
            // reconciler mark live sessions Stopped — see `stderr_means_session_absent`.
            Err(crate::error::Error::Tmux(TmuxError::CommandFailed { stderr, .. }))
                if stderr_means_session_absent(&stderr) =>
            {
                Ok(false)
            }
            // Launch failures (`ExecFailed`), timeouts, and unrecognised
            // command failures tell us nothing about the session's existence,
            // so we propagate them rather than guessing it's gone.
            Err(e) => Err(e),
        }
    }

    /// Create a new tmux session
    ///
    /// Sets `remain-on-exit on` so that if the command exits or crashes,
    /// the pane stays open showing the exit status rather than disappearing.
    pub async fn create_session(
        &self,
        session_name: &str,
        working_dir: &std::path::Path,
        command: Option<&str>,
    ) -> Result<()> {
        let working_dir_str = working_dir.to_str().unwrap_or(".");

        // tmux unconditionally sets `TERM_PROGRAM=tmux` for processes inside a
        // pane (and `-e` cannot override it), which causes Claude Code to
        // report `terminal.type=tmux` in its OpenTelemetry metrics. Prefix the
        // launched command with explicit env assignments so child processes
        // (the shell, then `claude` itself) see Claude Commander instead.
        let version = env!("CARGO_PKG_VERSION");
        let wrapped_cmd = command.map(|cmd| {
            format!("TERM_PROGRAM=claude-commander TERM_PROGRAM_VERSION={version} {cmd}")
        });

        // Enable remain-on-exit globally BEFORE the new session's pane is
        // born, in the SAME tmux invocation as new-session. If we set the
        // option in a separate tmux call, two failure modes appear in
        // environments without a pre-existing tmux server (e.g. CI):
        //   1. `set-option -g` doesn't auto-start the server, so it fails
        //      with "error connecting to /tmp/tmux-1001/default".
        //   2. If we instead set remain-on-exit per-session AFTER
        //      new-session, a fast-exiting command (e.g. non-interactive
        //      `bash` with no controlling tty) can close the only pane,
        //      end the session, and shut the server down before the
        //      follow-up set-option call runs.
        // Chaining `start-server`, `set-option -g`, and `new-session` into
        // a single tmux invocation sidesteps both: the server is alive
        // when set-option runs, and the new pane inherits the option from
        // the moment it's created.
        let mut args: Vec<&str> = vec![
            "start-server",
            ";",
            "set-option",
            "-g",
            "remain-on-exit",
            "on",
            ";",
            "new-session",
            "-d",
            "-s",
            session_name,
            "-c",
            working_dir_str,
            "-x",
            "200",
            "-y",
            "50",
        ];
        // The launch command carries the session's prompt, which can be a
        // pasted secret, so a failure records a placeholder in its place.
        let shown = match wrapped_cmd.as_deref() {
            Some(cmd) => {
                args.push(cmd);
                last_replaced(&args, LAUNCH_COMMAND_PLACEHOLDER)
            }
            None => args.clone(),
        };

        // A recreate straight after the server's last session was killed (every
        // restart path) can reach the dying server; once it has gone,
        // `start-server` starts a fresh one. Pinned by the integration test
        // `recreating_the_only_session_survives_server_shutdown`.
        self.run_past_server_exit(&args, &shown).await?;

        let target = exact_target(session_name);
        // Enable mouse support so scroll wheel enters copy mode for scrollback
        self.execute(&["set-option", "-t", &target, "mouse", "on"])
            .await?;

        // Increase scrollback buffer for long Claude sessions
        self.execute(&["set-option", "-t", &target, "history-limit", "50000"])
            .await?;

        Ok(())
    }

    /// Kill a tmux session
    pub async fn kill_session(&self, session_name: &str) -> Result<()> {
        self.execute(&["kill-session", "-t", &exact_target(session_name)])
            .await?;
        Ok(())
    }

    /// List all tmux sessions
    pub async fn list_sessions(&self) -> Result<Vec<String>> {
        let output = self
            .execute(&["list-sessions", "-F", "#{session_name}"])
            .await?;

        Ok(output.lines().map(String::from).collect())
    }

    /// Check if a pane is dead (program has exited)
    pub async fn is_pane_dead(&self, session_name: &str) -> Result<bool> {
        let output = self
            .execute(&[
                "list-panes",
                "-t",
                &exact_target(session_name),
                "-F",
                "#{pane_dead}",
            ])
            .await?;

        // Returns "1" if pane is dead, "0" if alive
        Ok(output.trim() == "1")
    }

    /// Whether any client is currently attached to the session. Used by the
    /// hibernation policy to avoid stopping a session the user is viewing.
    /// `#{session_attached}` is the count of attached clients, so any non-zero
    /// value means attached. Callers should treat an `Err` conservatively (as
    /// attached) so a detection failure never triggers hibernation.
    pub async fn is_session_attached(&self, session_name: &str) -> Result<bool> {
        let output = self
            .display_format(session_name, "#{session_attached}")
            .await?;
        Ok(parse_session_attached(&output))
    }

    /// The tmux `format` (`#{…}`) expanded for the session's pane
    /// (`display-message -p`).
    pub async fn display_format(&self, session_name: &str, format: &str) -> Result<String> {
        self.execute(&[
            "display-message",
            "-p",
            "-t",
            &exact_target(session_name),
            format,
        ])
        .await
    }

    /// Send keys to a tmux session
    pub async fn send_keys(&self, session_name: &str, keys: &str) -> Result<()> {
        self.execute(&["send-keys", "-t", &exact_target(session_name), keys])
            .await?;
        Ok(())
    }

    /// Make the target's pane ready to receive text, and report whether
    /// anything is running there to receive it ([`PaneReadiness`]) and whether
    /// that program has asked for bracketed paste.
    ///
    /// A pane whose program has exited is [`PaneReadiness::Gone`]: sessions keep
    /// their panes with `remain-on-exit`, and tmux drops keys sent to a dead
    /// pane with exit status 0, so typing into one would look delivered. So
    /// is a session that no longer exists. `#{pane_dead}` (tmux(1) 3.7c
    /// FORMATS: "1 if pane is dead") is read in the same `display-message` as
    /// the rest; checked against a pane whose program had exited, which reads
    /// `1:0:1` for [`PANE_STATE_FORMAT`] while
    /// `send-keys -l` to it exits 0 and delivers nothing.
    ///
    /// Takes the pane out of every mode it is in — copy mode (someone
    /// scrolled back), a tree chooser, view mode — so that keys sent to it
    /// reach its program rather than the mode's key table, where a typed
    /// message would be read as copy-mode commands and its Enter would copy
    /// a selection. `#{pane_in_mode}` counts the modes stacked on the pane,
    /// and `copy-mode -q` cancels all of them (tmux(1) 3.7c, copy-mode: "-q
    /// cancels copy mode and any other modes"); checked on a pane in copy mode
    /// with `choose-tree` opened over it, which reads 2 and then 0. Where `-q`
    /// is refused, `send-keys -X cancel` leaves one copy mode at a time, so
    /// the count is re-read each round.
    ///
    /// The paste flag (`#{bracket_paste_flag}`, tmux(1) 3.7c FORMATS: "Pane
    /// bracketed paste flag") is read in the same `display-message` as the
    /// mode count, so a live pane in no mode costs one round trip. Only when
    /// it is set does [`Self::paste_text`] bracket what it pastes; otherwise
    /// each pasted newline reaches the program as Enter. tmux before 3.7 has
    /// no such flag and expands it to nothing, which reads as
    /// [`BracketedPaste::Unreported`]: such a pane takes one-line text but
    /// never a paste, and the refusal says tmux could not tell.
    pub async fn ready_for_input(&self, session_name: &str) -> Result<PaneReadiness> {
        match self.leave_modes(session_name).await {
            Err(e) if error_means_session_absent(&e) => Ok(PaneReadiness::Gone),
            result => result,
        }
    }

    /// [`Self::ready_for_input`]'s body; a session that is not there fails
    /// here as tmux's "can't find session".
    async fn leave_modes(&self, session_name: &str) -> Result<PaneReadiness> {
        let target = exact_target(session_name);
        let target = target.as_str();
        for _ in 0..MAX_MODE_EXITS {
            let shown = self.display_format(session_name, PANE_STATE_FORMAT).await?;
            match parse_pane_state(&shown) {
                Some(PaneState::Gone) => return Ok(PaneReadiness::Gone),
                Some(PaneState::Ready { bracketed_paste }) => {
                    return Ok(PaneReadiness::Ready { bracketed_paste });
                }
                Some(PaneState::InMode) => {}
                None => {
                    return Err(TmuxError::CommandFailed {
                        command: format!("tmux display-message -p -t {target} {PANE_STATE_FORMAT}"),
                        stderr: format!("unexpected pane state {:?}", shown.trim_end()),
                    }
                    .into());
                }
            }
            if self
                .execute(&["copy-mode", "-q", "-t", target])
                .await
                .is_err()
            {
                self.execute(&["send-keys", "-t", target, "-X", "cancel"])
                    .await?;
            }
        }
        Err(TmuxError::CommandFailed {
            command: format!("tmux copy-mode -q -t {target}"),
            stderr: format!(
                "the pane is still in a mode after {MAX_MODE_EXITS} attempts to leave it"
            ),
        }
        .into())
    }

    /// Send `text` to a session's pane as **literal** input (`send-keys -l`), so
    /// no character is interpreted as a tmux key name — the text lands in the
    /// pane's input verbatim. `--` guards against any leading `-` in `text`
    /// being parsed as an option. Used to inject a pasted-image file path into
    /// the Claude prompt; deliberately sends no Enter.
    pub async fn send_keys_literal(&self, session_name: &str, text: &str) -> Result<()> {
        let text = protect_trailing_semicolon(text);
        self.execute_with_text(&[
            "send-keys",
            "-t",
            &exact_target(session_name),
            "-l",
            "--",
            &text,
        ])
        .await?;
        Ok(())
    }

    /// Paste `text` into a session's pane as one paste (see [`needs_paste`];
    /// check [`Self::ready_for_input`] first): through a uniquely
    /// named tmux buffer, then `paste-buffer -p -r -d`. Used for text that
    /// typing would mangle — a newline typed into a pane is Enter, so a
    /// multi-line message would submit at its first line break.
    ///
    /// Per tmux(1) 3.7c, `paste-buffer`: `-p` wraps the paste in bracketed
    /// paste codes *if the application has requested bracketed paste mode*,
    /// so an agent TUI reads the newlines as line breaks in its input; `-r`
    /// keeps each LF as LF rather than the default replacement with CR (Enter);
    /// `-d` deletes the buffer afterwards. Checked against a pane that enables
    /// mode 2004 and dumps its input: it receives `ESC[200~`, the text with its
    /// LFs and tabs intact, then `ESC[201~`. Sends no Enter.
    pub async fn paste_text(&self, session_name: &str, text: &str) -> Result<()> {
        let buffer = format!("cc-paste-{}", uuid::Uuid::new_v4().simple());
        let text = protect_trailing_semicolon(text);
        self.execute_with_text(&["set-buffer", "-b", &buffer, "--", &text])
            .await?;
        let pasted = self
            .execute(&[
                "paste-buffer",
                "-p",
                "-r",
                "-d",
                "-b",
                &buffer,
                "-t",
                &exact_target(session_name),
            ])
            .await;
        if pasted.is_err() {
            // `-d` only runs on a paste that happened; don't leave the
            // message sitting in the server's buffer list.
            let _ = self.execute(&["delete-buffer", "-b", &buffer]).await;
        }
        pasted.map(|_| ())
    }

    /// Configure the status bar for a CC tmux session.
    ///
    /// Shows branch name, optional PR badge, and key hints. Style is set by
    /// `StatusBarInfo::status_style`. Errors are logged but not propagated.
    pub async fn configure_status_bar(&self, session_name: &str, info: &StatusBarInfo) {
        let left = info.format_left();
        let right = info.format_right();

        let options: &[(&str, &str)] = &[
            ("status-style", &info.status_style),
            ("status-left", &left),
            ("status-left-length", "200"),
            ("status-right", &right),
            // Suppress the default window list so only our left/right content shows
            ("window-status-format", ""),
            ("window-status-current-format", ""),
        ];

        let target = exact_target(session_name);
        for (key, value) in options {
            if let Err(e) = self
                .execute(&["set-option", "-t", &target, key, value])
                .await
            {
                warn!(
                    "Failed to set tmux {} for session {}: {}",
                    key, session_name, e
                );
            }
        }
    }

    /// Capture the content of a tmux pane
    pub async fn capture_pane(
        &self,
        session_name: &str,
        start_line: Option<i32>,
        end_line: Option<i32>,
    ) -> Result<String> {
        // -p: output to stdout, -e: include escape sequences (ANSI colors)
        let target = exact_target(session_name);
        let mut args = vec!["capture-pane", "-t", &target, "-p", "-e"];

        let start_str;
        let end_str;

        if let Some(start) = start_line {
            start_str = start.to_string();
            args.push("-S");
            args.push(&start_str);
        }

        if let Some(end) = end_line {
            end_str = end.to_string();
            args.push("-E");
            args.push(&end_str);
        }

        self.execute(&args).await
    }
}

/// The `-t` target that names exactly the tmux session `session_name` — and,
/// for a command that targets a window or pane, that session's current window
/// and its active pane.
///
/// A bare `-t name` is not exact. tmux(1) 3.7c, "target-session", tries a
/// name "as, in order: … An exact name of a session … The start of a session
/// name … A glob(7) pattern", and "If the session name is prefixed with an
/// ‘=’, only an exact match is accepted". So with `cc-abcd1234` gone, `-t
/// cc-abcd1234` resolves to its shell `cc-abcd1234-sh`, and a message meant
/// for the agent lands there. The trailing `:` makes it a session with an
/// empty window part — the form a window or pane target takes ("in the form
/// session:window"; "If the pane index is omitted, the currently active
/// pane"); a bare `=name` there is read as a *window* name instead. Checked
/// on an isolated tmux 3.7c server, with only `cc-x-sh` alive: `-t =cc-x:`
/// is refused ("can't find session: cc-x") by has-session, list-panes and the
/// rest, where `-t cc-x` reaches `cc-x-sh`; and `-t =cc-x-sh:` works for every
/// command used here (has-session, kill-session, set-option, list-panes,
/// display-message, send-keys, copy-mode, paste-buffer, capture-pane,
/// resize-window, list-clients). Pinned by
/// `a_missing_session_never_resolves_to_its_shell`. `display-message` alone
/// does not fail on a missing target: it prints an empty line.
pub fn exact_target(session_name: &str) -> String {
    format!("={session_name}:")
}

/// `s` made safe inside a single-quoted shell word: each `'` closes the
/// quote, adds an escaped `'` and reopens it. For the command strings tmux
/// hands to a shell (a pane's launch command).
pub(crate) fn shell_escape_single_quote(s: &str) -> String {
    s.replace('\'', "'\\''")
}

/// Info used to render a per-session tmux status bar.
#[derive(Debug, Clone)]
pub struct StatusBarInfo {
    /// Branch name for this session
    pub branch: String,
    /// GitHub PR number, if one exists
    pub pr_number: Option<u32>,
    /// Whether the PR has been merged
    pub pr_merged: bool,
    /// tmux status-style value (e.g. "bg=colour236,fg=colour252")
    pub status_style: String,
    /// Whether this status bar is for a shell session (changes Ctrl-\ hint)
    pub is_shell: bool,
    /// Project name (shown as a prefix)
    pub project_name: String,
    /// Label of the project's workspace, shown before the project name.
    /// `None` hides it — the host has only Main, so there is nothing to tell
    /// apart (workspace UI stays hidden until a second workspace exists).
    pub workspace: Option<String>,
}

impl StatusBarInfo {
    const SEP: &'static str = " \u{2502} ";

    /// Format the left side of the status bar.
    ///
    /// The branch (the session's identity) is bold; the project and workspace
    /// are plain context. Key labels are bold too, and fields are split by
    /// box-drawing separators (`│`).
    /// `#` is escaped to `##` for tmux format safety.
    pub fn format_left(&self) -> String {
        let safe_branch = self.branch.replace('#', "##");
        let pr = match self.pr_number {
            Some(n) if self.pr_merged => format!("{}PR ##{} merged", Self::SEP, n),
            Some(n) => format!("{}PR ##{}", Self::SEP, n),
            None => String::new(),
        };
        let toggle_hint = if self.is_shell { "agent" } else { "shell" };
        let workspace = self
            .workspace
            .as_deref()
            .map(|w| format!(" {}{}", w.replace('#', "##"), Self::SEP.trim_end()))
            .unwrap_or_default();
        format!(
            "{workspace} {}{}#[bold]{}#[nobold]{}{sep}#[bold]Ctrl-q#[nobold]: detach{sep}#[bold]Ctrl-\\#[nobold]: {}{sep}#[bold]Ctrl-Space#[nobold]: switch ",
            self.project_name,
            Self::SEP,
            safe_branch,
            pr,
            toggle_hint,
            sep = Self::SEP,
        )
    }

    /// Format the right side of the status bar (currently empty).
    pub fn format_right(&self) -> String {
        String::new()
    }
}

impl Default for TmuxExecutor {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether a non-zero `tmux has-session` stderr means the session genuinely
/// does not exist (as opposed to a transient tmux failure).
///
/// tmux prints `can't find session: NAME` when the target session is absent,
/// and `no server running on PATH` when there's no server at all (so, no
/// sessions). When the server is running but has *no sessions left* (e.g. the
/// only session was just killed), `has-session -t NAME` can't anchor the target
/// and fails with `no current target` / `no current session` instead — which
/// still means the named session doesn't exist. Anything else — `server exited
/// unexpectedly`, `lost server`, resource errors — is a failure we must NOT
/// mistake for absence, or the state reconciler will wrongly mark a live
/// session as Stopped.
fn stderr_means_session_absent(stderr: &str) -> bool {
    let s = stderr.to_ascii_lowercase();
    if s.contains("can't find session")
        || s.contains("no server running")
        || s.contains("no current target")
        || s.contains("no current session")
    {
        return true;
    }
    // No tmux server has started at all: the socket file is missing, so
    // `has-session` fails with `error connecting to <socket> (No such file or
    // directory)`. No server means no session can exist — distinct from a
    // transient connection failure (e.g. "connection refused"), which we still
    // propagate rather than mistake for absence.
    s.contains("error connecting to") && s.contains("no such file")
}

/// Whether `err` is a tmux command that failed because its session does not
/// exist ([`stderr_means_session_absent`]).
pub(crate) fn error_means_session_absent(err: &crate::error::Error) -> bool {
    matches!(
        err,
        crate::error::Error::Tmux(TmuxError::CommandFailed { stderr, .. })
            if stderr_means_session_absent(stderr)
    )
}

/// Whether a failed tmux command's stderr says the server it connected to
/// went away mid-command — what a client sees when it reaches a server that is
/// shutting down after losing its last session.
fn stderr_means_server_exiting(stderr: &str) -> bool {
    let s = stderr.to_ascii_lowercase();
    s.contains("server exited unexpectedly") || s.contains("lost server")
}

/// Parse tmux's `#{session_attached}` client count into "is a client attached".
///
/// Conservative on unexpected output: an empty or unparsable value (seen on
/// some tmux versions / client-handoff edge states) counts as **attached**, so
/// a glitch never lets the hibernation loop kill a session out from under a
/// user. The `execute` error path is likewise treated as attached by callers
/// (`unwrap_or(true)`); this keeps the Ok-but-garbage path equally safe.
fn parse_session_attached(output: &str) -> bool {
    output.trim().parse::<u32>().map(|n| n > 0).unwrap_or(true)
}

/// `text` as a tmux argument that tmux hands back unchanged.
///
/// tmux parses its argv into commands, and an argument whose last character
/// is `;` ends a command: the `;` is dropped, and `--` does not prevent it.
/// The escape is a trailing `\;`, which tmux turns into `;`. Only the end of
/// the argument is examined (tmux 3.7c, checked with `set-buffer`/`show-buffer`:
/// `a;` → `a`, `a\;` → `a;`, `a;;` → `a;`, `mid\;dle` unchanged), so
/// replacing a final `;` with `\;` round-trips every text exactly, including
/// one already ending in `\;` (`a\\;` → `a\;`). Pinned by
/// `text_ending_in_a_semicolon_arrives_exactly`.
fn protect_trailing_semicolon(text: &str) -> std::borrow::Cow<'_, str> {
    match text.strip_suffix(';') {
        Some(rest) => format!("{rest}\\;").into(),
        None => text.into(),
    }
}

/// Whether `text` must be pasted ([`TmuxExecutor::paste_text`]) rather than
/// typed: a newline typed into a pane is Enter, and a tab is a completion key
/// in most agent TUIs.
pub fn needs_paste(text: &str) -> bool {
    text.contains(['\n', '\t'])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tmux::test_pane;

    #[test]
    fn parse_session_attached_counts() {
        assert!(parse_session_attached("1"));
        assert!(parse_session_attached("2"));
        assert!(!parse_session_attached("0"));
        assert!(!parse_session_attached(" 0\n"));
        assert!(parse_session_attached(" 1 "));
    }

    #[test]
    fn parse_session_attached_unparsable_is_conservatively_attached() {
        // Empty / non-numeric output must NOT read as unattached, or a
        // detection glitch could hibernate a session under an attached user.
        assert!(parse_session_attached(""));
        assert!(parse_session_attached("   "));
        assert!(parse_session_attached("garbage"));
    }

    #[tokio::test]
    async fn test_executor_creation() {
        let executor = TmuxExecutor::new();
        assert_eq!(executor.timeout, DEFAULT_TIMEOUT);
    }

    #[tokio::test]
    async fn test_executor_with_custom_settings() {
        let executor = TmuxExecutor::with_max_concurrent(8).with_timeout(Duration::from_secs(10));

        assert_eq!(executor.timeout, Duration::from_secs(10));
    }

    #[test]
    fn command_isolates_tmux_env_when_socket_dir_set() {
        use std::ffi::OsStr;

        let dir = PathBuf::from("/socket/dir");
        let executor = TmuxExecutor::new().with_tmux_tmpdir(Some(dir.clone()));
        let cmd = executor.command();
        let envs: Vec<(&OsStr, Option<&OsStr>)> = cmd.as_std().get_envs().collect();

        // TMUX_TMPDIR points the client at the isolated socket dir.
        assert!(
            envs.contains(&(OsStr::new("TMUX_TMPDIR"), Some(dir.as_os_str()))),
            "TMUX_TMPDIR must be set to the socket dir, got {envs:?}"
        );
        // $TMUX / $TMUX_PANE must be stripped (recorded as a removal → `None`),
        // or an inherited live server would win over TMUX_TMPDIR.
        assert!(
            envs.contains(&(OsStr::new("TMUX"), None)),
            "TMUX must be removed, got {envs:?}"
        );
        assert!(
            envs.contains(&(OsStr::new("TMUX_PANE"), None)),
            "TMUX_PANE must be removed, got {envs:?}"
        );
    }

    #[test]
    fn command_leaves_env_untouched_without_socket_dir() {
        let executor = TmuxExecutor::new();
        let cmd = executor.command();
        assert_eq!(
            cmd.as_std().get_envs().count(),
            0,
            "normal (TUI/CLI) mode must not tamper with the tmux environment"
        );
    }

    #[test]
    fn stderr_no_running_server_reads_as_session_absent() {
        // tmux's explicit phrasings.
        assert!(stderr_means_session_absent(
            "can't find session: cc-commander"
        ));
        assert!(stderr_means_session_absent(
            "no server running on /tmp/tmux-1001/default"
        ));
        // No server socket at all (fresh CI runner with no tmux server): this
        // must read as absent so `session_exists` returns Ok(false) and
        // `ensure_session` can create the session instead of erroring.
        assert!(stderr_means_session_absent(
            "error connecting to /tmp/tmux-1001/default (No such file or directory)"
        ));
        // Server up but no sessions left (the only one was just killed): tmux
        // can't resolve the target and says "no current target" rather than
        // "can't find session". Still means the session is absent — must read
        // as such so `ensure_session` recreates instead of erroring.
        assert!(stderr_means_session_absent("no current target"));
        assert!(stderr_means_session_absent("no current session"));
        // A transient connection failure tells us nothing about existence —
        // never mistake it for absence.
        assert!(!stderr_means_session_absent(
            "error connecting to /tmp/tmux-1001/default (Connection refused)"
        ));
        assert!(!stderr_means_session_absent("some unrelated tmux error"));
    }

    #[test]
    fn only_multi_line_or_tabbed_text_is_pasted() {
        assert!(!needs_paste("one line"));
        assert!(needs_paste("two\nlines"));
        assert!(needs_paste("a\ttab"));
    }

    /// `paste_text` delivers text as one bracketed paste with its newlines and
    /// tabs intact — no LF turned into the CR that is Enter — so an agent that
    /// asked for bracketed paste reads the whole message as input, and only
    /// the Enter sent after it submits. The pane is a stand-in that requests
    /// bracketed paste (mode 2004) and records the raw bytes it receives. On a
    /// throwaway tmux server (`TMUX_TMPDIR` under a temp dir, `$TMUX`
    /// stripped).
    #[tokio::test]
    async fn paste_text_is_one_bracketed_paste_with_newlines_intact() {
        let dir = tempfile::TempDir::new().unwrap();
        let tmux = test_pane::isolated(dir.path());
        let out = test_pane::start_recorder(&tmux, dir.path(), "cc-paste").await;
        let text = "echo one\n\techo two";
        let expected = format!("\x1b[200~{text}\x1b[201~\r");

        tmux.paste_text("cc-paste", text).await.unwrap();
        tmux.send_keys("cc-paste", "Enter").await.unwrap();
        assert_eq!(test_pane::received(&out, expected.len()).await, expected);
        tmux.kill_session("cc-paste").await.unwrap();
    }

    /// tmux reads an argument ending in `;` as a command separator and drops
    /// the `;` — `--` does not stop it — and turns a trailing `\;` into `;`.
    /// Typed and pasted text must come through byte for byte all the same,
    /// whatever it ends with, and a `\;` or `;` inside it is untouched.
    #[tokio::test]
    async fn text_ending_in_a_semicolon_arrives_exactly() {
        let dir = tempfile::TempDir::new().unwrap();
        let tmux = test_pane::isolated(dir.path());
        let cases = ["ends;", "ends\\;", "ends;;", "mid\\;dle;x", ";", "\\;"];

        let typed = test_pane::start_recorder(&tmux, dir.path(), "cc-typed").await;
        let mut expected = String::new();
        for text in cases {
            tmux.send_keys_literal("cc-typed", text).await.unwrap();
            tmux.send_keys("cc-typed", "Enter").await.unwrap();
            expected.push_str(text);
            expected.push('\r');
        }
        assert_eq!(test_pane::received(&typed, expected.len()).await, expected);

        let pasted = test_pane::start_recorder(&tmux, dir.path(), "cc-pasted").await;
        let mut expected = String::new();
        for text in cases.iter().map(|t| format!("line one;\n{t}")) {
            tmux.paste_text("cc-pasted", &text).await.unwrap();
            expected.push_str(&format!("\x1b[200~{text}\x1b[201~"));
        }
        assert_eq!(test_pane::received(&pasted, expected.len()).await, expected);
        tmux.kill_session("cc-typed").await.unwrap();
        tmux.kill_session("cc-pasted").await.unwrap();
    }

    /// A session's shell is `<name>-sh`, and tmux resolves a bare `-t name`
    /// by prefix when no session is named exactly that — so with the agent's
    /// session gone and its shell alive, a message would be typed into the
    /// shell and a probe would report the agent alive. Every command targets
    /// the exact name instead.
    #[tokio::test]
    async fn a_missing_session_never_resolves_to_its_shell() {
        let dir = tempfile::TempDir::new().unwrap();
        let tmux = test_pane::isolated(dir.path());
        let shell = test_pane::start_recorder(&tmux, dir.path(), "cc-x-sh").await;

        assert!(!tmux.session_exists("cc-x").await.unwrap());
        assert!(tmux.send_keys_literal("cc-x", "hi").await.is_err());
        assert!(tmux.paste_text("cc-x", "a\nb").await.is_err());
        assert!(tmux.send_keys("cc-x", "Enter").await.is_err());
        assert_eq!(
            tmux.ready_for_input("cc-x").await.unwrap(),
            PaneReadiness::Gone
        );
        assert!(tmux.is_pane_dead("cc-x").await.is_err());
        assert!(tmux.capture_pane("cc-x", None, None).await.is_err());
        assert!(tmux.kill_session("cc-x").await.is_err());

        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(std::fs::read_to_string(&shell).unwrap_or_default(), "");
        assert!(tmux.session_exists("cc-x-sh").await.unwrap());
        tmux.kill_session("cc-x-sh").await.unwrap();
    }

    /// A pane whose program has exited stays (`remain-on-exit`), and tmux
    /// drops what is typed into it without failing, so it must read as
    /// [`PaneReadiness::Gone`] rather than ready — or a message to it would be
    /// reported as delivered.
    #[tokio::test]
    async fn a_dead_pane_is_not_ready_for_input() {
        let dir = tempfile::TempDir::new().unwrap();
        let tmux = test_pane::isolated(dir.path());
        test_pane::start_exited(&tmux, dir.path(), "cc-dead").await;
        assert_eq!(
            tmux.ready_for_input("cc-dead").await.unwrap(),
            PaneReadiness::Gone
        );
        tmux.kill_session("cc-dead").await.unwrap();
    }

    /// A text-carrying command that fails says which command failed, but
    /// never with the text in it: a message can be a pasted secret, and the
    /// error reaches an HTTP body, an MCP answer and the logs.
    #[tokio::test]
    async fn a_failed_text_send_does_not_carry_the_text() {
        let dir = tempfile::TempDir::new().unwrap();
        // No server has started on this socket dir, so every command fails.
        let tmux = test_pane::isolated(dir.path());
        let secret = "sk-secret-token-1234";
        for err in [
            tmux.send_keys_literal("cc-none", secret).await.unwrap_err(),
            tmux.paste_text("cc-none", &format!("{secret}\nmore"))
                .await
                .unwrap_err(),
        ] {
            let shown = format!("{err} {err:?}");
            assert!(!shown.contains(secret), "{shown}");
            assert!(shown.contains(MESSAGE_PLACEHOLDER), "{shown}");
        }
    }

    /// The readiness probe's output on tmux 3.7, which has
    /// `#{bracket_paste_flag}`.
    #[test]
    fn pane_state_parses_tmux_3_7_output() {
        assert_eq!(
            parse_pane_state("0:0:1\n"),
            Some(PaneState::Ready {
                bracketed_paste: BracketedPaste::Requested
            })
        );
        assert_eq!(
            parse_pane_state("0:0:0\n"),
            Some(PaneState::Ready {
                bracketed_paste: BracketedPaste::NotRequested
            })
        );
    }

    /// Before tmux 3.7 `#{bracket_paste_flag}` does not exist and expands to
    /// nothing (seen on 3.6a: `0:0:`). That is a live pane in no mode whose
    /// paste flag is unknown — kept distinct from a clear flag, so a refusal
    /// can say the tmux could not tell — and it is not bracketed: a one-line
    /// message still goes, a multi-line one is refused. It is not a pane
    /// stuck in a mode.
    #[test]
    fn pane_state_reads_a_missing_paste_flag_as_unreported() {
        let state = parse_pane_state("0:0:\n");
        assert_eq!(
            state,
            Some(PaneState::Ready {
                bracketed_paste: BracketedPaste::Unreported
            })
        );
        assert!(!BracketedPaste::Unreported.requested());
        assert!(!BracketedPaste::NotRequested.requested());
        assert!(BracketedPaste::Requested.requested());
    }

    /// A dead pane is gone whatever else it reports, mode or flag included.
    #[test]
    fn pane_state_reads_a_dead_pane_as_gone() {
        for shown in ["1:0:1", "1:2:", "1:0:0\n"] {
            assert_eq!(parse_pane_state(shown), Some(PaneState::Gone), "{shown}");
        }
    }

    /// tmux 3.7c answers a probe of a target that matches no pane with exit
    /// status 0 and every field empty; that pane is gone.
    #[test]
    fn pane_state_reads_no_pane_as_gone() {
        assert_eq!(parse_pane_state("::\n"), Some(PaneState::Gone));
    }

    /// `#{pane_in_mode}` counts stacked modes; any non-zero count is in a mode.
    #[test]
    fn pane_state_reads_a_mode_count_as_in_mode() {
        for shown in ["0:1:1", "0:2:", "0:1:0\n"] {
            assert_eq!(parse_pane_state(shown), Some(PaneState::InMode), "{shown}");
        }
    }

    /// Output the probe cannot read is not taken for any state, so the caller
    /// reports it as what it is instead of "still in a mode".
    #[test]
    fn pane_state_rejects_unreadable_output() {
        for shown in [
            "",
            "0 0 ",
            "0:0",
            "0:x:1",
            "x:0:1",
            "0:0:1:extra",
            "::1",
            "0::1",
        ] {
            assert_eq!(parse_pane_state(shown), None, "{shown:?}");
        }
    }

    /// A failed `new-session` names the command that failed without the
    /// launch command in it: that carries the session's prompt, which can be
    /// a pasted secret, and the error reaches an HTTP body, an MCP answer and
    /// the logs.
    #[tokio::test]
    async fn a_failed_create_does_not_carry_the_launch_command() {
        let dir = tempfile::TempDir::new().unwrap();
        let tmux = test_pane::isolated(dir.path());
        let secret = "sk-secret-token-1234";
        let command = format!("sleep 60 # {secret}");
        tmux.create_session("cc-dup", dir.path(), Some(&command))
            .await
            .unwrap();
        // A second session of the same name is refused ("duplicate session").
        let err = tmux
            .create_session("cc-dup", dir.path(), Some(&command))
            .await
            .unwrap_err();
        let shown = format!("{err} {err:?}");
        assert!(!shown.contains(secret), "{shown}");
        assert!(shown.contains(LAUNCH_COMMAND_PLACEHOLDER), "{shown}");
        tmux.kill_session("cc-dup").await.unwrap();
    }

    /// The recorder's output path is quoted, so a directory with a space and
    /// a quote in its name still records.
    #[tokio::test]
    async fn a_recorder_in_a_directory_with_a_space_and_a_quote_records() {
        let base = tempfile::TempDir::new().unwrap();
        let dir = base.path().join("it's a dir");
        std::fs::create_dir(&dir).unwrap();
        let tmux = test_pane::isolated(base.path());
        let out = test_pane::start_recorder(&tmux, &dir, "cc-quoted").await;
        tmux.send_keys_literal("cc-quoted", "hi").await.unwrap();
        assert_eq!(test_pane::received(&out, 2).await, "hi");
        tmux.kill_session("cc-quoted").await.unwrap();
    }

    // Integration tests would require tmux to be installed
    // They should be marked with #[ignore] and run separately

    fn test_info(branch: &str, pr_number: Option<u32>, pr_merged: bool) -> StatusBarInfo {
        StatusBarInfo {
            branch: branch.to_string(),
            pr_number,
            pr_merged,
            status_style: "bg=colour236,fg=colour252".to_string(),
            is_shell: false,
            project_name: "my-project".to_string(),
            workspace: None,
        }
    }

    #[test]
    fn test_status_bar_format_left_names_the_workspace() {
        let mut info = test_info("feature", None, false);
        info.workspace = Some("Work".to_string());
        assert_eq!(
            info.format_left(),
            " Work \u{2502} my-project \u{2502} #[bold]feature#[nobold] \u{2502} #[bold]Ctrl-q#[nobold]: detach \u{2502} #[bold]Ctrl-\\#[nobold]: shell \u{2502} #[bold]Ctrl-Space#[nobold]: switch "
        );
    }

    #[test]
    fn test_status_bar_format_left_escapes_hash_in_workspace() {
        let mut info = test_info("feature", None, false);
        info.workspace = Some("#1".to_string());
        assert!(info.format_left().starts_with(" ##1 \u{2502} "));
    }

    #[test]
    fn test_status_bar_format_left_basic() {
        let info = test_info("feature-auth", None, false);
        assert_eq!(
            info.format_left(),
            " my-project \u{2502} #[bold]feature-auth#[nobold] \u{2502} #[bold]Ctrl-q#[nobold]: detach \u{2502} #[bold]Ctrl-\\#[nobold]: shell \u{2502} #[bold]Ctrl-Space#[nobold]: switch "
        );
    }

    #[test]
    fn test_status_bar_format_left_escapes_hash() {
        let info = test_info("fix-#123-bug", None, false);
        assert!(info.format_left().contains("fix-##123-bug"));
    }

    #[test]
    fn test_status_bar_format_left_open_pr() {
        let info = test_info("feature", Some(42), false);
        assert_eq!(
            info.format_left(),
            " my-project \u{2502} #[bold]feature#[nobold] \u{2502} PR ##42 \u{2502} #[bold]Ctrl-q#[nobold]: detach \u{2502} #[bold]Ctrl-\\#[nobold]: shell \u{2502} #[bold]Ctrl-Space#[nobold]: switch "
        );
    }

    #[test]
    fn test_status_bar_format_left_merged_pr() {
        let info = test_info("feature", Some(42), true);
        assert_eq!(
            info.format_left(),
            " my-project \u{2502} #[bold]feature#[nobold] \u{2502} PR ##42 merged \u{2502} #[bold]Ctrl-q#[nobold]: detach \u{2502} #[bold]Ctrl-\\#[nobold]: shell \u{2502} #[bold]Ctrl-Space#[nobold]: switch "
        );
    }

    #[test]
    fn test_status_bar_format_left_shell_session() {
        let mut info = test_info("feature-auth", None, false);
        info.is_shell = true;
        assert_eq!(
            info.format_left(),
            " my-project \u{2502} #[bold]feature-auth#[nobold] \u{2502} #[bold]Ctrl-q#[nobold]: detach \u{2502} #[bold]Ctrl-\\#[nobold]: agent \u{2502} #[bold]Ctrl-Space#[nobold]: switch "
        );
    }

    #[test]
    fn test_status_bar_format_right_empty() {
        let info = test_info("main", None, false);
        assert_eq!(info.format_right(), "");
    }

    #[test]
    fn stderr_absent_recognises_missing_session() {
        // The two messages tmux emits when the session is genuinely gone.
        assert!(stderr_means_session_absent("can't find session: cc-abc123"));
        assert!(stderr_means_session_absent(
            "no server running on /tmp/tmux-501/default"
        ));
        // Case-insensitive, since wording can vary slightly across versions.
        assert!(stderr_means_session_absent("Can't find session cc-abc123"));
    }

    #[test]
    fn server_exiting_is_recognised_and_nothing_else() {
        assert!(stderr_means_server_exiting("server exited unexpectedly\n"));
        assert!(stderr_means_server_exiting("lost server"));
        assert!(!stderr_means_server_exiting("duplicate session: cc-abc"));
        assert!(!stderr_means_server_exiting(
            "no server running on /tmp/tmux-501/default"
        ));
        assert!(!stderr_means_server_exiting(""));
    }

    #[test]
    fn stderr_absent_rejects_transient_failures() {
        // These are the failures that previously got misread as "session
        // gone", causing the reconciler to mark live sessions Stopped.
        assert!(!stderr_means_session_absent("server exited unexpectedly"));
        assert!(!stderr_means_session_absent("lost server"));
        assert!(!stderr_means_session_absent(
            "Too many open files (os error 24)"
        ));
        assert!(!stderr_means_session_absent(""));
    }
}

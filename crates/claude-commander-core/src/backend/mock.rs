//! An in-memory [`CommanderBackend`] test double.
//!
//! [`MockBackend`] serves a fixed [`Snapshot`] + agent states and
//! exposes a drivable connection watch + change feed, so multi-backend TUI tests
//! can stand up a fake remote server without any network or tmux. Mutations are
//! accepted as no-ops (tests assert on rendering/selection, not persistence);
//! when constructed "failing", every query returns
//! [`Unavailable`](BackendError::Unavailable) so a degraded backend can be
//! exercised.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use tokio::sync::watch;
use uuid::Uuid;

use crate::api::{
    AgentStatesSnapshot, BranchInfo, CreateOptions, CreateSessionOpts, DiffSide, NewComment,
    OperationStatus, PreviewData, PreviewTarget, ProgramInfo, ReviewSnapshot, SessionDetail,
    SetSessionBaseOutcome, Snapshot,
};
use crate::comment::{ApplyOutcome, Comment};
use crate::session::{ProjectId, ScanResult, SessionId};
use claude_commander_protocol::api::ReviewedFileMark;
use claude_commander_protocol::github::{
    CloneJob, CloneJobId, CloneRequest, CloneStatus, GithubRepo, redact_credentials,
};
use claude_commander_protocol::hosting::{
    CloneSource, CodeHost, CodeHostProvider, RepositoryListing,
};
use claude_commander_protocol::workspace::{SetWorkspacesRequest, WorkspaceDef};

use super::{
    AttachConnection, AttachKind, BResult, BackendCapabilities, BackendChangeFeed,
    BackendDescriptor, BackendError, BackendKind, CommanderBackend, ConnectionState,
};

/// One workspace mutation a [`MockBackend`] received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MockWorkspaceCall {
    SetWorkspaces(SetWorkspacesRequest),
    Rename {
        from: String,
        to: String,
    },
    Delete(String),
    SetProject {
        id: ProjectId,
        workspace: Option<String>,
    },
}

/// See the module docs.
pub struct MockBackend {
    descriptor: BackendDescriptor,
    snapshot: Mutex<Snapshot>,
    states: Mutex<AgentStatesSnapshot>,
    branches: Mutex<Vec<BranchInfo>>,
    fail: Mutex<bool>,
    /// Sessions passed to [`Self::delete_session`], for call-recording asserts.
    deleted: Mutex<Vec<SessionId>>,
    /// Options passed to [`Self::create_session`], for call-recording asserts.
    created: Mutex<Vec<CreateSessionOpts>>,
    /// Sessions passed to [`Self::reconcile_one_section`], for routing asserts.
    reconciled: Mutex<Vec<SessionId>>,
    /// Sessions passed to [`Self::restart_session`], for routing asserts.
    restarted: Mutex<Vec<SessionId>>,
    /// Sessions passed to [`Self::kill_session`], for routing asserts.
    killed: Mutex<Vec<SessionId>>,
    /// `(session, message)` pairs passed to [`Self::send_message`], for
    /// call-recording asserts.
    sent_messages: Mutex<Vec<(SessionId, String)>>,
    /// Sessions passed to [`Self::restart_session_fresh`], for routing asserts.
    /// Kept separate from `restarted` so a test can tell a fresh (no-resume)
    /// restart from a resuming one — the whole point of the Reset command.
    reset: Mutex<Vec<SessionId>>,
    /// `(session, program)` pairs passed to [`Self::change_program`], for
    /// call-recording asserts.
    program_changes: Mutex<Vec<(SessionId, String)>>,
    session_edits: Mutex<Vec<(SessionId, claude_commander_protocol::api::EditSession)>>,
    base_changes: Mutex<Vec<(SessionId, Option<SessionId>)>>,
    /// Count of [`Self::request_pr_refresh`] calls, for call-recording asserts.
    pr_refresh_calls: Mutex<usize>,
    /// Sessions passed to [`Self::mark_read`], for call-recording asserts.
    read_marked: Mutex<Vec<SessionId>>,
    /// When set, [`Self::mark_read`] awaits this gate before recording — lets a
    /// test hold the call open to prove the caller doesn't block on it.
    mark_read_gate: Mutex<Option<std::sync::Arc<tokio::sync::Notify>>>,
    fresh_states_gate: Mutex<Option<std::sync::Arc<tokio::sync::Notify>>>,
    agent_states_calls: Mutex<Vec<bool>>,
    /// Sessions passed to [`Self::refresh_review_if_changed`], for routing asserts.
    review_refreshed: Mutex<Vec<SessionId>>,
    /// Sessions passed to [`Self::list_comments`], for routing asserts.
    listed_comments: Mutex<Vec<SessionId>>,
    /// Sessions passed to [`Self::create_comment`], for routing asserts.
    created_comments: Mutex<Vec<SessionId>>,
    /// Sessions passed to [`Self::apply_comments`], for routing asserts.
    applied_comments: Mutex<Vec<SessionId>>,
    /// `(session, display_path, reviewed)` passed to [`Self::set_file_reviewed`].
    set_reviewed: Mutex<Vec<(SessionId, String, bool)>>,
    /// Marks served by [`Self::reviewed_marks`], set by [`Self::set_reviewed_marks`].
    reviewed_marks: Mutex<Vec<ReviewedFileMark>>,
    /// `(session, side, path)` passed to [`Self::fetch_diff_blob`].
    fetched_blobs: Mutex<Vec<(SessionId, DiffSide, String)>>,
    /// Overrides the `open_editor` capability (default `false`, matching a
    /// remote backend). Set by [`Self::set_open_editor`] so a test can exercise
    /// the local-editor launch path through the review view.
    open_editor: Mutex<bool>,
    /// Repo list served by [`Self::list_github_repos`], set by
    /// [`Self::set_github_repos`].
    github_repos: Mutex<Vec<GithubRepo>>,
    repository_listing: Mutex<RepositoryListing>,
    /// Requests passed to [`Self::start_clone`], for call-recording asserts.
    clone_requests: Mutex<Vec<CloneRequest>>,
    /// Jobs [`Self::start_clone`] has issued, served back by
    /// [`Self::clone_job`]. Nothing ever advances their status: a mock has no
    /// clone to finish, and a test that wants a terminal status sets one with
    /// [`Self::set_clone_status`].
    clone_jobs: Mutex<Vec<CloneJob>>,
    /// Paths passed to [`Self::add_project`], for call-recording asserts — the
    /// "register the existing checkout" answer to an occupied clone destination
    /// has to be shown to hit the right backend's disk.
    added_projects: Mutex<Vec<std::path::PathBuf>>,
    /// Paths passed to [`Self::ensure_project`], one entry per call (so a test can
    /// see a repeat), kept separate from `added_projects` because *which* of the
    /// two a caller used is the thing worth asserting: only `ensure_project`
    /// deduplicates.
    ensured_projects: Mutex<Vec<std::path::PathBuf>>,
    /// The id [`Self::ensure_project`] issued for each distinct path, so a repeat
    /// answers with the first id rather than a fresh one — the contract a real
    /// backend's `POST /projects/ensure` provides.
    ensured_ids: Mutex<HashMap<std::path::PathBuf, ProjectId>>,
    /// The `workspace` argument of every [`Self::add_project`] /
    /// [`Self::ensure_project`] call, in call order (both methods share one
    /// log, parallel to call order across the two).
    project_add_workspaces: Mutex<Vec<Option<String>>>,
    /// Every workspace mutation, in call order. The mock also *applies* each
    /// one to its snapshot (and bumps the change feed), so a test sees the
    /// effect a real backend would have.
    workspace_calls: Mutex<Vec<MockWorkspaceCall>>,
    /// Per-session payloads served by [`Self::preview`], set by
    /// [`Self::set_preview`]; a session without one answers `NotFound`.
    previews: Mutex<HashMap<SessionId, PreviewData>>,
    /// Sessions passed to [`Self::preview`] (and so to the trait's
    /// preview-backed default reads), for routing asserts.
    previewed: Mutex<Vec<SessionId>>,
    /// When set, the queries ([`Self::snapshot`], [`Self::agent_states`],
    /// [`Self::preview`]) sleep this long first: a slow server.
    delay: Mutex<Option<std::time::Duration>>,
    /// When set, the session actions ([`Self::create_session`],
    /// [`Self::send_message`], [`Self::restart_session`],
    /// [`Self::kill_session`]) sleep this long first, then do what they do: a
    /// server slow to act, whose reads are still quick.
    write_delay: Mutex<Option<std::time::Duration>>,
    /// When set, [`Self::send_message`] answers `Unsupported`: a server too old
    /// to have the message route.
    no_message_route: Mutex<bool>,
    /// When set, the session actions fail as a remote client's own request
    /// timeout does ([`BackendError::TimedOut`]).
    writes_time_out: Mutex<bool>,
    conn_tx: watch::Sender<ConnectionState>,
    conn_rx: watch::Receiver<ConnectionState>,
    gen_tx: watch::Sender<u64>,
    gen_rx: watch::Receiver<u64>,
}

impl MockBackend {
    /// A remote-kind mock named `name` serving `snapshot`, initially connected.
    pub fn new(name: impl Into<String>, snapshot: Snapshot) -> Self {
        let (conn_tx, conn_rx) = watch::channel(ConnectionState::Connected);
        let (gen_tx, gen_rx) = watch::channel(0u64);
        Self {
            descriptor: BackendDescriptor {
                name: name.into(),
                kind: BackendKind::Remote,
            },
            snapshot: Mutex::new(snapshot),
            states: Mutex::new(AgentStatesSnapshot {
                states: Default::default(),
                commander_running: false,
            }),
            branches: Mutex::new(Vec::new()),
            fail: Mutex::new(false),
            deleted: Mutex::new(Vec::new()),
            created: Mutex::new(Vec::new()),
            reconciled: Mutex::new(Vec::new()),
            restarted: Mutex::new(Vec::new()),
            killed: Mutex::new(Vec::new()),
            sent_messages: Mutex::new(Vec::new()),
            reset: Mutex::new(Vec::new()),
            program_changes: Mutex::new(Vec::new()),
            session_edits: Mutex::new(Vec::new()),
            base_changes: Mutex::new(Vec::new()),
            pr_refresh_calls: Mutex::new(0),
            read_marked: Mutex::new(Vec::new()),
            mark_read_gate: Mutex::new(None),
            fresh_states_gate: Mutex::new(None),
            agent_states_calls: Mutex::new(Vec::new()),
            review_refreshed: Mutex::new(Vec::new()),
            listed_comments: Mutex::new(Vec::new()),
            created_comments: Mutex::new(Vec::new()),
            applied_comments: Mutex::new(Vec::new()),
            set_reviewed: Mutex::new(Vec::new()),
            reviewed_marks: Mutex::new(Vec::new()),
            fetched_blobs: Mutex::new(Vec::new()),
            open_editor: Mutex::new(false),
            github_repos: Mutex::new(Vec::new()),
            repository_listing: Mutex::new(RepositoryListing {
                host: CodeHost {
                    provider: CodeHostProvider::Github,
                    hostname: None,
                },
                repositories: Vec::new(),
            }),
            clone_requests: Mutex::new(Vec::new()),
            clone_jobs: Mutex::new(Vec::new()),
            added_projects: Mutex::new(Vec::new()),
            ensured_projects: Mutex::new(Vec::new()),
            ensured_ids: Mutex::new(HashMap::new()),
            project_add_workspaces: Mutex::new(Vec::new()),
            workspace_calls: Mutex::new(Vec::new()),
            previews: Mutex::new(HashMap::new()),
            previewed: Mutex::new(Vec::new()),
            delay: Mutex::new(None),
            write_delay: Mutex::new(None),
            no_message_route: Mutex::new(false),
            writes_time_out: Mutex::new(false),
            conn_tx,
            conn_rx,
            gen_tx,
            gen_rx,
        }
    }

    /// Drive the connection watch to `state` (tests assert the header/gating
    /// react). Also bumps the change feed so the TUI re-reads.
    pub fn set_connection(&self, state: ConnectionState) {
        let _ = self.conn_tx.send(state);
        self.gen_tx.send_modify(|g| *g = g.wrapping_add(1));
    }

    /// Serve `preview` for session `id` from [`Self::preview`].
    pub fn set_preview(&self, id: SessionId, preview: PreviewData) {
        self.previews.lock().unwrap().insert(id, preview);
    }

    /// Sessions passed to [`Self::preview`], in call order.
    pub fn previewed_sessions(&self) -> Vec<SessionId> {
        self.previewed.lock().unwrap().clone()
    }

    /// Make the queries take `delay` before answering (a slow server).
    pub fn set_delay(&self, delay: std::time::Duration) {
        *self.delay.lock().unwrap() = Some(delay);
    }

    /// Wait out any [`Self::set_delay`].
    async fn pause(&self) {
        sleep_for(&self.delay).await;
    }

    /// Make the session actions take `delay` before acting (a server slow
    /// to act); the queries are unaffected.
    pub fn set_write_delay(&self, delay: std::time::Duration) {
        *self.write_delay.lock().unwrap() = Some(delay);
    }

    /// Wait out any [`Self::set_write_delay`], then fail as a timed-out
    /// request if [`Self::set_writes_time_out`] is on.
    async fn pause_write(&self) -> BResult<()> {
        sleep_for(&self.write_delay).await;
        if *self.writes_time_out.lock().unwrap() {
            return Err(BackendError::TimedOut);
        }
        Ok(())
    }

    /// Make the session actions fail as a remote client's request timeout
    /// does: the request may have reached the server.
    pub fn set_writes_time_out(&self, on: bool) {
        *self.writes_time_out.lock().unwrap() = on;
    }

    /// Make [`Self::send_message`] answer `Unsupported`, as a server
    /// predating `POST /api/sessions/{id}/message` does.
    pub fn set_no_message_route(&self, missing: bool) {
        *self.no_message_route.lock().unwrap() = missing;
    }

    /// Make every query fail with `Unavailable` (a downed server).
    pub fn set_failing(&self, fail: bool) {
        *self.fail.lock().unwrap() = fail;
    }

    /// Advertise the `open_editor` capability, so the review view will drive the
    /// operator's local editor for this backend's sessions rather than toasting.
    pub fn set_open_editor(&self, on: bool) {
        *self.open_editor.lock().unwrap() = on;
    }

    /// Set the branch list served by [`Self::list_branches`].
    pub fn set_branches(&self, branches: Vec<BranchInfo>) {
        *self.branches.lock().unwrap() = branches;
    }

    /// Session ids passed to [`Self::delete_session`], in call order.
    pub fn deleted_sessions(&self) -> Vec<SessionId> {
        self.deleted.lock().unwrap().clone()
    }

    /// Options passed to [`Self::create_session`], in call order.
    pub fn created_sessions(&self) -> Vec<CreateSessionOpts> {
        self.created.lock().unwrap().clone()
    }

    /// Sessions passed to [`Self::reconcile_one_section`], in call order.
    pub fn reconciled_sessions(&self) -> Vec<SessionId> {
        self.reconciled.lock().unwrap().clone()
    }

    /// `(session, new parent)` pairs passed to [`Self::set_session_base`], in
    /// call order. `None` is an unstack onto the project's main branch.
    pub fn base_changes(&self) -> Vec<(SessionId, Option<SessionId>)> {
        self.base_changes.lock().unwrap().clone()
    }

    /// Settings patches passed to [`Self::edit_session`], in call order.
    pub fn session_edits(&self) -> Vec<(SessionId, claude_commander_protocol::api::EditSession)> {
        self.session_edits.lock().unwrap().clone()
    }

    /// `(session, program)` pairs passed to [`Self::change_program`], in call order.
    pub fn program_changes(&self) -> Vec<(SessionId, String)> {
        self.program_changes.lock().unwrap().clone()
    }

    /// Sessions passed to [`Self::restart_session`], in call order.
    pub fn restarted_sessions(&self) -> Vec<SessionId> {
        self.restarted.lock().unwrap().clone()
    }

    /// Sessions passed to [`Self::kill_session`], in call order.
    pub fn killed_sessions(&self) -> Vec<SessionId> {
        self.killed.lock().unwrap().clone()
    }

    /// `(session, message)` pairs passed to [`Self::send_message`], in call
    /// order — as given, before any normalisation.
    pub fn sent_messages(&self) -> Vec<(SessionId, String)> {
        self.sent_messages.lock().unwrap().clone()
    }

    /// Sessions passed to [`Self::restart_session_fresh`], in call order.
    pub fn reset_sessions(&self) -> Vec<SessionId> {
        self.reset.lock().unwrap().clone()
    }

    /// How many times [`Self::request_pr_refresh`] has been called.
    pub fn pr_refresh_count(&self) -> usize {
        *self.pr_refresh_calls.lock().unwrap()
    }

    /// Sessions passed to [`Self::mark_read`], in call order.
    pub fn read_marked_sessions(&self) -> Vec<SessionId> {
        self.read_marked.lock().unwrap().clone()
    }

    /// Gate [`Self::mark_read`] on the returned [`Notify`]: the call parks until
    /// the test calls `notify_one`, so a test can prove the caller returned
    /// without awaiting the mark-read. Returns the notify handle to release with.
    pub fn block_mark_read(&self) -> std::sync::Arc<tokio::sync::Notify> {
        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        *self.mark_read_gate.lock().unwrap() = Some(gate.clone());
        gate
    }

    /// Set the agent-state response independently of the snapshot/change feed.
    pub fn set_agent_states(&self, states: AgentStatesSnapshot) {
        *self.states.lock().unwrap() = states;
    }

    /// Hold fresh agent detection until the test releases the returned gate.
    pub fn block_fresh_agent_states(&self) -> std::sync::Arc<tokio::sync::Notify> {
        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        *self.fresh_states_gate.lock().unwrap() = Some(gate.clone());
        gate
    }

    /// Record whether callers requested cache reads or fresh detection.
    pub fn agent_states_calls(&self) -> Vec<bool> {
        self.agent_states_calls.lock().unwrap().clone()
    }

    /// Sessions passed to [`Self::refresh_review_if_changed`], in call order.
    pub fn review_refreshed_sessions(&self) -> Vec<SessionId> {
        self.review_refreshed.lock().unwrap().clone()
    }

    /// Sessions passed to [`Self::list_comments`], in call order.
    pub fn listed_comment_sessions(&self) -> Vec<SessionId> {
        self.listed_comments.lock().unwrap().clone()
    }

    /// Sessions passed to [`Self::create_comment`], in call order.
    pub fn created_comment_sessions(&self) -> Vec<SessionId> {
        self.created_comments.lock().unwrap().clone()
    }

    /// Sessions passed to [`Self::apply_comments`], in call order.
    pub fn applied_comment_sessions(&self) -> Vec<SessionId> {
        self.applied_comments.lock().unwrap().clone()
    }

    /// `(session, display_path, reviewed)` passed to [`Self::set_file_reviewed`].
    pub fn set_reviewed_files(&self) -> Vec<(SessionId, String, bool)> {
        self.set_reviewed.lock().unwrap().clone()
    }

    /// Set the marks served by [`Self::reviewed_marks`] (as if stored by
    /// another frontend).
    pub fn set_reviewed_marks(&self, marks: Vec<ReviewedFileMark>) {
        *self.reviewed_marks.lock().unwrap() = marks;
    }

    /// `(session, side, path)` tuples passed to [`Self::fetch_diff_blob`].
    pub fn fetched_diff_blobs(&self) -> Vec<(SessionId, DiffSide, String)> {
        self.fetched_blobs.lock().unwrap().clone()
    }

    /// Set the repo list served by [`Self::list_github_repos`].
    pub fn set_github_repos(&self, repos: Vec<GithubRepo>) {
        *self.github_repos.lock().unwrap() = repos;
    }

    pub fn set_repository_listing(&self, listing: RepositoryListing) {
        *self.repository_listing.lock().unwrap() = listing;
    }

    /// Requests passed to [`Self::start_clone`], in call order.
    pub fn clone_requests(&self) -> Vec<CloneRequest> {
        self.clone_requests.lock().unwrap().clone()
    }

    /// Paths passed to [`Self::add_project`], in call order.
    pub fn added_projects(&self) -> Vec<std::path::PathBuf> {
        self.added_projects.lock().unwrap().clone()
    }

    /// The `workspace` passed to each `add_project` / `ensure_project` call, in
    /// call order.
    pub fn project_add_workspaces(&self) -> Vec<Option<String>> {
        self.project_add_workspaces.lock().unwrap().clone()
    }

    /// Every workspace mutation received, in call order.
    pub fn workspace_calls(&self) -> Vec<MockWorkspaceCall> {
        self.workspace_calls.lock().unwrap().clone()
    }

    /// Replace the served snapshot, as a change made elsewhere would (another
    /// frontend deleting a session, say), and bump the change feed.
    pub fn set_snapshot(&self, snapshot: Snapshot) {
        *self.snapshot.lock().unwrap() = snapshot;
        self.gen_tx.send_modify(|g| *g = g.wrapping_add(1));
    }

    /// Record a workspace call, apply `f` to the served snapshot, and bump the
    /// change feed.
    fn workspace_mutation(&self, call: MockWorkspaceCall, f: impl FnOnce(&mut Snapshot)) {
        self.workspace_calls.lock().unwrap().push(call);
        f(&mut self.snapshot.lock().unwrap());
        self.gen_tx.send_modify(|g| *g = g.wrapping_add(1));
    }

    /// Paths passed to [`Self::ensure_project`], in call order (repeats included).
    pub fn ensured_projects(&self) -> Vec<std::path::PathBuf> {
        self.ensured_projects.lock().unwrap().clone()
    }

    /// Force an issued job's status, so a test can drive a poll loop to a
    /// terminal outcome (success, failure, occupied destination) without a real
    /// clone. Ignores an id this mock never issued.
    pub fn set_clone_status(&self, id: CloneJobId, status: CloneStatus) {
        if let Some(job) = self
            .clone_jobs
            .lock()
            .unwrap()
            .iter_mut()
            .find(|j| j.id == id)
        {
            job.status = status;
        }
    }

    fn guard(&self) -> BResult<()> {
        if *self.fail.lock().unwrap() {
            Err(BackendError::Unavailable {
                reason: "mock backend is failing".to_string(),
            })
        } else {
            Ok(())
        }
    }

    /// Methods the multi-backend TUI tests never exercise return this rather
    /// than fabricating DTOs that lack a `Default`.
    fn unimpl<T>(&self) -> BResult<T> {
        Err(BackendError::Unavailable {
            reason: "unimplemented in mock".to_string(),
        })
    }
}

/// Sleep for `delay`'s duration, if one is set.
async fn sleep_for(delay: &Mutex<Option<std::time::Duration>>) {
    let delay = *delay.lock().unwrap();
    if let Some(delay) = delay {
        tokio::time::sleep(delay).await;
    }
}

#[async_trait]
impl CommanderBackend for MockBackend {
    fn descriptor(&self) -> BackendDescriptor {
        self.descriptor.clone()
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            open_editor: *self.open_editor.lock().unwrap(),
            commander_session: false,
            shell_toggle: false,
            client_side_image_paste: false,
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn change_feed(&self) -> BackendChangeFeed {
        BackendChangeFeed::new(self.gen_rx.clone())
    }

    fn connection_watch(&self) -> Option<watch::Receiver<ConnectionState>> {
        Some(self.conn_rx.clone())
    }

    async fn snapshot(&self) -> BResult<Snapshot> {
        self.pause().await;
        self.guard()?;
        Ok(self.snapshot.lock().unwrap().clone())
    }

    async fn agent_states(&self, fresh: bool) -> BResult<AgentStatesSnapshot> {
        self.pause().await;
        self.agent_states_calls.lock().unwrap().push(fresh);
        let gate = self.fresh_states_gate.lock().unwrap().clone();
        if fresh && let Some(gate) = gate {
            gate.notified().await;
        }
        self.guard()?;
        Ok(self.states.lock().unwrap().clone())
    }

    async fn session_detail(
        &self,
        _query: &str,
        _lines: Option<usize>,
    ) -> BResult<Option<SessionDetail>> {
        self.guard()?;
        Ok(None)
    }

    async fn preview(&self, target: PreviewTarget) -> BResult<PreviewData> {
        self.pause().await;
        self.guard()?;
        let PreviewTarget::Session { id, .. } = target else {
            return self.unimpl();
        };
        self.previewed.lock().unwrap().push(id);
        self.previews
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or(BackendError::NotFound)
    }

    async fn branch_diff(&self, _id: SessionId) -> BResult<String> {
        self.unimpl()
    }

    async fn list_branches(&self, _project: ProjectId, _fetch: bool) -> BResult<Vec<BranchInfo>> {
        self.guard()?;
        Ok(self.branches.lock().unwrap().clone())
    }

    async fn create_options(&self) -> BResult<CreateOptions> {
        self.unimpl()
    }

    async fn set_programs(&self, _programs: Vec<ProgramInfo>) -> BResult<()> {
        self.unimpl()
    }

    async fn pending_comment_sessions(&self) -> BResult<Vec<SessionId>> {
        self.guard()?;
        Ok(Vec::new())
    }

    async fn create_session(&self, opts: CreateSessionOpts) -> BResult<SessionId> {
        self.pause_write().await?;
        self.guard()?;
        self.created.lock().unwrap().push(opts);
        let id = SessionId::new();
        // Surface the new session in the served snapshot so a TUI refresh picks
        // it up (mirrors a real backend committing the row), by cloning an
        // existing session's shape under the fresh id. Leaves the snapshot
        // unchanged when the mock has no template session.
        {
            let mut snap = self.snapshot.lock().unwrap();
            if let Some(mut created) = snap.sessions.first().cloned() {
                let project_id = created.project_id;
                created.session_id = id;
                created.id = id.to_string();
                created.title = "created".to_string();
                snap.sessions.push(created);
                // The project-grouped tree renders from each project's
                // `session_ids`, so register the new session there too.
                if let Some(project) = snap.projects.iter_mut().find(|p| p.id == project_id) {
                    project.session_ids.push(id);
                }
            }
        }
        Ok(id)
    }

    async fn reconcile_one_section(&self, id: SessionId) -> BResult<()> {
        self.guard()?;
        self.reconciled.lock().unwrap().push(id);
        Ok(())
    }

    async fn kill_session(&self, id: SessionId) -> BResult<()> {
        self.pause_write().await?;
        self.guard()?;
        self.killed.lock().unwrap().push(id);
        Ok(())
    }

    async fn restart_session(&self, id: SessionId) -> BResult<()> {
        self.pause_write().await?;
        self.guard()?;
        self.restarted.lock().unwrap().push(id);
        Ok(())
    }

    async fn send_message(&self, id: SessionId, message: String) -> BResult<()> {
        self.pause_write().await?;
        self.guard()?;
        if *self.no_message_route.lock().unwrap() {
            return Err(BackendError::Unsupported);
        }
        self.sent_messages.lock().unwrap().push((id, message));
        Ok(())
    }

    async fn restart_session_fresh(&self, id: SessionId) -> BResult<()> {
        self.guard()?;
        self.reset.lock().unwrap().push(id);
        Ok(())
    }

    async fn delete_session(&self, id: SessionId) -> BResult<()> {
        self.guard()?;
        self.deleted.lock().unwrap().push(id);
        Ok(())
    }

    async fn edit_session(
        &self,
        id: SessionId,
        edit: claude_commander_protocol::api::EditSession,
    ) -> BResult<claude_commander_protocol::api::EditSessionOutcome> {
        self.guard()?;
        self.session_edits.lock().unwrap().push((id, edit));
        Ok(Default::default())
    }

    async fn rename_session(&self, _id: SessionId, _title: String) -> BResult<()> {
        self.guard()
    }

    async fn change_program(&self, id: SessionId, program: String) -> BResult<()> {
        self.guard()?;
        self.program_changes.lock().unwrap().push((id, program));
        Ok(())
    }

    async fn set_section(&self, _id: SessionId, _section: Option<String>) -> BResult<()> {
        self.guard()
    }

    async fn set_session_base(
        &self,
        id: SessionId,
        parent: Option<SessionId>,
    ) -> BResult<SetSessionBaseOutcome> {
        self.guard()?;
        self.base_changes.lock().unwrap().push((id, parent));
        Ok(SetSessionBaseOutcome {
            new_base_branch: "main".to_string(),
            old_base_branch: None,
            pr: claude_commander_protocol::api::PrRetarget::NoPr,
        })
    }

    async fn toggle_keep_alive(&self, _id: SessionId) -> BResult<bool> {
        self.guard()?;
        Ok(true)
    }

    async fn mark_read(&self, id: SessionId) -> BResult<()> {
        self.guard()?;
        let gate = self.mark_read_gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            gate.notified().await;
        }
        self.read_marked.lock().unwrap().push(id);
        Ok(())
    }

    async fn mark_unread(&self, _ids: Vec<SessionId>) -> BResult<()> {
        self.guard()
    }

    async fn request_pr_refresh(&self) -> BResult<()> {
        self.guard()?;
        *self.pr_refresh_calls.lock().unwrap() += 1;
        Ok(())
    }

    async fn add_project(
        &self,
        path: std::path::PathBuf,
        workspace: Option<String>,
    ) -> BResult<ProjectId> {
        self.guard()?;
        self.added_projects.lock().unwrap().push(path);
        self.project_add_workspaces.lock().unwrap().push(workspace);
        Ok(ProjectId::new())
    }

    async fn ensure_project(
        &self,
        path: std::path::PathBuf,
        workspace: Option<String>,
    ) -> BResult<ProjectId> {
        self.guard()?;
        self.ensured_projects.lock().unwrap().push(path.clone());
        self.project_add_workspaces.lock().unwrap().push(workspace);
        // Idempotent like the route it stands in for: a repeated path answers with
        // the id issued the first time. A mock that returned a fresh id each call
        // would let a caller that used the *non*-idempotent `add_project` pass a
        // test about not duplicating.
        Ok(*self.ensured_ids.lock().unwrap().entry(path).or_default())
    }

    async fn remove_project(&self, _id: ProjectId) -> BResult<()> {
        self.guard()
    }

    async fn set_workspaces(&self, req: SetWorkspacesRequest) -> BResult<()> {
        self.guard()?;
        self.workspace_mutation(MockWorkspaceCall::SetWorkspaces(req.clone()), |snap| {
            snap.workspaces = req.workspaces;
            if let Some(main) = req.main {
                snap.main_workspace = Some(main);
            }
            if let Some(startup) = req.startup_workspace {
                snap.startup_workspace = startup;
            }
        });
        Ok(())
    }

    async fn rename_workspace(&self, from: String, to: String) -> BResult<()> {
        self.guard()?;
        let call = MockWorkspaceCall::Rename {
            from: from.clone(),
            to: to.clone(),
        };
        self.workspace_mutation(call, |snap| {
            for def in snap.workspaces.iter_mut().filter(|d| d.name == from) {
                def.name = to.clone();
            }
            for p in &mut snap.projects {
                if p.workspace.as_deref() == Some(from.as_str()) {
                    p.workspace = Some(to.clone());
                }
            }
        });
        Ok(())
    }

    async fn delete_workspace(&self, name: String) -> BResult<()> {
        self.guard()?;
        self.workspace_mutation(MockWorkspaceCall::Delete(name.clone()), |snap| {
            snap.workspaces.retain(|d| d.name != name);
            for p in &mut snap.projects {
                if p.workspace.as_deref() == Some(name.as_str()) {
                    p.workspace = None;
                }
            }
        });
        Ok(())
    }

    async fn set_project_workspace(&self, id: ProjectId, workspace: Option<String>) -> BResult<()> {
        self.guard()?;
        let call = MockWorkspaceCall::SetProject {
            id,
            workspace: workspace.clone(),
        };
        self.workspace_mutation(call, |snap| {
            if let Some(name) = &workspace
                && !snap.workspaces.iter().any(|d| &d.name == name)
            {
                snap.workspaces.push(WorkspaceDef::named(name));
            }
            if let Some(p) = snap.projects.iter_mut().find(|p| p.id == id) {
                p.workspace = workspace;
            }
        });
        Ok(())
    }

    async fn scan_directory(
        &self,
        _dir: std::path::PathBuf,
        _workspace: Option<String>,
    ) -> BResult<ScanResult> {
        self.unimpl()
    }

    async fn list_github_repos(&self) -> BResult<Vec<GithubRepo>> {
        self.guard()?;
        Ok(self.github_repos.lock().unwrap().clone())
    }

    async fn list_repositories(&self) -> BResult<RepositoryListing> {
        self.guard()?;
        Ok(self.repository_listing.lock().unwrap().clone())
    }

    async fn start_clone(&self, req: CloneRequest) -> BResult<CloneJob> {
        self.guard()?;
        // The label goes through the protocol's redaction like a real backend's:
        // `req.source` may be a credentialed URL, and a mock that echoed it raw
        // would make it the one path in the codebase where that is fine to do.
        let source_label = redact_credentials(match &req.source {
            CloneSource::Github { full_name } => full_name,
            CloneSource::Gitlab { full_name, .. } => full_name,
            CloneSource::Url { url } => url,
        });
        let job = CloneJob {
            id: CloneJobId::new(),
            source_label,
            // No filesystem is touched, so this is a plausible destination rather
            // than a resolved one — nothing in the mock reads it back.
            dest: std::path::PathBuf::from("/mock/projects")
                .join(req.dest_name.as_deref().unwrap_or("clone")),
            status: CloneStatus::Running,
        };
        self.clone_requests.lock().unwrap().push(req);
        self.clone_jobs.lock().unwrap().push(job.clone());
        Ok(job)
    }

    async fn clone_job(&self, id: CloneJobId) -> BResult<Option<CloneJob>> {
        self.guard()?;
        Ok(self
            .clone_jobs
            .lock()
            .unwrap()
            .iter()
            .find(|j| j.id == id)
            .cloned())
    }

    async fn cascade_merge(&self, _id: SessionId) -> BResult<OperationStatus> {
        self.unimpl()
    }

    async fn cascade_resume(&self) -> BResult<OperationStatus> {
        self.unimpl()
    }

    async fn cascade_abandon(&self) -> BResult<()> {
        self.guard()
    }

    async fn push_stack(&self, _id: SessionId) -> BResult<OperationStatus> {
        self.unimpl()
    }

    async fn list_comments(&self, id: SessionId) -> BResult<Vec<Comment>> {
        self.guard()?;
        self.listed_comments.lock().unwrap().push(id);
        Ok(Vec::new())
    }

    async fn open_review(&self, _id: SessionId) -> BResult<ReviewSnapshot> {
        self.unimpl()
    }

    async fn refresh_review_if_changed(
        &self,
        id: SessionId,
        _prev_hash: u64,
    ) -> BResult<Option<ReviewSnapshot>> {
        self.guard()?;
        self.review_refreshed.lock().unwrap().push(id);
        Ok(None)
    }

    async fn create_comment(&self, id: SessionId, _draft: NewComment) -> BResult<Uuid> {
        self.guard()?;
        self.created_comments.lock().unwrap().push(id);
        Ok(Uuid::new_v4())
    }

    async fn delete_comment(&self, _id: SessionId, _comment_id: Uuid) -> BResult<()> {
        self.guard()
    }

    async fn apply_comments(&self, id: SessionId) -> BResult<ApplyOutcome> {
        self.guard()?;
        self.applied_comments.lock().unwrap().push(id);
        Ok(ApplyOutcome::Nothing)
    }

    async fn set_file_reviewed(
        &self,
        id: SessionId,
        display_path: String,
        reviewed: bool,
    ) -> BResult<bool> {
        self.guard()?;
        self.set_reviewed
            .lock()
            .unwrap()
            .push((id, display_path, reviewed));
        Ok(reviewed)
    }

    async fn reviewed_marks(&self, _id: SessionId) -> BResult<Vec<ReviewedFileMark>> {
        self.guard()?;
        Ok(self.reviewed_marks.lock().unwrap().clone())
    }

    async fn fetch_diff_blob(
        &self,
        id: SessionId,
        side: DiffSide,
        path: String,
    ) -> BResult<Vec<u8>> {
        self.guard()?;
        self.fetched_blobs.lock().unwrap().push((id, side, path));
        Ok(Vec::new())
    }

    async fn attach(
        &self,
        _id: SessionId,
        _cols: u16,
        _rows: u16,
        _kind: AttachKind,
    ) -> BResult<Box<dyn AttachConnection>> {
        Err(BackendError::Unavailable {
            reason: "mock backend does not support attach".to_string(),
        })
    }
}

//! The MCP tool surface: read-only questions about sessions and projects.
//!
//! Every handler is a thin call into [`CommanderService`] followed by a
//! [`format`](super::format) function. Failures a caller can act on (an unknown
//! name, an ambiguous one, a stopped session) are ordinary tool *results* with
//! helpful text, not protocol errors, so the model can relay or retry them.

use std::future::Future;
use std::sync::Arc;

use claude_commander_core::agent::strip_ansi;
use claude_commander_core::api::CommanderService;
use claude_commander_core::git::UntrackedCoverage;
use claude_commander_protocol::api::SessionInfo;
use claude_commander_viewmodel::resolve::match_projects;
use rmcp::{
    ErrorData, ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
    schemars, tool, tool_handler, tool_router,
};
use serde::Deserialize;
use serde_json::Value;

use super::format;
use super::resolve::{Resolved, resolve};

/// What the server tells a connecting model about itself.
const INSTRUCTIONS: &str = "\
Claude Commander runs coding-agent sessions (Claude Code and similar), each in \
its own git worktree, branch and tmux session, grouped by project. Use these \
tools to answer questions about what those sessions are doing. For a general \
\"what's going on\" or \"does anything need me\" question, call `overview` \
first. Refer to sessions by their title. Answers are written to be read \
aloud; keep relaying them brief.";

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListSessionsArgs {
    /// Only list sessions in this project (name, case-insensitive; part of the
    /// name is enough).
    #[serde(default)]
    pub project: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SessionArgs {
    /// The session's title, branch, or id. An approximate or spoken name is
    /// fine; if it matches several sessions the answer lists them.
    pub name: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct OutputArgs {
    /// The session's title, branch, or id.
    pub name: String,
    /// How many of the last lines to return (default 20, at most 200).
    #[serde(default)]
    pub lines: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DiffArgs {
    /// The session's title, branch, or id.
    pub name: String,
    /// Return the full diff (capped) instead of the summary of files changed.
    #[serde(default)]
    pub full: bool,
}

/// The MCP server handler. Cheap to clone — the service is `Arc`-backed and
/// the router is shared — which matters because the stateless transport clones
/// one per request.
#[derive(Clone)]
pub struct CommanderMcp {
    service: CommanderService,
    tool_router: Arc<ToolRouter<Self>>,
}

impl CommanderMcp {
    pub fn new(service: CommanderService) -> Self {
        Self {
            service,
            tool_router: Arc::new(Self::tool_router()),
        }
    }

    /// Answer a question about the session `name` resolves to: `body`'s answer
    /// (early or final) for it, or why the name did not resolve. A guessed name
    /// is said back first ("Taking … to mean …"), whatever `body` answers.
    async fn about_session<F, Fut>(&self, name: &str, body: F) -> Result<CallToolResult, ErrorData>
    where
        F: FnOnce(SessionInfo) -> Fut,
        Fut: Future<Output = Answer>,
    {
        answer(async {
            let sessions = tool_err(self.service.list_sessions(true).await, "look up sessions")?;
            let Resolved { info, note } =
                resolve(&sessions, name).map_err(|message| text(message, None))?;
            let mut result = body(info).await.unwrap_or_else(|early| early);
            if let Some(note) = note {
                result.content.insert(0, ContentBlock::text(note));
            }
            Ok(result)
        })
        .await
    }
}

/// A step of a tool handler: its value, or the answer to give instead.
type Answer<T = CallToolResult> = Result<T, CallToolResult>;

/// Run a handler body written with `?` over [`Answer`]s: an early answer and a
/// final one are both the tool's result. Never a protocol error, so the model
/// relays or retries what it is told.
async fn answer(body: impl Future<Output = Answer>) -> Result<CallToolResult, ErrorData> {
    Ok(body.await.unwrap_or_else(|early| early))
}

/// A successful answer: `body` for the listener, `structured` for the model.
fn text(body: impl Into<String>, structured: Option<Value>) -> CallToolResult {
    let mut result = CallToolResult::success(vec![ContentBlock::text(body.into())]);
    result.structured_content = structured;
    result
}

/// A service failure as a tool-level error the model should relay rather than
/// retry blindly: "Could not {what}: {error}".
fn tool_err<T>(result: claude_commander_core::Result<T>, what: &str) -> Answer<T> {
    result.map_err(|e| {
        CallToolResult::error(vec![ContentBlock::text(format!("Could not {what}: {e}"))])
    })
}

/// The answer when a `project` filter matches no project: the projects there
/// are, or that there are none.
fn no_project_matches(query: &str, projects: &[String]) -> String {
    if projects.is_empty() {
        return format!("No project matches \"{query}\". There are no projects.");
    }
    format!(
        "No project matches \"{query}\". Projects: {}.",
        format::join_words(projects, "and", Some(format::MAX_LIST))
    )
}

#[tool_router]
impl CommanderMcp {
    #[tool(
        description = "Summary of every session: how many need input, are working, are idle or are stopped, which ones need the user, and open pull requests. Use this first for any general status question."
    )]
    async fn overview(&self) -> Result<CallToolResult, ErrorData> {
        answer(async {
            let sessions = tool_err(self.service.list_sessions(true).await, "list sessions")?;
            let states = self.service.agent_states(false).await.states;
            let (body, json) = format::overview(&sessions, &states);
            Ok(text(body, Some(json)))
        })
        .await
    }

    #[tool(
        description = "List sessions one per line with their state and pull request, newest first. Optionally only one project's."
    )]
    async fn list_sessions(
        &self,
        Parameters(ListSessionsArgs { project }): Parameters<ListSessionsArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        answer(async {
            let project = project.as_deref().map(str::trim).filter(|p| !p.is_empty());
            let sessions = match project {
                None => tool_err(self.service.list_sessions(true).await, "list sessions")?,
                Some(project) => self.sessions_in_project(project).await?,
            };
            let states = self.service.agent_states(false).await.states;
            let (body, json) = format::session_list(&sessions, &states);
            Ok(text(body, Some(json)))
        })
        .await
    }

    #[tool(
        description = "Details of one session: its state, branch, pull request and how much it has changed."
    )]
    async fn get_session(
        &self,
        Parameters(SessionArgs { name }): Parameters<SessionArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.about_session(&name, |info| async move {
            // The agent state is the cached one `overview` and `list_sessions`
            // report, so the three tools agree about the same session.
            let (states, stat) = tokio::join!(
                self.service.agent_states(false),
                self.service.diff_stat(&info.session_id),
            );
            let stat = tool_err(stat, &format!("read {}", info.title))?;
            let agent = states.states.get(&info.session_id).copied();
            let (body, json) = format::session_detail(&info, agent, stat.as_deref());
            Ok(text(body, Some(json)))
        })
        .await
    }

    #[tool(
        description = "The last lines of a session's terminal, to see what its agent is saying or asking. Defaults to 20 lines."
    )]
    async fn read_session_output(
        &self,
        Parameters(OutputArgs { name, lines }): Parameters<OutputArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.about_session(&name, |info| async move {
            if !info.status.is_active() {
                return Ok(text(
                    format!("{} is stopped, so it has no live output.", info.title),
                    None,
                ));
            }
            let n = format::output_lines(lines);
            // `capture-pane -S -n` with no `-E` captures n history lines *plus
            // the whole visible pane*: tmux(1) 3.7c, capture-pane, "zero is the
            // first line of the visible pane and negative numbers are lines in
            // the history", and an omitted -E ends at the last visible line
            // (checked: `-S -2` on a 20-row pane holding 3 lines returns all
            // 20 rows). The blank rows below the prompt are therefore extra,
            // never part of the n, so n is enough for `pane_tail` to drop them
            // and still return n lines.
            let pane = tool_err(
                self.service
                    .pane_content(&info.session_id, Some(n))
                    .await,
                &format!("read {}'s output", info.title),
            )?;
            let tail = pane
                .map(|p| format::pane_tail(&strip_ansi(&p), n))
                .unwrap_or_default();
            if tail.is_empty() {
                return Ok(text(format!("{} has no output yet.", info.title), None));
            }
            Ok(text(
                format!("Last lines of {}:\n{tail}", info.title),
                Some(serde_json::json!({ "id": info.session_id, "title": info.title, "output": tail })),
            ))
        })
        .await
    }

    #[tool(
        description = "What a session has changed on its branch: by default a summary of files changed; with full=true the diff itself, truncated if long."
    )]
    async fn get_session_diff(
        &self,
        Parameters(DiffArgs { name, full }): Parameters<DiffArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.about_session(&name, |info| async move {
            let what = format!("diff {}", info.title);
            // Both forms read the review base and count untracked files, so
            // "1 file changed" and the diff itself always describe one change.
            // The full diff is composed only as far as `cap_diff` will show.
            if full {
                let diff = self
                    .service
                    .review_diff(&info.session_id, Some(format::MAX_DIFF_BYTES))
                    .await;
                let diff = tool_err(diff, &what)?;
                // No diff at all is an empty, whole one: "has no changes".
                let (raw, untracked) = diff
                    .as_ref()
                    .map_or(("", UntrackedCoverage::Complete), |d| {
                        (d.raw.as_str(), d.untracked)
                    });
                return Ok(text(format::full_diff(&info.title, raw, untracked), None));
            }
            let stat = tool_err(self.service.diff_stat(&info.session_id).await, &what)?;
            Ok(match stat.filter(|s| !s.trim().is_empty()) {
                Some(stat) => text(
                    format!("{}: {}.", info.title, stat.trim()),
                    Some(serde_json::json!({ "id": info.session_id, "diff_stat": stat })),
                ),
                None => text(format!("{} has no changes.", info.title), None),
            })
        })
        .await
    }

    #[tool(description = "List projects (git repositories) and how many sessions each has.")]
    async fn list_projects(&self) -> Result<CallToolResult, ErrorData> {
        let projects = self.service.list_projects().await;
        let (body, json) = format::project_list(&projects);
        Ok(text(body, Some(json)))
    }
}

impl CommanderMcp {
    /// The sessions of every project whose name contains `query`, or the answer
    /// explaining that none matched — told apart from a project that matched
    /// but has no sessions, which is why the projects are matched rather than
    /// the sessions' project names.
    async fn sessions_in_project(&self, query: &str) -> Answer<Vec<SessionInfo>> {
        let (projects, mut sessions) = self.service.projects_and_sessions().await;
        let matched = match_projects(&projects, query);
        if matched.is_empty() {
            let names: Vec<String> = projects.into_iter().map(|p| p.name).collect();
            return Err(text(no_project_matches(query, &names), None));
        }
        sessions.retain(|s| matched.contains(&s.project_id));
        if sessions.is_empty() {
            let names: Vec<String> = projects
                .into_iter()
                .filter(|p| matched.contains(&p.id))
                .map(|p| p.name)
                .collect();
            let verb = if names.len() == 1 { "has" } else { "have" };
            return Err(text(
                format!(
                    "{} {verb} no sessions.",
                    format::join_words(&names, "and", None)
                ),
                None,
            ));
        }
        Ok(sessions)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for CommanderMcp {
    /// `serverInfo` is the embedding application's identity (the TUI binary,
    /// or the standalone server), not this library crate's.
    fn get_info(&self) -> ServerConfig {
        let app = self.service.frontend();
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(&app.name, &app.version))
            .with_instructions(INSTRUCTIONS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use claude_commander_core::config::storage::AppState as CoreState;
    use claude_commander_core::session::{Project, SessionStatus, WorktreeSession};
    use tempfile::TempDir;

    /// A service seeded with stopped sessions (so no handler reaches tmux).
    fn seeded(dir: &TempDir, titles: &[&str]) -> CommanderMcp {
        let with_ids: Vec<(&str, Option<&str>)> = titles.iter().map(|t| (*t, None)).collect();
        seeded_at(dir, None, &with_ids)
    }

    /// [`seeded`], with a chosen id for any session that names one, and every
    /// session's worktree (and the project's repository) at `repo` when given,
    /// rather than a path that does not exist.
    fn seeded_at(
        dir: &TempDir,
        repo: Option<&std::path::Path>,
        sessions: &[(&str, Option<&str>)],
    ) -> CommanderMcp {
        let mut core = CoreState::default();
        let repo_path = repo.map_or_else(|| dir.path().join("repo"), ToOwned::to_owned);
        let mut project = Project::new("commander", repo_path, "main");
        let pid = project.id;
        for (title, id) in sessions {
            let worktree =
                repo.map_or_else(|| dir.path().join("wt").join(title), ToOwned::to_owned);
            let mut s = WorktreeSession::new(
                pid,
                *title,
                title.to_lowercase().replace(' ', "-"),
                worktree,
                "claude",
            );
            if let Some(id) = id {
                s.id = claude_commander_protocol::session::SessionId::from_uuid(
                    uuid::Uuid::parse_str(id).unwrap(),
                );
            }
            s.status = SessionStatus::Stopped;
            project.add_worktree(s.id);
            core.sessions.insert(s.id, s);
        }
        core.projects.insert(pid, project);
        let state = crate::handlers::test_support::test_state_with(dir, core);
        CommanderMcp::new(state.service)
    }

    fn body(result: &CallToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(|c| c.as_text().map(|t| t.text.clone()))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test]
    async fn overview_counts_seeded_sessions() {
        let dir = TempDir::new().unwrap();
        let mcp = seeded(&dir, &["MCP server", "Login bug"]);
        let result = mcp.overview().await.unwrap();
        assert_eq!(body(&result), "2 sessions: 2 stopped.");
        assert_eq!(result.structured_content.unwrap()["total"], 2);
    }

    #[tokio::test]
    async fn get_session_resolves_exact_fuzzy_and_reports_misses() {
        let dir = TempDir::new().unwrap();
        let mcp = seeded(&dir, &["MCP server", "Login bug", "Login page"]);
        let get = |name: &str| {
            let mcp = mcp.clone();
            let name = name.to_string();
            async move {
                body(
                    &mcp.get_session(Parameters(SessionArgs { name }))
                        .await
                        .unwrap(),
                )
            }
        };

        let exact = get("mcp server").await;
        assert!(exact.starts_with("MCP server (commander)"), "{exact}");
        assert!(exact.contains("Status: stopped."), "{exact}");

        let fuzzy = get("mcp").await;
        assert!(fuzzy.starts_with("MCP server"), "{fuzzy}");

        // An unresolved name is an ordinary answer for the model to relay, not
        // a tool error.
        let unresolved = mcp
            .get_session(Parameters(SessionArgs {
                name: "login".into(),
            }))
            .await
            .unwrap();
        assert_ne!(unresolved.is_error, Some(true));

        let ambiguous = get("login").await;
        assert!(ambiguous.contains("Did you mean"), "{ambiguous}");
        assert!(ambiguous.contains("Login bug (commander)"), "{ambiguous}");

        let missing = get("nothing like it").await;
        assert!(missing.contains("No session matches"), "{missing}");
    }

    /// A name the tools resolved by guessing is named back before the answer,
    /// in every tool that takes a session name — including an early answer.
    #[tokio::test]
    async fn a_guessed_session_is_named_before_the_answer() {
        let dir = TempDir::new().unwrap();
        let mcp = seeded(&dir, &["MCP server", "Login bug"]);
        let detail = body(
            &mcp.get_session(Parameters(SessionArgs {
                name: "mcp srvr".into(),
            }))
            .await
            .unwrap(),
        );
        assert!(
            detail.starts_with("Taking \"mcp srvr\" to mean MCP server.\nMCP server"),
            "{detail}"
        );
        let output = body(
            &mcp.read_session_output(Parameters(OutputArgs {
                name: "mcp srvr".into(),
                lines: None,
            }))
            .await
            .unwrap(),
        );
        assert!(output.starts_with("Taking \"mcp srvr\""), "{output}");
        assert!(output.ends_with("has no live output."), "{output}");
    }

    /// `serverInfo` names the application serving MCP (the TUI, or the
    /// standalone server), not this library crate.
    #[test]
    fn server_info_is_the_frontends() {
        let dir = TempDir::new().unwrap();
        let mcp = seeded(&dir, &[]);
        let info = mcp.get_info().server_info;
        assert_eq!(info.name, "claude-commander-server-test");
        assert_eq!(info.version, "0.0.0");
    }

    #[tokio::test]
    async fn get_session_accepts_an_id_prefix() {
        let dir = TempDir::new().unwrap();
        let mcp = seeded(&dir, &["MCP server"]);
        let id = mcp.service.list_sessions(true).await.unwrap()[0]
            .session_id
            .to_string();
        let result = mcp
            .get_session(Parameters(SessionArgs { name: id }))
            .await
            .unwrap();
        assert!(body(&result).starts_with("MCP server"), "{}", body(&result));
    }

    /// End to end through the service: a shared id prefix and Unicode
    /// case-equal titles are both answered with "did you mean", never with an
    /// arbitrary one of the matches.
    #[tokio::test]
    async fn get_session_reports_ambiguous_ids_and_unicode_titles() {
        let dir = TempDir::new().unwrap();
        let mcp = seeded_at(
            &dir,
            None,
            &[
                ("One", Some("3fa91111-0000-4000-8000-000000000000")),
                ("Two", Some("3fa92222-0000-4000-8000-000000000000")),
                ("Über fix", None),
                ("über fix", None),
            ],
        );
        for name in ["3fa9", "Über fix"] {
            let answer = body(
                &mcp.get_session(Parameters(SessionArgs { name: name.into() }))
                    .await
                    .unwrap(),
            );
            assert!(answer.contains("Did you mean"), "{name}: {answer}");
        }
    }

    #[tokio::test]
    async fn read_output_of_a_stopped_session_says_so() {
        let dir = TempDir::new().unwrap();
        let mcp = seeded(&dir, &["MCP server"]);
        let result = mcp
            .read_session_output(Parameters(OutputArgs {
                name: "MCP server".into(),
                lines: None,
            }))
            .await
            .unwrap();
        assert_eq!(
            body(&result),
            "MCP server is stopped, so it has no live output."
        );
    }

    #[tokio::test]
    async fn diff_of_a_session_without_a_worktree_has_no_changes() {
        let dir = TempDir::new().unwrap();
        let mcp = seeded(&dir, &["MCP server"]);
        let result = mcp
            .get_session_diff(Parameters(DiffArgs {
                name: "MCP server".into(),
                full: false,
            }))
            .await
            .unwrap();
        assert_eq!(body(&result), "MCP server has no changes.");
    }

    /// The summary and the full diff are one view of the same change: a
    /// session whose only change is an untracked new file must not be "1 file
    /// changed" in one and "no changes" in the other.
    #[tokio::test]
    async fn diff_summary_and_full_diff_agree_on_an_untracked_file() {
        let dir = TempDir::new().unwrap();
        let (_repo_dir, repo) = claude_commander_test_support::create_test_repo().await;
        std::fs::write(repo.join("new.txt"), "brand new\n").unwrap();
        let mcp = seeded_at(&dir, Some(&repo), &[("Fresh", None)]);
        let diff = |full| {
            let mcp = mcp.clone();
            async move {
                body(
                    &mcp.get_session_diff(Parameters(DiffArgs {
                        name: "Fresh".into(),
                        full,
                    }))
                    .await
                    .unwrap(),
                )
            }
        };

        let summary = diff(false).await;
        assert!(summary.contains("1 file changed"), "{summary}");
        let full = diff(true).await;
        assert!(full.contains("+++ b/new.txt"), "{full}");
        assert!(full.contains("+brand new"), "{full}");
    }

    #[tokio::test]
    async fn list_sessions_filters_by_project_and_explains_a_miss() {
        let dir = TempDir::new().unwrap();
        let mcp = seeded(&dir, &["MCP server", "Login bug"]);
        let all = body(
            &mcp.list_sessions(Parameters(ListSessionsArgs {
                project: Some("COMM".into()),
            }))
            .await
            .unwrap(),
        );
        assert!(all.starts_with("2 sessions:"), "{all}");
        let none = body(
            &mcp.list_sessions(Parameters(ListSessionsArgs {
                project: Some("webapp".into()),
            }))
            .await
            .unwrap(),
        );
        assert_eq!(none, "No project matches \"webapp\". Projects: commander.");
    }

    /// The filter selects sessions by the matched projects' ids: "webapp"
    /// lists only that project's sessions, "web" both projects'.
    #[tokio::test]
    async fn list_sessions_filters_by_the_matched_projects() {
        let dir = TempDir::new().unwrap();
        let mut core = CoreState::default();
        for (name, title) in [("web", "Alpha"), ("webapp", "Beta")] {
            let mut project = Project::new(name, dir.path().join(name), "main");
            let mut s = WorktreeSession::new(
                project.id,
                title,
                title.to_lowercase(),
                dir.path().join("wt").join(title),
                "claude",
            );
            s.status = SessionStatus::Stopped;
            project.add_worktree(s.id);
            core.sessions.insert(s.id, s);
            core.projects.insert(project.id, project);
        }
        let state = crate::handlers::test_support::test_state_with(&dir, core);
        let mcp = CommanderMcp::new(state.service);
        let list = |project: &str| {
            let mcp = mcp.clone();
            let project = Some(project.to_string());
            async move {
                body(
                    &mcp.list_sessions(Parameters(ListSessionsArgs { project }))
                        .await
                        .unwrap(),
                )
            }
        };

        let webapp = list("webapp").await;
        assert!(webapp.starts_with("1 session:"), "{webapp}");
        assert!(
            webapp.contains("Beta") && !webapp.contains("Alpha"),
            "{webapp}"
        );
        let web = list("web").await;
        assert!(web.starts_with("2 sessions:"), "{web}");
    }

    /// A project that exists but has no sessions is not "no project matches".
    #[tokio::test]
    async fn list_sessions_of_an_empty_project_says_it_has_none() {
        let dir = TempDir::new().unwrap();
        let mcp = seeded(&dir, &[]);
        let result = mcp
            .list_sessions(Parameters(ListSessionsArgs {
                project: Some("Commander".into()),
            }))
            .await
            .unwrap();
        assert_eq!(body(&result), "commander has no sessions.");
    }

    /// With no projects at all there is no list to offer, so do not render an
    /// empty "Projects: ." one.
    #[tokio::test]
    async fn list_sessions_with_no_projects_says_so() {
        let dir = TempDir::new().unwrap();
        let state = crate::handlers::test_support::test_state(&dir);
        let mcp = CommanderMcp::new(state.service);
        let result = mcp
            .list_sessions(Parameters(ListSessionsArgs {
                project: Some("webapp".into()),
            }))
            .await
            .unwrap();
        assert_eq!(
            body(&result),
            "No project matches \"webapp\". There are no projects."
        );
    }

    #[tokio::test]
    async fn list_projects_names_them() {
        let dir = TempDir::new().unwrap();
        let mcp = seeded(&dir, &["MCP server"]);
        let result = mcp.list_projects().await.unwrap();
        assert_eq!(body(&result), "1 project: commander (1 session).");
    }

    #[test]
    fn exactly_the_read_tools_are_registered() {
        let dir = TempDir::new().unwrap();
        let mcp = seeded(&dir, &[]);
        let mut names: Vec<String> = mcp
            .tool_router
            .list_all()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "get_session",
                "get_session_diff",
                "list_projects",
                "list_sessions",
                "overview",
                "read_session_output",
            ]
        );
    }
}

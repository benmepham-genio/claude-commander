//! Session and project lookup by user-supplied identifier.
//!
//! Shared resolution logic used by the service layer ([`crate::api`]), the CLI
//! and the HTTP server — every frontend resolves a session query through the
//! same matching rules so an ID prefix, a full UUID or a title behaves
//! identically whichever surface the user reaches for.

use crate::config::AppState;
use crate::error::{SessionCandidate, SessionError};
use crate::session::WorktreeSession;

/// A blank query (empty or whitespace-only) never identifies a session.
///
/// `""` is a prefix of every ID and equals an empty title, so without this
/// guard it resolved to an arbitrary session — reachable remotely, since
/// `/ws/attach` feeds the client's `session_id` straight into
/// [`find_session`]. Non-blank short prefixes are deliberately still accepted:
/// they are ordinary CLI/TUI input, and one shared by several sessions is a
/// [`SessionError::Ambiguous`] rather than a guess.
fn is_blank(query: &str) -> bool {
    query.trim().is_empty()
}

/// One rung of the lookup ladder. A lookup tries its tiers strictest first and
/// stops at the first that matches anything, so a looser tier can never
/// override a stricter one, and a tier matching several sessions is an error,
/// never a pick.
#[derive(Clone, Copy)]
enum Tier {
    /// Case-insensitive exact title.
    Title,
    /// The full 36-char UUID, as the HTTP API hands it to clients.
    FullId,
    /// A prefix of the 8-char display id (`SessionId`'s `Display`), as the
    /// CLI/TUI show it.
    IdPrefix,
}

impl Tier {
    fn matches(self, session: &WorktreeSession, query: &str, query_lower: &str) -> bool {
        match self {
            Tier::Title => session.title.to_lowercase() == query_lower,
            Tier::FullId => session.id.as_uuid().to_string() == query,
            Tier::IdPrefix => session.id.to_string().starts_with(query),
        }
    }
}

/// Run `tiers` in order: the first tier with exactly one match resolves the
/// query, the first with several is [`SessionError::Ambiguous`], and no match
/// in any tier is `Ok(None)`.
fn resolve<'a>(
    state: &'a AppState,
    query: &str,
    tiers: &[Tier],
) -> crate::Result<Option<&'a WorktreeSession>> {
    if is_blank(query) {
        return Ok(None);
    }
    let query_lower = query.to_lowercase();
    for &tier in tiers {
        let mut matches: Vec<&WorktreeSession> = state
            .sessions
            .values()
            .filter(|s| tier.matches(s, query, &query_lower))
            .collect();
        match matches.len() {
            0 => continue,
            1 => return Ok(matches.pop()),
            _ => return Err(ambiguous(query, matches).into()),
        }
    }
    Ok(None)
}

fn ambiguous(query: &str, matches: Vec<&WorktreeSession>) -> SessionError {
    let mut candidates: Vec<SessionCandidate> = matches
        .into_iter()
        .map(|s| SessionCandidate {
            id: s.id,
            title: s.title.clone(),
        })
        .collect();
    // `AppState::sessions` is a `HashMap`; sort so the message is stable.
    candidates.sort_by_cached_key(|c| (c.title.to_lowercase(), *c.id.as_uuid()));
    SessionError::Ambiguous {
        query: query.to_string(),
        candidates,
    }
}

/// Find a session by title (case-insensitive), full ID, or ID prefix.
///
/// Tiers, strictest first: an exact title, then the full UUID (as the HTTP
/// API returns it), then a prefix of the 8-char display id (as the CLI/TUI
/// show it). The first tier that matches decides, so a title wins even when
/// other sessions' ids happen to start with the query. A tier matching several
/// sessions (a prefix several ids share, or a title several sessions share)
/// is [`SessionError::Ambiguous`], naming them. A blank query matches nothing.
pub fn find_session<'a>(
    state: &'a AppState,
    query: &str,
) -> crate::Result<Option<&'a WorktreeSession>> {
    resolve(state, query, &[Tier::Title, Tier::FullId, Tier::IdPrefix])
}

/// Resolve a session by an *exact* identifier: a case-insensitive exact title
/// match or a full session-ID match.
///
/// Unlike [`find_session`], this performs no prefix matching, so a destructive
/// command can never act on the wrong session merely because the query was a
/// prefix of its ID. Two sessions sharing a title is
/// [`SessionError::Ambiguous`] rather than an arbitrary pick.
pub fn find_session_exact<'a>(
    state: &'a AppState,
    query: &str,
) -> crate::Result<Option<&'a WorktreeSession>> {
    resolve(state, query, &[Tier::Title, Tier::FullId])
}

/// Resolve a `--project <name>` flag to the project's on-disk repo path using a
/// backend's [`Snapshot`](crate::api::Snapshot). Matches a
/// project by name (case-insensitive) and returns its `repo_path` — the path
/// the session's worktree will fork from. For a remote backend this is the
/// server-side path, so the caller never has to know it.
///
/// Both failures return a [`ConfigError::InvalidValue`](crate::error::ConfigError):
/// - **No match**: lists the available project names (an empty list reports
///   "none found" — e.g. a fresh remote with no sessions yet; seed one with
///   `--path`), so a typo is as actionable as an unknown `--remote` server.
/// - **Ambiguous match**: project names are derived from repo directory names
///   and are *not* unique, so two projects can share one. Rather than silently
///   pick the first, report the collision and direct the caller to `--path`
///   (which names an exact directory).
pub fn resolve_project_path(
    projects: &[crate::api::ProjectInfo],
    name: &str,
) -> crate::Result<std::path::PathBuf> {
    let mut matches = projects
        .iter()
        .filter(|p| p.name.eq_ignore_ascii_case(name));

    let Some(first) = matches.next() else {
        let available = if projects.is_empty() {
            "none found".to_string()
        } else {
            projects
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        return Err(crate::error::ConfigError::InvalidValue {
            key: "project".to_string(),
            reason: format!("no project named '{name}' (available: {available})"),
        }
        .into());
    };

    if matches.next().is_some() {
        return Err(crate::error::ConfigError::InvalidValue {
            key: "project".to_string(),
            reason: format!(
                "'{name}' matches more than one project — disambiguate with --path <repo path>"
            ),
        }
        .into());
    }

    Ok(first.repo_path.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{ProjectId, SessionId, WorktreeSession};
    use std::path::PathBuf;

    fn make_state(sessions: Vec<WorktreeSession>) -> AppState {
        let mut state = AppState::new();
        for s in sessions {
            state.sessions.insert(s.id, s);
        }
        state
    }

    fn make_session(title: &str) -> WorktreeSession {
        WorktreeSession::new(
            ProjectId::new(),
            title,
            format!("branch-{}", title),
            PathBuf::from("/tmp/wt"),
            "claude",
        )
    }

    /// A session whose id is the given UUID, so tests can make ids collide on
    /// a prefix deliberately.
    fn session_with_id(title: &str, uuid: &str) -> WorktreeSession {
        let mut s = make_session(title);
        s.id = SessionId::from_uuid(uuid.parse().unwrap());
        s
    }

    /// Resolve `query`, expecting exactly one session, and return its id.
    fn found(result: crate::Result<Option<&WorktreeSession>>) -> SessionId {
        result
            .expect("lookup errored")
            .expect("lookup found nothing")
            .id
    }

    fn not_found(result: crate::Result<Option<&WorktreeSession>>) -> bool {
        matches!(result, Ok(None))
    }

    /// The candidates of an ambiguity error, or a panic for anything else.
    fn ambiguous_candidates(result: crate::Result<Option<&WorktreeSession>>) -> Vec<SessionId> {
        match result {
            Err(crate::Error::Session(SessionError::Ambiguous { candidates, .. })) => {
                candidates.into_iter().map(|c| c.id).collect()
            }
            Err(e) => panic!("expected Ambiguous, got error {e}"),
            Ok(found) => panic!("expected Ambiguous, got {:?}", found.map(|s| s.id)),
        }
    }

    const ABCD_1: &str = "abcd1111-0000-4000-8000-000000000001";
    const ABCD_2: &str = "abcd2222-0000-4000-8000-000000000002";

    #[test]
    fn finds_by_exact_title() {
        let s = make_session("fix-auth");
        let state = make_state(vec![s.clone()]);
        assert_eq!(found(find_session(&state, "fix-auth")), s.id);
    }

    #[test]
    fn finds_by_title_case_insensitive() {
        let s = make_session("Fix-Auth");
        let state = make_state(vec![s.clone()]);
        assert_eq!(found(find_session(&state, "fix-auth")), s.id);
    }

    #[test]
    fn finds_by_id_prefix() {
        let s = make_session("my-session");
        let id_prefix = &s.id.to_string()[..4];
        let state = make_state(vec![s.clone()]);
        assert_eq!(found(find_session(&state, id_prefix)), s.id);
    }

    #[test]
    fn finds_by_full_uuid() {
        // The HTTP API hands clients the full 36-char UUID, not the 8-char
        // display. `find_session` must resolve it (B1 regression).
        let s = make_session("my-session");
        let full_uuid = s.id.as_uuid().to_string();
        assert!(
            full_uuid.len() > 8,
            "full uuid should be longer than display"
        );
        let state = make_state(vec![s.clone()]);
        assert_eq!(found(find_session(&state, &full_uuid)), s.id);
    }

    #[test]
    fn returns_none_when_no_match() {
        let state = make_state(vec![make_session("something")]);
        assert!(not_found(find_session(&state, "nonexistent")));
    }

    #[test]
    fn returns_none_on_empty_state() {
        let state = AppState::new();
        assert!(not_found(find_session(&state, "anything")));
    }

    #[test]
    fn prefix_shared_by_several_ids_is_ambiguous_and_names_them() {
        // The bug: the first match in `HashMap` order used to win, so a
        // command could silently act on the wrong session.
        let a = session_with_id("fix auth", ABCD_1);
        let b = session_with_id("login page", ABCD_2);
        let state = make_state(vec![a.clone(), b.clone()]);

        let err = find_session(&state, "abcd").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains(&format!("{ABCD_1} (fix auth)"))
                && msg.contains(&format!("{ABCD_2} (login page)")),
            "the error must name every candidate: {msg}"
        );

        let mut ids = ambiguous_candidates(find_session(&state, "abcd"));
        ids.sort_by_key(|id| *id.as_uuid());
        assert_eq!(ids, vec![a.id, b.id]);
    }

    #[test]
    fn a_longer_prefix_disambiguates() {
        let a = session_with_id("fix auth", ABCD_1);
        let b = session_with_id("login page", ABCD_2);
        let state = make_state(vec![a.clone(), b]);
        assert_eq!(found(find_session(&state, "abcd1")), a.id);
    }

    #[test]
    fn exact_title_beats_an_ambiguous_prefix() {
        // Two ids start with "abcd", but a third session is *titled* "abcd":
        // the stricter title tier decides before the prefix tier is consulted.
        let titled = make_session("abcd");
        let state = make_state(vec![
            session_with_id("one", ABCD_1),
            session_with_id("two", ABCD_2),
            titled.clone(),
        ]);
        assert_eq!(found(find_session(&state, "abcd")), titled.id);
    }

    #[test]
    fn exact_title_beats_a_single_prefix_match() {
        let titled = make_session("abcd");
        let state = make_state(vec![session_with_id("one", ABCD_1), titled.clone()]);
        assert_eq!(found(find_session(&state, "abcd")), titled.id);
    }

    #[test]
    fn full_id_resolves_despite_a_shared_prefix() {
        let a = session_with_id("one", ABCD_1);
        let state = make_state(vec![a.clone(), session_with_id("two", ABCD_2)]);
        assert_eq!(found(find_session(&state, ABCD_1)), a.id);
    }

    #[test]
    fn duplicate_titles_are_ambiguous() {
        let state = make_state(vec![make_session("dup"), make_session("Dup")]);
        assert_eq!(ambiguous_candidates(find_session(&state, "dup")).len(), 2);
    }

    #[test]
    fn empty_query_matches_nothing() {
        // "" is a prefix of every ID. `/ws/attach` feeds a client-supplied
        // `session_id` straight in, so `{"session_id": ""}` used to attach to
        // an arbitrary session. Blank is not-found, not ambiguous.
        let state = make_state(vec![make_session("a"), make_session("b")]);
        assert!(not_found(find_session(&state, "")));
    }

    #[test]
    fn whitespace_only_query_matches_nothing() {
        let state = make_state(vec![make_session("a"), make_session("b")]);
        for q in [" ", "   ", "\t", "\n"] {
            assert!(not_found(find_session(&state, q)), "query {q:?} matched");
        }
    }

    #[test]
    fn empty_query_does_not_match_an_empty_title() {
        // Title matching must not let "" resolve either.
        let state = make_state(vec![make_session("")]);
        assert!(not_found(find_session(&state, "")));
        assert!(not_found(find_session_exact(&state, "")));
    }

    #[test]
    fn single_char_id_prefix_still_resolves() {
        // Short prefixes are legitimate CLI/TUI input; only blank is rejected.
        let s = make_session("my-session");
        let id_prefix = &s.id.to_string()[..1];
        let state = make_state(vec![s.clone()]);
        assert_eq!(found(find_session(&state, id_prefix)), s.id);
    }

    // -- find_session_exact tests --

    #[test]
    fn exact_matches_full_title_case_insensitive() {
        let s = make_session("Fix-Auth");
        let state = make_state(vec![s.clone()]);
        assert_eq!(found(find_session_exact(&state, "fix-auth")), s.id);
    }

    #[test]
    fn exact_matches_full_id() {
        let s = make_session("my-session");
        // The full 36-char UUID, as the HTTP API returns it — not the 8-char
        // `Display` prefix.
        let full_id = s.id.as_uuid().to_string();
        let state = make_state(vec![s.clone()]);
        assert_eq!(found(find_session_exact(&state, &full_id)), s.id);
    }

    #[test]
    fn exact_does_not_match_id_prefix() {
        // A prefix of an ID must NOT resolve for a destructive command.
        let s = make_session("my-session");
        let id_prefix = &s.id.to_string()[..4];
        let state = make_state(vec![s]);
        assert!(not_found(find_session_exact(&state, id_prefix)));
    }

    #[test]
    fn exact_ignores_a_shared_prefix_rather_than_reporting_it() {
        // Exact lookup has no prefix tier, so a prefix two ids share is simply
        // not found, never ambiguous.
        let state = make_state(vec![
            session_with_id("one", ABCD_1),
            session_with_id("two", ABCD_2),
        ]);
        assert!(not_found(find_session_exact(&state, "abcd")));
    }

    #[test]
    fn exact_empty_query_is_not_found() {
        // An empty string is a prefix of every ID; it must never resolve.
        let state = make_state(vec![make_session("a"), make_session("b")]);
        assert!(not_found(find_session_exact(&state, "")));
    }

    #[test]
    fn exact_reports_ambiguity_on_duplicate_titles() {
        let a = make_session("dup");
        let b = make_session("dup");
        let state = make_state(vec![a.clone(), b.clone()]);
        let mut ids = ambiguous_candidates(find_session_exact(&state, "dup"));
        ids.sort_by_key(|id| *id.as_uuid());
        let mut want = vec![a.id, b.id];
        want.sort_by_key(|id| *id.as_uuid());
        assert_eq!(ids, want);
    }

    #[test]
    fn an_id_named_by_an_ambiguity_message_resolves_exactly() {
        // The message is what an operator copies from; `find_session_exact`
        // (CLI delete/keep-alive, `?exact=true`) takes no prefix, so the id
        // it names must be the full one — and two ids sharing their first
        // eight characters must still print differently.
        let state = make_state(vec![
            session_with_id("dup", "abcd1234-0000-4000-8000-000000000001"),
            session_with_id("dup", "abcd1234-0000-4000-8000-000000000002"),
        ]);
        let msg = find_session_exact(&state, "dup").unwrap_err().to_string();
        let ids: Vec<&str> = msg
            .split_once(" sessions: ")
            .expect("message lists candidates")
            .1
            .split(", ")
            .map(|c| c.split(' ').next().unwrap())
            .collect();
        assert_eq!(ids.len(), 2, "{msg}");
        assert_ne!(ids[0], ids[1], "candidates must be distinguishable: {msg}");
        for id in ids {
            let s = find_session_exact(&state, id)
                .expect("lookup errored")
                .unwrap_or_else(|| panic!("{id} from {msg:?} did not resolve"));
            assert_eq!(s.id.as_uuid().to_string(), id);
        }
    }

    #[test]
    fn exact_returns_not_found_when_no_match() {
        let state = make_state(vec![make_session("something")]);
        assert!(not_found(find_session_exact(&state, "nonexistent")));
    }

    // -- resolve_project_path tests --

    fn make_project_info(name: &str, repo_path: &str) -> crate::api::ProjectInfo {
        crate::api::ProjectInfo {
            id: ProjectId::new(),
            name: name.to_string(),
            repo_path: PathBuf::from(repo_path),
            main_branch: "main".to_string(),
            session_ids: Vec::new(),
            origin_url: None,
            workspace: None,
        }
    }

    #[test]
    fn resolve_project_path_matches_case_insensitively() {
        let projects = vec![
            make_project_info("Genio", "/home/mark/genio"),
            make_project_info("other", "/home/mark/other"),
        ];
        let path = resolve_project_path(&projects, "genio").unwrap();
        assert_eq!(path, PathBuf::from("/home/mark/genio"));
    }

    #[test]
    fn resolve_project_path_unknown_lists_available() {
        let projects = vec![make_project_info("genio", "/home/mark/genio")];
        let err = resolve_project_path(&projects, "nope").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("no project named 'nope'") && msg.contains("genio"),
            "unknown project must name the miss and list projects: {err}"
        );
    }

    #[test]
    fn resolve_project_path_empty_reports_none_found() {
        let err = resolve_project_path(&[], "genio").unwrap_err();
        assert!(
            err.to_string().contains("none found"),
            "with no projects the error must say none were found: {err}"
        );
    }

    #[test]
    fn resolve_project_path_ambiguous_errors_with_path_hint() {
        // Project names aren't unique (they come from repo dir names), so two
        // projects named "app" at different paths must not silently pick one.
        let projects = vec![
            make_project_info("app", "/home/mark/one/app"),
            make_project_info("App", "/home/mark/two/app"),
        ];
        let err = resolve_project_path(&projects, "app").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("more than one project") && msg.contains("--path"),
            "ambiguous project must error and point at --path: {err}"
        );
    }
}

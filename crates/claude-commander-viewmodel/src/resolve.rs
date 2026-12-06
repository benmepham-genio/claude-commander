//! Turning a loosely spoken session or project name into the thing it names.
//!
//! A client — especially a voice one — names sessions loosely: "the login fix",
//! "mcp server", a branch name read aloud. Resolution therefore runs in tiers,
//! strictest first, and stops at the first tier that matches anything:
//!
//! 1. **Exact** title (case-insensitive, Unicode-aware) or full id — the rule
//!    core's `session::lookup::find_session_exact` applies.
//! 2. **Id prefix** — any prefix of the full id, only for a query that looks
//!    like an id (see [`looks_like_id`]), so a word never prefix-matches one.
//! 3. **Normalised equality** — title or branch equal once case and
//!    punctuation are ignored ("mcp-server" ≡ "MCP server").
//! 4. **All words** — every word of the query starts a word of the title or
//!    branch ("auth" finds "Auth refactor"; "test" does not find "Contest").
//! 5. **Fuzzy** — [`fuzzy_score`](crate::query::fuzzy_score), the scorer the
//!    TUI palette and the Flutter client rank sessions with, over the title and
//!    branch (not the program, which names the agent rather than the session).
//!    Only for a query of at least three characters. The best score wins, as a
//!    [`Resolution::Guessed`] the caller should name; only matches tied with it
//!    are ambiguous.
//!
//! Every tier runs over one session list rather than through core's lookups,
//! because core's stop at the id-prefix tier (the CLI and HTTP API stay
//! exact/prefix-only on purpose) and hold `AppState`, which a client of the
//! wire types never sees.
//!
//! A tier that matches more than one session is *ambiguous*, and the caller is
//! expected to offer the candidates rather than guess.

use claude_commander_protocol::api::{ProjectInfo, SessionInfo};
use claude_commander_protocol::session::ProjectId;

use crate::query::fuzzy_score;

/// How many candidates an ambiguous resolution offers.
pub const MAX_CANDIDATES: usize = 5;

/// The fewest characters (ignoring spaces and punctuation) a query needs before
/// the fuzzy tier will guess from it.
const MIN_FUZZY_CHARS: usize = 3;

/// Something a spoken name can resolve to: a session or a project.
pub trait Named {
    /// The display name, matched exactly (case-insensitively) and loosely.
    fn title(&self) -> &str;
    /// A second name matched only by the loose tiers (a session's branch).
    fn alias(&self) -> Option<&str>;
    /// The full id, as its hyphenated UUID.
    fn full_id(&self) -> String;
}

impl Named for SessionInfo {
    fn title(&self) -> &str {
        &self.title
    }
    fn alias(&self) -> Option<&str> {
        Some(&self.branch)
    }
    fn full_id(&self) -> String {
        self.session_id.as_uuid().to_string()
    }
}

/// A project has one name; its repository path is not something said aloud.
impl Named for ProjectInfo {
    fn title(&self) -> &str {
        &self.name
    }
    fn alias(&self) -> Option<&str> {
        None
    }
    fn full_id(&self) -> String {
        self.id.as_uuid().to_string()
    }
}

/// Which tier found a [`Resolution::Found`] match (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    /// 1: the exact title (case-insensitively) or the full id.
    Exact,
    /// 2: a prefix of the id, of a query that looks like one.
    IdPrefix,
    /// 3: the title or branch, ignoring case and punctuation.
    Normalised,
    /// 4: every word of the query starts a word of the title or branch.
    AllWords,
}

/// The shortest id prefix [`Tier::is_confident`] accepts: the 8-character
/// display id. The id-prefix tier itself takes 4 characters with a digit,
/// which is fine for finding a session to describe and too little to act on.
pub const MIN_ACTION_ID_PREFIX: usize = 8;

impl Tier {
    /// Whether a match this tier found for `query` is confident enough to act
    /// on: the exact title or id, the title or branch give or take case and
    /// punctuation, or an id prefix of at least [`MIN_ACTION_ID_PREFIX`]
    /// characters. A match on the start of the title's words is not — "l" or
    /// "login" starts plenty of names that were not meant.
    pub fn is_confident(self, query: &str) -> bool {
        match self {
            Self::Exact | Self::Normalised => true,
            Self::IdPrefix => query.chars().filter(|c| *c != '-').count() >= MIN_ACTION_ID_PREFIX,
            Self::AllWords => false,
        }
    }
}

/// The outcome of resolving a session (or project) name.
#[derive(Debug)]
pub enum Resolution<'a, T = SessionInfo> {
    /// The one match, and the tier that found it.
    Found(&'a T, Tier),
    /// Only the fuzzy tier matched, and this one scored best: a likely
    /// answer, but a guess, so a caller should say which one it took the
    /// name to mean.
    Guessed(&'a T),
    /// Several match equally well — in the fuzzy tier, several tie for the
    /// best score.
    Ambiguous {
        /// The first [`MAX_CANDIDATES`] of them, in list order.
        candidates: Vec<&'a T>,
        /// How many matched in all, so a caller can say "or N more".
        total: usize,
    },
    NotFound,
}

impl<'a, T> Resolution<'a, T> {
    /// `matches` from one tier: none, one (as `one` makes it), or several.
    fn from_matches(mut matches: Vec<&'a T>, one: impl FnOnce(&'a T) -> Self) -> Option<Self> {
        match matches.len() {
            0 => None,
            1 => Some(one(matches[0])),
            total => {
                matches.truncate(MAX_CANDIDATES);
                Some(Self::Ambiguous {
                    candidates: matches,
                    total,
                })
            }
        }
    }
}

/// Lowercase, with every run of non-alphanumerics collapsed to one space.
fn normalise(s: &str) -> String {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether `query` should be tried as an id prefix: 4+ hex digits (dashes
/// allowed), and either a decimal digit among them or the 8+ characters of a
/// copied display id. The digit rule keeps hex-letter words ("cafe", "added",
/// "decade") on the name tiers.
fn looks_like_id(query: &str) -> bool {
    query.len() >= 4
        && query.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
        && (query.len() >= 8 || query.chars().any(|c| c.is_ascii_digit()))
}

/// Resolve `query` against `sessions`, all tiers.
pub fn resolve_session<'a>(sessions: &'a [SessionInfo], query: &str) -> Resolution<'a> {
    resolve(sessions, query)
}

/// Resolve `query` against `projects` by name, all tiers — the same rules as
/// [`resolve_session`], over the project name alone.
pub fn resolve_project<'a>(
    projects: &'a [ProjectInfo],
    query: &str,
) -> Resolution<'a, ProjectInfo> {
    resolve(projects, query)
}

/// Every tier, over anything [`Named`].
fn resolve<'a, T: Named>(items: &'a [T], query: &str) -> Resolution<'a, T> {
    let query = query.trim();
    if query.is_empty() {
        return Resolution::NotFound;
    }
    resolve_exact(items, query).unwrap_or_else(|| resolve_loose(items, query))
}

/// Tiers 1–2: exact title or full id, then id prefix.
fn resolve_exact<'a, T: Named>(items: &'a [T], query: &str) -> Option<Resolution<'a, T>> {
    let lower = query.to_lowercase();
    let exact = items
        .iter()
        .filter(|s| s.title().to_lowercase() == lower || s.full_id() == lower)
        .collect();
    if let Some(r) = Resolution::from_matches(exact, |s| Resolution::Found(s, Tier::Exact)) {
        return Some(r);
    }
    if !looks_like_id(query) {
        return None;
    }
    let by_prefix = items
        .iter()
        .filter(|s| s.full_id().starts_with(&lower))
        .collect();
    Resolution::from_matches(by_prefix, |s| Resolution::Found(s, Tier::IdPrefix))
}

/// Tiers 3–5.
fn resolve_loose<'a, T: Named>(items: &'a [T], query: &str) -> Resolution<'a, T> {
    let q = normalise(query);
    if q.is_empty() {
        return Resolution::NotFound;
    }
    // Each one's title and alias (a session's branch), normalised once for all
    // three tiers.
    let fields: Vec<(&T, Vec<String>)> = items
        .iter()
        .map(|s| {
            let names = std::iter::once(s.title()).chain(s.alias());
            (s, names.map(normalise).collect())
        })
        .collect();

    let equal = fields
        .iter()
        .filter(|(_, f)| f.contains(&q))
        .map(|(s, _)| *s)
        .collect();
    if let Some(r) = Resolution::from_matches(equal, |s| Resolution::Found(s, Tier::Normalised)) {
        return r;
    }

    // Each query word must start a word of the title or branch: "auth" finds
    // "Authentication flow", but "test" does not find "Contest page".
    let words: Vec<&str> = q.split(' ').collect();
    let all_words = fields
        .iter()
        .filter(|(_, f)| {
            words.iter().all(|w| {
                f.iter()
                    .flat_map(|field| field.split(' '))
                    .any(|token| token.starts_with(w))
            })
        })
        .map(|(s, _)| *s)
        .collect();
    if let Some(r) = Resolution::from_matches(all_words, |s| Resolution::Found(s, Tier::AllWords)) {
        return r;
    }

    // A query this short is a subsequence of nearly every name, so a fuzzy
    // match on it would be noise rather than a guess.
    if q.chars().filter(|c| *c != ' ').count() < MIN_FUZZY_CHARS {
        return Resolution::NotFound;
    }

    // The fields are normalised like the query, so a spoken "web terminal"
    // scores against a branch's `web-terminal` as it would against a title.
    //
    // Title and branch only — deliberately *not* `session_score`, which the
    // palette uses and which also scores the program. A program names the
    // agent, not the session, and nearly every session runs the same one, so
    // scoring it made "claud" or "cld" match every session at once.
    let scored: Vec<(i64, &T)> = fields
        .iter()
        .filter_map(|(s, f)| {
            let best = f.iter().filter_map(|field| fuzzy_score(field, &q)).max()?;
            Some((best, *s))
        })
        .collect();
    // Only the matches tied with the best score are candidates: a fuzzy match
    // that clearly beats the rest is the answer, not one option among many.
    let Some(best) = scored.iter().map(|(score, _)| *score).max() else {
        return Resolution::NotFound;
    };
    let tied = scored
        .into_iter()
        .filter(|(score, _)| *score == best)
        .map(|(_, s)| s)
        .collect();
    Resolution::from_matches(tied, Resolution::Guessed).unwrap_or(Resolution::NotFound)
}

/// The projects whose name contains `query`, case-insensitively, in the order
/// given. A blank query matches none.
pub fn match_projects(projects: &[ProjectInfo], query: &str) -> Vec<ProjectId> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    projects
        .iter()
        .filter(|p| p.name.to_lowercase().contains(&needle))
        .map(|p| p.id)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use claude_commander_protocol::session::{SessionId, SessionStatus};

    /// A wire `SessionInfo` built from JSON, so the fixture tracks the shape.
    fn info_with(title: &str, branch: &str, program: &str, id: SessionId) -> SessionInfo {
        serde_json::from_value(serde_json::json!({
            "id": id.to_string(),
            "session_id": id,
            "title": title,
            "branch": branch,
            "status": SessionStatus::Running,
            "program": program,
            "project_id": ProjectId::new(),
            "project_name": "p",
            "pr_number": null,
            "pr_url": null,
            "pr_state": "open",
            "pr_draft": false,
            "pr_labels": [],
            "review_decision": null,
            "pr_reviewers": [],
            "created_at": "2026-01-01T00:00:00Z",
        }))
        .unwrap()
    }

    fn info(title: &str) -> SessionInfo {
        info_with(
            title,
            &title.to_lowercase().replace(' ', "-"),
            "claude",
            SessionId::new(),
        )
    }

    fn with_id(title: &str, id: &str) -> SessionInfo {
        let id: SessionId = serde_json::from_value(serde_json::json!(id)).unwrap();
        info_with(title, &title.to_lowercase(), "claude", id)
    }

    fn titles(r: &Resolution) -> Vec<String> {
        match r {
            Resolution::Found(s, _) | Resolution::Guessed(s) => vec![s.title.clone()],
            Resolution::Ambiguous { candidates, .. } => {
                candidates.iter().map(|s| s.title.clone()).collect()
            }
            Resolution::NotFound => vec![],
        }
    }

    fn fixture() -> Vec<SessionInfo> {
        let mut a = info("MCP server");
        a.branch = "mcp".into();
        let mut b = info("Fix web terminal resize");
        b.branch = "fix-web-terminal-manual-window-resize".into();
        let mut c = info("Login bug");
        c.branch = "login-bug".into();
        let mut d = info("Login page styling");
        d.branch = "login-styling".into();
        vec![a, b, c, d]
    }

    /// A found match says which tier found it, so a caller can hold an
    /// action to a stricter standard than a question.
    #[test]
    fn a_found_match_names_its_tier() {
        let mut sessions = fixture();
        sessions.push(with_id("Pinned", "3fa91111-0000-4000-8000-000000000000"));
        let tier = |q: &str| match resolve_session(&sessions, q) {
            Resolution::Found(_, tier) => tier,
            other => panic!("{q}: {other:?}"),
        };
        assert_eq!(tier("mcp SERVER"), Tier::Exact);
        assert_eq!(tier("3fa91111-0000-4000-8000-000000000000"), Tier::Exact);
        assert_eq!(tier("3fa91111"), Tier::IdPrefix);
        assert_eq!(tier("mcp-server"), Tier::Normalised);
        assert_eq!(tier("login-styling"), Tier::Normalised);
        assert_eq!(tier("web terminal"), Tier::AllWords);
        assert_eq!(tier("pin"), Tier::AllWords);
    }

    /// Only a match that says which one it means is enough to act on: not
    /// one on the start of the title's words, nor an id prefix shorter than
    /// the display id (dashes not counted).
    #[test]
    fn confidence_depends_on_the_tier_and_the_id_prefix_length() {
        assert!(Tier::Exact.is_confident("Login fix"));
        assert!(Tier::Normalised.is_confident("login-fix"));
        assert!(!Tier::AllWords.is_confident("login"));
        assert!(!Tier::IdPrefix.is_confident("3fa9111"));
        assert!(Tier::IdPrefix.is_confident("3fa91111"));
        assert!(!Tier::IdPrefix.is_confident("3fa9-111"));
    }

    #[test]
    fn punctuation_and_case_are_ignored_for_equality() {
        let sessions = fixture();
        let r = resolve_session(&sessions, "mcp-server");
        assert!(matches!(r, Resolution::Found(..)), "{r:?}");
        assert_eq!(titles(&r), ["MCP server"]);
        // A branch name read aloud.
        assert_eq!(
            titles(&resolve_session(&sessions, "login bug")),
            ["Login bug"]
        );
    }

    #[test]
    fn every_word_must_appear() {
        let sessions = fixture();
        let r = resolve_session(&sessions, "web terminal");
        assert!(matches!(r, Resolution::Found(..)), "{r:?}");
        assert_eq!(titles(&r), ["Fix web terminal resize"]);
    }

    #[test]
    fn a_word_shared_by_several_sessions_is_ambiguous() {
        let sessions = fixture();
        let r = resolve_session(&sessions, "login");
        assert!(matches!(r, Resolution::Ambiguous { .. }), "{r:?}");
        let mut t = titles(&r);
        t.sort();
        assert_eq!(t, ["Login bug", "Login page styling"]);
    }

    #[test]
    fn fuzzy_matching_catches_a_loose_name() {
        // Not a word match ("termnl" is a subsequence of "terminal").
        let sessions = fixture();
        let r = resolve_session(&sessions, "termnl resize");
        assert!(matches!(r, Resolution::Guessed(_)), "{r:?}");
        assert_eq!(titles(&r), ["Fix web terminal resize"], "{r:?}");
    }

    /// The program is not part of a session's name: every session usually
    /// runs the same agent, so scoring it would make "claud" or "cld" match
    /// every session at once.
    #[test]
    fn the_program_does_not_name_a_session() {
        let sessions = [
            info_with("Alpha", "alpha", "claude", SessionId::new()),
            info_with("Beta", "beta", "claude", SessionId::new()),
        ];
        for query in ["claud", "cld"] {
            let r = resolve_session(&sessions, query);
            assert!(matches!(r, Resolution::NotFound), "{query}: {r:?}");
        }
    }

    /// A fuzzy match that scores better than every other wins outright, rather
    /// than being offered alongside weaker ones.
    #[test]
    fn a_unique_best_fuzzy_score_wins() {
        let (a, b) = ("MCP server", "Startup recovery verifier");
        let sessions = [info(a), info(b)];
        let score = |t: &str| fuzzy_score(&normalise(t), "srvr").unwrap();
        // The precondition the test rests on: both match, and not equally.
        assert_ne!(score(a), score(b));
        let best = if score(a) > score(b) { a } else { b };
        let r = resolve_session(&sessions, "srvr");
        assert!(matches!(r, Resolution::Guessed(_)), "{r:?}");
        assert_eq!(titles(&r), [best]);
    }

    /// Fuzzy matches tied with the best score are ambiguous.
    #[test]
    fn tied_fuzzy_scores_are_ambiguous() {
        let sessions = [info("alpha one"), info("alpha two"), info("Zebra")];
        let r = resolve_session(&sessions, "alpa");
        assert!(matches!(r, Resolution::Ambiguous { .. }), "{r:?}");
        let mut t = titles(&r);
        t.sort();
        assert_eq!(t, ["alpha one", "alpha two"]);
    }

    /// A query of one or two characters is a subsequence of almost anything,
    /// so the fuzzy tier does not guess from it.
    #[test]
    fn a_short_query_is_never_guessed() {
        let sessions = [info("MCP server")];
        for query in ["ms", "sv"] {
            let r = resolve_session(&sessions, query);
            assert!(matches!(r, Resolution::NotFound), "{query}: {r:?}");
        }
        // Three characters is enough.
        let r = resolve_session(&sessions, "mcs");
        assert!(matches!(r, Resolution::Guessed(_)), "{r:?}");
    }

    /// The all-words tier matches each word at the start of a word, not
    /// anywhere: "test" is not in "Contest page", but "auth" does start
    /// "authentication".
    #[test]
    fn words_match_at_word_starts() {
        let sessions = [info("Contest page"), info("Test runner")];
        let r = resolve_session(&sessions, "test");
        assert!(matches!(r, Resolution::Found(..)), "{r:?}");
        assert_eq!(titles(&r), ["Test runner"]);

        let sessions = [info("Authentication flow"), info("Unrelated")];
        let r = resolve_session(&sessions, "auth");
        assert!(matches!(r, Resolution::Found(..)), "{r:?}");
        assert_eq!(titles(&r), ["Authentication flow"]);
        let sessions = [info("Auth refactor"), info("Unrelated")];
        assert_eq!(
            titles(&resolve_session(&sessions, "auth")),
            ["Auth refactor"]
        );
    }

    #[test]
    fn nothing_matching_is_not_found() {
        let sessions = fixture();
        assert!(matches!(
            resolve_session(&sessions, "zzzz qqqq"),
            Resolution::NotFound
        ));
        assert!(matches!(
            resolve_session(&sessions, "  --  "),
            Resolution::NotFound
        ));
        assert!(matches!(
            resolve_session(&sessions, "   "),
            Resolution::NotFound
        ));
    }

    #[test]
    fn ambiguity_is_capped() {
        let many: Vec<SessionInfo> = (0..9).map(|i| info(&format!("thing {i}"))).collect();
        match resolve_session(&many, "thing") {
            Resolution::Ambiguous { candidates, total } => {
                assert_eq!(candidates.len(), MAX_CANDIDATES);
                assert_eq!(total, 9, "the count of every match survives the cap");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn only_hex_queries_look_like_ids() {
        assert!(looks_like_id("3fa9c1"));
        assert!(looks_like_id("3fa9c1d2-aaaa"));
        assert!(looks_like_id("abcdef12"));
        assert!(!looks_like_id("abc"));
        assert!(!looks_like_id("fix login"));
    }

    /// Two sessions whose ids share the queried prefix are ambiguous; the
    /// answer must not be whichever one a HashMap happened to yield first.
    #[test]
    fn a_shared_id_prefix_is_ambiguous() {
        let sessions = [
            with_id("One", "3fa91111-0000-4000-8000-000000000000"),
            with_id("Two", "3fa92222-0000-4000-8000-000000000000"),
            with_id("Three", "77770000-0000-4000-8000-000000000000"),
        ];
        let r = resolve_session(&sessions, "3fa9");
        let mut t = titles(&r);
        t.sort();
        assert_eq!(t, ["One", "Two"], "{r:?}");
        assert_eq!(titles(&resolve_session(&sessions, "3fa92")), ["Two"]);
        assert_eq!(titles(&resolve_session(&sessions, "3FA92")), ["Two"]);
    }

    /// A prefix longer than the 8-char display id still matches the full id.
    #[test]
    fn a_long_id_prefix_matches() {
        let sessions = [
            with_id("One", "3fa91111-0000-4000-8000-000000000000"),
            with_id("Two", "3fa91111-1111-4000-8000-000000000000"),
        ];
        assert_eq!(titles(&resolve_session(&sessions, "3fa91111-1")), ["Two"]);
        assert_eq!(
            titles(&resolve_session(
                &sessions,
                "3fa91111-0000-4000-8000-000000000000"
            )),
            ["One"]
        );
    }

    /// An English word made of hex letters ("cafe", "added", "decade") is a
    /// name, not an id prefix, even when some id happens to start with it.
    #[test]
    fn a_hex_word_is_a_name_not_an_id() {
        let sessions = [
            with_id("Unrelated", "cafe0000-0000-4000-8000-000000000000"),
            with_id("Cafe menu", "11110000-0000-4000-8000-000000000000"),
        ];
        assert_eq!(titles(&resolve_session(&sessions, "cafe")), ["Cafe menu"]);
        assert!(!looks_like_id("cafe"));
        assert!(!looks_like_id("decade"));
        assert!(!looks_like_id("added"));
    }

    /// Titles equal under Unicode case folding are ambiguous, as core's exact
    /// lookup says — not quietly narrowed to the ASCII-case-equal one.
    #[test]
    fn unicode_case_equal_titles_are_ambiguous() {
        let sessions = [info("Über fix"), info("über fix")];
        let r = resolve_session(&sessions, "ÜBER FIX");
        assert!(matches!(r, Resolution::Ambiguous { .. }), "{r:?}");
        assert_eq!(titles(&r).len(), 2);
    }

    #[test]
    fn an_exact_title_beats_looser_tiers() {
        let sessions = [info("Login"), info("Login page")];
        assert_eq!(titles(&resolve_session(&sessions, "login")), ["Login"]);
    }

    fn project(name: &str) -> ProjectInfo {
        serde_json::from_value(serde_json::json!({
            "id": ProjectId::new(),
            "name": name,
            "repo_path": format!("/r/{name}"),
            "main_branch": "main",
            "session_ids": [],
        }))
        .unwrap()
    }

    /// A project name runs through the same tiers as a session title: an
    /// exact name beats a looser match, a shared word is ambiguous, and a
    /// mis-spoken name is only a guess.
    #[test]
    fn projects_resolve_through_the_same_tiers() {
        let projects = [project("web"), project("webapp"), project("commander")];
        let name = |r: &Resolution<ProjectInfo>| match r {
            Resolution::Found(p, _) => format!("found {}", p.name),
            Resolution::Guessed(p) => format!("guessed {}", p.name),
            Resolution::Ambiguous { total, .. } => format!("ambiguous {total}"),
            Resolution::NotFound => "none".into(),
        };
        assert_eq!(name(&resolve_project(&projects, "WebApp")), "found webapp");
        assert_eq!(name(&resolve_project(&projects, "web")), "found web");
        assert_eq!(name(&resolve_project(&projects, "comm")), "found commander");
        assert_eq!(
            name(&resolve_project(&projects, "comandr")),
            "guessed commander"
        );
        let more = [project("web one"), project("web two")];
        assert_eq!(name(&resolve_project(&more, "web")), "ambiguous 2");
        assert_eq!(name(&resolve_project(&projects, "zzzz qqqq")), "none");
        assert_eq!(
            name(&resolve_project(
                &projects,
                &projects[2].id.as_uuid().to_string()
            )),
            "found commander",
            "a full id resolves"
        );
    }

    #[test]
    fn projects_match_by_case_insensitive_substring() {
        let projects = [project("web"), project("webapp"), project("cli")];
        assert_eq!(
            match_projects(&projects, " WEBAPP "),
            [projects[1].id],
            "only the project whose name contains the query"
        );
        assert_eq!(
            match_projects(&projects, "web"),
            [projects[0].id, projects[1].id]
        );
        assert!(match_projects(&projects, "nothing").is_empty());
        assert!(match_projects(&projects, "  ").is_empty());
    }
}

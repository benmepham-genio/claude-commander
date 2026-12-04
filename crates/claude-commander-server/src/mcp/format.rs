//! Turning service data into short, spoken-friendly text.
//!
//! The primary MCP client is a voice assistant, so every tool answers in a few
//! plain sentences: session *titles* rather than ids, counts before lists, and
//! hard caps on anything that could run long. Each function here is pure (data
//! in, text out) so the wording and the caps are unit-tested without a server.
//! The structured JSON that rides alongside carries the ids a model needs for a
//! follow-up call.

use std::collections::BTreeMap;

use claude_commander_core::git::UntrackedCoverage;
use claude_commander_protocol::api::{ProjectInfo, SessionInfo};
use claude_commander_protocol::pr::{PrState, ReviewDecision};
use claude_commander_protocol::session::{AgentState, SessionId};
use claude_commander_viewmodel::activity::Activity;
use serde_json::{Map, Value, json};

/// How many names a group in a summary lists before "and N more".
pub const MAX_NAMES: usize = 5;
/// How many sessions `list_sessions` (and projects `list_projects`) lists
/// before "and N more".
pub const MAX_LIST: usize = 50;
/// Default and maximum pane lines `read_session_output` returns.
pub const DEFAULT_OUTPUT_LINES: usize = 20;
pub const MAX_OUTPUT_LINES: usize = 200;
/// Caps on `get_session_diff(full = true)`.
pub const MAX_DIFF_LINES: usize = 400;
pub const MAX_DIFF_BYTES: usize = 40_000;

/// How an activity is spoken in a sentence ("Status: needs input").
fn label(activity: Activity) -> &'static str {
    match activity {
        Activity::NeedsInput => "needs input",
        Activity::Working => "working",
        Activity::Idle => "idle",
        Activity::Paused => "paused",
        Activity::Stopped => "stopped",
    }
}

/// How an activity's group is introduced in the overview ("Needs input: …").
fn heading(activity: Activity) -> &'static str {
    match activity {
        Activity::NeedsInput => "Needs input",
        Activity::Working => "Working",
        Activity::Idle => "Idle",
        Activity::Paused => "Paused",
        Activity::Stopped => "Stopped",
    }
}

/// The activity's key in the structured JSON.
fn key(activity: Activity) -> &'static str {
    match activity {
        Activity::NeedsInput => "needs_input",
        Activity::Working => "working",
        Activity::Idle => "idle",
        Activity::Paused => "paused",
        Activity::Stopped => "stopped",
    }
}

/// A session's activity, from its status and its entry in `states`.
fn activity_of(info: &SessionInfo, states: &BTreeMap<SessionId, AgentState>) -> Activity {
    Activity::classify(info.status, states.get(&info.session_id).copied())
}

/// Whether more than one project is represented, which is when a name needs its
/// project alongside it to be unambiguous.
fn spans_projects(sessions: &[&SessionInfo]) -> bool {
    sessions
        .windows(2)
        .any(|w| w[0].project_id != w[1].project_id)
}

pub(crate) fn display_name(info: &SessionInfo, with_project: bool) -> String {
    if with_project {
        format!("{} ({})", info.title, info.project_name)
    } else {
        info.title.clone()
    }
}

/// Join names as speech — "A", "A and B", "A, B and C" with `conj` = "and" —
/// summarising anything past `cap` as "N more".
pub fn join_words(names: &[String], conj: &str, cap: Option<usize>) -> String {
    let shown = cap.map_or(names.len(), |c| names.len().min(c));
    join_shown(&names[..shown], names.len(), conj)
}

/// [`join_words`] for a list already cut down to `shown`, out of `total`:
/// the rest is spoken as "N more".
pub fn join_shown(shown: &[String], total: usize, conj: &str) -> String {
    let mut parts: Vec<String> = shown.to_vec();
    if total > shown.len() {
        parts.push(more(total - shown.len()));
    }
    match parts.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} {conj} {last}", init.join(", ")),
    }
}

/// How every capped answer speaks what it left out: "3 more".
fn more(rest: usize) -> String {
    format!("{rest} more")
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The PR's review decision and draft flag, as words.
fn pr_extras(info: &SessionInfo) -> Vec<&'static str> {
    let mut extras = Vec::new();
    if let Some(decision) = info.review_decision {
        extras.push(review_phrase(decision));
    }
    if info.pr_draft {
        extras.push("draft");
    }
    extras
}

/// A one-phrase PR description: "PR #12 open, approved, draft".
fn pr_phrase(info: &SessionInfo) -> Option<String> {
    let number = info.pr_number?;
    let state = match info.pr_state {
        PrState::Open => "open",
        PrState::Closed => "closed",
        PrState::Merged => "merged",
    };
    let mut parts = vec![format!("PR #{number} {state}")];
    parts.extend(pr_extras(info).into_iter().map(String::from));
    Some(parts.join(", "))
}

fn review_phrase(decision: ReviewDecision) -> &'static str {
    match decision {
        ReviewDecision::Approved => "approved",
        ReviewDecision::ChangesRequested => "changes requested",
        ReviewDecision::ReviewRequired => "review required",
    }
}

fn session_json(info: &SessionInfo, activity: Activity) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("id".into(), json!(info.session_id));
    map.insert("title".into(), json!(info.title));
    map.insert("project".into(), json!(info.project_name));
    map.insert("branch".into(), json!(info.branch));
    map.insert("activity".into(), json!(key(activity)));
    map.insert("pr_number".into(), json!(info.pr_number));
    map.insert("unread".into(), json!(info.unread));
    map
}

/// Newest first: the session the operator started most recently is the one
/// they are most likely asking about.
fn newest_first(sessions: &[SessionInfo]) -> Vec<&SessionInfo> {
    let mut sorted: Vec<&SessionInfo> = sessions.iter().collect();
    sorted.sort_by_key(|s| std::cmp::Reverse(s.created_at));
    sorted
}

/// The `overview` answer: counts, then who needs the operator, then what is
/// busy, idle or paused, then open PRs. Stopped sessions are only counted.
pub fn overview(
    sessions: &[SessionInfo],
    states: &BTreeMap<SessionId, AgentState>,
) -> (String, Value) {
    if sessions.is_empty() {
        return ("There are no sessions.".to_string(), json!({ "total": 0 }));
    }
    let sorted = newest_first(sessions);
    let with_project = spans_projects(&sorted);
    // Each activity's sessions, newest first, in `Activity::ALL` order.
    let groups: Vec<(Activity, Vec<&SessionInfo>)> = Activity::ALL
        .iter()
        .map(|&activity| {
            let members = sorted
                .iter()
                .copied()
                .filter(|s| activity_of(s, states) == activity)
                .collect();
            (activity, members)
        })
        .collect();

    let count_phrase: Vec<String> = groups
        .iter()
        .filter(|(_, members)| !members.is_empty())
        .map(|(activity, members)| match (activity, members.len()) {
            (Activity::NeedsInput, 1) => "1 needs input".to_string(),
            (Activity::NeedsInput, n) => format!("{n} need input"),
            (other, n) => format!("{n} {}", label(*other)),
        })
        .collect();
    let mut lines = vec![format!(
        "{}: {}.",
        plural(sessions.len(), "session", "sessions"),
        join_words(&count_phrase, "and", None)
    )];

    let listed = || {
        groups
            .iter()
            .filter(|(activity, _)| *activity != Activity::Stopped)
    };
    for (activity, members) in listed().filter(|(_, m)| !m.is_empty()) {
        let names: Vec<String> = members
            .iter()
            .map(|s| display_name(s, with_project))
            .collect();
        lines.push(format!(
            "{}: {}.",
            heading(*activity),
            join_words(&names, "and", Some(MAX_NAMES))
        ));
    }

    let open_prs: Vec<&SessionInfo> = sorted
        .iter()
        .copied()
        .filter(|s| s.pr_number.is_some() && s.pr_state == PrState::Open)
        .collect();
    if !open_prs.is_empty() {
        let prs: Vec<String> = open_prs
            .iter()
            .map(|s| {
                let phrase = format!("#{} {}", s.pr_number.unwrap_or_default(), s.title);
                match pr_extras(s).as_slice() {
                    [] => phrase,
                    extras => format!("{phrase} ({})", extras.join(", ")),
                }
            })
            .collect();
        lines.push(format!(
            "Open PRs: {}.",
            join_words(&prs, "and", Some(MAX_NAMES))
        ));
    }

    let mut structured = Map::new();
    structured.insert("total".into(), json!(sessions.len()));
    for (activity, members) in &groups {
        structured.insert(format!("{}_count", key(*activity)), json!(members.len()));
    }
    for (activity, members) in listed() {
        let list: Vec<Value> = members
            .iter()
            .map(|s| Value::Object(session_json(s, *activity)))
            .collect();
        structured.insert(key(*activity).into(), Value::Array(list));
    }
    structured.insert(
        "open_prs".into(),
        Value::Array(
            open_prs
                .iter()
                .map(|s| json!({ "id": s.session_id, "title": s.title, "pr_number": s.pr_number }))
                .collect(),
        ),
    );
    (lines.join("\n"), Value::Object(structured))
}

/// The `list_sessions` answer: one line per session, newest first.
pub fn session_list(
    sessions: &[SessionInfo],
    states: &BTreeMap<SessionId, AgentState>,
) -> (String, Value) {
    if sessions.is_empty() {
        return (
            "No sessions.".to_string(),
            json!({ "sessions": [], "total": 0 }),
        );
    }
    let sorted = newest_first(sessions);
    let with_project = spans_projects(&sorted);
    let mut lines = vec![format!("{}:", plural(sorted.len(), "session", "sessions"))];
    let mut items = Vec::new();
    for s in sorted.iter().take(MAX_LIST) {
        let activity = activity_of(s, states);
        let mut parts = vec![display_name(s, with_project), label(activity).to_string()];
        if let Some(pr) = pr_phrase(s) {
            parts.push(pr);
        }
        if s.unread {
            parts.push("unread".to_string());
        }
        lines.push(format!("- {}", parts.join(" · ")));
        items.push(Value::Object(session_json(s, activity)));
    }
    if sorted.len() > MAX_LIST {
        lines.push(format!("…and {}.", more(sorted.len() - MAX_LIST)));
    }
    (
        lines.join("\n"),
        json!({ "sessions": items, "total": sorted.len() }),
    )
}

/// The `get_session` answer.
pub fn session_detail(
    info: &SessionInfo,
    agent: Option<AgentState>,
    diff_stat: Option<&str>,
) -> (String, Value) {
    let activity = Activity::classify(info.status, agent);
    let mut lines = vec![
        display_name(info, true),
        format!("Status: {}.", label(activity)),
        format!("Branch: {}.", info.branch),
        format!("Program: {}.", info.program),
    ];
    match pr_phrase(info) {
        Some(pr) => lines.push(format!("{pr}.")),
        None => lines.push("No PR yet.".to_string()),
    }
    match diff_stat.map(str::trim).filter(|d| !d.is_empty()) {
        Some(stat) => lines.push(format!("Changes: {stat}.")),
        None => lines.push("No changes yet.".to_string()),
    }
    if info.unread {
        lines.push("It has unread output.".to_string());
    }
    let mut map = session_json(info, activity);
    map.insert("diff_stat".into(), json!(diff_stat));
    map.insert("pr_url".into(), json!(info.pr_url));
    map.insert("program".into(), json!(info.program));
    (lines.join("\n"), Value::Object(map))
}

/// The last `lines` non-blank-trailing lines of an already ANSI-stripped pane.
///
/// Trailing blank lines are dropped first — a pane is mostly empty rows below
/// the prompt, and "the last 20 lines" should mean the last 20 that say
/// something.
pub fn pane_tail(pane: &str, lines: usize) -> String {
    let all: Vec<&str> = pane.lines().map(str::trim_end).collect();
    let end = all.iter().rposition(|l| !l.is_empty()).map_or(0, |i| i + 1);
    let start = end.saturating_sub(lines);
    all[start..end].join("\n")
}

/// Clamp a requested line count into `1..=MAX_OUTPUT_LINES`, defaulting when
/// absent.
pub fn output_lines(requested: Option<u32>) -> usize {
    requested
        .map(|n| n as usize)
        .unwrap_or(DEFAULT_OUTPUT_LINES)
        .clamp(1, MAX_OUTPUT_LINES)
}

/// The note a full diff carries when git failed on some of its untracked
/// files ([`UntrackedCoverage::Failed`]).
pub const UNTRACKED_MISSING: &str = "[some untracked files could not be shown]";

/// The note a full diff carries when composition stopped at the byte budget
/// before every untracked file was diffed ([`UntrackedCoverage::OverBudget`]).
pub const UNTRACKED_OMITTED: &str = "[untracked files omitted for length]";

/// The answer to a full-diff request: `diff` capped by [`cap_diff`], or that
/// `title` has no changes. When the untracked half of `diff` is incomplete
/// that is always said, with why — even when nothing was truncated, and
/// instead of "no changes" for an empty diff, since the summary counts an
/// untracked file the diff does not show.
pub fn full_diff(title: &str, diff: &str, untracked: UntrackedCoverage) -> String {
    let empty = diff.trim().is_empty();
    let note = match untracked {
        UntrackedCoverage::Complete if empty => return format!("{title} has no changes."),
        UntrackedCoverage::Complete => return cap_diff(diff, true),
        UntrackedCoverage::OverBudget if empty => {
            return format!(
                "No diff could be shown for {title}: its untracked files were omitted for length."
            );
        }
        UntrackedCoverage::Failed if empty => {
            return format!(
                "No diff could be shown for {title}: some of its untracked files could not be read."
            );
        }
        UntrackedCoverage::OverBudget => UNTRACKED_OMITTED,
        UntrackedCoverage::Failed => UNTRACKED_MISSING,
    };
    format!("{}{note}\n", cap_diff(diff, false))
}

/// Cap a full diff at [`MAX_DIFF_LINES`] lines / [`MAX_DIFF_BYTES`] bytes,
/// noting the truncation so the model knows the diff is partial. `whole` is
/// false when `diff` itself was composed only in part (untracked files left
/// out), so its line count is a lower bound.
pub fn cap_diff(diff: &str, whole: bool) -> String {
    let lines = diff.lines().count();
    let total = if whole {
        lines.to_string()
    } else {
        format!("at least {lines}")
    };
    let mut out = String::new();
    let mut shown = 0;
    for line in diff.lines() {
        if shown == MAX_DIFF_LINES || out.len() + line.len() + 1 > MAX_DIFF_BYTES {
            if shown == 0 {
                // The first line alone is over the cap: show what fits of it
                // rather than an answer with no diff in it at all.
                out.push_str(&line[..line.floor_char_boundary(MAX_DIFF_BYTES - 1)]);
                out.push('\n');
                out.push_str(&format!(
                    "[diff truncated: showing part of the first of {total} lines]\n"
                ));
                return out;
            }
            break;
        }
        out.push_str(line);
        out.push('\n');
        shown += 1;
    }
    if shown < lines {
        out.push_str(&format!(
            "[diff truncated: showing the first {shown} of {total} lines]\n"
        ));
    }
    out
}

/// The `list_projects` answer: at most [`MAX_LIST`] projects, then "N more".
pub fn project_list(projects: &[ProjectInfo]) -> (String, Value) {
    if projects.is_empty() {
        return (
            "There are no projects.".to_string(),
            json!({ "projects": [], "total": 0 }),
        );
    }
    let shown = &projects[..projects.len().min(MAX_LIST)];
    let names: Vec<String> = shown
        .iter()
        .map(|p| {
            let n = p.session_ids.len();
            if n == 0 {
                format!("{} (no sessions)", p.name)
            } else {
                format!("{} ({})", p.name, plural(n, "session", "sessions"))
            }
        })
        .collect();
    let text = format!(
        "{}: {}.",
        plural(projects.len(), "project", "projects"),
        join_shown(&names, projects.len(), "and")
    );
    let items: Vec<Value> = shown
        .iter()
        .map(|p| json!({ "id": p.id, "name": p.name, "sessions": p.session_ids.len() }))
        .collect();
    (text, json!({ "projects": items, "total": projects.len() }))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use chrono::{Duration, Utc};
    use claude_commander_protocol::session::{ProjectId, SessionStatus};

    /// A wire `SessionInfo` built from JSON, so the fixture tracks the shape.
    pub(crate) fn info(title: &str, project: &str, status: SessionStatus) -> SessionInfo {
        info_in(title, project, ProjectId::new(), status)
    }

    pub(crate) fn info_in(
        title: &str,
        project: &str,
        project_id: ProjectId,
        status: SessionStatus,
    ) -> SessionInfo {
        let id = SessionId::new();
        serde_json::from_value(json!({
            "id": id.to_string(),
            "session_id": id,
            "title": title,
            "branch": title.to_lowercase().replace(' ', "-"),
            "status": status,
            "program": "claude",
            "project_id": project_id,
            "project_name": project,
            "pr_number": null,
            "pr_url": null,
            "pr_state": "open",
            "pr_draft": false,
            "pr_labels": [],
            "review_decision": null,
            "pr_reviewers": [],
            "created_at": Utc::now(),
        }))
        .unwrap()
    }

    fn states(pairs: &[(&SessionInfo, AgentState)]) -> BTreeMap<SessionId, AgentState> {
        pairs.iter().map(|(s, a)| (s.session_id, *a)).collect()
    }

    #[test]
    fn join_words_reads_as_speech() {
        let names = |n: usize| (1..=n).map(|i| format!("s{i}")).collect::<Vec<_>>();
        assert_eq!(join_words(&names(0), "and", None), "");
        assert_eq!(join_words(&names(1), "and", Some(5)), "s1");
        assert_eq!(join_words(&names(2), "and", Some(5)), "s1 and s2");
        assert_eq!(join_words(&names(3), "and", Some(5)), "s1, s2 and s3");
        assert_eq!(
            join_words(&names(7), "and", Some(5)),
            "s1, s2, s3, s4, s5 and 2 more"
        );
        assert_eq!(
            join_words(&names(7), "or", None),
            "s1, s2, s3, s4, s5, s6 or s7"
        );
        // A list a caller already cut (the resolver's candidates) says the rest
        // the same way.
        assert_eq!(join_shown(&names(2), 9, "or"), "s1, s2 or 7 more");
        assert_eq!(join_shown(&names(2), 2, "or"), "s1 or s2");
    }

    #[test]
    fn overview_leads_with_counts_and_names_who_needs_input() {
        let pid = ProjectId::new();
        let waiting = info_in("Fix login", "web", pid, SessionStatus::Running);
        let busy = info_in("Add MCP", "web", pid, SessionStatus::Running);
        let idle = info_in("Docs", "web", pid, SessionStatus::Running);
        let stopped = info_in("Old thing", "web", pid, SessionStatus::Stopped);
        let st = states(&[
            (&waiting, AgentState::WaitingForInput),
            (&busy, AgentState::Working),
            (&idle, AgentState::Idle),
        ]);
        let (text, json) = overview(&[waiting, busy, idle, stopped], &st);

        assert!(
            text.starts_with("4 sessions: 1 needs input, 1 working, 1 idle and 1 stopped."),
            "{text}"
        );
        assert!(text.contains("Needs input: Fix login."), "{text}");
        assert!(text.contains("Working: Add MCP."), "{text}");
        assert!(text.contains("Idle: Docs."), "{text}");
        // Stopped sessions are counted, never listed.
        assert!(!text.contains("Old thing"), "{text}");
        // One project: names need no qualifier.
        assert!(!text.contains("(web)"), "{text}");
        // Ids are for the model, not the listener.
        assert!(!text.contains(&json["needs_input"][0]["id"].as_str().unwrap()[..8]));
        assert_eq!(json["needs_input_count"], 1);
        assert_eq!(json["stopped_count"], 1);
    }

    #[test]
    fn overview_caps_each_group_and_qualifies_names_across_projects() {
        let mut sessions: Vec<SessionInfo> = (0..8)
            .map(|i| {
                info(
                    &format!("busy {i}"),
                    &format!("proj{i}"),
                    SessionStatus::Running,
                )
            })
            .collect();
        // Distinct creation times so "newest first" is deterministic.
        for (i, s) in sessions.iter_mut().enumerate() {
            s.created_at = Utc::now() - Duration::minutes(i as i64);
        }
        let st: BTreeMap<_, _> = sessions
            .iter()
            .map(|s| (s.session_id, AgentState::Working))
            .collect();
        let (text, _) = overview(&sessions, &st);
        assert!(
            text.contains("Working: busy 0 (proj0), busy 1 (proj1), busy 2 (proj2), busy 3 (proj3), busy 4 (proj4) and 3 more."),
            "{text}"
        );
    }

    #[test]
    fn overview_lists_open_prs_with_review_state() {
        let mut pr = info("Ship it", "p", SessionStatus::Stopped);
        pr.pr_number = Some(42);
        pr.review_decision = Some(ReviewDecision::Approved);
        let mut merged = info("Done", "p", SessionStatus::Stopped);
        merged.pr_number = Some(7);
        merged.pr_state = PrState::Merged;
        let (text, json) = overview(&[pr, merged], &BTreeMap::new());
        assert!(text.contains("Open PRs: #42 Ship it (approved)."), "{text}");
        assert!(!text.contains("#7"), "{text}");
        assert_eq!(json["open_prs"][0]["pr_number"], 42);
    }

    /// A cascade merge paused on a conflict reads as "paused", the word the
    /// TUI's status column uses for it, and is listed like the other live groups.
    #[test]
    fn a_cascade_paused_session_is_paused() {
        let paused = info("Merge me", "p", SessionStatus::CascadePaused);
        let (text, json) = overview(std::slice::from_ref(&paused), &BTreeMap::new());
        assert_eq!(text, "1 session: 1 paused.\nPaused: Merge me.");
        assert_eq!(json["paused_count"], 1);
        assert_eq!(json["paused"][0]["activity"], "paused");

        let (detail, _) = session_detail(&paused, None, None);
        assert!(detail.contains("Status: paused."), "{detail}");
    }

    #[test]
    fn overview_of_nothing_says_so() {
        assert_eq!(overview(&[], &BTreeMap::new()).0, "There are no sessions.");
    }

    #[test]
    fn session_list_is_capped() {
        let sessions: Vec<SessionInfo> = (0..MAX_LIST + 3)
            .map(|i| info(&format!("s{i}"), "p", SessionStatus::Stopped))
            .collect();
        let (text, json) = session_list(&sessions, &BTreeMap::new());
        assert!(text.ends_with("…and 3 more."), "{text}");
        assert_eq!(json["sessions"].as_array().unwrap().len(), MAX_LIST);
        assert_eq!(json["total"], MAX_LIST + 3);
    }

    #[test]
    fn session_detail_mentions_branch_pr_and_changes() {
        let mut s = info("Fix login", "web", SessionStatus::Running);
        s.pr_number = Some(9);
        s.pr_draft = true;
        let (text, _) = session_detail(
            &s,
            Some(AgentState::WaitingForInput),
            Some("3 files changed, 10 insertions(+)"),
        );
        assert!(text.starts_with("Fix login (web)"), "{text}");
        assert!(text.contains("Status: needs input."), "{text}");
        assert!(text.contains("Branch: fix-login."), "{text}");
        assert!(text.contains("PR #9 open, draft."), "{text}");
        assert!(text.contains("Changes: 3 files changed"), "{text}");

        let (text, _) = session_detail(&info("x", "p", SessionStatus::Stopped), None, None);
        assert!(text.contains("No PR yet."), "{text}");
        assert!(text.contains("No changes yet."), "{text}");
    }

    #[test]
    fn pane_tail_skips_trailing_blank_rows() {
        let pane = "one\ntwo\nthree\n\n   \n\n";
        assert_eq!(pane_tail(pane, 2), "two\nthree");
        assert_eq!(pane_tail(pane, 20), "one\ntwo\nthree");
        assert_eq!(pane_tail("\n\n", 5), "");
    }

    #[test]
    fn output_lines_defaults_and_clamps() {
        assert_eq!(output_lines(None), 20);
        assert_eq!(output_lines(Some(0)), 1);
        assert_eq!(output_lines(Some(50)), 50);
        assert_eq!(output_lines(Some(10_000)), 200);
    }

    #[test]
    fn cap_diff_truncates_long_diffs_and_says_so() {
        let short = "a\nb\n";
        assert_eq!(cap_diff(short, true), short);
        let long: String = (0..1000).map(|i| format!("+line {i}\n")).collect();
        let capped = cap_diff(&long, true);
        assert_eq!(capped.lines().count(), MAX_DIFF_LINES + 1);
        assert!(
            capped.ends_with("[diff truncated: showing the first 400 of 1000 lines]\n"),
            "{}",
            capped.lines().last().unwrap()
        );
        // A composition that stopped early only knows a lower bound.
        assert!(
            cap_diff(&long, false)
                .ends_with("[diff truncated: showing the first 400 of at least 1000 lines]\n")
        );
        // The byte cap bites before the line cap on wide lines.
        let wide: String = (0..300)
            .map(|_| format!("+{}\n", "x".repeat(500)))
            .collect();
        assert!(cap_diff(&wide, true).len() <= MAX_DIFF_BYTES + 100);
    }

    /// A diff whose untracked half is incomplete must say so whether or not it
    /// was truncated, and why: left out for length, or unreadable. An empty one
    /// must not claim "no changes" while the summary counts the untracked file
    /// it does not show.
    #[test]
    fn an_incomplete_full_diff_says_so_and_why() {
        use UntrackedCoverage::{Complete, Failed, OverBudget};
        assert_eq!(full_diff("X", "", Complete), "X has no changes.");
        assert_eq!(full_diff("X", " \n", Complete), "X has no changes.");
        assert_eq!(full_diff("X", "+a\n", Complete), "+a\n");

        let empty = full_diff("X", "", Failed);
        assert!(!empty.contains("no changes"), "{empty}");
        assert!(empty.contains("could not be read"), "{empty}");
        let empty = full_diff("X", "", OverBudget);
        assert!(!empty.contains("no changes"), "{empty}");
        assert!(empty.contains("omitted for length"), "{empty}");

        let failed = full_diff("X", "+a\n", Failed);
        assert!(failed.starts_with("+a\n"), "{failed}");
        assert!(
            failed.ends_with(&format!("{UNTRACKED_MISSING}\n")),
            "{failed}"
        );

        let cut = full_diff("X", "+a\n", OverBudget);
        assert!(cut.starts_with("+a\n"), "{cut}");
        assert!(cut.ends_with(&format!("{UNTRACKED_OMITTED}\n")), "{cut}");
        assert!(!cut.contains(UNTRACKED_MISSING), "{cut}");
    }

    /// A first line wider than the whole byte cap (a minified file, a lockfile)
    /// must still show *something* of the diff, cut on a char boundary.
    #[test]
    fn cap_diff_shows_part_of_an_oversized_first_line() {
        let huge = format!("+{}\n+next\n", "é".repeat(MAX_DIFF_BYTES));
        let capped = cap_diff(&huge, true);
        let first = capped.lines().next().unwrap();
        assert!(first.starts_with("+éé"), "{first:.40}");
        assert!(capped.len() <= MAX_DIFF_BYTES + 100, "{}", capped.len());
        assert!(
            capped.ends_with("[diff truncated: showing part of the first of 2 lines]\n"),
            "{}",
            capped.lines().last().unwrap()
        );
    }

    #[test]
    fn project_list_counts_sessions() {
        let projects: Vec<ProjectInfo> = serde_json::from_value(json!([
            { "id": ProjectId::new(), "name": "web", "repo_path": "/r/web", "main_branch": "main",
              "session_ids": [SessionId::new(), SessionId::new()] },
            { "id": ProjectId::new(), "name": "cli", "repo_path": "/r/cli", "main_branch": "main",
              "session_ids": [] },
        ]))
        .unwrap();
        let (text, _) = project_list(&projects);
        assert_eq!(text, "2 projects: web (2 sessions) and cli (no sessions).");
    }

    /// Like `session_list`, a long project list is capped and says how many
    /// it left out, in both the spoken answer and the structured one.
    #[test]
    fn project_list_is_capped() {
        let projects: Vec<ProjectInfo> = (0..MAX_LIST + 3)
            .map(|i| {
                serde_json::from_value(json!({
                    "id": ProjectId::new(), "name": format!("p{i}"),
                    "repo_path": format!("/r/p{i}"), "main_branch": "main",
                    "session_ids": [],
                }))
                .unwrap()
            })
            .collect();
        let (text, json) = project_list(&projects);
        assert!(
            text.starts_with(&format!("{} projects: ", MAX_LIST + 3)),
            "{text}"
        );
        assert!(text.ends_with(" and 3 more."), "{text}");
        assert!(!text.contains(&format!("p{MAX_LIST} ")), "{text}");
        assert_eq!(json["projects"].as_array().unwrap().len(), MAX_LIST);
        assert_eq!(json["total"], MAX_LIST + 3);
    }
}

//! Listening for what happens after a review.
//!
//! Every other command does one pass and exits, so a review asked for again
//! after spar posted one waited for a person to notice and run spar again.
//! `spar listen` waits instead, and it waits for free: the only thing that
//! calls an agent is a review, a second look, a check-in, an answer, or a run
//! on an issue assigned to the viewer, and none of those starts until GitHub
//! says something happened.
//!
//! A second look is asked for, never assumed: a review requested again or a
//! mention starts one, and a push or a comment alone does not. The author may
//! still be working, and a comment may be another reviewer's review rather than
//! an answer to this one. The look that runs reads every commit and reply since
//! the review on record.
//!
//! Two sources feed it, because neither is enough alone. GitHub's notifications
//! say why a thread moved, a review request, a mention, a comment, and they are
//! polled with a conditional request that costs nothing against the rate limit
//! when nothing changed. But a push raises no notification for a reviewer, so a
//! slower sweep of the open pull requests compares each head with the commit
//! spar last read. Notifications are never raised for the viewer's own actions,
//! which is also why spar's own comments never wake it, and why the same sweep
//! reads the issues assigned to the viewer: an issue somebody assigned to
//! themselves raises nothing either.
//!
//! Events settle before anything runs: a review request followed by three
//! comments in the same minute is one second look, not four. What runs is
//! decided by a table that is a pure function of the event, a few facts about
//! the item, and the `[listen]` settings, so it can be read and tested on its
//! own.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::agent::Agent;
use crate::answer;
use crate::checkin;
use crate::clock;
use crate::config::{Config, ListenCfg, OnMention, OwnPr, ReviewOrIgnore, RunOrIgnore};
use crate::error::Result;
use crate::model::{AssignedIssue, IssueRun, ItemKind, Login, PrSweepRow, ReviewRequested, Status};
use crate::proc;
use crate::repo::{pr_home, ApiResponse, OpenPr, Repo};
use crate::review_only::{self, RecheckMode, ReviewOpts};
use crate::spend;
use crate::{bail, log, logdim, logwarn, spar_err};

/// Polling never goes below this, whatever the config says.
const FLOOR_SECS: u64 = 15;
/// A `seen` entry older than this is forgotten.
const SEEN_FOR_SECS: u64 = 7 * 86_400;
/// Most notification pages read in one poll. A poll is all or nothing, so one
/// with more than this fails, and says how to start from later.
const MAX_PAGES: usize = 50;
/// Failed dispatches of one item before it is left alone until it changes.
const MAX_FAILURES: u32 = 5;

pub const STATE_VERSION: u32 = 1;

/// How one `spar listen` was asked to run.
#[derive(Debug, Clone, Default)]
pub struct Opts {
    /// The issues and pull requests to watch. Empty means the repository.
    pub items: Vec<i64>,
    /// One poll and one sweep, act on what is due, exit.
    pub once: bool,
    /// Log every event and what it would trigger, and trigger nothing.
    pub dry_run: bool,
    /// How far back the first run looks.
    pub since: Option<Duration>,
}

// ---------------------------------------------------------------------------
// What GitHub returns
// ---------------------------------------------------------------------------

/// One notification thread, as `GET /repos/{owner}/{repo}/notifications`
/// returns it.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct Thread {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub subject: Subject,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct Subject {
    #[serde(default)]
    pub title: String,
    /// The API URL of the issue or pull request; its number is the last path
    /// segment.
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub latest_comment_url: Option<String>,
    /// `PullRequest`, `Issue`, or something spar does not watch.
    #[serde(default, rename = "type")]
    pub kind: String,
}

// ---------------------------------------------------------------------------
// Events, and what is kept between ticks
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    /// The head moved since spar last read it.
    Pushed,
    /// Somebody other than the viewer said something.
    Replied,
    Mentioned,
    ReviewRequested,
    Assigned,
    Closed,
}

impl Trigger {
    /// The trigger as a reason in a sentence.
    fn noun(self) -> &'static str {
        match self {
            Trigger::Pushed => "a push",
            Trigger::Replied => "a reply",
            Trigger::Mentioned => "a mention",
            Trigger::ReviewRequested => "a review request",
            Trigger::Assigned => "an assignment",
            Trigger::Closed => "a close",
        }
    }
}

/// One thing that happened to one item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub number: i64,
    pub kind: ItemKind,
    pub trigger: Trigger,
    /// Who did it, when GitHub said.
    pub who: Option<String>,
    /// The old and new head, for a push.
    pub head: Option<(String, String)>,
    /// New commits since the review, when cheap to know.
    pub commits: Option<u64>,
    /// Raised by a notification thread, whose reason is the one the thread
    /// began with: the trigger says how the thread started, not always what
    /// just happened on it.
    pub from_thread: bool,
}

/// What has happened to one item since spar last acted on it. Persisted, so a
/// restart in the middle of settling loses nothing: the notification is
/// already past the watermark and will not come again.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Pending {
    pub kind: ItemKind,
    pub first_seen: u64,
    pub last_seen: u64,
    pub triggers: BTreeSet<Trigger>,
    #[serde(default)]
    pub who: Vec<String>,
    #[serde(default)]
    pub head_from: Option<String>,
    #[serde(default)]
    pub head_to: Option<String>,
}

impl Pending {
    /// "a push and 2 replies", for the line that says why something ran.
    pub fn because(&self) -> String {
        let mut parts: Vec<String> = self.triggers.iter().map(|t| t.noun().to_string()).collect();
        if parts.is_empty() {
            parts.push("nothing in particular".into());
        }
        match parts.len() {
            1 => parts.remove(0),
            2 => format!("{} and {}", parts[0], parts[1]),
            _ => {
                let last = parts.pop().unwrap_or_default();
                format!("{}, and {last}", parts.join(", "))
            }
        }
    }
}

/// What the listener knows about one item it is watching.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Watched {
    pub kind: ItemKind,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub author: String,
    /// The head the listener last saw. A sweep raises Pushed only when this
    /// changes, so a commit spar itself just read is not news.
    #[serde(default)]
    pub head: Option<String>,
    #[serde(default)]
    pub requested_noticed: bool,
    #[serde(default)]
    pub assigned_noticed: bool,
    #[serde(default)]
    pub failures: u32,
    #[serde(default)]
    pub retry_after: u64,
    #[serde(default)]
    pub said_capped: bool,
    #[serde(default)]
    pub said_resume: bool,
    #[serde(default)]
    pub last_dispatched: Option<u64>,
    /// What a pending item was waiting on when the listener gave up on it.
    /// Giving up waits for the item to change, and on a pull request spar has
    /// not reviewed that change is often a push alone, which leads nowhere, so
    /// the reasons come back with it.
    #[serde(default)]
    pub held: BTreeSet<Trigger>,
    /// For an issue: the newest assignment of the viewer that spar ran on or
    /// ignored. A notification thread keeps the reason it was raised for, so
    /// an issue thread that began with an assignment says so on every later
    /// comment, and only an assignment newer than this is news.
    #[serde(default)]
    pub assignment_judged: Option<String>,
    /// For an issue: the newest assignment of the viewer the sweep already
    /// raised, so it is raised once rather than on every sweep.
    #[serde(default)]
    pub assignment_raised: Option<String>,
}

impl Watched {
    fn new(kind: ItemKind) -> Self {
        Self {
            kind,
            title: String::new(),
            author: String::new(),
            head: None,
            requested_noticed: false,
            assigned_noticed: false,
            failures: 0,
            retry_after: 0,
            said_capped: false,
            said_resume: false,
            last_dispatched: None,
            held: BTreeSet::new(),
            assignment_judged: None,
            assignment_raised: None,
        }
    }
}

/// Everything the listener keeps between ticks and between runs, in
/// `.spar/state/listen.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ListenState {
    pub version: u32,
    /// Threads updated after this are new. RFC 3339, the shape GitHub takes.
    #[serde(default)]
    pub watermark: String,
    /// Where this listener began watching, RFC 3339: the first watermark, or
    /// the one `--since` set. An assignment older than this was made before
    /// anybody was listening and is not news, however a later comment brings
    /// it up.
    #[serde(default)]
    pub origin: String,
    /// `Last-Modified` of the last poll that answered, sent back as
    /// `If-Modified-Since` so a poll that finds nothing costs nothing.
    #[serde(default)]
    pub last_modified: Option<String>,
    /// Thread id to the `updated_at` it was last seen with, so one thread
    /// returned twice is one event.
    #[serde(default)]
    pub seen: BTreeMap<String, String>,
    #[serde(default)]
    pub items: BTreeMap<i64, Watched>,
    #[serde(default)]
    pub pending: BTreeMap<i64, Pending>,
}

impl ListenState {
    fn watched(&mut self, number: i64, kind: ItemKind) -> &mut Watched {
        self.items
            .entry(number)
            .or_insert_with(|| Watched::new(kind))
    }

    /// Fold an event into what is pending for its item, with whatever the
    /// item was waiting on when the listener last gave up on it.
    fn note(&mut self, event: &Event, now: u64) {
        let held = std::mem::take(&mut self.watched(event.number, event.kind).held);
        merge(&mut self.pending, event, now);
        if let Some(p) = self.pending.get_mut(&event.number) {
            p.triggers.extend(held);
        }
    }

    /// Stop trying an item until it changes again, holding what it was
    /// waiting on. A requested first review that GitHub's lag behind a push
    /// kept stopping is still requested when that push shows.
    fn give_up(&mut self, number: i64, kind: ItemKind) {
        if let Some(p) = self.pending.remove(&number) {
            self.watched(number, kind).held.extend(p.triggers);
        }
    }
}

// ---------------------------------------------------------------------------
// Pure pieces
// ---------------------------------------------------------------------------

/// `30m`, `2h`, `1d`, `1h30m`.
pub fn parse_duration(text: &str) -> Result<Duration> {
    let bad = || {
        spar_err!(
            "`--since` takes a number and a unit, like 30m, 2h or 1d, not {:?}",
            text.trim()
        )
    };
    let mut total = 0u64;
    let mut digits = String::new();
    let mut any = false;
    for c in text.trim().chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        let n: u64 = digits.parse().map_err(|_| bad())?;
        digits.clear();
        let unit = match c {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            _ => return Err(bad()),
        };
        total = total.saturating_add(n.saturating_mul(unit));
        any = true;
    }
    if !digits.is_empty() || !any {
        return Err(bad());
    }
    Ok(Duration::from_secs(total))
}

/// How long to wait before the next poll: the config, what GitHub asked for,
/// and the floor, whichever is largest.
pub fn poll_interval(cfg: &ListenCfg, header: Option<&str>) -> u64 {
    let asked = header
        .and_then(|h| h.trim().parse::<u64>().ok())
        .unwrap_or(0);
    cfg.interval.max(asked).max(FLOOR_SECS)
}

/// How long a rate limited answer says to wait, clamped to a minute and an
/// hour, or None when the answer was not about the rate limit.
pub fn rate_limit_wait(resp: &ApiResponse, now: u64) -> Option<u64> {
    if resp.status != 403 && resp.status != 429 {
        return None;
    }
    let retry_after = resp
        .headers
        .get("retry-after")
        .and_then(|v| v.trim().parse::<u64>().ok());
    let exhausted = resp
        .headers
        .get("x-ratelimit-remaining")
        .is_some_and(|v| v.trim() == "0");
    let reset = resp
        .headers
        .get("x-ratelimit-reset")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|at| at.saturating_sub(now));
    let wait = match (retry_after, exhausted, reset) {
        (Some(secs), _, _) => secs,
        (None, true, Some(secs)) => secs,
        _ => return None,
    };
    Some(wait.clamp(60, 3600))
}

/// The body's `message`, or the status line, for a failure that is not a
/// rate limit.
fn status_message(resp: &ApiResponse) -> String {
    serde_json::from_str::<serde_json::Value>(&resp.body)
        .ok()
        .and_then(|v| {
            v.get("message")
                .and_then(|m| m.as_str())
                .map(|m| format!("HTTP {}: {m}", resp.status))
        })
        .unwrap_or_else(|| format!("HTTP {}", resp.status))
}

/// The URL of the next page, from a `Link` header.
pub fn next_link(headers: &BTreeMap<String, String>) -> Option<String> {
    let link = headers.get("link")?;
    link.split(',').find_map(|part| {
        let (url, rel) = part.split_once(';')?;
        if !rel.contains("rel=\"next\"") {
            return None;
        }
        let url = url.trim().trim_start_matches('<').trim_end_matches('>');
        (!url.is_empty()).then(|| url.to_string())
    })
}

/// The number at the end of an issue or pull request API URL.
pub fn number_from_url(url: &str) -> Option<i64> {
    url.trim_end_matches('/')
        .rsplit('/')
        .next()
        .and_then(|last| last.parse().ok())
}

/// Turn a poll's threads into events, skipping what was already seen, and
/// advance the watermark past them.
pub fn events_from_threads(threads: &[Thread], state: &mut ListenState) -> Vec<Event> {
    let mut out = Vec::new();
    for thread in threads {
        if state.seen.get(&thread.id) == Some(&thread.updated_at) {
            continue;
        }
        if !thread.updated_at.is_empty() {
            state
                .seen
                .insert(thread.id.clone(), thread.updated_at.clone());
            if thread.updated_at > state.watermark {
                state.watermark = thread.updated_at.clone();
            }
        }
        let kind = match thread.subject.kind.as_str() {
            "PullRequest" => ItemKind::Pr,
            "Issue" => ItemKind::Issue,
            _ => continue,
        };
        let Some(number) = thread.subject.url.as_deref().and_then(number_from_url) else {
            continue;
        };
        let trigger = match thread.reason.as_str() {
            "review_requested" => Trigger::ReviewRequested,
            "assign" => Trigger::Assigned,
            "mention" | "team_mention" => Trigger::Mentioned,
            // comment, author, manual, state_change: somebody did something
            // on a thread the viewer is part of. The facts call learns whether
            // it closed.
            _ => Trigger::Replied,
        };
        out.push(Event {
            number,
            kind,
            trigger,
            who: None,
            head: None,
            commits: None,
            from_thread: true,
        });
    }
    out
}

/// What a sweep of the open pull requests says happened.
///
/// `record_head` answers with the commit a posted review record holds, so a
/// pull request seen for the first time whose head already moved since its
/// review is a pending second look rather than nothing.
pub fn events_from_sweep(
    rows: &[PrSweepRow],
    viewer: &str,
    state: &mut ListenState,
    named: &BTreeSet<i64>,
    min_number: i64,
    record_head: &dyn Fn(i64) -> Option<String>,
    repo_mode: bool,
) -> Vec<Event> {
    let mut out = Vec::new();
    let mut present: BTreeSet<i64> = BTreeSet::new();
    for row in rows {
        // Present before the floor is applied: a pull request below it is
        // still open, and one a notification put on the watch is not closed
        // just because the sweep does not act on it.
        present.insert(row.number);
        if row.number < min_number && !named.contains(&row.number) {
            continue;
        }
        let watched = state.watched(row.number, ItemKind::Pr);
        if !row.title.is_empty() {
            watched.title = row.title.clone();
        }
        if let Some(author) = &row.author {
            watched.author = author.login.clone();
        }
        if !row.state.eq_ignore_ascii_case("OPEN") {
            out.push(Event {
                number: row.number,
                kind: ItemKind::Pr,
                trigger: Trigger::Closed,
                who: None,
                head: None,
                commits: None,
                from_thread: false,
            });
            continue;
        }
        let from = match &watched.head {
            Some(old) => Some(old.clone()),
            None => record_head(row.number),
        };
        if let Some(old) = from {
            if !row.head_ref_oid.is_empty() && !old.eq_ignore_ascii_case(&row.head_ref_oid) {
                out.push(Event {
                    number: row.number,
                    kind: ItemKind::Pr,
                    trigger: Trigger::Pushed,
                    who: None,
                    head: Some((old, row.head_ref_oid.clone())),
                    commits: None,
                    from_thread: false,
                });
            }
        }
        if !row.head_ref_oid.is_empty() {
            watched.head = Some(row.head_ref_oid.clone());
        }
        let asked = row
            .review_requests
            .iter()
            .any(|l| crate::comments::same_login(&l.login, viewer));
        // A formal review clears a request, so a request seen again later is
        // the author asking again and is news. A review posted as a comment
        // leaves it open, and the dispatch tells that one apart by when it was
        // made.
        if !asked {
            watched.requested_noticed = false;
        } else if !watched.requested_noticed {
            watched.requested_noticed = true;
            out.push(Event {
                number: row.number,
                kind: ItemKind::Pr,
                trigger: Trigger::ReviewRequested,
                who: None,
                head: None,
                commits: None,
                from_thread: false,
            });
        }
        let assigned = row
            .assignees
            .iter()
            .any(|l| crate::comments::same_login(&l.login, viewer));
        if assigned && !watched.assigned_noticed {
            watched.assigned_noticed = true;
            out.push(Event {
                number: row.number,
                kind: ItemKind::Pr,
                trigger: Trigger::Assigned,
                who: None,
                head: None,
                commits: None,
                from_thread: false,
            });
        }
    }
    if repo_mode {
        // A pull request that was open last time and is not in the list now
        // has closed or merged.
        let gone: Vec<i64> = state
            .items
            .iter()
            .filter(|(n, w)| w.kind == ItemKind::Pr && !present.contains(n))
            .map(|(n, _)| *n)
            .collect();
        for number in gone {
            out.push(Event {
                number,
                kind: ItemKind::Pr,
                trigger: Trigger::Closed,
                who: None,
                head: None,
                commits: None,
                from_thread: false,
            });
        }
    }
    out
}

/// What an assignment of the viewer on issue `number` has to be later than to
/// be news: where listening began, or the newest assignment spar already
/// judged there, whichever is later. Seconds, and 0 when neither reads.
pub fn assignment_after(state: &ListenState, number: i64) -> u64 {
    let judged = state
        .items
        .get(&number)
        .and_then(|w| w.assignment_judged.as_deref());
    [Some(state.origin.as_str()), judged]
        .into_iter()
        .flatten()
        .filter_map(clock::parse_rfc3339)
        .max()
        .unwrap_or(0)
}

/// What a sweep of the issues assigned to the viewer says happened.
///
/// GitHub raises no notification for the viewer's own actions, so an issue
/// somebody assigned to themselves is only seen here. An assignment is raised
/// when it is the viewer's, still standing, and newer than `assignment_after`
/// and than any this sweep raised before, so one made before anybody was
/// listening is not news and each one is raised once, rather than on every
/// sweep while it settles. In numbers mode only the named issues count, and
/// nothing is recorded about the rest, which a listener over the whole
/// repository has yet to see.
pub fn events_from_assigned(
    issues: &[AssignedIssue],
    viewer: &str,
    state: &mut ListenState,
    named: &BTreeSet<i64>,
    min_number: i64,
    repo_mode: bool,
) -> Vec<Event> {
    let mut out = Vec::new();
    for issue in issues {
        let is_named = named.contains(&issue.number);
        if (!repo_mode && !is_named) || (issue.number < min_number && !is_named) {
            continue;
        }
        let Some(at) = issue.newest_for(viewer) else {
            continue;
        };
        let Some(when) = clock::parse_rfc3339(&at) else {
            continue;
        };
        let raised = state
            .items
            .get(&issue.number)
            .and_then(|w| w.assignment_raised.as_deref())
            .and_then(clock::parse_rfc3339)
            .unwrap_or(0);
        if when <= assignment_after(state, issue.number).max(raised) {
            continue;
        }
        let watched = state.watched(issue.number, ItemKind::Issue);
        if !issue.title.is_empty() {
            watched.title = issue.title.clone();
        }
        watched.assignment_raised = Some(at);
        out.push(Event {
            number: issue.number,
            kind: ItemKind::Issue,
            trigger: Trigger::Assigned,
            who: None,
            head: None,
            commits: None,
            from_thread: false,
        });
    }
    out
}

/// Fold one event into what is pending for its item.
pub fn merge(pending: &mut BTreeMap<i64, Pending>, event: &Event, now: u64) {
    let p = pending.entry(event.number).or_insert_with(|| Pending {
        kind: event.kind,
        first_seen: now,
        last_seen: now,
        triggers: BTreeSet::new(),
        who: Vec::new(),
        head_from: None,
        head_to: None,
    });
    p.last_seen = now;
    p.triggers.insert(event.trigger);
    if let Some(who) = &event.who {
        if !p.who.contains(who) {
            p.who.push(who.clone());
        }
    }
    if let Some((from, to)) = &event.head {
        if p.head_from.is_none() {
            p.head_from = Some(from.clone());
        }
        p.head_to = Some(to.clone());
    }
}

/// Whether an item has settled: quiet for `settle` seconds, or pending for
/// `max_wait` however noisy, or `--once`.
pub fn due(p: &Pending, now: u64, cfg: &ListenCfg, once: bool) -> bool {
    once || now.saturating_sub(p.last_seen) >= cfg.settle
        || now.saturating_sub(p.first_seen) >= cfg.max_wait
}

/// When the earliest pending item this run acts on becomes due and is past
/// any wait a failure put on it. Leaving the wait out woke the loop every
/// second until it ended.
pub fn next_due(
    state: &ListenState,
    cfg: &ListenCfg,
    acts_on: &dyn Fn(i64) -> bool,
) -> Option<u64> {
    state
        .pending
        .iter()
        .filter(|(n, _)| acts_on(**n))
        .map(|(n, p)| {
            let settled = (p.last_seen + cfg.settle).min(p.first_seen + cfg.max_wait);
            state
                .items
                .get(n)
                .map_or(settled, |w| settled.max(w.retry_after))
        })
        .min()
}

/// What the dispatch table decided, before anything runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// A second look at this pull request. An issue routes to its pull request.
    Recheck(i64),
    /// A first look.
    Review,
    /// `spar checkin`, with or without the power to push.
    Checkin { reply_only: bool },
    /// `spar answer` on an issue, posting what it may, or saving it as a
    /// draft for `spar post`.
    Answer { draft: bool },
    /// This issue was answered as often as the config allows; a person runs
    /// `spar answer`.
    AnswersCapped,
    /// `spar listen` checked in on this pull request of yours as often as the
    /// config allows; a person runs `spar checkin`.
    CheckinsCapped,
    /// This pull request was rechecked as often as the config allows; a person
    /// runs `spar review`. An issue names its pull request.
    Capped(i64),
    /// `spar run` on an issue assigned to the viewer.
    Run,
    /// Custody state and no review record: `spar resume` owns it.
    BelongsToResume,
    /// Closed or merged: forget it.
    Drop,
    /// Nothing, with the reason.
    Ignore(&'static str),
}

impl Action {
    /// What the log says is about to happen to item `number`.
    pub fn phrase(&self, number: i64) -> String {
        match self {
            Action::Recheck(pr) if *pr == number => "take a second look".to_string(),
            Action::Recheck(pr) => format!("take a second look at #{pr}"),
            Action::Review => "review it".to_string(),
            Action::Checkin { reply_only: false } => "check in on it".to_string(),
            Action::Checkin { reply_only: true } => "answer the comments on it".to_string(),
            Action::Answer { draft: false } => "answer what it asks of you".to_string(),
            Action::Answer { draft: true } => "draft an answer to what it asks of you".to_string(),
            Action::Run => "work it with `spar run`".to_string(),
            Action::Capped(_)
            | Action::AnswersCapped
            | Action::CheckinsCapped
            | Action::BelongsToResume => "leave it".to_string(),
            Action::Drop => "drop it".to_string(),
            Action::Ignore(_) => "ignore it".to_string(),
        }
    }

    fn runs(&self) -> bool {
        matches!(
            self,
            Action::Recheck(_)
                | Action::Review
                | Action::Checkin { .. }
                | Action::Answer { .. }
                | Action::Run
        )
    }
}

/// What `plan` needs to know about an item beyond what is pending. Read once
/// per dispatch, never per tick.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Facts {
    pub number: i64,
    pub named: bool,
    pub open: bool,
    /// For an issue, this and `recheck_capped` are about its linked pull
    /// request, since that is what a second look on its behalf would be at.
    pub author_is_viewer: bool,
    /// A review record the author has seen.
    pub has_posted_record: bool,
    pub recheck_capped: bool,
    /// The custody loop's resume state for this pull request.
    pub has_custody_state: bool,
    pub below_floor: bool,
    /// For an issue: its open pull request, when spar reviewed that.
    pub linked_pr_with_record: Option<i64>,
    /// The pull request asks the viewer for a review right now, by name or
    /// through a team the viewer is in.
    pub review_pending: bool,
    /// That request was made before the posted review began, so the review
    /// answered it.
    pub request_answered: bool,
    /// Somebody, not a bot, @mentioned the viewer since the review on record,
    /// or for an issue since its pull request's. Read only when a mention is
    /// pending.
    pub mentioned: bool,
    /// For an issue with no reviewed pull request: a mention of the viewer on
    /// it that `spar answer` has not judged. Read only when a mention is
    /// pending.
    pub asks_open: bool,
    /// For the same issue: `spar answer` ran on it `max_answers` times
    /// without a person running it since.
    pub answers_capped: bool,
    /// For the viewer's own pull request: `spar listen` checked in on it
    /// `max_checkins` times without a person running `spar checkin` since.
    pub checkins_capped: bool,
    /// For an issue: when the viewer was last assigned to it, while the viewer
    /// still is. Read only when an assignment is pending.
    pub assigned_at: Option<String>,
    /// For the same issue: a pull request somebody other than the viewer
    /// wrote is open for it. Read only when an assignment is pending.
    pub others_pr: bool,
}

/// Whether a pull request's `reviewRequests` ask the viewer now: by name, or
/// through a team `in_team` says the viewer is in. A team nobody could check
/// counts as asking, which is how every team request used to be read.
pub fn review_pending(
    requests: &[Login],
    viewer: &str,
    in_team: &dyn Fn(&str) -> Option<bool>,
) -> bool {
    requests
        .iter()
        .any(|r| crate::comments::same_login(&r.login, viewer))
        || requests
            .iter()
            .filter(|r| r.login.is_empty())
            .any(|team| in_team(&team.slug).unwrap_or(true))
}

/// Whether the review the viewer is asked for is already on record: the newest
/// request that counts for the viewer, as `review_pending` counts one, was made
/// no later than the posted review began at `reviewed_at`.
///
/// A review posted as a comment leaves its request open, and a first sweep has
/// never seen the request before, so without this a request the review already
/// answered reads as the author asking again. False when no request counts or
/// a time cannot be read: answered takes the timeline saying so.
pub fn request_answered(
    made: &[ReviewRequested],
    viewer: &str,
    in_team: &dyn Fn(&str) -> Option<bool>,
    reviewed_at: &str,
) -> bool {
    let Some(reviewed) = clock::parse_rfc3339(reviewed_at) else {
        return false;
    };
    made.iter()
        .filter(|r| review_pending(std::slice::from_ref(&r.who), viewer, in_team))
        .filter_map(|r| clock::parse_rfc3339(&r.at))
        .max()
        .is_some_and(|newest| newest <= reviewed)
}

/// A notification's reason is the one its thread was first raised for and it
/// never changes, so a thread that began as a review request says so on every
/// later update, spar's own review among them. What the pull request says now
/// decides: when nobody is asking any more, or the request is older than the
/// review on record and so was answered by it, the update is only something
/// happening on a thread the viewer is part of. True when it was.
pub fn settle(p: &mut Pending, f: &Facts) -> bool {
    let stale = p.kind == ItemKind::Pr
        && (!f.review_pending || f.request_answered)
        && p.triggers.remove(&Trigger::ReviewRequested);
    if stale {
        p.triggers.insert(Trigger::Replied);
    }
    stale
}

/// A mention is a reason a thread keeps too, so a thread that began with one
/// says so on every later update. On a pull request spar reviewed, or an issue
/// whose pull request it reviewed, only a mention made since that review asks
/// for a second look; any other is only something happening on a thread the
/// viewer is part of. On any other issue only a mention `spar answer` has not
/// judged asks anything, which is what keeps spar's own answer, moving the
/// thread it was raised on, from asking for another. True when it was.
pub fn settle_mention(p: &mut Pending, f: &Facts) -> bool {
    let asked = match p.kind {
        ItemKind::Pr => !f.has_posted_record || f.mentioned,
        ItemKind::Issue if f.linked_pr_with_record.is_some() => f.mentioned,
        ItemKind::Issue => f.asks_open,
    };
    let stale = !asked && p.triggers.remove(&Trigger::Mentioned);
    if stale {
        p.triggers.insert(Trigger::Replied);
    }
    stale
}

/// An assignment is a reason a thread keeps too, so an issue thread that
/// began with one says so on every later comment. On an issue only an
/// assignment of the viewer made after `after`, where listening began or the
/// newest assignment spar already judged there, asks for a run, and only while
/// the viewer is still assigned; any other is only something happening on a
/// thread the viewer is part of. True when it was.
pub fn settle_assignment(p: &mut Pending, f: &Facts, after: u64) -> bool {
    if p.kind != ItemKind::Issue {
        return false;
    }
    let fresh = f
        .assigned_at
        .as_deref()
        .and_then(clock::parse_rfc3339)
        .is_some_and(|when| when > after);
    let stale = !fresh && p.triggers.remove(&Trigger::Assigned);
    if stale {
        p.triggers.insert(Trigger::Replied);
    }
    stale
}

/// The dispatch table.
pub fn plan(p: &Pending, f: &Facts, cfg: &ListenCfg) -> Action {
    use Trigger::*;
    if !f.open || p.triggers.contains(&Closed) {
        return Action::Drop;
    }
    if f.below_floor && !f.named {
        return Action::Ignore("it is below min_number and was not named");
    }
    match p.kind {
        ItemKind::Issue => {
            // An assignment settling kept is one spar has not judged, and it
            // asks for what `spar run` does.
            if p.triggers.contains(&Assigned) {
                let declined = match cfg.on_assigned_issue {
                    RunOrIgnore::Ignore => "on_assigned_issue is ignore",
                    // `spar run` continues the pull request open for an
                    // issue, and unattended that would push to somebody
                    // else's branch.
                    RunOrIgnore::Run if f.others_pr => {
                        "an issue whose open pull request somebody else wrote"
                    }
                    RunOrIgnore::Run => return Action::Run,
                };
                if !p.triggers.contains(&Mentioned) {
                    return Action::Ignore(declined);
                }
            }
            // Otherwise only a mention asks. A reply is not a request.
            if !p.triggers.contains(&Mentioned) {
                return Action::Ignore("nothing on the issue asked for spar");
            }
            // The pull request's own guards hold whichever way its second look
            // was asked for, or a mention on the issue would be a way round them.
            match f.linked_pr_with_record {
                Some(_) if f.author_is_viewer => Action::Ignore("its pull request is your own"),
                Some(pr) if f.recheck_capped => Action::Capped(pr),
                Some(pr) => Action::Recheck(pr),
                // What a mention asks on an issue is answered on the issue,
                // and only what nobody has answered: the thread moving under
                // spar's own reply is not a question.
                None => match cfg.on_mention {
                    OnMention::Ignore => Action::Ignore("on_mention is ignore"),
                    _ if !f.asks_open => Action::Ignore("a mention spar has already judged"),
                    _ if f.answers_capped => Action::AnswersCapped,
                    OnMention::Answer => Action::Answer { draft: false },
                    OnMention::Draft => Action::Answer { draft: true },
                },
            }
        }
        ItemKind::Pr => {
            // The viewer's own pull request first: it outranks a review
            // record, so a `spar review` somebody ran on their own branch does
            // not make every push a second look the same account cannot
            // approve.
            if f.author_is_viewer {
                let spoken_to = p
                    .triggers
                    .iter()
                    .any(|t| matches!(t, Replied | Mentioned | ReviewRequested));
                if !spoken_to {
                    return Action::Ignore("a push to your own pull request");
                }
                return match cfg.on_own_pr {
                    OwnPr::Ignore => Action::Ignore("on_own_pr is ignore"),
                    // Words are what another bot answers, so the cap holds
                    // for a reply as it does for a push.
                    _ if f.checkins_capped => Action::CheckinsCapped,
                    OwnPr::Checkin => Action::Checkin { reply_only: false },
                    OwnPr::Reply => Action::Checkin { reply_only: true },
                };
            }
            if f.has_posted_record {
                // A second look is asked for, never assumed. A push may be
                // work in progress, and a comment may be another reviewer's
                // review rather than an answer to this one.
                let asked =
                    p.triggers.contains(&ReviewRequested) || p.triggers.contains(&Mentioned);
                if !asked {
                    return Action::Ignore(
                        "what is neither a review request nor a mention, the only things that \
                         ask for a second look",
                    );
                }
                return if f.recheck_capped {
                    Action::Capped(f.number)
                } else {
                    Action::Recheck(f.number)
                };
            }
            if f.has_custody_state {
                return Action::BelongsToResume;
            }
            if f.named {
                return Action::Review;
            }
            if p.triggers.contains(&ReviewRequested) {
                return match cfg.on_review_requested {
                    ReviewOrIgnore::Review => Action::Review,
                    ReviewOrIgnore::Ignore => Action::Ignore("on_review_requested is ignore"),
                };
            }
            if p.triggers.contains(&Assigned) {
                return match cfg.on_assigned {
                    ReviewOrIgnore::Review => Action::Review,
                    ReviewOrIgnore::Ignore => Action::Ignore("on_assigned is ignore"),
                };
            }
            if p.triggers.contains(&Mentioned) {
                return Action::Review;
            }
            Action::Ignore("a push or a comment on a pull request spar has not reviewed")
        }
    }
}

/// Forget threads not seen for a week.
pub fn prune_seen(state: &mut ListenState, now: u64) {
    state.seen.retain(|_, at| {
        clock::parse_rfc3339(at).is_none_or(|t| now.saturating_sub(t) < SEEN_FOR_SECS)
    });
}

/// A minute, doubling, to a quarter of an hour.
pub fn backoff_secs(failures: u32) -> u64 {
    (60u64 << failures.saturating_sub(1).min(10)).min(900)
}

/// A quarter of an hour, doubling, to six hours.
pub fn dispatch_backoff_secs(failures: u32) -> u64 {
    (900u64 << failures.saturating_sub(1).min(10)).min(6 * 3600)
}

/// How long an item whose dispatch did not finish waits to run again. A head
/// that moved under it is GitHub or the author rather than a failure, so the
/// next look starts once the push settles. Anything else backs off.
pub fn retry_wait(moved: bool, failures: u32, cfg: &ListenCfg) -> u64 {
    if moved {
        cfg.settle.max(FLOOR_SECS)
    } else {
        dispatch_backoff_secs(failures)
    }
}

/// What a `gh` failure is retried after, said loudly once and quietly after.
#[derive(Debug, Default)]
struct Backoff {
    failures: u32,
    said: bool,
}

impl Backoff {
    fn failed(&mut self, what: &str, why: &str) -> u64 {
        self.failures += 1;
        let wait = backoff_secs(self.failures);
        let line = format!(
            "could not {what}: {why}. Trying again in {}.",
            spend::clock(Duration::from_secs(wait))
        );
        if self.said {
            logdim!("{line}");
        } else {
            logwarn!("{line}");
            self.said = true;
        }
        wait
    }

    fn recovered(&mut self) {
        if self.said {
            log!("gh is answering again");
        }
        *self = Self::default();
    }
}

// ---------------------------------------------------------------------------
// The lock
// ---------------------------------------------------------------------------

/// Who holds the lock, for the message a second listener prints. The lock
/// itself is not in here.
#[derive(Debug, Serialize, Deserialize)]
struct LockFile {
    pid: u32,
    started: String,
}

/// One listener per checkout. Two would read the same events, run the same
/// reviews twice, and rebuild the worktree the other's agents are reading.
///
/// On unix the lock is the operating system's, on the open file, rather than
/// the file being there. It is held exactly as long as the process lives,
/// however long one review takes, so nothing has to keep it fresh, and a
/// listener that died holds nothing, even after a reboot hands its pid to
/// something else.
#[derive(Debug)]
struct Lock {
    path: PathBuf,
    /// Open for the lock's lifetime: closing it is what releases the lock.
    _file: File,
}

impl Lock {
    fn acquire(repo: &Repo, now: u64) -> Result<Lock> {
        Lock::at(repo.listen_lock_path(), now)
    }

    fn at(path: PathBuf, now: u64) -> Result<Lock> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // A listener that exits removes the file while it still holds it, so
        // the file opened here can be one that was unlinked a moment ago.
        // Locking that would lock a file nobody else can find, hence the check
        // that the path still names the file locked, and another try if not.
        for _ in 0..3 {
            let Some(mut file) = open_locked(&path)? else {
                let pid = std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|text| serde_json::from_str::<LockFile>(&text).ok())
                    .map(|h| h.pid.to_string())
                    .unwrap_or_else(|| "unknown".into());
                bail!(
                    "another `spar listen` (pid {pid}) is already watching this checkout. \
                     Stop it first.{}",
                    if cfg!(unix) {
                        String::new()
                    } else {
                        format!(" If that process is gone, delete {}.", path.display())
                    }
                );
            };
            if !same_file(&file, &path) {
                continue;
            }
            file.set_len(0)?;
            serde_json::to_writer_pretty(
                &mut file,
                &LockFile {
                    pid: std::process::id(),
                    started: clock::rfc3339(now),
                },
            )?;
            return Ok(Lock { path, _file: file });
        }
        bail!("could not take the listen lock at {}", path.display())
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        // Removed while still held, which is what `same_file` relies on. The
        // file closes, and the lock goes with it, after this returns.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The lock file, opened and locked, or None when another process holds it.
#[cfg(unix)]
fn open_locked(path: &Path) -> Result<Option<File>> {
    use std::os::unix::io::AsRawFd;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(file));
    }
    let e = std::io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(None)
    } else {
        Err(e.into())
    }
}

/// Without an advisory lock to hand, the file being there is the lock, and one
/// left by a listener that died has to be deleted by hand.
#[cfg(not(unix))]
fn open_locked(path: &Path) -> Result<Option<File>> {
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(unix)]
fn same_file(file: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (file.metadata(), std::fs::metadata(path)) {
        (Ok(open), Ok(named)) => open.dev() == named.dev() && open.ino() == named.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_file(_file: &File, _path: &Path) -> bool {
    true
}

// ---------------------------------------------------------------------------
// The two sources
// ---------------------------------------------------------------------------

enum Polled {
    /// Nothing new, poll again after this many seconds.
    Nothing(u64),
    Threads(Vec<Thread>, u64),
    /// Rate limited, wait this long.
    RateLimited(u64),
    Failed(String),
}

fn poll(repo: &Repo, cfg: &ListenCfg, state: &mut ListenState, now: u64) -> Polled {
    let endpoint = format!(
        "repos/{{owner}}/{{repo}}/notifications?participating=true&all=true&per_page=100&since={}",
        state.watermark
    );
    let last_modified = state.last_modified.clone();
    let headers: Vec<(&str, &str)> = last_modified
        .as_deref()
        .map(|lm| vec![("If-Modified-Since", lm)])
        .unwrap_or_default();
    let resp = match repo.gh_api_raw(&endpoint, &headers) {
        Ok(resp) => resp,
        Err(e) => return Polled::Failed(e.last_line().to_string()),
    };
    let interval = poll_interval(cfg, resp.headers.get("x-poll-interval").map(String::as_str));
    match resp.status {
        304 => Polled::Nothing(interval),
        200 => match every_page(repo, &resp, &state.watermark, now) {
            Ok(threads) => {
                // Only once every page is in, or the next poll's 304 would
                // answer for pages this one never read.
                state.last_modified = resp
                    .headers
                    .get("last-modified")
                    .or_else(|| resp.headers.get("date"))
                    .cloned();
                Polled::Threads(threads, interval)
            }
            Err(failed) => failed,
        },
        401 => Polled::Failed("gh is not authenticated; run `gh auth status`".into()),
        _ => refused(&resp, now),
    }
}

/// What a failed answer means: a wait for a rate limit, a failure otherwise.
fn refused(resp: &ApiResponse, now: u64) -> Polled {
    match rate_limit_wait(resp, now) {
        Some(wait) => Polled::RateLimited(wait),
        None => Polled::Failed(status_message(resp)),
    }
}

/// Every page of one poll, or what stopped it.
///
/// All or nothing. Notifications come newest first, so a page that was not
/// read holds threads older than every one that was, and moving the watermark
/// past the ones read would lose the rest for good. A poll that cannot read
/// them all changes nothing and is tried again.
fn every_page(
    repo: &Repo,
    first: &ApiResponse,
    watermark: &str,
    now: u64,
) -> std::result::Result<Vec<Thread>, Polled> {
    let unexpected =
        |e: serde_json::Error| Polled::Failed(format!("unexpected notification data: {e}"));
    let mut threads: Vec<Thread> = serde_json::from_str(&first.body).map_err(unexpected)?;
    let mut next = next_link(&first.headers);
    let mut pages = 1;
    while let Some(url) = next.take() {
        if pages >= MAX_PAGES {
            return Err(Polled::Failed(format!(
                "more than {MAX_PAGES} pages of notifications since {watermark}. Run once with \
                 --since, like --since 1d, to start from later and skip the rest"
            )));
        }
        let more = repo
            .gh_api_raw(&url, &[])
            .map_err(|e| Polled::Failed(e.last_line().to_string()))?;
        if more.status != 200 {
            return Err(refused(&more, now));
        }
        threads.extend(serde_json::from_str::<Vec<Thread>>(&more.body).map_err(unexpected)?);
        next = next_link(&more.headers);
        pages += 1;
    }
    Ok(threads)
}

/// What one sweep read.
#[derive(Default)]
struct Swept {
    rows: Vec<PrSweepRow>,
    /// Named issues that are no longer open.
    closed_issues: Vec<i64>,
    /// The open issues assigned to the viewer, with when each was assigned.
    assigned: Vec<AssignedIssue>,
}

/// The rows a sweep looks at: every open pull request, or the named ones
/// still watched, and the issues assigned to the viewer when an assignment
/// can lead anywhere.
fn sweep_rows(
    repo: &Repo,
    cfg: &Config,
    viewer: &str,
    repo_mode: bool,
    named_prs: &[i64],
    named_issues: &[i64],
    state: &ListenState,
) -> Result<Swept> {
    let watched = |n: &&i64| state.items.contains_key(*n);
    let wants_assigned = cfg.listen.on_assigned_issue == RunOrIgnore::Run
        && (repo_mode || named_issues.iter().any(|n| watched(&n)));
    let assigned = if wants_assigned {
        repo.sweep_assigned_issues(viewer)?
    } else {
        Vec::new()
    };
    if repo_mode {
        return Ok(Swept {
            rows: repo.sweep_open_prs()?,
            closed_issues: Vec::new(),
            assigned,
        });
    }
    let mut swept = Swept {
        assigned,
        ..Swept::default()
    };
    for number in named_prs.iter().filter(watched) {
        swept.rows.push(repo.sweep_pr(*number)?);
    }
    for issue in named_issues.iter().filter(watched) {
        // Read here, because a notification is not a promise: an issue the
        // viewer never took part in can close without one, and the listener
        // would wait for it forever.
        if !repo.read_issue(*issue)?.state.eq_ignore_ascii_case("OPEN") {
            swept.closed_issues.push(*issue);
            continue;
        }
        // A named issue's open pull request joins the watch once spar has
        // reviewed it, so a review requested again there is a second look.
        if let Ok(OpenPr::Found(pr)) = repo.try_open_pr_for_issue(*issue, cfg.base_branch()) {
            if repo
                .read_review_record(pr.number, &pr.url)
                .is_some_and(|r| r.posted)
            {
                swept.rows.push(repo.sweep_pr(pr.number)?);
            }
        }
    }
    Ok(swept)
}

/// `mention` says a mention is pending, which is the only time the comments are
/// read for one, and `assigned` the same for an assignment on an issue.
#[allow(clippy::too_many_arguments)]
fn facts(
    repo: &Repo,
    cfg: &Config,
    viewer: &str,
    number: i64,
    kind: ItemKind,
    named: bool,
    mention: bool,
    assigned: bool,
) -> Result<Facts> {
    let below_floor = number < cfg.loop_cfg.min_number;
    let in_team = |team: &str| repo.team_has_member(team, viewer);
    match kind {
        ItemKind::Pr => {
            let row = repo.sweep_pr(number)?;
            let record = repo.read_review_record(number, &row.url);
            let posted = record.as_ref().is_some_and(|r| r.posted);
            let pending = review_pending(&row.review_requests, viewer, &in_team);
            // Everything below is read from the pull request's own address, as
            // the second look reads it. gh's default host can lack the
            // repository, or hold another pull request with the same number.
            let home = || {
                pr_home(&row.url, number).ok_or_else(|| {
                    spar_err!(
                        "could not tell which repository holds PR #{number} from its address {:?}",
                        row.url
                    )
                })
            };
            // Only an open request can have been answered, and only by a
            // review somebody saw, so the timeline is read for nothing else.
            let answered = match record.as_ref().filter(|r| r.posted) {
                Some(r) if pending => repo
                    .review_requests_made(number, &home()?)
                    .is_some_and(|made| request_answered(&made, viewer, &in_team, &r.reviewed_at)),
                _ => false,
            };
            // Read, not believed: the thread may have begun with a mention
            // long before the review on record.
            let mentioned = match record.as_ref().filter(|r| r.posted) {
                Some(r) if mention => {
                    let home = home()?;
                    let mut rows = repo.review_comments_at(number, &home)?;
                    rows.extend(repo.reviews_at(number, &home)?);
                    rows.extend(repo.issue_comments_at(number, &home)?);
                    crate::comments::mentioned_in(&rows, viewer, &r.reviewed_at, &in_team)
                }
                _ => false,
            };
            Ok(Facts {
                number,
                named,
                open: row.state.eq_ignore_ascii_case("OPEN"),
                author_is_viewer: row
                    .author
                    .as_ref()
                    .is_some_and(|a| crate::comments::same_login(&a.login, viewer)),
                has_posted_record: posted,
                recheck_capped: posted
                    && record
                        .as_ref()
                        .is_some_and(|r| r.rechecks >= cfg.listen.max_rechecks),
                has_custody_state: repo
                    .state_path(number, &row.url)
                    .is_ok_and(|path| path.exists()),
                below_floor,
                linked_pr_with_record: None,
                review_pending: pending,
                request_answered: answered,
                mentioned,
                asks_open: false,
                answers_capped: false,
                checkins_capped: checkin::automatic_runs(repo, number) >= cfg.listen.max_checkins,
                assigned_at: None,
                others_pr: false,
            })
        }
        ItemKind::Issue => {
            let issue = repo.read_issue(number)?;
            let open_pr = repo
                .try_open_pr_for_issue(number, cfg.base_branch())?
                .into_pr();
            let linked = open_pr.as_ref().and_then(|pr| {
                repo.read_review_record(pr.number, &pr.url)
                    .filter(|r| r.posted)
                    .map(|r| (pr.number, r))
            });
            // Who wrote the open pull request, read only when the table asks:
            // for the pull request's own row, or for an assignment, which
            // leaves somebody else's alone.
            let pr_by_viewer = match &open_pr {
                Some(pr) if assigned || linked.is_some() => Some(
                    repo.sweep_pr(pr.number)?
                        .author
                        .as_ref()
                        .is_some_and(|a| crate::comments::same_login(&a.login, viewer)),
                ),
                _ => None,
            };
            // What the pull request's own row of the table would check.
            let (author_is_viewer, recheck_capped) = match &linked {
                Some((_, record)) => (
                    pr_by_viewer.unwrap_or(false),
                    record.rechecks >= cfg.listen.max_rechecks,
                ),
                None => (false, false),
            };
            let assigned_at = if assigned {
                repo.issue_assignments(number)?.newest_for(viewer)
            } else {
                None
            };
            let mentioned = match &linked {
                Some((_, record)) if mention => crate::comments::mentioned_in(
                    &repo.issue_comments(number, repo.github_host()?)?,
                    viewer,
                    &record.reviewed_at,
                    &in_team,
                ),
                _ => false,
            };
            let (asks_open, answers_capped) = match &linked {
                None if mention => {
                    let (open, automatic) = answer::outstanding(repo, number, viewer, &in_team)?;
                    (open > 0, automatic >= cfg.listen.max_answers)
                }
                _ => (false, false),
            };
            Ok(Facts {
                number,
                named,
                open: issue.state.eq_ignore_ascii_case("OPEN"),
                author_is_viewer,
                has_posted_record: false,
                recheck_capped,
                has_custody_state: false,
                below_floor,
                linked_pr_with_record: linked.map(|(pr, _)| pr),
                review_pending: false,
                request_answered: false,
                mentioned,
                asks_open,
                answers_capped,
                checkins_capped: false,
                assigned_at,
                others_pr: assigned && pr_by_viewer == Some(false),
            })
        }
    }
}

fn dispatch(
    agents: &[Agent],
    cfg: &Config,
    repo: &Repo,
    action: &Action,
    number: i64,
    p: &Pending,
) -> IssueRun {
    match action {
        Action::Recheck(pr) => review_only::recheck_pr(
            agents,
            cfg,
            repo,
            *pr,
            RecheckMode {
                dry_run: false,
                requested: p.triggers.contains(&Trigger::ReviewRequested),
                verdict_on_fallback: cfg.listen.verdicts,
            },
        ),
        Action::Review => review_only::review_pr(
            agents,
            cfg,
            repo,
            number,
            ReviewOpts {
                dry_run: false,
                verdict: cfg.listen.verdicts,
            },
            None,
        ),
        Action::Checkin { reply_only } => checkin::checkin_pr(
            agents,
            cfg,
            repo,
            number,
            &checkin::Mode {
                dry_run: false,
                reply_only: *reply_only,
                trust: cfg.loop_cfg.checkin_trust,
                again: false,
                resolve: cfg.loop_cfg.checkin_resolve,
                posts: checkin::posts(cfg),
                auto: true,
            },
        ),
        Action::Answer { draft } => answer::answer_issue(
            agents,
            cfg,
            repo,
            number,
            &answer::Mode {
                dry_run: false,
                draft: *draft,
                again: false,
                auto: true,
                posts: checkin::posts(cfg),
            },
        ),
        Action::Run => crate::cli::run_issue(agents, cfg, repo, number),
        other => {
            let mut run = IssueRun::new(number, format!("#{number}"));
            run.status = Status::Error;
            run.notes
                .push(format!("nothing to run: {}", other.phrase(number)));
            run
        }
    }
}

/// One event, as the log says it.
fn describe(repo: &Repo, event: &Event) -> String {
    let n = event.number;
    match event.trigger {
        Trigger::Pushed => {
            let (from, to) = event.head.clone().unwrap_or_default();
            let short = |s: &str| s.chars().take(7).collect::<String>();
            let commits = repo
                .commits_between(&from, &to)
                .map(|c| format!(", {c} new commit{} since the review", plural(c as usize)))
                .unwrap_or_default();
            format!(
                "#{n}: head moved {} to {}{commits}",
                short(&from),
                short(&to)
            )
        }
        Trigger::Replied => match &event.who {
            Some(who) => format!("#{n}: {who} commented"),
            None => format!("#{n}: somebody commented"),
        },
        Trigger::Mentioned => match &event.who {
            Some(who) => format!("#{n}: mentioned by {who}"),
            None => format!("#{n}: mentioned"),
        },
        // The sweep read the request off the pull request. A thread says only
        // that it began as one, which a later update on it says too.
        Trigger::ReviewRequested if event.from_thread => {
            format!("#{n}: news on a thread that asked for your review")
        }
        Trigger::ReviewRequested => format!("#{n}: your review was requested"),
        // A thread says only that it began as one, which a later comment on
        // it says too. The sweep read an assignment it had not raised before.
        Trigger::Assigned if event.kind == ItemKind::Issue && event.from_thread => {
            format!("#{n}: news on an issue assigned to you")
        }
        Trigger::Assigned => format!("#{n}: assigned to you"),
        Trigger::Closed => format!("#{n}: closed, no longer watched"),
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

// ---------------------------------------------------------------------------
// The loop
// ---------------------------------------------------------------------------

enum Ending {
    Interrupted,
    Once { failed: bool },
    Done,
}

/// Listen until stopped, or once.
pub fn run(agents: &[Agent], cfg: &Config, repo: &Repo, opts: Opts) -> Result<i32> {
    proc::stop_on_signal()?;
    if !cfg!(unix) {
        logdim!(
            "Ctrl-C ends spar at once on this platform; an agent call in flight is not stopped"
        );
    }
    let now = clock::now_secs();
    let lock = Lock::acquire(repo, now)?;
    // On the watched repository's host, which need not be gh's default.
    let viewer = repo.viewer_login_here()?;
    let name = repo
        .repo_name()
        .unwrap_or_else(|| repo.root().display().to_string());

    // Named items, sorted into kinds. An unknown number is a hard error, as
    // it is everywhere else: naming something that does not exist is a typo.
    let named: BTreeSet<i64> = opts.items.iter().copied().collect();
    let mut named_prs = Vec::new();
    let mut named_issues = Vec::new();
    for number in &named {
        match repo.item_kind(*number)? {
            ItemKind::Pr => named_prs.push(*number),
            ItemKind::Issue => named_issues.push(*number),
        }
    }
    let repo_mode = named.is_empty();
    // What this run may act on, in numbers mode: what was named, and the pull
    // requests of named issues as the sweep finds them. Anything else in
    // listen.json, pending work included, is left for a run over the
    // repository.
    let mut watching: BTreeSet<i64> = named.clone();
    // A dry run changes nothing, listen.json included, so what it previewed is
    // still there for the real run after it.
    let save = |state: &ListenState| {
        if !opts.dry_run {
            write_state(repo, state);
        }
    };

    let mut state = read_state(repo);
    if start_watching(&mut state, now, opts.since) {
        log!("watching from {}", state.watermark);
    }
    for number in &named_prs {
        state.watched(*number, ItemKind::Pr);
    }
    for number in &named_issues {
        state.watched(*number, ItemKind::Issue);
    }
    log!(
        "listening to {name}{}: polling every {}s, sweeping {} every {}s. Ctrl-C to stop.",
        if repo_mode {
            String::new()
        } else {
            format!(
                " for {}",
                named
                    .iter()
                    .map(|n| format!("#{n}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        },
        cfg.listen.interval.max(FLOOR_SECS),
        if repo_mode {
            "open pull requests"
        } else {
            "the named items"
        },
        cfg.listen.sweep
    );

    let started = now;
    let mut next_poll = now;
    let mut next_sweep = now;
    let mut backoff = Backoff::default();
    let mut events_seen = 0usize;
    let mut dispatches = 0usize;
    let mut tick_failed = false;
    let mut last_prune = now;

    let ending = loop {
        if proc::interrupted() {
            break Ending::Interrupted;
        }
        let now = clock::now_secs();
        let mut events: Vec<Event> = Vec::new();

        if now >= next_poll {
            match poll(repo, &cfg.listen, &mut state, now) {
                Polled::Nothing(interval) => {
                    backoff.recovered();
                    next_poll = now + interval;
                }
                Polled::Threads(threads, interval) => {
                    backoff.recovered();
                    events.extend(events_from_threads(&threads, &mut state));
                    next_poll = now + interval;
                }
                Polled::RateLimited(wait) => {
                    logwarn!(
                        "rate limited by GitHub, waiting {} until it resets",
                        spend::clock(Duration::from_secs(wait))
                    );
                    next_poll = now + wait;
                    tick_failed = true;
                }
                Polled::Failed(why) => {
                    next_poll = now + backoff.failed("read notifications", &why);
                    tick_failed = true;
                }
            }
        }

        if now >= next_sweep {
            match sweep_rows(
                repo,
                cfg,
                &viewer,
                repo_mode,
                &named_prs,
                &named_issues,
                &state,
            ) {
                Ok(Swept {
                    rows,
                    closed_issues,
                    assigned,
                }) => {
                    backoff.recovered();
                    if !repo_mode {
                        watching.extend(rows.iter().map(|r| r.number));
                    }
                    events.extend(closed_issues.into_iter().map(|number| Event {
                        number,
                        kind: ItemKind::Issue,
                        trigger: Trigger::Closed,
                        who: None,
                        head: None,
                        commits: None,
                        from_thread: false,
                    }));
                    let record_head = |n: i64| {
                        let row = rows.iter().find(|row| row.number == n)?;
                        repo.read_review_record(n, &row.url)
                            .filter(|r| r.posted)
                            .map(|r| r.head)
                    };
                    let swept = events_from_sweep(
                        &rows,
                        &viewer,
                        &mut state,
                        &named,
                        cfg.loop_cfg.min_number,
                        &record_head,
                        repo_mode,
                    );
                    events.extend(swept);
                    events.extend(events_from_assigned(
                        &assigned,
                        &viewer,
                        &mut state,
                        &named,
                        cfg.loop_cfg.min_number,
                        repo_mode,
                    ));
                    next_sweep = now + cfg.listen.sweep;
                }
                Err(e) => {
                    next_sweep = now
                        + backoff.failed("sweep the pull requests and assigned issues", e.reason());
                    tick_failed = true;
                }
            }
        }

        // In numbers mode an event about anything not watched is dropped here,
        // after the watermark has moved past it, so a thread about something
        // else is read once and never again.
        for event in &events {
            if !repo_mode && !watching.contains(&event.number) {
                continue;
            }
            if event.trigger != Trigger::Closed && event.who.is_none() {
                // Nothing to look up cheaply here; the actor comes with the
                // thread only through its latest comment, which the sweep
                // does not carry.
            }
            events_seen += 1;
            log!("{}", describe(repo, event));
            if event.trigger == Trigger::Closed {
                state.items.remove(&event.number);
                state.pending.remove(&event.number);
                continue;
            }
            state.note(event, now);
        }
        save(&state);

        let due_now: Vec<i64> = state
            .pending
            .iter()
            .filter(|(n, p)| {
                (repo_mode || watching.contains(n))
                    && due(p, now, &cfg.listen, opts.once)
                    && state.items.get(n).is_none_or(|w| w.retry_after <= now)
            })
            .map(|(n, _)| *n)
            .collect();
        for number in due_now {
            let Some(mut p) = state.pending.get(&number).cloned() else {
                continue;
            };
            let named_item = named.contains(&number);
            let mention = p.triggers.contains(&Trigger::Mentioned);
            let assigned = p.kind == ItemKind::Issue && p.triggers.contains(&Trigger::Assigned);
            let f = match facts(
                repo, cfg, &viewer, number, p.kind, named_item, mention, assigned,
            ) {
                Ok(f) => f,
                Err(e) => {
                    let w = state.watched(number, p.kind);
                    w.failures += 1;
                    w.retry_after = now + dispatch_backoff_secs(w.failures);
                    logwarn!("#{number}: could not read it: {}", e.reason());
                    tick_failed = true;
                    save(&state);
                    continue;
                }
            };
            if settle(&mut p, &f) {
                if f.request_answered {
                    log!(
                        "#{number}: the review asked of you is the one on record, so that was \
                         only an update"
                    );
                } else {
                    log!("#{number}: no review is asked of you now, so that was only an update");
                }
            }
            if settle_mention(&mut p, &f) {
                if p.kind == ItemKind::Issue && f.linked_pr_with_record.is_none() {
                    log!(
                        "#{number}: nothing on it asks you anything spar has not judged, so that \
                         was only an update"
                    );
                } else {
                    log!(
                        "#{number}: nobody mentioned you since the review on record, so that was \
                         only an update"
                    );
                }
            }
            if settle_assignment(&mut p, &f, assignment_after(&state, number)) {
                if f.assigned_at.is_none() {
                    log!("#{number}: it is not assigned to you now, so that was only an update");
                } else {
                    log!(
                        "#{number}: its assignment to you is one spar already judged, or was made \
                         before spar was listening, so that was only an update"
                    );
                }
            }
            // The assignment this pass judges, if one is still pending. It is
            // judged once the item is done with, run or not, and not when the
            // run fails, so a retry still finds it new.
            let judged = f
                .assigned_at
                .clone()
                .filter(|_| p.triggers.contains(&Trigger::Assigned));
            if p.triggers.contains(&Trigger::ReviewRequested) || f.request_answered {
                // Answered now, or by the review on record, whichever way it
                // arrived. A standing note or a review posted as a comment
                // leaves the request open, so the next sweep would otherwise
                // take it for the author asking again.
                state.watched(number, p.kind).requested_noticed = true;
            }
            let action = plan(&p, &f, &cfg.listen);
            if !action.runs() || opts.dry_run {
                judge_assignment(&mut state, number, judged.as_deref());
            }
            match &action {
                Action::Ignore(why) => {
                    logdim!("#{number}: ignoring {why}");
                    state.pending.remove(&number);
                }
                Action::Drop => {
                    log!("#{number}: closed, no longer watched");
                    state.items.remove(&number);
                    state.pending.remove(&number);
                }
                Action::Capped(pr) => {
                    let w = state.watched(number, p.kind);
                    if !w.said_capped {
                        let what = if *pr == number {
                            "rechecked".to_string()
                        } else {
                            format!("its pull request #{pr} was rechecked")
                        };
                        log!(
                            "#{number}: {what} {} time{} already; run `spar review {pr}` to look \
                             again",
                            cfg.listen.max_rechecks,
                            plural(cfg.listen.max_rechecks as usize)
                        );
                        w.said_capped = true;
                    }
                    state.pending.remove(&number);
                }
                Action::AnswersCapped => {
                    let w = state.watched(number, p.kind);
                    if !w.said_capped {
                        if cfg.listen.max_answers == 0 {
                            log!(
                                "#{number}: max_answers is 0, so spar listen answers nothing; run \
                                 `spar answer {number}` to answer it"
                            );
                        } else {
                            log!(
                                "#{number}: answered {} time{} already; run `spar answer {number}` \
                                 to answer again",
                                cfg.listen.max_answers,
                                plural(cfg.listen.max_answers as usize)
                            );
                        }
                        w.said_capped = true;
                    }
                    state.pending.remove(&number);
                }
                Action::CheckinsCapped => {
                    let w = state.watched(number, p.kind);
                    if !w.said_capped {
                        if cfg.listen.max_checkins == 0 {
                            log!(
                                "#{number}: max_checkins is 0, so spar listen answers nothing on \
                                 your own pull requests; run `spar checkin {number}` to answer it"
                            );
                        } else {
                            log!(
                                "#{number}: checked in on {} time{} already; run `spar checkin \
                                 {number}` to answer what is on it now",
                                cfg.listen.max_checkins,
                                plural(cfg.listen.max_checkins as usize)
                            );
                        }
                        w.said_capped = true;
                    }
                    state.pending.remove(&number);
                }
                Action::BelongsToResume => {
                    let w = state.watched(number, p.kind);
                    if !w.said_resume {
                        log!("#{number}: in custody, `spar resume {number}` continues it");
                        w.said_resume = true;
                    }
                    state.pending.remove(&number);
                }
                action if action.runs() => {
                    if opts.dry_run {
                        log!(
                            "#{number}: would {} after {}, dry run so nothing runs",
                            action.phrase(number),
                            p.because()
                        );
                        state.pending.remove(&number);
                    } else {
                        log!(
                            "#{number}: about to {} after {}",
                            action.phrase(number),
                            p.because()
                        );
                        let acted_on = match action {
                            Action::Recheck(pr) => *pr,
                            _ => number,
                        };
                        // The checkout's repository, where the dispatch reads
                        // the pull request and so writes its record.
                        let record_of = |n: i64| {
                            repo.github_url()
                                .ok()
                                .and_then(|home| repo.read_review_record(n, home))
                        };
                        let record_before = record_of(acted_on);
                        let failed_before = repo.write_summary().failed;
                        let run = dispatch(agents, cfg, repo, action, number, &p);
                        dispatches += 1;
                        let spent = spend::drain();
                        if let Err(e) = repo.record_spend(&spent) {
                            logdim!("could not record what this run spent: {e}");
                        }
                        crate::cli::print_outcome(&run, &spent);
                        if proc::interrupted() {
                            log!("interrupted while working on #{number}; its worktree was kept");
                            save(&state);
                            break;
                        }
                        // The commit spar just read is not news to the next
                        // sweep. Only a record this dispatch wrote says which
                        // that was: one it left alone holds an older commit,
                        // and taking that for the head would raise the same
                        // push again on every sweep.
                        let record_after = record_of(acted_on);
                        if record_after != record_before {
                            if let Some(record) = record_after {
                                state.watched(acted_on, ItemKind::Pr).head = Some(record.head);
                            }
                        }
                        // A review GitHub never received has not happened,
                        // whatever its findings say, and clearing its trigger
                        // would lose it for good.
                        let unposted = repo.write_summary().failed > failed_before;
                        let w = state.watched(number, p.kind);
                        // Nothing posted because the head moved under it: the
                        // pending item stays, and the next look reads the new
                        // head.
                        let moved = run.status == Status::Moved && !unposted;
                        if run.status == Status::Error || moved || unposted {
                            w.failures += 1;
                            let wait = retry_wait(moved, w.failures, &cfg.listen);
                            // From now rather than the start of the tick, which
                            // a long review leaves far behind.
                            w.retry_after = clock::now_secs() + wait;
                            let gave_up = w.failures >= MAX_FAILURES;
                            if gave_up {
                                logwarn!("#{number}: giving up on it until it changes again");
                                state.give_up(number, p.kind);
                            } else {
                                if moved {
                                    log!(
                                        "#{number}: its head moved while spar read it, so it runs \
                                         again on the new head in {}",
                                        spend::clock(Duration::from_secs(wait))
                                    );
                                } else if unposted {
                                    logwarn!(
                                        "#{number}: not everything it wrote reached GitHub, so it \
                                         runs again in {}",
                                        spend::clock(Duration::from_secs(wait))
                                    );
                                }
                                if let Some(p) = state.pending.get_mut(&number) {
                                    p.first_seen = now;
                                }
                            }
                            // A moved head failed nothing: it is still pending,
                            // and the next `--once` reads the new head.
                            if !moved || gave_up {
                                tick_failed = true;
                            }
                        } else {
                            w.failures = 0;
                            w.retry_after = 0;
                            w.last_dispatched = Some(now);
                            state.pending.remove(&number);
                            judge_assignment(&mut state, number, judged.as_deref());
                        }
                    }
                }
                _ => {}
            }
            save(&state);
        }
        if proc::interrupted() {
            break Ending::Interrupted;
        }

        if opts.once {
            break Ending::Once {
                failed: tick_failed,
            };
        }
        if !repo_mode && named.iter().all(|n| !state.items.contains_key(n)) {
            log!("every named item is closed, nothing left to watch");
            break Ending::Done;
        }
        if now.saturating_sub(last_prune) >= 3600 {
            prune_seen(&mut state, now);
            last_prune = now;
            save(&state);
        }

        let acts_on = |n: i64| repo_mode || watching.contains(&n);
        let next = [next_poll, next_sweep]
            .into_iter()
            .chain(next_due(&state, &cfg.listen, &acts_on))
            .min()
            .unwrap_or(now + FLOOR_SECS);
        let wait = next.saturating_sub(clock::now_secs()).clamp(1, 3600);
        if proc::sleep_unless_interrupted(Duration::from_secs(wait)) {
            break Ending::Interrupted;
        }
    };

    save(&state);
    drop(lock);
    log!(
        "listened for {}: {events_seen} event{}, {dispatches} dispatch{}",
        spend::clock(Duration::from_secs(
            clock::now_secs().saturating_sub(started)
        )),
        plural(events_seen),
        if dispatches == 1 { "" } else { "es" }
    );
    let writes = crate::cli::report_writes(repo);
    Ok(match ending {
        Ending::Interrupted => 130.max(writes),
        Ending::Once { failed: true } => 1.max(writes),
        Ending::Once { failed: false } | Ending::Done => writes,
    })
}

/// Where a run starts watching from: on the first run, or with `--since`, now
/// or that far back, which is also where an assignment starts being news.
/// True when the watermark was set here.
pub fn start_watching(state: &mut ListenState, now: u64, since: Option<Duration>) -> bool {
    let reset = state.watermark.is_empty() || since.is_some();
    if reset {
        let back = since.map(|d| d.as_secs()).unwrap_or(0);
        state.watermark = clock::rfc3339(now.saturating_sub(back));
        state.origin = state.watermark.clone();
        state.last_modified = None;
    }
    if state.origin.is_empty() {
        // Kept before there was an origin. Listening reached its watermark,
        // and an assignment older than that is one nobody was listening for.
        state.origin = state.watermark.clone();
    }
    reset
}

/// Record that the assignment made at `at` on issue `number` was judged.
fn judge_assignment(state: &mut ListenState, number: i64, at: Option<&str>) {
    if let Some(at) = at {
        state.watched(number, ItemKind::Issue).assignment_judged = Some(at.to_string());
    }
}

fn read_state(repo: &Repo) -> ListenState {
    let path = repo.listen_state_path();
    match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<ListenState>(&text) {
            Ok(state) => state,
            Err(e) => {
                logdim!("could not read {}: {e}. Starting fresh.", path.display());
                ListenState::default()
            }
        },
        Err(_) => ListenState::default(),
    }
}

fn write_state(repo: &Repo, state: &ListenState) {
    let mut state = state.clone();
    state.version = STATE_VERSION;
    if let Err(e) = crate::repo::write_json_atomic(&repo.listen_state_path(), &state) {
        logdim!("could not write the listen state: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Author;

    fn cfg() -> ListenCfg {
        ListenCfg::default()
    }

    fn user(login: &str) -> Login {
        Login {
            login: login.into(),
            ..Login::default()
        }
    }

    fn team(slug: &str) -> Login {
        Login {
            slug: slug.into(),
            ..Login::default()
        }
    }

    fn thread(id: &str, reason: &str, kind: &str, number: i64, at: &str) -> Thread {
        Thread {
            id: id.into(),
            reason: reason.into(),
            updated_at: at.into(),
            subject: Subject {
                title: format!("thing {number}"),
                url: Some(format!(
                    "https://api.github.com/repos/o/r/{}/{number}",
                    if kind == "PullRequest" {
                        "pulls"
                    } else {
                        "issues"
                    }
                )),
                latest_comment_url: None,
                kind: kind.into(),
            },
        }
    }

    fn row(number: i64, head: &str, author: &str, state: &str) -> PrSweepRow {
        PrSweepRow {
            number,
            title: format!("PR {number}"),
            head_ref_oid: head.into(),
            author: Some(Author {
                login: author.into(),
                ..Default::default()
            }),
            state: state.into(),
            ..Default::default()
        }
    }

    fn pending(kind: ItemKind, triggers: &[Trigger], now: u64) -> Pending {
        Pending {
            kind,
            first_seen: now,
            last_seen: now,
            triggers: triggers.iter().copied().collect(),
            who: Vec::new(),
            head_from: None,
            head_to: None,
        }
    }

    fn open_pr() -> Facts {
        Facts {
            number: 7,
            open: true,
            ..Default::default()
        }
    }

    fn response(status: u16, headers: &[(&str, &str)]) -> ApiResponse {
        ApiResponse {
            status,
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: String::new(),
        }
    }

    // -- timing ----------------------------------------------------------------

    #[test]
    fn the_poll_interval_is_the_largest_of_the_config_the_header_and_the_floor() {
        let mut c = cfg();
        assert_eq!(60, poll_interval(&c, None));
        assert_eq!(90, poll_interval(&c, Some("90")));
        assert_eq!(60, poll_interval(&c, Some("30")));
        assert_eq!(60, poll_interval(&c, Some("soon")));
        c.interval = 5;
        assert_eq!(15, poll_interval(&c, None));
    }

    #[test]
    fn a_rate_limit_answer_says_how_long_to_wait_and_caps_it_at_an_hour() {
        let now = 1_000_000;
        assert_eq!(
            Some(120),
            rate_limit_wait(&response(429, &[("retry-after", "120")]), now)
        );
        assert_eq!(
            Some(600),
            rate_limit_wait(
                &response(
                    403,
                    &[
                        ("x-ratelimit-remaining", "0"),
                        ("x-ratelimit-reset", "1000600")
                    ]
                ),
                now
            )
        );
        assert_eq!(
            Some(3600),
            rate_limit_wait(&response(403, &[("retry-after", "99999")]), now)
        );
        assert_eq!(
            Some(60),
            rate_limit_wait(&response(429, &[("retry-after", "1")]), now)
        );
    }

    #[test]
    fn a_forbidden_answer_without_a_rate_limit_header_is_a_failure_not_a_wait() {
        assert_eq!(None, rate_limit_wait(&response(403, &[]), 0));
        assert_eq!(
            None,
            rate_limit_wait(&response(403, &[("x-ratelimit-remaining", "40")]), 0)
        );
        assert_eq!(
            None,
            rate_limit_wait(&response(200, &[("retry-after", "5")]), 0)
        );
    }

    #[test]
    fn next_link_reads_the_next_page_and_nothing_else() {
        let mut headers = BTreeMap::new();
        headers.insert(
            "link".to_string(),
            "<https://api.github.com/x?page=2>; rel=\"next\", <https://api.github.com/x?page=9>; rel=\"last\"".to_string(),
        );
        assert_eq!(
            Some("https://api.github.com/x?page=2".to_string()),
            next_link(&headers)
        );
        headers.insert(
            "link".to_string(),
            "<https://api.github.com/x?page=1>; rel=\"prev\"".to_string(),
        );
        assert_eq!(None, next_link(&headers));
        assert_eq!(None, next_link(&BTreeMap::new()));
    }

    // -- notifications ------------------------------------------------------------

    #[test]
    fn a_thread_becomes_an_event_keyed_by_its_number_and_reason() {
        let mut state = ListenState::default();
        let threads = vec![
            thread(
                "1",
                "review_requested",
                "PullRequest",
                7,
                "2026-10-20T10:00:00Z",
            ),
            thread("2", "mention", "Issue", 42, "2026-10-20T10:01:00Z"),
            thread("3", "comment", "PullRequest", 8, "2026-10-20T10:02:00Z"),
            thread("4", "assign", "PullRequest", 9, "2026-10-20T10:03:00Z"),
            thread("5", "team_mention", "Issue", 43, "2026-10-20T10:04:00Z"),
            thread(
                "6",
                "state_change",
                "PullRequest",
                10,
                "2026-10-20T10:05:00Z",
            ),
        ];
        let events = events_from_threads(&threads, &mut state);
        let got: Vec<(i64, ItemKind, Trigger)> = events
            .iter()
            .map(|e| (e.number, e.kind, e.trigger))
            .collect();
        assert_eq!(
            vec![
                (7, ItemKind::Pr, Trigger::ReviewRequested),
                (42, ItemKind::Issue, Trigger::Mentioned),
                (8, ItemKind::Pr, Trigger::Replied),
                (9, ItemKind::Pr, Trigger::Assigned),
                (43, ItemKind::Issue, Trigger::Mentioned),
                (10, ItemKind::Pr, Trigger::Replied),
            ],
            got
        );
    }

    #[test]
    fn a_thread_seen_at_the_same_update_time_is_not_an_event_twice() {
        let mut state = ListenState::default();
        let same = vec![thread(
            "1",
            "comment",
            "PullRequest",
            7,
            "2026-10-20T10:00:00Z",
        )];
        assert_eq!(1, events_from_threads(&same, &mut state).len());
        assert_eq!(0, events_from_threads(&same, &mut state).len());
        let moved = vec![thread(
            "1",
            "comment",
            "PullRequest",
            7,
            "2026-10-20T10:05:00Z",
        )];
        assert_eq!(1, events_from_threads(&moved, &mut state).len());
    }

    #[test]
    fn a_thread_about_a_release_or_discussion_is_ignored() {
        let mut state = ListenState::default();
        let threads = vec![
            thread("1", "subscribed", "Release", 1, "2026-10-20T10:00:00Z"),
            thread("2", "mention", "Discussion", 2, "2026-10-20T10:01:00Z"),
            Thread {
                subject: Subject {
                    url: None,
                    kind: "PullRequest".into(),
                    ..Default::default()
                },
                ..thread("3", "comment", "PullRequest", 3, "2026-10-20T10:02:00Z")
            },
        ];
        assert!(events_from_threads(&threads, &mut state).is_empty());
        // Seen and past the watermark all the same, so they are never read
        // again.
        assert_eq!(3, state.seen.len());
    }

    #[test]
    fn the_watermark_advances_to_the_newest_update_seen() {
        let mut state = ListenState {
            watermark: "2026-10-20T09:00:00Z".into(),
            ..Default::default()
        };
        let threads = vec![
            thread("1", "comment", "PullRequest", 7, "2026-10-20T10:02:00Z"),
            thread("2", "comment", "PullRequest", 8, "2026-10-20T10:01:00Z"),
        ];
        events_from_threads(&threads, &mut state);
        assert_eq!("2026-10-20T10:02:00Z", state.watermark);
    }

    // -- the sweep ----------------------------------------------------------------

    fn no_record(_: i64) -> Option<String> {
        None
    }

    #[test]
    fn a_sweep_notices_a_head_that_moved_and_says_it_once() {
        let mut state = ListenState::default();
        let named = BTreeSet::new();
        let first = events_from_sweep(
            &[row(7, "aaa", "alice", "OPEN")],
            "me",
            &mut state,
            &named,
            0,
            &no_record,
            true,
        );
        assert!(first.is_empty(), "{first:?}");
        let moved = events_from_sweep(
            &[row(7, "bbb", "alice", "OPEN")],
            "me",
            &mut state,
            &named,
            0,
            &no_record,
            true,
        );
        assert_eq!(1, moved.len());
        assert_eq!(Trigger::Pushed, moved[0].trigger);
        assert_eq!(Some(("aaa".to_string(), "bbb".to_string())), moved[0].head);
        let again = events_from_sweep(
            &[row(7, "bbb", "alice", "OPEN")],
            "me",
            &mut state,
            &named,
            0,
            &no_record,
            true,
        );
        assert!(again.is_empty(), "{again:?}");
        assert_eq!("alice", state.items[&7].author);
    }

    #[test]
    fn the_first_sweep_treats_a_reviewed_pull_request_that_already_moved_as_due() {
        let mut state = ListenState::default();
        let record = |n: i64| (n == 7).then(|| "aaa".to_string());
        let events = events_from_sweep(
            &[row(7, "bbb", "alice", "OPEN"), row(8, "ccc", "bob", "OPEN")],
            "me",
            &mut state,
            &BTreeSet::new(),
            0,
            &record,
            true,
        );
        assert_eq!(1, events.len());
        assert_eq!(7, events[0].number);
        assert_eq!(Trigger::Pushed, events[0].trigger);
    }

    #[test]
    fn a_sweep_notices_a_review_request_once_not_every_five_minutes() {
        let mut state = ListenState::default();
        let mut asked = row(7, "aaa", "alice", "OPEN");
        asked.review_requests = vec![user("ME")];
        asked.assignees = vec![user("me")];
        let rows = [asked];
        let first = events_from_sweep(
            &rows,
            "me",
            &mut state,
            &BTreeSet::new(),
            0,
            &no_record,
            true,
        );
        let triggers: BTreeSet<Trigger> = first.iter().map(|e| e.trigger).collect();
        assert_eq!(
            [Trigger::ReviewRequested, Trigger::Assigned]
                .into_iter()
                .collect::<BTreeSet<_>>(),
            triggers
        );
        let second = events_from_sweep(
            &rows,
            "me",
            &mut state,
            &BTreeSet::new(),
            0,
            &no_record,
            true,
        );
        assert!(second.is_empty(), "{second:?}");
    }

    #[test]
    fn a_sweep_notices_a_review_requested_again_after_a_review() {
        let mut state = ListenState::default();
        let mut asked = row(7, "aaa", "alice", "OPEN");
        asked.review_requests = vec![user("me")];
        let asked = [asked];
        let reviewed = [row(7, "aaa", "alice", "OPEN")];
        let mut sweep = |rows: &[PrSweepRow]| -> Vec<Trigger> {
            events_from_sweep(
                rows,
                "me",
                &mut state,
                &BTreeSet::new(),
                0,
                &no_record,
                true,
            )
            .iter()
            .map(|e| e.trigger)
            .collect()
        };
        assert_eq!(vec![Trigger::ReviewRequested], sweep(&asked));
        // The review cleared the request.
        assert!(sweep(&reviewed).is_empty());
        assert!(sweep(&reviewed).is_empty());
        // The author asked again.
        assert_eq!(vec![Trigger::ReviewRequested], sweep(&asked));
        assert!(sweep(&asked).is_empty());
    }

    #[test]
    fn a_sweep_drops_a_pull_request_that_closed_or_vanished() {
        let mut state = ListenState::default();
        let named = BTreeSet::new();
        events_from_sweep(
            &[row(7, "aaa", "alice", "OPEN"), row(8, "bbb", "bob", "OPEN")],
            "me",
            &mut state,
            &named,
            0,
            &no_record,
            true,
        );
        let events = events_from_sweep(
            &[row(7, "aaa", "alice", "MERGED")],
            "me",
            &mut state,
            &named,
            0,
            &no_record,
            true,
        );
        let closed: Vec<i64> = events
            .iter()
            .filter(|e| e.trigger == Trigger::Closed)
            .map(|e| e.number)
            .collect();
        assert_eq!(vec![7, 8], closed);

        // In numbers mode a pull request missing from the rows means it was
        // not asked about, not that it closed.
        let mut state = ListenState::default();
        let named: BTreeSet<i64> = [7, 8].into_iter().collect();
        events_from_sweep(
            &[row(7, "aaa", "alice", "OPEN"), row(8, "bbb", "bob", "OPEN")],
            "me",
            &mut state,
            &named,
            0,
            &no_record,
            false,
        );
        let events = events_from_sweep(
            &[row(7, "aaa", "alice", "OPEN")],
            "me",
            &mut state,
            &named,
            0,
            &no_record,
            false,
        );
        assert!(events.is_empty(), "{events:?}");
    }

    #[test]
    fn a_sweep_ignores_a_number_below_the_floor_unless_it_was_named() {
        let mut state = ListenState::default();
        let named: BTreeSet<i64> = [3].into_iter().collect();
        let record = |_: i64| Some("old".to_string());
        let events = events_from_sweep(
            &[
                row(3, "new", "alice", "OPEN"),
                row(4, "new", "alice", "OPEN"),
                row(500, "new", "alice", "OPEN"),
            ],
            "me",
            &mut state,
            &named,
            480,
            &record,
            true,
        );
        let numbers: Vec<i64> = events.iter().map(|e| e.number).collect();
        assert_eq!(vec![3, 500], numbers);
        assert!(!state.items.contains_key(&4));
    }

    /// A notification puts a pull request below the floor on the watch, and
    /// the sweep, which skips it, used to call it closed.
    #[test]
    fn a_pull_request_below_the_floor_that_is_still_open_is_not_called_closed() {
        let mut state = ListenState::default();
        state.watched(4, ItemKind::Pr);
        let events = events_from_sweep(
            &[
                row(4, "new", "alice", "OPEN"),
                row(500, "new", "alice", "OPEN"),
            ],
            "me",
            &mut state,
            &BTreeSet::new(),
            480,
            &no_record,
            true,
        );
        assert!(
            events.iter().all(|e| e.trigger != Trigger::Closed),
            "{events:?}"
        );
        let gone = events_from_sweep(
            &[row(500, "new", "alice", "OPEN")],
            "me",
            &mut state,
            &BTreeSet::new(),
            480,
            &no_record,
            true,
        );
        assert_eq!(
            vec![(4, Trigger::Closed)],
            gone.iter()
                .map(|e| (e.number, e.trigger))
                .collect::<Vec<_>>()
        );
    }

    // -- the table -------------------------------------------------------------------

    #[test]
    fn a_review_request_nobody_is_still_making_is_only_an_update() {
        // react-native-pubky#45: the thread began as a review request, so
        // GitHub kept calling it one when spar's own approval updated it.
        let threads = [thread(
            "1",
            "review_requested",
            "PullRequest",
            7,
            "2026-10-21T14:51:16Z",
        )];
        let events = events_from_threads(&threads, &mut ListenState::default());
        let mut waiting = BTreeMap::new();
        for e in &events {
            merge(&mut waiting, e, 0);
        }
        let reviewed = Facts {
            has_posted_record: true,
            ..open_pr()
        };
        let mut p = waiting.remove(&7).expect("pending");
        assert!(settle(&mut p, &reviewed));
        assert_eq!(
            [Trigger::Replied].into_iter().collect::<BTreeSet<_>>(),
            p.triggers
        );
        assert!(matches!(plan(&p, &reviewed, &cfg()), Action::Ignore(_)));

        // On a pull request spar never reviewed it is not a reason to start.
        let mut p = pending(ItemKind::Pr, &[Trigger::ReviewRequested], 0);
        assert!(settle(&mut p, &open_pr()));
        assert!(matches!(plan(&p, &open_pr(), &cfg()), Action::Ignore(_)));

        // A request still standing is left as it is.
        let asked = Facts {
            review_pending: true,
            ..open_pr()
        };
        let mut p = pending(ItemKind::Pr, &[Trigger::ReviewRequested], 0);
        assert!(!settle(&mut p, &asked));
        assert!(p.triggers.contains(&Trigger::ReviewRequested));
        assert_eq!(Action::Review, plan(&p, &asked, &cfg()));

        // A request still standing that the review on record answered is
        // only an update too, and an update asks for no second look.
        let answered = Facts {
            has_posted_record: true,
            review_pending: true,
            request_answered: true,
            ..open_pr()
        };
        let mut p = pending(ItemKind::Pr, &[Trigger::ReviewRequested], 0);
        assert!(settle(&mut p, &answered));
        assert_eq!(
            [Trigger::Replied].into_iter().collect::<BTreeSet<_>>(),
            p.triggers
        );
        assert!(matches!(plan(&p, &answered, &cfg()), Action::Ignore(_)));

        // Nothing to settle without a request.
        let mut p = pending(ItemKind::Pr, &[Trigger::Pushed], 0);
        assert!(!settle(&mut p, &open_pr()));
        assert_eq!(
            [Trigger::Pushed].into_iter().collect::<BTreeSet<_>>(),
            p.triggers
        );
    }

    #[test]
    fn a_review_request_counts_for_the_viewer_or_a_team_the_viewer_is_in() {
        let teams = |team: &str| match team {
            "example/ours" => Some(true),
            "example/theirs" => Some(false),
            _ => None,
        };
        let pending = |requests: &[Login]| review_pending(requests, "me", &teams);
        assert!(!pending(&[]));
        assert!(pending(&[user("ME")]));
        assert!(!pending(&[user("alice")]));
        assert!(pending(&[team("example/ours")]));
        // Approving clears the viewer's own request and leaves a CODEOWNERS
        // team the viewer is not in, which used to keep the request alive.
        assert!(!pending(&[team("example/theirs"), user("alice")]));
        assert!(pending(&[team("example/theirs"), team("example/ours")]));
        // A team GitHub would not answer for keeps the request.
        assert!(pending(&[team("example/unknown")]));
        // Asked by name, no team is looked up.
        let never = |_: &str| -> Option<bool> { panic!("looked a team up") };
        assert!(review_pending(
            &[team("example/ours"), user("me")],
            "me",
            &never
        ));
    }

    /// A review posted as a comment leaves its request open, and a first sweep
    /// has never seen that request, so it read as the author asking again and
    /// got a "nothing has changed" note on every pull request reviewed that way.
    #[test]
    fn a_request_made_before_the_review_on_record_was_answered_by_it() {
        let teams = |team: &str| match team {
            "example/ours" => Some(true),
            _ => Some(false),
        };
        let made = |at: &str, who: Login| ReviewRequested { at: at.into(), who };
        let answered = |requests: &[ReviewRequested]| {
            request_answered(requests, "me", &teams, "2026-10-20T12:00:00Z")
        };
        assert!(answered(&[made("2026-10-20T11:00:00Z", user("me"))]));
        assert!(answered(&[made("2026-10-20T12:00:00Z", user("ME"))]));
        assert!(answered(&[made(
            "2026-10-20T11:00:00Z",
            team("example/ours")
        )]));
        // Asked again after the review: the newest request decides.
        assert!(!answered(&[
            made("2026-10-20T11:00:00Z", user("me")),
            made("2026-10-20T13:00:00Z", user("me")),
        ]));
        assert!(!answered(&[
            made("2026-10-20T11:00:00Z", user("me")),
            made("2026-10-20T13:00:00Z", team("example/ours")),
        ]));
        // Somebody else asked later, which asks nothing of the viewer.
        assert!(answered(&[
            made("2026-10-20T11:00:00Z", user("me")),
            made("2026-10-20T13:00:00Z", user("alice")),
            made("2026-10-20T13:00:00Z", team("example/theirs")),
        ]));
        // Nothing on the timeline to go by, or no time to compare with.
        assert!(!answered(&[]));
        assert!(!answered(&[made("2026-10-20T11:00:00Z", user("alice"))]));
        assert!(!answered(&[made("", user("me"))]));
        assert!(!request_answered(
            &[made("2026-10-20T11:00:00Z", user("me"))],
            "me",
            &teams,
            ""
        ));
    }

    #[test]
    fn a_review_request_or_a_mention_on_a_reviewed_pull_request_is_a_recheck() {
        let f = Facts {
            has_posted_record: true,
            ..open_pr()
        };
        for triggers in [
            &[Trigger::ReviewRequested][..],
            &[Trigger::Mentioned],
            &[Trigger::Pushed, Trigger::Replied, Trigger::ReviewRequested],
        ] {
            assert_eq!(
                Action::Recheck(7),
                plan(&pending(ItemKind::Pr, triggers, 0), &f, &cfg()),
                "{triggers:?}"
            );
        }
    }

    /// reardencode/rbitcoin#1137: another bot's review on a pull request spar
    /// had approved, with no new commit and nobody asking, got a second look
    /// that said nothing new at length.
    #[test]
    fn a_push_a_reply_or_an_assignment_on_a_reviewed_pull_request_asks_for_nothing() {
        let f = Facts {
            has_posted_record: true,
            ..open_pr()
        };
        for triggers in [
            &[Trigger::Pushed][..],
            &[Trigger::Replied],
            &[Trigger::Assigned],
            &[Trigger::Pushed, Trigger::Replied],
        ] {
            assert!(
                matches!(
                    plan(&pending(ItemKind::Pr, triggers, 0), &f, &cfg()),
                    Action::Ignore(_)
                ),
                "{triggers:?}"
            );
        }
    }

    #[test]
    fn a_mention_from_before_the_review_on_record_is_only_an_update() {
        let reviewed = Facts {
            has_posted_record: true,
            ..open_pr()
        };
        let mut p = pending(ItemKind::Pr, &[Trigger::Mentioned], 0);
        assert!(settle_mention(&mut p, &reviewed));
        assert_eq!(
            [Trigger::Replied].into_iter().collect::<BTreeSet<_>>(),
            p.triggers
        );
        assert!(matches!(plan(&p, &reviewed, &cfg()), Action::Ignore(_)));

        // Made since the review, it asks.
        let asked = Facts {
            mentioned: true,
            ..reviewed.clone()
        };
        let mut p = pending(ItemKind::Pr, &[Trigger::Mentioned], 0);
        assert!(!settle_mention(&mut p, &asked));
        assert_eq!(Action::Recheck(7), plan(&p, &asked, &cfg()));

        // On a pull request spar never reviewed there is no review to be
        // older than, and a mention starts the first one.
        let mut p = pending(ItemKind::Pr, &[Trigger::Mentioned], 0);
        assert!(!settle_mention(&mut p, &open_pr()));
        assert_eq!(Action::Review, plan(&p, &open_pr(), &cfg()));

        // An issue is held to its reviewed pull request's review.
        let linked = Facts {
            number: 42,
            open: true,
            linked_pr_with_record: Some(108),
            ..Default::default()
        };
        let mut p = pending(ItemKind::Issue, &[Trigger::Mentioned], 0);
        assert!(settle_mention(&mut p, &linked));
        assert!(matches!(plan(&p, &linked, &cfg()), Action::Ignore(_)));
        let asked = Facts {
            mentioned: true,
            ..linked
        };
        let mut p = pending(ItemKind::Issue, &[Trigger::Mentioned], 0);
        assert!(!settle_mention(&mut p, &asked));
        assert_eq!(Action::Recheck(108), plan(&p, &asked, &cfg()));
    }

    /// spar's own answer moves the thread it answered, and the thread keeps
    /// the reason it was raised for, so it comes back as a mention. Only a
    /// mention `spar answer` has not judged is one.
    #[test]
    fn an_issue_thread_moved_by_spars_own_answer_is_only_an_update() {
        let judged = Facts {
            number: 229,
            open: true,
            ..Default::default()
        };
        let mut p = pending(ItemKind::Issue, &[Trigger::Mentioned], 0);
        assert!(settle_mention(&mut p, &judged));
        assert_eq!(
            [Trigger::Replied].into_iter().collect::<BTreeSet<_>>(),
            p.triggers
        );
        assert!(matches!(plan(&p, &judged, &cfg()), Action::Ignore(_)));

        let asked = Facts {
            asks_open: true,
            ..judged
        };
        let mut p = pending(ItemKind::Issue, &[Trigger::Mentioned], 0);
        assert!(!settle_mention(&mut p, &asked));
        assert_eq!(Action::Answer { draft: false }, plan(&p, &asked, &cfg()));
    }

    #[test]
    fn a_review_request_or_an_assignment_on_an_unreviewed_pull_request_follows_the_config() {
        let f = open_pr();
        let mut c = cfg();
        assert_eq!(
            Action::Review,
            plan(
                &pending(ItemKind::Pr, &[Trigger::ReviewRequested], 0),
                &f,
                &c
            )
        );
        assert_eq!(
            Action::Review,
            plan(&pending(ItemKind::Pr, &[Trigger::Assigned], 0), &f, &c)
        );
        assert_eq!(
            Action::Review,
            plan(&pending(ItemKind::Pr, &[Trigger::Mentioned], 0), &f, &c)
        );
        c.on_review_requested = ReviewOrIgnore::Ignore;
        c.on_assigned = ReviewOrIgnore::Ignore;
        assert!(matches!(
            plan(
                &pending(ItemKind::Pr, &[Trigger::ReviewRequested], 0),
                &f,
                &c
            ),
            Action::Ignore(_)
        ));
        assert!(matches!(
            plan(&pending(ItemKind::Pr, &[Trigger::Assigned], 0), &f, &c),
            Action::Ignore(_)
        ));
        // A mention is always answered with a review.
        assert_eq!(
            Action::Review,
            plan(&pending(ItemKind::Pr, &[Trigger::Mentioned], 0), &f, &c)
        );
    }

    #[test]
    fn a_push_to_an_unreviewed_pull_request_is_ignored_unless_it_was_named() {
        let f = open_pr();
        assert!(matches!(
            plan(&pending(ItemKind::Pr, &[Trigger::Pushed], 0), &f, &cfg()),
            Action::Ignore(_)
        ));
        assert!(matches!(
            plan(&pending(ItemKind::Pr, &[Trigger::Replied], 0), &f, &cfg()),
            Action::Ignore(_)
        ));
        let named = Facts {
            named: true,
            ..open_pr()
        };
        assert_eq!(
            Action::Review,
            plan(
                &pending(ItemKind::Pr, &[Trigger::Pushed], 0),
                &named,
                &cfg()
            )
        );
        assert_eq!(
            Action::Review,
            plan(
                &pending(ItemKind::Pr, &[Trigger::Replied], 0),
                &named,
                &cfg()
            )
        );
    }

    #[test]
    fn your_own_pull_request_follows_on_own_pr_and_a_push_to_it_is_ignored() {
        let f = Facts {
            author_is_viewer: true,
            has_posted_record: true,
            ..open_pr()
        };
        let mut c = cfg();
        assert_eq!(
            Action::Checkin { reply_only: false },
            plan(&pending(ItemKind::Pr, &[Trigger::Replied], 0), &f, &c)
        );
        assert_eq!(
            Action::Checkin { reply_only: false },
            plan(
                &pending(ItemKind::Pr, &[Trigger::ReviewRequested], 0),
                &f,
                &c
            )
        );
        assert!(matches!(
            plan(&pending(ItemKind::Pr, &[Trigger::Pushed], 0), &f, &c),
            Action::Ignore(_)
        ));
        c.on_own_pr = OwnPr::Reply;
        assert_eq!(
            Action::Checkin { reply_only: true },
            plan(&pending(ItemKind::Pr, &[Trigger::Mentioned], 0), &f, &c)
        );
        c.on_own_pr = OwnPr::Ignore;
        assert!(matches!(
            plan(&pending(ItemKind::Pr, &[Trigger::Replied], 0), &f, &c),
            Action::Ignore(_)
        ));
    }

    /// rbitcoin#1589: a review bot that answers every reply, and a spar that
    /// answers every message, on a pull request nothing capped.
    #[test]
    fn your_own_pull_request_checked_in_on_max_checkins_times_waits_for_a_person() {
        let capped = Facts {
            author_is_viewer: true,
            checkins_capped: true,
            ..open_pr()
        };
        let mut c = cfg();
        for trigger in [
            Trigger::Replied,
            Trigger::Mentioned,
            Trigger::ReviewRequested,
        ] {
            assert_eq!(
                Action::CheckinsCapped,
                plan(&pending(ItemKind::Pr, &[trigger], 0), &capped, &c)
            );
        }
        // Words are what a bot answers, so reply is capped as checkin is.
        c.on_own_pr = OwnPr::Reply;
        assert_eq!(
            Action::CheckinsCapped,
            plan(&pending(ItemKind::Pr, &[Trigger::Replied], 0), &capped, &c)
        );
        assert!(!Action::CheckinsCapped.runs());
        // Somebody else's pull request has its own cap and not this one.
        let theirs = Facts {
            checkins_capped: true,
            has_posted_record: true,
            ..open_pr()
        };
        assert_eq!(
            Action::Recheck(7),
            plan(
                &pending(ItemKind::Pr, &[Trigger::ReviewRequested], 0),
                &theirs,
                &cfg()
            )
        );
    }

    #[test]
    fn a_pull_request_in_custody_belongs_to_resume_and_a_capped_one_waits_for_a_person() {
        let custody = Facts {
            has_custody_state: true,
            ..open_pr()
        };
        assert_eq!(
            Action::BelongsToResume,
            plan(
                &pending(ItemKind::Pr, &[Trigger::Pushed], 0),
                &custody,
                &cfg()
            )
        );
        let capped = Facts {
            has_posted_record: true,
            recheck_capped: true,
            ..open_pr()
        };
        assert_eq!(
            Action::Capped(7),
            plan(
                &pending(ItemKind::Pr, &[Trigger::ReviewRequested], 0),
                &capped,
                &cfg()
            )
        );
        assert!(matches!(
            plan(
                &pending(ItemKind::Pr, &[Trigger::Pushed], 0),
                &capped,
                &cfg()
            ),
            Action::Ignore(_)
        ));
    }

    /// The issue route used to recheck its pull request unconditionally, so a
    /// mention on the issue went round the cap and the own pull request rule
    /// both.
    #[test]
    fn an_issue_mention_keeps_to_its_pull_requests_cap_and_owner() {
        let linked = Facts {
            number: 42,
            open: true,
            linked_pr_with_record: Some(108),
            ..Default::default()
        };
        let capped = Facts {
            recheck_capped: true,
            ..linked.clone()
        };
        assert_eq!(
            Action::Capped(108),
            plan(
                &pending(ItemKind::Issue, &[Trigger::Mentioned], 0),
                &capped,
                &cfg()
            )
        );
        let own = Facts {
            author_is_viewer: true,
            ..linked
        };
        assert!(matches!(
            plan(
                &pending(ItemKind::Issue, &[Trigger::Mentioned], 0),
                &own,
                &cfg()
            ),
            Action::Ignore(_)
        ));
    }

    #[test]
    fn an_issue_mention_without_a_pull_request_is_answered_and_with_one_rechecks_it() {
        let issue = Facts {
            number: 42,
            open: true,
            ..Default::default()
        };
        // Every mention on it judged already: nothing asks.
        assert!(matches!(
            plan(
                &pending(ItemKind::Issue, &[Trigger::Mentioned], 0),
                &issue,
                &cfg()
            ),
            Action::Ignore(_)
        ));
        let asks = Facts {
            asks_open: true,
            ..issue.clone()
        };
        assert_eq!(
            Action::Answer { draft: false },
            plan(
                &pending(ItemKind::Issue, &[Trigger::Mentioned], 0),
                &asks,
                &cfg()
            )
        );
        let mut c = cfg();
        c.on_mention = OnMention::Draft;
        assert_eq!(
            Action::Answer { draft: true },
            plan(
                &pending(ItemKind::Issue, &[Trigger::Mentioned], 0),
                &asks,
                &c
            )
        );
        c.on_mention = OnMention::Ignore;
        assert_eq!(
            Action::Ignore("on_mention is ignore"),
            plan(
                &pending(ItemKind::Issue, &[Trigger::Mentioned], 0),
                &asks,
                &c
            )
        );
        let capped = Facts {
            answers_capped: true,
            ..asks.clone()
        };
        assert_eq!(
            Action::AnswersCapped,
            plan(
                &pending(ItemKind::Issue, &[Trigger::Mentioned], 0),
                &capped,
                &cfg()
            )
        );
        assert!(matches!(
            plan(
                &pending(ItemKind::Issue, &[Trigger::Replied], 0),
                &issue,
                &cfg()
            ),
            Action::Ignore(_)
        ));
        let linked = Facts {
            linked_pr_with_record: Some(108),
            ..issue.clone()
        };
        assert_eq!(
            Action::Recheck(108),
            plan(
                &pending(ItemKind::Issue, &[Trigger::Mentioned], 0),
                &linked,
                &cfg()
            )
        );
        // An issue thread that began with an assignment says so on every
        // later comment. Settling takes one with no assignment spar has not
        // judged for an update, and an update asks for nothing, on a named
        // issue too.
        let mut thread = pending(ItemKind::Issue, &[Trigger::Assigned], 0);
        assert!(settle_assignment(&mut thread, &linked, 0));
        assert!(matches!(plan(&thread, &linked, &cfg()), Action::Ignore(_)));
        let named = Facts {
            named: true,
            ..linked
        };
        assert!(matches!(
            plan(
                &pending(ItemKind::Issue, &[Trigger::Replied], 0),
                &named,
                &cfg()
            ),
            Action::Ignore(_)
        ));
    }

    #[test]
    fn a_closed_item_is_dropped_and_one_below_the_floor_is_ignored_unless_named() {
        let closed = Facts {
            open: false,
            has_posted_record: true,
            ..open_pr()
        };
        assert_eq!(
            Action::Drop,
            plan(
                &pending(ItemKind::Pr, &[Trigger::Pushed], 0),
                &closed,
                &cfg()
            )
        );
        let f = Facts {
            has_posted_record: true,
            ..open_pr()
        };
        assert_eq!(
            Action::Drop,
            plan(
                &pending(ItemKind::Pr, &[Trigger::Pushed, Trigger::Closed], 0),
                &f,
                &cfg()
            )
        );
        let low = Facts {
            below_floor: true,
            has_posted_record: true,
            ..open_pr()
        };
        assert!(matches!(
            plan(&pending(ItemKind::Pr, &[Trigger::Pushed], 0), &low, &cfg()),
            Action::Ignore(_)
        ));
        let named_low = Facts { named: true, ..low };
        assert_eq!(
            Action::Recheck(7),
            plan(
                &pending(ItemKind::Pr, &[Trigger::ReviewRequested], 0),
                &named_low,
                &cfg()
            )
        );
    }

    // -- settling --------------------------------------------------------------------

    #[test]
    fn an_item_is_due_once_quiet_for_the_settle_time_or_at_max_wait_anyway() {
        let c = cfg();
        let mut p = pending(ItemKind::Pr, &[Trigger::Pushed], 1000);
        assert!(!due(&p, 1000, &c, false));
        assert!(!due(&p, 1000 + c.settle - 1, &c, false));
        assert!(due(&p, 1000 + c.settle, &c, false));
        // Noise every minute keeps resetting the quiet period.
        p.last_seen = 1000 + c.max_wait - 30;
        assert!(!due(&p, 1000 + c.max_wait - 1, &c, false));
        assert!(due(&p, 1000 + c.max_wait, &c, false));
        assert!(due(&p, 1000, &c, true), "--once waits for nothing");
    }

    #[test]
    fn events_merge_into_one_pending_record_per_item_and_the_next_due_is_the_earliest() {
        let c = cfg();
        let mut pending = BTreeMap::new();
        let push = Event {
            number: 7,
            kind: ItemKind::Pr,
            trigger: Trigger::Pushed,
            who: None,
            head: Some(("aaa".into(), "bbb".into())),
            commits: None,
            from_thread: false,
        };
        merge(&mut pending, &push, 1000);
        let reply = Event {
            trigger: Trigger::Replied,
            who: Some("alice".into()),
            head: Some(("bbb".into(), "ccc".into())),
            ..push.clone()
        };
        merge(&mut pending, &reply, 1060);
        let other = Event {
            number: 8,
            ..push.clone()
        };
        merge(&mut pending, &other, 1100);
        assert_eq!(2, pending.len());
        let p = &pending[&7];
        assert_eq!(1000, p.first_seen);
        assert_eq!(1060, p.last_seen);
        assert_eq!(Some("aaa".to_string()), p.head_from);
        assert_eq!(Some("ccc".to_string()), p.head_to);
        assert_eq!(vec!["alice".to_string()], p.who);
        assert_eq!("a push and a reply", p.because());
        let mut state = ListenState {
            pending,
            ..Default::default()
        };
        let all = |_: i64| true;
        assert_eq!(Some(1060 + c.settle), next_due(&state, &c, &all));
        assert_eq!(None, next_due(&ListenState::default(), &c, &all));

        // Waiting out a failure is not being due, or the loop wakes every
        // second until the wait ends.
        state.watched(7, ItemKind::Pr).retry_after = 5000;
        assert_eq!(Some(1100 + c.settle), next_due(&state, &c, &all));
        state.watched(8, ItemKind::Pr).retry_after = 6000;
        assert_eq!(Some(5000), next_due(&state, &c, &all));
        // Nor is something this run does not act on.
        assert_eq!(Some(6000), next_due(&state, &c, &|n| n == 8));
    }

    // -- durations, state, backoff ------------------------------------------------------

    #[test]
    fn since_accepts_minutes_hours_days_and_combinations() {
        assert_eq!(Duration::from_secs(1800), parse_duration("30m").unwrap());
        assert_eq!(Duration::from_secs(7200), parse_duration("2h").unwrap());
        assert_eq!(Duration::from_secs(86_400), parse_duration("1d").unwrap());
        assert_eq!(
            Duration::from_secs(5400),
            parse_duration(" 1h30m ").unwrap()
        );
        assert_eq!(Duration::from_secs(45), parse_duration("45s").unwrap());
    }

    #[test]
    fn since_rejects_a_bare_number_and_says_what_it_takes() {
        for bad in ["", "30", "2 hours", "h", "1w", "1h30"] {
            let err = parse_duration(bad).unwrap_err().to_string();
            assert!(err.contains("like 30m, 2h or 1d"), "{bad:?}: {err}");
        }
    }

    #[test]
    fn listen_state_round_trips_through_json_and_old_seen_entries_are_pruned() {
        let mut state = ListenState {
            version: STATE_VERSION,
            watermark: "2026-10-20T10:00:00Z".into(),
            last_modified: Some("Tue, 20 Oct 2026 10:00:00 GMT".into()),
            ..Default::default()
        };
        state
            .seen
            .insert("old".into(), "2026-10-01T10:00:00Z".into());
        state
            .seen
            .insert("new".into(), "2026-10-20T09:00:00Z".into());
        state.seen.insert("junk".into(), "yesterday".into());
        state.watched(7, ItemKind::Pr).head = Some("aaa".into());
        state
            .pending
            .insert(7, pending(ItemKind::Pr, &[Trigger::Pushed], 5));
        let text = serde_json::to_string_pretty(&state).unwrap();
        assert!(text.contains("\"pushed\""), "{text}");
        assert!(text.contains("\"kind\": \"pr\""), "{text}");
        let back: ListenState = serde_json::from_str(&text).unwrap();
        assert_eq!(state, back);

        let now = clock::parse_rfc3339("2026-10-20T10:00:00Z").unwrap();
        prune_seen(&mut state, now);
        let left: Vec<&String> = state.seen.keys().collect();
        assert_eq!(vec!["junk", "new"], left);
    }

    #[test]
    fn gh_failures_back_off_from_a_minute_to_fifteen_and_dispatches_from_fifteen_to_six_hours() {
        assert_eq!(60, backoff_secs(1));
        assert_eq!(120, backoff_secs(2));
        assert_eq!(480, backoff_secs(4));
        assert_eq!(900, backoff_secs(5));
        assert_eq!(900, backoff_secs(40));
        assert_eq!(900, dispatch_backoff_secs(1));
        assert_eq!(3600, dispatch_backoff_secs(3));
        assert_eq!(6 * 3600, dispatch_backoff_secs(9));
    }

    /// A pull request can sit minutes behind its branch. A look that stops
    /// for that, or for a push while it ran, goes again once the push settles,
    /// not a quarter of an hour later and doubling.
    #[test]
    fn a_head_that_moved_runs_again_once_it_settles_and_a_failure_backs_off() {
        let c = cfg();
        for failures in [1, 2, 4] {
            assert_eq!(c.settle, retry_wait(true, failures, &c));
            assert_eq!(
                dispatch_backoff_secs(failures),
                retry_wait(false, failures, &c)
            );
        }
        let quick = ListenCfg { settle: 1, ..cfg() };
        assert_eq!(FLOOR_SECS, retry_wait(true, 1, &quick));
    }

    /// A first review given up on while GitHub lagged came back as the push
    /// alone once GitHub caught up, and a push to a pull request spar has not
    /// reviewed is ignored, so the request was lost for good.
    #[test]
    fn giving_up_holds_what_the_item_was_waiting_on_until_it_changes() {
        let mut state = ListenState::default();
        let asked = Event {
            number: 7,
            kind: ItemKind::Pr,
            trigger: Trigger::ReviewRequested,
            who: None,
            head: None,
            commits: None,
            from_thread: true,
        };
        state.note(&asked, 0);
        state.give_up(7, ItemKind::Pr);
        assert!(state.pending.is_empty(), "{state:?}");
        assert_eq!(
            [Trigger::ReviewRequested]
                .into_iter()
                .collect::<BTreeSet<_>>(),
            state.items[&7].held
        );

        let shown = Event {
            trigger: Trigger::Pushed,
            head: Some(("aaa".into(), "bbb".into())),
            from_thread: false,
            ..asked.clone()
        };
        state.note(&shown, 600);
        let p = &state.pending[&7];
        assert_eq!(
            [Trigger::Pushed, Trigger::ReviewRequested]
                .into_iter()
                .collect::<BTreeSet<_>>(),
            p.triggers
        );
        assert!(state.items[&7].held.is_empty(), "{state:?}");
        let asked_now = Facts {
            review_pending: true,
            ..open_pr()
        };
        assert_eq!(Action::Review, plan(p, &asked_now, &cfg()));
        // Brought back once, not on every change after.
        state.pending.clear();
        state.note(&shown, 700);
        assert_eq!(
            [Trigger::Pushed].into_iter().collect::<BTreeSet<_>>(),
            state.pending[&7].triggers
        );
    }

    #[test]
    fn number_from_url_reads_the_last_segment() {
        assert_eq!(
            Some(108),
            number_from_url("https://api.github.com/repos/o/r/pulls/108")
        );
        assert_eq!(
            Some(42),
            number_from_url("https://api.github.com/repos/o/r/issues/42/")
        );
        assert_eq!(
            None,
            number_from_url("https://api.github.com/repos/o/r/pulls")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_held_lock_refuses_a_second_listener_however_old_and_a_left_file_is_taken_over() {
        let dir = std::env::temp_dir().join(format!(
            "spar-listen-lock-{}-{}",
            std::process::id(),
            clock::now_secs()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("listen.lock");

        // Held is held, however long ago it was taken: nothing has to keep a
        // lock fresh while one review runs for an hour.
        let held = Lock::at(path.clone(), 1000).expect("first lock");
        for now in [1000, 1000 + 86_400] {
            let err = Lock::at(path.clone(), now).unwrap_err().to_string();
            assert!(err.contains("already watching"), "{err}");
            assert!(err.contains(&std::process::id().to_string()), "{err}");
        }
        assert!(path.exists(), "a refused listener leaves the lock alone");
        drop(held);
        assert!(!path.exists(), "dropping the lock removes the file");

        // A file a listener left behind, even one naming a pid that is alive,
        // as a reboot can arrange, holds nothing.
        std::fs::write(
            &path,
            serde_json::to_string(&LockFile {
                pid: std::process::id(),
                started: "x".into(),
            })
            .unwrap(),
        )
        .unwrap();
        let taken = Lock::at(path.clone(), 1000).expect("a left file is taken over");
        drop(taken);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn assigned(number: i64, assignees: &[&str], assigned: &[(&str, &str)]) -> AssignedIssue {
        AssignedIssue {
            number,
            title: format!("issue {number}"),
            assignees: assignees.iter().map(|s| s.to_string()).collect(),
            assigned: assigned
                .iter()
                .map(|(at, who)| (at.to_string(), who.to_string()))
                .collect(),
        }
    }

    fn listening_since(origin: &str) -> ListenState {
        ListenState {
            version: STATE_VERSION,
            watermark: origin.into(),
            origin: origin.into(),
            ..Default::default()
        }
    }

    fn secs(at: &str) -> u64 {
        clock::parse_rfc3339(at).unwrap()
    }

    #[test]
    fn an_assignment_made_since_listening_began_is_raised_once_and_again_when_reassigned() {
        let mut state = listening_since("2026-11-03T12:00:00Z");
        let none = BTreeSet::new();
        let issues = vec![
            // Before anybody was listening: not news.
            assigned(10, &["me"], &[("2026-08-10T10:00:00Z", "me")]),
            // Since, by somebody else or by the viewer: news.
            assigned(1144, &["Me"], &[("2026-11-03T12:36:22Z", "me")]),
            // Assigned to somebody else.
            assigned(12, &["you"], &[("2026-11-03T12:40:00Z", "you")]),
            // Assigned and unassigned since.
            assigned(13, &[], &[("2026-11-03T12:40:00Z", "me")]),
        ];
        let events = events_from_assigned(&issues, "me", &mut state, &none, 0, true);
        assert_eq!(1, events.len());
        assert_eq!(1144, events[0].number);
        assert_eq!(ItemKind::Issue, events[0].kind);
        assert_eq!(Trigger::Assigned, events[0].trigger);
        assert!(!events[0].from_thread);
        assert_eq!("issue 1144", state.items[&1144].title);
        // Nothing recorded about what was not raised.
        assert!(!state.items.contains_key(&10));

        // The next sweep, five minutes on, sees the same assignment.
        assert!(events_from_assigned(&issues, "me", &mut state, &none, 0, true).is_empty());

        // Unassigned and assigned again later: a new assignment.
        let again = vec![assigned(
            1144,
            &["me"],
            &[
                ("2026-11-03T12:36:22Z", "me"),
                ("2026-11-03T15:00:00Z", "me"),
            ],
        )];
        let events = events_from_assigned(&again, "me", &mut state, &none, 0, true);
        assert_eq!(
            vec![1144],
            events.iter().map(|e| e.number).collect::<Vec<_>>()
        );

        // One already judged, by a notification that arrived first, is not
        // raised by the sweep either.
        let mut judged = listening_since("2026-11-03T12:00:00Z");
        judged.watched(1144, ItemKind::Issue).assignment_judged =
            Some("2026-11-03T12:36:22Z".into());
        assert!(events_from_assigned(&issues, "me", &mut judged, &none, 0, true).is_empty());
    }

    #[test]
    fn an_assignment_below_the_floor_or_outside_the_named_items_is_not_raised() {
        let issues = vec![
            assigned(5, &["me"], &[("2026-11-03T12:36:22Z", "me")]),
            assigned(1144, &["me"], &[("2026-11-03T12:36:22Z", "me")]),
        ];
        let mut state = listening_since("2026-11-03T12:00:00Z");
        let events = events_from_assigned(&issues, "me", &mut state, &BTreeSet::new(), 100, true);
        assert_eq!(
            vec![1144],
            events.iter().map(|e| e.number).collect::<Vec<_>>()
        );

        // A named issue below the floor counts, and in numbers mode nothing
        // else is raised or recorded, so a listener over the repository still
        // sees it.
        let mut state = listening_since("2026-11-03T12:00:00Z");
        let named: BTreeSet<i64> = [5].into_iter().collect();
        let events = events_from_assigned(&issues, "me", &mut state, &named, 100, false);
        assert_eq!(vec![5], events.iter().map(|e| e.number).collect::<Vec<_>>());
        assert!(!state.items.contains_key(&1144));
    }

    #[test]
    fn an_issue_assignment_counts_only_when_newer_than_listening_and_the_last_one_judged() {
        let mut state = listening_since("2026-11-03T12:00:00Z");
        assert_eq!(secs("2026-11-03T12:00:00Z"), assignment_after(&state, 1144));
        state.watched(1144, ItemKind::Issue).assignment_judged =
            Some("2026-11-03T12:36:22Z".into());
        assert_eq!(secs("2026-11-03T12:36:22Z"), assignment_after(&state, 1144));
        // A judged time older than the origin does not move it back.
        state.watched(7, ItemKind::Issue).assignment_judged = Some("2026-08-01T00:00:00Z".into());
        assert_eq!(secs("2026-11-03T12:00:00Z"), assignment_after(&state, 7));
        assert_eq!(0, assignment_after(&ListenState::default(), 7));

        let after = secs("2026-11-03T12:00:00Z");
        let fresh = Facts {
            number: 1144,
            open: true,
            assigned_at: Some("2026-11-03T12:36:22Z".into()),
            ..Default::default()
        };
        let mut p = pending(ItemKind::Issue, &[Trigger::Assigned], 0);
        assert!(!settle_assignment(&mut p, &fresh, after));
        assert!(p.triggers.contains(&Trigger::Assigned));

        // Judged already, or made before listening began.
        let mut p = pending(ItemKind::Issue, &[Trigger::Assigned], 0);
        assert!(settle_assignment(
            &mut p,
            &fresh,
            secs("2026-11-03T12:36:22Z")
        ));
        assert_eq!(
            vec![Trigger::Replied],
            p.triggers.iter().copied().collect::<Vec<_>>()
        );

        // Not assigned to the viewer now.
        let gone = Facts {
            assigned_at: None,
            ..fresh.clone()
        };
        let mut p = pending(ItemKind::Issue, &[Trigger::Assigned, Trigger::Mentioned], 0);
        assert!(settle_assignment(&mut p, &gone, after));
        assert!(p.triggers.contains(&Trigger::Mentioned));
        assert!(!p.triggers.contains(&Trigger::Assigned));

        // A pull request's assignment is the sweep's to judge, not this.
        let mut p = pending(ItemKind::Pr, &[Trigger::Assigned], 0);
        assert!(!settle_assignment(&mut p, &gone, after));
        assert!(p.triggers.contains(&Trigger::Assigned));
    }

    #[test]
    fn an_issue_assigned_to_you_gets_spar_run_unless_the_config_or_somebody_elses_pr_says_no() {
        let issue = Facts {
            number: 1144,
            open: true,
            assigned_at: Some("2026-11-03T12:36:22Z".into()),
            ..Default::default()
        };
        let assignment = pending(ItemKind::Issue, &[Trigger::Assigned], 0);
        assert_eq!(Action::Run, plan(&assignment, &issue, &cfg()));
        assert_eq!("work it with `spar run`", Action::Run.phrase(1144));
        assert!(Action::Run.runs());
        // With a pull request of the viewer's open for it, `spar run`
        // continues that, which is what running it means.
        let own = Facts {
            linked_pr_with_record: Some(1147),
            ..issue.clone()
        };
        assert_eq!(Action::Run, plan(&assignment, &own, &cfg()));

        let mut off = cfg();
        off.on_assigned_issue = RunOrIgnore::Ignore;
        assert_eq!(
            Action::Ignore("on_assigned_issue is ignore"),
            plan(&assignment, &issue, &off)
        );
        let others = Facts {
            others_pr: true,
            ..issue.clone()
        };
        assert_eq!(
            Action::Ignore("an issue whose open pull request somebody else wrote"),
            plan(&assignment, &others, &cfg())
        );

        // An assignment and a mention together: the assignment asks for more.
        let both = pending(ItemKind::Issue, &[Trigger::Assigned, Trigger::Mentioned], 0);
        let asks = Facts {
            asks_open: true,
            ..issue.clone()
        };
        assert_eq!(Action::Run, plan(&both, &asks, &cfg()));
        // Declined, the mention is still answered.
        assert_eq!(Action::Answer { draft: false }, plan(&both, &asks, &off));

        // Closed, or below the floor and not named, as for anything else.
        let closed = Facts {
            open: false,
            ..issue.clone()
        };
        assert_eq!(Action::Drop, plan(&assignment, &closed, &cfg()));
        let low = Facts {
            below_floor: true,
            ..issue
        };
        assert!(matches!(plan(&assignment, &low, &cfg()), Action::Ignore(_)));
    }

    #[test]
    fn watching_starts_where_it_left_off_and_an_old_state_takes_its_watermark_as_its_origin() {
        let now = secs("2026-11-03T15:00:00Z");
        let mut fresh = ListenState::default();
        assert!(start_watching(&mut fresh, now, None));
        assert_eq!("2026-11-03T15:00:00Z", fresh.watermark);
        assert_eq!(fresh.watermark, fresh.origin);

        // A listen.json from before origin was kept.
        let text = r#"{"version": 1, "watermark": "2026-11-03T14:22:36Z"}"#;
        let mut old: ListenState = serde_json::from_str(text).unwrap();
        assert!(old.origin.is_empty());
        assert!(!start_watching(&mut old, now, None));
        assert_eq!("2026-11-03T14:22:36Z", old.watermark);
        assert_eq!("2026-11-03T14:22:36Z", old.origin);

        // An origin already kept stays where it was.
        let mut kept = listening_since("2026-11-01T00:00:00Z");
        kept.watermark = "2026-11-03T14:22:36Z".into();
        assert!(!start_watching(&mut kept, now, None));
        assert_eq!("2026-11-01T00:00:00Z", kept.origin);

        // --since moves both back, so an assignment in that window is news.
        assert!(start_watching(
            &mut kept,
            now,
            Some(Duration::from_secs(8 * 3600))
        ));
        assert_eq!("2026-11-03T07:00:00Z", kept.watermark);
        assert_eq!("2026-11-03T07:00:00Z", kept.origin);

        let mut state = listening_since("2026-11-03T12:00:00Z");
        state.watched(1144, ItemKind::Issue).assignment_judged =
            Some("2026-11-03T12:36:22Z".into());
        state.watched(1144, ItemKind::Issue).assignment_raised =
            Some("2026-11-03T12:36:22Z".into());
        let back: ListenState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(state, back);
    }
}

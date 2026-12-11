//! The command line.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use clap::{Args, Parser, Subcommand};

use crate::agent::{self, Agent};
use crate::answer;
use crate::brainstorm;
use crate::checkin;
use crate::clock;
use crate::code;
use crate::config::{self, Config};
use crate::error::{Result, SparError};
use crate::followups;
use crate::listen;
use crate::model::{Issue, IssueRun, ItemKind, Plan, PlanItem, Status};
use crate::proc::{self, ExecOpts};
use crate::progress::Progress;
use crate::repo::{OpenPr, Repo, WriteSummary};
use crate::review;
use crate::review_merged;
use crate::review_only;
use crate::spend;
use crate::split;
use crate::style;
use crate::tracker;
use crate::triage;
use crate::{bail, log, logdim, logging, logwarn, spar_err};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Parser, Debug)]
#[command(
    name = "spar",
    version = VERSION,
    about = "Two coding agents alternate implementing and reviewing GitHub issues.",
    long_about = "Two coding agents alternate implementing and reviewing GitHub issues until a \
                  pull request converges. Neither agent reviews its own most recent edit.\n\n\
                  Arguments are issue numbers for `triage`, and pull request numbers \
                  for `resume`, `review`, and `checkin`. `run` and `split` take either: `run` \
                  continues any pull request given before it triages the issues, and drops an \
                  issue whose pull request was given too. Omit them and \
                  spar takes everything open, up to --limit. `split` applies that limit once to \
                  issues and once to pull requests. `followup` takes none: it works the queue in \
                  .spar/followups.md, and an entry there has no number to name. `brainstorm` \
                  takes words rather than numbers: the subject to brainstorm, or nothing to \
                  brainstorm the repository itself. `listen` takes issue or pull request \
                  numbers to watch, or nothing to watch the whole repository. `code` takes a \
                  project prompt, files it as a detailed issue, and runs that issue.",
    max_term_width = 96
)]
pub struct Cli {
    /// Suppress progress logging. Warnings, errors, and the final summary still print.
    #[arg(short, long, global = true)]
    pub quiet: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Triage the issues, then work them in dependency order.
    Run {
        /// Issue numbers. Omit to take every open issue, up to --limit.
        issues: Vec<i64>,
        #[command(flatten)]
        common: Common,
        #[command(flatten)]
        loop_flags: LoopFlags,
        #[command(flatten)]
        triage_flags: TriageFlags,
        /// Where to write the triage plan.
        #[arg(long, default_value = "plan.json")]
        plan_out: PathBuf,
        /// Work in the main checkout instead of an isolated worktree per issue.
        #[arg(long)]
        no_worktrees: bool,
    },

    /// Turn a project prompt into a detailed issue, then run it through triage
    /// and the implementation and review loop to open a pull request.
    ///
    /// One agent reads the repository and drafts the issue. Both agents then
    /// triage it just as they do for `spar run`. --limit and --min-number do
    /// not affect the newly filed issue.
    Code {
        /// What to build, fix, or improve. Quote a prompt containing flags.
        #[arg(required = true, value_name = "PROMPT")]
        prompt: Vec<String>,
        #[command(flatten)]
        common: Common,
        #[command(flatten)]
        loop_flags: LoopFlags,
        #[command(flatten)]
        triage_flags: TriageFlags,
        /// Print the drafted issue without filing it or starting a run.
        #[arg(long)]
        dry_run: bool,
        /// File the issue and stop, leaving it for a later `spar run`.
        #[arg(long, conflicts_with = "dry_run")]
        file_only: bool,
        /// Where to write the triage plan.
        #[arg(long, default_value = "plan.json")]
        plan_out: PathBuf,
        /// Work in the main checkout instead of an isolated worktree per issue.
        #[arg(long)]
        no_worktrees: bool,
    },

    /// Work the follow-ups recorded in .spar/followups.md.
    ///
    /// One agent reads every entry against the current checkout and rules on
    /// it: still there, already fixed, not worth it, or a duplicate. What
    /// survives is filed as an issue and worked like any other, which means
    /// both agents still triage it before anything is implemented. An entry
    /// that was filed or dropped leaves the queue and is kept in
    /// .spar/followups.done.md.
    ///
    /// Takes no numbers: an entry has no number a person could type. --limit
    /// caps how many are taken, and --min-number does nothing here.
    Followup {
        #[command(flatten)]
        common: Common,
        #[command(flatten)]
        loop_flags: LoopFlags,
        #[command(flatten)]
        triage_flags: TriageFlags,
        /// Read this instead of .spar/followups.md.
        #[arg(long, value_name = "PATH")]
        file: Option<PathBuf>,
        /// Print the verdicts and stop. Nothing is filed and no file is touched.
        #[arg(long)]
        screen_only: bool,
        /// File the issues and stop, leaving them for a later `spar run`.
        #[arg(long, conflicts_with = "screen_only")]
        file_only: bool,
        /// Where to write the triage plan.
        #[arg(long, default_value = "plan.json")]
        plan_out: PathBuf,
        /// Work in the main checkout instead of an isolated worktree per issue.
        #[arg(long)]
        no_worktrees: bool,
    },

    /// Triage only. Writes the plan and touches nothing else.
    Triage {
        /// Issue numbers. Omit to take every open issue, up to --limit.
        issues: Vec<i64>,
        #[command(flatten)]
        common: Common,
        #[arg(long, default_value = "plan.json")]
        plan_out: PathBuf,
    },

    /// Continue the review loop on existing PRs, including ones spar did not create.
    Resume {
        /// Pull request numbers. Omit to take every open PR, up to --limit.
        prs: Vec<i64>,
        #[command(flatten)]
        common: Common,
        #[command(flatten)]
        loop_flags: LoopFlags,
        /// Which agent reviews next, overriding saved custody after the PR head changed.
        #[arg(long = "next", value_name = "AGENT")]
        next_actor: Option<String>,
    },

    /// Answer the comments on a pull request, and act on the ones worth acting on.
    ///
    /// Reads every comment somebody else left that has not been answered. Both
    /// agents judge each one. A change they both agree is right and belongs
    /// here is made, pushed, answered in its own thread, and the thread marked
    /// resolved. One they both judge wrong gets the reason and the thread is
    /// left open for you. One they disagree about is parked.
    Checkin {
        /// Pull request numbers. An issue number resolves to its open PR.
        /// Omit to take every open PR, up to --limit.
        items: Vec<i64>,
        #[command(flatten)]
        common: Common,
        /// Print every reply and every change instead of posting or pushing.
        #[arg(long)]
        dry_run: bool,
        /// Answer in words only. Nothing is committed, pushed, or resolved.
        #[arg(long)]
        reply_only: bool,
        /// Act on a comment from anyone, not only from somebody who can write
        /// to this repository.
        #[arg(long)]
        any_author: bool,
        /// Answer comments spar already answered, ignoring what it recorded.
        #[arg(long)]
        again: bool,
        /// Leave worktrees in place afterwards, for inspection.
        #[arg(long)]
        keep_worktrees: bool,
    },

    /// Answer what an issue asks of you by name, and leave the rest to you.
    ///
    /// Finds the places on the issue, its body and its comments, that mention
    /// you and have not been answered. One agent drafts an answer to each
    /// question put to you, with the code open; the other checks every one. A
    /// question of fact both agree on is answered in one comment, which
    /// mentions nobody. Anything that asks you to decide, commit, or give a
    /// view is never answered for you: it is listed, with what was found, in
    /// .spar/answers/issue-N.md. A mention is judged once.
    Answer {
        /// Issue numbers. Omit to take the open issues that mention you, up to
        /// --limit.
        items: Vec<i64>,
        #[command(flatten)]
        common: Common,
        /// Print the answer instead of posting it, and save it for `spar post`.
        #[arg(long)]
        dry_run: bool,
        /// Judge mentions spar already judged, ignoring what it recorded.
        #[arg(long)]
        again: bool,
    },

    /// Review pull requests without changing them, including from a fork.
    ///
    /// Both agents review independently, then rule on each other's findings,
    /// then answer the objections. Nothing is committed, pushed, or merged.
    /// With --merged it reviews pull requests that already merged, and what
    /// is still wrong becomes follow-ups rather than a comment.
    Review {
        /// Pull request numbers. An issue number resolves to its open PR.
        /// Omit to take every open PR, up to --limit, or with --merged the
        /// most recently merged that were not reviewed that way yet.
        items: Vec<i64>,
        #[command(flatten)]
        common: Common,
        /// Print the review instead of posting it. With --merged, print what
        /// would be recorded and save it for `spar followup --file`.
        #[arg(long)]
        dry_run: bool,
        /// Review pull requests that have already merged. Each is read against
        /// its base branch as it is now, so only what is still wrong counts,
        /// and that is recorded the way `followups` says: an issue, a note in
        /// .spar/followups.md, or nothing. Nothing is posted on the pull
        /// request.
        #[arg(long, conflicts_with_all = ["verdict", "recheck"])]
        merged: bool,
        /// Adjudication passes. 1 is two independent reviews with no
        /// cross-checking, 2 adds it, 3 adds a rebuttal on what they dispute.
        #[arg(long)]
        max_rounds: Option<u32>,
        /// Submit a formal review instead of a comment: approve when nothing
        /// blocks, request changes when a blocking finding stands. The verdict
        /// is derived from the findings, never asked of a model.
        #[arg(long)]
        verdict: bool,
        /// Take a second look instead of a first: rule on the findings the
        /// last review recorded, review only what landed since, and submit a
        /// verdict. A pull request with no posted review on record gets a
        /// first look.
        #[arg(long)]
        recheck: bool,
    },

    /// Brainstorm novel ways to reach a goal, by pairing pieces that exist.
    ///
    /// The premise is that the parts of an answer usually exist already and
    /// have not been put together. Both agents take inventory of what exists
    /// and propose independently, then each builds on or challenges what only
    /// the other proposed, then what was challenged is defended or withdrawn
    /// and both rank what is left. The session is written to a local file.
    /// With no subject, the agents read the repository and brainstorm for it.
    ///
    /// Takes words, not numbers. --limit, --min-number, and --base do nothing
    /// here.
    Brainstorm {
        /// The subject, in as many words as it takes. Omit to brainstorm the
        /// repository itself.
        topic: Vec<String>,
        #[command(flatten)]
        common: Common,
        /// Rounds. 1 is two independent proposals with nothing cross-checked,
        /// 2 adds the ranking, 3 puts a round of building and challenging
        /// between them, and more adds further rounds of that.
        #[arg(long)]
        max_rounds: Option<u32>,
        /// How many ideas to keep. The rest are listed with why they went.
        #[arg(long, default_value_t = 5, value_name = "N")]
        ideas: usize,
        /// Write the session here instead of under .spar/brainstorms/.
        #[arg(long, value_name = "PATH")]
        out: Option<PathBuf>,
        /// File each kept idea as an issue, or add it to one that covers it.
        #[arg(long)]
        file_issues: bool,
        /// File the ideas in a saved session instead of running one. Edit the
        /// file first; what is filed is what it says.
        #[arg(
            long,
            value_name = "PATH",
            requires = "file_issues",
            conflicts_with = "out"
        )]
        from: Option<PathBuf>,
    },

    /// Break an issue or a pull request into smaller ones.
    ///
    /// One agent proposes the parts with the code open, the other rules on the
    /// proposal: accept, reject, or accept with named parts struck.
    /// Disagreement resolves toward not splitting.
    ///
    /// An issue's parts are filed as issues and the parent is rewritten into a
    /// checklist that points at them. A pull request's parts each get their own
    /// branch and their own pull request, and the original is left open and
    /// otherwise untouched: split branches use create-only pushes, and the
    /// parent is never closed or rebased. A pull request from a fork is proposed
    /// in a comment rather than split.
    ///
    /// It decomposes and stops. Nothing is triaged, implemented, or merged. Run
    /// the reported child numbers next, or enable `decompose_trackers` and run
    /// the issue parent.
    Split {
        /// Issue or pull request numbers. Omit to go through every open issue
        /// and every open pull request, and split what is worth splitting.
        items: Vec<i64>,
        #[command(flatten)]
        common: Common,
        /// Print the proposal and write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Start a separate split even when one is recorded or retained. Does
        /// not resume retained branches.
        #[arg(long)]
        again: bool,
    },

    /// Watch the repository and act on what happens, spending nothing while
    /// it waits.
    ///
    /// Polls GitHub through gh for activity on pull requests spar has
    /// reviewed, for pull requests assigned to you or awaiting your review,
    /// for issues assigned to you, and for mentions of you. A reviewed pull
    /// request gets a second look and a verdict when your review is requested
    /// again or you are mentioned on it, never for a push or a comment alone;
    /// a new one gets a review; a comment on a pull request you wrote gets
    /// `spar checkin`; an issue assigned to you gets `spar run`; a mention of
    /// you on an issue gets `spar answer`. Waiting costs no agent calls: only
    /// a review, a second look, a check-in, a run, or an answer does.
    ///
    /// With numbers, watches only those issues and pull requests and exits
    /// once every one is closed. Ctrl-C stops it after the call in flight is
    /// stopped; a second Ctrl-C stops it at once.
    Listen {
        /// Issue or pull request numbers to watch. Omit to watch the whole
        /// repository.
        items: Vec<i64>,
        #[command(flatten)]
        common: Common,
        /// Poll once, act on what is due, and exit. For cron.
        #[arg(long)]
        once: bool,
        /// Log every event and the action it would trigger, and trigger
        /// nothing.
        #[arg(long)]
        dry_run: bool,
        /// How far back to look on the first run: 30m, 2h, 1d. Later runs
        /// resume where they stopped.
        #[arg(long, value_name = "DURATION")]
        since: Option<String>,
    },

    /// Post a review a dry run produced, without running the agents again.
    ///
    /// `spar review <pr> --dry-run` saves what it produced. Read it, edit the
    /// file if you like, then post exactly that.
    Post {
        /// Pull request numbers whose saved review should be posted.
        #[arg(required = true)]
        prs: Vec<i64>,
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        #[arg(long)]
        config: Option<PathBuf>,
        /// Post this file instead of the saved review.
        #[arg(long, value_name = "PATH")]
        file: Option<PathBuf>,
        /// Print what would be posted and stop.
        #[arg(long)]
        dry_run: bool,
    },

    /// Detect installed agent CLIs and write a spar.toml.
    ///
    /// On an existing config, `--update` appends any settings it does not
    /// mention, which is how to pick up options added by a newer release.
    Init {
        #[arg(long, default_value = "spar.toml")]
        out: PathBuf,
        /// Pick two installed presets in order, e.g. --agents gemini codex.
        /// The first one writes the initial implementation.
        #[arg(long, num_args = 2, value_names = ["FIRST", "SECOND"], conflicts_with = "update")]
        agents: Vec<String>,
        /// Overwrite an existing config.
        #[arg(long)]
        force: bool,
        /// Append settings the existing config does not mention, as comments.
        /// Nothing already in the file is changed.
        #[arg(long, conflicts_with = "force")]
        update: bool,
    },

    /// Remove worktrees, branches, and state whose PR is merged or closed.
    Clean {
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        #[arg(long)]
        config: Option<PathBuf>,
        /// Remove every local worktree and local branch spar recorded, even for
        /// open PRs.
        #[arg(long)]
        all: bool,
        /// Also delete state comments left on finished PRs.
        #[arg(long)]
        pr_state: bool,
    },

    /// Check prerequisites and resolve each configured agent.
    Doctor {
        #[arg(long)]
        config: Option<PathBuf>,
    },

    /// Read a commit message on stdin and write the scrubbed version to stdout.
    ///
    /// Used by `git filter-branch`, not by people.
    #[command(hide = true)]
    ScrubFilter,
}

#[derive(Args, Debug, Clone)]
pub struct Common {
    /// Path to the git repository.
    #[arg(long, default_value = ".")]
    pub repo: PathBuf,
    /// Path to spar.toml.
    #[arg(long)]
    pub config: Option<PathBuf>,
    /// Base branch. Defaults to whatever origin/HEAD points at.
    #[arg(long)]
    pub base: Option<String>,
    /// Which agent implements first. A key from the `[agents]` table.
    #[arg(long)]
    pub first: Option<String>,
    /// Cap on open items of each kind when none are named. Bare `split` may take
    /// this many issues and this many pull requests.
    #[arg(long, default_value_t = 20)]
    pub limit: usize,
    /// Ignore issues and pull requests numbered below this when picking for
    /// itself. A number you name explicitly is always honoured.
    #[arg(long, value_name = "N")]
    pub min_number: Option<i64>,
    /// Extra instructions for both agents, for this run only. Added to any
    /// already in the config rather than replacing them.
    #[arg(long, value_name = "TEXT")]
    pub instructions: Option<String>,
}

#[derive(Args, Debug, Clone)]
pub struct LoopFlags {
    /// Review rounds this run may spend asking for changes. A closing pass,
    /// when needed, is not one of them. Resuming grants a fresh budget.
    #[arg(long)]
    pub max_rounds: Option<u32>,
    /// Merge when no blocking findings remain. Off by default, deliberately.
    #[arg(long)]
    pub auto_merge: bool,
    /// Leave worktrees in place after a run, for inspection.
    #[arg(long)]
    pub keep_worktrees: bool,
    /// Waves of newly filed follow-ups to fold back into this run instead of
    /// leaving them for the next one. Each wave is triaged like any issue.
    #[arg(long, value_name = "N")]
    pub absorb: Option<u32>,
}

/// Only `run` triages, so only `run` can decline an issue. Offering these on
/// `resume` would accept a flag that does nothing.
#[derive(Args, Debug, Clone)]
pub struct TriageFlags {
    /// Close an issue both agents declined, after posting the reasoning.
    #[arg(long, conflicts_with = "no_close_skipped")]
    pub close_skipped: bool,
    /// Comment on a declined issue but leave it open.
    #[arg(long)]
    pub no_close_skipped: bool,
    /// Ask again about issues a previous run's triage disagreed on.
    ///
    /// A disagreement is parked for a person to decide. Without this it is not
    /// re-triaged, because asking two agents the same question again costs two
    /// calls per run and very likely gets the same answer.
    #[arg(long)]
    pub retriage: bool,
}

// ---------------------------------------------------------------------------
// Entry
// ---------------------------------------------------------------------------

pub fn main() -> i32 {
    let cli = Cli::parse();
    logging::init_color();
    logging::set_quiet(cli.quiet);

    match dispatch(cli) {
        Ok(code) => code,
        Err(e) => {
            logging::error(e.to_string());
            2
        }
    }
}

fn dispatch(cli: Cli) -> Result<i32> {
    match cli.command {
        Command::ScrubFilter => cmd_scrub_filter(),
        Command::Doctor { config } => cmd_doctor(config.as_deref()),
        Command::Review {
            items,
            common,
            dry_run,
            merged,
            max_rounds,
            verdict,
            recheck,
        } => {
            let overrides = Overrides {
                max_rounds,
                ..Overrides::default()
            };
            let (cfg, repo, agents) = prepare(&common, Some(overrides))?;
            if merged {
                return cmd_review_merged(&agents, &cfg, &repo, items, common.limit, dry_run);
            }
            let numbers = if items.is_empty() {
                let found = repo.list_open_prs(common.limit, cfg.loop_cfg.min_number)?;
                if found.is_empty() {
                    log!("no open PRs");
                    return Ok(0);
                }
                log!("no PRs given, reviewing {} open", found.len());
                found
            } else {
                items
            };
            let sorted = classify(&repo, &numbers)?;
            let mut targets = sorted.prs;
            let mut results = Vec::new();
            let mut unresolved = Vec::new();
            for number in sorted.issues {
                let failed = match repo.try_open_pr_for_issue(number, cfg.base_branch()) {
                    Ok(OpenPr::Found(pr)) => {
                        log!("#{number} is an issue; reviewing its open PR {}", pr.url);
                        targets.push(pr.number);
                        continue;
                    }
                    Ok(OpenPr::None) => {
                        logwarn!("#{number} is an issue with no open pull request to review");
                        continue;
                    }
                    Ok(OpenPr::Unavailable) => {
                        "could not tell whether a pull request is open for it".to_string()
                    }
                    Err(e) => e.to_string(),
                };
                results.push(not_reviewed(number, format!("#{number}"), failed));
                unresolved.push(number);
            }
            for number in targets {
                // A pull request that also closes an unresolved issue would be
                // reviewed against another issue's requirements, and a verdict
                // on those can satisfy a merge gate for the one asked about.
                // That holds for one found through another named issue as much
                // as for one named outright. Read right before its review, not
                // once for the batch, so a link added while earlier reviews ran
                // is still seen.
                let held = issues_covered_by(&repo, &unresolved, &[number])
                    .map(|covered| named_issues_on(number, &unresolved, &covered));
                let why = match held {
                    Ok(held) if held.is_empty() => None,
                    Ok(held) => Some(format!(
                        "not reviewed: the pull request lookup failed for {}, which it closes",
                        held.iter()
                            .map(|n| format!("#{n}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )),
                    Err(e) => Some(format!(
                        "not reviewed: could not read which issues it closes: {e}"
                    )),
                };
                if let Some(why) = why {
                    results.push(not_reviewed(number, format!("PR #{number}"), why));
                    continue;
                }
                results.push(if recheck {
                    let mode = review_only::RecheckMode {
                        dry_run,
                        requested: false,
                        verdict_on_fallback: verdict,
                    };
                    review_only::recheck_pr(&agents, &cfg, &repo, number, mode)
                } else {
                    let opts = review_only::ReviewOpts { dry_run, verdict };
                    review_only::review_pr(&agents, &cfg, &repo, number, opts, None)
                });
            }
            if results.is_empty() {
                return Ok(0);
            }
            Ok(report(&results, &cfg, &repo))
        }

        Command::Listen {
            items,
            common,
            once,
            dry_run,
            since,
        } => {
            // A bad duration fails before a config is read or a repo opened.
            let since = since.as_deref().map(listen::parse_duration).transpose()?;
            let (cfg, repo, agents) = prepare(&common, None)?;
            listen::run(
                &agents,
                &cfg,
                &repo,
                listen::Opts {
                    items,
                    once,
                    dry_run,
                    since,
                },
            )
        }

        Command::Brainstorm {
            topic,
            common,
            max_rounds,
            ideas,
            out,
            file_issues,
            from,
        } => cmd_brainstorm(
            topic,
            &common,
            max_rounds,
            ideas,
            out,
            file_issues,
            from.as_deref(),
        ),

        Command::Checkin {
            items,
            common,
            dry_run,
            reply_only,
            any_author,
            again,
            keep_worktrees,
        } => {
            let overrides = Overrides {
                keep_worktrees: keep_worktrees.then_some(true),
                ..Overrides::default()
            };
            let (cfg, repo, agents) = prepare(&common, Some(overrides))?;
            let mode = checkin::Mode {
                dry_run,
                reply_only,
                trust: if any_author {
                    crate::config::Trust::Anyone
                } else {
                    cfg.loop_cfg.checkin_trust
                },
                again,
                resolve: cfg.loop_cfg.checkin_resolve,
                posts: checkin::posts(&cfg),
                auto: false,
            };
            let numbers = if items.is_empty() {
                let found = repo.list_open_prs(common.limit, cfg.loop_cfg.min_number)?;
                if found.is_empty() {
                    log!("no open PRs");
                    return Ok(0);
                }
                log!(
                    "no PRs given, checking in on {} open: {}",
                    found.len(),
                    found
                        .iter()
                        .map(|n| format!("#{n}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                found
            } else {
                items
            };
            let sorted = classify(&repo, &numbers)?;
            let mut results = Vec::new();
            for number in sorted.prs {
                results.push(checkin::checkin_pr(&agents, &cfg, &repo, number, &mode));
            }
            // A change request left on the issue is exactly what this exists to
            // catch, and when the issue has work open there is a branch to act
            // on, so route to it rather than refusing.
            for number in sorted.issues {
                match repo
                    .try_open_pr_for_issue(number, cfg.base_branch())
                    .map(OpenPr::into_pr)
                {
                    Ok(Some(pr)) => {
                        log!(
                            "#{number} is an issue; checking in on its open PR {}",
                            pr.url
                        );
                        results.push(checkin::checkin_pr(&agents, &cfg, &repo, pr.number, &mode));
                    }
                    Ok(None) => {
                        results.push(checkin::checkin_issue(&agents, &cfg, &repo, number, &mode))
                    }
                    // Answering the issue instead would be answering on the
                    // wrong thing when a pull request is what could not be
                    // seen, and this command's replies are visible to
                    // everybody reading it.
                    Err(e) => results.push(checkin::failed(number, format!("#{number}"), e)),
                }
            }
            if results.is_empty() {
                return Ok(0);
            }
            Ok(report(&results, &cfg, &repo))
        }

        Command::Answer {
            items,
            common,
            dry_run,
            again,
        } => cmd_answer(&common, items, dry_run, again),

        Command::Split {
            items,
            common,
            dry_run,
            again,
        } => {
            let (cfg, repo, agents) = prepare(&common, None)?;
            let mode = split::Mode { dry_run, again };
            let picked = if items.is_empty() {
                pick_for_split(&agents, &cfg, &repo, common.limit, &mode)?
            } else {
                let sorted = classify(&repo, &items)?;
                let mut out: Vec<(i64, ItemKind)> = sorted
                    .issues
                    .iter()
                    .map(|n| (*n, ItemKind::Issue))
                    .collect();
                out.extend(sorted.prs.iter().map(|n| (*n, ItemKind::Pr)));
                out
            };

            let mut results = Vec::new();
            let mut seen: BTreeSet<i64> = BTreeSet::new();
            for (number, kind) in picked {
                // An issue whose work is half done produces children describing
                // work that already exists on a branch, so it routes to the
                // branch instead, the way `checkin` and `review` already do.
                let target = match kind {
                    ItemKind::Pr => Some(number),
                    ItemKind::Issue => {
                        match repo.try_open_pr_for_issue(number, cfg.base_branch()) {
                            Ok(found) => found.into_pr().map(|pr| {
                                log!("#{number} is an issue; splitting its open PR {}", pr.url);
                                pr.number
                            }),
                            Err(e) => {
                                logwarn!("#{number}: {e}");
                                continue;
                            }
                        }
                    }
                };
                // An issue and the pull request it routes to can both be named,
                // and the queue can hold both. Splitting one pull request twice
                // makes two sets of branches and pull requests out of it, which
                // `--again` would not stop.
                if !seen.insert(target.unwrap_or(number)) {
                    logdim!("#{number} was already covered by this run, skipping it");
                    continue;
                }
                results.push(match target {
                    Some(pr) => split::split_pr(&agents, &cfg, &repo, pr, &mode),
                    None => split::split_issue(&agents, &cfg, &repo, number, &mode),
                });
            }
            if results.is_empty() {
                return Ok(0);
            }
            Ok(report(&results, &cfg, &repo))
        }

        Command::Post {
            prs,
            repo: repo_path,
            config,
            file,
            dry_run,
        } => cmd_post(
            &prs,
            &repo_path,
            config.as_deref(),
            file.as_deref(),
            dry_run,
        ),

        Command::Init {
            out,
            agents,
            force,
            update,
        } => {
            if update {
                cmd_init_update(&out)
            } else {
                cmd_init(&out, force, &agents)
            }
        }
        Command::Clean {
            repo,
            config,
            all,
            pr_state,
        } => cmd_clean(&repo, config.as_deref(), all, pr_state),
        Command::Triage {
            issues,
            common,
            plan_out,
        } => {
            let (cfg, repo, agents) = prepare(&common, None)?;
            let numbers = pick_issues(&repo, issues, common.limit, cfg.loop_cfg.min_number)?;
            if numbers.is_empty() {
                return Ok(0);
            }
            let sorted = classify(&repo, &numbers)?;
            for number in &sorted.prs {
                log!("#{number} is a pull request, nothing to triage");
            }
            if sorted.issues.is_empty() {
                log!("no issues to triage");
                return Ok(0);
            }
            let issues = repo.fetch_issues(&sorted.issues)?;
            // Deliberately no act_on_plan here. `triage` is the command you
            // reach for to look before leaping, and a preview that comments on
            // and closes issues is a trap.
            let plan = make_plan(&agents, &cfg, &repo, &issues, &plan_out)?;
            // A preview that files issues and rewrites somebody's issue body is
            // that same trap, so this prints the decomposition and writes none
            // of it. It is where the first few real trackers should be checked.
            if cfg.loop_cfg.decompose_trackers {
                for item in plan.skipped.iter().filter(|i| i.tracker) {
                    tracker::preview(&cfg, &repo, item.issue);
                }
            }
            Ok(0)
        }
        Command::Run {
            issues,
            common,
            loop_flags,
            triage_flags,
            plan_out,
            no_worktrees,
        } => {
            let overrides = Overrides::for_working(&loop_flags, &triage_flags, no_worktrees);
            let (cfg, repo, agents) = prepare(&common, Some(overrides))?;
            let numbers = pick_issues(&repo, issues, common.limit, cfg.loop_cfg.min_number)?;
            if numbers.is_empty() {
                return Ok(0);
            }
            run_targets(
                &agents,
                &cfg,
                &repo,
                &numbers,
                &plan_out,
                triage_flags.retriage,
            )
        }
        Command::Code {
            prompt,
            common,
            loop_flags,
            triage_flags,
            dry_run,
            file_only,
            plan_out,
            no_worktrees,
        } => {
            let prompt = prompt.join(" ");
            code::validate_prompt(&prompt)?;
            let overrides = Overrides::for_working(&loop_flags, &triage_flags, no_worktrees);
            let (cfg, repo, agents) = prepare(&common, Some(overrides))?;
            let draft = code::draft(&agents, &cfg, &repo, &prompt)?;
            if dry_run {
                println!("# {}\n\n{}", draft.title, draft.body);
                return Ok(0);
            }
            let url = repo.create_issue(&draft.title, &draft.body)?;
            // Keep the recovery target visible even with --quiet, before any
            // triage or implementation call can fail.
            println!("issue: {url}");
            let number = review::filed_issue_number(&url)
                .ok_or_else(|| spar_err!("could not read the issue number from {url}"))?;
            println!("continue this issue later with: spar run {number}");
            if file_only {
                return Ok(report_writes(&repo));
            }
            run_targets(
                &agents,
                &cfg,
                &repo,
                &[number],
                &plan_out,
                triage_flags.retriage,
            )
        }
        Command::Followup {
            common,
            loop_flags,
            triage_flags,
            file,
            screen_only,
            file_only,
            plan_out,
            no_worktrees,
        } => {
            let overrides = Overrides::for_working(&loop_flags, &triage_flags, no_worktrees);
            let (cfg, repo, agents) = prepare(&common, Some(overrides))?;
            let path = file.unwrap_or_else(|| repo.followups_path());
            let mode = match (screen_only, file_only) {
                (true, _) => followups::Mode::ScreenOnly,
                (_, true) => followups::Mode::FileOnly,
                _ => followups::Mode::Work,
            };
            let outcome = followups::run(&agents, &cfg, &repo, &path, common.limit, mode)?;

            let wave = followups::wave(&outcome);
            if mode != followups::Mode::Work || wave.is_empty() {
                return Ok(report_writes(&repo));
            }
            let mut results = Vec::new();
            let mut stopped = Vec::new();
            let mut parked = Vec::new();
            let mut progress = Progress::new(0);
            work_issues(
                &agents,
                &cfg,
                &repo,
                wave,
                &plan_out,
                &mut results,
                &mut stopped,
                &mut parked,
                &mut progress,
                triage_flags.retriage,
            )?;
            if results.is_empty() {
                // Nothing was worked, so the table would be an empty banner.
                // What was parked or stopped still has to reach the person.
                log!("nothing scheduled");
                for line in parked.iter().chain(stopped.iter()) {
                    println!("{line}");
                }
                return Ok(report_writes(&repo).max(i32::from(!stopped.is_empty())));
            }
            Ok(report_with(&results, &cfg, &repo, &stopped, &parked))
        }

        Command::Resume {
            prs,
            common,
            loop_flags,
            next_actor,
        } => {
            let (cfg, repo, agents) = prepare(&common, Some(Overrides::from(&loop_flags)))?;
            if let Some(name) = &next_actor {
                if !cfg.has_agent(name) {
                    bail!("--next must be one of: {}", cfg.agent_names().join(", "));
                }
            }
            let numbers = if prs.is_empty() {
                let found = repo.list_open_prs(common.limit, cfg.loop_cfg.min_number)?;
                if found.is_empty() {
                    log!("no open PRs");
                    return Ok(0);
                }
                log!(
                    "no PRs given, taking {} open: {}",
                    found.len(),
                    found
                        .iter()
                        .map(|n| format!("#{n}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                found
            } else {
                prs
            };
            let sorted = classify(&repo, &numbers)?;
            let covered = issues_covered_by(&repo, &sorted.issues, &sorted.prs)?;
            let mut results = Vec::new();
            for number in &sorted.prs {
                for issue in named_issues_on(*number, &sorted.issues, &covered) {
                    log!(
                        "#{issue} is what PR #{number} closes, and both were given, so it is \
                         continued there once"
                    );
                }
                results.push(resume_named_pr(
                    &agents,
                    &cfg,
                    &repo,
                    *number,
                    &sorted.issues,
                    &covered,
                    next_actor.as_deref(),
                ));
            }
            // An issue number handed to `resume` is not a mistake worth
            // refusing over. If work is already open for it, continue that.
            for number in issues_not_on_named_prs(&sorted.issues, &covered) {
                match repo
                    .try_open_pr_for_issue(number, cfg.base_branch())
                    .map(OpenPr::into_pr)
                {
                    Ok(Some(pr)) => {
                        log!("#{number} is an issue; continuing its open PR {}", pr.url);
                        // The pull request can close other issues too, and
                        // this is the one asked for. Without it, review would
                        // fall back to another closing issue's checklist and
                        // could merge against that, so stop here instead.
                        match repo.read_issue(number) {
                            Ok(issue) => results.push(review::resume_pr(
                                &agents,
                                &cfg,
                                &repo,
                                pr.number,
                                Some(&issue),
                                next_actor.as_deref(),
                            )),
                            Err(e) => results.push(unreadable_issue(number, pr.number, &e)),
                        }
                    }
                    Ok(None) => logwarn!(
                        "#{number} is an issue with no open pull request. Use `spar run {number}` \
                         to implement it."
                    ),
                    Err(e) => logwarn!("#{number}: {e}"),
                }
            }
            if results.is_empty() {
                return Ok(0);
            }
            Ok(report(&results, &cfg, &repo))
        }
    }
}

// ---------------------------------------------------------------------------
// Shared setup
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
struct Overrides {
    max_rounds: Option<u32>,
    auto_merge: Option<bool>,
    keep_worktrees: Option<bool>,
    worktrees: Option<bool>,
    close_skipped: Option<bool>,
    absorb: Option<u32>,
}

impl From<&LoopFlags> for Overrides {
    fn from(flags: &LoopFlags) -> Self {
        Self {
            max_rounds: flags.max_rounds,
            auto_merge: flags.auto_merge.then_some(true),
            keep_worktrees: flags.keep_worktrees.then_some(true),
            worktrees: None,
            close_skipped: None,
            absorb: flags.absorb,
        }
    }
}

/// The existing `run` path, also used after `code` files an issue.
fn run_targets(
    agents: &[Agent],
    cfg: &Config,
    repo: &Repo,
    numbers: &[i64],
    plan_out: &Path,
    retriage: bool,
) -> Result<i32> {
    let sorted = classify(repo, numbers)?;
    let mut results = Vec::new();
    let mut stopped = Vec::new();
    let mut parked = Vec::new();
    let mut progress = Progress::new(sorted.prs.len());

    // Work already on a pull request is finished before any new work
    // starts. These ran last, behind every named issue's full implement
    // and review loop, so naming the pull request a previous run had
    // opened looked exactly like spar refusing to touch it. They do not
    // depend on triage either, so there is nothing to wait for.
    let mut issues = sorted.issues.clone();
    if !sorted.prs.is_empty() {
        log!(
            "continuing {} pull request(s) before starting new work: {}",
            sorted.prs.len(),
            self::numbers(&sorted.prs)
        );
        let covered = issues_covered_by(repo, &issues, &sorted.prs)?;
        for pr in &sorted.prs {
            for issue in named_issues_on(*pr, &issues, &covered) {
                log!(
                    "#{issue} is what PR #{pr} closes, and both were given, so it is \
                     continued there rather than implemented again"
                );
            }
        }
        for number in &sorted.prs {
            let run = resume_named_pr(agents, cfg, repo, *number, &issues, &covered, None);
            progress.finished(&run);
            results.push(run);
        }
        issues = issues_not_on_named_prs(&issues, &covered);
    }

    if let Err(e) = work_issues(
        agents,
        cfg,
        repo,
        issues,
        plan_out,
        &mut results,
        &mut stopped,
        &mut parked,
        &mut progress,
        retriage,
    ) {
        // A pull request that already finished is not thrown away
        // because the issue queue stopped afterwards.
        if results.is_empty() {
            return Err(e);
        }
        stopped.push(format!("the issue queue stopped: {e}"));
    }

    if results.is_empty() {
        // Nothing was worked, so the table would be an empty banner.
        // What was parked or stopped still has to reach the person.
        log!("nothing scheduled");
        for line in parked.iter().chain(stopped.iter()) {
            println!("{line}");
        }
        return Ok(report_writes(repo).max(i32::from(!stopped.is_empty())));
    }
    Ok(report_with(&results, cfg, repo, &stopped, &parked))
}

/// `spar run N` on one issue, as `spar listen` starts it on an issue assigned
/// to the viewer: the same triage, the same loop, and a pull request already
/// open for it continued rather than implemented again, under the same config,
/// since `spar run` with no flags overrides nothing. Only the report differs.
/// The listener prints one outcome per dispatch, so whatever else the run did
/// goes in that outcome's notes.
pub(crate) fn run_issue(agents: &[Agent], cfg: &Config, repo: &Repo, number: i64) -> IssueRun {
    let mut results = Vec::new();
    let mut stopped = Vec::new();
    let mut parked = Vec::new();
    let mut progress = Progress::new(0);
    let worked = work_issues(
        agents,
        cfg,
        repo,
        vec![number],
        Path::new("plan.json"),
        &mut results,
        &mut stopped,
        &mut parked,
        &mut progress,
        false,
    );
    // An issue whose pull request was continued comes back under the pull
    // request's number, so the first result stands in when none has the
    // issue's own.
    let mut run = match results.iter().position(|r| r.issue == number) {
        Some(i) => results.remove(i),
        None if !results.is_empty() => results.remove(0),
        None => {
            let mut nothing = IssueRun::new(number, format!("#{number}"));
            // Nothing ran. A failure is tried again later, and a triage that
            // parked or skipped it is waiting on a person.
            nothing.status = if worked.is_err() || !stopped.is_empty() {
                Status::Error
            } else {
                Status::Pending
            };
            nothing
        }
    };
    let mut notes: Vec<String> = parked.into_iter().chain(stopped).collect();
    if let Err(e) = worked {
        notes.push(format!("the issue queue stopped: {e}"));
    }
    for other in &results {
        notes.push(format!(
            "also worked #{}: {}{}",
            other.issue,
            other.status,
            other
                .pr
                .as_deref()
                .map(|url| format!(" {url}"))
                .unwrap_or_default()
        ));
    }
    run.notes.extend(notes);
    run
}

impl Overrides {
    /// What `run`, `code`, and `followup` share past the loop flags: all triage,
    /// can decline, and work issues in a worktree apiece.
    fn for_working(loop_flags: &LoopFlags, triage: &TriageFlags, no_worktrees: bool) -> Self {
        let mut over = Overrides::from(loop_flags);
        over.worktrees = if no_worktrees { Some(false) } else { None };
        over.close_skipped = match (triage.close_skipped, triage.no_close_skipped) {
            (true, _) => Some(true),
            (_, true) => Some(false),
            _ => None,
        };
        over
    }
}

/// Triage a set of issues, work them in dependency order, and fold each wave of
/// newly filed follow-ups back in as the absorb budget allows.
///
/// Shared by `run`, `code`, and `followup`. The first wave differs:
/// `run` takes it from the tracker, `followup` from the issues it
/// just filed out of the local queue, and `code` from a prompt. The rest is
/// the same pipeline, and it has to stay the same. An issue spar filed for itself gets
/// no easier a ride through triage than one a person opened, which is the whole
/// reason the screening pass is one agent and this is two.
#[allow(clippy::too_many_arguments)]
fn work_issues(
    agents: &[Agent],
    cfg: &Config,
    repo: &Repo,
    first_wave: Vec<i64>,
    plan_out: &Path,
    results: &mut Vec<IssueRun>,
    stopped: &mut Vec<String>,
    parked: &mut Vec<String>,
    progress: &mut Progress,
    retriage: bool,
) -> Result<()> {
    // Issues a previous run's triage disagreed about. They are waiting on a
    // person, and asking the pair again costs two calls and gets the same
    // answer, so they are left alone until somebody says otherwise.
    let waiting = repo.read_contested();
    if retriage && !waiting.is_empty() {
        repo.forget_contested(&waiting.keys().copied().collect::<Vec<_>>());
    }
    let mut handled: BTreeSet<i64> = BTreeSet::new();
    // Issues whose work is on the base branch by the time the next one is
    // built. Only a merge puts it there, which is why `auto_merge = false`,
    // the default, means a dependent waits for a person.
    let mut landed: BTreeSet<i64> = BTreeSet::new();
    let mut leftover: BTreeSet<i64> = BTreeSet::new();
    // How many issues this run has actually implemented, which is what the
    // alternating first implementor policy counts. Across waves, so a
    // follow-up wave keeps swapping rather than restarting on the same agent.
    let mut worked = 0usize;
    let mut queue: VecDeque<Wave> = VecDeque::from([Wave::first(first_wave)]);
    let mut plans_written = 0usize;

    // The first wave is what was asked for. A wave of follow-ups the previous
    // one filed is folded back in as the absorb budget allows, and a wave of
    // children extracted from a tracker's checklist joins the same run because
    // it is named work rather than picked work. Every wave is triaged like
    // anything else, so both agents still have to agree each one is worth
    // doing.
    while let Some(mut wave) = queue.pop_front() {
        wave.numbers.retain(|n| !handled.contains(n));
        if !retriage {
            // One line in the progress log, however many are waiting. Both
            // sides of the disagreement are already in the report at the end,
            // and a decision a person has not made yet does not become more
            // readable for being argued at them twice per run.
            let mut still_waiting: Vec<i64> = Vec::new();
            wave.numbers.retain(|n| {
                let Some(known) = waiting.get(n) else {
                    return true;
                };
                still_waiting.push(*n);
                parked.push(format!(
                    "#{n} contested and parked for you: {}",
                    positions_of(known)
                ));
                false
            });
            if !still_waiting.is_empty() {
                log!(
                    "{} contested on an earlier run and waiting on you. Pass --retriage to ask \
                     again.",
                    numbers(&still_waiting)
                );
            }
        }
        if wave.numbers.is_empty() {
            continue;
        }
        match wave.parent {
            Some(tracker) => log!(
                "working {} item(s) from the checklist in #{tracker}: {}",
                wave.numbers.len(),
                numbers(&wave.numbers)
            ),
            None if wave.absorbed > 0 => log!(
                "absorbing {} newly filed issue(s): {}",
                wave.numbers.len(),
                numbers(&wave.numbers)
            ),
            None => {}
        }
        handled.extend(wave.numbers.iter().copied());

        let fetched = match repo.fetch_issues(&wave.numbers) {
            Ok(fetched) => fetched,
            Err(e) => {
                logdim!("could not read the next wave: {e}");
                stopped.push(format!(
                    "could not read {}, so it was not worked: {e}",
                    numbers(&wave.numbers)
                ));
                continue;
            }
        };
        // Named for the order the plans were written in, so the first is
        // plan.json exactly as before and no two waves overwrite each other.
        let plan_path = if plans_written == 0 {
            plan_out.to_path_buf()
        } else {
            plan_out.with_extension(format!("wave{plans_written}.json"))
        };
        plans_written += 1;
        // A triage failure is one CLI out of quota or refusing, in the cheapest
        // step of the next wave, on a run that may have spent an hour. It ends
        // the waves; it does not throw away the record of what the earlier ones
        // did, which is the only place a person learns what the run made.
        let plan = match make_plan(agents, cfg, repo, &fetched, &plan_path) {
            Ok(plan) => plan,
            Err(e) => {
                logwarn!("triage failed for {}: {e}", numbers(&wave.numbers));
                stopped.push(format!(
                    "triage failed for {}, so it was not worked: {}",
                    numbers(&wave.numbers),
                    first_line(&e.to_string())
                ));
                for later in &queue {
                    stopped.push(format!(
                        "{} was not reached after that failure",
                        numbers(&later.numbers)
                    ));
                }
                queue.clear();
                break;
            }
        };
        let closed = act_on_plan(cfg, repo, &plan, &fetched, stopped, parked);
        repo.remember_contested(&plan.contested);
        for item in &plan.contested {
            parked.push(format!(
                "#{} contested and parked for you: {}",
                item.issue,
                positions(&item.positions, &item.reasons)
            ));
        }
        for item in &plan.skipped {
            let what = if item.tracker {
                "left open as a tracker"
            } else if closed.contains(&item.issue) {
                "commented on and closed"
            } else {
                "commented on and left open"
            };
            parked.push(format!(
                "#{} skipped by both reviewers, {what}: {}",
                item.issue,
                item.reasons
                    .values()
                    .next()
                    .map(|r| first_line(r))
                    .unwrap_or_default()
            ));
        }

        // No recursion: a child that triage calls a tracker in its turn is
        // commented on and held like any other. `file_non_blocking` records
        // what happened the last time this codebase let something multiply.
        if cfg.loop_cfg.decompose_trackers && wave.parent.is_none() {
            for item in plan.skipped.iter().filter(|i| i.tracker) {
                let children = tracker::decompose(cfg, repo, item.issue);
                if !children.is_empty() {
                    queue.push_back(wave.child(item.issue, children));
                }
            }
        }

        progress.add(
            plan.order
                .iter()
                .filter(|item| fetched.iter().any(|i| i.number == item.issue))
                .count(),
        );
        let before = results.len();
        for item in &plan.order {
            let Some(issue) = fetched.iter().find(|i| i.number == item.issue) else {
                continue;
            };
            if let Some(why) = held_back(item, &plan, &landed) {
                log!("#{}: {why}", item.issue);
                let mut held = IssueRun::new(item.issue, item.title.clone());
                held.status = Status::Pending;
                held.notes.push(why);
                progress.finished(&held);
                results.push(held);
                continue;
            }
            let run = review::run_nth_issue(agents, cfg, repo, item, issue, worked);
            worked += 1;
            if run.status == Status::Merged {
                landed.insert(item.issue);
            }
            progress.finished(&run);
            results.push(run);
        }

        // Whatever this wave filed becomes the next one, budget allowing.
        let filed: Vec<i64> = results[before..]
            .iter()
            .flat_map(|r| r.filed.iter())
            .filter_map(|url| review::filed_issue_number(url))
            .filter(|n| !handled.contains(n))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if filed.is_empty() {
            continue;
        }
        match wave.absorbed < cfg.loop_cfg.absorb_new_issues {
            true => queue.push_back(wave.absorb(filed)),
            false => leftover.extend(filed),
        }
    }
    if !leftover.is_empty() && cfg.loop_cfg.absorb_new_issues > 0 {
        log!(
            "{} issue(s) filed in the last wave were left for a later run: {}",
            leftover.len(),
            numbers(&leftover.iter().copied().collect::<Vec<_>>())
        );
    }
    Ok(())
}

/// Both sides of a disagreement on one line, for the report and the log.
fn positions(
    positions: &std::collections::BTreeMap<String, String>,
    reasons: &std::collections::BTreeMap<String, String>,
) -> String {
    if positions.is_empty() {
        return "no positions recorded".to_string();
    }
    positions
        .iter()
        .map(|(name, side)| match reasons.get(name) {
            Some(why) if !why.trim().is_empty() => {
                format!("{name} says {side} ({})", first_line(why))
            }
            _ => format!("{name} says {side}"),
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn positions_of(known: &crate::model::Contested) -> String {
    positions(&known.positions, &known.reasons)
}

/// Why an item is not being worked yet, or `None` to work it.
///
/// Triage collects `depends_on` and `order` sorts by it, and the base was never
/// changed: `run_issue` creates every worktree from `origin/<base>` whatever
/// came before it. With `auto_merge = false`, the default and the recommended
/// setting, a dependency that ends approved is not on the base when the
/// dependent is implemented, and the implementor either fails, re-implements
/// it, or declares the issue not worth doing.
///
/// Holding is the honest answer: the work is not there, and building on a base
/// that lacks it spends a full issue's budget to find that out.
fn held_back(item: &PlanItem, plan: &Plan, landed: &BTreeSet<i64>) -> Option<String> {
    for dep in &item.depends_on {
        if landed.contains(dep) {
            continue;
        }
        if plan.order.iter().any(|other| other.issue == *dep) {
            return Some(format!(
                "held back: #{dep} is in this run and has not merged, so its work is not on the \
                 base this would be built from. Merge #{dep} and run #{} again.",
                item.issue
            ));
        }
        if plan.skipped.iter().any(|s| s.issue == *dep) {
            return Some(format!(
                "held back: #{dep}, which it depends on, was declined by both reviewers"
            ));
        }
        if plan.contested.iter().any(|c| c.issue == *dep) {
            return Some(format!(
                "held back: the reviewers disagree about #{dep}, which it depends on"
            ));
        }
    }
    None
}

/// One pass of the pipeline, and where it came from.
struct Wave {
    numbers: Vec<i64>,
    /// Absorb rounds spent to reach it. A tracker's children inherit their
    /// parent's, because extracting named work is not absorbing a follow-up:
    /// `absorb_new_issues` is off by default, and spending it here would make
    /// `decompose_trackers` silently do nothing.
    absorbed: u32,
    /// The tracker whose checklist this wave came out of.
    parent: Option<i64>,
}

impl Wave {
    fn first(numbers: Vec<i64>) -> Self {
        Self {
            numbers,
            absorbed: 0,
            parent: None,
        }
    }

    fn child(&self, tracker: i64, numbers: Vec<i64>) -> Self {
        Self {
            numbers,
            absorbed: self.absorbed,
            parent: Some(tracker),
        }
    }

    fn absorb(&self, numbers: Vec<i64>) -> Self {
        Self {
            numbers,
            absorbed: self.absorbed + 1,
            parent: None,
        }
    }
}

fn numbers(items: &[i64]) -> String {
    items
        .iter()
        .map(|n| format!("#{n}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn prepare(common: &Common, overrides: Option<Overrides>) -> Result<(Config, Repo, Vec<Agent>)> {
    let mut cfg = config::load(common.config.as_deref())?;

    if let Some(first) = &common.first {
        if !cfg.has_agent(first) {
            bail!("--first must be one of: {}", cfg.agent_names().join(", "));
        }
        cfg.first_implementor = first.clone();
    }
    if let Some(base) = &common.base {
        cfg.loop_cfg.base_branch = base.clone();
    }
    if let Some(min) = common.min_number {
        cfg.loop_cfg.min_number = min;
    }
    // Added to the config's, not in place of them. One is what this repository
    // always wants and the other is what today wants, and a flag that silenced
    // the standing set would be a trap: you would notice it the run after.
    if let Some(extra) = common.instructions.as_deref().map(str::trim) {
        if !extra.is_empty() {
            let standing = cfg.loop_cfg.instructions.trim();
            cfg.loop_cfg.instructions = if standing.is_empty() {
                extra.to_string()
            } else {
                format!("{standing}\n{extra}")
            };
        }
    }
    if let Some(over) = overrides {
        if let Some(v) = over.max_rounds {
            if v == 0 {
                bail!("--max-rounds must be at least 1");
            }
            cfg.loop_cfg.max_rounds = v;
        }
        if let Some(v) = over.auto_merge {
            cfg.loop_cfg.auto_merge = v;
        }
        if let Some(v) = over.keep_worktrees {
            cfg.loop_cfg.keep_worktrees = v;
        }
        if let Some(v) = over.worktrees {
            cfg.loop_cfg.worktrees = v;
        }
        if let Some(v) = over.close_skipped {
            cfg.loop_cfg.close_skipped = v;
        }
        if let Some(v) = over.absorb {
            cfg.loop_cfg.absorb_new_issues = v;
        }
    }

    let repo = Repo::open(&common.repo, &cfg)?;
    if common.base.is_none() {
        cfg.loop_cfg.base_branch = repo.default_branch(cfg.base_branch());
    }

    let agents = agent::build(&cfg)?;
    if let Some(warning) = agent::correlation_warning(&agents) {
        logging::warn(warning);
    }

    // Sweep finished worktrees before starting, so they cannot accumulate.
    for stale in repo.prune_worktrees(false) {
        let what = if stale.starts_with("branch ") {
            stale
        } else {
            format!("worktree {stale}")
        };
        logdim!("cleaned up finished {what}");
    }

    log!("repo {} base {}", repo.root().display(), cfg.base_branch());
    log!(
        "agents: {}, first {}",
        agents
            .iter()
            .map(|a| format!("{}={}", a.name(), a.spec.describe()))
            .collect::<Vec<_>>()
            .join(", "),
        cfg.first_implementor_policy()
    );
    Ok((cfg, repo, agents))
}

fn pick_issues(repo: &Repo, given: Vec<i64>, limit: usize, min_number: i64) -> Result<Vec<i64>> {
    if !given.is_empty() {
        // Naming a number is the point, so a floor never overrides it.
        if min_number > 0 {
            let below: Vec<String> = given
                .iter()
                .filter(|n| **n < min_number)
                .map(|n| format!("#{n}"))
                .collect();
            if !below.is_empty() {
                logdim!(
                    "{} below the #{min_number} floor, taking them because you named them",
                    below.join(", ")
                );
            }
        }
        return Ok(given);
    }
    let found = repo.list_open_issues(limit, min_number)?;
    if found.is_empty() {
        log!("no open issues");
        return Ok(found);
    }
    log!(
        "no issues given, taking {} open: {}",
        found.len(),
        found
            .iter()
            .map(|n| format!("#{n}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok(found)
}

/// The bare `spar split`: every open issue and every open pull request, then
/// one screening call over both.
///
/// The first command that means both kinds when given nothing, so it says so
/// out loud. `--limit` applies to each list rather than to the two together: a
/// single budget shared across both would fill up on issues and starve the pull
/// requests. `min_number` applies because this is picked work rather than named
/// work.
///
/// One agent rules on the whole list in one call rather than two calls per
/// item, because two agent calls per item across a whole queue is the wrong
/// price for a question whose answer is usually no.
fn pick_for_split(
    agents: &[Agent],
    cfg: &Config,
    repo: &Repo,
    limit: usize,
    mode: &split::Mode,
) -> Result<Vec<(i64, ItemKind)>> {
    let issues = repo.list_open_issues(limit, cfg.loop_cfg.min_number)?;
    let prs = repo.list_open_prs(limit, cfg.loop_cfg.min_number)?;
    log!(
        "no numbers given, considering {} open issue(s) and {} open pull request(s)",
        issues.len(),
        prs.len()
    );
    if issues.is_empty() && prs.is_empty() {
        return Ok(Vec::new());
    }

    let issue_rows = repo.open_issue_rows();
    let pr_rows = repo.open_pr_rows();
    let mut candidates: Vec<split::Candidate> = Vec::new();
    let mut already = 0usize;

    for number in &issues {
        let Some(row) = issue_rows.iter().find(|i| i.number == *number) else {
            logdim!("could not read #{number}, leaving it alone");
            continue;
        };
        // Free here, because the body is already in hand. A pull request that
        // has been split is caught by `split_pr`, which reads its comments.
        if split::already_split(row.body_text()) && !mode.again {
            already += 1;
            continue;
        }
        candidates.push(split::Candidate::from_issue(row));
    }
    for number in &prs {
        match pr_rows.iter().find(|p| p.number == *number) {
            Some(row) => candidates.push(split::Candidate::from_pr(row)),
            None => logdim!("could not read PR #{number}, leaving it alone"),
        }
    }
    if already > 0 {
        log!("{already} issue(s) already split, skipped. --again reopens them.");
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let agent = agent::find(agents, &cfg.first_implementor)?;
    log!(
        "screening {} item(s) with {}",
        candidates.len(),
        agent.name()
    );
    let verdicts = split::screen(agent, cfg, repo, &candidates)?;

    let mut picked = Vec::new();
    for candidate in &candidates {
        match verdicts.iter().find(|v| v.item == candidate.number) {
            Some(v) if v.split => {
                log!("  split #{}: {}", candidate.number, v.reason.trim());
                picked.push((candidate.number, candidate.kind));
            }
            // Not a warning: no is the expected answer, and one line per item
            // saying so is the whole screen printed twice.
            Some(v) => logdim!("  leave #{} whole: {}", candidate.number, v.reason.trim()),
            None => logdim!("  no verdict for #{}, leaving it whole", candidate.number),
        }
    }
    if picked.is_empty() {
        log!("nothing worth splitting");
    }
    Ok(picked)
}

/// Numbers split by what they actually name.
///
/// Issues and pull requests share one number sequence per repository, so a
/// person should not have to remember which command takes which. Both `run` and
/// `resume` sort the numbers themselves and route each one.
#[derive(Debug, Default)]
struct Sorted {
    issues: Vec<i64>,
    prs: Vec<i64>,
}

fn classify(repo: &Repo, numbers: &[i64]) -> Result<Sorted> {
    let mut sorted = Sorted::default();
    for number in numbers {
        match repo.item_kind(*number)? {
            ItemKind::Issue => sorted.issues.push(*number),
            ItemKind::Pr => sorted.prs.push(*number),
        }
    }
    if !sorted.issues.is_empty() && !sorted.prs.is_empty() {
        log!(
            "{} issue(s) and {} pull request(s) given",
            sorted.issues.len(),
            sorted.prs.len()
        );
    }
    Ok(sorted)
}

/// The issues each named pull request closes in its own repository, keyed by
/// the pull request.
///
/// Naming both an issue and the pull request that closes it is the ordinary way
/// to say "finish this one". Working both would continue the same pull request
/// twice, once from the list of pull requests and once from `run_nth_issue`,
/// which finds the open pull request for an issue and continues it rather than
/// implementing over the top.
///
/// Review can fall back to another checklist if the closing issues are unknown.
fn issues_covered_by(repo: &Repo, issues: &[i64], prs: &[i64]) -> Result<BTreeMap<i64, Vec<i64>>> {
    let mut covered = BTreeMap::new();
    if issues.is_empty() {
        return Ok(covered);
    }
    for number in prs {
        let view = match repo.pr_view(*number) {
            Err(e) if e.worth_retrying() => repo.pr_view(*number),
            result => result,
        }?;
        let closes = view
            .closing_issues_references
            .iter()
            .filter(|issue| issue.is_in_repository_of(&view.url))
            .map(|issue| issue.number)
            .collect();
        covered.insert(*number, closes);
    }
    Ok(covered)
}

/// The named issues that named pull request `pr` closes.
fn named_issues_on(pr: i64, issues: &[i64], covered: &BTreeMap<i64, Vec<i64>>) -> Vec<i64> {
    let Some(closes) = covered.get(&pr) else {
        return Vec::new();
    };
    let mut seen = BTreeSet::new();
    issues
        .iter()
        .copied()
        .filter(|issue| closes.contains(issue) && seen.insert(*issue))
        .collect()
}

/// The named issues still worth working once the named pull requests have
/// taken the ones they close.
fn issues_not_on_named_prs(issues: &[i64], covered: &BTreeMap<i64, Vec<i64>>) -> Vec<i64> {
    issues
        .iter()
        .copied()
        .filter(|issue| !covered.values().any(|closes| closes.contains(issue)))
        .collect()
}

/// Continue a named pull request, judged against the one named issue it
/// closes when there is exactly one.
///
/// Left to itself, the review reads the first issue the pull request closes,
/// which need not be the one asked for, and could approve and merge against
/// that checklist instead. So an issue that cannot be read stops the pull
/// request before any review starts.
fn resume_named_pr(
    agents: &[Agent],
    cfg: &Config,
    repo: &Repo,
    pr: i64,
    issues: &[i64],
    covered: &BTreeMap<i64, Vec<i64>>,
    holder: Option<&str>,
) -> IssueRun {
    let &[number] = named_issues_on(pr, issues, covered).as_slice() else {
        return review::resume_pr(agents, cfg, repo, pr, None, holder);
    };
    match repo.read_issue(number) {
        Ok(issue) => review::resume_pr(agents, cfg, repo, pr, Some(&issue), holder),
        Err(e) => unreadable_issue(number, pr, &e),
    }
}

/// The result for something `review` was asked for and left alone, which fails
/// the run so that it is tried again.
fn not_reviewed(number: i64, label: String, why: String) -> IssueRun {
    logwarn!("{label}: {why}");
    let mut failed = IssueRun::new(number, label);
    failed.status = Status::Error;
    failed.notes.push(why);
    failed
}

/// The result for an issue whose pull request was left alone because the
/// issue itself could not be read.
fn unreadable_issue(number: i64, pr: i64, e: &SparError) -> IssueRun {
    logwarn!("#{number}: {e}, so PR #{pr} was not continued");
    let mut failed = IssueRun::new(number, format!("#{number}"));
    failed.status = Status::Error;
    failed.notes.push(format!(
        "could not read the issue, so PR #{pr} was not continued: {e}"
    ));
    failed
}

fn make_plan(
    agents: &[Agent],
    cfg: &Config,
    repo: &Repo,
    issues: &[Issue],
    plan_out: &Path,
) -> Result<Plan> {
    let plan = triage::triage(agents, cfg, repo, issues)?;

    std::fs::write(plan_out, serde_json::to_vec_pretty(&plan)?)
        .map_err(|e| spar_err!("could not write {}: {e}", plan_out.display()))?;
    log!("plan written to {}", plan_out.display());

    for item in &plan.order {
        // The dependencies too: they decide the order, and an item held back
        // because one of them did not land is easier to read next to them.
        let after = if item.depends_on.is_empty() {
            String::new()
        } else {
            format!(
                " after {}",
                item.depends_on
                    .iter()
                    .map(|n| format!("#{n}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        log!(
            "  do   #{} [{}/{}]{after} {}",
            item.issue,
            item.complexity,
            item.risk,
            item.title
        );
    }
    for item in &plan.skipped {
        if item.tracker {
            log!(
                "  hold #{} (both reviewers: tracks work filed elsewhere)",
                item.issue
            );
        } else {
            log!("  skip #{} (both reviewers: not worth doing)", item.issue);
        }
    }
    for item in &plan.contested {
        log!("  ??   #{} contested, parked for you to decide", item.issue);
    }
    Ok(plan)
}

/// Post the shared reasoning on every issue both agents declined, and close it
/// when the config says so. Contested issues are never touched.
///
/// A tracker is never closed, whatever `close_skipped` says. Declining to open
/// a pull request for an umbrella is right, and closing it does not follow from
/// that: its parts are still open, and the shared context and the alternatives
/// somebody recorded against are the reason the issue exists. spar closed a
/// real one as "not planned" while all three of its subtasks were open, which
/// is what this exists to stop.
///
/// Nor is an issue unless GitHub has just said no pull request is open for it.
/// A lookup that failed is not that answer, and the issue is left open with a
/// stopped note saying why. `issues` are the ones the plan was made from.
/// Returns the issues it closed.
fn act_on_plan(
    cfg: &Config,
    repo: &Repo,
    plan: &Plan,
    issues: &[Issue],
    stopped: &mut Vec<String>,
    parked: &mut Vec<String>,
) -> BTreeSet<i64> {
    let mut closed = BTreeSet::new();
    for item in &plan.skipped {
        let body = review::skip_comment(item, &repo.style);
        let url = issues
            .iter()
            .find(|issue| issue.number == item.issue)
            .map_or("", |issue| issue.url.as_str());
        let close = cfg.loop_cfg.close_skipped
            && !item.tracker
            && nothing_open_for(cfg, repo, item.issue, url, stopped, parked);
        let outcome = if close {
            repo.close_issue(item.issue, &body)
        } else {
            repo.comment_issue(item.issue, &body)
        };
        match outcome {
            Ok(()) if close => {
                log!("  closed #{}", item.issue);
                closed.insert(item.issue);
            }
            Ok(()) if item.tracker => {
                log!(
                    "  left #{} open, it tracks work filed elsewhere",
                    item.issue
                )
            }
            Ok(()) => {}
            Err(e) => logdim!("could not update #{}: {e}", item.issue),
        }
    }
    closed
}

/// Whether GitHub said outright that no pull request is open for `issue`, at
/// `url`, in this repository or any other.
///
/// The issue's own links are asked too, because the open list holds only this
/// repository's pull requests and `try_open_pr_for_issue` drops one from
/// another, which `run` cannot resume but which would still close the issue.
/// That one is parked rather than stopped: it is an answer, and a stopped note
/// would have `listen` triage the issue again until it gave up.
fn nothing_open_for(
    cfg: &Config,
    repo: &Repo,
    issue: i64,
    url: &str,
    stopped: &mut Vec<String>,
    parked: &mut Vec<String>,
) -> bool {
    let why = match repo.try_open_pr_for_issue(issue, cfg.base_branch()) {
        Ok(OpenPr::None) => match repo.open_pr_closing_issue_anywhere(issue, url) {
            Ok(None) => return true,
            Ok(Some(pr)) => {
                log!("  left #{issue} open, {} is open for it", pr.url);
                parked.push(format!(
                    "#{issue} was not closed: {} is open for it",
                    pr.url
                ));
                return false;
            }
            Err(e) => e.to_string(),
        },
        Ok(OpenPr::Found(pr)) => {
            log!("  left #{issue} open, {} is open for it", pr.url);
            return false;
        }
        Ok(OpenPr::Unavailable) => "the pull request lookup failed".to_string(),
        Err(e) => e.to_string(),
    };
    log!("  left #{issue} open: {why}");
    stopped.push(format!("#{issue} was not closed: {why}"));
    false
}

// ---------------------------------------------------------------------------
// Subcommands
// ---------------------------------------------------------------------------

fn cmd_scrub_filter() -> Result<i32> {
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .map_err(|e| spar_err!("could not read a commit message from stdin: {e}"))?;
    let out = style::scrub(&input, &crate::repo::style_from_env());
    let mut stdout = std::io::stdout();
    stdout
        .write_all(out.as_bytes())
        .and_then(|_| stdout.write_all(b"\n"))
        .map_err(|e| spar_err!("could not write the scrubbed message: {e}"))?;
    Ok(0)
}

fn cmd_clean(
    repo_path: &Path,
    config_path: Option<&Path>,
    all: bool,
    pr_state: bool,
) -> Result<i32> {
    let cfg = config::load(config_path)?;
    let repo = Repo::open(repo_path, &cfg)?;
    let mut removed = repo.prune_worktrees(all);
    removed.extend(repo.prune_state());
    if pr_state {
        removed.extend(repo.prune_pr_state(None));
    }
    if removed.is_empty() {
        if repo.write_summary().failed > 0 {
            println!("nothing removed");
        } else {
            println!("nothing to clean");
        }
    } else {
        for item in removed {
            println!("removed {item}");
        }
    }
    Ok(report_writes(&repo))
}

/// Post a review that was produced earlier and not sent.
fn cmd_post(
    prs: &[i64],
    repo_path: &Path,
    config_path: Option<&Path>,
    file: Option<&Path>,
    dry_run: bool,
) -> Result<i32> {
    let cfg = config::load(config_path)?;
    let repo = Repo::open(repo_path, &cfg)?;

    if file.is_some() && prs.len() > 1 {
        bail!("--file posts one review, so give it one pull request number");
    }

    // The checkout's repository. Only a comment saved for its item is read:
    // one saved for another repository with the same number would be
    // published on the wrong one. It is posted by address, since a bare
    // number goes wherever the remote points by the time gh runs.
    let home = match file {
        Some(_) => None,
        None => Some(repo.github_url()?),
    };
    let mut failed = false;
    for number in prs {
        let saved = home.map(|home| repo.read_pending_comment(*number, home));
        let text = match (file, saved) {
            (Some(path), _) => std::fs::read_to_string(path)
                .map_err(|e| spar_err!("could not read {}: {e}", path.display()))?,
            (None, Some(Some(text))) => text,
            (None, _) => {
                let old = repo.unscoped_pending_comment_path(*number);
                if old.is_file() {
                    logging::error(format!(
                        "no saved review or answer for #{number} in {}. {} is from an older spar \
                         and names no repository, so it is not posted on its own; check it \
                         belongs here and pass it with --file.",
                        home.unwrap_or_default(),
                        old.display()
                    ));
                } else {
                    logging::error(format!(
                        "no saved review or answer for #{number}. `spar review {number} \
                         --dry-run` or `spar answer {number} --dry-run` produces one, or pass \
                         --file."
                    ));
                }
                failed = true;
                continue;
            }
        };
        if text.trim().is_empty() {
            logging::error(format!("the saved review for PR #{number} is empty"));
            failed = true;
            continue;
        }
        if dry_run {
            println!("\n{}\n", text.trim());
            log!("would post the above to PR #{number}");
            continue;
        }
        // A saved answer names the mentions it judged, and it belongs on its
        // issue, which `gh pr comment` refuses.
        if !answer::answered_keys(&text).is_empty() {
            let posted = match home {
                Some(home) => repo.comment_issue_in(home, *number, &text),
                None => repo.comment_issue(*number, &text),
            };
            match posted {
                Ok(()) => {
                    log!("posted to #{number}");
                    answer::note_posted(&repo, *number, &text);
                }
                Err(e) => {
                    logging::error(format!("could not post to #{number}: {e}"));
                    failed = true;
                }
            }
            continue;
        }
        // Through the style gate like anything else spar sends, so an edit that
        // reintroduces a banned dash is caught rather than published.
        let posted = match home {
            Some(home) => repo.comment_pr_in(home, *number, &text),
            None => repo.comment_pr(*number, &text),
        };
        match posted {
            Ok(url) => {
                log!(
                    "posted to PR #{number}{}",
                    crate::review_only::link(url.as_deref())
                );
                // The review the dry run recorded has now been seen, so a
                // later push or reply gets a second look rather than a first.
                let Ok(home) = repo.github_url() else {
                    continue;
                };
                if let Some(mut record) = repo.read_review_record(*number, home) {
                    if !record.posted {
                        record.posted = true;
                        if let Err(e) = repo.write_review_record(*number, home, &record) {
                            logdim!("could not mark the review record posted: {e}");
                        }
                    }
                }
            }
            Err(e) => {
                logging::error(format!("could not post to PR #{number}: {e}"));
                failed = true;
            }
        }
    }
    Ok(i32::from(failed).max(report_writes(&repo)))
}

/// `spar answer`: the named issues, or the open ones that mention the viewer.
fn cmd_answer(common: &Common, items: Vec<i64>, dry_run: bool, again: bool) -> Result<i32> {
    let (cfg, repo, agents) = prepare(common, None)?;
    let mode = answer::Mode {
        dry_run,
        draft: false,
        again,
        auto: false,
        posts: checkin::posts(&cfg),
    };
    let numbers = if items.is_empty() {
        let viewer = repo.viewer_login()?.to_string();
        let floor = cfg.loop_cfg.min_number;
        let found: Vec<i64> = repo
            .open_issues_mentioning(&viewer, usize::MAX)?
            .into_iter()
            .filter(|n| *n >= floor)
            .take(common.limit)
            .collect();
        if found.is_empty() {
            log!("no open issues mention @{viewer}");
            return Ok(0);
        }
        log!(
            "no issues given, answering {} that mention @{viewer}: {}",
            found.len(),
            found
                .iter()
                .map(|n| format!("#{n}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        found
    } else {
        items
    };
    let results: Vec<IssueRun> = numbers
        .iter()
        .map(|number| answer::answer_issue(&agents, &cfg, &repo, *number, &mode))
        .collect();
    Ok(report(&results, &cfg, &repo))
}

/// `spar review --merged`: review pull requests that already merged.
///
/// Named ones are read whatever their record says, since naming one is asking.
/// With none named it takes the most recently merged into the base that have
/// no record of a review after the merge, so a sweep run again walks further
/// back instead of reading the same ones.
fn cmd_review_merged(
    agents: &[Agent],
    cfg: &Config,
    repo: &Repo,
    items: Vec<i64>,
    limit: usize,
    dry_run: bool,
) -> Result<i32> {
    let targets = if items.is_empty() {
        let base = cfg.base_branch();
        let merged = repo.list_merged_prs(base, cfg.loop_cfg.min_number)?;
        let (mut fresh, seen): (Vec<i64>, Vec<i64>) = merged
            .into_iter()
            .partition(|n| repo.read_merged_review_record(*n).is_none());
        if !seen.is_empty() {
            log!(
                "{} merged PR(s) already reviewed after merging, skipped. Name one to review it \
                 again.",
                seen.len()
            );
        }
        if fresh.is_empty() {
            log!("no merged PRs into {base} left to review");
            return Ok(0);
        }
        if fresh.len() > limit {
            log!(
                "{} merged PRs not reviewed after merging yet, taking the {limit} most recently \
                 merged. Raise --limit or name them explicitly.",
                fresh.len()
            );
            fresh.truncate(limit);
        }
        log!(
            "no PRs given, reviewing the {} most recently merged into {base}",
            fresh.len()
        );
        fresh
    } else {
        let sorted = classify(repo, &items)?;
        for number in sorted.issues {
            logwarn!("#{number} is an issue; name the pull request that merged for it");
        }
        sorted.prs
    };
    let opts = review_merged::MergedOpts { dry_run };
    let results: Vec<IssueRun> = targets
        .into_iter()
        .map(|number| review_merged::review_merged_pr(agents, cfg, repo, number, opts))
        .collect();
    if results.is_empty() {
        return Ok(0);
    }
    Ok(report(&results, cfg, repo))
}

/// Run a brainstorm, or file the ideas from a saved one.
///
/// `--from` builds no agents and makes no calls, like `post`: the file is the
/// whole input, and a person may have edited it, which is the point of the
/// two step path.
#[allow(clippy::too_many_arguments)]
fn cmd_brainstorm(
    topic: Vec<String>,
    common: &Common,
    max_rounds: Option<u32>,
    ideas: usize,
    out: Option<PathBuf>,
    file_issues: bool,
    from: Option<&Path>,
) -> Result<i32> {
    if ideas == 0 {
        bail!("--ideas must be at least 1");
    }
    if let Some(path) = from {
        let cfg = config::load(common.config.as_deref())?;
        let repo = Repo::open(&common.repo, &cfg)?;
        let text = std::fs::read_to_string(path)
            .map_err(|e| spar_err!("could not read {}: {e}", path.display()))?;
        let entries = brainstorm::parse_session(&text);
        if entries.is_empty() {
            bail!(
                "no ideas in {}: an idea is a `## ` heading with its sections under it",
                path.display()
            );
        }
        log!(
            "filing {} idea{} from {}",
            entries.len(),
            if entries.len() == 1 { "" } else { "s" },
            path.display()
        );
        brainstorm::file_ideas(&repo, &entries);
        return Ok(report_writes(&repo));
    }

    let overrides = Overrides {
        max_rounds,
        ..Overrides::default()
    };
    let (cfg, repo, agents) = prepare(common, Some(overrides))?;
    let joined = topic.join(" ").trim().to_string();
    let session = brainstorm::Session {
        topic: (!joined.is_empty()).then_some(joined),
        budget: cfg.loop_cfg.max_rounds,
        wanted: ideas,
    };
    let now = clock::now_secs();
    let outcome = brainstorm::run(&agents, &cfg, &repo, &session)?;
    let path = out.unwrap_or_else(|| brainstorm::default_path(&repo, &session, now));
    let text = brainstorm::render_session(&outcome, &clock::date_line(now), &repo.style);
    crate::repo::write_text_atomic(&path, &text)?;
    brainstorm::print_summary(&outcome, &path);
    if file_issues {
        println!();
        brainstorm::file_ideas(&repo, &brainstorm::issue_entries(&outcome, &repo.style));
    }

    let spent = spend::taken();
    if let Err(e) = repo.record_spend(&spent) {
        logdim!("could not record what this run spent: {e}");
    }
    if let Some(summary) = spend::summary(&spent) {
        println!("\n{summary}");
    }
    Ok(report_writes(&repo))
}

/// Append the settings a config does not mention, commented out.
///
/// Append only by design. Rewriting somebody's config to insert options would
/// take their comments and their ordering with it, and `--force` already exists
/// for anyone who wants the generated file back.
fn cmd_init_update(out: &Path) -> Result<i32> {
    let text = std::fs::read_to_string(out)
        .map_err(|e| spar_err!("could not read {}: {e}", out.display()))?;
    // Refuse to append to something that does not parse, rather than making a
    // broken config longer.
    config::parse(&text).map_err(|e| spar_err!("{} does not parse: {e}", out.display()))?;

    let unset = config::unmentioned_options(&text);
    let alternatives = alternative_presets(&text);
    if unset.is_empty() && alternatives.is_empty() {
        println!("{} already mentions every setting.", out.display());
        return Ok(0);
    }

    let mut block = String::new();
    if !text.ends_with('\n') {
        block.push('\n');
    }
    if !unset.is_empty() {
        block.push_str("\n# Added by `spar init --update`: settings this file did not mention,\n");
        block.push_str("# shown at their defaults. Uncomment one to change it.\n");
    }
    let mut section = "";
    for option in &unset {
        if option.section != section {
            section = option.section;
            block.push_str(&format!("\n# [{section}]\n"));
        }
        // With the same note `spar init` writes. A config that gained a setting
        // this way used to gain a bare line and nothing saying what it was for,
        // which is the half of the setting that matters when you are reading it
        // for the first time.
        block.push('\n');
        block.push_str(&wrap_comment(note_for(&option.key)));
        block.push_str(&format!("# {} = {}\n", option.key, option.default));
    }

    block.push_str(&alternatives);
    use std::io::Write;
    std::fs::OpenOptions::new()
        .append(true)
        .open(out)
        .and_then(|mut f| f.write_all(block.as_bytes()))
        .map_err(|e| spar_err!("could not append to {}: {e}", out.display()))?;

    if !unset.is_empty() {
        println!(
            "added {} setting(s) to {} as comments",
            unset.len(),
            out.display()
        );
    }
    if !alternatives.is_empty() {
        println!("added commented preset choices to {}", out.display());
    }
    Ok(0)
}

fn cmd_init(out: &Path, force: bool, requested: &[String]) -> Result<i32> {
    if out.exists() && !force {
        logging::error(format!(
            "{} already exists. `--update` appends any settings it does not mention, \
             `--force` overwrites it.",
            out.display()
        ));
        return Ok(1);
    }

    let presets = config::available_presets();
    if presets.is_empty() {
        bail!("no presets available, which should be impossible in a released build");
    }

    let mut found: Vec<(String, PathBuf, config::AgentSpec)> = Vec::new();
    for name in &presets {
        let raw = config::load_preset(name)?;
        // A preset that will not build is a broken preset, not an uninstalled
        // CLI. Skipping it silently reported it as "missing" and sent people
        // looking for an install problem that was not there.
        let mut spec: config::AgentSpec = match raw
            .as_table()
            .cloned()
            .ok_or_else(|| spar_err!("not a table"))
            .and_then(|t| {
                toml::Value::Table(t)
                    .try_into()
                    .map_err(|e| spar_err!("{e}"))
            }) {
            Ok(spec) => spec,
            Err(e) => {
                println!("  BROKEN   {name:10} {}", e.first_line());
                continue;
            }
        };
        spec.name = name.clone();
        match Agent::new(spec.clone()).resolve_bin() {
            Ok(path) => {
                println!("  found    {name:10} {}", path.display());
                found.push((name.clone(), path.to_path_buf(), spec));
            }
            Err(_) => println!("  missing  {name}"),
        }
    }

    if requested.is_empty() && found.len() < 2 {
        logging::error(format!(
            "need two agent CLIs, found {}. Install another, or write {} by hand using the \
             presets as a reference.",
            found.len(),
            out.display()
        ));
        return Ok(1);
    }

    let lookup = |name: &str| {
        found.iter().find(|(n, _, _)| n == name).ok_or_else(|| {
            spar_err!("preset '{name}' is unavailable. Choose a preset marked 'found' above.")
        })
    };
    let chosen = match requested {
        [] => {
            let first = &found[0];
            let second = found
                .iter()
                .find(|(name, _, _)| !same_provider(&first.0, name))
                .unwrap_or(&found[1]);
            [first, second]
        }
        [a, b] if a != b => [lookup(a)?, lookup(b)?],
        _ => bail!("--agents needs two different preset names"),
    };
    if requested.is_empty() && found.len() > 2 {
        log!(
            "{} agents available, picking {} and {}. Use --agents to choose a pair or edit {}.",
            found.len(),
            chosen[0].0,
            chosen[1].0,
            out.display()
        );
    }

    let mut text = String::from(
        "# Generated by `spar init`. Each agent inherits a command template from a\n\
         # built in preset; anything set here overrides it.\n\
         #\n\
         # Commented lines are the other options, each with a working value.\n\
         # Uncomment one to change it.\n\n",
    );
    let installed: Vec<&str> = found.iter().map(|(name, _, _)| name.as_str()).collect();
    let pair = chosen.map(|entry| entry.0.as_str());
    let backup = suggested_fallback(&pair, &installed);
    for (name, _, spec) in &chosen {
        text.push_str(&agent_block(name, spec, backup));
    }
    text.push_str(&settings_block(&chosen[0].0));
    text.push_str(&alternative_presets(&text));

    std::fs::write(out, text).map_err(|e| spar_err!("could not write {}: {e}", out.display()))?;
    println!("\nwrote {}", out.display());
    println!("Next: `spar doctor` to check it, then `spar run` in a GitHub checkout.");
    Ok(0)
}

/// An agent's stand in, under the agent it stands in for.
///
/// Never counted against `doctor`'s exit code, deliberately. A fallback that is
/// not installed does not stop a run either, and a check that disagrees with
/// the runtime teaches people to ignore it.
fn report_fallback(agent: &Agent) {
    let Some(backup) = agent.fallback() else {
        return;
    };
    match backup.resolve_bin() {
        Ok(bin) => println!(
            "        fallback    {}  ({})",
            bin.display(),
            backup.spec.describe()
        ),
        Err(_) => println!(
            "        fallback    {} not found, so it will not stand in. Set {} to its path.",
            backup.program(),
            backup.env_key()
        ),
    }
}

/// One settable option: whether the generated config leaves it commented out,
/// its key, and the note beside it.
///
/// The value is deliberately absent. Every value comes from the defaults
/// themselves, because a value typed in here is a second copy of a number that
/// lives somewhere else, and the second copy is the one that goes stale. This
/// one did: the generated config offered a title budget of 90, a summary of
/// 200, a detail of 320, a body of 900 and an issue body of 4000, long after
/// those became 140, 2000, 6000, 8000 and 20000. Uncommenting a line to see
/// what it did cut every comment spar posts to a fifth of its length.
type Setting = (bool, &'static str, &'static str);

const LOOP_OPTIONS: &[Setting] = &[
    (false, "max_rounds", "In the custody loop, review rounds one invocation may spend asking for changes. A full-budget run may then use one extra closing pass. In `spar review`, this selects up to three phases: independent review, cross-adjudication, and rebuttal. Resuming a custody run grants a fresh budget, so this is not a lifetime cap."),
    (false, "auto_merge", "Merge when no blocking findings remain. Off on purpose: two models agreeing is not the same as being right, and neither carries the consequences."),
    (false, "first_implementor", "Which agent takes the first pass. The other one reviews it."),
    (false, "worktrees", "Isolate each issue in its own git worktree, and run each read-only call, such as triage or drafting an issue, in a throwaway checkout of HEAD so another agent working in the main checkout cannot fail it. Set false to work in the main checkout."),
    (false, "close_skipped", "Close an issue both reviewers declined, after posting the shared reasoning. A tracking issue is left open whatever this says."),
    (false, "followups", "Where a follow-up goes. issues files them, local writes .spar/followups.md and leaves the tracker alone, none drops them. `spar followup` works that file."),
    (false, "upstream", "Where a defect whose cause is in a dependency's own code goes. issues files it on that project's tracker when you maintain it and notes the rest in .spar/upstream.md, local notes every one there, off treats it like any other follow-up. followups = \"none\" drops these too."),
    (true, "maintained", "Projects spar may file a dependency's defect on, as \"owner/name\" or \"owner/*\". A project under this repository's owner counts without being listed when GitHub says you can push to it. Anything else is noted in .spar/upstream.md for you to take upstream."),
    (true, "file_non_blocking", "File a non-blocking finding as a follow-up. Off, because not gating a merge is not the same as deserving somebody's triage queue."),
    (true, "max_followups", "Most follow-ups one run may record before it stops and says what it dropped. A backstop, not a target. `spar followup` is bounded by --limit instead."),
    (true, "max_split_parts", "Most parts `spar split` will make out of one issue or pull request. A backstop against a queue nobody asked for, not a target, and what it holds back is said out loud. A part is never itself split, so if one is still too big, `spar split <part>` is one command away."),
    (true, "setup", "A command spar runs in every worktree it creates, before any agent works there or the check runs, as an argv list or a string split on whitespace: `npm ci`, `uv sync`, `bundle install`. Unset runs nothing. A worktree holds only what git tracks, so without this a project's dependencies are there only if an agent happens to install them. A failure stops that issue before any agent call, with the output, and the next run rebuilds the worktree. The shared checkout is never touched."),
    (true, "check", "A command spar runs in the worktree after an editing call committed and before the branch is pushed, as an argv list or a string split on whitespace. Unset runs nothing. \"I ran the tests\" is the one claim in a report that nothing else checks, and a broken push costs the reviewer's round on a tree that does not build. On failure the output goes back to the same agent once; a second failure ends the round with the worktree kept and nothing pushed."),
    (true, "keep_worktrees", "Keep worktrees after a run, for inspection."),
    (true, "min_number", "Ignore issues and pull requests numbered below this when spar picks for itself. 0 is no floor, and a number you name explicitly is always honoured."),
    (true, "parallel_triage", "Ask both agents to triage at once. They only read during triage, so there is nothing to serialise."),
    (true, "absorb_new_issues", "Waves of newly filed follow-ups to fold back into this run rather than leaving them for the next one. Multiplies what a run costs."),
    (true, "decompose_trackers", "Turn the checklist in a tracking issue into issues, link each item to the one covering it, tick an item off when its issue closes, and work the children in this run. Only ever acts on markdown task list items, so it is opt in per issue as well. `spar triage` prints what it would do without writing any of it."),
    (true, "tick_criteria", "Tick an issue's acceptance criteria, its unchecked task list items, after spar merges a pull request the signing review ruled met them. Each item is ruled on by the agent that did not write the head, never ticked on the author's word, and a box is never unchecked. Off, or with auto_merge off, the rulings go in the outcome comment instead."),
    (true, "max_tracker_children","Most unchecked items from one tracker's checklist that one run will act on. A cap, not a target, and what it left is named out loud."),
    (true, "file_nits", "File nits as follow-ups too. Off, because a filed nit is somebody else's notification."),
    (true, "base_branch", "Only a fallback. Whatever origin/HEAD points at wins when it resolves."),
    (true, "branch_prefix", "Namespace the branches spar creates, for example \"spar/\". Without it they are issue-N, pr-N, and split-N-I with a suffix on repeated split names."),
    (true, "state_store", "Where resume state is kept. local uses .spar/state and keeps it off the pull request."),
    (true, "drafts", "Whether a pull request starts as a draft. until_approved opens one and marks it ready when the review converges, which is what the draft was saying while two agents were still arguing about it. always opens one and leaves it, and cannot be combined with auto_merge."),
    (true, "fork_when_denied", "Publish a new branch from your fork when origin refuses the push, and open the pull request from there. GitHub returns the existing fork when there is one. Off fails the push instead, after the work is done."),
    (true, "instructions", "Extra instructions handed to both agents with every request, for what this repository always wants that spar has no setting for. --instructions adds to this for one run."),
    (true, "max_issue_chars", "Most of one issue, its body and the comments on it, that reaches a prompt. Sized so nothing a person wrote is cut. Past it the oldest comments go first, and a cut is said out loud when it happens."),
    (true, "max_triage_chars", "Most every issue together, bodies and comments, may add to one triage prompt, or every recorded follow-up in one screening prompt. Past it, whole items wait for the next run rather than all of them losing their tails."),
    (true, "checkin_trust", "Whose comments `spar checkin` will act on, and whose comments under an issue reach the prompts that implement, triage, and review it. write is anybody GitHub says can write to this repository, which is the default because acting on a comment means pushing a commit to somebody's branch. The person who filed an issue and the authenticated GitHub user are always read under it, regardless of write access. anyone answers everyone, and still only changes code when both agents agree."),
    (true, "checkin_resolve", "Mark a review thread resolved when spar made the change it asked for. A thread spar disagreed with is left open whatever this says."),
    (true, "max_checkin_comments", "Most unanswered comments spar will answer on one pull request in a run. A backstop against a long argument being read back to somebody, not a target."),
];

const STYLE_OPTIONS: &[Setting] = &[
    (false, "ban_em_dash", "Strip em-dashes and en-dashes from everything spar posts, then refuse to post text that still has one."),
    (false, "ban_ai_attribution", "Strip mentions of the tooling, and Co-Authored-By trailers, from everything spar posts."),
    (false, "terse", "Hold model prose to a length budget. false removes the valves entirely."),
    (true, "pr_comments", "How much of its own working spar narrates into a pull request thread. outcome is one comment at the end, rounds is an audit trail, none never comments at all."),
    (true, "inline_comments", "Put each finding of `spar review` on the line it is about, when the pull request's diff shows that line. The summary still names it, and its line comment carries the detail. false keeps every finding in the summary alone, in full."),
    (true, "max_title_chars", "A finding, issue, or pull request title. Never ellipsised: a title ending in three dots reads as broken."),
    (true, "max_summary_chars", "A one line verdict, or a refutation's argument."),
    (true, "max_detail_chars", "A blocking finding's explanation, as it appears in the pull request thread."),
    (true, "max_body_chars", "A pull request body."),
    (true, "max_issue_body_chars", "A filed issue's body. Far larger on purpose: an issue is picked up cold months later. Fenced code blocks are never truncated and never count against it."),
];

const LISTEN_OPTIONS: &[Setting] = &[
    (true, "interval", "Seconds between polls of GitHub's notifications for this repository. GitHub says how often it will answer and the larger of the two is used. A poll that finds nothing costs nothing against the rate limit, and waiting never costs an agent call."),
    (true, "sweep", "Seconds between sweeps of the open pull requests and of the issues assigned to you. The sweep sees what a notification can miss: a review asked for again, an assignment, including one you made yourself, a close, or a push, which raises no notification for a reviewer."),
    (true, "settle", "Seconds an item has to stay quiet before spar acts on it, so a review request and three comments in the same minute cost one recheck rather than four."),
    (true, "max_wait", "Most seconds an item may keep settling before it is acted on anyway."),
    (true, "max_rechecks", "Rechecks one pull request gets from `spar listen` before a person has to run `spar review` on it again. A cap against two bots arguing, not a target. 0 turns automatic rechecks off."),
    (true, "on_review_requested", "What a pull request somebody asked you to review gets: review or ignore."),
    (true, "on_assigned", "What a pull request assigned to you gets: review or ignore."),
    (true, "on_assigned_issue", "What an issue assigned to you gets, whoever assigned it: run does what `spar run` does, triage and then the implement and review loop, or continues the pull request already open for it; ignore does nothing. An issue with somebody else's pull request open is left alone, and each assignment is acted on once."),
    (false, "on_own_pr", "What activity on a pull request you authored gets, since the same account cannot approve it: checkin may push a change both agents agree on, reply answers in words only, ignore does nothing."),
    (false, "verdicts", "Whether a review `spar listen` starts submits a formal verdict, approve or request changes, rather than a comment. A recheck always does."),
    (false, "on_mention", "What a mention of you on an issue gets, when the issue has no pull request spar reviewed: answer runs `spar answer`, which posts what both agents agree on and can check and leaves anything that asks you to decide for you; draft saves that for `spar post` instead; ignore does nothing."),
    (true, "max_answers", "Times `spar listen` answers on one issue before a person has to run `spar answer` on it again. A cap against two bots talking to each other, not a target. 0 turns automatic answers off."),
    (true, "max_checkins", "Times `spar listen` checks in on one pull request of yours and says or pushes something, before a person has to run `spar checkin` on it again. A cap against spar and a review bot answering each other, not a target. 0 turns automatic check-ins off."),
];

/// The `[loop]` and `[style]` blocks of a generated config.
///
/// Safety valves, not editors: the length budgets here are sized so real
/// content is never touched, which is why they read as large numbers.
fn settings_block(first_implementor: &str) -> String {
    let defaults: std::collections::BTreeMap<String, String> = config::known_options()
        .into_iter()
        .map(|option| (option.key, option.default))
        .collect();
    // first_implementor has no default: it is whichever agent was written
    // first, and until there is a config there is no answer to give.
    let value = |key: &str| match key {
        "first_implementor" => format!("\"{first_implementor}\""),
        other => defaults.get(other).cloned().unwrap_or_default(),
    };

    let mut out = String::from("[loop]\n");
    out.push_str(&option_lines(LOOP_OPTIONS, &value));
    out.push_str(concat!(
        "\n[loop.effort_schedule]\n",
        "# One key per kind of call, so a value means what its name says. Values\n",
        "# are whatever each agent's own CLI accepts, listed above, so these are\n",
        "# examples rather than defaults. Left out, a call falls back to\n",
        "# round_1 or rest, and then to the effort the agent's own block asked\n",
        "# for. Where the two CLIs do not share a vocabulary, put the schedule\n",
        "# under [agents.NAME.effort_schedule] instead, with the same keys.\n",
        "# code        = \"high\"   # drafting an issue from a project prompt\n",
        "# triage      = \"low\"    # both agents, over the whole queue, per wave\n",
        "# implement   = \"high\"   # writing the first draft\n",
        "# review_1    = \"high\"   # the deep first review\n",
        "# review_rest = \"low\"    # later rounds, which see a small delta\n",
        "# respond     = \"high\"   # the author answering a review\n",
        "# close       = \"low\"    # the closing merge safety pass\n",
        "# screen      = \"low\"    # the follow-up screen, one call for the queue\n",
        "# checkin     = \"high\"   # judging comments other people left\n",
        "# split       = \"high\"   # proposing and checking a split\n",
        "# brainstorm  = \"high\"   # every brainstorm round\n",
        "# recheck     = \"low\"    # a second look after commits or replies\n",
        "# answer      = \"high\"   # drafting and checking answers to a mention\n",
        "# round_1     = \"high\"   # read by any call above with no key set\n",
        "# rest        = \"low\"    # the same, for later rounds and the close\n\n",
    ));
    out.push_str("[style]\n");
    out.push_str(&option_lines(STYLE_OPTIONS, &value));
    out.push_str("\n[listen]\n");
    out.push_str(&option_lines(LISTEN_OPTIONS, &value));
    out
}

/// Option lines with their notes lined up in a column, a long note wrapping
/// onto continuation lines that stay in the column rather than running off the
/// edge or restarting at the margin.
fn option_lines(options: &[Setting], value: &dyn Fn(&str) -> String) -> String {
    let mut out = String::new();
    for (commented, key, note) in options {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&wrap_comment(note));
        let lead = if *commented { "# " } else { "" };
        out.push_str(&format!("{lead}{key} = {}\n", value(key)));
    }
    out
}

/// One prerequisite check: a label and something that either reports a version
/// or explains what is missing.
type Probe = Box<dyn Fn() -> Result<String>>;

// Two front ends to the same provider make a poor automatic pairing. A
// backup also needs to be independent of the agent it could end up reviewing.
fn same_provider(a: &str, b: &str) -> bool {
    a == b
        || matches!(
            (a, b),
            ("cursor" | "grok", "cursor" | "grok")
                | ("gemini" | "gemini-agy", "gemini" | "gemini-agy")
        )
}

fn suggested_fallback(pair: &[&str; 2], installed: &[&str]) -> &'static str {
    const BACKUPS: [&str; 6] = ["grok", "cursor", "gemini", "gemini-agy", "claude", "codex"];
    BACKUPS
        .into_iter()
        .filter(|backup| !pair.iter().any(|name| same_provider(name, backup)))
        .min_by_key(|backup| !installed.contains(backup))
        .expect("two agents cannot cover all four providers")
}

/// Hints only. The CLI decides which models an account can use.
fn model_options(spec: &config::AgentSpec) -> String {
    let mut out = String::new();
    // Only what the preset has hints for. An option with none used to be
    // written as `# effort = "..."`, and a placeholder is not a working value:
    // the line fails the moment somebody takes the file at its word and
    // uncomments it. Cursor has no effort setting at all, so for that agent the
    // line should not exist rather than exist and be wrong.
    //
    // The first entry of each list is the one written as the suggested value,
    // which is why the presets put the sensible default there rather than in
    // whatever order a CLI's help happens to print.
    // Once, above both. The preset's note is about the pair, and repeating it
    // under each put a sentence about models underneath the effort line.
    if let Some(extra) = &spec.options_note {
        if !spec.models.is_empty() || !spec.efforts.is_empty() {
            out.push('\n');
            out.push_str(&wrap_comment(extra));
        }
    }
    for (key, choices) in [("model", &spec.models), ("effort", &spec.efforts)] {
        let Some(suggested) = choices.first() else {
            continue;
        };
        let mut note = format!("Omit {key} to use the CLI's own default.");
        if choices.len() > 1 {
            note.push_str(&format!(" One of: {}.", choices.join(" | ")));
        }
        out.push('\n');
        out.push_str(&wrap_comment(&note));
        out.push_str(&format!("# {key} = \"{suggested}\"\n"));
    }

    out
}

/// Keep the choices visible even when init found two other CLIs first.
/// Only built-in data goes into this reference. A local override can have
/// arbitrary commands and its own hints in the active agent block.
fn alternative_presets(text: &str) -> String {
    const HEADER: &str = "# Other built-in presets for either agent or a fallback";
    if text.lines().any(|line| line == HEADER) {
        return String::new();
    }
    let mut out = String::new();
    for &(name, raw) in config::BUILTIN_PRESETS {
        let spec: config::AgentSpec = toml::from_str(raw).expect("valid built-in preset");
        let options = model_options(&spec);
        if options.is_empty() || text.contains(options.trim()) {
            continue;
        }
        if out.is_empty() {
            out.push_str(&format!("\n{HEADER}\n"));
            out.push_str(&wrap_comment(
                "Keep the table header. Copy one preset and its optional settings into that table, replacing the old preset, model and effort. Check the CLI is installed with `spar doctor`.",
            ));
        }
        out.push_str(&format!("\n# preset = \"{name}\"\n{options}"));
    }
    out
}

fn agent_block(name: &str, spec: &config::AgentSpec, backup: &str) -> String {
    let mut out = format!("[agents.{name}]\npreset = \"{name}\"\n");
    out.push_str(&model_options(spec));

    // The value from the spec, not a number typed here, for the reason the
    // [loop] block learned: a second copy of a default is the one that goes
    // stale.
    out.push('\n');
    out.push_str(&wrap_comment(
        "Seconds one call may take before spar gives up. A timeout costs the whole call and is \
         never retried, so err long.",
    ));
    out.push_str(&format!("# timeout = {}\n", spec.timeout));

    out.push('\n');
    out.push_str(&wrap_comment(
        "A stand in for when this CLI refuses, stalls, or runs out of quota. It answers in place \
         of this agent, never alongside it.",
    ));
    out.push_str(&format!(
        "# [agents.{name}.fallback]\n# preset = \"{backup}\"\n"
    ));

    // The rest of what an agent block takes defines a CLI rather than tunes
    // one, so it is pointed at rather than offered: a generated file that
    // invites somebody to edit `command` or `output` on a working preset is
    // offering them a way to break it.
    out.push('\n');
    out.push_str(&wrap_comment(
        "command, output, search_paths and the rest are in spar.example.toml, for pairing a CLI \
         that has no preset.",
    ));
    out.push('\n');
    out
}

/// What `spar init` says about an option, for `--update` to say too.
///
/// Empty for one with nothing written about it, and for the effort schedule,
/// whose two keys are examples rather than settings and are described by the
/// stanza they sit in rather than one at a time.
fn note_for(key: &str) -> &'static str {
    LOOP_OPTIONS
        .iter()
        .chain(STYLE_OPTIONS)
        .chain(LISTEN_OPTIONS)
        .find(|(_, name, _)| *name == key)
        .map(|(_, _, note)| *note)
        .unwrap_or("")
}

/// Wrap a note across comment lines so a long one does not run off the edge.
fn wrap_comment(text: &str) -> String {
    const WIDTH: usize = 76;
    let mut out = String::new();
    let mut line = String::from("#");
    for word in text.split_whitespace() {
        if line.chars().count() + 1 + word.chars().count() > WIDTH && line.len() > 1 {
            out.push_str(&line);
            out.push('\n');
            line = String::from("#");
        }
        line.push(' ');
        line.push_str(word);
    }
    if line.len() > 1 {
        out.push_str(&line);
        out.push('\n');
    }
    out
}

fn cmd_doctor(config_path: Option<&Path>) -> Result<i32> {
    let mut ok = true;

    let probes: Vec<(&str, Probe)> = vec![
        (
            "git",
            Box::new(|| {
                proc::run_str(&["git", "--version"], &ExecOpts::new().timeout_secs(30))
                    .map(|s| first_line(&s))
            }),
        ),
        (
            "gh",
            Box::new(|| {
                proc::run_str(&["gh", "--version"], &ExecOpts::new().timeout_secs(30))
                    .map(|s| first_line(&s))
            }),
        ),
        (
            "gh auth",
            Box::new(|| {
                let out = proc::exec(
                    &["gh".into(), "auth".into(), "status".into()],
                    &ExecOpts::new().check(false).timeout_secs(60),
                )?;
                let text = format!("{}\n{}", out.stderr.trim(), out.stdout.trim());
                if out.ok() {
                    Ok(first_line(&text))
                } else {
                    Err(spar_err!("not authenticated. Run `gh auth login`."))
                }
            }),
        ),
    ];

    for (label, probe) in probes {
        match probe() {
            Ok(detail) => println!("  ok    {label:12} {detail}"),
            Err(e) => {
                println!("  FAIL  {label:12} {}", e.first_line());
                ok = false;
            }
        }
    }

    let found = config::find_config(config_path)?;
    let Some(path) = found else {
        println!("\n  no spar.toml found. Run `spar init` to generate one.");
        println!(
            "  presets available: {}",
            config::available_presets().join(", ")
        );
        return Ok(if ok { 0 } else { 1 });
    };

    println!("\n  config: {}", path.display());
    let cfg = match config::load(Some(&path)) {
        Ok(cfg) => cfg,
        Err(e) => {
            println!("  FAIL  config       {e}");
            return Ok(1);
        }
    };

    // Kept apart from `ok`: a missing gh says nothing about whether the two
    // agents are the same CLI, and must not silence the warning below.
    let mut resolved = Vec::new();
    for spec in &cfg.agents {
        let agent = Agent::new(spec.clone());
        match agent.resolve_bin() {
            Ok(bin) => {
                println!(
                    "  ok    {:12} {}  ({})",
                    spec.name,
                    bin.display(),
                    spec.describe()
                );
                report_fallback(&agent);
                resolved.push(agent);
            }
            Err(e) => {
                println!("  FAIL  {:12} {}", spec.name, e.first_line());
                ok = false;
            }
        }
    }

    if resolved.len() == cfg.agents.len() {
        if let Some(warning) = agent::correlation_warning(&resolved) {
            println!("\n  WARNING  {warning}");
        }
    }

    for one in resolved
        .iter()
        .flat_map(|agent| std::iter::once(agent).chain(agent.fallback()))
    {
        if let Some(warning) = agent::switched_cli_warning(one) {
            println!("\n  WARNING  {warning}");
        }
    }

    for line in unknown_effort_values(&cfg) {
        println!("\n  WARNING  {line}");
    }

    println!(
        "\n  settings: first={} max_rounds={} auto_merge={} worktrees={} followups={} terse={}",
        cfg.first_implementor_policy(),
        cfg.loop_cfg.max_rounds,
        cfg.loop_cfg.auto_merge,
        cfg.loop_cfg.worktrees,
        cfg.loop_cfg.followups,
        cfg.style.terse
    );
    // What somebody upgrading wants to know. `spar init` refuses to touch an
    // existing config, so without this there is no way to learn that a release
    // added a setting short of reading the source.
    if let Ok(text) = std::fs::read_to_string(&path) {
        let unset = config::unmentioned_options(&text);
        if !unset.is_empty() {
            println!(
                "\n  {} setting(s) this config does not mention, all at their defaults:",
                unset.len()
            );
            for option in &unset {
                println!(
                    "      [{}] {} = {}",
                    option.section, option.key, option.default
                );
            }
            println!(
                "  `spar init --update {}` appends them as comments.",
                path.display()
            );
        }
    }

    println!(
        "{}",
        if ok {
            "\nready"
        } else {
            "\nmissing prerequisites"
        }
    );
    Ok(if ok { 0 } else { 1 })
}

/// Scheduled effort values the agent that would receive them is not known to
/// accept.
///
/// A warning rather than a refusal, for the reason the hints themselves carry:
/// a CLI's options drift, and a stale allow list that refused a value which
/// actually works would be worse than no hint at all. But `round_1 = "ultra"`
/// against a claude agent is a call that fails at the CLI, and nothing said so
/// until it ran.
fn unknown_effort_values(cfg: &config::Config) -> Vec<String> {
    let mut out = Vec::new();
    for spec in &cfg.agents {
        if spec.efforts.is_empty() {
            continue;
        }
        let mut said: Vec<String> = Vec::new();
        for call in config::Call::every() {
            let Some(value) = cfg.effort_for(spec, call) else {
                continue;
            };
            let known = spec
                .efforts
                .iter()
                .any(|hint| hint.eq_ignore_ascii_case(value.trim()));
            if known || said.contains(&value) {
                continue;
            }
            said.push(value.clone());
            out.push(format!(
                "{} is asked for effort \"{value}\" on the {} call, which is not one it is known \
                 to accept ({}). Put this agent's values under \
                 [agents.{}.effort_schedule].",
                spec.name,
                call.key(),
                spec.efforts.join(" | "),
                spec.name
            ));
        }
    }
    out
}

fn first_line(text: &str) -> String {
    text.trim().lines().next().unwrap_or("").trim().to_string()
}

// ---------------------------------------------------------------------------
// Reporting
// ---------------------------------------------------------------------------

fn report(results: &[IssueRun], cfg: &Config, repo: &Repo) -> i32 {
    report_with(results, cfg, repo, &[], &[])
}

/// The same, plus what needs a person: waves that never ran, and the issues
/// triage parked or declined.
///
/// `stopped` is work that did not happen and makes the run non-zero. `parked`
/// is an outcome rather than a failure, and is the record of what is waiting on
/// a decision, which used to reach a person only through plan.json.
fn report_with(
    results: &[IssueRun],
    cfg: &Config,
    repo: &Repo,
    stopped: &[String],
    parked: &[String],
) -> i32 {
    // What the run spent, recorded as it happened. Kept beside the run so a
    // resume adds to it rather than starting the count again.
    let spent = spend::taken();
    if let Err(e) = repo.record_spend(&spent) {
        logdim!("could not record what this run spent: {e}");
    }
    println!("\n{}", "=".repeat(60));
    for r in results {
        print_outcome(r, &spent);
    }
    println!("{}", "=".repeat(60));

    if cfg.alternate_first && results.len() > 1 {
        println!(
            "\nfirst implementor alternated, starting with {}. Who wrote each first draft is in \
             .spar/state/implementors.json.",
            cfg.first_implementor
        );
    }
    if !cfg.loop_cfg.auto_merge && results.iter().any(|r| r.status == Status::Approved) {
        println!("\nApproved PRs are waiting on you to merge.");
    }
    let recorded: usize = results.iter().map(|r| r.filed.len()).sum();
    if recorded > 0 && cfg.loop_cfg.followups == crate::config::Followups::Local {
        println!(
            "\n{recorded} follow-up(s) recorded in .spar/followups.md, not on the tracker. \
             Set followups = \"issues\" to file them."
        );
    }
    let noted = results
        .iter()
        .flat_map(|r| r.upstream.iter())
        .filter(|entry| crate::upstream::is_note(entry))
        .count();
    if noted > 0 {
        println!(
            "\n{noted} defect(s) in a dependency you do not maintain noted in .spar/upstream.md, \
             for you to take upstream. List the project under maintained to have spar file there."
        );
    }
    if let Some(summary) = spend::summary(&spent) {
        println!("\n{summary}");
    }
    for lines in [parked, stopped] {
        if lines.is_empty() {
            continue;
        }
        println!();
        for line in lines {
            println!("{line}");
        }
    }
    let issue_exit = i32::from(!results.iter().all(IssueRun::succeeded) || !stopped.is_empty());
    issue_exit.max(report_writes(repo))
}

/// One item's outcome, as the report prints it.
pub(crate) fn print_outcome(r: &IssueRun, spent: &[spend::Spent]) {
    println!(
        "#{:<5} {:<10} rounds={} {}",
        r.issue,
        r.status.to_string(),
        r.rounds,
        r.pr.as_deref().unwrap_or("")
    );
    for note in &r.notes {
        println!("       {}", first_line(note));
    }
    if let Some(url) = &r.posted {
        println!("       posted {url}");
    }
    for url in &r.filed {
        println!("       filed {url}");
    }
    for entry in &r.upstream {
        println!("       upstream {entry}");
    }
    for dispute in &r.disputes {
        println!(
            "       disputed: {}",
            report_item(&dispute.title, &dispute.file)
        );
    }
    for finding in &r.noted {
        println!(
            "       noted, not blocking: {}",
            report_item(&finding.title, &finding.file)
        );
    }
    if let Some(cost) = spend::for_subject(spent, r.issue) {
        println!("       {cost}");
    }
}

/// A failed write makes the final status non-zero, including a partial failure.
/// Independent writes still finish first, so one failure does not discard work
/// that another item can land. The non-zero status lets automation retry what
/// was missed.
pub(crate) fn report_writes(repo: &Repo) -> i32 {
    let writes = repo.write_summary();
    if let Some(line) = write_summary_line(writes) {
        println!("\n{line}");
    }
    write_exit_code(writes)
}

fn write_summary_line(writes: WriteSummary) -> Option<String> {
    (writes.attempted > 0).then(|| {
        format!(
            "writes: {} attempted, {} succeeded, {} failed",
            writes.attempted,
            writes.succeeded(),
            writes.failed
        )
    })
}

fn write_exit_code(writes: WriteSummary) -> i32 {
    i32::from(writes.failed > 0)
}

fn report_item(title: &str, file: &str) -> String {
    match file.trim() {
        "" => title.to_string(),
        location => format!("{title} ({location})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn planned(issue: i64, depends_on: Vec<i64>) -> PlanItem {
        PlanItem {
            issue,
            title: format!("issue {issue}"),
            complexity: crate::model::Complexity::S,
            risk: crate::model::Risk::Low,
            depends_on,
            reason: "worth doing".into(),
        }
    }

    /// Ordering by dependency did half a job: it sorted, and then every
    /// worktree was still built from origin/<base>.
    ///
    /// With auto_merge off, the default and the recommended setting, a
    /// dependency that ends approved is not on the base when the dependent is
    /// implemented. The implementor then fails, re-implements the dependency,
    /// or declares the issue not worth doing, having spent a full issue's
    /// budget to find that out.
    #[test]
    fn a_dependent_waits_for_a_dependency_that_has_not_landed() {
        let plan = Plan {
            order: vec![planned(9, vec![]), planned(10, vec![9])],
            ..Plan::default()
        };
        let mut landed = BTreeSet::new();

        let why = held_back(&plan.order[1], &plan, &landed).expect("held");
        assert!(why.contains("#9"), "{why}");
        assert!(why.contains("has not merged"), "{why}");
        assert!(held_back(&plan.order[0], &plan, &landed).is_none());

        // Merged is the only thing that puts the work on the base.
        landed.insert(9);
        assert!(held_back(&plan.order[1], &plan, &landed).is_none());
    }

    /// The case the ordering stayed quietest about: a dependency nobody is
    /// going to do.
    #[test]
    fn a_dependent_on_a_declined_or_contested_issue_is_held_with_the_reason() {
        let declined = Plan {
            order: vec![planned(10, vec![9])],
            skipped: vec![crate::model::SkippedItem {
                issue: 9,
                title: "issue 9".into(),
                reasons: Default::default(),
                tracker: false,
            }],
            ..Plan::default()
        };
        let why = held_back(&declined.order[0], &declined, &BTreeSet::new()).expect("held");
        assert!(why.contains("declined by both reviewers"), "{why}");

        let contested = Plan {
            order: vec![planned(10, vec![9])],
            contested: vec![crate::model::ContestedItem {
                issue: 9,
                title: "issue 9".into(),
                positions: Default::default(),
                reasons: Default::default(),
                note: None,
            }],
            ..Plan::default()
        };
        let why = held_back(&contested.order[0], &contested, &BTreeSet::new()).expect("held");
        assert!(why.contains("disagree about #9"), "{why}");
    }

    /// A dependency that is not in this run at all is somebody else's business:
    /// it may well be merged already, and holding on it would stop work that is
    /// perfectly buildable. It is logged by `report_dependencies` instead.
    #[test]
    fn a_dependency_outside_the_run_does_not_hold_anything() {
        let plan = Plan {
            order: vec![planned(10, vec![900])],
            ..Plan::default()
        };
        assert!(held_back(&plan.order[0], &plan, &BTreeSet::new()).is_none());
    }

    /// A disagreement is the one triage outcome that needs a person, and it
    /// reached them least reliably: a log line `--quiet` suppresses, an entry
    /// in plan.json, and nothing in the report at all.
    /// `round_1 = "ultra"` against a claude agent is a call that fails at the
    /// CLI, and nothing said so until it ran.
    #[test]
    fn doctor_says_when_a_scheduled_effort_is_not_one_the_agent_accepts() {
        let text = "\
[agents.claude]
preset = \"claude\"

[agents.codex]
preset = \"codex\"

[loop.effort_schedule]
review_1 = \"ultra\"
";
        let cfg = config::parse(text).expect("parses");
        let said = unknown_effort_values(&cfg);
        assert_eq!(1, said.len(), "{said:?}");
        assert!(said[0].starts_with("claude"), "{}", said[0]);
        assert!(said[0].contains("ultra"), "{}", said[0]);
        assert!(said[0].contains("review_1"), "{}", said[0]);
        assert!(
            said[0].contains("[agents.claude.effort_schedule]"),
            "it has to say where to put the right value: {}",
            said[0]
        );

        // With the value in each agent's own words, nothing is said.
        let quiet = text.replace(
            "[loop.effort_schedule]\nreview_1 = \"ultra\"\n",
            "[agents.claude.effort_schedule]\nreview_1 = \"xhigh\"\n\n\
             [agents.codex.effort_schedule]\nreview_1 = \"ultra\"\n",
        );
        assert!(unknown_effort_values(&config::parse(&quiet).expect("parses")).is_empty());
    }

    #[test]
    fn a_contested_issue_reads_as_both_positions_with_their_reasons() {
        let mut positions_map = std::collections::BTreeMap::new();
        positions_map.insert("claude".to_string(), "do".to_string());
        positions_map.insert("codex".to_string(), "skip".to_string());
        let mut reasons = std::collections::BTreeMap::new();
        reasons.insert(
            "claude".to_string(),
            "the retry path is still wrong".to_string(),
        );
        reasons.insert(
            "codex".to_string(),
            "fixed in the rewrite last month".to_string(),
        );

        let line = positions(&positions_map, &reasons);
        assert!(line.contains("claude says do"), "{line}");
        assert!(line.contains("codex says skip"), "{line}");
        assert!(line.contains("the retry path is still wrong"), "{line}");
        assert!(line.contains("fixed in the rewrite"), "{line}");

        // A verdict with no reason still names who said what.
        let bare = positions(&positions_map, &Default::default());
        assert!(bare.contains("claude says do"), "{bare}");
    }

    #[test]
    fn report_items_include_their_location() {
        assert_eq!(
            "Same title (src/a.rs:10)",
            report_item("Same title", "src/a.rs:10")
        );
        assert_eq!("General point", report_item("General point", ""));
    }

    #[test]
    fn every_attempted_write_failing_is_a_failed_run() {
        let writes = WriteSummary {
            attempted: 3,
            failed: 3,
        };

        assert_eq!(1, write_exit_code(writes));
        assert_eq!(
            Some("writes: 3 attempted, 0 succeeded, 3 failed".to_string()),
            write_summary_line(writes)
        );
    }

    #[test]
    fn a_partial_write_failure_is_reported_after_the_run() {
        let writes = WriteSummary {
            attempted: 3,
            failed: 1,
        };

        assert_eq!(1, write_exit_code(writes));
        assert_eq!(2, writes.succeeded());
    }

    #[test]
    fn the_parser_is_internally_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn quiet_is_accepted_before_or_after_the_subcommand() {
        for argv in [
            vec!["spar", "--quiet", "run", "42"],
            vec!["spar", "run", "42", "--quiet"],
            vec!["spar", "resume", "--quiet"],
            vec!["spar", "init", "-q"],
        ] {
            assert!(Cli::parse_from(&argv).quiet, "{argv:?}");
        }
        assert!(!Cli::parse_from(["spar", "run", "42"]).quiet);
    }

    #[test]
    fn several_issue_numbers_are_accepted() {
        let cli = Cli::parse_from(["spar", "run", "42", "51", "60"]);
        match cli.command {
            Command::Run { issues, .. } => assert_eq!(vec![42, 51, 60], issues),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn issue_numbers_and_flags_can_be_interleaved() {
        let cli = Cli::parse_from(["spar", "run", "42", "--auto-merge", "51"]);
        match cli.command {
            Command::Run {
                issues, loop_flags, ..
            } => {
                assert_eq!(vec![42, 51], issues);
                assert!(loop_flags.auto_merge);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn every_command_that_reads_a_config_accepts_one() {
        for argv in [
            vec!["spar", "run", "42"],
            vec!["spar", "triage"],
            vec!["spar", "resume"],
            vec!["spar", "followup"],
            vec!["spar", "checkin"],
            vec!["spar", "split"],
            vec!["spar", "brainstorm"],
            vec!["spar", "listen"],
            vec!["spar", "clean"],
            vec!["spar", "doctor"],
        ] {
            let mut full = argv.clone();
            full.extend(["--config", "other.toml"]);
            let cli = Cli::parse_from(&full);
            let config = match cli.command {
                Command::Run { common, .. }
                | Command::Triage { common, .. }
                | Command::Resume { common, .. }
                | Command::Followup { common, .. }
                | Command::Split { common, .. }
                | Command::Brainstorm { common, .. }
                | Command::Listen { common, .. }
                | Command::Checkin { common, .. } => common.config,
                Command::Clean { config, .. } | Command::Doctor { config } => config,
                other => panic!("{other:?}"),
            };
            assert_eq!(Some(PathBuf::from("other.toml")), config, "{argv:?}");
        }
    }

    #[test]
    fn auto_merge_is_off_unless_asked_for() {
        let cli = Cli::parse_from(["spar", "run"]);
        match cli.command {
            Command::Run { loop_flags, .. } => assert!(!loop_flags.auto_merge),
            other => panic!("{other:?}"),
        }
    }

    /// The flag reaches resume as well as run, which is what makes "stop, edit
    /// the config, carry on with something extra to say" a thing you can do.
    #[test]
    fn every_command_that_reads_a_config_takes_instructions() {
        // `followup` is given no number, because it takes none: its entries
        // have no identity a person could type.
        for argv in [
            vec!["spar", "run", "7", "--instructions", "Do not wait for CI."],
            vec![
                "spar",
                "triage",
                "7",
                "--instructions",
                "Do not wait for CI.",
            ],
            vec![
                "spar",
                "resume",
                "7",
                "--instructions",
                "Do not wait for CI.",
            ],
            vec![
                "spar",
                "review",
                "7",
                "--instructions",
                "Do not wait for CI.",
            ],
            vec!["spar", "followup", "--instructions", "Do not wait for CI."],
            vec![
                "spar",
                "checkin",
                "7",
                "--instructions",
                "Do not wait for CI.",
            ],
            vec![
                "spar",
                "split",
                "7",
                "--instructions",
                "Do not wait for CI.",
            ],
            vec![
                "spar",
                "brainstorm",
                "a",
                "subject",
                "--instructions",
                "Do not wait for CI.",
            ],
            vec![
                "spar",
                "listen",
                "7",
                "--instructions",
                "Do not wait for CI.",
            ],
        ] {
            let parsed = Cli::parse_from(&argv);
            let common = match parsed.command {
                Command::Run { common, .. }
                | Command::Triage { common, .. }
                | Command::Resume { common, .. }
                | Command::Review { common, .. }
                | Command::Followup { common, .. }
                | Command::Split { common, .. }
                | Command::Brainstorm { common, .. }
                | Command::Listen { common, .. }
                | Command::Checkin { common, .. } => common,
                other => panic!("{other:?}"),
            };
            assert_eq!(
                Some("Do not wait for CI."),
                common.instructions.as_deref(),
                "{argv:?}"
            );
        }
    }

    #[test]
    fn the_two_close_skipped_flags_are_mutually_exclusive() {
        assert!(
            Cli::try_parse_from(["spar", "run", "--close-skipped", "--no-close-skipped"]).is_err()
        );
    }

    /// Only `run` triages, so only `run` can decline an issue. Accepting the
    /// flag on `resume` would silently do nothing.
    #[test]
    fn close_skipped_is_offered_only_where_it_means_something() {
        assert!(Cli::try_parse_from(["spar", "run", "--close-skipped"]).is_ok());
        assert!(Cli::try_parse_from(["spar", "run", "--no-close-skipped"]).is_ok());
        // `followup` triages what it files, so it can decline it too.
        assert!(Cli::try_parse_from(["spar", "followup", "--close-skipped"]).is_ok());
        assert!(Cli::try_parse_from(["spar", "resume", "--close-skipped"]).is_err());
        assert!(Cli::try_parse_from(["spar", "review", "--close-skipped"]).is_err());
        assert!(Cli::try_parse_from(["spar", "triage", "--close-skipped"]).is_err());
    }

    /// The subject is prose, so it is taken as words rather than one quoted
    /// string, and none at all means the repository itself.
    #[test]
    fn brainstorm_takes_words_or_nothing() {
        match Cli::parse_from(["spar", "brainstorm", "novel", "uses", "of", "script"]).command {
            Command::Brainstorm { topic, ideas, .. } => {
                assert_eq!(vec!["novel", "uses", "of", "script"], topic);
                assert_eq!(5, ideas);
            }
            other => panic!("{other:?}"),
        }
        match Cli::parse_from(["spar", "brainstorm", "--ideas", "3", "--max-rounds", "2"]).command {
            Command::Brainstorm {
                topic,
                ideas,
                max_rounds,
                ..
            } => {
                assert!(topic.is_empty());
                assert_eq!(3, ideas);
                assert_eq!(Some(2), max_rounds);
            }
            other => panic!("{other:?}"),
        }
    }

    /// `--from` files what a saved session says and runs nothing, so it means
    /// nothing without `--file-issues`, and there is no session to write with
    /// `--out`.
    #[test]
    fn filing_from_a_saved_session_needs_file_issues_and_writes_no_session() {
        assert!(Cli::try_parse_from(["spar", "brainstorm", "--from", "s.md"]).is_err());
        assert!(
            Cli::try_parse_from(["spar", "brainstorm", "--from", "s.md", "--file-issues"]).is_ok()
        );
        assert!(Cli::try_parse_from([
            "spar",
            "brainstorm",
            "--from",
            "s.md",
            "--file-issues",
            "--out",
            "t.md"
        ])
        .is_err());
        assert!(
            Cli::try_parse_from(["spar", "brainstorm", "x", "--out", "t.md", "--file-issues"])
                .is_ok()
        );
    }

    /// An entry in the follow-up queue has no number and its title is prose, so
    /// a number on the command line could only be silently ignored.
    #[test]
    fn followup_takes_no_numbers() {
        assert!(Cli::try_parse_from(["spar", "followup"]).is_ok());
        assert!(Cli::try_parse_from(["spar", "followup", "42"]).is_err());
    }

    /// `--screen-only` stops before `--file-only` does, so asking for both says
    /// nothing about where to stop.
    #[test]
    fn the_two_stopping_points_are_mutually_exclusive() {
        assert!(Cli::try_parse_from(["spar", "followup", "--screen-only"]).is_ok());
        assert!(Cli::try_parse_from(["spar", "followup", "--file-only"]).is_ok());
        assert!(Cli::try_parse_from(["spar", "followup", "--screen-only", "--file-only"]).is_err());
    }

    #[test]
    fn the_close_skipped_pair_resolves_to_a_tristate() {
        let read = |argv: &[&str]| match Cli::parse_from(argv).command {
            Command::Run { triage_flags, .. } => {
                match (triage_flags.close_skipped, triage_flags.no_close_skipped) {
                    (true, _) => Some(true),
                    (_, true) => Some(false),
                    _ => None,
                }
            }
            other => panic!("{other:?}"),
        };
        assert_eq!(None, read(&["spar", "run"]));
        assert_eq!(Some(true), read(&["spar", "run", "--close-skipped"]));
        assert_eq!(Some(false), read(&["spar", "run", "--no-close-skipped"]));
    }

    #[test]
    fn the_default_limit_is_twenty() {
        let cli = Cli::parse_from(["spar", "run"]);
        match cli.command {
            Command::Run { common, .. } => assert_eq!(20, common.limit),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_scrub_filter_subcommand_is_hidden_but_reachable() {
        assert!(matches!(
            Cli::parse_from(["spar", "scrub-filter"]).command,
            Command::ScrubFilter
        ));
        let help = Cli::command().render_long_help().to_string();
        assert!(
            !help.contains("scrub-filter"),
            "it is plumbing, not a command"
        );
    }

    #[test]
    fn review_takes_pr_numbers_and_a_dry_run() {
        let cli = Cli::parse_from(["spar", "review", "101", "102", "--dry-run"]);
        match cli.command {
            Command::Review { items, dry_run, .. } => {
                assert_eq!(vec![101, 102], items);
                assert!(dry_run);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn review_posts_unless_told_not_to() {
        match Cli::parse_from(["spar", "review", "101"]).command {
            Command::Review { dry_run, .. } => assert!(!dry_run),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn review_with_no_numbers_is_allowed() {
        match Cli::parse_from(["spar", "review"]).command {
            Command::Review { items, .. } => assert!(items.is_empty()),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn review_takes_its_own_round_budget() {
        match Cli::parse_from(["spar", "review", "101", "--max-rounds", "2"]).command {
            Command::Review { max_rounds, .. } => assert_eq!(Some(2), max_rounds),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn checkin_takes_pr_numbers_and_a_dry_run() {
        match Cli::parse_from(["spar", "checkin", "108", "112", "--dry-run"]).command {
            Command::Checkin { items, dry_run, .. } => {
                assert_eq!(vec![108, 112], items);
                assert!(dry_run);
            }
            other => panic!("{other:?}"),
        }
        match Cli::parse_from(["spar", "checkin"]).command {
            Command::Checkin { items, dry_run, .. } => {
                assert!(items.is_empty());
                assert!(!dry_run);
            }
            other => panic!("{other:?}"),
        }
    }

    /// `--auto-merge` must not exist on the one command whose input is written
    /// by somebody else, and `--max-rounds` would be worse than useless: the
    /// judgement is two passes by construction, so `--max-rounds 1` could only
    /// mean "let one agent decide alone", which removes the one thing standing
    /// between a stranger's comment and a push.
    #[test]
    fn checkin_offers_no_flag_that_would_weaken_the_pair() {
        assert!(Cli::try_parse_from(["spar", "checkin", "--auto-merge"]).is_err());
        assert!(Cli::try_parse_from(["spar", "checkin", "--max-rounds", "1"]).is_err());
        assert!(Cli::try_parse_from(["spar", "checkin", "--absorb", "1"]).is_err());
        assert!(Cli::try_parse_from(["spar", "checkin", "--close-skipped"]).is_err());
        // What it does offer.
        assert!(Cli::try_parse_from(["spar", "checkin", "--reply-only"]).is_ok());
        assert!(Cli::try_parse_from(["spar", "checkin", "--any-author"]).is_ok());
        assert!(Cli::try_parse_from(["spar", "checkin", "--again"]).is_ok());
        assert!(Cli::try_parse_from(["spar", "checkin", "--keep-worktrees"]).is_ok());
    }

    #[test]
    fn review_takes_verdict_and_recheck_flags_and_neither_by_default() {
        match Cli::parse_from(["spar", "review", "108", "--verdict", "--recheck"]).command {
            Command::Review {
                items,
                verdict,
                recheck,
                ..
            } => {
                assert_eq!(vec![108], items);
                assert!(verdict);
                assert!(recheck);
            }
            other => panic!("{other:?}"),
        }
        match Cli::parse_from(["spar", "review", "108"]).command {
            Command::Review {
                verdict, recheck, ..
            } => {
                assert!(!verdict);
                assert!(!recheck);
            }
            other => panic!("{other:?}"),
        }
        assert!(Cli::try_parse_from(["spar", "checkin", "108", "--verdict"]).is_err());
    }

    #[test]
    fn listen_takes_numbers_once_dry_run_and_since() {
        match Cli::parse_from([
            "spar",
            "listen",
            "108",
            "42",
            "--once",
            "--dry-run",
            "--since",
            "2h",
        ])
        .command
        {
            Command::Listen {
                items,
                once,
                dry_run,
                since,
                ..
            } => {
                assert_eq!(vec![108, 42], items);
                assert!(once);
                assert!(dry_run);
                assert_eq!(Some("2h".to_string()), since);
            }
            other => panic!("{other:?}"),
        }
        match Cli::parse_from(["spar", "listen"]).command {
            Command::Listen {
                items,
                once,
                dry_run,
                since,
                common,
            } => {
                assert!(items.is_empty());
                assert!(!once);
                assert!(!dry_run);
                assert_eq!(None, since);
                assert_eq!(20, common.limit);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn resume_takes_a_next_override() {
        let cli = Cli::parse_from(["spar", "resume", "108", "--next", "codex"]);
        match cli.command {
            Command::Resume {
                prs, next_actor, ..
            } => {
                assert_eq!(vec![108], prs);
                assert_eq!(Some("codex".to_string()), next_actor);
            }
            other => panic!("{other:?}"),
        }
    }
}

#[cfg(test)]
mod absorb_tests {
    use super::*;

    #[test]
    fn absorb_is_off_unless_asked_for() {
        match Cli::parse_from(["spar", "run"]).command {
            Command::Run { loop_flags, .. } => assert_eq!(None, loop_flags.absorb),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn absorb_takes_a_wave_count() {
        match Cli::parse_from(["spar", "run", "--absorb", "2"]).command {
            Command::Run { loop_flags, .. } => assert_eq!(Some(2), loop_flags.absorb),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn absorb_is_only_offered_where_issues_are_worked() {
        assert!(Cli::try_parse_from(["spar", "run", "--absorb", "1"]).is_ok());
        assert!(Cli::try_parse_from(["spar", "resume", "--absorb", "1"]).is_ok());
        assert!(Cli::try_parse_from(["spar", "review", "--absorb", "1"]).is_err());
        // `split` decomposes and stops, so there is nothing for a wave of newly
        // filed issues to be absorbed into.
        assert!(Cli::try_parse_from(["spar", "split", "--absorb", "1"]).is_err());
    }
}

#[cfg(test)]
mod split_tests {
    use super::*;

    #[test]
    fn split_takes_numbers_of_either_kind() {
        match Cli::parse_from(["spar", "split", "10", "12"]).command {
            Command::Split { items, .. } => assert_eq!(vec![10, 12], items),
            other => panic!("{other:?}"),
        }
    }

    /// The bare form means both kinds, which no other command does, so it has
    /// to be allowed to take nothing.
    #[test]
    fn split_with_no_numbers_is_allowed() {
        match Cli::parse_from(["spar", "split"]).command {
            Command::Split {
                items,
                dry_run,
                again,
                ..
            } => {
                assert!(items.is_empty());
                assert!(!dry_run);
                assert!(!again);
            }
            other => panic!("{other:?}"),
        }
    }

    /// A wrong split is N issues to close, a checklist to strip out of
    /// somebody's body, and branches and pull requests to delete, so the read
    /// only half is not optional.
    #[test]
    fn split_can_be_told_to_write_nothing() {
        match Cli::parse_from(["spar", "split", "10", "--dry-run"]).command {
            Command::Split { dry_run, .. } => assert!(dry_run),
            other => panic!("{other:?}"),
        }
    }

    /// The flag `checkin` established for exactly this: do it again on
    /// something spar already dealt with.
    #[test]
    fn split_can_be_told_to_split_something_it_already_split() {
        match Cli::parse_from(["spar", "split", "10", "--again"]).command {
            Command::Split { again, .. } => assert!(again),
            other => panic!("{other:?}"),
        }
    }

    /// It picks for itself when given nothing, so it takes both of the flags
    /// that govern picking, and its config like everything else.
    #[test]
    fn split_takes_the_flags_that_govern_picking() {
        match Cli::parse_from([
            "spar",
            "split",
            "--limit",
            "5",
            "--min-number",
            "480",
            "--config",
            "other.toml",
        ])
        .command
        {
            Command::Split { common, .. } => {
                assert_eq!(5, common.limit);
                assert_eq!(Some(480), common.min_number);
                assert_eq!(Some(PathBuf::from("other.toml")), common.config);
            }
            other => panic!("{other:?}"),
        }
    }

    /// `split` decomposes and stops. A flag that implied it works, reviews, or
    /// merges anything would be a flag that does nothing.
    #[test]
    fn split_offers_no_flag_that_would_make_it_a_second_run() {
        for flag in [
            vec!["--auto-merge"],
            vec!["--max-rounds", "2"],
            vec!["--close-skipped"],
            vec!["--no-close-skipped"],
            vec!["--keep-worktrees"],
        ] {
            let mut argv = vec!["spar", "split", "10"];
            argv.extend(flag.iter().copied());
            assert!(Cli::try_parse_from(&argv).is_err(), "{argv:?}");
        }
    }
}

#[cfg(test)]
mod min_number_tests {
    use super::*;

    fn read(argv: &[&str]) -> Option<i64> {
        match Cli::parse_from(argv).command {
            Command::Run { common, .. }
            | Command::Triage { common, .. }
            | Command::Resume { common, .. }
            | Command::Review { common, .. }
            | Command::Followup { common, .. }
            | Command::Split { common, .. }
            | Command::Listen { common, .. }
            | Command::Checkin { common, .. } => common.min_number,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn there_is_no_floor_unless_one_is_asked_for() {
        assert_eq!(None, read(&["spar", "run"]));
    }

    #[test]
    fn every_command_that_picks_for_itself_accepts_a_floor() {
        for cmd in [
            "run", "triage", "resume", "review", "checkin", "split", "listen",
        ] {
            assert_eq!(
                Some(480),
                read(&["spar", cmd, "--min-number", "480"]),
                "{cmd}"
            );
        }
    }
}

#[cfg(test)]
mod run_targets_tests {
    use super::*;

    /// `(issue, pr)` pairs, as each pull request's closing issues.
    fn covered(pairs: &[(i64, i64)]) -> BTreeMap<i64, Vec<i64>> {
        let mut covered: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
        for (issue, pr) in pairs {
            covered.entry(*pr).or_default().push(*issue);
        }
        covered
    }

    /// `spar run 42 70`, where PR #70 closes #41 first and #42 second. The
    /// pull request is reviewed against #42, the one asked for.
    #[test]
    fn a_named_pull_request_is_judged_against_the_named_issue_it_closes() {
        let closes = covered(&[(41, 70), (42, 70)]);

        assert_eq!(vec![42], named_issues_on(70, &[42], &closes));
    }

    #[test]
    fn a_named_pull_request_closing_no_named_issue_has_none() {
        let closes = covered(&[(41, 70)]);

        assert!(named_issues_on(70, &[42], &closes).is_empty());
        assert!(named_issues_on(71, &[41], &closes).is_empty());
    }

    /// Each pull request closing the same named issue is judged against it.
    #[test]
    fn two_named_pull_requests_closing_one_named_issue_both_have_it() {
        let closes = covered(&[(42, 70), (42, 71)]);

        assert_eq!(vec![42], named_issues_on(70, &[42], &closes));
        assert_eq!(vec![42], named_issues_on(71, &[42], &closes));
        assert!(issues_not_on_named_prs(&[42], &closes).is_empty());
    }

    /// The run this comes from: `spar run 786 783 784 771`, where #786 is the
    /// pull request an earlier run opened for #772. Naming it is how a person
    /// says "finish this one", and it used to be worked last, behind three
    /// issues' full implement and review loops.
    #[test]
    fn an_issue_its_named_pull_request_closes_is_not_worked_again() {
        let kept = issues_not_on_named_prs(&[772, 783, 784], &covered(&[(772, 786)]));

        assert_eq!(vec![783, 784], kept);
    }

    #[test]
    fn an_issue_no_named_pull_request_closes_is_still_worked() {
        let kept = issues_not_on_named_prs(&[783, 784, 771], &covered(&[(772, 786)]));

        assert_eq!(vec![783, 784, 771], kept);
    }

    #[test]
    fn without_named_pull_requests_all_issues_are_still_worked() {
        let kept = issues_not_on_named_prs(&[772, 783], &covered(&[]));

        assert_eq!(vec![772, 783], kept);
    }

    /// One pull request can close several issues, and all of them belong to it.
    #[test]
    fn every_issue_one_pull_request_closes_is_taken_by_it() {
        let kept = issues_not_on_named_prs(&[771, 772, 783], &covered(&[(771, 786), (772, 786)]));

        assert_eq!(vec![783], kept);
    }
}

#[cfg(test)]
mod code_tests {
    use super::*;

    #[test]
    fn code_requires_a_prompt_and_exclusive_preview_modes() {
        assert!(Cli::try_parse_from(["spar", "code"]).is_err());
        assert!(
            Cli::try_parse_from(["spar", "code", "Add export", "--dry-run", "--file-only"])
                .is_err()
        );
        assert!(Cli::try_parse_from(["spar", "code", "Add export", "--dry-run"]).is_ok());
        assert!(Cli::try_parse_from(["spar", "code", "Add export", "--file-only"]).is_ok());
    }

    #[test]
    fn code_takes_words_and_the_normal_run_options() {
        let cli = Cli::parse_from([
            "spar",
            "code",
            "Add",
            "CSV",
            "export",
            "--repo",
            "/tmp/project",
            "--config",
            "project.toml",
            "--first",
            "b",
            "--base",
            "develop",
            "--instructions",
            "Keep the format stable",
            "--max-rounds",
            "5",
            "--auto-merge",
            "--absorb",
            "1",
            "--keep-worktrees",
            "--no-worktrees",
            "--no-close-skipped",
            "--retriage",
            "--plan-out",
            "code-plan.json",
        ]);
        match cli.command {
            Command::Code {
                prompt,
                common,
                loop_flags,
                triage_flags,
                plan_out,
                no_worktrees,
                dry_run,
                file_only,
            } => {
                assert_eq!(prompt, ["Add", "CSV", "export"]);
                assert_eq!(common.repo, PathBuf::from("/tmp/project"));
                assert_eq!(common.config, Some(PathBuf::from("project.toml")));
                assert_eq!(common.first.as_deref(), Some("b"));
                assert_eq!(common.base.as_deref(), Some("develop"));
                assert_eq!(
                    common.instructions.as_deref(),
                    Some("Keep the format stable")
                );
                assert_eq!(loop_flags.max_rounds, Some(5));
                assert_eq!(loop_flags.absorb, Some(1));
                assert!(loop_flags.auto_merge && loop_flags.keep_worktrees);
                assert!(triage_flags.no_close_skipped && triage_flags.retriage);
                assert_eq!(plan_out, PathBuf::from("code-plan.json"));
                assert!(no_worktrees);
                assert!(!dry_run && !file_only);
            }
            other => panic!("{other:?}"),
        }
    }
}

#[cfg(test)]
mod settings_block_tests {
    use super::*;

    /// The value a config line offers, with its trailing note removed. Quote
    /// aware, since a note is free to contain a `#` and several do.
    fn written(line: &str) -> String {
        let after = line.split_once('=').expect("an assignment").1;
        let mut quoted = false;
        for (i, c) in after.char_indices() {
            match c {
                '"' => quoted = !quoted,
                '#' if !quoted => return after[..i].trim().to_string(),
                _ => {}
            }
        }
        after.trim().to_string()
    }

    fn line_for(text: &str, key: &str) -> String {
        text.lines()
            .find(|l| {
                let bare = l.trim_start().trim_start_matches('#').trim_start();
                bare.starts_with(&format!("{key} ")) || bare.starts_with(&format!("{key}="))
            })
            .unwrap_or_else(|| panic!("{key} is not offered at all:\n{text}"))
            .to_string()
    }

    /// The guard that was missing. Every number in the generated config used to
    /// be typed in beside its comment, which is a second copy of a default that
    /// lives in the code, and the copies stopped agreeing: it offered a title
    /// budget of 90 against a real 140, a body of 900 against 8000, and three
    /// more like it. Uncommenting one to see what it did cut every comment spar
    /// posts to a fifth of its length.
    #[test]
    fn every_value_it_offers_is_the_default_it_actually_has() {
        let text = settings_block("claude");
        for option in config::known_options() {
            // The effort words are per CLI, so the schedule's are examples of
            // what one accepts rather than defaults. There is no default
            // effort: an agent that names none uses its own CLI's.
            if option.section == "loop.effort_schedule" {
                continue;
            }
            let line = line_for(&text, &option.key);
            assert_eq!(
                option.default,
                written(&line),
                "the generated config offers `{}`, but the default is {}",
                line.trim(),
                option.default
            );
        }
    }

    /// `doctor` reports what a config does not mention, so a generated one
    /// should send nobody to that list on the day it was written. pr_comments
    /// was missing from it for exactly that long.
    #[test]
    fn it_offers_every_option_the_parser_knows_about() {
        let text = settings_block("claude");
        let missing: Vec<String> = config::unmentioned_options(&text)
            .into_iter()
            .map(|o| format!("[{}] {}", o.section, o.key))
            .collect();
        assert!(missing.is_empty(), "not offered: {}", missing.join(", "));
    }

    /// The strongest of these: every line the file suggests has to be a line
    /// that works. A commented option is an invitation to uncomment it, and one
    /// that then fails to load is worse than never having offered it.
    #[test]
    fn every_option_it_offers_can_be_uncommented_and_still_load() {
        let mut text = String::from(
            "[agents.claude]\ncommand = [\"claude\"]\n\n\
             [agents.codex]\ncommand = [\"codex\"]\n\n",
        );
        for line in settings_block("claude").lines() {
            text.push_str(uncomment(line).unwrap_or(line));
            text.push('\n');
        }
        let cfg = config::parse(&text).expect("a config of its own suggestions");
        assert_eq!("claude", cfg.first_implementor);
    }

    /// A commented assignment with its `#` removed, or None for a line of
    /// prose, which stays a comment.
    fn uncomment(line: &str) -> Option<&str> {
        let bare = line.trim_start().strip_prefix('#')?.trim_start();
        // An assignment, not a wrapped note that happens to contain an `=`:
        // the key has to be one bare word.
        let key = bare.split_once('=')?.0.trim();
        let named = !key.is_empty()
            && key
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        named.then_some(bare)
    }

    #[test]
    fn the_agent_that_goes_first_is_the_one_that_was_chosen() {
        assert!(settings_block("codex").contains("first_implementor = \"codex\""));
    }

    /// Every line starts at the margin, and an option's note sits above the
    /// option rather than beside it. Beside meant three different columns in
    /// one file, and a note that wrapped left the reader tracking indentation
    /// to work out which setting it belonged to.
    #[test]
    fn a_note_sits_above_the_option_it_describes() {
        let text = settings_block("claude");
        assert!(
            text.lines().all(|l| l.chars().count() <= 80),
            "a line runs off the edge:\n{text}"
        );
        assert!(
            text.lines().all(|l| !l.starts_with(' ')),
            "a line is indented, so the columns are back:\n{text}"
        );

        // The line before an option carries its note, not another option.
        let lines: Vec<&str> = text.lines().collect();
        let at = lines
            .iter()
            .position(|l| l.starts_with("max_rounds"))
            .expect("max_rounds");
        assert!(lines[at - 1].starts_with('#'), "{:?}", lines[at - 1]);
        assert!(
            lines[at - 1].contains("lifetime cap"),
            "the note above it is the end of its own note: {:?}",
            lines[at - 1]
        );
    }

    /// A note reads as a sentence now that it leads rather than trails.
    #[test]
    fn every_note_starts_as_a_sentence() {
        for (_, key, note) in LOOP_OPTIONS
            .iter()
            .chain(STYLE_OPTIONS)
            .chain(LISTEN_OPTIONS)
        {
            let first = note.chars().next().expect("a note");
            assert!(
                first.is_uppercase(),
                "{key} reads as a margin scribble rather than a sentence: {note}"
            );
        }
    }
}

#[cfg(test)]
mod agent_block_tests {
    use super::*;

    fn spec(models: &[&str], efforts: &[&str]) -> config::AgentSpec {
        let mut spec: config::AgentSpec =
            toml::Value::Table(toml::from_str("command = [\"x\"]").expect("a minimal preset"))
                .try_into()
                .expect("builds");
        spec.models = models.iter().map(|s| s.to_string()).collect();
        spec.efforts = efforts.iter().map(|s| s.to_string()).collect();
        spec
    }

    /// A placeholder is not a working value. `# effort = "..."` was written for
    /// every preset that lists no efforts, and taking the file at its word by
    /// uncommenting it passes `...` to the CLI as a real setting.
    #[test]
    fn an_option_with_no_hints_is_left_out_rather_than_guessed_at() {
        let block = agent_block("cursor", &spec(&["composer-2.5", "auto"], &[]), "grok");
        assert!(!block.contains("..."), "{block}");
        assert!(!block.contains("effort"), "{block}");
        assert!(block.contains("# model = \"composer-2.5\""), "{block}");
    }

    /// Each option is introduced by its own line, so a block with no effort
    /// setting never mentions one.
    #[test]
    fn only_the_options_that_follow_are_introduced() {
        let model_only = agent_block("cursor", &spec(&["auto"], &[]), "grok");
        assert!(model_only.contains("Omit model to use"), "{model_only}");
        assert!(!model_only.contains("Omit effort"), "{model_only}");

        let both = agent_block("claude", &spec(&["fable"], &["high"]), "grok");
        assert!(both.contains("Omit model to use"), "{both}");
        assert!(both.contains("Omit effort to use"), "{both}");
    }

    /// A preset with no hints at all still has to produce a loadable block.
    #[test]
    fn a_preset_with_no_hints_still_writes_a_usable_block() {
        let block = agent_block("aider", &spec(&[], &[]), "grok");
        assert!(!block.contains("..."), "{block}");
        assert!(!block.contains("Omit"), "{block}");
        assert!(
            block.starts_with("[agents.aider]\npreset = \"aider\"\n"),
            "{block}"
        );
        // What the block does still carry is unaffected.
        assert!(block.contains("[agents.aider.fallback]"), "{block}");
        assert!(block.contains("# timeout = "), "{block}");
    }

    /// The timeout comes from the spec rather than a number typed into the
    /// generator, for the reason the [loop] block learned the hard way.
    #[test]
    fn the_timeout_offered_is_the_one_the_agent_would_use() {
        let mut spec = spec(&["a"], &[]);
        spec.timeout = 7200;
        assert!(
            agent_block("custom", &spec, "grok").contains("# timeout = 7200"),
            "the generator kept its own copy"
        );
    }

    /// Alternatives are named, and a single choice is not dressed up as one.
    #[test]
    fn alternatives_are_listed_only_when_there_are_any() {
        assert!(
            agent_block("a", &spec(&["one", "two"], &[]), "grok").contains("One of: one | two.")
        );
        let single = agent_block("b", &spec(&["only"], &[]), "grok");
        assert!(!single.contains("One of:"), "{single}");
    }

    /// The preset's own note is about the pair, so it appears once above them
    /// rather than under each, which put a sentence about models beneath the
    /// effort line.
    #[test]
    fn the_presets_note_is_said_once() {
        let mut spec = spec(&["m1", "m2"], &["e1", "e2"]);
        spec.options_note = Some("Check the current sets with: mytool --help".into());
        let block = agent_block("mytool", &spec, "grok");
        assert_eq!(
            1,
            block.matches("Check the current sets").count(),
            "{block}"
        );
    }

    #[test]
    fn backups_prefer_an_installed_cli_independent_of_both_agents() {
        let pair = ["claude", "codex"];
        assert_eq!("grok", suggested_fallback(&pair, &pair));
        assert_eq!("grok", suggested_fallback(&pair, &["cursor", "grok"]));
        assert_eq!("cursor", suggested_fallback(&pair, &["cursor"]));
        assert_eq!("gemini", suggested_fallback(&pair, &["gemini"]));
        assert_eq!("gemini-agy", suggested_fallback(&pair, &["gemini-agy"]));
        let installed = ["gemini", "gemini-agy", "grok", "cursor", "codex"];
        for google in ["gemini", "gemini-agy"] {
            for other in ["cursor", "grok"] {
                assert_eq!("codex", suggested_fallback(&[google, other], &installed));
            }
        }
    }

    #[test]
    fn the_block_names_the_suggested_fallback() {
        let block = agent_block("codex", &spec(&[], &[]), "gemini");
        assert!(
            block.contains("# [agents.codex.fallback]\n# preset = \"gemini\""),
            "{block}"
        );
    }
}

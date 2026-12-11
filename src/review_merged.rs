//! Reviewing a pull request after it has merged.
//!
//! Before the merge a review has somewhere to go: the pull request, and an
//! author who can answer it. After the merge there is neither. A comment on a
//! merged pull request is read by nobody, and nothing holds anything up any
//! more. What is left is the code, and a defect found in it is work somebody
//! has to pick up, so a finding here becomes a follow-up, recorded the way
//! `followups` says: an issue, a note in `.spar/followups.md`, or nothing. The
//! pull request is never written to.
//!
//! The reviewers read the base branch as it is now, with the diff GitHub showed
//! for the pull request in front of them. Reading the merge commit instead
//! would report what a later commit already fixed, which is the one finding
//! certain to waste a maintainer's time. Otherwise it is the three phases of
//! [`crate::review_only`]: two independent reviews, each ruling on what only
//! the other raised, and whoever raised a rejected point answering for it.
//!
//! A review that recorded everything it meant to leaves a record, so a sweep
//! of merged pull requests walks back through them one run at a time rather
//! than reading the newest again.

use crate::agent::Agent;
use crate::clock;
use crate::config::{Call, Config};
use crate::error::Result;
use crate::model::{
    Followup, IssueRun, Judged, MergedReviewRecord, RecordedFinding, Review, Severity, Standing,
    Status, MERGED_REVIEW_RECORD_VERSION,
};
use crate::repo::{Landed, Repo, FOLLOWUP_MARKER};
use crate::review::{file_followup_found, followup_body, issue_report};
use crate::review_only::{
    attestation, base_of, collect_answers, concurrently, context_for, corroborate, cross_check,
    disputed_section, failed_run, names_of, plural, settle, short,
};
use crate::style::{self, Style};
use crate::template::fill;
use crate::{bail, log, logdim, logwarn, schema};

const MERGED_PROMPT: &str = "\
Pull request #{number} merged into `{base}`: {title}
{context}
It has already merged, so nothing you find holds anything up. Each finding that
stands is recorded as an issue somebody picks up cold, and that is the bar: a
defect worth their time, not an observation.

What it changed is `git diff {fork} {head}`, the diff GitHub showed for it. It
merged as {merge}. Your checkout is detached at `{base_ref}` as it is now,
{tip}, which holds that change and whatever landed after it. Inspect the change
with git, then read the code around it at HEAD. Do not review only the diff.

Report only what is wrong at HEAD. Something this pull request got wrong that a
later commit has since fixed is not a finding, so check each one against HEAD
before you report it, and give its location at HEAD.

Review thoroughly: correctness, edge cases, error handling, security, and
whether the change actually does what it claims.

Label every finding by severity, and be honest about which is which:
- blocking: a defect worth fixing soon, such as wrong results, lost data, a
  crash, or a security hole.
- non-blocking: a real defect smaller than that.
- nit: style or taste. {nits}

Confirm anything you label blocking before you label it. Run the code,
reproduce the failure, or point at the exact line that breaks, and say in the
detail what you did to confirm it. If you suspect a problem but could not
confirm it, say so and label it non-blocking.

Fill problem, reproduction, impact and expected for every finding, since each
one becomes an issue. Set in_scope=false for a real defect at HEAD that this
pull request did not bring in. Set upstream only for a defect you confirmed is
in a dependency's own code, not in how this repository uses it; it is then
recorded with that project instead. next_action is not used in this mode; set
it to hand_back.

This call reads and nothing else. Do not edit the code, do not commit, and do
not push. The other reviewer is working in this same checkout right now. Put
any scratch file, a reproduction test included, under the system temporary
directory, not in the working tree.";

/// How a review after the merge runs.
#[derive(Debug, Clone, Copy, Default)]
pub struct MergedOpts {
    /// Print what would be recorded and save it as a queue, record nothing.
    pub dry_run: bool,
}

/// Review what a merged pull request landed, and record what is still wrong.
pub fn review_merged_pr(
    agents: &[Agent],
    cfg: &Config,
    repo: &Repo,
    number: i64,
    opts: MergedOpts,
) -> IssueRun {
    match review_inner(agents, cfg, repo, number, opts) {
        Ok(state) => state,
        Err(e) => {
            log!("PR #{number} review after merge failed: {e}");
            failed_run(number, e)
        }
    }
}

fn review_inner(
    agents: &[Agent],
    cfg: &Config,
    repo: &Repo,
    number: i64,
    opts: MergedOpts,
) -> Result<IssueRun> {
    let (pr, facts) = repo.merged_pr_view(number)?;
    if pr.is_open() {
        bail!("PR #{number} is open, not merged. `spar review {number}` reviews it as it stands");
    }
    if !pr.is_merged() {
        bail!("PR #{number} was closed without merging, so nothing of it landed");
    }
    if let Some(earlier) = repo.read_merged_review_record(number) {
        logdim!(
            "PR #{number} was reviewed after it merged on {}; reading it again since it was named",
            earlier.reviewed_at
        );
    }
    let base = base_of(cfg, &pr);
    let mut state = IssueRun::new(number, pr.title.clone());
    state.pr = Some(pr.url.clone());

    let started = clock::now_secs();
    let landed = repo.landed(number, &base, &facts)?;
    let Some(checkpoint) = landed.checkout.checkpoint() else {
        bail!("the checkout for PR #{number} was not set up to be read on its own");
    };
    let work_dir = landed.checkout.path();
    log!(
        "PR #{number}: {} reviewing what it landed, against {} at {}",
        names_of(agents),
        landed.base_ref,
        short(&landed.tip)
    );

    let prompt = fill(
        MERGED_PROMPT,
        &[
            ("{number}", &number.to_string()),
            ("{base}", &base),
            ("{title}", &pr.title),
            ("{context}", &context_for(cfg, repo, &pr, None)),
            ("{fork}", short(&landed.fork)),
            ("{head}", short(&landed.head)),
            ("{merge}", short(&landed.merge)),
            ("{base_ref}", &landed.base_ref),
            ("{tip}", short(&landed.tip)),
            ("{nits}", nits_rule(cfg.loop_cfg.file_nits)),
        ],
    );
    let reviews = concurrently(agents, |a| {
        let effort = a.effort(cfg, Call::Review(1)).about(number);
        a.ask_json_alongside::<Review>(&prompt, &schema::merged_review(), work_dir, &effort)
    });
    let mut by_agent = Vec::new();
    for (name, review) in collect_answers(reviews, &mut state, number, "review")? {
        by_agent.push((name, review.findings));
    }
    settle(repo, work_dir, checkpoint, number)?;
    let mut judged = corroborate(&by_agent);
    cross_check(
        agents,
        cfg,
        repo,
        number,
        work_dir,
        checkpoint,
        &mut judged,
        by_agent.len(),
        &mut state,
    )?;

    let read = Read {
        number,
        base: &base,
        landed: &landed,
        started,
        reviewers: by_agent.len(),
    };
    if opts.dry_run {
        hold(repo, cfg, &mut state, &judged, &read);
    } else {
        record(repo, cfg, &mut state, &judged, &read);
    }
    Ok(state)
}

/// What the prompt says about nits, which depends on whether they are filed.
fn nits_rule(file_nits: bool) -> &'static str {
    if file_nits {
        "Nits are recorded too, so keep to ones worth an issue."
    } else {
        "Nits are not recorded, so leave them out unless they matter."
    }
}

/// What the reviewers read, for everything said about it afterwards.
struct Read<'a> {
    number: i64,
    base: &'a str,
    landed: &'a Landed<'a>,
    started: u64,
    reviewers: usize,
}

/// What becomes of one finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fate {
    /// Recorded the way `followups` says.
    Record,
    /// A nit, with `file_nits` off.
    Nit,
    /// The two reviewers disagree, which is a person's call, not an issue.
    Disputed,
    /// Whoever raised it withdrew it.
    Withdrawn,
}

fn fate(j: &Judged, file_nits: bool) -> Fate {
    match j.standing {
        Standing::Withdrawn => Fate::Withdrawn,
        Standing::Disputed => Fate::Disputed,
        Standing::Corroborated | Standing::Confirmed | Standing::Unverified => {
            if j.finding.severity == Severity::Nit && !file_nits {
                Fate::Nit
            } else {
                Fate::Record
            }
        }
    }
}

/// The findings to record, gravest first, so a cap on follow-ups drops the
/// least of them rather than whichever came last.
fn to_record(judged: &[Judged], file_nits: bool) -> Vec<usize> {
    let mut picked: Vec<usize> = (0..judged.len())
        .filter(|&i| fate(&judged[i], file_nits) == Fate::Record)
        .collect();
    picked.sort_by_key(|&i| std::cmp::Reverse(judged[i].finding.severity.rank()));
    picked
}

/// A finding as an issue: the report, then where it is at the commit read.
fn report_for(j: &Judged, read: &Read<'_>) -> String {
    let mut out = issue_report(&j.finding);
    let file = j.finding.file.trim();
    if !file.is_empty() {
        out.push_str(&format!(
            "\n\nAt `{file}` in `{}` at {}.",
            read.base,
            short(&read.landed.tip)
        ));
    }
    out
}

/// Where a finding was found and how well attested it is, for the issue.
fn found_line(j: &Judged, read: &Read<'_>) -> String {
    format!(
        "Found reviewing #{} after it merged, against `{}` at {}; {}.",
        read.number,
        read.base,
        short(&read.landed.tip),
        j.standing.label()
    )
}

/// Record what stands, then say what happened to each, and leave a record
/// once nothing that was meant to be recorded failed.
fn record(repo: &Repo, cfg: &Config, state: &mut IssueRun, judged: &[Judged], read: &Read<'_>) {
    let picked = to_record(judged, cfg.loop_cfg.file_nits);
    let mut outcomes: Vec<(usize, Followup)> = Vec::new();
    for &i in &picked {
        let j = &judged[i];
        let report = report_for(j, read);
        let found = found_line(j, read);
        // Traced into a dependency: recorded with that project, and kept off
        // the list of this repository's issues.
        let upstream = j.finding.upstream.as_ref().and_then(|upstream| {
            crate::upstream::record(
                repo,
                cfg,
                upstream,
                &j.finding.title,
                &report,
                &found,
                state,
            )
        });
        let recorded = match upstream {
            Some(recorded) => recorded,
            None => {
                let recorded =
                    file_followup_found(repo, &j.finding.title, &report, &found, cfg, state);
                if let Followup::Recorded(url) = &recorded {
                    state.filed.push(url.clone());
                }
                recorded
            }
        };
        outcomes.push((i, recorded));
    }
    disputes(repo, state, judged);
    println!(
        "\n{}\n",
        summary(
            judged,
            read,
            &outcomes,
            false,
            cfg.loop_cfg.file_nits,
            &repo.style
        )
    );

    let failed = outcomes
        .iter()
        .filter(|(_, o)| matches!(o, Followup::Failed))
        .count();
    if failed > 0 {
        state.status = Status::Error;
        state.notes.push(format!(
            "{failed} finding{} could not be recorded, so this review is not on record and the \
             next `spar review --merged` reads PR #{} again",
            plural(failed),
            read.number
        ));
        return;
    }
    state.status = settled(judged, cfg.loop_cfg.file_nits);
    let record = MergedReviewRecord {
        version: MERGED_REVIEW_RECORD_VERSION,
        merge_commit: read.landed.merge.clone(),
        base: read.base.to_string(),
        read_at: read.landed.tip.clone(),
        reviewed_at: clock::rfc3339(read.started),
        findings: judged
            .iter()
            .filter(|j| j.standing != Standing::Withdrawn)
            .map(RecordedFinding::from)
            .collect(),
        recorded: outcomes
            .iter()
            .filter_map(|(_, o)| match o {
                Followup::Recorded(at) | Followup::Covered(at) => Some(at.clone()),
                Followup::Dropped(_) | Followup::Failed => None,
            })
            .collect(),
    };
    if let Err(e) = repo.write_merged_review_record(read.number, &record) {
        logdim!("could not record the review of PR #{}: {e}", read.number);
        state
            .notes
            .push(format!("the review record was not written: {e}"));
    }
}

/// A dry run: say what would be recorded, and keep it as a queue so filing it
/// later does not mean paying for the review again. No record is written, so
/// a sweep still takes it.
fn hold(repo: &Repo, cfg: &Config, state: &mut IssueRun, judged: &[Judged], read: &Read<'_>) {
    let picked = to_record(judged, cfg.loop_cfg.file_nits);
    disputes(repo, state, judged);
    state.status = settled(judged, cfg.loop_cfg.file_nits);
    println!(
        "\n{}\n",
        summary(judged, read, &[], true, cfg.loop_cfg.file_nits, &repo.style)
    );
    if picked.is_empty() {
        log!("PR #{}: dry run, nothing to record", read.number);
        return;
    }
    // A queue entry cannot name the dependency, so filing it would put it here.
    let (left_out, picked): (Vec<usize>, Vec<usize>) = picked.into_iter().partition(|&i| {
        judged[i]
            .finding
            .upstream
            .as_ref()
            .is_some_and(|u| crate::upstream::elsewhere(repo, cfg, u))
    });
    if !left_out.is_empty() {
        log!(
            "PR #{}: {} finding{} traced into a dependency left out of the draft. A run \
             without --dry-run records {} with the dependency.",
            read.number,
            left_out.len(),
            plural(left_out.len()),
            if left_out.len() == 1 { "it" } else { "them" }
        );
    }
    if picked.is_empty() {
        // An earlier dry run's draft may hold these as findings here, and
        // replaying it would file them on this repository.
        let path = repo.merged_review_draft_path(read.number);
        if let Err(e) = std::fs::remove_file(&path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                logwarn!(
                    "could not remove {}, so do not file it: {e}",
                    path.display()
                );
            }
        }
        return;
    }
    let mut queue = String::new();
    for &i in &picked {
        let j = &judged[i];
        let title = repo
            .clean_followup_title(&j.finding.title)
            .unwrap_or_else(|_| j.finding.title.trim().to_string());
        let body = followup_body(&report_for(j, read), &found_line(j, read), &repo.style);
        queue.push_str(&format!(
            "{FOLLOWUP_MARKER}\n## {}\n\n{}\n\n",
            title.trim(),
            body.trim()
        ));
    }
    let path = repo.merged_review_draft_path(read.number);
    let saved = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&path, queue));
    match saved {
        Ok(()) => log!(
            "PR #{}: dry run, nothing recorded. Saved to {}. `spar followup --file {} \
             --file-only` files it without reviewing again.",
            read.number,
            path.display(),
            path.display()
        ),
        Err(e) => logwarn!(
            "PR #{}: dry run, nothing recorded, and could not save {}: {e}",
            read.number,
            path.display()
        ),
    }
}

/// Clean when nothing stands and nothing is disputed; reviewed otherwise.
fn settled(judged: &[Judged], file_nits: bool) -> Status {
    let found = judged
        .iter()
        .any(|j| matches!(fate(j, file_nits), Fate::Record | Fate::Disputed));
    if found {
        Status::Reviewed
    } else {
        Status::Clean
    }
}

/// What the two disagree about goes in the report, since it goes nowhere else.
fn disputes(repo: &Repo, state: &mut IssueRun, judged: &[Judged]) {
    for j in judged.iter().filter(|j| j.standing == Standing::Disputed) {
        state.disputes.push(crate::model::Dispute {
            title: style::title(&j.finding.title, &repo.style),
            file: j.finding.file.clone(),
            reasoning: j.counterpoint.clone().unwrap_or_default(),
        });
    }
}

/// What a person reads in the terminal: what was recorded and where, what was
/// left out and why, and what the two disagree about.
fn summary(
    judged: &[Judged],
    read: &Read<'_>,
    outcomes: &[(usize, Followup)],
    dry_run: bool,
    file_nits: bool,
    style: &Style,
) -> String {
    let picked = to_record(judged, file_nits);
    let disputed = judged.iter().any(|j| j.standing == Standing::Disputed);
    let against = format!(
        "read against {} at {}",
        read.landed.base_ref,
        short(&read.landed.tip)
    );
    let what = format!("what #{} landed", read.number);
    let mut heading = if read.reviewers >= 2 {
        format!("Two independent reviews of {what}, {against}")
    } else {
        format!("One review of {what}, nothing cross-checked, {against}")
    };
    heading.push_str(if picked.is_empty() && !disputed {
        ", and nothing still wrong."
    } else {
        "."
    });
    let mut out = vec![heading];

    let recorded: Vec<String> = picked
        .iter()
        .map(|&i| {
            let line = finding_line(&judged[i], style);
            match outcomes.iter().find(|(at, _)| *at == i).map(|(_, o)| o) {
                Some(outcome) => format!("{line}: {}", outcome_note(outcome)),
                None => line,
            }
        })
        .collect();
    if !recorded.is_empty() {
        let label = if dry_run { "would record" } else { "recorded" };
        out.push(format!("{label}\n{}", recorded.join("\n")));
    }
    let nits: Vec<String> = judged
        .iter()
        .filter(|j| fate(j, file_nits) == Fate::Nit)
        .map(|j| finding_line(j, style))
        .collect();
    if !nits.is_empty() {
        out.push(format!(
            "nits, not recorded since file_nits is off\n{}",
            nits.join("\n")
        ));
    }
    out.extend(disputed_section(judged, style, &[]));
    out.join("\n\n")
}

fn finding_line(j: &Judged, style: &Style) -> String {
    let where_at = match j.finding.where_at() {
        "general" => String::new(),
        file => format!(" ({file})"),
    };
    format!(
        "- [{}] {}{where_at}{}",
        j.finding.severity,
        style::title(&j.finding.title, style),
        attestation(j.standing)
    )
}

fn outcome_note(outcome: &Followup) -> String {
    match outcome {
        Followup::Recorded(at) => at.clone(),
        Followup::Covered(at) => format!("already covered, {at}"),
        Followup::Dropped(why) => format!("not recorded, {why}"),
        Followup::Failed => "could not be recorded".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Finding;

    fn judged(title: &str, severity: Severity, standing: Standing) -> Judged {
        Judged {
            finding: Finding {
                severity,
                title: title.into(),
                detail: format!("{title} in detail"),
                file: "src/lib.rs:10".into(),
                ..Finding::default()
            },
            raised_by: "a".into(),
            standing,
            counterpoint: Some("the caller checks first".into()),
            defence: None,
            rated: None,
        }
    }

    #[test]
    fn what_stands_is_recorded_gravest_first_and_the_rest_is_not() {
        let all = vec![
            judged("Log wording", Severity::Nit, Standing::Corroborated),
            judged("Minor leak", Severity::NonBlocking, Standing::Unverified),
            judged("Lost write", Severity::Blocking, Standing::Confirmed),
            judged("Argued over", Severity::Blocking, Standing::Disputed),
            judged("Taken back", Severity::Blocking, Standing::Withdrawn),
        ];
        assert_eq!(vec![2, 1], to_record(&all, false));
        assert_eq!(vec![2, 1, 0], to_record(&all, true));
        assert_eq!(Status::Reviewed, settled(&all, false));
    }

    #[test]
    fn nothing_but_an_unfiled_nit_or_a_withdrawal_is_clean() {
        let all = vec![
            judged("Log wording", Severity::Nit, Standing::Corroborated),
            judged("Taken back", Severity::Blocking, Standing::Withdrawn),
        ];
        assert!(to_record(&all, false).is_empty());
        assert_eq!(Status::Clean, settled(&all, false));
        assert_eq!(Status::Reviewed, settled(&all, true));
    }

    #[test]
    fn a_dispute_is_never_recorded_and_still_needs_a_person() {
        let all = vec![judged(
            "Argued over",
            Severity::NonBlocking,
            Standing::Disputed,
        )];
        assert!(to_record(&all, true).is_empty());
        assert_eq!(Status::Reviewed, settled(&all, true));
    }

    #[test]
    fn the_prompt_says_whether_nits_are_recorded() {
        assert!(nits_rule(false).contains("not recorded"));
        assert!(!nits_rule(true).contains("not recorded"));
    }

    #[test]
    fn an_outcome_says_where_the_finding_went() {
        assert_eq!(
            "https://github.com/o/r/issues/9",
            outcome_note(&Followup::Recorded(
                "https://github.com/o/r/issues/9".into()
            ))
        );
        assert_eq!(
            "already covered, note: Lost write",
            outcome_note(&Followup::Covered("note: Lost write".into()))
        );
        assert_eq!(
            "not recorded, follow-ups are off for this repository",
            outcome_note(&Followup::Dropped("follow-ups are off for this repository"))
        );
        assert_eq!("could not be recorded", outcome_note(&Followup::Failed));
    }

    #[test]
    fn a_finding_line_names_severity_place_and_attestation() {
        let style = Style::default();
        let line = finding_line(
            &judged("Lost write", Severity::Blocking, Standing::Corroborated),
            &style,
        );
        assert_eq!("- [blocking] Lost write (src/lib.rs:10) [both]", line);
    }

    #[test]
    fn the_prompt_has_no_placeholder_left_once_filled() {
        let filled = fill(
            MERGED_PROMPT,
            &[
                ("{number}", "7"),
                ("{base}", "main"),
                ("{title}", "t"),
                ("{context}", ""),
                ("{fork}", "aaaaaaa"),
                ("{head}", "bbbbbbb"),
                ("{merge}", "ccccccc"),
                ("{base_ref}", "origin/main"),
                ("{tip}", "ddddddd"),
                ("{nits}", nits_rule(false)),
            ],
        );
        assert!(!filled.contains('{'), "{filled}");
        assert!(filled.contains("`git diff aaaaaaa bbbbbbb`"), "{filled}");
    }
}

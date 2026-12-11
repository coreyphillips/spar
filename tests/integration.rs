//! End to end against a real git repository.
//!
//! Most tests here run on git alone. A few use local command fakes to exercise
//! remote-write boundaries without a network. Together they cover mechanisms
//! that unit tests cannot reach, in particular the commit message rewrite,
//! which shells out to `git filter-branch` and calls back into this same binary.

use std::path::{Path, PathBuf};
use std::process::Command;

use spar::agent::Agent;
use spar::config::CommandPart;
use spar::config::{self, Config, Followups};
use spar::model::{Complexity, Followup, Issue, IssueRun, PlanItem, PrView, Risk, Status};
use spar::repo::{PushTarget, Repo};
use spar::review::{drop_uncommitted, file_followup, park, run_issue, snapshot, undo_edits};

const SPAR_BIN: &str = env!("CARGO_BIN_EXE_spar");

const TWO_AGENTS: &str = "\
[agents.a]
command = [\"true\"]

[agents.b]
command = [\"true\"]
";

struct Fixture {
    dir: PathBuf,
    work: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap_or_else(|e| panic!("git {args:?}: {e}"));
    assert!(
        out.status.success(),
        "git {args:?} failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn unique(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("spar-it-{tag}-{}-{nanos}-{n}", std::process::id()))
}

/// A work tree with an `origin` behind it, so `origin/main..HEAD` resolves.
fn repo(tag: &str) -> Fixture {
    let dir = unique(tag);
    let origin = dir.join("origin.git");
    let work = dir.join("work");
    std::fs::create_dir_all(&origin).unwrap();
    std::fs::create_dir_all(&work).unwrap();

    git(&origin, &["init", "--bare", "-b", "main"]);
    git(&work, &["init", "-b", "main"]);
    git(&work, &["config", "user.email", "spar@example.invalid"]);
    git(&work, &["config", "user.name", "spar test"]);
    git(&work, &["config", "commit.gpgsign", "false"]);

    std::fs::write(work.join("README.md"), "seed\n").unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-m", "seed"]);
    git(
        &work,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&work, &["push", "-u", "origin", "main"]);

    Fixture { dir, work }
}

fn cfg() -> Config {
    config::parse(TWO_AGENTS).unwrap()
}

fn commit(work: &Path, file: &str, body: &str, message: &str) {
    std::fs::write(work.join(file), body).unwrap();
    git(work, &["add", "."]);
    git(work, &["commit", "-m", message]);
}

fn add_submodule(fx: &Fixture, name: &str) -> PathBuf {
    let source = fx.dir.join(format!("{name}-source"));
    std::fs::create_dir_all(&source).unwrap();
    git(&source, &["init", "-b", "main"]);
    git(&source, &["config", "user.email", "spar@example.invalid"]);
    git(&source, &["config", "user.name", "spar test"]);
    git(&source, &["config", "commit.gpgsign", "false"]);
    std::fs::write(source.join("seed.txt"), "seed\n").unwrap();
    std::fs::write(source.join(".gitignore"), "generated/\n").unwrap();
    git(&source, &["add", "."]);
    git(&source, &["commit", "-m", "seed submodule"]);
    git(
        &fx.work,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            source.to_str().unwrap(),
            name,
        ],
    );
    git(&fx.work, &["commit", "-m", "add submodule"]);
    git(&fx.work, &["push", "-q", "origin", "main"]);
    source
}

fn pr(number: i64, head: &str) -> PrView {
    PrView {
        number,
        url: format!("https://example.invalid/pull/{number}"),
        title: format!("PR {number}"),
        body: format!("What PR {number} says it does."),
        head_ref_name: head.to_string(),
        base_ref_name: "main".into(),
        state: "OPEN".into(),
        closing_issues_references: Vec::new(),
        is_cross_repository: false,
        head_repository_owner: None,
        head_repository: None,
    }
}

fn messages(work: &Path) -> String {
    git(work, &["log", "origin/main..HEAD", "--format=%B"])
}

// ---------------------------------------------------------------------------
// Opening a repository
// ---------------------------------------------------------------------------

#[test]
fn a_real_repository_opens() {
    let fx = repo("open");
    assert!(Repo::open(&fx.work, &cfg()).is_ok());
}

#[test]
fn a_directory_that_is_not_a_repository_is_refused() {
    let dir = unique("notarepo");
    std::fs::create_dir_all(&dir).unwrap();
    let err = Repo::open(&dir, &cfg()).unwrap_err().to_string();
    assert!(err.contains("not a git repository"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_default_branch_comes_from_origin_head_not_an_assumption() {
    let fx = repo("defaultbranch");
    git(
        &fx.work,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    assert_eq!("main", repo.default_branch("some-other-guess"));
}

/// The reviewer is told to read the ref spar reads.
///
/// In a linked worktree the local `main` is whatever the primary checkout last
/// had. Behind origin, a reviewer told to diff against it sees every upstream
/// commit in between as part of the pull request, and raises findings about
/// code the author never touched.
#[test]
fn the_base_a_prompt_names_is_the_base_spar_compares_against() {
    let fx = repo("baseref");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    commit(
        &fx.work,
        "upstream.rs",
        "upstream\n",
        "somebody else's work",
    );
    git(&fx.work, &["push", "origin", "main"]);
    // Local main left behind, which is the ordinary state of a worktree run.
    git(&fx.work, &["reset", "--hard", "HEAD~1"]);

    assert_eq!("origin/main", repo.base_ref(&fx.work, "main"));
    assert_ne!(
        git(&fx.work, &["rev-parse", "main"]),
        git(&fx.work, &["rev-parse", "origin/main"]),
        "the two refs have to differ for this to prove anything"
    );
}

#[test]
fn a_repository_with_no_origin_head_falls_back_to_the_configured_branch() {
    let fx = repo("nohead");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    assert_eq!("trunk", repo.default_branch("trunk"));
}

// ---------------------------------------------------------------------------
// The style gate over commit messages
// ---------------------------------------------------------------------------

/// The plumbing subcommand git calls. Verified directly, because a bug here is
/// invisible until it has already rewritten somebody's history.
#[test]
fn the_scrub_filter_subcommand_cleans_stdin() {
    use std::io::Write;
    use std::process::Stdio;

    let mut child = Command::new(SPAR_BIN)
        .arg("scrub-filter")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"Add retry logic \xE2\x80\x94 with backoff\n\nCo-Authored-By: Claude <x@y.z>\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();

    assert!(out.status.success());
    assert!(text.contains("Add retry logic"), "{text}");
    assert!(!text.contains('\u{2014}'), "{text}");
    assert!(!text.contains("Co-Authored-By"), "{text}");
}

#[test]
fn an_offending_commit_message_is_rewritten_in_place() {
    let fx = repo("rewrite");
    std::env::set_var("SPAR_SELF_BIN", SPAR_BIN);
    commit(
        &fx.work,
        "a.txt",
        "one\n",
        "Add the parser \u{2014} finally\n\nCo-Authored-By: Claude Opus <noreply@anthropic.com>",
    );

    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    repo.rewrite_commits_if_needed(&fx.work, "main", None)
        .unwrap();

    let log = messages(&fx.work);
    assert!(!log.contains('\u{2014}'), "{log}");
    assert!(!log.contains("Co-Authored-By"), "{log}");
    assert!(
        log.contains("Add the parser"),
        "the message must survive, not vanish: {log}"
    );
}

#[test]
fn a_clean_history_is_left_completely_alone() {
    let fx = repo("clean");
    std::env::set_var("SPAR_SELF_BIN", SPAR_BIN);
    commit(&fx.work, "a.txt", "one\n", "Add the parser");
    let before = git(&fx.work, &["rev-parse", "HEAD"]);

    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    repo.rewrite_commits_if_needed(&fx.work, "main", None)
        .unwrap();

    assert_eq!(
        before,
        git(&fx.work, &["rev-parse", "HEAD"]),
        "no rewrite, no new sha"
    );
}

#[test]
fn only_the_offending_commit_of_several_loses_its_dash() {
    let fx = repo("multi");
    std::env::set_var("SPAR_SELF_BIN", SPAR_BIN);
    commit(&fx.work, "a.txt", "one\n", "First commit, perfectly fine");
    commit(
        &fx.work,
        "b.txt",
        "two\n",
        "Second commit \u{2013} not fine",
    );
    commit(&fx.work, "c.txt", "three\n", "Third commit, also fine");

    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    repo.rewrite_commits_if_needed(&fx.work, "main", None)
        .unwrap();

    let log = messages(&fx.work);
    assert!(!log.contains('\u{2013}'), "{log}");
    for text in ["First commit", "Second commit", "Third commit"] {
        assert!(log.contains(text), "{text} was lost:\n{log}");
    }
    assert_eq!(
        3,
        git(&fx.work, &["rev-list", "origin/main..HEAD"])
            .lines()
            .count()
    );
}

/// The commits somebody else pushed are not spar's to rewrite.
///
/// A resumed pull request, or a check-in on somebody's branch, reaches the
/// scrub with the author's own commits in the range. Rewriting one changes a
/// SHA that is already published: their local branch diverges from the remote
/// and their next push is rejected. The style gate is for what spar writes.
#[test]
fn a_commit_that_was_already_on_the_branch_keeps_its_sha() {
    let fx = repo("floor");
    std::env::set_var("SPAR_SELF_BIN", SPAR_BIN);
    commit(
        &fx.work,
        "a.txt",
        "one\n",
        "Their commit \u{2014} written by a person",
    );
    let theirs = git(&fx.work, &["rev-parse", "HEAD"]);
    commit(
        &fx.work,
        "b.txt",
        "two\n",
        "spar's commit \u{2013} not fine",
    );

    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    repo.rewrite_commits_if_needed(&fx.work, "main", Some(theirs.trim()))
        .unwrap();

    let log = messages(&fx.work);
    assert!(
        log.contains("Their commit \u{2014} written by a person"),
        "a person's message was rewritten:\n{log}"
    );
    assert!(
        !log.contains("spar's commit \u{2013}"),
        "spar's own message was not scrubbed:\n{log}"
    );
    assert_eq!(
        theirs.trim(),
        git(&fx.work, &["rev-parse", "HEAD~1"]).trim(),
        "the published sha changed, which is the divergence this prevents"
    );
}

#[test]
fn the_tree_is_unchanged_by_a_message_rewrite() {
    let fx = repo("tree");
    std::env::set_var("SPAR_SELF_BIN", SPAR_BIN);
    commit(
        &fx.work,
        "a.txt",
        "content that must survive\n",
        "Work \u{2014} done",
    );
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    repo.rewrite_commits_if_needed(&fx.work, "main", None)
        .unwrap();
    assert_eq!(
        "content that must survive\n",
        std::fs::read_to_string(fx.work.join("a.txt")).unwrap()
    );
}

// ---------------------------------------------------------------------------
// Change detection
// ---------------------------------------------------------------------------

#[test]
fn an_untouched_branch_has_no_changes() {
    let fx = repo("nochanges");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    assert!(!repo.has_changes(&fx.work, "main"));
}

#[test]
fn a_committed_branch_has_changes_and_a_diffstat() {
    let fx = repo("changes");
    commit(&fx.work, "a.txt", "one\n", "Add a file");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    assert!(repo.has_changes(&fx.work, "main"));
    let stat = repo.diff_stat(&fx.work, "main");
    assert!(stat.contains("1 file changed"), "{stat}");
    assert!(
        stat.lines().count() == 1,
        "the PR body wants one line, not a file list: {stat}"
    );
}

// ---------------------------------------------------------------------------
// Custody follows the commit that landed
// ---------------------------------------------------------------------------

/// The review prompt says not to write, and this is what makes that true. A
/// commit made while reviewing would be a commit its own author reviews next
/// round, which is the one thing the alternating loop exists to prevent.
#[test]
fn a_commit_made_while_reviewing_is_rolled_back() {
    let fx = repo("reviewcommit");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let before = snapshot(&repo, &fx.work);

    commit(
        &fx.work,
        "README.md",
        "reviewer was here\n",
        "Sneak a fix in",
    );
    let during = snapshot(&repo, &fx.work);
    assert!(during.landed_over(&before), "the fixture committed nothing");

    let after = undo_edits(&repo, &fx.work, &before);
    assert_eq!(before, after);
    assert_eq!(
        "seed\n",
        std::fs::read_to_string(fx.work.join("README.md")).unwrap()
    );
}

/// The review prompt asks for a scratch file when a claim needs running to
/// check it. Counting one as a mutation would roll back every review that did
/// as it was told, and throw away the scratch file with it.
#[test]
fn a_scratch_file_written_while_reviewing_is_not_a_mutation() {
    let fx = repo("scratch");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let before = snapshot(&repo, &fx.work);

    std::fs::write(fx.work.join("check.sh"), "echo hi\n").unwrap();
    assert_eq!(before, snapshot(&repo, &fx.work));

    // And the rollback a real mutation triggers leaves it where it is.
    std::fs::write(fx.work.join("README.md"), "edited\n").unwrap();
    git(&fx.work, &["commit", "-m", "Sneak a fix in", "README.md"]);
    undo_edits(&repo, &fx.work, &before);
    assert!(fx.work.join("check.sh").exists());
}

/// An edit left in the working tree is never pushed, so it must not be carried
/// into the round that follows either.
#[test]
fn an_uncommitted_edit_made_while_reviewing_is_rolled_back() {
    let fx = repo("reviewdirty");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let before = snapshot(&repo, &fx.work);

    std::fs::write(fx.work.join("README.md"), "reviewer was here\n").unwrap();
    let during = snapshot(&repo, &fx.work);
    assert!(during.dirty);
    assert!(!during.landed_over(&before));

    assert_eq!(before, undo_edits(&repo, &fx.work, &before));
}

/// A fix left in the working tree is code the next review reads and the pull
/// request does not have, so it goes. What the call did commit stays.
#[test]
fn a_fix_left_uncommitted_does_not_reach_the_next_round() {
    let fx = repo("dirtyfix");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    commit(&fx.work, "a.txt", "one\n", "Fix the finding");
    let committed = snapshot(&repo, &fx.work);

    std::fs::write(fx.work.join("a.txt"), "two\n").unwrap();
    std::fs::write(fx.work.join("check.sh"), "echo hi\n").unwrap();

    assert_eq!(committed, drop_uncommitted(&repo, &fx.work));
    assert_eq!(
        "one\n",
        std::fs::read_to_string(fx.work.join("a.txt")).unwrap()
    );
    assert!(
        fx.work.join("check.sh").exists(),
        "scratch files are not ours"
    );
}

/// A shared checkout is the user's own, and nothing here can tell an agent's
/// leftovers from an edit somebody made while a call was running, so what the
/// rollback throws away is recoverable. The stash stack is left alone: it
/// belongs to whoever is working in the repository.
#[test]
fn what_the_rollback_throws_away_is_saved_first() {
    let fx = repo("parked");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let before = snapshot(&repo, &fx.work);
    std::fs::write(fx.work.join("README.md"), "somebody was editing this\n").unwrap();

    // The rollback parks the same way; doing it here is how the test gets hold
    // of the handle the log prints.
    let parked = park(&repo, &fx.work).expect("a dirty tree has something to save");
    assert_eq!(before, undo_edits(&repo, &fx.work, &before));
    assert_eq!(
        "seed\n",
        std::fs::read_to_string(fx.work.join("README.md")).unwrap()
    );
    assert!(git(&fx.work, &["stash", "list"]).trim().is_empty());

    git(&fx.work, &["stash", "apply", &parked]);
    assert_eq!(
        "somebody was editing this\n",
        std::fs::read_to_string(fx.work.join("README.md")).unwrap()
    );
}

/// The `fix_myself` bug, at the level the loop reads. A call that returns
/// successfully having committed nothing leaves the head with whoever wrote it,
/// and `landed_over` is what says so.
#[test]
fn a_call_that_returns_without_committing_leaves_the_head_alone() {
    let fx = repo("nofix");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let before = snapshot(&repo, &fx.work);
    assert!(!snapshot(&repo, &fx.work).landed_over(&before));

    commit(&fx.work, "a.txt", "one\n", "Fix the finding");
    assert!(snapshot(&repo, &fx.work).landed_over(&before));
}

// ---------------------------------------------------------------------------
// Worktrees and the branch ledger
// ---------------------------------------------------------------------------

#[test]
fn a_worktree_is_created_on_the_base_branch_and_recorded() {
    let fx = repo("worktree");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, branch) = repo.worktree_add(42, "main").unwrap();

    assert!(path.is_dir(), "{}", path.display());
    assert_eq!("issue-42", branch);
    assert!(
        path.join("README.md").is_file(),
        "the worktree has the base branch content"
    );
    assert!(
        repo.known_branches().contains_key("issue-42"),
        "an unrecorded branch is never cleaned"
    );

    repo.worktree_remove(42);
    assert!(!path.is_dir());
}

#[test]
fn ordinary_release_does_not_prune_a_missing_personal_worktree() {
    let fx = repo("personal-worktree-admin");
    let personal = fx.dir.join("personal");
    git(
        &fx.work,
        &[
            "worktree",
            "add",
            "--detach",
            personal.to_str().unwrap(),
            "main",
        ],
    );
    commit(&personal, "personal.txt", "keep me\n", "personal recovery");
    let recovery = git(&personal, &["rev-parse", "HEAD"]);
    let admin = std::fs::canonicalize(git(&personal, &["rev-parse", "--git-dir"]).trim()).unwrap();
    std::fs::remove_dir_all(&personal).unwrap();
    git(&fx.work, &["config", "gc.worktreePruneExpire", "now"]);

    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, _) = repo.worktree_add(42, "main").unwrap();
    assert!(repo.worktree_remove(42));

    assert!(!path.exists());
    assert!(
        admin.exists(),
        "the personal worktree registration was pruned"
    );
    assert_eq!(
        recovery.trim(),
        std::fs::read_to_string(admin.join("HEAD")).unwrap().trim()
    );
}

#[test]
fn a_branch_prefix_namespaces_the_branch() {
    let fx = repo("prefix");
    let mut c = cfg();
    c.loop_cfg.branch_prefix = "spar/".into();
    let repo = Repo::open(&fx.work, &c).unwrap();
    assert_eq!("spar/issue-7", repo.branch_for_issue(7));
    assert_eq!("spar/pr-7", repo.branch_for_pr(7));

    let (_, branch) = repo.worktree_add(7, "main").unwrap();
    assert_eq!("spar/issue-7", branch);
    repo.worktree_remove(7);
}

/// A worktree holds only what git tracks. Without a setup step, whether a
/// project's check could even find its dependencies rested on an agent
/// happening to install them.
#[cfg(unix)]
#[test]
fn a_new_worktree_is_set_up_before_anything_works_in_it() {
    let fx = repo("setup");
    commit(
        &fx.work,
        ".gitignore",
        "node_modules/\n",
        "ignore dependencies",
    );
    git(&fx.work, &["push", "origin", "main"]);
    let mut c = cfg();
    c.loop_cfg.setup = spar::config::CheckCommand::Argv(
        [
            "sh",
            "-c",
            "mkdir -p node_modules/dep && echo ok > node_modules/dep/index.js",
        ]
        .map(String::from)
        .to_vec(),
    );
    let repo = Repo::open(&fx.work, &c).unwrap();

    let (path, _) = repo.worktree_add(42, "main").unwrap();
    assert!(path.join("node_modules/dep/index.js").is_file());

    // What setup installed is build output, so the next run rebuilds over it
    // rather than refusing the worktree as somebody's work.
    let (path, _) = repo.worktree_add(42, "main").unwrap();
    assert!(path.join("node_modules/dep/index.js").is_file());
    assert!(repo.worktree_remove(42));
}

#[cfg(unix)]
#[test]
fn a_failed_setup_stops_before_any_agent_and_does_not_block_the_next_run() {
    let fx = repo("setup-fails");
    commit(
        &fx.work,
        ".gitignore",
        "node_modules/\n",
        "ignore dependencies",
    );
    git(&fx.work, &["push", "origin", "main"]);
    let mut c = cfg();
    c.loop_cfg.setup = spar::config::CheckCommand::Argv(
        [
            "sh",
            "-c",
            "mkdir -p node_modules && echo 'registry unreachable' >&2; exit 1",
        ]
        .map(String::from)
        .to_vec(),
    );
    let repo = Repo::open(&fx.work, &c).unwrap();

    let err = repo.worktree_add(42, "main").unwrap_err().to_string();
    assert!(err.contains("the setup `sh -c"), "{err}");
    assert!(err.contains("no agent was asked"), "{err}");
    assert!(
        err.contains("registry unreachable"),
        "the output is the reason: {err}"
    );

    c.loop_cfg.setup = spar::config::CheckCommand::Line("true".into());
    let repo = Repo::open(&fx.work, &c).unwrap();
    let (path, _) = repo.worktree_add(42, "main").unwrap();
    assert!(path.is_dir());
}

// ---------------------------------------------------------------------------
// The checkout read-only calls run in
// ---------------------------------------------------------------------------

const DRAFT: &str = r#"{"title":"Fix the default Tor URL","body":"The primary fails to set up."}"#;

fn drafting_agent(config: &mut Config, script: String) -> Vec<Agent> {
    config.agents[0].command = vec![
        CommandPart::One("/bin/sh".into()),
        CommandPart::One("-c".into()),
        CommandPart::One(format!("{script}; printf '%s\\n' '{DRAFT}'")),
    ];
    config.agents.iter().cloned().map(Agent::new).collect()
}

fn read_checkouts(fx: &Fixture) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(fx.work.join(".spar-worktrees")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("read-"))
        .map(|e| e.path())
        .collect()
}

fn has_marker(dir: &Path) -> bool {
    std::fs::read_dir(dir).unwrap().flatten().any(|entry| {
        entry
            .file_name()
            .to_string_lossy()
            .starts_with(".spar-recovery-needed-")
    })
}

/// The reason the checkout exists. A draft that had only read was thrown away
/// because another agent repinned a dependency in the shared checkout while it
/// ran, and the call was blamed for it.
#[cfg(unix)]
#[test]
fn an_edit_in_the_shared_checkout_does_not_fail_a_read_only_call() {
    let fx = repo("read-neighbour");
    let mut config = cfg();
    let agents = drafting_agent(
        &mut config,
        format!(
            "printf 'another agent was here\\n' > '{}'",
            fx.work.join("README.md").display()
        ),
    );
    let repo = Repo::open(&fx.work, &config).unwrap();

    let draft = spar::code::draft(&agents, &config, &repo, "fix the default tor url").unwrap();

    assert_eq!("Fix the default Tor URL", draft.title);
    assert_eq!(
        "another agent was here\n",
        std::fs::read_to_string(fx.work.join("README.md")).unwrap(),
        "somebody else's edit is theirs to keep"
    );
    assert!(!has_marker(&fx.work));
    assert!(read_checkouts(&fx).is_empty());
}

/// The checkout holds what HEAD commits, set up like any other worktree, and
/// it goes when the call is done, ignored output and all.
#[cfg(unix)]
#[test]
fn a_read_only_call_runs_in_a_checkout_of_head_that_goes_when_it_is_done() {
    let fx = repo("read-checkout");
    commit(
        &fx.work,
        ".gitignore",
        "node_modules/\n.env.local\n",
        "ignore dependencies",
    );
    let seen = fx.dir.join("seen");
    std::fs::create_dir_all(&seen).unwrap();
    let mut config = cfg();
    config.loop_cfg.setup = spar::config::CheckCommand::Argv(
        [
            "sh",
            "-c",
            "mkdir -p node_modules/dep && echo ok > node_modules/dep/index.js",
        ]
        .map(String::from)
        .to_vec(),
    );
    let agents = drafting_agent(
        &mut config,
        format!(
            "pwd -P > '{seen}/cwd'; cat README.md > '{seen}/readme'; \
             cat node_modules/dep/index.js > '{seen}/setup'; echo local > .env.local",
            seen = seen.display()
        ),
    );
    std::fs::write(fx.work.join("README.md"), "not committed yet\n").unwrap();
    let repo = Repo::open(&fx.work, &config).unwrap();

    spar::code::draft(&agents, &config, &repo, "write it down").unwrap();

    let cwd = PathBuf::from(std::fs::read_to_string(seen.join("cwd")).unwrap().trim());
    let checkouts = fx.work.canonicalize().unwrap().join(".spar-worktrees");
    assert!(
        cwd.starts_with(&checkouts)
            && cwd
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("read-")),
        "the call ran in {}",
        cwd.display()
    );
    assert_eq!(
        "seed\n",
        std::fs::read_to_string(seen.join("readme")).unwrap(),
        "the checkout holds HEAD, not the edit in progress"
    );
    assert_eq!("ok\n", std::fs::read_to_string(seen.join("setup")).unwrap());
    assert!(!cwd.exists(), "the checkout outlived its call");
    let listed = git(&fx.work, &["worktree", "list", "--porcelain"]);
    assert_eq!(
        1,
        listed
            .lines()
            .filter(|l| l.starts_with("worktree "))
            .count(),
        "{listed}"
    );
    assert_eq!(
        "not committed yet\n",
        std::fs::read_to_string(fx.work.join("README.md")).unwrap()
    );
}

/// In a checkout of its own, a change is the call's, so its answer is refused
/// and the checkout stays for whoever reads the marker.
#[cfg(unix)]
#[test]
fn a_read_checkout_a_call_wrote_in_is_kept_for_recovery() {
    let fx = repo("read-wrote");
    let mut config = cfg();
    let agents = drafting_agent(&mut config, "printf 'rewritten\\n' > README.md".into());
    let repo = Repo::open(&fx.work, &config).unwrap();

    let err = spar::code::draft(&agents, &config, &repo, "fix the default tor url")
        .unwrap_err()
        .to_string();

    assert!(
        err.contains("a read-only call changed the worktree"),
        "{err}"
    );
    let kept = read_checkouts(&fx);
    assert_eq!(1, kept.len(), "{kept:?}");
    assert_eq!(
        "rewritten\n",
        std::fs::read_to_string(kept[0].join("README.md")).unwrap()
    );
    assert!(has_marker(&kept[0]));
    assert_eq!(
        "seed\n",
        std::fs::read_to_string(fx.work.join("README.md")).unwrap()
    );
    assert!(!has_marker(&fx.work));
}

/// One still here at the next sweep was either kept for recovery or left by a
/// run that was killed before it could release it. Only the second goes, and
/// only once its process has.
#[cfg(unix)]
#[test]
fn the_sweep_removes_a_read_checkout_only_once_its_run_is_gone() {
    let fx = repo("read-sweep");
    commit(&fx.work, ".gitignore", "build/\n", "ignore build output");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let mut child = Command::new("true").spawn().unwrap();
    let gone = child.id();
    child.wait().unwrap();
    let checkouts = fx.work.join(".spar-worktrees");
    std::fs::create_dir_all(&checkouts).unwrap();
    let add = |name: String| {
        let path = checkouts.join(name);
        git(
            &fx.work,
            &[
                "worktree",
                "add",
                "--detach",
                path.to_str().unwrap(),
                "HEAD",
            ],
        );
        path
    };
    let abandoned = add(format!("read-{gone}-0"));
    std::fs::create_dir_all(abandoned.join("build")).unwrap();
    std::fs::write(abandoned.join("build/out"), "output\n").unwrap();
    let recovering = add(format!("read-{gone}-1"));
    std::fs::write(
        recovering.join(".spar-recovery-needed-1-0"),
        "a read-only call changed the worktree\n",
    )
    .unwrap();
    let running = add(format!("read-{}-0", std::process::id()));

    let removed = repo.prune_worktrees(false);

    assert_eq!(vec![format!("read-{gone}-0")], removed);
    assert!(!abandoned.exists());
    assert!(recovering.exists(), "kept for recovery");
    assert!(running.exists(), "still in use");

    repo.prune_worktrees(true);
    assert!(read_checkouts(&fx).is_empty());
}

/// `worktrees = false` asks every call to work in the shared checkout, and a
/// repository with nothing committed has no commit to check out.
#[test]
fn a_read_only_call_stays_in_the_shared_checkout_when_there_is_nothing_to_isolate() {
    let fx = repo("read-off");
    let mut config = cfg();
    config.loop_cfg.worktrees = false;
    let repo = Repo::open(&fx.work, &config).unwrap();
    let checkout = repo.read_checkout("test").unwrap();
    assert_eq!(repo.root(), checkout.path());
    drop(checkout);
    assert!(read_checkouts(&fx).is_empty());
    assert!(fx.work.join("README.md").is_file());

    let empty = fx.dir.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    git(&empty, &["init", "-b", "main"]);
    let repo = Repo::open(&empty, &cfg()).unwrap();
    assert_eq!(repo.root(), repo.read_checkout("test").unwrap().path());
    assert!(!empty.join(".spar-worktrees").exists());
}

/// The data loss guard. `issue-9` here belongs to a person, not to spar, and
/// even `--all` must not remove it. Ownership comes from the ledger, never from
/// the name, because `issue-9` is exactly what somebody would call a branch.
#[test]
fn a_branch_spar_did_not_create_survives_even_a_forced_clean() {
    let fx = repo("dataloss");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    git(&fx.work, &["branch", "issue-9"]);
    git(&fx.work, &["branch", "my-own-work"]);

    let removed = repo.prune_worktrees(true);

    assert!(removed.is_empty(), "{removed:?}");
    let branches = git(
        &fx.work,
        &["for-each-ref", "refs/heads/", "--format=%(refname:short)"],
    );
    assert!(branches.contains("issue-9"), "{branches}");
    assert!(branches.contains("my-own-work"), "{branches}");
}

#[test]
fn a_recorded_branch_is_removed_by_a_forced_clean() {
    let fx = repo("forced");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, branch) = repo.worktree_add(11, "main").unwrap();
    assert!(path.is_dir());

    let removed = repo.prune_worktrees(true);

    assert!(!removed.is_empty(), "nothing was cleaned");
    assert!(!path.is_dir(), "the worktree directory survived");
    let branches = git(
        &fx.work,
        &["for-each-ref", "refs/heads/", "--format=%(refname:short)"],
    );
    assert!(!branches.contains(&branch), "{branches}");
    assert!(
        !repo.known_branches().contains_key(&branch),
        "the record outlived the branch"
    );
}

#[test]
fn a_recorded_branch_already_deleted_by_hand_is_forgotten() {
    let fx = repo("forget");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    repo.record_branch("issue-99", "issue", 99);
    repo.prune_worktrees(false);
    assert!(!repo.known_branches().contains_key("issue-99"));
}

// ---------------------------------------------------------------------------
// Splitting
// ---------------------------------------------------------------------------

/// A part branch has to go through `record_branch`, or `prune_branches` can
/// never clean it up: ownership comes from the ledger, never from the name.
#[test]
fn a_split_part_gets_its_own_branch_off_the_base_and_is_recorded() {
    let fx = repo("split-part");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    commit(&fx.work, "a.rs", "one\n", "on main");
    git(&fx.work, &["push", "origin", "main"]);

    let (path, branch) = repo.worktree_for_split(12, 1, "origin/main").unwrap();

    assert_eq!("split-12-1", branch);
    assert!(path.is_dir(), "{}", path.display());
    assert!(path.join("a.rs").is_file(), "it starts from the base");
    assert!(repo.known_branches().contains_key("split-12-1"));

    // Its own namespace, so it cannot collide with the branch of the issue that
    // happens to share the parent's number.
    assert_ne!(repo.branch_for_issue(12), branch);
    assert_ne!(repo.branch_for_pr(12), branch);
}

#[test]
fn a_branch_prefix_namespaces_a_part_branch_too() {
    let fx = repo("split-prefix");
    let mut c = cfg();
    c.loop_cfg.branch_prefix = "spar/".into();
    let repo = Repo::open(&fx.work, &c).unwrap();
    assert_eq!("spar/split-12-2", repo.branch_for_split(12, 2));

    let (dir, branch) = repo.worktree_for_split(12, 2, "main").unwrap();
    assert_eq!("spar/split-12-2", branch);
    repo.release_split_worktree(&dir, &branch);
}

/// Splitting the same pull request again must not land on the names the first
/// run used. A part's remote branch belongs to its pull request after the first
/// run, even when its local worktree and branch are gone.
#[test]
fn a_second_split_never_reuses_the_first_run_s_branches() {
    let fx = repo("split-again");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    commit(&fx.work, "a.rs", "one\n", "on main");
    git(&fx.work, &["push", "origin", "main"]);

    let (first_dir, first) = repo.worktree_for_split(12, 1, "origin/main").unwrap();
    commit(&first_dir, "part.rs", "the slice\n", "part one");
    let landed = git(&first_dir, &["rev-parse", "HEAD"]);
    git(&first_dir, &["push", "origin", &format!("HEAD:{first}")]);

    // The branch is gone locally, the way it is after `clean`, and still on
    // origin, where the part's pull request points at it.
    git(
        &fx.work,
        &[
            "worktree",
            "remove",
            "--force",
            &first_dir.display().to_string(),
        ],
    );
    git(&fx.work, &["branch", "-D", &first]);

    let (_, second) = repo.worktree_for_split(12, 1, "origin/main").unwrap();

    assert_ne!(
        first, second,
        "the second split took the first one's branch"
    );
    assert_eq!(
        landed,
        git(&fx.work, &["rev-parse", &format!("origin/{first}")]),
        "the branch behind the first part moved"
    );
    assert!(repo.known_branches().contains_key(&second));
}

/// A free name can be taken after allocation and before push. Split branches
/// use a create-only lease so that race rejects the push instead of moving the
/// ref another pull request may already own, even when it could fast-forward.
#[test]
fn a_split_push_never_rewrites_a_branch_that_appeared_after_allocation() {
    let fx = repo("split-push-race");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    commit(&fx.work, "base.rs", "base\n", "on main");
    git(&fx.work, &["push", "origin", "main"]);

    let (dir, branch) = repo.worktree_for_split(12, 1, "origin/main").unwrap();
    commit(&dir, "part.rs", "the slice\n", "part one");

    let theirs = git(&fx.work, &["rev-parse", "HEAD"]);
    git(&fx.work, &["push", "origin", &format!("HEAD:{branch}")]);

    let error = repo.push_split_branch(&dir, &branch).unwrap_err();
    assert!(
        error.to_string().contains("Nothing was overwritten"),
        "{error}"
    );
    git(&fx.work, &["fetch", "origin", &branch]);
    assert_eq!(
        theirs,
        git(&fx.work, &["rev-parse", &format!("origin/{branch}")])
    );
}

/// The lease has to name the head spar reviewed, not the tracking ref.
///
/// The tracking ref is shared across every worktree and moves on any `git
/// fetch`. The editing agent is a real CLI with shell access, and fetching is
/// an ordinary thing for it to do, so a bare `--force-with-lease` can be
/// satisfied by a head spar never read and the push then drops somebody's
/// commit.
#[test]
fn a_fetch_during_a_round_does_not_let_the_push_drop_a_commit() {
    let fx = repo("lease");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    commit(&fx.work, "base.rs", "base\n", "on main");
    git(&fx.work, &["push", "origin", "main"]);
    git(&fx.work, &["push", "origin", "HEAD:feature"]);
    let reviewed = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();

    // Somebody pushes to the branch, from their own checkout.
    let theirs = fx.dir.join("theirs");
    git(
        &fx.dir,
        &[
            "clone",
            "-b",
            "feature",
            fx.dir.join("origin.git").to_str().unwrap(),
            theirs.to_str().unwrap(),
        ],
    );
    git(&theirs, &["config", "user.email", "them@example.invalid"]);
    git(&theirs, &["config", "user.name", "them"]);
    git(&theirs, &["config", "commit.gpgsign", "false"]);
    commit(&theirs, "theirs.rs", "theirs\n", "their commit");
    git(&theirs, &["push", "origin", "HEAD:feature"]);
    let head_they_pushed = git(&theirs, &["rev-parse", "HEAD"]);

    // The agent fetches while it works, which is what moves the tracking ref
    // out from under the implicit lease.
    git(&fx.work, &["fetch", "origin"]);
    commit(&fx.work, "ours.rs", "ours\n", "our commit");

    let error = repo
        .push(&fx.work, "feature", Some(&reviewed))
        .unwrap_err()
        .to_string();
    assert!(error.contains("could not push"), "{error}");

    git(&fx.work, &["fetch", "origin", "feature"]);
    assert_eq!(
        head_they_pushed,
        git(&fx.work, &["rev-parse", "origin/feature"]),
        "their commit was dropped from the branch"
    );
}

/// The other half: a HEAD that no longer contains the reviewed head is a reset
/// or a rebase in the worktree, and the remote being exactly where spar left it
/// means the lease cannot see it.
#[test]
fn a_head_that_dropped_the_reviewed_commit_is_refused_before_the_push() {
    let fx = repo("lease-local");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    commit(&fx.work, "base.rs", "base\n", "on main");
    git(&fx.work, &["push", "origin", "main"]);
    commit(&fx.work, "reviewed.rs", "reviewed\n", "reviewed commit");
    git(&fx.work, &["push", "origin", "HEAD:feature"]);
    let reviewed = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();

    git(&fx.work, &["reset", "--hard", "HEAD~1"]);
    commit(&fx.work, "other.rs", "other\n", "a different commit");

    let error = repo
        .push(&fx.work, "feature", Some(&reviewed))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("does not contain the reviewed head"),
        "{error}"
    );
    assert!(error.contains(&reviewed), "{error}");
}

/// A pushed branch is a durable retry guard when the parent comment or pull
/// request creation failed after the push.
#[test]
fn a_remote_split_branch_marks_the_parent_as_started() {
    let fx = repo("split-started");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (dir, branch) = repo.worktree_for_split(12, 1, "origin/main").unwrap();
    commit(&dir, "part.rs", "the slice\n", "part one");
    repo.push_split_branch(&dir, &branch).unwrap();

    assert!(repo.has_remote_split_branch(12).unwrap());
    assert!(!repo.has_remote_split_branch(13).unwrap());
}

/// A part that will not stand on its own is dropped, and nothing was pushed at
/// that point, so it has to leave no trace anywhere but the log.
#[test]
fn a_dropped_part_takes_its_branch_and_its_record_with_it() {
    let fx = repo("split-drop");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, branch) = repo.worktree_for_split(12, 1, "main").unwrap();

    repo.release_split_worktree(&path, &branch);

    assert!(!path.is_dir(), "the worktree survived");
    let branches = git(
        &fx.work,
        &["for-each-ref", "refs/heads/", "--format=%(refname:short)"],
    );
    assert!(!branches.contains(&branch), "{branches}");
    assert!(!repo.known_branches().contains_key(&branch));
}

#[test]
fn an_exact_mechanical_slice_can_be_discarded() {
    let fx = repo("split-disposable-slice");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, branch) = repo.worktree_for_split(12, 1, "main").unwrap();
    commit(&path, "part.rs", "slice\n", "mechanical slice");
    let disposable = git(&path, &["rev-parse", "HEAD"]);

    assert!(repo.discard_split_worktree(&path, &branch, disposable.trim()));

    assert!(!path.exists());
    assert!(git(&fx.work, &["branch", "--list", &branch]).is_empty());
    assert!(!repo.known_branches().contains_key(&branch));
}

#[test]
fn a_disposable_slice_with_a_reflog_only_commit_is_retained() {
    let fx = repo("split-disposable-reflog");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, branch) = repo.worktree_for_split(12, 1, "main").unwrap();
    commit(&path, "part.rs", "slice\n", "mechanical slice");
    let disposable = git(&path, &["rev-parse", "HEAD"]);
    commit(&path, "recovery.rs", "keep me\n", "recovery commit");
    let recovery = git(&path, &["rev-parse", "HEAD"]);
    git(&path, &["reset", "--hard", disposable.trim()]);

    assert!(!repo.discard_split_worktree(&path, &branch, disposable.trim()));

    assert!(path.exists());
    assert_eq!(disposable, git(&path, &["rev-parse", "HEAD"]));
    git(
        &path,
        &["cat-file", "-e", &format!("{}^{{commit}}", recovery.trim())],
    );
    assert!(repo.known_branches().contains_key(&branch));
}

#[test]
fn a_dirty_disposable_slice_is_retained() {
    let fx = repo("split-disposable-dirty");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, branch) = repo.worktree_for_split(12, 1, "main").unwrap();
    commit(&path, "part.rs", "slice\n", "mechanical slice");
    let disposable = git(&path, &["rev-parse", "HEAD"]);
    std::fs::write(path.join("recovery.txt"), "keep me\n").unwrap();

    assert!(!repo.discard_split_worktree(&path, &branch, disposable.trim()));

    assert!(path.exists());
    assert_eq!(
        "keep me\n",
        std::fs::read_to_string(path.join("recovery.txt")).unwrap()
    );
    assert!(repo.known_branches().contains_key(&branch));
}

#[test]
fn an_unpushed_split_commit_survives_release() {
    let fx = repo("split-release-recovery");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, branch) = repo.worktree_for_split(12, 1, "main").unwrap();
    commit(&path, "recovery.rs", "keep me\n", "local split recovery");
    let before = git(&path, &["rev-parse", "HEAD"]);

    repo.release_split_worktree(&path, &branch);

    assert!(path.is_dir());
    assert_eq!(before, git(&path, &["rev-parse", "HEAD"]));
    assert!(repo.known_branches().contains_key(&branch));
}

/// Successful stacked parts have to remain available until every child pull
/// request is opened, then all of their local worktrees and branches can go.
#[test]
fn two_stacked_part_worktrees_are_released_together() {
    let fx = repo("split-stack-release");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (first_dir, first) = repo.worktree_for_split(12, 1, "main").unwrap();
    commit(&first_dir, "one.rs", "one\n", "part one");
    let (second_dir, second) = repo.worktree_for_split(12, 2, &first).unwrap();
    commit(&second_dir, "two.rs", "two\n", "part two");
    repo.push_split_branch(&first_dir, &first).unwrap();
    repo.push_split_branch(&second_dir, &second).unwrap();

    for (dir, branch) in [(&first_dir, &first), (&second_dir, &second)] {
        repo.release_split_worktree(dir, branch);
    }

    assert!(!first_dir.is_dir(), "the first worktree survived");
    assert!(!second_dir.is_dir(), "the second worktree survived");
    let branches = git(
        &fx.work,
        &["for-each-ref", "refs/heads/", "--format=%(refname:short)"],
    );
    assert!(!branches.contains(&first), "{branches}");
    assert!(!branches.contains(&second), "{branches}");
    assert!(!repo.known_branches().contains_key(&first));
    assert!(!repo.known_branches().contains_key(&second));
}

#[test]
fn a_part_branch_is_swept_by_clean_all_like_any_other() {
    let fx = repo("split-clean");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, branch) = repo.worktree_for_split(12, 1, "main").unwrap();

    let removed = repo.prune_worktrees(true);

    assert!(!removed.is_empty(), "nothing was cleaned");
    assert!(!path.is_dir());
    assert!(!repo.known_branches().contains_key(&branch));
}

/// The mechanical heart of a pull request split: the slice carries the files it
/// names, deletions included, and everything it does not name stays as the base
/// had it.
#[test]
fn a_slice_carries_only_its_own_files_deletions_included() {
    let fx = repo("split-slice");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    for (name, body) in [("a.rs", "one\n"), ("b.rs", "two\n"), ("c.rs", "three\n")] {
        std::fs::write(fx.work.join(name), body).unwrap();
    }
    git(&fx.work, &["add", "-A"]);
    git(&fx.work, &["commit", "-m", "base"]);
    git(&fx.work, &["push", "origin", "main"]);

    // What the pull request did: edited a.rs and b.rs, added new.rs, deleted c.rs.
    git(&fx.work, &["checkout", "-b", "theirs"]);
    std::fs::write(fx.work.join("a.rs"), "one, changed\n").unwrap();
    std::fs::write(fx.work.join("b.rs"), "two, changed\n").unwrap();
    std::fs::write(fx.work.join("new.rs"), "added\n").unwrap();
    std::fs::remove_file(fx.work.join("c.rs")).unwrap();
    git(&fx.work, &["add", "-A"]);
    git(&fx.work, &["commit", "-m", "theirs"]);

    // What the proposing agent is shown, read the way the split reads it: from
    // the checked out head, against the base.
    assert_eq!(
        vec!["a.rs", "b.rs", "c.rs", "new.rs"],
        repo.changed_files(&fx.work, "main")
    );
    git(&fx.work, &["checkout", "main"]);

    let (dir, _) = repo.worktree_for_split(12, 1, "main").unwrap();
    let slice: Vec<String> = ["a.rs", "c.rs"].iter().map(|s| s.to_string()).collect();
    assert!(spar::split::apply_slice(&repo, &dir, "main", "theirs", &slice).unwrap());
    git(&dir, &["commit", "-m", "part one"]);

    assert_eq!(
        "one, changed\n",
        std::fs::read_to_string(dir.join("a.rs")).unwrap()
    );
    assert!(
        !dir.join("c.rs").exists(),
        "the deletion did not carry over"
    );
    assert_eq!(
        "two\n",
        std::fs::read_to_string(dir.join("b.rs")).unwrap(),
        "a file no part named was changed anyway"
    );
    assert!(
        !dir.join("new.rs").exists(),
        "a file no part named was added"
    );
}

/// A slice that changes nothing is a part with no content, and committing it
/// would fail on an empty tree.
#[test]
fn a_slice_that_changes_nothing_says_so_rather_than_committing() {
    let fx = repo("split-empty");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    git(&fx.work, &["branch", "theirs"]);

    let (dir, _) = repo.worktree_for_split(12, 1, "main").unwrap();
    let slice = vec!["README.md".to_string()];
    assert!(!spar::split::apply_slice(&repo, &dir, "main", "theirs", &slice).unwrap());
}

/// A slice is the pull request's own diff, not its version of the file. The
/// branch starts from the base as it is now, so copying the head's blob over
/// would revert whatever the base did to the same file since the pull request
/// was opened, in a change advertised as one part of somebody else's.
#[test]
fn a_slice_keeps_what_the_base_did_after_the_pull_request_opened() {
    let fx = repo("split-rebase");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    commit(&fx.work, "a.rs", "one\ntwo\nthree\n", "base");
    git(&fx.work, &["push", "origin", "main"]);

    git(&fx.work, &["checkout", "-b", "theirs"]);
    commit(&fx.work, "a.rs", "one, changed\ntwo\nthree\n", "theirs");

    git(&fx.work, &["checkout", "main"]);
    commit(
        &fx.work,
        "a.rs",
        "one\ntwo\nthree\nfour\n",
        "on the base since",
    );
    git(&fx.work, &["push", "origin", "main"]);

    let (dir, _) = repo.worktree_for_split(12, 1, "origin/main").unwrap();
    let slice = vec!["a.rs".to_string()];
    assert!(spar::split::apply_slice(&repo, &dir, "main", "theirs", &slice).unwrap());

    assert_eq!(
        "one, changed\ntwo\nthree\nfour\n",
        std::fs::read_to_string(dir.join("a.rs")).unwrap(),
        "the slice reverted a line the base added after the pull request opened"
    );
}

/// A path is a filename, not a pattern. `--` ends the options and does nothing
/// to pathspec matching, so a file actually named `*.txt` would otherwise drag
/// in every other `.txt` the change touches, including one another part carries.
#[test]
fn a_slice_takes_its_paths_literally() {
    let fx = repo("split-literal");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    std::fs::write(fx.work.join("*.txt"), "glob\n").unwrap();
    std::fs::write(fx.work.join("victim.txt"), "victim\n").unwrap();
    git(&fx.work, &["add", "-A"]);
    git(&fx.work, &["commit", "-m", "base"]);
    git(&fx.work, &["push", "origin", "main"]);

    git(&fx.work, &["checkout", "-b", "theirs"]);
    std::fs::write(fx.work.join("*.txt"), "glob, changed\n").unwrap();
    std::fs::write(fx.work.join("victim.txt"), "victim, changed\n").unwrap();
    git(&fx.work, &["add", "-A"]);
    git(&fx.work, &["commit", "-m", "theirs"]);
    git(&fx.work, &["checkout", "main"]);

    let (dir, _) = repo.worktree_for_split(12, 1, "origin/main").unwrap();
    let slice = vec!["*.txt".to_string()];
    assert!(spar::split::apply_slice(&repo, &dir, "main", "theirs", &slice).unwrap());

    assert_eq!(
        "glob, changed\n",
        std::fs::read_to_string(dir.join("*.txt")).unwrap()
    );
    assert_eq!(
        "victim\n",
        std::fs::read_to_string(dir.join("victim.txt")).unwrap(),
        "a path was matched as a pattern, so another part's file came with it"
    );
}

/// A rename shown as its destination alone leaves the source behind, and the
/// part becomes a copy. Read as a deletion and an addition it is two paths, so
/// a part either carries both or the source is reported as left over.
#[test]
fn a_rename_reads_as_both_of_its_paths() {
    let fx = repo("split-rename");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    commit(&fx.work, "old.rs", "one\ntwo\nthree\nfour\n", "base");
    git(&fx.work, &["push", "origin", "main"]);

    git(&fx.work, &["checkout", "-b", "theirs"]);
    git(&fx.work, &["mv", "old.rs", "new.rs"]);
    git(&fx.work, &["commit", "-m", "renamed"]);

    assert_eq!(
        vec!["new.rs", "old.rs"],
        repo.changed_files(&fx.work, "main")
    );
    git(&fx.work, &["checkout", "main"]);

    let (dir, _) = repo.worktree_for_split(12, 1, "origin/main").unwrap();
    let slice: Vec<String> = ["new.rs", "old.rs"].iter().map(|s| s.to_string()).collect();
    assert!(spar::split::apply_slice(&repo, &dir, "main", "theirs", &slice).unwrap());

    assert!(dir.join("new.rs").is_file());
    assert!(!dir.join("old.rs").exists(), "the rename became a copy");
}

/// A path git renders for display is not a path. Anything non-ASCII comes back
/// escaped and quoted unless it is asked for raw, and a part carrying that
/// string matches no file: the file never reaches the slice while the record
/// still says the part took it.
#[test]
fn a_slice_carries_a_path_that_is_not_ascii() {
    let fx = repo("split-unicode");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    for name in ["ascii.rs", "файл.rs"] {
        std::fs::write(fx.work.join(name), "one\n").unwrap();
    }
    git(&fx.work, &["add", "-A"]);
    git(&fx.work, &["commit", "-m", "base"]);
    git(&fx.work, &["push", "origin", "main"]);

    git(&fx.work, &["checkout", "-b", "theirs"]);
    for name in ["ascii.rs", "файл.rs"] {
        std::fs::write(fx.work.join(name), "two\n").unwrap();
    }
    git(&fx.work, &["add", "-A"]);
    git(&fx.work, &["commit", "-m", "theirs"]);

    assert_eq!(
        vec!["ascii.rs", "файл.rs"],
        repo.changed_files(&fx.work, "main")
    );
    git(&fx.work, &["checkout", "main"]);

    let (dir, _) = repo.worktree_for_split(12, 1, "origin/main").unwrap();
    let slice = vec!["файл.rs".to_string()];
    assert!(spar::split::apply_slice(&repo, &dir, "main", "theirs", &slice).unwrap());

    assert_eq!(
        "two\n",
        std::fs::read_to_string(dir.join("файл.rs")).unwrap(),
        "the part was built without the file it carries"
    );
    assert_eq!(
        "one\n",
        std::fs::read_to_string(dir.join("ascii.rs")).unwrap(),
        "a file no part named came with it"
    );
}

/// The slice is committed before the stand-alone pass runs, so a push would
/// succeed with whatever that pass left behind missing from the branch. A file
/// it wrote and never added is the shape that matters: a new module the part
/// needs to build, invisible to a check that asks only about tracked files.
#[test]
fn a_stand_alone_fix_left_untracked_counts_as_uncommitted() {
    let fx = repo("split-untracked");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (dir, _) = repo.worktree_for_split(12, 1, "main").unwrap();
    commit(&dir, "part.rs", "the slice\n", "part one");
    assert!(!spar::split::uncommitted(&repo, &dir));

    std::fs::write(dir.join("required.rs"), "what it needs to build\n").unwrap();
    assert!(
        spar::split::uncommitted(&repo, &dir),
        "a file the part needs would have been pushed missing"
    );

    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-m", "stand alone"]);
    assert!(!spar::split::uncommitted(&repo, &dir));
}

/// **spar never rewrites the branch behind somebody's pull request.** Splitting
/// a pull request touches code somebody else wrote, and the only thing that
/// makes it safe is that it is purely additive. This is that invariant against
/// a real repository: the base, the pull request's own branch, and an unrelated
/// branch all stay exactly where they were.
#[test]
fn splitting_never_moves_the_branch_behind_the_pull_request() {
    let fx = repo("split-additive");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();

    // The pull request's branch, with work on it that is not on main.
    git(&fx.work, &["checkout", "-b", "their-feature"]);
    commit(&fx.work, "theirs.rs", "their work\n", "their commit");
    git(&fx.work, &["push", "-u", "origin", "their-feature"]);
    git(&fx.work, &["checkout", "main"]);
    let before = git(&fx.work, &["rev-parse", "their-feature"]);
    let main_before = git(&fx.work, &["rev-parse", "main"]);

    // A part is built and committed on its own branch off the base.
    let (dir, branch) = repo.worktree_for_split(12, 1, "main").unwrap();
    std::fs::write(dir.join("part.rs"), "the slice\n").unwrap();
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-m", "part one"]);

    assert_eq!(before, git(&fx.work, &["rev-parse", "their-feature"]));
    assert_eq!(main_before, git(&fx.work, &["rev-parse", "main"]));
    assert_ne!(before, git(&fx.work, &["rev-parse", &branch]));

    // And the push path refuses any name but the one it created.
    assert!(spar::split::additive(&branch, "their-feature", "").is_ok());
    for other in ["their-feature", "main", "pr-12", "issue-12"] {
        assert!(
            spar::split::additive(other, "their-feature", "").is_err(),
            "{other} was allowed"
        );
    }
}

// ---------------------------------------------------------------------------
// Local state and follow-ups
// ---------------------------------------------------------------------------

#[test]
fn a_local_followup_is_written_once_and_only_once() {
    let fx = repo("followup");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();

    // The caller stamps provenance into the body, exactly as file_followup does.
    let body = |n: i64| format!("why it matters\n\nFound while working on #{n}.");

    assert!(matches!(
        repo.append_local_followup("Retry is unbounded", &body(42)),
        Followup::Recorded(_)
    ));
    assert!(
        matches!(
            repo.append_local_followup("Retry is unbounded", &body(43)),
            Followup::Covered(_)
        ),
        "a repeat across rounds must not file twice, and is covered rather than failed"
    );
    assert!(matches!(
        repo.append_local_followup("A different thing", &body(44)),
        Followup::Recorded(_)
    ));

    let notes = std::fs::read_to_string(fx.work.join(".spar").join("followups.md")).unwrap();
    assert_eq!(1, notes.matches("## Retry is unbounded").count(), "{notes}");
    assert!(notes.contains("## A different thing"), "{notes}");
    // Once, in one wording. It used to appear twice: "From #42." added here and
    // "Found while working on #42." already in the body the caller passed in.
    assert_eq!(
        1,
        notes.matches("#42").count(),
        "provenance is written once: {notes}"
    );
    assert!(!notes.contains("From #42."), "{notes}");

    // A title that is a prefix of one already here is a different defect, and
    // the substring check called it a duplicate and dropped it.
    assert!(
        matches!(
            repo.append_local_followup("Retry", &body(45)),
            Followup::Recorded(_)
        ),
        "a shorter title was swallowed by a longer heading"
    );
    // The same title in another case is the same entry.
    assert!(matches!(
        repo.append_local_followup("RETRY IS UNBOUNDED", &body(46)),
        Followup::Covered(_)
    ));
    let notes = std::fs::read_to_string(fx.work.join(".spar").join("followups.md")).unwrap();
    assert!(notes.contains("## Retry\n"), "{notes}");
    assert_eq!(1, notes.matches("## Retry is unbounded").count(), "{notes}");
}

/// The writer and the reader live in different modules, and only this crosses
/// them. A marker or a heading shape that changed on one side and not the other
/// would file every section of every follow-up as its own issue.
#[test]
fn a_followup_file_written_by_spar_is_read_back_by_the_parser() {
    let fx = repo("followup-roundtrip");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();

    // Bodies in the shape `issue_report` produces: sections at the same
    // heading level as the entry title, then the provenance line.
    let body = |n: i64| {
        format!(
            "## Problem\n\nThe guard is inverted.\n\n## Impact\n\nCallers see a stale              value.\n\nFound while working on #{n}."
        )
    };
    for (title, number) in [
        ("Retry is unbounded", 42),
        ("Headers are restored only for the initiating instance", 43),
        ("A stale verdict overwrites a newer one", 44),
    ] {
        assert!(matches!(
            repo.append_local_followup(title, &body(number)),
            Followup::Recorded(_)
        ));
    }

    let text = std::fs::read_to_string(repo.followups_path()).unwrap();
    let entries = spar::followups::parse(&text);
    assert_eq!(
        3,
        entries.len(),
        "{:?}",
        entries.iter().map(|e| &e.title).collect::<Vec<_>>()
    );
    assert_eq!("Retry is unbounded", entries[0].title);
    assert!(
        entries[0].body.contains("## Problem"),
        "{}",
        entries[0].body
    );
    assert!(entries[2].body.ends_with("Found while working on #44."));
}

/// The queue is rewritten in place, so what survives a removal has to be
/// readable by the same parser that produced the spans.
#[test]
fn a_rewritten_followup_file_still_reads_back() {
    let fx = repo("followup-rewrite");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    for title in ["One", "Two", "Three"] {
        repo.append_local_followup(title, "why it matters\n\nFound while working on #7.");
    }

    let path = repo.followups_path();
    let text = std::fs::read_to_string(&path).unwrap();
    let entries = spar::followups::parse(&text);
    let left = spar::followups::without(&text, &[entries[1].clone()]);
    spar::repo::write_text_atomic(&path, &left).unwrap();

    let back = spar::followups::parse(&std::fs::read_to_string(&path).unwrap());
    assert_eq!(2, back.len());
    assert_eq!("One", back[0].title);
    assert_eq!("Three", back[1].title);
    assert!(
        !path.with_extension("md.tmp").exists(),
        "the temp file was left behind"
    );
}

/// `spar followup` removes an entry once it has filed it. Without the archive,
/// the dedup in `append_local_followup` would have nothing left to match and
/// the next run that rediscovered the same defect would record it again, on top
/// of the issue that now exists for it.
#[test]
fn a_followup_already_dealt_with_is_not_recorded_again() {
    let fx = repo("followup-archive");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let body = "why it matters\n\nFound while working on #7.";

    assert!(matches!(
        repo.append_local_followup("Retry is unbounded", body),
        Followup::Recorded(_)
    ));
    let text = std::fs::read_to_string(repo.followups_path()).unwrap();
    let entries = spar::followups::parse(&text);
    repo.archive_followup(&entries[0].title, &entries[0].body, "Filed: #512");
    spar::repo::write_text_atomic(
        &repo.followups_path(),
        &spar::followups::without(&text, &entries),
    )
    .unwrap();

    assert!(
        matches!(
            repo.append_local_followup("Retry is unbounded", body),
            Followup::Covered(_)
        ),
        "it was already filed, and recording it again puts it back in the queue forever"
    );
    assert_eq!(
        "",
        std::fs::read_to_string(repo.followups_path()).unwrap(),
        "the queue is drained and must stay drained"
    );
}

/// A follow-up that could not be written has to say so. The caller settles the
/// point on this answer and the ledger outlives the run, so a write failure
/// reported as success suppresses a real defect on every later round too.
#[test]
fn a_local_note_that_cannot_be_written_reports_failure() {
    let fx = repo("followup-write-fails");
    let mut cfg = cfg();
    cfg.loop_cfg.followups = Followups::Local;
    let repo = Repo::open(&fx.work, &cfg).unwrap();
    let mut state = IssueRun::new(7, "t");

    // A directory where the queue file goes: the append cannot open it.
    std::fs::create_dir_all(repo.followups_path()).unwrap();

    assert_eq!(
        Followup::Failed,
        repo.append_local_followup("Retry is unbounded", "why it matters")
    );
    assert_eq!(
        Followup::Failed,
        file_followup(
            &repo,
            "Retry is unbounded",
            "why it matters",
            7,
            &cfg,
            &mut state
        )
    );
}

/// `origin` here is a bare repository on disk, so there is no tracker to reach.
/// The point is not filed and nothing covers it, which is a retry rather than a
/// settled point.
#[test]
fn a_tracker_that_cannot_be_reached_reports_failure() {
    let fx = repo("followup-tracker-fails");
    let mut cfg = cfg();
    cfg.loop_cfg.followups = Followups::Issues;
    let repo = Repo::open(&fx.work, &cfg).unwrap();
    let mut state = IssueRun::new(7, "t");

    assert_eq!(
        Followup::Failed,
        file_followup(
            &repo,
            "Retry is unbounded",
            "why it matters",
            7,
            &cfg,
            &mut state
        )
    );
    assert!(!repo.followups_path().exists(), "nothing was written");
}

/// Turning follow-ups off is a decision, not a failure. Retrying it every round
/// would spend the budget on a write that will never happen.
#[test]
fn follow_ups_turned_off_are_dropped_rather_than_failed() {
    let fx = repo("followup-off");
    let mut cfg = cfg();
    cfg.loop_cfg.followups = Followups::None;
    let repo = Repo::open(&fx.work, &cfg).unwrap();
    let mut state = IssueRun::new(7, "t");

    let outcome = file_followup(&repo, "Retry is unbounded", "why", 7, &cfg, &mut state);
    assert!(matches!(outcome, Followup::Dropped(_)), "{outcome:?}");
    assert_eq!(None, outcome.url());
    assert!(!repo.followups_path().exists());
}

/// The cap is the backstop against a run that will not stop finding things.
/// Reaching it drops the point deliberately, and says which.
#[test]
fn the_followup_cap_drops_rather_than_fails() {
    let fx = repo("followup-cap");
    let mut cfg = cfg();
    cfg.loop_cfg.followups = Followups::Local;
    cfg.loop_cfg.max_followups = 2;
    let repo = Repo::open(&fx.work, &cfg).unwrap();
    let mut state = IssueRun::new(7, "t");
    state.filed = vec!["note: one".into(), "note: two".into()];

    let outcome = file_followup(&repo, "Retry is unbounded", "why", 7, &cfg, &mut state);
    assert!(matches!(outcome, Followup::Dropped(_)), "{outcome:?}");
    assert!(!repo.followups_path().exists());
}

const PR_7: &str = "https://github.com/example/project/pull/7";

#[test]
fn state_round_trips_through_the_local_store() {
    use spar::model::{Dispute, Finding, Ledger, LedgerEntry, PersistedState, Severity, Status};

    let fx = repo("state");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();

    let mut ledger = Ledger::new();
    ledger.insert(
        "abc123".into(),
        LedgerEntry {
            title: "Unbounded loop".into(),
            file: "src/x.rs".into(),
            reasoning: "the caller already bounds it".into(),
            round: 1,
            reraised: 0,
            outcome: Default::default(),
        },
    );
    let state = PersistedState {
        version: 1,
        checkpoint: 0,
        round: 2,
        next_actor: "b".into(),
        status: Status::Pending,
        pr_head: "abc123".into(),
        ledger,
        filed: vec!["https://example.invalid/1".into()],
        upstream: Vec::new(),
        open_findings: vec![Finding {
            severity: Severity::Blocking,
            title: "Unchecked error".into(),
            detail: "the failure is discarded".into(),
            file: "src/a.rs:12".into(),
            ..Finding::default()
        }],
        disputes: vec![Dispute {
            title: "Retry limit".into(),
            file: "src/net.rs".into(),
            reasoning: "the caller already bounds it".into(),
        }],
        noted: vec![Finding {
            severity: Severity::NonBlocking,
            title: "Timeout is fixed".into(),
            file: "src/config.rs".into(),
            ..Finding::default()
        }],
    };
    repo.write_state(7, PR_7, &state).unwrap();

    let text = std::fs::read_to_string(repo.state_path(7, PR_7).unwrap()).unwrap();
    let back: PersistedState = serde_json::from_str(&text).unwrap();
    assert_eq!(2, back.round);
    assert_eq!("b", back.next_actor);
    assert_eq!("abc123", back.pr_head);
    assert!(back.ledger.contains_key("abc123"));
    assert_eq!(
        "the caller already bounds it",
        back.ledger["abc123"].reasoning
    );
    assert_eq!("Unchecked error", back.open_findings[0].title);
    assert_eq!("src/net.rs", back.disputes[0].file);
    assert_eq!("Timeout is fixed", back.noted[0].title);

    repo.clear_state(7, PR_7);
    assert!(!repo.state_path(7, PR_7).unwrap().exists());
}

#[test]
fn a_state_checkpoint_failure_is_reported() {
    use spar::model::{Ledger, PersistedState, Status};

    let fx = repo("state-write-fails");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let state_dir = fx.work.join(".spar");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::write(state_dir.join("state"), "not a directory").unwrap();
    let state = PersistedState {
        version: 1,
        checkpoint: 0,
        round: 0,
        next_actor: "a".into(),
        status: Status::Pending,
        pr_head: "abc123".into(),
        ledger: Ledger::new(),
        filed: vec![],
        upstream: Vec::new(),
        open_findings: vec![],
        disputes: vec![],
        noted: vec![],
    };

    assert!(repo
        .write_state(7, "https://github.com/example/project/pull/7", &state)
        .is_err());
}

#[test]
fn clearing_state_that_was_never_written_is_not_an_error() {
    let fx = repo("clearstate");
    Repo::open(&fx.work, &cfg())
        .unwrap()
        .clear_state(1234, "https://github.com/example/project/pull/1234");
}

// ---------------------------------------------------------------------------
// The binary itself
// ---------------------------------------------------------------------------

fn spar(args: &[&str], cwd: &Path) -> (bool, String, String) {
    spar_with_env(args, cwd, &[])
}

fn spar_with_env(args: &[&str], cwd: &Path, env: &[(&str, &str)]) -> (bool, String, String) {
    let mut command = Command::new(SPAR_BIN);
    command.args(args).current_dir(cwd);
    for (key, value) in env {
        command.env(key, value);
    }
    let out = command.output().unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// What a fake gh says for the checkout's GitHub repository unless its script
/// answers `repo view --json url` itself. spar asks before any `gh api` call
/// that names the repository through `{owner}/{repo}`, for the host.
#[cfg(unix)]
const FAKE_REPO_URL: &str = r#"if [ "$*" = "repo view --json url --jq .url" ]; then
  printf 'https://github.com/example/project\n'
  exit 0
fi
"#;

#[cfg(unix)]
fn executable(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;

    let body = match body.strip_prefix("#!/bin/sh\n") {
        Some(rest)
            if path.file_name() == Some("gh".as_ref())
                && !body.contains("repo view --json url") =>
        {
            format!("#!/bin/sh\n{FAKE_REPO_URL}{rest}")
        }
        _ => body.to_string(),
    };
    std::fs::write(path, body).unwrap();
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions).unwrap();
}

#[cfg(unix)]
fn fake_gemini(bin: &Path) {
    executable(
        bin,
        r#"#!/bin/sh
printf '%s\0' "$@" > "$0.args"
previous=
for arg in "$@"; do
    if [ "$previous" = "--policy" ]; then cat "$arg" > "$0.policy" || exit 1; fi
    previous=$arg
done
case "$*" in
    *"answer plainly"*) printf '%s\n' '{"response":"plain answer","stats":{}}' ;;
    *) printf '%s\n' '{"response":"{\"ok\":true}","stats":{}}' ;;
esac
"#,
    );
}

#[cfg(unix)]
fn gemini_prompt(bin: &Path, options: &[&str]) -> String {
    let captured = std::fs::read_to_string(bin.with_extension("args")).unwrap();
    let mut args: Vec<_> = captured.split_terminator('\0').collect();
    let prompt = args.pop().unwrap();
    let mut expected = options.to_vec();
    if bin.ends_with("gemini") {
        let path = args[options.len() + 1];
        assert!(
            !Path::new(path).exists(),
            "temporary policy was left behind"
        );
        expected.extend(["--policy", path]);
    }
    expected.extend(["--output-format", "json", "-p"]);
    assert_eq!(args, expected);
    prompt.to_string()
}

#[cfg(unix)]
#[test]
fn gemini_only_auto_approves_edits_on_editing_calls() {
    let fx = repo("gemini");
    let bin = fx.dir.join("gemini");
    fake_gemini(&bin);
    let cfg = config::parse(
        "[agents.gemini]\npreset = \"gemini\"\n[agents.codex]\npreset = \"codex\"\n\
         [loop.effort_schedule]\nimplement = \"high\"\n",
    )
    .unwrap();
    let agent = Agent::with_bin(cfg.spec("gemini").unwrap().clone(), &bin);
    let answer = agent
        .ask("answer plainly", &fx.work, &Default::default())
        .unwrap();
    assert_eq!("plain answer", answer);
    assert!(gemini_prompt(&bin, &[]).ends_with("answer plainly"));
    let policy = std::fs::read_to_string(bin.with_extension("policy")).unwrap();
    let rules: toml::Table = toml::from_str(&policy).unwrap();
    let pattern = rules["rule"][0]["commandRegex"].as_str().unwrap();
    let allowed = regex::Regex::new(&format!("^{pattern}")).unwrap();
    assert!(allowed.is_match("git diff --stat origin/main...HEAD\""));
    assert!(!allowed.is_match("git diff --output=unsafe.txt HEAD\""));
    assert!(!allowed.is_match("git status && touch file\""));

    let schema = serde_json::json!({"type": "object"});
    let effort = agent.effort(&cfg, config::Call::Implement);
    let result: serde_json::Value = agent
        .edit_json("fix it", &schema, &fx.work, &effort)
        .unwrap();
    assert_eq!(result, serde_json::json!({"ok": true}));
    let prompt = gemini_prompt(&bin, &["--approval-mode", "auto_edit"]);
    assert!(
        prompt.contains("fix it")
            && prompt.ends_with(&serde_json::to_string_pretty(&schema).unwrap())
    );
}

#[cfg(unix)]
#[test]
fn gemini_agy_fallback_preserves_access_and_uses_its_own_model_and_effort() {
    let fx = repo("geminiagy");
    let bin = fx.dir.join("agy");
    fake_gemini(&bin);
    let cfg = config::parse(
        "[agents.primary]\ncommand = [\"false\"]\neffort = \"low\"\n\
         [agents.primary.fallback]\npreset = \"gemini-agy\"\nmodel = \"gemini-4-neon-medium\"\neffort = \"high\"\n\
         [agents.claude]\npreset = \"claude\"\n",
    )
    .unwrap();
    let mut spec = cfg.spec("primary").unwrap().clone();
    spec.fallback.as_mut().unwrap().command[0] = CommandPart::One(bin.display().to_string());
    let agent = Agent::new(spec);
    let schema = serde_json::json!({"type": "object"});
    let effort = agent.effort(&cfg, config::Call::Review(1));
    let result: serde_json::Value = agent
        .ask_json_alongside("review it", &schema, &fx.work, &effort)
        .unwrap();
    assert_eq!(result, serde_json::json!({"ok": true}));
    let model = &["--model", "gemini-4-neon-medium", "--effort", "high"][..];
    let inline = schema.to_string();
    let review = [model, &["--json-schema", &inline]].concat();
    assert!(gemini_prompt(&bin, &review).ends_with("review it"));

    let effort = agent.effort(&cfg, config::Call::Implement);
    let answer = agent.edit("answer plainly", &fx.work, &effort).unwrap();
    assert_eq!("plain answer", answer);
    let edit = [model, &["--mode", "accept-edits"]].concat();
    assert!(gemini_prompt(&bin, &edit).ends_with("answer plainly"));
}

#[cfg(unix)]
fn spar_with_path(args: &[&str], cwd: &Path, first: &Path) -> (bool, String, String) {
    let mut paths = vec![first.to_path_buf()];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let out = Command::new(SPAR_BIN)
        .args(args)
        .current_dir(cwd)
        .env("PATH", std::env::join_paths(paths).unwrap())
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[cfg(unix)]
fn failed_edit_fixture(
    tag: &str,
    author_script: &str,
    reviewer_script: &str,
) -> (Fixture, PathBuf, PathBuf, String) {
    let fx = repo(tag);
    git(&fx.work, &["checkout", "-q", "-b", "feature"]);
    commit(
        &fx.work,
        "feature.txt",
        "needs review\n",
        "Add the initial change",
    );
    git(&fx.work, &["push", "-q", "-u", "origin", "feature"]);
    git(&fx.work, &["checkout", "-q", "main"]);
    let before = pushed_head(&fx);

    let bin = fx.dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    executable(
        &bin.join("gh"),
        r#"#!/bin/sh
if [ "$1" = "api" ]; then
    printf 'pr\n'
    exit 0
fi
if [ "$1" = "pr" ] && [ "$2" = "view" ]; then
    printf '%s\n' '{"number":42,"url":"https://example.invalid/example/project/pull/42","title":"Test PR","headRefName":"feature","baseRefName":"main","state":"OPEN","closingIssuesReferences":[],"isCrossRepository":false}'
    exit 0
fi
printf '[]\n'
"#,
    );
    let author = bin.join("author");
    let reviewer = bin.join("reviewer");
    executable(&author, author_script);
    executable(&reviewer, reviewer_script);

    let config = fx.dir.join("spar.toml");
    std::fs::write(
        &config,
        format!(
            "[agents.a]\ncommand = [{:?}, \"{{prompt}}\"]\n\
             [agents.b]\ncommand = [{:?}, \"{{prompt}}\"]\n\
             [loop]\nmax_rounds = 1\nkeep_worktrees = true\n\
             [style]\npr_comments = \"none\"\n",
            author.display().to_string(),
            reviewer.display().to_string()
        ),
    )
    .unwrap();

    (fx, bin, config, before)
}

#[cfg(unix)]
fn run_failed_edit(fx: &Fixture, bin: &Path, config: &Path) -> String {
    let (ok, out, err) = spar_with_path(
        &[
            "resume",
            "42",
            "--config",
            config.to_str().unwrap(),
            "--repo",
            fx.work.to_str().unwrap(),
        ],
        &fx.dir,
        bin,
    );
    assert!(!ok, "the edit call should fail:\n{out}\n{err}");
    err
}

#[cfg(unix)]
fn saved_state(fx: &Fixture) -> spar::model::PersistedState {
    let path = fx
        .work
        .join(".spar/state/pr-42@example.invalid+example+project.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[cfg(unix)]
fn pushed_head(fx: &Fixture) -> String {
    git(&fx.dir.join("origin.git"), &["rev-parse", "feature"])
        .trim()
        .to_string()
}

#[cfg(unix)]
fn review_worktree(fx: &Fixture) -> PathBuf {
    fx.work.join(".spar-worktrees/pr-42")
}

#[cfg(unix)]
#[test]
fn a_legacy_resume_migrates_before_the_saved_reviewer_starts() {
    let author = r#"#!/bin/sh
common=$(git rev-parse --git-common-dir)
printf 'called\n' > "$common/../.spar/state/legacy-author-called"
exit 1
"#;
    let reviewer = r#"#!/bin/sh
common=$(git rev-parse --git-common-dir)
state="$common/../.spar/state/pr-42@example.invalid+example+project.json"
head=$(git rev-parse HEAD)
grep -q '"version": 2' "$state" || exit 20
grep -q "\"pr_head\": \"$head\"" "$state" || exit 21
case "$1" in
*"Legacy point"*"the caller already handles it"*) ;;
*) exit 22 ;;
esac
printf 'observed\n' > "$common/../.spar/state/legacy-review-observed"
exit 1
"#;
    let (fx, bin, config, head) = failed_edit_fixture("legacy-state-migration", author, reviewer);
    let state_path = fx
        .work
        .join(".spar/state/pr-42@example.invalid+example+project.json");
    std::fs::create_dir_all(state_path.parent().unwrap()).unwrap();
    let legacy = serde_json::json!({
        "version": 1,
        "round": 1,
        "next_actor": "b",
        "status": "pending",
        "ledger": {
            "legacy-key": {
                "title": "Legacy point",
                "file": "feature.txt",
                "reasoning": "the caller already handles it",
                "round": 1,
                "reraised": 0,
                "outcome": "refuted"
            }
        },
        "filed": []
    });
    std::fs::write(&state_path, serde_json::to_vec_pretty(&legacy).unwrap()).unwrap();

    let (ok, out, err) = spar_with_path(
        &[
            "resume",
            "42",
            "--config",
            config.to_str().unwrap(),
            "--repo",
            fx.work.to_str().unwrap(),
        ],
        &fx.dir,
        &bin,
    );

    assert!(!ok, "the reviewer exits deliberately:\n{out}\n{err}");
    assert!(
        fx.work.join(".spar/state/legacy-review-observed").exists(),
        "the saved reviewer did not observe migrated state:\n{out}\n{err}"
    );
    assert!(
        !fx.work.join(".spar/state/legacy-author-called").exists(),
        "the wrong reviewer was invoked:\n{out}\n{err}"
    );
    assert!(err.contains("round 2, b reviewing"), "{out}\n{err}");

    let migrated = saved_state(&fx);
    assert_eq!(2, migrated.version);
    assert_eq!(1, migrated.round);
    assert_eq!("b", migrated.next_actor);
    assert_eq!(head, migrated.pr_head);
    assert!(migrated
        .ledger
        .values()
        .any(|entry| entry.title == "Legacy point"));
}

/// PR #42 is on `someone`'s fork on an Enterprise host, and gh's default host
/// is signed in as another account and has no #42 in a repository of that
/// name. Origin is a `file://` URL so the fork's URL, built from origin's,
/// reaches a local bare repository.
#[cfg(unix)]
#[test]
fn resume_checks_fork_ownership_on_the_pull_requests_host() {
    let fx = repo("enterprise-fork-resume");
    let origin = fx.dir.join("example/project.git");
    let fork = fx.dir.join("someone/project.git");
    for bare in [&origin, &fork] {
        std::fs::create_dir_all(bare).unwrap();
        git(bare, &["init", "--bare", "-b", "main"]);
    }
    let origin_url = format!("file://{}", origin.display());
    git(&fx.work, &["remote", "set-url", "origin", &origin_url]);
    git(&fx.work, &["push", "-q", "origin", "main"]);
    git(&fx.work, &["checkout", "-q", "-b", "feature"]);
    commit(&fx.work, "feature.txt", "from the fork\n", "Fork work");
    git(
        &fx.work,
        &[
            "push",
            "-q",
            fork.to_str().unwrap(),
            "feature:refs/heads/feature",
        ],
    );
    let fork_head = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    git(&fx.work, &["checkout", "-q", "main"]);

    let bin = fx.dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = fx.dir.join("gh.log");
    executable(
        &bin.join("gh"),
        &format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> '{}'
case "$*" in
  "repo view --json url --jq .url") printf 'https://ghe.example.com/example/project\n' ;;
  "api user --hostname ghe.example.com --jq .login") printf 'someone\n' ;;
  "api user --jq .login") printf 'default-account\n' ;;
  "pr view 42 "*) printf '%s\n' '{{"number":42,"url":"https://ghe.example.com/example/project/pull/42","title":"Fork PR","body":"","headRefName":"feature","baseRefName":"main","state":"OPEN","closingIssuesReferences":[],"isCrossRepository":true,"headRepositoryOwner":{{"login":"someone"}},"headRepository":{{"name":"project"}}}}' ;;
  "api repos/{{owner}}/{{repo}}/issues/42 "*"--hostname ghe.example.com") printf 'pr\n' ;;
  "api repos/{{owner}}/{{repo}}/issues/42 "*) printf 'gh: Not Found (HTTP 404)\n' >&2; exit 1 ;;
  "api "*) printf 'pr\n' ;;
  *) printf '[]\n' ;;
esac
"#,
            log.display()
        ),
    );
    let failing = bin.join("agent");
    executable(&failing, "#!/bin/sh\nexit 1\n");
    let config = fx.dir.join("spar.toml");
    std::fs::write(
        &config,
        format!(
            "[agents.a]\ncommand = [{0:?}, \"{{prompt}}\"]\n\
             [agents.b]\ncommand = [{0:?}, \"{{prompt}}\"]\n\
             [loop]\nmax_rounds = 1\nkeep_worktrees = true\n\
             [style]\npr_comments = \"none\"\n",
            failing.display().to_string()
        ),
    )
    .unwrap();

    let (_, out, err) = spar_with_path(
        &[
            "resume",
            "42",
            "--config",
            config.to_str().unwrap(),
            "--repo",
            fx.work.to_str().unwrap(),
        ],
        &fx.dir,
        &bin,
    );

    let said = format!("{out}{err}");
    assert!(!said.contains("comes from a fork"), "{said}");
    assert!(
        said.contains("PR #42: no prior spar state, starting fresh"),
        "{said}"
    );
    assert_eq!(
        fork_head,
        git(&review_worktree(&fx), &["rev-parse", "HEAD"]).trim()
    );
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(
        calls.contains("api user --hostname ghe.example.com --jq .login"),
        "{calls}"
    );
}

/// gh cannot say which host holds the checkout's repository, and its default
/// host would answer for #42. Classifying there could pick up an unrelated
/// item, so resume stops before asking it.
#[cfg(unix)]
#[test]
fn an_unknown_repository_host_is_not_read_as_a_missing_item() {
    let fx = repo("unknown-repository-host");
    let log = fx.dir.join("gh.log");
    let gh = format!(
        r#"printf '%s\n' "$*" >> '{}'
case "$*" in
  "repo view --json url --jq .url") printf 'HTTP 502: Bad Gateway\n' >&2; exit 1 ;;
  *) printf 'pr\n' ;;
esac"#,
        log.display()
    );
    let (config, path) = brainstorm_commands(&fx, "", "", &gh);

    let (ok, out, err) = spar_with_env(
        &[
            "resume",
            "42",
            "--config",
            config.to_str().unwrap(),
            "--repo",
            fx.work.to_str().unwrap(),
        ],
        &fx.dir,
        &[("PATH", path.as_str())],
    );

    let said = format!("{out}{err}");
    assert!(!ok, "{said}");
    assert!(
        said.contains("could not tell which GitHub host holds this repository"),
        "{said}"
    );
    assert!(!said.contains("no issue or pull request"), "{said}");
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(!calls.contains("issues/42"), "{calls}");
}

/// `GH_REPO` names the repository, and no remote points at a GitHub host.
/// `gh api` takes `{owner}/{repo}` from `GH_REPO`, so its host comes from there
/// too.
#[cfg(unix)]
#[test]
fn the_repository_host_follows_gh_repo() {
    let fx = repo("gh-repo-host");
    let log = fx.dir.join("gh.log");
    let gh = format!(
        r#"printf '%s\n' "$*" >> '{}'
case "$*" in
  "repo view --json url --jq .url ghe.example.com/example/project") printf 'https://ghe.example.com/example/project\n' ;;
  "repo view --json url --jq .url") printf 'none of the git remotes configured for this repository point to a known GitHub host.\n' >&2; exit 1 ;;
  *) printf 'pr\n' ;;
esac"#,
        log.display()
    );
    let (config, path) = brainstorm_commands(&fx, "", "", &gh);

    let (_, out, err) = spar_with_env(
        &[
            "resume",
            "42",
            "--config",
            config.to_str().unwrap(),
            "--repo",
            fx.work.to_str().unwrap(),
        ],
        &fx.dir,
        &[
            ("PATH", path.as_str()),
            ("GH_REPO", "ghe.example.com/example/project"),
        ],
    );

    let said = format!("{out}{err}");
    assert!(
        !said.contains("could not tell which GitHub host holds this repository"),
        "{said}"
    );
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(
        calls
            .lines()
            .any(|c| c.contains("issues/42") && c.ends_with("--hostname ghe.example.com")),
        "{calls}"
    );
}

/// `spar <args>` against PR #70, which closes `links`, where #42 is an issue
/// and every local issue reads as "Requirements of local issue N". Returns
/// every prompt the reviewers were given, and the run's output. Each reviewer
/// fails, which ends the pull request's loop after its first review.
#[cfg(unix)]
fn first_review_prompt_on_linked_pr(
    tag: &str,
    links: &str,
    args: &[&str],
    fail_first_lookup: bool,
) -> (String, String) {
    let fx = repo(tag);
    git(&fx.work, &["checkout", "-q", "-b", "feature"]);
    commit(&fx.work, "export.txt", "csv\n", "Add the export");
    git(&fx.work, &["push", "-q", "-u", "origin", "feature"]);
    git(&fx.work, &["checkout", "-q", "main"]);

    let bin = fx.dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    if fail_first_lookup {
        std::fs::write(bin.join("fail-pr-view"), "").unwrap();
    }
    let gh = r#"#!/bin/sh
case "$1 $2" in
  "api "*)
    case "$*" in
      *"/issues/42"*) printf 'issue\n' ;;
      *) printf 'pr\n' ;;
    esac
    ;;
  "pr view")
    if [ -f "${0%/*}/fail-pr-view" ]; then
      rm "${0%/*}/fail-pr-view"
      exit 1
    fi
    printf '%s\n' '{"number":70,"url":"https://github.com/example/project/pull/70","title":"Export","body":"","headRefName":"feature","baseRefName":"main","state":"OPEN","closingIssuesReferences":LINKS,"isCrossRepository":false}'
    ;;
  "pr list")
    case "$*" in
      *closingIssuesReferences*) printf '%s\n' '[{"number":70,"url":"https://github.com/example/project/pull/70","title":"Export","baseRefName":"main","closingIssuesReferences":LINKS}]' ;;
      *) printf '[]\n' ;;
    esac
    ;;
  "issue view")
    printf '{"number":%s,"title":"Issue %s","body":"Requirements of local issue %s","state":"OPEN","labels":[],"url":"https://github.com/example/project/issues/%s"}\n' "$3" "$3" "$3" "$3"
    ;;
  *) printf '[]\n' ;;
esac
"#;
    executable(&bin.join("gh"), &gh.replace("LINKS", links));
    let prompts = fx.dir.join("prompts.log");
    let agent = bin.join("agent");
    executable(
        &agent,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$1\" >> {:?}\nexit 1\n",
            prompts.display().to_string()
        ),
    );
    let config = fx.dir.join("spar.toml");
    let command = serde_json::to_string(agent.to_str().unwrap()).unwrap();
    std::fs::write(
        &config,
        format!(
            "[agents.a]\ncommand = [{command}, \"{{prompt}}\"]\n\
             [agents.b]\ncommand = [{command}, \"{{prompt}}\"]\n\
             [loop]\nmax_rounds = 1\nkeep_worktrees = true\n\
             [style]\npr_comments = \"none\"\n"
        ),
    )
    .unwrap();

    let mut argv = args.to_vec();
    argv.extend([
        "--config",
        config.to_str().unwrap(),
        "--repo",
        fx.work.to_str().unwrap(),
    ]);
    let (ok, out, err) = spar_with_path(&argv, &fx.dir, &bin);

    assert!(!ok, "the reviewer exits deliberately:\n{out}\n{err}");
    let prompts = std::fs::read_to_string(&prompts).unwrap_or_default();
    assert!(
        prompts.contains("Review the changes on this branch"),
        "no review was asked for:\n{prompts}\n{out}\n{err}"
    );
    (prompts, format!("{out}{err}"))
}

/// A link to another repository's #41 names a number that means a different
/// issue here, so it is passed over for the local issue the PR also closes.
#[cfg(unix)]
#[test]
fn resuming_a_pr_reads_its_local_closing_issue_not_a_foreign_one_listed_first() {
    let (prompts, _) = first_review_prompt_on_linked_pr(
        "resume-foreign-link-first",
        r#"[{"number":41,"url":"https://github.com/someone/other/issues/41"},{"number":42,"url":"https://github.com/example/project/issues/42"}]"#,
        &["resume", "70"],
        false,
    );

    assert!(
        prompts.contains("Issue #42 as filed, at https://github.com/example/project/issues/42"),
        "{prompts}"
    );
    assert!(
        prompts.contains("Requirements of local issue 42"),
        "{prompts}"
    );
    assert!(
        !prompts.contains("Requirements of local issue 41"),
        "{prompts}"
    );
}

#[cfg(unix)]
#[test]
fn resuming_a_pr_that_closes_only_foreign_issues_reads_no_local_issue() {
    let (prompts, _) = first_review_prompt_on_linked_pr(
        "resume-foreign-link-only",
        r#"[{"number":41,"url":"https://github.com/someone/other/issues/41"}]"#,
        &["resume", "70"],
        false,
    );

    assert!(!prompts.contains("as filed"), "{prompts}");
    assert!(
        !prompts.contains("Requirements of local issue"),
        "{prompts}"
    );
}

/// The PR closes #41 and #42, and #42 is the one asked for.
#[cfg(unix)]
#[test]
fn resuming_the_pr_found_for_an_issue_reads_that_issue() {
    let (prompts, _) = first_review_prompt_on_linked_pr(
        "resume-requested-issue",
        r#"[{"number":41,"url":"https://github.com/example/project/issues/41"},{"number":42,"url":"https://github.com/example/project/issues/42"}]"#,
        &["resume", "42"],
        false,
    );

    assert!(
        prompts.contains("Requirements of local issue 42"),
        "{prompts}"
    );
    assert!(
        !prompts.contains("Requirements of local issue 41"),
        "{prompts}"
    );
}

/// Naming the issue and its PR together, where the PR lists #41 first. The PR
/// is reviewed once, against #42, and never against #41's checklist.
#[cfg(unix)]
fn assert_named_pr_reviewed_for_named_issue(args: &[&str], fail_first_lookup: bool) {
    let (prompts, log) = first_review_prompt_on_linked_pr(
        args[0],
        r#"[{"number":41,"url":"https://github.com/example/project/issues/41"},{"number":42,"url":"https://github.com/example/project/issues/42"}]"#,
        args,
        fail_first_lookup,
    );

    assert!(
        prompts.contains("Requirements of local issue 42"),
        "{prompts}"
    );
    assert!(
        !prompts.contains("Requirements of local issue 41"),
        "{prompts}"
    );
    let resumed = log
        .lines()
        .filter(|line| {
            line.contains("PR #70: no prior spar state") || line.contains("PR #70: resuming at")
        })
        .count();
    assert_eq!(1, resumed, "{log}");
}

#[cfg(unix)]
#[test]
fn running_an_issue_and_its_pr_reviews_the_pr_for_that_issue() {
    assert_named_pr_reviewed_for_named_issue(&["run", "42", "70", "--auto-merge"], false);
}

#[cfg(unix)]
#[test]
fn resuming_an_issue_and_its_pr_reviews_the_pr_once_for_that_issue() {
    assert_named_pr_reviewed_for_named_issue(&["resume", "42", "70", "--auto-merge"], false);
}

#[cfg(unix)]
#[test]
fn named_pr_uses_named_issue_after_a_transient_lookup_failure() {
    for command in ["run", "resume"] {
        assert_named_pr_reviewed_for_named_issue(&[command, "42", "70", "--auto-merge"], true);
    }
}

#[cfg(unix)]
#[test]
fn named_pr_uses_repeated_issue_once() {
    for command in ["run", "resume"] {
        assert_named_pr_reviewed_for_named_issue(
            &[command, "42", "42", "70", "--auto-merge"],
            false,
        );
    }
}

/// The PR also closes #41, and reviewing against that checklist instead
/// could approve and merge it for the wrong issue.
#[cfg(unix)]
#[test]
fn resuming_for_an_issue_that_cannot_be_read_reviews_nothing() {
    assert_unreadable_issue_reviews_nothing("resume-requested-issue-unreadable", &["resume", "42"]);
}

#[cfg(unix)]
#[test]
fn running_an_unreadable_issue_and_its_pr_reviews_nothing() {
    assert_unreadable_issue_reviews_nothing(
        "run-issue-and-pr-unreadable",
        &["run", "42", "70", "--auto-merge"],
    );
}

#[cfg(unix)]
#[test]
fn resuming_an_unreadable_issue_and_its_pr_reviews_nothing() {
    assert_unreadable_issue_reviews_nothing(
        "resume-issue-and-pr-unreadable",
        &["resume", "42", "70", "--auto-merge"],
    );
}

/// `spar <args>` where PR #70 closes #41 and #42, and #42 cannot be read.
#[cfg(unix)]
fn assert_unreadable_issue_reviews_nothing(tag: &str, args: &[&str]) {
    let fx = repo(tag);
    git(&fx.work, &["checkout", "-q", "-b", "feature"]);
    commit(&fx.work, "export.txt", "csv\n", "Add the export");
    git(&fx.work, &["push", "-q", "-u", "origin", "feature"]);
    git(&fx.work, &["checkout", "-q", "main"]);
    let bin = fx.dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let links = r#"[{"number":41,"url":"https://github.com/example/project/issues/41"},{"number":42,"url":"https://github.com/example/project/issues/42"}]"#;
    let gh = r#"#!/bin/sh
case "$1 $2" in
  "api "*)
    case "$*" in
      *"/issues/42"*) printf 'issue\n' ;;
      *) printf 'pr\n' ;;
    esac
    ;;
  "pr view")
    printf '%s\n' '{"number":70,"url":"https://github.com/example/project/pull/70","title":"Export","body":"","headRefName":"feature","baseRefName":"main","state":"OPEN","closingIssuesReferences":LINKS,"isCrossRepository":false}'
    ;;
  "pr list")
    printf '%s\n' '[{"number":70,"url":"https://github.com/example/project/pull/70","title":"Export","baseRefName":"main","closingIssuesReferences":LINKS}]'
    ;;
  "issue view")
    case "$3" in
      42) echo "issue view failed" >&2; exit 1 ;;
      *) printf '{"number":%s,"title":"Issue %s","body":"Requirements of local issue %s","state":"OPEN","labels":[],"url":"https://github.com/example/project/issues/%s"}\n' "$3" "$3" "$3" "$3" ;;
    esac
    ;;
  *) printf '[]\n' ;;
esac
"#;
    executable(&bin.join("gh"), &gh.replace("LINKS", links));
    let prompts = fx.dir.join("prompts.log");
    let agent = bin.join("agent");
    executable(
        &agent,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$1\" >> {:?}\nexit 1\n",
            prompts.display().to_string()
        ),
    );
    let config = fx.dir.join("spar.toml");
    let command = serde_json::to_string(agent.to_str().unwrap()).unwrap();
    std::fs::write(
        &config,
        format!(
            "[agents.a]\ncommand = [{command}, \"{{prompt}}\"]\n\
             [agents.b]\ncommand = [{command}, \"{{prompt}}\"]\n"
        ),
    )
    .unwrap();

    let mut argv = args.to_vec();
    argv.extend([
        "--config",
        config.to_str().unwrap(),
        "--repo",
        fx.work.to_str().unwrap(),
    ]);
    let (ok, out, err) = spar_with_path(&argv, &fx.dir, &bin);

    assert!(!ok, "{out}\n{err}");
    assert!(!prompts.exists(), "an agent ran:\n{out}\n{err}");
    assert!(
        format!("{out}{err}").contains("could not read the issue"),
        "{out}\n{err}"
    );
}

/// The clone `resume_onto_release` resumes from.
#[cfg(unix)]
#[derive(Clone, Copy)]
enum ReleaseClone {
    /// The work tree that pushed both branches, with `release/current` never
    /// fetched.
    Unfetched,
    /// A `--depth 1` clone of origin, which has both tips and none of the
    /// history joining them.
    Shallow,
}

/// A `--depth 1` clone of the fixture's origin, where `feature` is one commit
/// ahead of `release/current`. It has both tips and none of the history
/// joining them.
#[cfg(unix)]
fn shallow_release_clone(fx: &Fixture) -> PathBuf {
    // A local path ignores --depth, so the clone goes over a URL.
    let url = format!("file://{}", fx.dir.join("origin.git").display());
    let shallow = fx.dir.join("shallow");
    git(
        &fx.dir,
        &[
            "clone",
            "-q",
            "--depth",
            "1",
            "--no-single-branch",
            &url,
            shallow.to_str().unwrap(),
        ],
    );
    git(&shallow, &["config", "user.email", "spar@example.invalid"]);
    git(&shallow, &["config", "user.name", "spar test"]);
    git(&shallow, &["config", "commit.gpgsign", "false"]);
    git(
        &shallow,
        &["rev-parse", "--verify", "origin/release/current"],
    );
    git(&shallow, &["rev-parse", "--verify", "origin/feature"]);
    let joined = Command::new("git")
        .args(["merge-base", "origin/release/current", "origin/feature"])
        .current_dir(&shallow)
        .output()
        .unwrap();
    assert!(!joined.status.success(), "the clone is not shallow enough");
    shallow
}

/// `spar resume 42 --base <base>` with auto-merge on, where PR #42's branch
/// is one commit ahead of `release/current` on origin. `agent` is the body of
/// both agents' script, with `DIR` standing for the fixture directory. Returns
/// the fixture and what spar said.
#[cfg(unix)]
fn resume_onto_release(
    tag: &str,
    clone: ReleaseClone,
    base: &str,
    agent: &str,
) -> (Fixture, bool, String) {
    let fx = repo(tag);
    git(&fx.work, &["checkout", "-q", "-b", "release/current"]);
    commit(&fx.work, "release.txt", "release\n", "Start the release");
    git(&fx.work, &["push", "-q", "origin", "release/current"]);
    git(&fx.work, &["checkout", "-q", "-b", "feature"]);
    commit(&fx.work, "feature.txt", "feature\n", "Add the feature");
    git(&fx.work, &["push", "-q", "origin", "feature"]);
    let head = git(&fx.work, &["rev-parse", "HEAD"]);
    git(&fx.work, &["checkout", "-q", "main"]);
    let checkout = match clone {
        ReleaseClone::Unfetched => {
            git(&fx.work, &["branch", "-q", "-D", "release/current"]);
            git(
                &fx.work,
                &["update-ref", "-d", "refs/remotes/origin/release/current"],
            );
            assert!(git(&fx.work, &["for-each-ref", "refs/remotes/origin/release"]).is_empty());
            fx.work.clone()
        }
        ReleaseClone::Shallow => shallow_release_clone(&fx),
    };

    let bin = fx.dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let gh = r#"#!/bin/sh
printf '%s\n' "$*" >> DIR/gh.log
case "$1 $2" in
  "api "*) printf 'pr\n' ;;
  "pr view")
    printf '%s\n' '{"number":42,"url":"https://example.invalid/example/project/pull/42","title":"Test PR","headRefName":"feature","headRefOid":"HEAD_OID","baseRefName":"release/current","state":"OPEN","closingIssuesReferences":[],"isCrossRepository":false}'
    ;;
  *) printf '[]\n' ;;
esac
"#;
    let dir = fx.dir.to_str().unwrap();
    executable(
        &bin.join("gh"),
        &gh.replace("DIR", dir).replace("HEAD_OID", head.trim()),
    );
    let script = bin.join("agent");
    executable(&script, &agent.replace("DIR", dir));
    let config = fx.dir.join("spar.toml");
    let command = serde_json::to_string(script.to_str().unwrap()).unwrap();
    std::fs::write(
        &config,
        format!(
            "[agents.a]\ncommand = [{command}, \"{{prompt}}\"]\n\
             [agents.b]\ncommand = [{command}, \"{{prompt}}\"]\n\
             [loop]\nmax_rounds = 1\nkeep_worktrees = true\nauto_merge = true\n\
             [style]\npr_comments = \"none\"\n"
        ),
    )
    .unwrap();

    let (ok, out, err) = spar_with_path(
        &[
            "resume",
            "42",
            "--base",
            base,
            "--config",
            config.to_str().unwrap(),
            "--repo",
            checkout.to_str().unwrap(),
        ],
        &fx.dir,
        &bin,
    );
    (fx, ok, format!("{out}{err}"))
}

#[cfg(unix)]
#[test]
fn resuming_onto_an_unfetched_base_fetches_it_before_review() {
    let (fx, ok, said) = resume_onto_release(
        "resume-unfetched-base",
        ReleaseClone::Unfetched,
        "release/current",
        r#"#!/bin/sh
printf '%s\n' "$1" >> DIR/prompts.log
if git rev-parse --verify --quiet 'origin/release/current^{commit}' >/dev/null; then
  git diff --name-only origin/release/current...HEAD > DIR/diff
else
  printf 'unresolved\n' > DIR/diff
fi
exit 1
"#,
    );

    assert!(!ok, "the reviewer exits deliberately:\n{said}");
    let prompts = std::fs::read_to_string(fx.dir.join("prompts.log")).unwrap_or_default();
    assert!(
        prompts.contains("origin/release/current"),
        "{prompts}\n{said}"
    );
    assert_eq!(
        "feature.txt\n",
        std::fs::read_to_string(fx.dir.join("diff")).unwrap(),
        "{said}"
    );
}

#[cfg(unix)]
#[test]
fn resuming_onto_a_base_that_does_not_resolve_reviews_and_merges_nothing() {
    let (fx, ok, said) = resume_onto_release(
        "resume-unresolved-base",
        ReleaseClone::Unfetched,
        "release/missing",
        r#"#!/bin/sh
printf '%s\n' "$1" >> DIR/prompts.log
printf '%s\n' '{"verdict":"approve","next_action":"merge","summary":"Looks fine","findings":[]}'
"#,
    );

    assert!(!ok, "{said}");
    assert!(
        !fx.dir.join("prompts.log").exists(),
        "an agent ran:\n{said}"
    );
    assert!(
        said.contains("could not resolve `release/missing`, the base selected for PR #42"),
        "{said}"
    );
    assert!(said.contains("was not reviewed or merged"), "{said}");
    let calls = std::fs::read_to_string(fx.dir.join("gh.log")).unwrap_or_default();
    assert!(!calls.contains("pr merge"), "{calls}");
}

#[cfg(unix)]
#[test]
fn resuming_in_a_shallow_clone_without_a_merge_base_reviews_and_merges_nothing() {
    let (fx, ok, said) = resume_onto_release(
        "resume-shallow-base",
        ReleaseClone::Shallow,
        "release/current",
        r#"#!/bin/sh
printf '%s\n' "$1" >> DIR/prompts.log
git diff --name-only origin/release/current...HEAD >> DIR/diff 2>&1
printf '%s\n' '{"verdict":"approve","next_action":"merge","summary":"Looks fine","findings":[]}'
"#,
    );

    assert!(!ok, "{said}");
    assert!(
        !fx.dir.join("prompts.log").exists(),
        "an agent ran:\n{said}"
    );
    assert!(
        said.contains("PR #42 and `release/current`, the base selected for it, share no history"),
        "{said}"
    );
    assert!(said.contains("git fetch --unshallow origin"), "{said}");
    assert!(said.contains("was not reviewed or merged"), "{said}");
    let calls = std::fs::read_to_string(fx.dir.join("gh.log")).unwrap_or_default();
    assert!(!calls.contains("pr merge"), "{calls}");
}

#[cfg(unix)]
fn assert_failed_reset_was_not_published(fx: &Fixture, before: &str, error: &str) {
    assert_eq!(before, pushed_head(fx));
    assert_ne!(
        before,
        git(&review_worktree(fx), &["rev-parse", "HEAD"]).trim()
    );
    assert!(
        error.contains("does not contain the previous branch tip"),
        "{error}"
    );
    assert!(error.contains("kept for recovery"), "{error}");
    let saved = saved_state(fx);
    assert_eq!(before, saved.pr_head);
    assert_eq!(1, saved.open_findings.len());
}

#[cfg(unix)]
const BLOCKING_REVIEW: &str = r#"{"verdict":"changes_requested","next_action":"fix_myself","summary":"One blocker.","findings":[{"severity":"blocking","title":"Fix the branch","detail":"Confirmed in the fixture.","file":"feature.txt","in_scope":true}]}"#;

#[cfg(unix)]
#[test]
fn custom_ignored_output_survives_edit_push_and_following_review() {
    ignored_dependencies_survive_review(false, false);
}

#[cfg(unix)]
#[test]
fn ignored_dependency_attributes_survive_an_author_response() {
    ignored_dependencies_survive_review(true, false);
}

#[cfg(unix)]
#[test]
fn ignored_artifacts_deleted_between_git_listings_do_not_stop_review() {
    ignored_dependencies_survive_review(false, true);
}

#[cfg(unix)]
fn ignored_dependencies_survive_review(author_responds: bool, race_output: bool) {
    let reviewer = format!(
        r#"#!/bin/sh
set -eu
case "$1" in
*"chose to fix the blocking findings yourself"*)
    printf 'fixed\n' > feature.txt
    mkdir -p manager/public/assets
    printf 'bundle\n' > manager/public/assets/index-DUym-Rfj.js
    mkdir -p manager/node_modules/http-proxy
    printf 'package-lock.json binary\n' > manager/node_modules/http-proxy/.gitattributes
    printf '%s\n' '{{"summary":"Fix the branch","fixes":[]}}'
    ;;
*) printf '%s\n' '{}' ;;
esac
"#,
        BLOCKING_REVIEW
    );
    let author = r#"#!/bin/sh
set -eu
printf 'rebuilt bundle\n' > manager/public/assets/index-DUym-Rfj.js
printf '%s\n' '{"verdict":"approve","next_action":"merge","summary":"Verified the fix.","findings":[]}'
"#;
    let response = r#"#!/bin/sh
set -eu
printf 'fixed\n' > feature.txt
mkdir -p manager/public/assets manager/node_modules/http-proxy
printf 'rebuilt bundle\n' > manager/public/assets/index-DUym-Rfj.js
printf 'package-lock.json binary\n' > manager/node_modules/http-proxy/.gitattributes
printf '%s\n' '{"summary":"Fix the branch","dispositions":[{"title":"Fix the branch","file":"feature.txt","action":"fixed","reasoning":"Fixed the fixture.","new_issue_title":null,"new_issue_body":null}]}'
"#;
    let hand_back = format!(
        r#"#!/bin/sh
if [ "$(cat feature.txt)" = fixed ]; then
    printf '%s\n' '{{"verdict":"approve","next_action":"merge","summary":"Verified the fix.","findings":[]}}'
else
    printf '%s\n' '{}'
fi
"#,
        BLOCKING_REVIEW.replace("fix_myself", "hand_back")
    );
    let (author, reviewer) = if author_responds {
        (response, hand_back.as_str())
    } else {
        (author, reviewer.as_str())
    };
    let (fx, bin, config, _) = failed_edit_fixture("custom-output-rounds", author, reviewer);
    git(&fx.work, &["checkout", "-q", "feature"]);
    commit(
        &fx.work,
        ".gitignore",
        "manager/public/\nmanager/node_modules/\n",
        "Ignore custom output",
    );
    git(&fx.work, &["push", "-q", "origin", "feature"]);
    git(&fx.work, &["checkout", "-q", "main"]);
    let before = pushed_head(&fx);
    let settings = std::fs::read_to_string(&config)
        .unwrap()
        .replace("max_rounds = 1", "max_rounds = 2");
    std::fs::write(&config, settings).unwrap();
    let gh_path = bin.join("gh");
    let gh = std::fs::read_to_string(&gh_path).unwrap();
    let head_query = r#"case "$*" in
*"--json headRefOid"*)
    head=$(git ls-remote origin refs/heads/feature | cut -f1)
    printf '{"headRefOid":"%s"}\n' "$head"
    exit 0
    ;;
esac
"#;
    executable(
        &gh_path,
        &gh.replacen("#!/bin/sh\n", &format!("#!/bin/sh\n{head_query}"), 1),
    );

    if race_output {
        let real_git = Command::new("/bin/sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap();
        assert!(real_git.status.success());
        let real_git = String::from_utf8(real_git.stdout).unwrap();
        let real_git = format!("'{}'", real_git.trim().replace('\'', "'\\''"));
        let shim = r#"#!/bin/sh
set -eu
case "$*" in
*"ls-files --others -z"|*"ls-files --others --exclude-standard -z")
    artifact="manager/public/assets/transient-$$.js"
    if REAL_GIT check-ignore -q "$artifact"; then
        mkdir -p manager/public/assets
        printf 'temporary build output\n' > "$artifact"
        REAL_GIT "$@"
        rm "$artifact"
        printf 'triggered\n' > "$(dirname "$0")/race-triggered"
        exit 0
    fi
    ;;
esac
exec REAL_GIT "$@"
"#;
        executable(&bin.join("git"), &shim.replace("REAL_GIT", &real_git));
    }

    let (ok, out, err) = spar_with_path(
        &[
            "resume",
            "42",
            "--config",
            config.to_str().unwrap(),
            "--repo",
            fx.work.to_str().unwrap(),
        ],
        &fx.dir,
        &bin,
    );

    assert!(ok, "{out}\n{err}");
    if race_output {
        assert!(
            bin.join("race-triggered").exists(),
            "the build race must run"
        );
    }
    assert!(out.contains("approved"), "{out}\n{err}");
    assert_ne!(before, pushed_head(&fx));
    let worktree = review_worktree(&fx);
    assert_eq!("fixed\n", git(&worktree, &["show", "HEAD:feature.txt"]));
    assert!(git(
        &worktree,
        &[
            "ls-tree",
            "-r",
            "--name-only",
            "HEAD",
            "--",
            "manager/public/"
        ]
    )
    .is_empty());
    assert_eq!(
        "rebuilt bundle\n",
        std::fs::read_to_string(worktree.join("manager/public/assets/index-DUym-Rfj.js")).unwrap()
    );
    assert!(git(
        &worktree,
        &["status", "--porcelain", "--untracked-files=all"]
    )
    .is_empty());
    assert_eq!(
        "package-lock.json binary\n",
        std::fs::read_to_string(worktree.join("manager/node_modules/http-proxy/.gitattributes"))
            .unwrap()
    );
    assert!(!std::fs::read_dir(&worktree)
        .unwrap()
        .flatten()
        .any(|entry| entry
            .file_name()
            .to_string_lossy()
            .starts_with(".spar-recovery-needed-")));

    // A later invocation must not fail because cleanup cannot delete the
    // custom output it deliberately accepted in the preceding invocation.
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (resumed, _) = repo
        .worktree_for_pr(&pr(42, "feature"), &PushTarget::Origin)
        .unwrap();
    assert_eq!(
        resumed.canonicalize().unwrap(),
        worktree.canonicalize().unwrap()
    );
    assert_eq!("fixed\n", git(&resumed, &["show", "HEAD:feature.txt"]));
    assert!(!resumed
        .join("manager/public/assets/index-DUym-Rfj.js")
        .exists());
    let retained = std::fs::read_dir(worktree.parent().unwrap())
        .unwrap()
        .flatten()
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("retained-pr-42-")
        })
        .expect("the previous checkout and ignored files remain recoverable")
        .path();
    assert_eq!(
        "rebuilt bundle\n",
        std::fs::read_to_string(retained.join("manager/public/assets/index-DUym-Rfj.js")).unwrap()
    );
    assert_eq!(
        "package-lock.json binary\n",
        std::fs::read_to_string(retained.join("manager/node_modules/http-proxy/.gitattributes"))
            .unwrap()
    );
}

#[cfg(unix)]
#[test]
fn a_failed_self_fix_publishes_its_clean_commit() {
    let reviewer = format!(
        r#"#!/bin/sh
case "$1" in
*"chose to fix the blocking findings yourself"*)
    printf 'fixed\n' > feature.txt
    git add feature.txt
    git commit -q -m 'Fix the review finding'
    exit 1
    ;;
*)
    printf '%s\n' '{}'
    ;;
esac
"#,
        BLOCKING_REVIEW
    );
    let (fx, bin, config, before) =
        failed_edit_fixture("failed-self-fix", "#!/bin/sh\nprintf '{}\n'\n", &reviewer);

    run_failed_edit(&fx, &bin, &config);

    let pushed = pushed_head(&fx);
    let saved = saved_state(&fx);
    assert_ne!(before, pushed);
    assert_eq!(pushed, saved.pr_head);
    assert_eq!("a", saved.next_actor);
    // The commit is published, and the finding stays open: the call failed
    // before reporting, so nothing claims this point was answered. A commit
    // landing says one thing was done, not which.
    assert_eq!(1, saved.open_findings.len());
}

#[cfg(unix)]
#[test]
fn a_failed_author_response_preserves_findings_on_the_published_head() {
    let author = r#"#!/bin/sh
case "$1" in
*"choose exactly one disposition"*)
    if [ ! -f response.txt ]; then
        printf 'fixed\n' > response.txt
        git add response.txt
        git commit -q -m 'Address the review finding'
    fi
    printf 'not json\n'
    ;;
*)
    printf '{}\n'
    ;;
esac
"#;
    let review = BLOCKING_REVIEW.replace("fix_myself", "hand_back");
    let reviewer = format!("#!/bin/sh\nprintf '%s\\n' '{}'\n", review);
    let (fx, bin, config, before) =
        failed_edit_fixture("failed-author-response", author, &reviewer);

    run_failed_edit(&fx, &bin, &config);

    let pushed = pushed_head(&fx);
    let saved = saved_state(&fx);
    assert_ne!(before, pushed);
    assert_eq!(pushed, saved.pr_head);
    assert_eq!("b", saved.next_actor);
    assert_eq!(1, saved.open_findings.len());
    assert_eq!("Fix the branch", saved.open_findings[0].title);
}

#[cfg(unix)]
#[test]
fn a_line_free_disposition_records_the_committed_fix() {
    let author = r#"#!/bin/sh
case "$1" in
*"choose exactly one disposition"*)
    printf 'fixed\n' > feature.txt
    git add feature.txt
    git commit -q -m 'Address the review finding'
    printf '%s\n' '{"summary":"Fixed the finding.","dispositions":[{"title":"Fix the branch","file":"feature.txt","action":"fixed","reasoning":"Updated the feature and committed the result.","new_issue_title":null,"new_issue_body":null}]}'
    ;;
*)
    exit 1
    ;;
esac
"#;
    let review = r#"{"verdict":"changes_requested","next_action":"hand_back","summary":"One blocker.","findings":[{"severity":"blocking","title":"Fix the branch","detail":"Confirmed in the fixture.","file":"feature.txt:1","in_scope":true}]}"#;
    let reviewer = format!(
        r#"#!/bin/sh
case "$1" in
*"This closes the review"*) exit 1 ;;
*) printf '%s\n' '{}' ;;
esac
"#,
        review
    );
    let (fx, bin, config, before) = failed_edit_fixture("line-free-disposition", author, &reviewer);

    run_failed_edit(&fx, &bin, &config);

    let pushed = pushed_head(&fx);
    let saved = saved_state(&fx);
    assert_ne!(before, pushed);
    assert_eq!(pushed, saved.pr_head);
    assert!(saved.open_findings.is_empty());
    let fixed = saved
        .ledger
        .values()
        .find(|entry| entry.title == "Fix the branch")
        .expect("fixed ledger entry");
    assert_eq!("feature.txt:1", fixed.file);
    assert_eq!(spar::model::Settled::Fixed, fixed.outcome);
}

#[cfg(unix)]
#[test]
fn a_failed_self_fix_keeps_uncommitted_files_local() {
    let reviewer = format!(
        r#"#!/bin/sh
case "$1" in
*"chose to fix the blocking findings yourself"*)
    printf 'uncommitted\n' > feature.txt
    exit 1
    ;;
*)
    printf '%s\n' '{}'
    ;;
esac
"#,
        BLOCKING_REVIEW
    );
    let (fx, bin, config, before) = failed_edit_fixture(
        "failed-self-fix-uncommitted",
        "#!/bin/sh\nprintf '{}\n'\n",
        &reviewer,
    );

    run_failed_edit(&fx, &bin, &config);

    assert_eq!(before, pushed_head(&fx));
    assert_eq!(
        "uncommitted\n",
        std::fs::read_to_string(review_worktree(&fx).join("feature.txt")).unwrap()
    );
    assert!(!git(&review_worktree(&fx), &["status", "--porcelain"]).is_empty());
}

#[cfg(unix)]
#[test]
fn a_failed_self_fix_refuses_unsafe_ignored_output() {
    let reviewer = format!(
        r#"#!/bin/sh
case "$1" in
*"chose to fix the blocking findings yourself"*)
    printf 'fixed\n' > feature.txt
    git add feature.txt
    git commit -q -m 'Fix the review finding'
    mkdir -p generated
    printf 'keep me\n' > generated/fixture.txt
    exit 1
    ;;
*)
    printf '%s\n' '{}'
    ;;
esac
"#,
        BLOCKING_REVIEW
    );
    let (fx, bin, config, _) = failed_edit_fixture(
        "failed-self-fix-ignored",
        "#!/bin/sh\nprintf '{}\n'\n",
        &reviewer,
    );
    git(&fx.work, &["checkout", "-q", "feature"]);
    commit(
        &fx.work,
        ".gitignore",
        "generated/\n",
        "Ignore generated output",
    );
    git(&fx.work, &["push", "-q", "origin", "feature"]);
    git(&fx.work, &["checkout", "-q", "main"]);
    let before = pushed_head(&fx);

    let error = run_failed_edit(&fx, &bin, &config);

    let worktree = review_worktree(&fx);
    assert_eq!(before, pushed_head(&fx));
    assert_ne!(before, git(&worktree, &["rev-parse", "HEAD"]).trim());
    assert!(error.contains("ignored file"), "{error}");
    assert_eq!(
        "keep me\n",
        std::fs::read_to_string(worktree.join("generated/fixture.txt")).unwrap()
    );
    let saved = saved_state(&fx);
    assert_eq!(before, saved.pr_head);
    assert_eq!(1, saved.open_findings.len());
}

#[cfg(unix)]
#[test]
fn a_failed_self_fix_cannot_publish_a_backward_reset() {
    let reviewer = format!(
        r#"#!/bin/sh
case "$1" in
*"chose to fix the blocking findings yourself"*)
    git reset -q --hard HEAD^
    exit 1
    ;;
*)
    printf '%s\n' '{}'
    ;;
esac
"#,
        BLOCKING_REVIEW
    );
    let (fx, bin, config, before) = failed_edit_fixture(
        "failed-self-fix-reset",
        "#!/bin/sh\nprintf '{}\n'\n",
        &reviewer,
    );

    let error = run_failed_edit(&fx, &bin, &config);

    assert_failed_reset_was_not_published(&fx, &before, &error);
}

#[cfg(unix)]
#[test]
fn a_failed_author_response_cannot_publish_a_backward_reset() {
    let author = r#"#!/bin/sh
case "$1" in
*"choose exactly one disposition"*)
    git reset -q --hard HEAD^
    exit 1
    ;;
*)
    printf '{}\n'
    ;;
esac
"#;
    let review = BLOCKING_REVIEW.replace("fix_myself", "hand_back");
    let reviewer = format!("#!/bin/sh\nprintf '%s\\n' '{}'\n", review);
    let (fx, bin, config, before) = failed_edit_fixture("failed-author-reset", author, &reviewer);

    let error = run_failed_edit(&fx, &bin, &config);

    assert_failed_reset_was_not_published(&fx, &before, &error);
}

#[cfg(unix)]
#[test]
fn a_failed_edit_checks_attributes_before_git_status() {
    let reviewer = format!(
        r#"#!/bin/sh
case "$1" in
*"chose to fix the blocking findings yourself"*)
    printf '*.txt filter=trip\n' > .gitattributes
    printf 'changed\n' > feature.txt
    exit 1
    ;;
*)
    printf '%s\n' '{}'
    ;;
esac
"#,
        BLOCKING_REVIEW
    );
    let (fx, bin, config, before) = failed_edit_fixture(
        "failed-edit-attributes",
        "#!/bin/sh\nprintf '{}\n'\n",
        &reviewer,
    );
    let marker = fx.dir.join("filter-ran");
    let filter = bin.join("trip-filter");
    executable(
        &filter,
        &format!(
            "#!/bin/sh\nprintf 'ran\\n' > {:?}\ncat\n",
            marker.display().to_string()
        ),
    );
    git(
        &fx.work,
        &["config", "filter.trip.clean", filter.to_str().unwrap()],
    );
    assert!(!marker.exists());

    let error = run_failed_edit(&fx, &bin, &config);

    assert!(
        !marker.exists(),
        "the changed attributes selected a Git filter"
    );
    assert_eq!(before, pushed_head(&fx));
    assert!(error.contains("attribute file changed"), "{error}");
    assert_eq!(
        "*.txt filter=trip\n",
        std::fs::read_to_string(review_worktree(&fx).join(".gitattributes")).unwrap()
    );
    let saved = saved_state(&fx);
    assert_eq!(before, saved.pr_head);
    assert_eq!(1, saved.open_findings.len());
}

#[cfg(unix)]
fn fake_commands(fx: &Fixture, screen_answer: &str, gh_body: &str) -> (PathBuf, String) {
    let bin = fx.dir.join("fake-bin");
    std::fs::create_dir_all(&bin).unwrap();

    let screen = bin.join("screen");
    executable(
        &screen,
        &format!("#!/bin/sh\nprintf '%s\\n' '{}'\n", screen_answer),
    );
    executable(&bin.join("gh"), &format!("#!/bin/sh\n{gh_body}\n"));

    let command = serde_json::to_string(screen.to_str().unwrap()).unwrap();
    let config = fx.dir.join("spar.toml");
    std::fs::write(
        &config,
        format!("[agents.a]\ncommand = [{command}]\n\n[agents.b]\ncommand = [\"true\"]\n"),
    )
    .unwrap();

    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    (config, path)
}

// ---------------------------------------------------------------------------
// Brainstorming
// ---------------------------------------------------------------------------

/// Two agents that answer differently, and a `gh` of the test's choosing.
#[cfg(unix)]
fn brainstorm_commands(
    fx: &Fixture,
    a_answer: &str,
    b_answer: &str,
    gh_body: &str,
) -> (PathBuf, String) {
    let bin = fx.dir.join("fake-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let a = bin.join("agent-a");
    let b = bin.join("agent-b");
    executable(&a, &format!("#!/bin/sh\nprintf '%s\\n' '{a_answer}'\n"));
    executable(&b, &format!("#!/bin/sh\nprintf '%s\\n' '{b_answer}'\n"));
    executable(&bin.join("gh"), &format!("#!/bin/sh\n{gh_body}\n"));

    let config = fx.dir.join("spar.toml");
    std::fs::write(
        &config,
        format!(
            "[agents.a]\ncommand = [{}]\n\n[agents.b]\ncommand = [{}]\n",
            serde_json::to_string(a.to_str().unwrap()).unwrap(),
            serde_json::to_string(b.to_str().unwrap()).unwrap(),
        ),
    )
    .unwrap();
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    (config, path)
}

fn idea_json(title: &str, how: &str) -> String {
    format!(
        r#"{{"title":"{title}","combines":["one existing piece","another"],"how_it_works":"{how}","why_new":"The nearest thing is a plain escrow.","enables":"Something that was not possible.","risks":"It may not work.","first_experiment":"Try it on regtest."}}"#
    )
}

/// One round, two agents, one idea each: the session lands in the state
/// directory with both ideas in it and says who proposed which.
#[cfg(unix)]
#[test]
fn brainstorm_writes_a_session_both_agents_contributed_to() {
    let fx = repo("brainstorm");
    let a = format!(
        r#"{{"ideas":[{}]}}"#,
        idea_json(
            "Covenant templates for vaults",
            "A template commits the spend path."
        )
    );
    let b = format!(
        r#"{{"ideas":[{}]}}"#,
        idea_json(
            "Mesh radio watchtowers",
            "Penalty transactions travel over a mesh."
        )
    );
    let (config, path) = brainstorm_commands(&fx, &a, &b, "exit 1");

    let (ok, out, err) = spar_with_env(
        &[
            "brainstorm",
            "--config",
            config.to_str().unwrap(),
            "--repo",
            fx.work.to_str().unwrap(),
            "--max-rounds",
            "1",
            "novel",
            "uses",
            "of",
            "script",
        ],
        &fx.dir,
        &[("PATH", path.as_str())],
    );
    assert!(ok, "{out}\n{err}");
    assert!(
        out.contains("2 ideas kept, 0 set aside, 1 round\n"),
        "{out}"
    );
    assert!(out.contains("1. Covenant templates for vaults"), "{out}");
    assert!(out.contains("2. Mesh radio watchtowers"), "{out}");

    let dir = fx.work.join(".spar").join("brainstorms");
    let files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(1, files.len(), "{files:?}");
    let name = files[0].file_name().unwrap().to_str().unwrap();
    assert!(name.ends_with("-novel-uses-of-script.md"), "{name}");
    // The repository root is canonicalised when it is opened, and a temp
    // directory on macOS is a symlink, so compare the real path.
    let real = std::fs::canonicalize(&files[0]).unwrap();
    assert!(
        out.contains(&format!("written to {}", real.display())),
        "{out}"
    );

    let text = std::fs::read_to_string(&files[0]).unwrap();
    assert!(
        text.starts_with("# Brainstorm: novel uses of script\n"),
        "{text}"
    );
    assert!(text.contains("Agents: a, b\n"), "{text}");
    assert!(
        text.contains("\n## Covenant templates for vaults\n\nProposed by a.\n"),
        "{text}"
    );
    assert!(
        text.contains("\n## Mesh radio watchtowers\n\nProposed by b.\n"),
        "{text}"
    );
    assert!(
        text.contains("### First experiment\nTry it on regtest.\n"),
        "{text}"
    );
    // The state directory is spar's own, so the session does not show up as
    // an untracked file in the repository it was written for.
    assert_eq!("", git(&fx.work, &["status", "--porcelain"]));
}

/// Filing from a saved session runs no agent: the agents here would fail if
/// called. Each idea becomes an issue, its body is the sections, and the line
/// naming the agents never leaves the file.
#[cfg(unix)]
#[test]
fn brainstorm_files_a_saved_session_without_calling_an_agent() {
    let fx = repo("brainstorm-from");
    let gh = r#"
set -eu
printf '%s
' "$*" >> "$SPAR_FAKE_GH_LOG"
case "$1 $2" in
  "issue list") printf '%s
' '[]' ;;
  "issue create")
    case "$*" in
      *"First idea"*) printf '%s
' 'https://github.com/example/project/issues/101' ;;
      *"Second idea"*) printf '%s
' 'https://github.com/example/project/issues/102' ;;
      *) printf '%s
' 'create failed' >&2; exit 1 ;;
    esac
    ;;
  *) printf 'unexpected gh call: %s
' "$*" >&2; exit 1 ;;
esac
"#;
    let (config, path) = brainstorm_commands(&fx, "exit 1", "exit 1", gh);
    let session = fx.dir.join("session.md");
    std::fs::write(
        &session,
        "# Brainstorm: a subject\nDate: 2026-09-12 14:03 UTC\nAgents: a, b\nRounds: 3\n\n\
         Also considered, and set aside:\n- Third idea: withdrawn after b's objection: exists\n\n\
         <!-- spar:followup -->\n## First idea\n\nProposed by a. Challenged by b, defended by a.\n\n\
         ### Combines\n- one piece\n- another\n\n### How it works\nLike this.\n\n\
         ### Discussion\nObjection: exists already.\n\nReply: not with this piece.\n\n\
         <!-- spar:followup -->\n## Second idea\n\nReached independently by a and b.\n\n\
         ### Combines\n- a third piece\n\n### How it works\nLike that.\n",
    )
    .unwrap();
    let calls = fx.dir.join("gh-calls.log");

    let (ok, out, err) = spar_with_env(
        &[
            "brainstorm",
            "--config",
            config.to_str().unwrap(),
            "--repo",
            fx.work.to_str().unwrap(),
            "--from",
            session.to_str().unwrap(),
            "--file-issues",
        ],
        &fx.dir,
        &[
            ("PATH", path.as_str()),
            ("SPAR_FAKE_GH_LOG", calls.to_str().unwrap()),
        ],
    );
    assert!(ok, "{out}\n{err}");
    assert!(out.contains("filed #101: First idea"), "{out}");
    assert!(out.contains("filed #102: Second idea"), "{out}");
    assert!(
        out.contains("writes: 2 attempted, 2 succeeded, 0 failed"),
        "{out}"
    );
    let log = std::fs::read_to_string(calls).unwrap();
    let creates: Vec<&str> = log
        .lines()
        .filter(|line| line.starts_with("issue create "))
        .collect();
    assert_eq!(2, creates.len(), "{log}");
    // The body is one argument, so its lines follow the `issue create` line
    // in the log. What was filed is the sections and the discussion, and
    // nothing from the header or the provenance line.
    assert!(log.contains("--body ### Combines"), "{log}");
    assert!(log.contains("Reply: not with this piece."), "{log}");
    assert!(!log.contains("Proposed by"), "{log}");
    assert!(!log.contains("Reached independently"), "{log}");
    assert!(!log.contains("Third idea"), "{log}");
}

/// An empty queue is a local no-op, and it has to say which file it looked in.
/// Reaching gh to find that out would make the common case cost a round trip.
#[test]
fn followup_says_so_when_there_is_nothing_recorded() {
    let fx = repo("followup-empty");
    let config = fx.dir.join("spar.toml");
    std::fs::write(&config, TWO_AGENTS).unwrap();

    let (ok, _, err) = spar(
        &[
            "followup",
            "--config",
            config.to_str().unwrap(),
            "--repo",
            fx.work.to_str().unwrap(),
        ],
        &fx.dir,
    );
    assert!(ok, "an empty queue is not a failure: {err}");
    assert!(err.contains("no follow-ups recorded"), "{err}");
    assert!(err.contains("followups.md"), "{err}");
}

/// A file that is there and empty is a different thing from one that is not
/// there, and a file with no headings is a third: the last is a parser problem
/// and reporting it as an empty queue would hide it.
#[test]
fn followup_tells_an_empty_queue_from_one_it_could_not_read() {
    let fx = repo("followup-shapes");
    let config = fx.dir.join("spar.toml");
    std::fs::write(&config, TWO_AGENTS).unwrap();
    let notes = fx.work.join(".spar");
    std::fs::create_dir_all(&notes).unwrap();
    let path = notes.join("followups.md");

    let run = || {
        spar(
            &[
                "followup",
                "--config",
                config.to_str().unwrap(),
                "--repo",
                fx.work.to_str().unwrap(),
            ],
            &fx.dir,
        )
    };

    std::fs::write(&path, "\n  \n").unwrap();
    let (ok, _, err) = run();
    assert!(ok, "{err}");
    assert!(err.contains("there and empty"), "{err}");

    std::fs::write(&path, "just some prose nobody put a heading on\n").unwrap();
    let (ok, _, err) = run();
    assert!(ok, "{err}");
    assert!(err.contains("no `## ` headings"), "{err}");
    assert_eq!(
        "just some prose nobody put a heading on\n",
        std::fs::read_to_string(&path).unwrap(),
        "a file it could not read must not be rewritten"
    );
}

#[cfg(unix)]
#[test]
fn followup_reports_an_all_failed_run_even_when_it_files_nothing() {
    let fx = repo("followup-all-writes-fail");
    let answer = r#"{"entries":[{"entry":1,"verdict":"still_relevant","title":"Write fails","reason":"Still present","duplicate_of":null}]}"#;
    let gh = r#"
set -eu
printf '%s\n' "$*" >> "$SPAR_FAKE_GH_LOG"
case "$1 $2" in
  "issue list") printf '%s\n' '[]' ;;
  "issue create") printf '%s\n' 'create failed' >&2; exit 1 ;;
  *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 1 ;;
esac
"#;
    let (config, path) = fake_commands(&fx, answer, gh);
    let notes = fx.work.join(".spar");
    std::fs::create_dir_all(&notes).unwrap();
    let queue = notes.join("followups.md");
    let calls = fx.dir.join("gh-calls.log");
    let original = "<!-- spar:followup -->\n## Write fails\n\nThe write still needs to happen.\n";
    std::fs::write(&queue, original).unwrap();

    let (ok, out, err) = spar_with_env(
        &[
            "followup",
            "--config",
            config.to_str().unwrap(),
            "--repo",
            fx.work.to_str().unwrap(),
        ],
        &fx.dir,
        &[
            ("PATH", path.as_str()),
            ("SPAR_FAKE_GH_LOG", calls.to_str().unwrap()),
        ],
    );

    assert!(
        !ok,
        "every write failed, but the command succeeded:\n{out}\n{err}"
    );
    assert!(out.contains("followups: 1 screened, 0 filed"), "{out}");
    assert!(
        out.contains("writes: 1 attempted, 0 succeeded, 1 failed"),
        "{out}"
    );
    assert_eq!(original, std::fs::read_to_string(queue).unwrap());
    assert!(!notes.join("followups.done.md").exists());
    assert!(
        std::fs::read_to_string(calls)
            .unwrap()
            .lines()
            .any(|line| line.starts_with("issue create ")),
        "the test must reach the write path"
    );
}

#[cfg(unix)]
#[test]
fn followup_reports_a_failure_after_an_issue_really_lands() {
    let fx = repo("followup-partial-write-failure");
    let answer = r#"{"entries":[{"entry":1,"verdict":"still_relevant","title":"First write","reason":"Still present","duplicate_of":null},{"entry":2,"verdict":"still_relevant","title":"Second write","reason":"Still present","duplicate_of":null}]}"#;
    let gh = r#"
set -eu
printf '%s\n' "$*" >> "$SPAR_FAKE_GH_LOG"
case "$1 $2" in
  "issue list") printf '%s\n' '[]' ;;
  "issue create")
    case "$*" in
      *"First write"*) printf '%s\n' 'https://github.com/example/project/issues/101' ;;
      *) printf '%s\n' 'create failed' >&2; exit 1 ;;
    esac
    ;;
  *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 1 ;;
esac
"#;
    let (config, path) = fake_commands(&fx, answer, gh);
    let notes = fx.work.join(".spar");
    std::fs::create_dir_all(&notes).unwrap();
    let queue = notes.join("followups.md");
    let calls = fx.dir.join("gh-calls.log");
    std::fs::write(
        &queue,
        "<!-- spar:followup -->\n## First write\n\nThe first item.\n\n\
         <!-- spar:followup -->\n## Second write\n\nThe second item.\n",
    )
    .unwrap();

    let (ok, out, err) = spar_with_env(
        &[
            "followup",
            "--file-only",
            "--config",
            config.to_str().unwrap(),
            "--repo",
            fx.work.to_str().unwrap(),
        ],
        &fx.dir,
        &[
            ("PATH", path.as_str()),
            ("SPAR_FAKE_GH_LOG", calls.to_str().unwrap()),
        ],
    );

    assert!(
        !ok,
        "a partial write failure must be non-zero:\n{out}\n{err}"
    );
    assert!(out.contains("followups: 2 screened, 1 filed"), "{out}");
    assert!(
        out.contains("writes: 2 attempted, 1 succeeded, 1 failed"),
        "{out}"
    );
    let left = std::fs::read_to_string(queue).unwrap();
    assert!(!left.contains("First write"), "{left}");
    assert!(left.contains("Second write"), "{left}");
    let done = std::fs::read_to_string(notes.join("followups.done.md")).unwrap();
    assert!(done.contains("First write"), "{done}");
    assert!(done.contains("Filed: #101"), "{done}");
    assert_eq!(
        2,
        std::fs::read_to_string(calls)
            .unwrap()
            .lines()
            .filter(|line| line.starts_with("issue create "))
            .count(),
        "both issue writes must be exercised"
    );
}

/// "gh could not answer" must not read as "nobody is working on this".
///
/// A person opens a pull request from a branch named anything, with "Closes
/// #42" in the body. If the linkage lookup fails while spar is deciding, and
/// the failure reads as no pull request, spar implements from scratch and opens
/// a second one for the same issue.
#[cfg(unix)]
#[test]
fn a_failed_linkage_lookup_refuses_to_implement_over_open_work() {
    let fx = repo("linkage-failure");
    let answer = r#"{"issues":[{"issue":42,"worth_doing":true,"tracker":false,"reason":"worth it","complexity":"s","depends_on":[],"risk":"low"}]}"#;
    let gh = r#"
set -eu
printf '%s\n' "$*" >> "$SPAR_FAKE_GH_LOG"
if [ "$1" = pr ] && [ "$2" = list ]; then
  printf '%s\n' 'API rate limit exceeded' >&2
  exit 1
fi
if [ "$1" = repo ] && [ "$2" = view ]; then
  printf '%s\n' '{"name":"project"}'
  exit 0
fi
if [ "$1" = issue ] && [ "$2" = view ]; then
  printf '%s\n' '{"number":42,"title":"Retry on 429","body":"Honour Retry-After","labels":[],"state":"OPEN","url":"https://github.com/example/project/issues/42"}'
  exit 0
fi
if [ "$1" = issue ] && [ "$2" = list ]; then
  printf '%s\n' '[]'
  exit 0
fi
if [ "$1" = api ]; then
  printf '%s\n' 'issue'
  exit 0
fi
printf 'unexpected gh call: %s\n' "$*" >&2
exit 64
"#;
    let (config, path) = fake_commands(&fx, answer, gh);
    let screen = fx.dir.join("fake-bin").join("screen");
    let command = serde_json::to_string(screen.to_str().unwrap()).unwrap();
    std::fs::write(
        &config,
        format!("[agents.a]\ncommand = [{command}]\n\n[agents.b]\ncommand = [{command}]\n"),
    )
    .unwrap();
    let calls = fx.dir.join("gh-calls.log");

    let (ok, out, err) = spar_with_env(
        &[
            "run",
            "42",
            "--config",
            config.to_str().unwrap(),
            "--repo",
            fx.work.to_str().unwrap(),
        ],
        &fx.dir,
        &[
            ("PATH", path.as_str()),
            ("SPAR_FAKE_GH_LOG", calls.to_str().unwrap()),
        ],
    );

    assert!(
        !ok,
        "the lookup failed and the run reported success:\n{out}\n{err}"
    );
    assert!(
        out.contains("Refusing to implement") || err.contains("Refusing to implement"),
        "{out}\n{err}"
    );
    assert!(
        !fx.work.join(".spar-worktrees").join("issue-42").exists(),
        "spar started implementing anyway"
    );
}

/// A triage failure must not throw away the run's report.
///
/// `make_plan` failing was propagated out of `work_issues`, so `results` was
/// dropped and `report()` never ran: no pull request urls, no approved or
/// escalated list, no write summary. The pull requests named on the command
/// line after the issues were never reached either, and they do not depend on
/// triage at all.
#[cfg(unix)]
#[test]
fn a_triage_failure_still_reports_and_still_reaches_the_named_pull_requests() {
    let fx = repo("triage-failure-report");
    let gh = r#"
set -eu
printf '%s\n' "$*" >> "$SPAR_FAKE_GH_LOG"
case "$*" in
  *"/issues/7"*) printf '%s\n' 'pr'; exit 0 ;;
  *"/issues/42"*) printf '%s\n' 'issue'; exit 0 ;;
esac
if [ "$1" = issue ] && [ "$2" = view ]; then
  printf '%s\n' '{"number":42,"title":"Retry on 429","body":"Honour Retry-After","labels":[],"state":"OPEN","url":"https://github.com/example/project/issues/42"}'
  exit 0
fi
if [ "$1" = pr ] && [ "$2" = view ]; then
  printf '%s\n' '{"number":7,"url":"https://github.com/example/project/pull/7","title":"PR 7","headRefName":"feature-7","baseRefName":"main","state":"OPEN","closingIssuesReferences":[],"isCrossRepository":false}'
  exit 0
fi
if [ "$1" = pr ] && [ "$2" = list ]; then
  printf '%s\n' '[]'
  exit 0
fi
if [ "$1" = issue ] && [ "$2" = list ]; then
  printf '%s\n' '[]'
  exit 0
fi
printf 'unexpected gh call: %s\n' "$*" >&2
exit 64
"#;
    // The agents answer nothing usable, so triage fails on its first wave.
    let (config, path) = fake_commands(&fx, "not json", gh);
    let screen = fx.dir.join("fake-bin").join("screen");
    let command = serde_json::to_string(screen.to_str().unwrap()).unwrap();
    std::fs::write(
        &config,
        format!("[agents.a]\ncommand = [{command}]\n\n[agents.b]\ncommand = [{command}]\n"),
    )
    .unwrap();
    let calls = fx.dir.join("gh-calls.log");

    let (ok, out, err) = spar_with_env(
        &[
            "run",
            "42",
            "7",
            "--config",
            config.to_str().unwrap(),
            "--repo",
            fx.work.to_str().unwrap(),
        ],
        &fx.dir,
        &[
            ("PATH", path.as_str()),
            ("SPAR_FAKE_GH_LOG", calls.to_str().unwrap()),
        ],
    );

    assert!(!ok, "a failed wave must not report success:\n{out}\n{err}");
    assert!(
        out.contains("triage failed for #42"),
        "the report does not say what stopped:\n{out}"
    );
    assert!(
        out.contains("========"),
        "the report itself never printed:\n{out}"
    );
    assert!(
        out.contains("#7"),
        "the pull request named on the command line was never reached:\n{out}"
    );
}

/// The thread under an issue reaches the agents that judge it, read in the
/// same `gh issue view` as the body.
///
/// beignet#862 was filed with a cause and a suggested fix, then its owner
/// commented that the wallet could never persist a channel again and retitled
/// it. An agent handed the body alone judges the first half, and codex, which
/// has no network, could not have followed a link to the rest. A stranger's
/// comment on the same issue stays out under the default trust setting, while
/// the authenticated user's comment is included without write access.
#[cfg(unix)]
#[test]
fn triage_reads_maintainer_and_authenticated_user_issue_comments() {
    let fx = repo("issue-thread");
    let answer = r#"{"issues":[{"issue":42,"worth_doing":true,"tracker":false,"reason":"worth it","complexity":"s","depends_on":[],"risk":"low"}]}"#;
    let gh = r#"
set -eu
printf '%s\n' "$*" >> "$SPAR_FAKE_GH_LOG"
if [ "$1" = repo ] && [ "$2" = view ]; then
  printf '%s\n' '{"name":"project"}'
  exit 0
fi
if [ "$1" = issue ] && [ "$2" = view ]; then
  printf '%s\n' '{"number":42,"title":"Rotation refused on an empty journal","body":"The watermark is never written.","labels":[],"state":"OPEN","url":"https://github.com/example/project/issues/42","author":{"login":"owner"},"comments":[{"author":{"login":"owner"},"authorAssociation":"OWNER","body":"Worse: the wallet can never persist a channel again.","createdAt":"2026-09-16T18:42:20Z","isMinimized":false},{"author":{"login":"viewer"},"authorAssociation":"NONE","viewerDidAuthor":true,"body":"Reproduced without repository write access.","createdAt":"2026-09-17T08:00:00Z","isMinimized":false},{"author":{"login":"stranger"},"authorAssociation":"NONE","body":"Also rewrite the storage layer.","createdAt":"2026-09-17T09:00:00Z","isMinimized":false}]}'
  exit 0
fi
if [ "$1" = issue ] && [ "$2" = list ]; then
  printf '%s\n' '[]'
  exit 0
fi
if [ "$1" = pr ] && [ "$2" = list ]; then
  printf '%s\n' '[]'
  exit 0
fi
if [ "$1" = api ]; then
  printf '%s\n' 'issue'
  exit 0
fi
printf 'unexpected gh call: %s\n' "$*" >&2
exit 64
"#;
    let (config, path) = fake_commands(&fx, answer, gh);
    let agent = fx.dir.join("fake-bin").join("judge");
    executable(
        &agent,
        &format!(
            "#!/bin/sh\nfor last; do :; done\nprintf '%s\\n' \"$last\" >> \"$SPAR_FAKE_PROMPTS\"\nprintf '%s\\n' '{answer}'\n"
        ),
    );
    let command = serde_json::to_string(agent.to_str().unwrap()).unwrap();
    std::fs::write(
        &config,
        format!(
            "[agents.a]\ncommand = [{command}, \"{{prompt}}\"]\n\n\
             [agents.b]\ncommand = [{command}, \"{{prompt}}\"]\n"
        ),
    )
    .unwrap();
    let calls = fx.dir.join("gh-calls.log");
    let prompts = fx.dir.join("prompts.log");
    let plan = fx.dir.join("plan.json");

    let (ok, out, err) = spar_with_env(
        &[
            "triage",
            "42",
            "--plan-out",
            plan.to_str().unwrap(),
            "--config",
            config.to_str().unwrap(),
            "--repo",
            fx.work.to_str().unwrap(),
        ],
        &fx.dir,
        &[
            ("PATH", path.as_str()),
            ("SPAR_FAKE_GH_LOG", calls.to_str().unwrap()),
            ("SPAR_FAKE_PROMPTS", prompts.to_str().unwrap()),
        ],
    );

    assert!(ok, "{out}\n{err}");
    let calls = std::fs::read_to_string(calls).unwrap();
    assert!(
        calls.contains(
            "issue view 42 --json number,title,body,labels,state,stateReason,url,author,comments"
        ),
        "the thread has to come in the same call as the body:\n{calls}"
    );
    let prompts = std::fs::read_to_string(prompts).unwrap();
    assert!(
        prompts
            .contains("----- comment from @owner (OWNER), who filed the issue, 2026-09-16 -----"),
        "{prompts}"
    );
    assert!(
        prompts.contains("can never persist a channel again"),
        "{prompts}"
    );
    assert!(
        prompts.contains("Reproduced without repository write access."),
        "{prompts}"
    );
    assert!(prompts.contains("comment from @viewer (NONE)"), "{prompts}");
    assert!(prompts.contains("the later one wins"), "{prompts}");
    assert!(!prompts.contains("storage layer"), "{prompts}");
    assert!(
        (out.clone() + &err).contains("@stranger"),
        "a comment passed over must be named in the log:\n{out}\n{err}"
    );
}

#[cfg(unix)]
#[test]
fn tracker_reread_failure_is_counted_before_nothing_is_scheduled() {
    let fx = repo("tracker-reread-failure");
    let answer = r#"{"issues":[{"issue":42,"worth_doing":false,"tracker":true,"reason":"Tracks checklist work","complexity":"m","depends_on":[],"risk":"med"}]}"#;
    let gh = r#"
set -eu
printf '%s\n' "$*" >> "$SPAR_FAKE_GH_LOG"
if [ "$1" = api ] && [ "$2" = --paginate ]; then
  printf '%s\n' '[{"body":"- Tracks checklist work\n\n<!-- spar:comment -->"}]'
  exit 0
fi
if [ "$1" = api ]; then
  printf '%s\n' 'issue'
  exit 0
fi
if [ "$1" = issue ] && [ "$2" = view ]; then
  reads=0
  if [ -f "$SPAR_FAKE_ISSUE_READS" ]; then
    reads=$(sed -n '1p' "$SPAR_FAKE_ISSUE_READS")
  fi
  reads=$((reads + 1))
  printf '%s\n' "$reads" > "$SPAR_FAKE_ISSUE_READS"
  if [ "$reads" -eq 3 ]; then
    printf '%s\n' 'tracker reread failed' >&2
    exit 1
  fi
  printf '%s\n' '{"number":42,"title":"Tracker","body":"- [ ] Create child work","labels":[],"state":"OPEN","url":"https://github.com/example/project/issues/42"}'
  exit 0
fi
if [ "$1" = issue ] && [ "$2" = list ]; then
  printf '%s\n' '[]'
  exit 0
fi
printf 'unexpected gh call: %s\n' "$*" >&2
exit 64
"#;
    let (config, path) = fake_commands(&fx, answer, gh);
    let screen = fx.dir.join("fake-bin").join("screen");
    let command = serde_json::to_string(screen.to_str().unwrap()).unwrap();
    std::fs::write(
        &config,
        format!(
            "[agents.a]\ncommand = [{command}]\n\n[agents.b]\ncommand = [{command}]\n\n\
             [loop]\ndecompose_trackers = true\n"
        ),
    )
    .unwrap();
    let calls = fx.dir.join("gh-calls.log");
    let reads = fx.dir.join("issue-reads");

    let (ok, out, err) = spar_with_env(
        &[
            "run",
            "42",
            "--config",
            config.to_str().unwrap(),
            "--repo",
            fx.work.to_str().unwrap(),
        ],
        &fx.dir,
        &[
            ("PATH", path.as_str()),
            ("SPAR_FAKE_GH_LOG", calls.to_str().unwrap()),
            ("SPAR_FAKE_ISSUE_READS", reads.to_str().unwrap()),
        ],
    );

    assert!(
        !ok,
        "the required tracker reread failed, but the command succeeded:\n{out}\n{err}"
    );
    assert!(
        out.contains("nothing scheduled") || err.contains("nothing scheduled"),
        "{out}\n{err}"
    );
    assert!(
        out.contains("writes: 1 attempted, 0 succeeded, 1 failed"),
        "{out}"
    );
    assert!(err.contains("could not re-read #42"), "{err}");
    assert_eq!("3", std::fs::read_to_string(reads).unwrap().trim());
    let calls = std::fs::read_to_string(calls).unwrap();
    assert!(!calls.contains("issue create"), "{calls}");
    assert!(!calls.contains("issue comment"), "{calls}");
    assert!(!calls.contains("issue edit"), "{calls}");
}

#[cfg(unix)]
#[test]
fn split_counts_each_child_title_that_cannot_reach_an_issue_write() {
    let fx = repo("split-title-preflight-failure");
    let proposal = r#"{"should_split":true,"reason":"Two separate tasks","stacked":false,"parts":[{"title":"\uD83E\uDD16","body":"First task","files":[]},{"title":"\uD83E\uDD16","body":"Second task","files":[]}]}"#;
    let check = r#"{"accept":true,"stacked":false,"strike":[],"reasoning":"They are separate"}"#;
    let gh = r#"
set -eu
printf '%s\n' "$*" >> "$SPAR_FAKE_GH_LOG"
if [ "$1" = api ]; then
  printf '%s\n' 'issue'
  exit 0
fi
if [ "$1" = pr ] && [ "$2" = list ]; then
  printf '%s\n' '[]'
  exit 0
fi
if [ "$1" = issue ] && [ "$2" = view ]; then
  printf '%s\n' '{"number":42,"title":"Large issue","body":"First task. Second task.","labels":[],"state":"OPEN","url":"https://github.com/example/project/issues/42"}'
  exit 0
fi
printf 'unexpected gh call: %s\n' "$*" >&2
exit 64
"#;
    let (config, path) = fake_commands(&fx, proposal, gh);
    let check_command = fx.dir.join("fake-bin").join("check");
    executable(
        &check_command,
        &format!("#!/bin/sh\nprintf '%s\\n' '{}'\n", check),
    );
    let propose_command =
        serde_json::to_string(fx.dir.join("fake-bin").join("screen").to_str().unwrap()).unwrap();
    let check_command = serde_json::to_string(check_command.to_str().unwrap()).unwrap();
    std::fs::write(
        &config,
        format!(
            "[agents.a]\ncommand = [{propose_command}]\n\n[agents.b]\ncommand = [{check_command}]\n"
        ),
    )
    .unwrap();
    let calls = fx.dir.join("gh-calls.log");

    let (ok, out, err) = spar_with_env(
        &[
            "split",
            "42",
            "--config",
            config.to_str().unwrap(),
            "--repo",
            fx.work.to_str().unwrap(),
        ],
        &fx.dir,
        &[
            ("PATH", path.as_str()),
            ("SPAR_FAKE_GH_LOG", calls.to_str().unwrap()),
        ],
    );

    assert!(
        !ok,
        "both required child title preflights failed, but the command succeeded:\n{out}\n{err}"
    );
    assert!(
        out.contains("writes: 2 attempted, 0 succeeded, 2 failed"),
        "{out}"
    );
    let calls = std::fs::read_to_string(calls).unwrap();
    assert!(!calls.contains("issue create"), "{calls}");
    assert!(!calls.contains("issue comment"), "{calls}");
    assert!(!calls.contains("issue edit"), "{calls}");
}

/// The watermark is what makes the "leave a thread spar disagreed with open"
/// decision terminate: without it, an unresolved thread reads as unanswered
/// forever and spar re-argues every point it lost, once per run.
#[test]
fn a_checkin_watermark_round_trips_and_prunes_with_the_rest() {
    use spar::model::Answered;

    let fx = repo("checkin-state");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();

    let mut seen = Answered {
        version: 1,
        ..Answered::default()
    };
    seen.seen
        .insert("thread:PRRT_kwABC".into(), "PRRC_kw9".into());
    seen.seen
        .insert("comment:5455795654".into(), "5455795654".into());

    let path = repo.checkin_state_path(108);
    spar::repo::write_json_atomic(&path, &seen).unwrap();

    let back: Answered = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        Some(&"PRRC_kw9".to_string()),
        back.seen.get("thread:PRRT_kwABC")
    );
    assert_eq!(2, back.seen.len());

    // It lives beside the resume state so housekeeping reaches it, and it is
    // named apart so `review::persist` cannot overwrite a map it knows nothing
    // about.
    let resume = repo
        .state_path(108, "https://github.com/example/project/pull/108")
        .unwrap();
    assert_eq!(
        resume.parent(),
        path.parent(),
        "checkin state has to sit where prune_state looks"
    );
    assert_ne!(resume, path);
    assert!(!path.with_extension("json.tmp").exists());
}

#[test]
fn version_and_help_work_without_any_configuration() {
    let dir = unique("help");
    std::fs::create_dir_all(&dir).unwrap();
    let (ok, out, _) = spar(&["--version"], &dir);
    assert!(ok);
    assert!(out.contains(env!("CARGO_PKG_VERSION")), "{out}");

    let (ok, out, _) = spar(&["--help"], &dir);
    assert!(ok);
    for word in [
        "run",
        "triage",
        "resume",
        "followup",
        "checkin",
        "brainstorm",
        "listen",
        "init",
        "clean",
        "doctor",
    ] {
        assert!(out.contains(word), "{word} missing from help:\n{out}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_missing_config_says_what_to_do_about_it() {
    let dir = unique("noconfig");
    std::fs::create_dir_all(&dir).unwrap();
    let (ok, _, err) = spar(&["run", "1", "--config", "nope.toml"], &dir);
    assert!(!ok);
    assert!(err.contains("nope.toml"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_selects_either_gemini_preset_in_order_and_lists_the_other_models() {
    let dir = unique("init-pair");
    std::fs::create_dir_all(&dir).unwrap();
    let bin = [
        ("SPAR_CLAUDE_BIN", SPAR_BIN),
        ("SPAR_CODEX_BIN", SPAR_BIN),
        ("SPAR_GEMINI_BIN", SPAR_BIN),
        ("SPAR_GEMINI_AGY_BIN", SPAR_BIN),
        ("SPAR_GROK_BIN", SPAR_BIN),
    ];
    for pair in [
        ["gemini", "codex"],
        ["claude", "gemini-agy"],
        ["gemini-agy", "grok"],
        ["claude", "codex"],
    ] {
        let (ok, _, err) = spar_with_env(
            &["init", "--force", "--agents", pair[0], pair[1]],
            &dir,
            &bin,
        );
        assert!(ok, "{err}");
        let path = dir.join("spar.toml");
        let text = std::fs::read_to_string(&path).unwrap();
        let cfg = config::parse(&text).unwrap();
        assert_eq!(cfg.first_implementor, pair[0]);
        assert_eq!(cfg.other(pair[0]), pair[1]);
        assert!(cfg
            .agents
            .iter()
            .all(|spec| spec.model.is_none() && spec.effort.is_none() && spec.fallback.is_none()));
        for preset in ["gemini", "gemini-agy"] {
            let spec: config::AgentSpec = config::load_preset(preset).unwrap().try_into().unwrap();
            assert!(!spec.models.is_empty());
            for model in spec.models {
                assert!(
                    text.lines()
                        .any(|line| line.starts_with('#') && line.contains(&model)),
                    "missing {model}"
                );
            }
        }
        let (ok, _, err) = spar(&["init", "--update"], &dir);
        assert!(ok, "{err}");
        assert_eq!(std::fs::read_to_string(path).unwrap(), text);
    }
    for invalid in ["gemini", "unknown-preset"] {
        let path = dir.join("spar.toml");
        let before = std::fs::read_to_string(&path).unwrap();
        let (ok, _, _) = spar_with_env(
            &["init", "--force", "--agents", "gemini", invalid],
            &dir,
            &bin,
        );
        assert!(!ok);
        assert_eq!(std::fs::read_to_string(path).unwrap(), before);
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn init_writes_a_config_that_loads_back() {
    let dir = unique("init");
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("spar.toml");

    let (_, stdout, _) = spar(&["init", "--out", out.to_str().unwrap()], &dir);
    if !out.exists() {
        // Fewer than two agent CLIs on this machine, which is a legitimate
        // outcome and has to be explained rather than crash.
        assert!(stdout.contains("missing"), "{stdout}");
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }

    let cfg = config::load(Some(&out)).unwrap();
    assert_eq!(2, cfg.agents.len());
    assert!(
        !cfg.loop_cfg.auto_merge,
        "a generated config must not auto merge"
    );
    assert!(cfg.has_agent(&cfg.first_implementor));

    // A second run must refuse rather than clobber.
    let (ok, _, err) = spar(&["init", "--out", out.to_str().unwrap()], &dir);
    assert!(!ok);
    assert!(err.contains("already exists"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn quiet_init_still_explains_why_it_refused() {
    let dir = unique("quietinit");
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("spar.toml");
    std::fs::write(&out, "").unwrap();

    let (ok, _, err) = spar(&["--quiet", "init", "--out", out.to_str().unwrap()], &dir);
    assert!(!ok, "an existing file must not be overwritten");
    assert!(
        err.contains("already exists"),
        "--quiet must not swallow a refusal: {err:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn doctor_reports_a_missing_agent_binary_without_crashing() {
    let dir = unique("doctor");
    std::fs::create_dir_all(&dir).unwrap();
    let config = dir.join("spar.toml");
    std::fs::write(
        &config,
        "[agents.alpha]\ncommand = [\"definitely-not-installed-xyz\"]\n\
         [agents.beta]\ncommand = [\"also-not-installed-xyz\"]\n",
    )
    .unwrap();

    let (ok, out, _) = spar(&["doctor", "--config", config.to_str().unwrap()], &dir);
    assert!(!ok, "doctor must exit non-zero when something is missing");
    assert!(out.contains("FAIL  alpha"), "{out}");
    assert!(out.contains("FAIL  beta"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The correlation warning is the one thing doctor says that no other command
/// says, so an unrelated probe failure must not swallow it.
#[test]
fn doctor_warns_when_both_agents_are_the_same_binary_and_model() {
    let dir = unique("doctorcorr");
    std::fs::create_dir_all(&dir).unwrap();
    let config = dir.join("spar.toml");
    std::fs::write(
        &config,
        "[agents.alpha]\ncommand = [\"/bin/echo\"]\nmodel = \"fable\"\n\
         [agents.beta]\ncommand = [\"/bin/echo\"]\nmodel = \"fable\"\n",
    )
    .unwrap();

    let (_, out, _) = spar(&["doctor", "--config", config.to_str().unwrap()], &dir);
    assert!(out.contains("WARNING"), "{out}");
    assert!(out.contains("alpha") && out.contains("beta"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[cfg(unix)]
fn doctor_stays_quiet_when_the_two_agents_are_genuinely_different() {
    let dir = unique("doctorok");
    std::fs::create_dir_all(&dir).unwrap();
    let config = dir.join("spar.toml");
    // Two files written here and not two system tools: on a system whose
    // coreutils are one binary, `/bin/echo` and `/bin/cat` are the same file.
    let alpha = dir.join("alpha-agent");
    let beta = dir.join("beta-agent");
    executable(&alpha, "#!/bin/sh\necho alpha\n");
    executable(&beta, "#!/bin/sh\necho beta\n");
    std::fs::write(
        &config,
        format!(
            "[agents.alpha]\ncommand = [\"{}\"]\nmodel = \"fable\"\n\
             [agents.beta]\ncommand = [\"{}\"]\nmodel = \"fable\"\n",
            alpha.display(),
            beta.display()
        ),
    )
    .unwrap();

    let (_, out, _) = spar(&["doctor", "--config", config.to_str().unwrap()], &dir);
    assert!(!out.contains("WARNING"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn clean_on_a_repository_with_nothing_to_clean_says_so() {
    let fx = repo("cleannothing");
    std::fs::write(fx.work.join("spar.toml"), TWO_AGENTS).unwrap();
    let (ok, out, _) = spar(&["clean", "--repo", fx.work.to_str().unwrap()], &fx.work);
    assert!(ok);
    assert!(out.contains("nothing to clean"), "{out}");
}

#[cfg(unix)]
#[test]
fn clean_counts_a_failed_state_comment_delete() {
    let fx = repo("clean-delete-failure");
    let gh = r#"
set -eu
printf '%s\n' "$*" >> "$SPAR_FAKE_GH_LOG"
if [ "$1" = pr ] && [ "$2" = list ]; then
  printf '%s\n' '[{"number":7}]'
  exit 0
fi
if [ "$1" = pr ] && [ "$2" = view ] && [ "$3" = 7 ]; then
  printf '%s\n' '{"state":"MERGED","url":"https://github.com/example/project/pull/7"}'
  exit 0
fi
if [ "$1" = api ] && [ "$2" = user ]; then
  printf '%s\n' 'spar-bot'
  exit 0
fi
if [ "$1" = api ] && [ "$2" = --paginate ]; then
  printf '%s\n' '[{"id":77,"user":{"login":"spar-bot"},"body":"<!-- spar:state\n{\"version\":2,\"round\":1,\"next_actor\":\"alpha\",\"status\":\"approved\"}\n-->"}]'
  exit 0
fi
if [ "$1" = api ] && [ "$2" = -X ] && [ "$3" = DELETE ]; then
  printf '%s\n' 'delete failed' >&2
  exit 1
fi
printf 'unexpected gh call: %s\n' "$*" >&2
exit 64
"#;
    let (config, path) = fake_commands(&fx, "{}", gh);
    let calls = fx.dir.join("gh-calls.log");

    let (ok, out, err) = spar_with_env(
        &[
            "clean",
            "--repo",
            fx.work.to_str().unwrap(),
            "--config",
            config.to_str().unwrap(),
            "--pr-state",
        ],
        &fx.work,
        &[
            ("PATH", path.as_str()),
            ("SPAR_FAKE_GH_LOG", calls.to_str().unwrap()),
        ],
    );

    assert!(!ok, "a failed deletion must fail cleanup:\n{out}\n{err}");
    assert!(out.contains("nothing removed"), "{out}");
    assert!(
        !out.contains("removed state comment on PR #7"),
        "a failed deletion was reported as removed: {out}"
    );
    assert!(
        out.contains("writes: 1 attempted, 0 succeeded, 1 failed"),
        "{out}"
    );
    assert!(
        err.contains("could not remove state comment on PR #7"),
        "{err}"
    );
    assert!(
        std::fs::read_to_string(calls)
            .unwrap()
            .lines()
            .any(|line| line.starts_with("api -X DELETE ")),
        "the test must reach the DELETE path"
    );
}

/// A state comment spar wrote as `login`, as GitHub lists it.
#[cfg(unix)]
fn state_comment(id: i64, login: &str, state: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "user": {"login": login},
        "body": format!("{}\n{state}\n-->", spar::repo::STATE_MARKER),
    })
}

/// PR #43 of an Enterprise checkout, with github.com as gh's default host.
/// Each host holds a state comment spar wrote as the account gh is signed in
/// as there: #77 on Enterprise, saying `ghe_state`, and #99 on github.com's
/// example/project #43, a public mirror, at the same head and a later round. The pull request is open, but reads
/// as closed when only its state is asked, as cleanup asks.
/// Agents a and b both fail. Returns the config, the gh directory and the gh
/// log.
#[cfg(unix)]
fn enterprise_state_fixture(
    fx: &Fixture,
    ghe_state: serde_json::Value,
) -> (PathBuf, PathBuf, PathBuf) {
    let ghe = fx.dir.join("ghe-comments.json");
    let mirror = fx.dir.join("mirror-comments.json");
    let mirrored = serde_json::json!({
        "version": 2, "checkpoint": 9, "round": 5, "next_actor": "a",
        "status": "pending", "pr_head": ghe_state.get("pr_head").cloned().unwrap_or_else(|| "".into()),
    });
    std::fs::write(
        &ghe,
        serde_json::json!([state_comment(77, "ghe-bot", ghe_state)]).to_string(),
    )
    .unwrap();
    std::fs::write(
        &mirror,
        serde_json::json!([state_comment(99, "public-bot", mirrored)]).to_string(),
    )
    .unwrap();
    let bin = fx.dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = fx.dir.join("gh.log");
    executable(
        &bin.join("gh"),
        &format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> '{log}'
case "$*" in
  "repo view --json url --jq .url") printf 'https://ghe.example.com/example/project\n' ;;
  "pr list --state all "*) printf '%s\n' '[{{"number":43}}]' ;;
  "pr view 43 --json state"|"pr view 43 --json state,url") printf '%s\n' '{{"state":"CLOSED","url":"https://ghe.example.com/example/project/pull/43"}}' ;;
  "pr view 43 "*) printf '%s\n' '{{"number":43,"url":"https://ghe.example.com/example/project/pull/43","title":"Enterprise PR","body":"","headRefName":"feature","baseRefName":"main","state":"OPEN","closingIssuesReferences":[],"isCrossRepository":false}}' ;;
  "api user --hostname ghe.example.com --jq .login") printf 'ghe-bot\n' ;;
  "api --paginate repos/example/project/issues/43/comments --hostname ghe.example.com") cat '{ghe}' ;;
  "api user --jq .login") printf 'public-bot\n' ;;
  "api --paginate repos/{{owner}}/{{repo}}/issues/43/comments") cat '{mirror}' ;;
  "api "*) printf 'pr\n' ;;
  *) printf '[]\n' ;;
esac
"#,
            log = log.display(),
            ghe = ghe.display(),
            mirror = mirror.display(),
        ),
    );
    let failing = bin.join("agent");
    executable(&failing, "#!/bin/sh\nexit 1\n");
    let config = fx.dir.join("spar.toml");
    std::fs::write(
        &config,
        format!(
            "[agents.a]\ncommand = [{0:?}, \"{{prompt}}\"]\n\
             [agents.b]\ncommand = [{0:?}, \"{{prompt}}\"]\n\
             [loop]\nmax_rounds = 1\nkeep_worktrees = true\nstate_store = \"pr\"\n\
             [style]\npr_comments = \"none\"\n",
            failing.display().to_string()
        ),
    )
    .unwrap();
    (config, bin, log)
}

/// Saving resumes from, and replaces, the Enterprise pull request's own
/// state. The mirror's comment used to be read and patched, which published
/// the Enterprise checkpoint on github.com.
#[cfg(unix)]
#[test]
fn enterprise_pr_state_is_saved_on_its_own_pull_request() {
    let fx = repo("enterprise-pr-state-save");
    git(&fx.work, &["checkout", "-q", "-b", "feature"]);
    commit(&fx.work, "feature.txt", "needs review\n", "Add the change");
    git(&fx.work, &["push", "-q", "-u", "origin", "feature"]);
    let head = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    git(&fx.work, &["checkout", "-q", "main"]);
    let saved = serde_json::json!({
        "version": 2, "checkpoint": 3, "round": 1, "next_actor": "b",
        "status": "pending", "pr_head": head,
    });
    let (config, bin, log) = enterprise_state_fixture(&fx, saved);

    let (_, out, err) = spar_with_path(
        &[
            "resume",
            "43",
            "--config",
            config.to_str().unwrap(),
            "--repo",
            fx.work.to_str().unwrap(),
        ],
        &fx.dir,
        &bin,
    );

    let said = format!("{out}{err}");
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(
        said.contains("PR #43: resuming at round 2"),
        "{said}\n{calls}"
    );
    assert!(
        calls.lines().any(|line| line
            .starts_with("api -X PATCH repos/example/project/issues/comments/77 --hostname ghe.example.com -f body=")),
        "{calls}"
    );
    assert!(!calls.contains("comments/99"), "{calls}");
    assert!(!calls.contains("pr comment"), "{calls}");
}

/// Resume stops when the state comment cannot be read. Starting fresh would
/// let the first save replace that state once the comments read again.
#[cfg(unix)]
#[test]
fn resume_stops_when_the_pr_state_cannot_be_read() {
    let fx = repo("enterprise-pr-state-read-failure");
    git(&fx.work, &["checkout", "-q", "-b", "feature"]);
    commit(&fx.work, "feature.txt", "needs review\n", "Add the change");
    git(&fx.work, &["push", "-q", "-u", "origin", "feature"]);
    let head = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    git(&fx.work, &["checkout", "-q", "main"]);
    let saved = serde_json::json!({
        "version": 2, "checkpoint": 3, "round": 5, "next_actor": "b",
        "status": "pending", "pr_head": head,
    });
    let (config, bin, log) = enterprise_state_fixture(&fx, saved);
    let real = bin.join("gh-real");
    std::fs::rename(bin.join("gh"), &real).unwrap();
    executable(
        &bin.join("gh"),
        &format!(
            r#"#!/bin/sh
if [ "$*" = "api --paginate repos/example/project/issues/43/comments --hostname ghe.example.com" ] && [ ! -e '{once}' ]; then
  : > '{once}'
  printf 'HTTP 503\n' >&2
  exit 1
fi
exec '{real}' "$@"
"#,
            once = fx.dir.join("failed-once").display(),
            real = real.display(),
        ),
    );

    let (_, out, err) = spar_with_path(
        &[
            "resume",
            "43",
            "--config",
            config.to_str().unwrap(),
            "--repo",
            fx.work.to_str().unwrap(),
        ],
        &fx.dir,
        &bin,
    );

    let said = format!("{out}{err}");
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(said.contains("PR #43 failed"), "{said}\n{calls}");
    assert!(!said.contains("starting fresh"), "{said}");
    assert!(!calls.contains("PATCH"), "{calls}");
    assert!(!calls.contains("POST"), "{calls}");
}

/// Cleanup deletes the closed Enterprise pull request's state comment, and
/// leaves the mirror's alone.
#[cfg(unix)]
#[test]
fn enterprise_pr_state_is_cleaned_on_its_own_pull_request() {
    let fx = repo("enterprise-pr-state-clean");
    let saved = serde_json::json!({
        "version": 2, "round": 1, "next_actor": "b", "status": "approved",
    });
    let (config, bin, log) = enterprise_state_fixture(&fx, saved);

    let (ok, out, err) = spar_with_path(
        &[
            "clean",
            "--repo",
            fx.work.to_str().unwrap(),
            "--config",
            config.to_str().unwrap(),
            "--pr-state",
        ],
        &fx.work,
        &bin,
    );

    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(ok, "{out}\n{err}\n{calls}");
    assert!(out.contains("removed state comment on PR #43"), "{out}");
    let deletes: Vec<&str> = calls.lines().filter(|l| l.contains("DELETE")).collect();
    assert_eq!(
        vec!["api -X DELETE repos/example/project/issues/comments/77 --hostname ghe.example.com --silent"],
        deletes,
        "{calls}"
    );
    assert!(!calls.contains("comments/99"), "{calls}");
}

/// Cleanup removes the closed Enterprise pull request's local resume state,
/// and leaves the one kept for the mirror's open pull request of that number.
#[cfg(unix)]
#[test]
fn local_resume_state_is_cleaned_for_its_own_pull_request() {
    let fx = repo("enterprise-local-state-clean");
    let saved = serde_json::json!({
        "version": 2, "round": 1, "next_actor": "b", "status": "approved",
    });
    let (config, bin, _) = enterprise_state_fixture(&fx, saved);
    let state = fx.work.join(".spar").join("state");
    std::fs::create_dir_all(&state).unwrap();
    let own = state.join("pr-43@ghe.example.com+example+project.json");
    let mirror = state.join("pr-43@github.com+example+project.json");
    for path in [&own, &mirror] {
        std::fs::write(path, r#"{"version":2,"round":1,"next_actor":"b"}"#).unwrap();
    }
    // The review records go the same way.
    let own_record = record_path(&fx, "ghe.example.com", 43);
    let mirror_record = record_path(&fx, "github.com", 43);
    for path in [&own_record, &mirror_record] {
        std::fs::write(path, r#"{"version":1,"head":"abc","reviewed_at":"x"}"#).unwrap();
    }

    let (ok, out, err) = spar_with_path(
        &[
            "clean",
            "--repo",
            fx.work.to_str().unwrap(),
            "--config",
            config.to_str().unwrap(),
        ],
        &fx.work,
        &bin,
    );

    assert!(ok, "{out}\n{err}");
    assert!(
        out.contains("removed state pr-43@ghe.example.com+example+project.json"),
        "{out}"
    );
    assert!(
        out.contains("removed state review-43@ghe.example.com+example+project.json"),
        "{out}"
    );
    assert!(!own.exists());
    assert!(!own_record.exists());
    assert!(mirror.exists(), "{out}");
    assert!(mirror_record.exists(), "{out}");
}

/// gh for a checkout whose origin is example/project on `host`, with PR #43
/// open at the pushed `feature` branch. Its comments are `comments`, and gh is
/// signed in there as `login`. Every call is logged to `log`.
#[cfg(unix)]
fn origin_on_host(bin: &Path, log: &Path, host: &str, login: &str, comments: &Path) {
    executable(
        &bin.join("gh"),
        &format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> '{log}'
case "$*" in
  "repo view --json url --jq .url") printf 'https://{host}/example/project\n' ;;
  "pr view 43 "*) printf '%s\n' '{{"number":43,"url":"https://{host}/example/project/pull/43","title":"Shared PR","body":"","headRefName":"feature","baseRefName":"main","state":"OPEN","closingIssuesReferences":[],"isCrossRepository":false}}' ;;
  "api user --hostname {host} --jq .login") printf '{login}\n' ;;
  "api --paginate repos/example/project/issues/43/comments --hostname {host}") cat '{comments}' ;;
  "api "*) printf 'pr\n' ;;
  *) printf '[]\n' ;;
esac
"#,
            log = log.display(),
            comments = comments.display(),
        ),
    );
}

/// A checkout resumes an Enterprise PR, then is repointed at a public mirror
/// whose PR has the same number and head and an older checkpoint. The mirror
/// resumes from its own checkpoint. The Enterprise one, newer and kept in the
/// same checkout, used to win, and its review notes went into the mirror's
/// state comment.
#[cfg(unix)]
#[test]
fn a_mirror_with_the_same_pr_number_and_head_resumes_from_its_own_state() {
    let fx = repo("mirror-local-state");
    git(&fx.work, &["checkout", "-q", "-b", "feature"]);
    commit(&fx.work, "feature.txt", "needs review\n", "Add the change");
    git(&fx.work, &["push", "-q", "-u", "origin", "feature"]);
    let head = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    git(&fx.work, &["checkout", "-q", "main"]);
    let saved = |checkpoint: u64, round: u32, note: &str| {
        serde_json::json!({
            "version": 2, "checkpoint": checkpoint, "round": round, "next_actor": "b",
            "status": "pending", "pr_head": head,
            "noted": [{"severity": "non_blocking", "title": note}],
        })
    };
    let ghe = fx.dir.join("ghe-comments.json");
    let mirror = fx.dir.join("mirror-comments.json");
    std::fs::write(
        &ghe,
        serde_json::json!([state_comment(
            77,
            "ghe-bot",
            saved(8, 1, "Private token check")
        )])
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        &mirror,
        serde_json::json!([state_comment(99, "public-bot", saved(3, 4, "Public typo"))])
            .to_string(),
    )
    .unwrap();
    let bin = fx.dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let failing = bin.join("agent");
    executable(&failing, "#!/bin/sh\nexit 1\n");
    let config = fx.dir.join("spar.toml");
    std::fs::write(
        &config,
        format!(
            "[agents.a]\ncommand = [{0:?}, \"{{prompt}}\"]\n\
             [agents.b]\ncommand = [{0:?}, \"{{prompt}}\"]\n\
             [loop]\nmax_rounds = 1\nkeep_worktrees = true\nstate_store = \"both\"\n\
             [style]\npr_comments = \"none\"\n",
            failing.display().to_string()
        ),
    )
    .unwrap();
    let resume = || {
        spar_with_path(
            &[
                "resume",
                "43",
                "--config",
                config.to_str().unwrap(),
                "--repo",
                fx.work.to_str().unwrap(),
            ],
            &fx.dir,
            &bin,
        )
    };

    let ghe_log = fx.dir.join("ghe-gh.log");
    origin_on_host(&bin, &ghe_log, "ghe.example.com", "ghe-bot", &ghe);
    let (_, out, err) = resume();
    let said = format!("{out}{err}");
    assert!(said.contains("PR #43: resuming at round 2"), "{said}");
    let private = fx
        .work
        .join(".spar/state/pr-43@ghe.example.com+example+project.json");
    let kept = std::fs::read_to_string(&private).unwrap_or_default();
    assert!(kept.contains("Private token check"), "{said}\n{kept}");

    let mirror_log = fx.dir.join("mirror-gh.log");
    origin_on_host(&bin, &mirror_log, "github.com", "public-bot", &mirror);
    let (_, out, err) = resume();

    let said = format!("{out}{err}");
    let calls = std::fs::read_to_string(&mirror_log).unwrap();
    assert!(
        said.contains("PR #43: resuming at round 5"),
        "{said}\n{calls}"
    );
    assert!(
        calls.lines().any(|line| line.starts_with(
            "api -X PATCH repos/example/project/issues/comments/99 --hostname github.com -f body="
        )),
        "{calls}"
    );
    assert!(calls.contains("Public typo"), "{calls}");
    assert!(!calls.contains("Private token check"), "{calls}");
    assert!(std::fs::read_to_string(&private)
        .unwrap()
        .contains("Private token check"));
}

/// An unscoped `pr-N.json` from before the upgrade named who reviews next.
/// Starting fresh instead would pick the default reviewer, who may have
/// written the head, so the resume waits for `--next`.
#[cfg(unix)]
#[test]
fn an_unscoped_checkpoint_alone_needs_next_to_resume() {
    let fx = repo("unscoped-local-state");
    git(&fx.work, &["checkout", "-q", "-b", "feature"]);
    commit(&fx.work, "feature.txt", "needs review\n", "Add the change");
    git(&fx.work, &["push", "-q", "-u", "origin", "feature"]);
    git(&fx.work, &["checkout", "-q", "main"]);
    let legacy = fx.work.join(".spar/state/pr-43.json");
    std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    std::fs::write(
        &legacy,
        r#"{"version": 1, "round": 2, "next_actor": "a", "status": "pending"}"#,
    )
    .unwrap();
    let comments = fx.dir.join("comments.json");
    std::fs::write(&comments, "[]").unwrap();
    let bin = fx.dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let ran = fx.dir.join("agent-ran");
    let agent = bin.join("agent");
    executable(
        &agent,
        &format!("#!/bin/sh\ntouch '{}'\nexit 1\n", ran.display()),
    );
    let config = fx.dir.join("spar.toml");
    std::fs::write(
        &config,
        format!(
            "[agents.a]\ncommand = [{0:?}, \"{{prompt}}\"]\n\
             [agents.b]\ncommand = [{0:?}, \"{{prompt}}\"]\n\
             [loop]\nmax_rounds = 1\nstate_store = \"local\"\n\
             [style]\npr_comments = \"none\"\n",
            agent.display().to_string()
        ),
    )
    .unwrap();
    origin_on_host(&bin, &fx.dir.join("gh.log"), "github.com", "bot", &comments);
    let resume = |extra: &[&str]| {
        let mut args = vec![
            "resume",
            "43",
            "--config",
            config.to_str().unwrap(),
            "--repo",
            fx.work.to_str().unwrap(),
        ];
        args.extend_from_slice(extra);
        let (_, out, err) = spar_with_path(&args, &fx.dir, &bin);
        format!("{out}{err}")
    };

    let said = resume(&[]);
    assert!(said.contains("resume with --next <agent>"), "{said}");
    assert!(!ran.exists(), "{said}");

    let said = resume(&["--next", "a"]);
    assert!(said.contains("starting fresh with a"), "{said}");
}

// ---------------------------------------------------------------------------
// Staying out of the way
// ---------------------------------------------------------------------------

/// spar's scratch directories live inside the target repo. Leaving them
/// untracked-but-visible makes `git status` noisy in somebody else's project,
/// and writing to a tracked .gitignore would be spar editing their repo.
#[test]
fn spar_excludes_its_own_scratch_directories_from_git_status() {
    let fx = repo("exclude");
    let _ = Repo::open(&fx.work, &cfg()).unwrap();

    let exclude =
        std::fs::read_to_string(fx.work.join(".git").join("info").join("exclude")).unwrap();
    assert!(exclude.contains("/.spar-worktrees/"), "{exclude}");
    assert!(exclude.contains("/.spar/"), "{exclude}");

    // And the repo really is clean once spar has written its state there.
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    repo.append_local_followup("A note", "body");
    repo.record_branch("issue-1", "issue", 1);
    assert_eq!("", git(&fx.work, &["status", "--porcelain"]).trim());
}

#[test]
fn the_exclude_entries_are_written_once_not_on_every_open() {
    let fx = repo("excludeonce");
    for _ in 0..3 {
        let _ = Repo::open(&fx.work, &cfg()).unwrap();
    }
    let exclude =
        std::fs::read_to_string(fx.work.join(".git").join("info").join("exclude")).unwrap();
    assert_eq!(1, exclude.matches("/.spar-worktrees/").count(), "{exclude}");
    assert_eq!(1, exclude.matches("added by spar").count(), "{exclude}");
}

#[test]
fn a_users_own_exclude_entries_are_preserved() {
    let fx = repo("excludekeep");
    let path = fx.work.join(".git").join("info").join("exclude");
    std::fs::write(&path, "# mine\n/scratch/\n").unwrap();

    let _ = Repo::open(&fx.work, &cfg()).unwrap();

    let exclude = std::fs::read_to_string(&path).unwrap();
    assert!(exclude.contains("/scratch/"), "{exclude}");
    assert!(exclude.contains("/.spar/"), "{exclude}");
}

// ---------------------------------------------------------------------------
// The base ref every "did anything happen" check hangs off
// ---------------------------------------------------------------------------

#[test]
fn the_remote_tracking_branch_is_preferred_when_it_resolves() {
    let fx = repo("baseref");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    assert_eq!("origin/main", repo.base_ref(&fx.work, "main"));
}

/// Without the fallback, a checkout whose origin was never fetched reports
/// every implementation as "no commits" and throws the agent's work away.
#[test]
fn a_missing_remote_ref_falls_back_to_the_local_branch() {
    let fx = repo("baserefmissing");
    git(&fx.work, &["remote", "remove", "origin"]);
    git(&fx.work, &["update-ref", "-d", "refs/remotes/origin/main"]);
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    assert_eq!("main", repo.base_ref(&fx.work, "main"));
}

#[test]
fn work_on_a_branch_is_still_detected_with_no_remote_ref() {
    let fx = repo("nochangesnoremote");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();

    git(&fx.work, &["checkout", "-q", "-b", "feature"]);
    commit(
        &fx.work,
        "a.txt",
        "one\n",
        "Real work that must not be discarded",
    );
    git(&fx.work, &["update-ref", "-d", "refs/remotes/origin/main"]);

    assert!(
        repo.has_changes(&fx.work, "main"),
        "an unfetched origin must not read as an abandoned issue"
    );
    assert!(repo.diff_stat(&fx.work, "main").contains("1 file changed"));
}

#[test]
fn a_branch_with_no_commits_still_reports_no_changes() {
    let fx = repo("trulynochanges");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    git(&fx.work, &["checkout", "-q", "-b", "feature"]);
    assert!(!repo.has_changes(&fx.work, "main"));
}

// ---------------------------------------------------------------------------
// Not colonising ordinary directory names
// ---------------------------------------------------------------------------

/// `presets/` is a perfectly ordinary directory name in somebody else's
/// project. Searching it for agent presets made a stray `presets/claude.toml`
/// shadow the built in one, and `spar init` then reported Claude Code as
/// missing while it sat on PATH.
#[test]
fn an_unrelated_presets_directory_in_the_repo_is_ignored() {
    let dir = unique("shadow");
    std::fs::create_dir_all(dir.join("presets")).unwrap();
    std::fs::write(
        dir.join("presets").join("claude.toml"),
        "name = \"my sampler preset\"\ntemperature = 0.8\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("presets").join("codex.toml"),
        "name = \"another unrelated thing\"\n",
    )
    .unwrap();

    let (_, out, err) = spar(&["init", "--out", "spar.toml"], &dir);
    assert!(
        !out.contains("no command") && !err.contains("no command"),
        "the built in preset must win:\n{out}\n{err}"
    );
    // Whatever is installed on this machine, the shadowing file must not have
    // turned a resolvable CLI into a missing one.
    assert!(!err.contains("unknown preset"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The documented override location still works.
#[test]
fn a_preset_override_under_the_spar_directory_is_honoured() {
    let dir = unique("override");
    let presets = dir.join(".spar").join("presets");
    std::fs::create_dir_all(&presets).unwrap();
    std::fs::write(
        presets.join("claude.toml"),
        "command = [\"/bin/echo\", \"{prompt}\"]\noutput = \"text\"\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("spar.toml"),
        "[agents.claude]\npreset = \"claude\"\n[agents.other]\ncommand = [\"/bin/cat\"]\n",
    )
    .unwrap();

    let (_, out, _) = spar(&["doctor", "--config", "spar.toml"], &dir);
    // Deliberately not the exit code. `doctor` also checks gh authentication,
    // which is an unrelated prerequisite that no CI runner has, and asserting
    // on it would make this a test about the environment rather than about
    // which binary the preset resolved to.
    assert!(
        out.contains("/bin/echo"),
        "the override was not used:\n{out}"
    );
    assert!(!out.contains("unknown preset"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Never rebuilding over work that already exists
// ---------------------------------------------------------------------------

/// The data loss case behind `spar run 42` on an issue that has already been
/// worked. Deleting the local branch and rebuilding from the base leaves the
/// remote tracking ref intact, so `--force-with-lease` is satisfied and the
/// push quietly replaces the previous round's commits.
#[test]
fn a_remote_branch_with_unaccounted_work_is_not_rebuilt() {
    let fx = repo("noclobber");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();

    // A previous session's work, pushed.
    git(&fx.work, &["checkout", "-q", "-b", "issue-42"]);
    commit(
        &fx.work,
        "feature.txt",
        "round one\n",
        "Implement the feature",
    );
    git(&fx.work, &["push", "-q", "-u", "origin", "issue-42"]);
    git(&fx.work, &["checkout", "-q", "main"]);
    let before = git(&fx.work, &["rev-parse", "origin/issue-42"]);

    let err = repo.worktree_add(42, "main").unwrap_err().to_string();

    assert!(err.contains("issue-42"), "{err}");
    assert!(
        err.contains("force push"),
        "the reason has to be in the message: {err}"
    );
    assert!(
        err.contains("spar resume"),
        "the remedy has to be in the message: {err}"
    );
    assert!(
        err.contains("git push origin --delete issue-42"),
        "a confirmed remote branch may name the remote remedy: {err}"
    );
    assert_eq!(
        before,
        git(&fx.work, &["rev-parse", "origin/issue-42"]),
        "the previous work must still be on origin"
    );
}

#[test]
fn a_branch_that_matches_the_base_is_not_treated_as_work() {
    let fx = repo("noclobber-equal");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();

    // A branch pushed with nothing on it beyond the base.
    git(&fx.work, &["push", "-q", "origin", "main:issue-43"]);

    let (path, branch) = repo
        .worktree_add(43, "main")
        .expect("an empty branch carries no work to lose");
    assert_eq!("issue-43", branch);
    assert!(path.is_dir());
    repo.worktree_remove(43);
}

/// The other half of the same case. An implement call that fails after the
/// agent has committed leaves the work unpushed, so there is no remote branch
/// for the guard above to find and nothing but the reflog if this one deletes
/// the local branch.
#[test]
fn a_local_branch_with_unpushed_work_is_not_rebuilt() {
    let fx = repo("noclobber-local");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();

    git(&fx.work, &["checkout", "-q", "-b", "issue-45"]);
    commit(
        &fx.work,
        "feature.txt",
        "round one\n",
        "Implement the feature",
    );
    let before = git(&fx.work, &["rev-parse", "issue-45"]);
    git(&fx.work, &["checkout", "-q", "main"]);

    let err = repo.worktree_add(45, "main").unwrap_err().to_string();

    assert!(
        err.contains("Implement the feature"),
        "the message has to say what is sitting there: {err}"
    );
    assert!(
        err.contains("git branch -D issue-45"),
        "the remedy has to be in the message: {err}"
    );
    assert_eq!(
        before,
        git(&fx.work, &["rev-parse", "issue-45"]),
        "the unpushed work must still be reachable"
    );
}

#[test]
fn a_local_branch_that_matches_the_base_is_not_treated_as_work() {
    let fx = repo("noclobber-local-equal");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    git(&fx.work, &["branch", "issue-46", "main"]);

    let (path, branch) = repo
        .worktree_add(46, "main")
        .expect("an empty branch carries no work to lose");
    assert_eq!("issue-46", branch);
    assert!(path.is_dir());
    repo.worktree_remove(46);
}

/// `git commit --allow-empty-message` is legal and leaves a commit with no
/// subject line, which is exactly what a listing of subjects drops. The guards
/// count commits instead, or a branch whose work happens to be unnamed reads as
/// an empty branch and gets rebuilt over.
#[test]
fn a_commit_with_no_message_is_still_work() {
    let fx = repo("noclobber-blank");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();

    git(&fx.work, &["checkout", "-q", "-b", "issue-47"]);
    std::fs::write(fx.work.join("feature.txt"), "round one\n").unwrap();
    git(&fx.work, &["add", "."]);
    git(
        &fx.work,
        &["commit", "-q", "--allow-empty-message", "-m", ""],
    );
    let before = git(&fx.work, &["rev-parse", "issue-47"]);
    git(&fx.work, &["checkout", "-q", "main"]);

    let err = repo.worktree_add(47, "main").unwrap_err().to_string();

    assert!(err.contains("1 commit(s)"), "{err}");
    assert_eq!(
        before,
        git(&fx.work, &["rev-parse", "issue-47"]),
        "the unpushed work must still be reachable"
    );
}

#[test]
fn a_pushed_commit_with_no_message_is_still_work() {
    let fx = repo("noclobber-blank-remote");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();

    git(&fx.work, &["checkout", "-q", "-b", "issue-48"]);
    std::fs::write(fx.work.join("feature.txt"), "round one\n").unwrap();
    git(&fx.work, &["add", "."]);
    git(
        &fx.work,
        &["commit", "-q", "--allow-empty-message", "-m", ""],
    );
    git(&fx.work, &["push", "-q", "-u", "origin", "issue-48"]);
    git(&fx.work, &["checkout", "-q", "main"]);
    let before = git(&fx.work, &["rev-parse", "origin/issue-48"]);

    let err = repo.worktree_add(48, "main").unwrap_err().to_string();

    assert!(err.contains("force push"), "{err}");
    assert_eq!(
        before,
        git(&fx.work, &["rev-parse", "origin/issue-48"]),
        "the previous work must still be on origin"
    );
}

#[test]
fn a_squash_merged_branch_deleted_on_origin_is_rebuilt() {
    let fx = repo("noclobber-squash-merged");
    let origin = fx.dir.join("origin.git");

    git(&fx.work, &["checkout", "-q", "-b", "issue-50"]);
    commit(
        &fx.work,
        "feature.txt",
        "round one\n",
        "Implement the feature",
    );
    git(&fx.work, &["push", "-q", "-u", "origin", "issue-50"]);

    git(&fx.work, &["checkout", "-q", "main"]);
    git(&fx.work, &["merge", "--squash", "issue-50"]);
    git(&fx.work, &["commit", "-m", "Squash the feature"]);
    git(&fx.work, &["push", "-q", "origin", "main"]);
    git(&origin, &["update-ref", "-d", "refs/heads/issue-50"]);
    git(&fx.work, &["branch", "-D", "issue-50"]);
    git(
        &fx.work,
        &[
            "config",
            "--replace-all",
            "remote.origin.fetch",
            "+refs/heads/main:refs/remotes/origin/main",
        ],
    );
    git(&fx.work, &["fetch", "--prune", "origin"]);

    assert_eq!(
        "1",
        git(
            &fx.work,
            &["rev-list", "--count", "origin/main..origin/issue-50"]
        )
        .trim(),
        "the stale tracking ref must still look ahead of the squash merge"
    );

    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, branch) = repo.worktree_add(50, "main").unwrap();

    assert_eq!("issue-50", branch);
    assert!(path.is_dir());
    assert!(
        repo.git_try(&[
            "rev-parse",
            "--verify",
            "--quiet",
            "refs/remotes/origin/issue-50",
        ])
        .trim()
        .is_empty(),
        "the deleted remote branch must be pruned"
    );
    repo.worktree_remove(50);
}

#[test]
fn a_remote_refresh_failure_keeps_the_existing_issue_branch() {
    let fx = repo("noclobber-remote-failure");
    let missing_origin = fx.dir.join("missing-origin.git");

    git(&fx.work, &["checkout", "-q", "-b", "issue-51"]);
    commit(
        &fx.work,
        "feature.txt",
        "round one\n",
        "Implement the feature",
    );
    git(&fx.work, &["push", "-q", "-u", "origin", "issue-51"]);
    git(&fx.work, &["checkout", "-q", "main"]);
    let before = git(&fx.work, &["rev-parse", "issue-51"]);
    git(
        &fx.work,
        &[
            "remote",
            "set-url",
            "origin",
            missing_origin.to_str().unwrap(),
        ],
    );

    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let err = repo.worktree_add(51, "main").unwrap_err().to_string();

    assert!(err.contains("could not refresh origin/main"), "{err}");
    assert!(!err.contains("git push origin --delete"), "{err}");
    assert_eq!(before, git(&fx.work, &["rev-parse", "issue-51"]));
}

/// What lets the local guard rebuild a branch: a pull request already holds its
/// commits. Reusing a branch name for a second round puts new commits under the
/// old number, and the head that pull request preserved holds the round it was
/// opened from and nothing after it.
#[test]
fn a_pull_request_head_holds_only_what_it_was_opened_from() {
    let fx = repo("pr-head-holds");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let pr_head = "refs/spar/test-pr-head";

    git(&fx.work, &["checkout", "-q", "-b", "issue-49"]);
    commit(
        &fx.work,
        "feature.txt",
        "round one\n",
        "First round, merged",
    );
    // What GitHub still serves at refs/pull/N/head after the branch is gone.
    git(&fx.work, &["update-ref", pr_head, "issue-49"]);

    assert!(
        repo.commits_held_by("issue-49", "main", pr_head),
        "the pull request holds the commits it was opened from"
    );

    commit(
        &fx.work,
        "feature.txt",
        "round two\n",
        "Second round, unpushed",
    );

    assert!(
        !repo.commits_held_by("issue-49", "main", pr_head),
        "a commit made after the pull request is not on its head"
    );
    assert!(
        !repo.commits_held_by("issue-49", "main", "refs/spar/does-not-exist"),
        "a ref that does not resolve cannot vouch for anything"
    );
}

#[test]
fn a_fresh_issue_is_unaffected_by_the_guard() {
    let fx = repo("noclobber-fresh");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, branch) = repo.worktree_add(44, "main").unwrap();
    assert_eq!("issue-44", branch);
    assert!(path.join("README.md").is_file());
    repo.worktree_remove(44);
}

#[test]
fn a_dirty_issue_worktree_is_not_rebuilt() {
    let fx = repo("noclobber-dirty");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, _) = repo.worktree_add(50, "main").unwrap();
    std::fs::write(path.join("README.md"), "recover me\n").unwrap();

    let err = repo.worktree_add(50, "main").unwrap_err().to_string();

    assert!(err.contains("uncommitted changes"), "{err}");
    assert!(err.contains(&path.display().to_string()), "{err}");
    assert_eq!(
        "recover me\n",
        std::fs::read_to_string(path.join("README.md")).unwrap()
    );
    repo.worktree_remove(50);
}

#[test]
fn an_untracked_issue_file_is_not_deleted_by_a_retry() {
    let fx = repo("noclobber-untracked");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, _) = repo.worktree_add(51, "main").unwrap();
    std::fs::write(path.join("new-source.rs"), "recover me\n").unwrap();

    let err = repo.worktree_add(51, "main").unwrap_err().to_string();

    assert!(err.contains("uncommitted changes"), "{err}");
    assert_eq!(
        "recover me\n",
        std::fs::read_to_string(path.join("new-source.rs")).unwrap()
    );
    repo.worktree_remove(51);
}

#[test]
fn an_unreadable_issue_worktree_is_kept() {
    let fx = repo("noclobber-unreadable");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, _) = repo.worktree_add(53, "main").unwrap();
    let marker = path.join("recover.txt");
    std::fs::write(&marker, "recover me\n").unwrap();
    let git_file = path.join(".git");
    let metadata = std::fs::read_to_string(&git_file).unwrap();
    std::fs::write(&git_file, "broken\n").unwrap();

    let err = repo.worktree_add(53, "main").unwrap_err().to_string();

    assert!(err.contains("could not verify"), "{err}");
    assert_eq!("recover me\n", std::fs::read_to_string(&marker).unwrap());
    std::fs::write(&git_file, metadata).unwrap();
    repo.worktree_remove(53);
}

#[test]
fn staged_files_are_still_uncommitted_work() {
    let fx = repo("uncommitted-staged");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, _) = repo.worktree_add(52, "main").unwrap();
    std::fs::write(path.join("README.md"), "staged\n").unwrap();
    git(&path, &["add", "README.md"]);

    let err = repo.worktree_add(52, "main").unwrap_err().to_string();
    assert!(err.contains("uncommitted changes"), "{err}");
    assert_eq!(
        "staged\n",
        std::fs::read_to_string(path.join("README.md")).unwrap()
    );
    repo.worktree_remove(52);
}

#[test]
fn a_clean_foreign_repository_at_an_issue_path_is_not_removed() {
    let fx = repo("noclobber-foreign");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let path = fx.work.join(".spar-worktrees").join("issue-54");
    std::fs::create_dir_all(&path).unwrap();
    git(&path, &["init", "-b", "main"]);
    git(&path, &["config", "user.email", "spar@example.invalid"]);
    git(&path, &["config", "user.name", "spar test"]);
    git(&path, &["config", "commit.gpgsign", "false"]);
    commit(&path, "recovery.txt", "foreign history\n", "foreign commit");
    let before = git(&path, &["rev-parse", "HEAD"]);

    let err = repo.worktree_add(54, "main").unwrap_err().to_string();

    assert!(err.contains("not a worktree owned"), "{err}");
    assert_eq!(before, git(&path, &["rev-parse", "HEAD"]));
    assert_eq!(
        "foreign history\n",
        std::fs::read_to_string(path.join("recovery.txt")).unwrap()
    );
}

#[test]
fn a_foreign_repository_at_a_stale_registered_path_is_not_removed() {
    let fx = repo("noclobber-stale-foreign");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, _) = repo.worktree_add(56, "main").unwrap();
    let displaced = fx.work.join("displaced-issue-56");
    std::fs::rename(&path, &displaced).unwrap();

    std::fs::create_dir_all(&path).unwrap();
    git(&path, &["init", "-b", "main"]);
    git(&path, &["config", "user.email", "spar@example.invalid"]);
    git(&path, &["config", "user.name", "spar test"]);
    git(&path, &["config", "commit.gpgsign", "false"]);
    commit(&path, "recovery.txt", "foreign history\n", "foreign commit");
    let before = git(&path, &["rev-parse", "HEAD"]);

    let err = repo.worktree_add(56, "main").unwrap_err().to_string();

    assert!(err.contains("not a worktree owned"), "{err}");
    assert_eq!(before, git(&path, &["rev-parse", "HEAD"]));
    assert_eq!(
        "foreign history\n",
        std::fs::read_to_string(path.join("recovery.txt")).unwrap()
    );
}

#[cfg(unix)]
#[test]
fn a_symlinked_issue_path_cannot_delete_a_personal_worktree() {
    use std::os::unix::fs::symlink;

    let fx = repo("noclobber-symlinked-worktree");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let personal = fx.dir.join("personal-worktree");
    git(
        &fx.work,
        &[
            "worktree",
            "add",
            "-b",
            "personal-57",
            personal.to_str().unwrap(),
            "main",
        ],
    );
    commit(
        &personal,
        "personal.txt",
        "keep me\n",
        "personal worktree commit",
    );
    let path = fx.work.join(".spar-worktrees").join("issue-57");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    symlink(&personal, &path).unwrap();

    repo.worktree_remove(57);
    assert_eq!(
        "keep me\n",
        std::fs::read_to_string(personal.join("personal.txt")).unwrap()
    );
    assert!(std::fs::symlink_metadata(&path)
        .unwrap()
        .file_type()
        .is_symlink());

    let err = repo.worktree_add(57, "main").unwrap_err().to_string();
    assert!(err.contains("not a worktree owned"), "{err}");
    assert!(personal.exists());
}

#[test]
fn a_clean_autocrlf_worktree_can_be_rebuilt() {
    let fx = repo("clean-autocrlf-worktree");
    commit(
        &fx.work,
        ".gitattributes",
        "* text\n",
        "set text attributes",
    );
    git(&fx.work, &["push", "-q", "origin", "main"]);
    git(&fx.work, &["config", "core.autocrlf", "true"]);
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, _) = repo.worktree_add(58, "main").unwrap();
    assert!(std::fs::read(path.join("README.md"))
        .unwrap()
        .windows(2)
        .any(|pair| pair == b"\r\n"));

    let (rebuilt, _) = repo.worktree_add(58, "main").unwrap();

    assert!(rebuilt.is_dir());
    repo.worktree_remove(58);
}

#[cfg(unix)]
#[test]
fn a_clean_filemode_false_worktree_can_be_rebuilt() {
    use std::os::unix::fs::PermissionsExt;

    let fx = repo("clean-filemode-worktree");
    let script = fx.work.join("script.sh");
    std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
    let mut permissions = std::fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&script, permissions).unwrap();
    git(&fx.work, &["add", "script.sh"]);
    git(&fx.work, &["commit", "-m", "add script"]);
    git(&fx.work, &["push", "-q", "origin", "main"]);
    git(&fx.work, &["config", "core.filemode", "false"]);
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (_path, _) = repo.worktree_add(59, "main").unwrap();

    let (rebuilt, _) = repo.worktree_add(59, "main").unwrap();

    assert!(rebuilt.is_dir());
    repo.worktree_remove(59);
}

#[cfg(unix)]
#[test]
fn a_mode_only_change_is_retained_when_filemode_is_false() {
    use std::os::unix::fs::PermissionsExt;

    let fx = repo("changed-filemode-worktree");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, _) = repo.worktree_add(61, "main").unwrap();
    let linked_script = path.join("README.md");
    let mut permissions = std::fs::metadata(&linked_script).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&linked_script, permissions).unwrap();
    git(&path, &["config", "core.filemode", "false"]);
    assert!(git(&path, &["status", "--porcelain"]).is_empty());

    let error = repo.worktree_add(61, "main").unwrap_err().to_string();

    assert!(error.contains("uncommitted changes"), "{error}");
    assert!(path.exists());
    assert_eq!(
        0o755,
        std::fs::metadata(&linked_script)
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    );
}

#[cfg(unix)]
#[test]
fn a_clean_symlinks_false_worktree_can_be_rebuilt() {
    use std::os::unix::fs::symlink;

    let fx = repo("clean-symlinks-worktree");
    std::fs::write(fx.work.join("target.txt"), "target\n").unwrap();
    symlink("target.txt", fx.work.join("link.txt")).unwrap();
    git(&fx.work, &["add", "target.txt", "link.txt"]);
    git(&fx.work, &["commit", "-m", "add link"]);
    git(&fx.work, &["push", "-q", "origin", "main"]);
    git(&fx.work, &["config", "core.symlinks", "false"]);
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, _) = repo.worktree_add(60, "main").unwrap();
    assert!(std::fs::symlink_metadata(path.join("link.txt"))
        .unwrap()
        .is_file());

    let (rebuilt, _) = repo.worktree_add(60, "main").unwrap();

    assert!(rebuilt.is_dir());
    repo.worktree_remove(60);
}

#[cfg(unix)]
#[test]
fn a_mode_change_to_a_symlink_surrogate_is_retained() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let fx = repo("changed-symlink-surrogate");
    std::fs::write(fx.work.join("target.txt"), "target\n").unwrap();
    symlink("target.txt", fx.work.join("link.txt")).unwrap();
    git(&fx.work, &["add", "target.txt", "link.txt"]);
    git(&fx.work, &["commit", "-m", "add link"]);
    git(&fx.work, &["push", "-q", "origin", "main"]);
    git(&fx.work, &["config", "core.symlinks", "false"]);
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, _) = repo.worktree_add(64, "main").unwrap();
    let surrogate = path.join("link.txt");
    let mut permissions = std::fs::metadata(&surrogate).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&surrogate, permissions).unwrap();
    assert!(git(&path, &["status", "--porcelain"]).is_empty());

    let error = repo.worktree_add(64, "main").unwrap_err().to_string();

    assert!(error.contains("uncommitted changes"), "{error}");
    assert_eq!(
        0o755,
        std::fs::metadata(surrogate).unwrap().permissions().mode() & 0o777
    );
}

#[test]
fn an_initialized_submodule_with_ignored_work_is_retained() {
    let fx = repo("submodule-recovery-worktree");
    add_submodule(&fx, "nested");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, _) = repo.worktree_add(62, "main").unwrap();
    git(
        &path,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
            "nested",
        ],
    );
    let recovery = path.join("nested/generated/keep.txt");
    std::fs::create_dir_all(recovery.parent().unwrap()).unwrap();
    std::fs::write(&recovery, "keep me\n").unwrap();

    let error = repo.worktree_add(62, "main").unwrap_err().to_string();

    assert!(error.contains("uncommitted changes"), "{error}");
    assert_eq!("keep me\n", std::fs::read_to_string(recovery).unwrap());
}

#[test]
fn a_detached_recovery_commit_is_retained() {
    let fx = repo("detached-recovery-commit");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, _) = repo.worktree_add(65, "main").unwrap();
    git(&path, &["checkout", "--detach"]);
    commit(&path, "recovery.txt", "keep me\n", "detached recovery");
    let recovery_head = git(&path, &["rev-parse", "HEAD"]);

    let error = repo.worktree_add(65, "main").unwrap_err().to_string();

    assert!(error.contains("uncommitted changes"), "{error}");
    assert_eq!(recovery_head, git(&path, &["rev-parse", "HEAD"]));
    assert_eq!(
        "keep me\n",
        std::fs::read_to_string(path.join("recovery.txt")).unwrap()
    );
}

#[test]
fn an_unreferenced_head_reflog_commit_is_retained() {
    let fx = repo("head-reflog-recovery");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, branch) = repo.worktree_add(66, "main").unwrap();
    git(&path, &["checkout", "--detach"]);
    commit(&path, "recovery.txt", "keep me\n", "reflog recovery");
    let recovery_head = git(&path, &["rev-parse", "HEAD"]);
    git(&path, &["checkout", &branch]);
    assert!(git(&path, &["status", "--porcelain"]).is_empty());

    let error = repo.worktree_add(66, "main").unwrap_err().to_string();

    assert!(error.contains("uncommitted changes"), "{error}");
    assert!(path.exists());
    git(
        &path,
        &[
            "cat-file",
            "-e",
            &format!("{}^{{commit}}", recovery_head.trim()),
        ],
    );
}

#[test]
fn a_per_worktree_ref_is_retained() {
    let fx = repo("per-worktree-ref");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, _) = repo.worktree_add(67, "main").unwrap();
    let tree = git(&path, &["rev-parse", "HEAD^{tree}"]);
    let recovery_head = git(
        &path,
        &[
            "commit-tree",
            tree.trim(),
            "-p",
            "HEAD",
            "-m",
            "per-worktree recovery",
        ],
    );
    git(
        &path,
        &["update-ref", "refs/worktree/recovery", recovery_head.trim()],
    );

    let error = repo.worktree_add(67, "main").unwrap_err().to_string();

    assert!(error.contains("uncommitted changes"), "{error}");
    assert_eq!(
        recovery_head.trim(),
        git(&path, &["rev-parse", "refs/worktree/recovery"]).trim()
    );
}

#[test]
fn per_worktree_configuration_is_retained() {
    let fx = repo("per-worktree-config");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, _) = repo.worktree_add(68, "main").unwrap();
    git(&path, &["config", "extensions.worktreeConfig", "true"]);
    git(&path, &["config", "--worktree", "recovery.value", "keep"]);

    let error = repo.worktree_add(68, "main").unwrap_err().to_string();

    assert!(error.contains("uncommitted changes"), "{error}");
    assert_eq!(
        "keep",
        git(&path, &["config", "--worktree", "--get", "recovery.value"]).trim()
    );
}

#[test]
fn an_unreferenced_orig_head_commit_is_retained() {
    let fx = repo("orig-head-recovery");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, _) = repo.worktree_add(69, "main").unwrap();
    let tree = git(&path, &["rev-parse", "HEAD^{tree}"]);
    let recovery_head = git(
        &path,
        &[
            "commit-tree",
            tree.trim(),
            "-p",
            "HEAD",
            "-m",
            "original head recovery",
        ],
    );
    git(&path, &["update-ref", "ORIG_HEAD", recovery_head.trim()]);

    let error = repo.worktree_add(69, "main").unwrap_err().to_string();

    assert!(error.contains("uncommitted changes"), "{error}");
    assert_eq!(
        recovery_head.trim(),
        git(&path, &["rev-parse", "ORIG_HEAD"]).trim()
    );
}

#[test]
fn full_clean_keeps_an_unrecorded_issue_shaped_worktree() {
    let fx = repo("clean-all-unrecorded-issue");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let path = fx.work.join(".spar-worktrees/issue-63");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    git(
        &fx.work,
        &[
            "worktree",
            "add",
            "-b",
            "issue-63",
            path.to_str().unwrap(),
            "main",
        ],
    );
    let before = git(&path, &["rev-parse", "HEAD"]);

    let removed = repo.prune_worktrees(true);

    assert!(removed.is_empty(), "{removed:?}");
    assert!(path.is_dir());
    assert_eq!(before, git(&path, &["rev-parse", "HEAD"]));
}

#[test]
fn full_clean_keeps_an_unrecorded_review_shaped_worktree() {
    let fx = repo("clean-all-unrecorded-review");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let path = fx.work.join(".spar-worktrees/review-64");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    git(
        &fx.work,
        &[
            "worktree",
            "add",
            "--detach",
            path.to_str().unwrap(),
            "main",
        ],
    );
    let before = git(&path, &["rev-parse", "HEAD"]);

    let removed = repo.prune_worktrees(true);

    assert!(removed.is_empty(), "{removed:?}");
    assert!(path.is_dir());
    assert_eq!(before, git(&path, &["rev-parse", "HEAD"]));
}

#[test]
fn a_same_named_tag_cannot_hide_an_unpushed_issue_commit() {
    let fx = repo("noclobber-tagged-issue");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let (path, _) = repo.worktree_add(55, "main").unwrap();
    commit(&path, "feature.txt", "unique\n", "unique issue work");
    let before = git(&path, &["rev-parse", "HEAD"]);
    git(&fx.work, &["tag", "issue-55", "refs/heads/main"]);

    let err = repo.worktree_add(55, "main").unwrap_err().to_string();

    assert!(err.contains("local branch issue-55"), "{err}");
    assert_eq!(before, git(&path, &["rev-parse", "HEAD"]));
    repo.worktree_remove(55);
}

#[test]
fn a_dirty_pr_worktree_is_not_rebuilt() {
    let fx = repo("noclobber-pr-dirty");
    git(&fx.work, &["checkout", "-q", "-b", "feature-60"]);
    commit(&fx.work, "feature.txt", "remote\n", "remote head");
    git(&fx.work, &["push", "-q", "-u", "origin", "feature-60"]);
    git(&fx.work, &["checkout", "-q", "main"]);
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let view = pr(60, "feature-60");
    let (path, _) = repo.worktree_for_pr(&view, &PushTarget::Origin).unwrap();
    std::fs::write(path.join("README.md"), "recover me\n").unwrap();

    let err = repo
        .worktree_for_pr(&view, &PushTarget::Origin)
        .unwrap_err()
        .to_string();

    assert!(err.contains("uncommitted changes"), "{err}");
    assert_eq!(
        "recover me\n",
        std::fs::read_to_string(path.join("README.md")).unwrap()
    );
    repo.release_pr_worktree(60);
}

#[test]
fn ignored_output_does_not_hide_ordinary_untracked_pr_work() {
    let fx = repo("noclobber-pr-untracked");
    git(&fx.work, &["checkout", "-q", "-b", "feature-63"]);
    commit(&fx.work, ".gitignore", "local-output/\n", "ignore output");
    git(&fx.work, &["push", "-q", "-u", "origin", "feature-63"]);
    git(&fx.work, &["checkout", "-q", "main"]);
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let view = pr(63, "feature-63");
    let (path, _) = repo.worktree_for_pr(&view, &PushTarget::Origin).unwrap();
    std::fs::create_dir_all(path.join("local-output")).unwrap();
    std::fs::write(path.join("local-output/cache"), "cache\n").unwrap();
    std::fs::write(path.join("new-source.txt"), "recover me\n").unwrap();

    let error = repo
        .worktree_for_pr(&view, &PushTarget::Origin)
        .unwrap_err()
        .to_string();

    assert!(error.contains("uncommitted changes"), "{error}");
    assert_eq!("pr-63\n", git(&path, &["branch", "--show-current"]));
    assert_eq!(
        "recover me\n",
        std::fs::read_to_string(path.join("new-source.txt")).unwrap()
    );
}

#[test]
fn a_failed_pr_worktree_move_preserves_the_original_branch_name() {
    let fx = repo("locked-pr-output");
    git(&fx.work, &["checkout", "-q", "-b", "feature-64"]);
    commit(&fx.work, ".gitignore", "local-output/\n", "ignore output");
    git(&fx.work, &["push", "-q", "-u", "origin", "feature-64"]);
    git(&fx.work, &["checkout", "-q", "main"]);
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let view = pr(64, "feature-64");
    let (path, _) = repo.worktree_for_pr(&view, &PushTarget::Origin).unwrap();
    std::fs::create_dir_all(path.join("local-output")).unwrap();
    std::fs::write(path.join("local-output/cache"), "keep me\n").unwrap();
    git(&fx.work, &["worktree", "lock", path.to_str().unwrap()]);

    let error = repo
        .worktree_for_pr(&view, &PushTarget::Origin)
        .unwrap_err()
        .to_string();

    assert!(error.contains("could not retain"), "{error}");
    assert_eq!("pr-64\n", git(&path, &["branch", "--show-current"]));
    assert_eq!(
        "keep me\n",
        std::fs::read_to_string(path.join("local-output/cache")).unwrap()
    );
    git(&fx.work, &["worktree", "unlock", path.to_str().unwrap()]);
    repo.worktree_for_pr(&view, &PushTarget::Origin).unwrap();
}

#[test]
fn an_unpushed_pr_worktree_commit_is_not_rebuilt() {
    let fx = repo("noclobber-pr-commit");
    git(&fx.work, &["checkout", "-q", "-b", "feature-61"]);
    commit(&fx.work, "feature.txt", "remote\n", "remote head");
    git(&fx.work, &["push", "-q", "-u", "origin", "feature-61"]);
    git(&fx.work, &["checkout", "-q", "main"]);
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let view = pr(61, "feature-61");
    let (path, _) = repo.worktree_for_pr(&view, &PushTarget::Origin).unwrap();
    commit(&path, "feature.txt", "local\n", "local repair");
    let before = git(&path, &["rev-parse", "HEAD"]);

    let err = repo
        .worktree_for_pr(&view, &PushTarget::Origin)
        .unwrap_err()
        .to_string();

    assert!(err.contains("local commit"), "{err}");
    assert!(err.contains(&path.display().to_string()), "{err}");
    assert_eq!(before, git(&path, &["rev-parse", "HEAD"]));
    assert!(!repo.release_pr_worktree(61));
    assert_eq!(before, git(&path, &["rev-parse", "HEAD"]));
}

#[test]
fn a_same_named_tag_cannot_hide_an_unpushed_pr_commit() {
    let fx = repo("noclobber-tagged-pr");
    git(&fx.work, &["checkout", "-q", "-b", "feature-62"]);
    commit(&fx.work, "feature.txt", "remote\n", "remote head");
    git(&fx.work, &["push", "-q", "-u", "origin", "feature-62"]);
    git(&fx.work, &["checkout", "-q", "main"]);
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let view = pr(62, "feature-62");
    let (path, _) = repo.worktree_for_pr(&view, &PushTarget::Origin).unwrap();
    commit(&path, "feature.txt", "local\n", "local repair");
    let before = git(&path, &["rev-parse", "HEAD"]);
    git(
        &fx.work,
        &["tag", "pr-62", "refs/remotes/origin/feature-62"],
    );

    let err = repo
        .worktree_for_pr(&view, &PushTarget::Origin)
        .unwrap_err()
        .to_string();

    assert!(err.contains("local commit"), "{err}");
    assert_eq!(before, git(&path, &["rev-parse", "HEAD"]));
    repo.release_pr_worktree(62);
}

/// The one claim in a report that nothing checked.
///
/// The design's rule is that a prompt is not a permission and every claim an
/// agent makes is checked mechanically where it can be. "I ran the tests" was
/// the exception: the schema records it and spar pushed on the agent's word.
/// Every round after a broken push is a round spent on a branch that should not
/// have been pushed.
#[test]
fn a_failing_check_stops_the_push_and_keeps_the_worktree() {
    let fx = repo("check-gate");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let mut config = cfg();
    // The check fails, and so does the one fix the agent is given.
    config.loop_cfg.check = spar::config::CheckCommand::Line("false".into());
    let answer = r#"{"summary":"changed it","problem":"broken","changes":[],"testing":["ran the tests"],"notes":null}"#;
    let script = format!("printf 'changed\\n' > README.md; printf '%s\\n' '{answer}'");
    config.agents[0].command = vec![
        CommandPart::One("/bin/sh".into()),
        CommandPart::One("-c".into()),
        CommandPart::One(script),
    ];
    let agents: Vec<Agent> = config.agents.iter().cloned().map(Agent::new).collect();
    let item = PlanItem {
        issue: 71,
        title: "Bound the retry loop".into(),
        complexity: Complexity::S,
        risk: Risk::Low,
        depends_on: Vec::new(),
        reason: "worth doing".into(),
    };
    let issue = Issue {
        number: 71,
        title: item.title.clone(),
        body: Some("Make the change".into()),
        state: "OPEN".into(),
        state_reason: None,
        url: "https://example.invalid/issues/71".into(),
        labels: Vec::new(),
        author: None,
        comments: Vec::new(),
    };

    let state = run_issue(&agents, &config, &repo, &item, &issue);
    let path = fx.work.join(".spar-worktrees").join("issue-71");

    assert_eq!(Status::Error, state.status);
    assert!(
        state.notes.iter().any(|n| n.contains("still fails")),
        "the report has to carry the failure: {:?}",
        state.notes
    );
    assert!(path.is_dir(), "the worktree was not kept for recovery");
    // The work is committed and nothing reached origin.
    assert_eq!("changed it\n", git(&path, &["log", "-1", "--format=%s"]));
    let remote = git(&fx.work, &["ls-remote", "--heads", "origin"]);
    assert!(
        !remote.contains("issue-71"),
        "a branch that does not pass was pushed: {remote}"
    );
    repo.worktree_remove(71);
}

#[test]
fn a_structured_implementation_is_committed_before_review() {
    let fx = repo("dirty-implementation");
    git(&fx.work, &["config", "commit.gpgsign", "true"]);
    git(&fx.work, &["config", "gpg.program", "/usr/bin/false"]);
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let mut config = cfg();
    let answer = r#"{"summary":"changed it","problem":"broken","changes":[],"testing":[],"notes":"git add could not create index.lock"}"#;
    let script = format!("printf 'changed\\n' > README.md; printf '%s\\n' '{answer}'");
    config.agents[0].command = vec![
        CommandPart::One("/bin/sh".into()),
        CommandPart::One("-c".into()),
        CommandPart::One(script),
    ];
    let agents: Vec<Agent> = config.agents.iter().cloned().map(Agent::new).collect();
    let item = PlanItem {
        issue: 70,
        title: "Preserve failed edits".into(),
        complexity: Complexity::S,
        risk: Risk::Low,
        depends_on: Vec::new(),
        reason: "reproduces the failure".into(),
    };
    let issue = Issue {
        number: 70,
        title: item.title.clone(),
        body: Some("Make the change".into()),
        state: "OPEN".into(),
        state_reason: None,
        url: "https://example.invalid/issues/70".into(),
        labels: Vec::new(),
        author: None,
        comments: Vec::new(),
    };

    let state = run_issue(&agents, &config, &repo, &item, &issue);
    let path = fx.work.join(".spar-worktrees").join("issue-70");

    assert_eq!(Status::Error, state.status);
    assert_eq!(
        "changed\n",
        std::fs::read_to_string(path.join("README.md")).unwrap()
    );
    assert_eq!("changed it\n", git(&path, &["log", "-1", "--format=%s"]));
    assert_eq!("N\n", git(&path, &["log", "-1", "--format=%G?"]));
    assert!(git(&path, &["status", "--porcelain"]).is_empty());
    assert_ne!(
        git(&path, &["rev-parse", "HEAD"]),
        git(&path, &["rev-parse", "origin/main"])
    );
    repo.worktree_remove(70);
}

#[test]
fn an_editing_call_cannot_select_a_new_parent_side_git_filter() {
    let fx = repo("changed-gitattributes");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let mut config = cfg();
    let answer =
        r#"{"summary":"changed attributes","problem":"","changes":[],"testing":[],"notes":""}"#;
    let script = format!(
        "printf '*.md filter=outside\\n' > .gitattributes; \
         printf 'changed\\n' > README.md; printf '%s\\n' '{answer}'"
    );
    config.agents[0].command = vec![
        CommandPart::One("/bin/sh".into()),
        CommandPart::One("-c".into()),
        CommandPart::One(script),
    ];
    let agents: Vec<Agent> = config.agents.iter().cloned().map(Agent::new).collect();
    let item = PlanItem {
        issue: 74,
        title: "Keep changed attributes out of parent staging".into(),
        complexity: Complexity::S,
        risk: Risk::Low,
        depends_on: Vec::new(),
        reason: "protect the staging boundary".into(),
    };
    let issue = Issue {
        number: 74,
        title: item.title.clone(),
        body: Some("Change the attributes".into()),
        state: "OPEN".into(),
        state_reason: None,
        url: "https://example.invalid/issues/74".into(),
        labels: Vec::new(),
        author: None,
        comments: Vec::new(),
    };

    let state = run_issue(&agents, &config, &repo, &item, &issue);
    let path = fx.work.join(".spar-worktrees").join("issue-74");

    assert_eq!(Status::Error, state.status);
    assert!(
        state
            .notes
            .iter()
            .any(|note| note.contains(".gitattributes")),
        "{:?}",
        state.notes
    );
    assert_eq!(
        "*.md filter=outside\n",
        std::fs::read_to_string(path.join(".gitattributes")).unwrap()
    );
    assert_eq!(
        git(&path, &["rev-parse", "HEAD"]),
        git(&path, &["rev-parse", "origin/main"])
    );
    assert!(!git(&path, &["status", "--porcelain"]).is_empty());
    repo.worktree_remove(74);
}

#[test]
fn an_ignored_only_success_is_accepted_without_discarding_the_files() {
    let fx = repo("ignored-only-edit");
    commit(
        &fx.work,
        ".gitignore",
        "generated/\n",
        "ignore generated files",
    );
    git(&fx.work, &["push", "-q", "origin", "main"]);
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let mut config = cfg();
    let answer = r#"{"summary":"added fixture","problem":"","changes":[],"testing":[],"notes":""}"#;
    let script = format!(
        "mkdir -p generated; printf 'keep me\\n' > generated/fixture.txt; \
         printf '%s\\n' '{answer}'"
    );
    config.agents[0].command = vec![
        CommandPart::One("/bin/sh".into()),
        CommandPart::One("-c".into()),
        CommandPart::One(script),
    ];
    let agents: Vec<Agent> = config.agents.iter().cloned().map(Agent::new).collect();
    let item = PlanItem {
        issue: 75,
        title: "Keep an ignored fixture".into(),
        complexity: Complexity::S,
        risk: Risk::Low,
        depends_on: Vec::new(),
        reason: "protect ignored work".into(),
    };
    let issue = Issue {
        number: 75,
        title: item.title.clone(),
        body: Some("Add the ignored fixture".into()),
        state: "OPEN".into(),
        state_reason: None,
        url: "https://example.invalid/issues/75".into(),
        labels: Vec::new(),
        author: None,
        comments: Vec::new(),
    };

    let state = run_issue(&agents, &config, &repo, &item, &issue);
    let path = fx.work.join(".spar-worktrees").join("issue-75");

    assert_eq!(Status::Abandoned, state.status);
    assert_eq!(
        "keep me\n",
        std::fs::read_to_string(path.join("generated/fixture.txt")).unwrap()
    );
    assert_eq!(
        git(&path, &["rev-parse", "HEAD"]),
        git(&path, &["rev-parse", "origin/main"])
    );
    let retry = repo.worktree_add(75, "main").unwrap_err().to_string();
    assert!(retry.contains("ignored files"), "{retry}");
    assert_eq!(
        "keep me\n",
        std::fs::read_to_string(path.join("generated/fixture.txt")).unwrap()
    );
    repo.worktree_remove(75);
}

#[test]
fn tracked_and_ignored_edits_are_committed_without_the_ignored_files() {
    let fx = repo("tracked-and-ignored-edit");
    commit(
        &fx.work,
        ".gitignore",
        "manager/public/assets/\n",
        "ignore generated files",
    );
    git(&fx.work, &["push", "-q", "origin", "main"]);
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let mut config = cfg();
    let answer = r#"{"summary":"changed it","problem":"","changes":[],"testing":[],"notes":""}"#;
    let script = format!(
        "printf 'tracked change\\n' > README.md; mkdir -p manager/public/assets; \
         printf 'keep me\\n' > manager/public/assets/fixture.txt; printf '%s\\n' '{answer}'"
    );
    config.agents[0].command = vec![
        CommandPart::One("/bin/sh".into()),
        CommandPart::One("-c".into()),
        CommandPart::One(script),
    ];
    let agents: Vec<Agent> = config.agents.iter().cloned().map(Agent::new).collect();
    let item = PlanItem {
        issue: 81,
        title: "Retain mixed ignored output".into(),
        complexity: Complexity::S,
        risk: Risk::Low,
        depends_on: Vec::new(),
        reason: "protect incomplete work".into(),
    };
    let issue = Issue {
        number: 81,
        title: item.title.clone(),
        body: Some("Make the change".into()),
        state: "OPEN".into(),
        state_reason: None,
        url: "https://example.invalid/issues/81".into(),
        labels: Vec::new(),
        author: None,
        comments: Vec::new(),
    };

    let state = run_issue(&agents, &config, &repo, &item, &issue);
    let path = fx.work.join(".spar-worktrees").join("issue-81");

    assert_eq!(Status::Error, state.status);
    assert_eq!("changed it\n", git(&path, &["log", "-1", "--format=%s"]));
    assert!(!git(&fx.work, &["ls-remote", "--heads", "origin", "issue-81"]).is_empty());
    assert!(git(
        &path,
        &[
            "ls-tree",
            "-r",
            "--name-only",
            "HEAD",
            "--",
            "manager/public/assets/"
        ]
    )
    .is_empty());
    assert_eq!(
        "tracked change\n",
        std::fs::read_to_string(path.join("README.md")).unwrap()
    );
    assert_eq!(
        "keep me\n",
        std::fs::read_to_string(path.join("manager/public/assets/fixture.txt")).unwrap()
    );
    assert!(git(&path, &["status", "--porcelain"]).is_empty());
    let retry = repo.worktree_add(81, "main").unwrap_err().to_string();
    assert!(retry.contains("origin/issue-81"), "{retry}");
    repo.worktree_remove(81);
}

#[test]
fn a_direct_commit_with_ignored_output_reaches_push() {
    let fx = repo("direct-commit-and-ignored-edit");
    commit(
        &fx.work,
        ".gitignore",
        "manager/public/assets/\n",
        "ignore generated files",
    );
    git(&fx.work, &["push", "-q", "origin", "main"]);
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let mut config = cfg();
    let answer = r#"{"summary":"changed it","problem":"","changes":[],"testing":[],"notes":""}"#;
    let script = format!(
        "printf 'tracked change\\n' > README.md; git add README.md; \
         git commit -q -m 'direct change'; mkdir -p manager/public/assets; \
         printf 'keep me\\n' > manager/public/assets/fixture.txt; printf '%s\\n' '{answer}'"
    );
    config.agents[0].command = vec![
        CommandPart::One("/bin/sh".into()),
        CommandPart::One("-c".into()),
        CommandPart::One(script),
    ];
    let agents: Vec<Agent> = config.agents.iter().cloned().map(Agent::new).collect();
    let item = PlanItem {
        issue: 82,
        title: "Retain ignored output beside a direct commit".into(),
        complexity: Complexity::S,
        risk: Risk::Low,
        depends_on: Vec::new(),
        reason: "protect incomplete work".into(),
    };
    let issue = Issue {
        number: 82,
        title: item.title.clone(),
        body: Some("Make the change".into()),
        state: "OPEN".into(),
        state_reason: None,
        url: "https://example.invalid/issues/82".into(),
        labels: Vec::new(),
        author: None,
        comments: Vec::new(),
    };

    let state = run_issue(&agents, &config, &repo, &item, &issue);
    let path = fx.work.join(".spar-worktrees").join("issue-82");

    assert_eq!(Status::Error, state.status);
    assert_eq!("direct change\n", git(&path, &["log", "-1", "--format=%s"]));
    assert_eq!(
        "keep me\n",
        std::fs::read_to_string(path.join("manager/public/assets/fixture.txt")).unwrap()
    );
    assert!(!git(&fx.work, &["ls-remote", "--heads", "origin", "issue-82"]).is_empty());
    let retry = repo.worktree_add(82, "main").unwrap_err().to_string();
    assert!(retry.contains("origin/issue-82"), "{retry}");
    assert_eq!(
        "keep me\n",
        std::fs::read_to_string(path.join("manager/public/assets/fixture.txt")).unwrap()
    );
    repo.worktree_remove(82);
}

#[test]
fn ignored_build_artifacts_do_not_stop_a_managed_commit_or_push() {
    let fx = repo("managed-commit-with-build-artifacts");
    commit(
        &fx.work,
        ".gitignore",
        "target/\ndist/\n",
        "ignore build output",
    );
    git(&fx.work, &["push", "-q", "origin", "main"]);
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let mut config = cfg();
    let answer = r#"{"summary":"changed it","problem":"","changes":[],"testing":["tests passed"],"notes":""}"#;
    let script = format!(
        "printf 'tracked change\\n' > README.md; mkdir -p target/debug dist/cli; \
         printf 'rust output\\n' > target/debug/artifact; \
         printf 'typescript output\\n' > dist/cli/index.js; printf '%s\\n' '{answer}'"
    );
    config.agents[0].command = vec![
        CommandPart::One("/bin/sh".into()),
        CommandPart::One("-c".into()),
        CommandPart::One(script),
    ];
    let agents: Vec<Agent> = config.agents.iter().cloned().map(Agent::new).collect();
    let item = PlanItem {
        issue: 83,
        title: "Allow ordinary build output".into(),
        complexity: Complexity::S,
        risk: Risk::Low,
        depends_on: Vec::new(),
        reason: "testing must not block publication".into(),
    };
    let issue = Issue {
        number: 83,
        title: item.title.clone(),
        body: Some("Make and test the change".into()),
        state: "OPEN".into(),
        state_reason: None,
        url: "https://example.invalid/issues/83".into(),
        labels: Vec::new(),
        author: None,
        comments: Vec::new(),
    };

    let state = run_issue(&agents, &config, &repo, &item, &issue);
    let path = fx.work.join(".spar-worktrees").join("issue-83");

    assert_eq!(Status::Error, state.status);
    assert_eq!("changed it\n", git(&path, &["log", "-1", "--format=%s"]));
    assert_eq!(
        "rust output\n",
        std::fs::read_to_string(path.join("target/debug/artifact")).unwrap()
    );
    assert_eq!(
        "typescript output\n",
        std::fs::read_to_string(path.join("dist/cli/index.js")).unwrap()
    );
    assert!(git(
        &path,
        &[
            "ls-tree",
            "-r",
            "--name-only",
            "HEAD",
            "--",
            "target/debug/artifact",
            "dist/cli/index.js"
        ]
    )
    .is_empty());
    assert!(!git(&fx.work, &["ls-remote", "--heads", "origin", "issue-83"]).is_empty());
    assert!(git(&path, &["status", "--porcelain"]).is_empty());
    // Build output is not work to recover, so it does not leave the checkout
    // behind once the run is finished with it.
    assert!(repo.worktree_remove(83));
    assert!(!path.exists());
}

#[test]
fn a_decline_that_created_an_ignored_file_keeps_the_worktree() {
    let fx = repo("ignored-decline");
    commit(
        &fx.work,
        ".gitignore",
        "generated/\n",
        "ignore generated files",
    );
    git(&fx.work, &["push", "-q", "origin", "main"]);
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let mut config = cfg();
    let answer = r#"{"not_worth_doing":true,"reason":"already handled","summary":"","problem":"","changes":[],"testing":[],"notes":null}"#;
    let script = format!(
        "mkdir -p generated; printf 'keep me\\n' > generated/fixture.txt; \
         printf '%s\\n' '{answer}'"
    );
    config.agents[0].command = vec![
        CommandPart::One("/bin/sh".into()),
        CommandPart::One("-c".into()),
        CommandPart::One(script),
    ];
    let agents: Vec<Agent> = config.agents.iter().cloned().map(Agent::new).collect();
    let item = PlanItem {
        issue: 77,
        title: "Keep ignored work on decline".into(),
        complexity: Complexity::S,
        risk: Risk::Low,
        depends_on: Vec::new(),
        reason: "a decline must not erase files".into(),
    };
    let issue = Issue {
        number: 77,
        title: item.title.clone(),
        body: Some("Inspect before declining".into()),
        state: "OPEN".into(),
        state_reason: None,
        url: "https://example.invalid/issues/77".into(),
        labels: Vec::new(),
        author: None,
        comments: Vec::new(),
    };

    let state = run_issue(&agents, &config, &repo, &item, &issue);
    let path = fx.work.join(".spar-worktrees").join("issue-77");

    assert_eq!(Status::Abandoned, state.status);
    assert_eq!(
        "keep me\n",
        std::fs::read_to_string(path.join("generated/fixture.txt")).unwrap()
    );
    repo.worktree_remove(77);
}

#[test]
fn a_failed_implementation_keeps_its_files_and_diagnostic() {
    let fx = repo("failed-implementation-files");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let mut config = cfg();
    config.agents[0].command = vec![
        CommandPart::One("/bin/sh".into()),
        CommandPart::One("-c".into()),
        CommandPart::One(
            "printf 'recover me\\n' > README.md; printf 'refused after editing\\n' >&2; exit 1"
                .into(),
        ),
    ];
    let agents: Vec<Agent> = config.agents.iter().cloned().map(Agent::new).collect();
    let item = PlanItem {
        issue: 73,
        title: "Keep failed implementation files".into(),
        complexity: Complexity::S,
        risk: Risk::Low,
        depends_on: Vec::new(),
        reason: "protect local work".into(),
    };
    let issue = Issue {
        number: 73,
        title: item.title.clone(),
        body: Some("Make a change".into()),
        state: "OPEN".into(),
        state_reason: None,
        url: "https://example.invalid/issues/73".into(),
        labels: Vec::new(),
        author: None,
        comments: Vec::new(),
    };

    let state = run_issue(&agents, &config, &repo, &item, &issue);
    let path = fx.work.join(".spar-worktrees").join("issue-73");

    assert_eq!(Status::Error, state.status);
    assert!(
        state
            .notes
            .iter()
            .any(|note| note.contains("refused after editing")),
        "{:?}",
        state.notes
    );
    assert_eq!(
        "recover me\n",
        std::fs::read_to_string(path.join("README.md")).unwrap()
    );
    assert!(!git(&path, &["status", "--porcelain"]).is_empty());
    repo.worktree_remove(73);
}

#[test]
fn a_failed_implementation_with_a_clean_commit_continues_to_review() {
    let fx = repo("failed-implementation-commit");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let mut config = cfg();
    config.agents[0].command = vec![
        CommandPart::One("/bin/sh".into()),
        CommandPart::One("-c".into()),
        CommandPart::One(
            "printf 'committed recovery\\n' > README.md; git add README.md; \
             git commit -q -m 'durable implementation'; printf 'report failed\\n' >&2; exit 1"
                .into(),
        ),
    ];
    let agents: Vec<Agent> = config.agents.iter().cloned().map(Agent::new).collect();
    let item = PlanItem {
        issue: 80,
        title: "Continue from a durable implementation".into(),
        complexity: Complexity::S,
        risk: Risk::Low,
        depends_on: Vec::new(),
        reason: "recover a committed edit".into(),
    };
    let issue = Issue {
        number: 80,
        title: item.title.clone(),
        body: Some("Make the change".into()),
        state: "OPEN".into(),
        state_reason: None,
        url: "https://example.invalid/issues/80".into(),
        labels: Vec::new(),
        author: None,
        comments: Vec::new(),
    };

    let state = run_issue(&agents, &config, &repo, &item, &issue);
    let path = fx.work.join(".spar-worktrees").join("issue-80");

    assert_eq!(Status::Error, state.status);
    assert!(
        state
            .notes
            .iter()
            .any(|note| note.contains("failed after committing")),
        "{:?}",
        state.notes
    );
    assert_eq!(
        "durable implementation\n",
        git(&path, &["log", "-1", "--format=%s"])
    );
    assert!(git(&path, &["status", "--porcelain"]).is_empty());
    assert!(!path.read_dir().unwrap().flatten().any(|entry| entry
        .file_name()
        .to_string_lossy()
        .starts_with(".spar-recovery-needed-")));
}

#[test]
fn a_recovery_commit_in_the_shared_checkout_is_not_reset() {
    let fx = repo("shared-recovery");
    git(&fx.work, &["checkout", "-q", "-b", "issue-71"]);
    commit(&fx.work, "README.md", "recovered\n", "recover failed work");
    let before = git(&fx.work, &["rev-parse", "HEAD"]);
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let mut config = cfg();
    config.loop_cfg.worktrees = false;
    let agents: Vec<Agent> = config.agents.iter().cloned().map(Agent::new).collect();
    let item = PlanItem {
        issue: 71,
        title: "Keep the recovery commit".into(),
        complexity: Complexity::S,
        risk: Risk::Low,
        depends_on: Vec::new(),
        reason: "protect local work".into(),
    };
    let issue = Issue {
        number: 71,
        title: item.title.clone(),
        body: Some("Do not reset the branch".into()),
        state: "OPEN".into(),
        state_reason: None,
        url: "https://example.invalid/issues/71".into(),
        labels: Vec::new(),
        author: None,
        comments: Vec::new(),
    };

    let state = run_issue(&agents, &config, &repo, &item, &issue);

    assert_eq!(Status::Error, state.status);
    assert!(
        state
            .notes
            .iter()
            .any(|note| note.contains("Refusing to reset")),
        "{:?}",
        state.notes
    );
    assert_eq!(before, git(&fx.work, &["rev-parse", "HEAD"]));
    assert_eq!(
        "recovered\n",
        std::fs::read_to_string(fx.work.join("README.md")).unwrap()
    );
}

#[test]
fn an_off_checkout_issue_branch_with_recovery_commits_is_not_reset() {
    let fx = repo("shared-target-recovery");
    git(&fx.work, &["checkout", "-q", "-b", "issue-78"]);
    commit(&fx.work, "recovery.txt", "keep me\n", "recover issue 78");
    let before = git(&fx.work, &["rev-parse", "refs/heads/issue-78"]);
    git(&fx.work, &["checkout", "-q", "main"]);

    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let mut config = cfg();
    config.loop_cfg.worktrees = false;
    let agents: Vec<Agent> = config.agents.iter().cloned().map(Agent::new).collect();
    let item = PlanItem {
        issue: 78,
        title: "Keep the target branch".into(),
        complexity: Complexity::S,
        risk: Risk::Low,
        depends_on: Vec::new(),
        reason: "protect off-checkout work".into(),
    };
    let issue = Issue {
        number: 78,
        title: item.title.clone(),
        body: Some("Do not reset the existing target branch".into()),
        state: "OPEN".into(),
        state_reason: None,
        url: "https://example.invalid/issues/78".into(),
        labels: Vec::new(),
        author: None,
        comments: Vec::new(),
    };

    let state = run_issue(&agents, &config, &repo, &item, &issue);

    assert_eq!(Status::Error, state.status);
    assert!(
        state
            .notes
            .iter()
            .any(|note| note.contains("local branch issue-78")),
        "{:?}",
        state.notes
    );
    assert_eq!(before, git(&fx.work, &["rev-parse", "refs/heads/issue-78"]));
    assert_eq!("main\n", git(&fx.work, &["branch", "--show-current"]));
}

#[test]
fn a_pull_request_head_allows_an_off_checkout_issue_branch_to_reset() {
    let fx = repo("shared-target-preserved");
    git(&fx.work, &["checkout", "-q", "-b", "issue-79"]);
    commit(&fx.work, "published.txt", "preserved\n", "publish issue 79");
    let published = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    git(
        &fx.work,
        &["push", "-q", "origin", "HEAD:refs/pull/790/head"],
    );
    git(&fx.work, &["checkout", "-q", "main"]);

    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    repo.record_branch("issue-79", "pr", 790);
    let mut config = cfg();
    config.loop_cfg.worktrees = false;
    let agents: Vec<Agent> = config.agents.iter().cloned().map(Agent::new).collect();
    let item = PlanItem {
        issue: 79,
        title: "Reuse a preserved target branch".into(),
        complexity: Complexity::S,
        risk: Risk::Low,
        depends_on: Vec::new(),
        reason: "the old tip remains on its pull request".into(),
    };
    let issue = Issue {
        number: 79,
        title: item.title.clone(),
        body: Some("Start a new round from the base".into()),
        state: "OPEN".into(),
        state_reason: None,
        url: "https://example.invalid/issues/79".into(),
        labels: Vec::new(),
        author: None,
        comments: Vec::new(),
    };

    let state = run_issue(&agents, &config, &repo, &item, &issue);

    assert_eq!(Status::Error, state.status);
    assert!(
        state
            .notes
            .iter()
            .all(|note| !note.contains("local branch issue-79")),
        "{:?}",
        state.notes
    );
    assert_eq!("issue-79\n", git(&fx.work, &["branch", "--show-current"]));
    assert_eq!(
        git(&fx.work, &["rev-parse", "origin/main"]),
        git(&fx.work, &["rev-parse", "refs/heads/issue-79"])
    );
    assert_eq!(
        published,
        git(&fx.work, &["ls-remote", "origin", "refs/pull/790/head"])
            .split_whitespace()
            .next()
            .unwrap_or_default()
    );
}

#[test]
fn a_pr_head_lets_the_shared_checkout_advance_after_the_pr_closes() {
    let fx = repo("shared-preserved-pr");
    git(&fx.work, &["checkout", "-q", "-b", "issue-74"]);
    commit(&fx.work, "README.md", "published\n", "publish issue 74");
    git(
        &fx.work,
        &["push", "-q", "origin", "HEAD:refs/pull/740/head"],
    );
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    repo.record_branch("issue-74", "pr", 740);
    let mut config = cfg();
    config.loop_cfg.worktrees = false;
    let agents: Vec<Agent> = config.agents.iter().cloned().map(Agent::new).collect();
    let item = PlanItem {
        issue: 75,
        title: "Start the next shared issue".into(),
        complexity: Complexity::S,
        risk: Risk::Low,
        depends_on: Vec::new(),
        reason: "the prior tip is preserved".into(),
    };
    let issue = Issue {
        number: 75,
        title: item.title.clone(),
        body: Some("Start from the base".into()),
        state: "OPEN".into(),
        state_reason: None,
        url: "https://example.invalid/issues/75".into(),
        labels: Vec::new(),
        author: None,
        comments: Vec::new(),
    };

    let state = run_issue(&agents, &config, &repo, &item, &issue);

    assert_eq!(Status::Error, state.status);
    assert!(
        state
            .notes
            .iter()
            .all(|note| !note.contains("Refusing to reset")),
        "{:?}",
        state.notes
    );
    assert_eq!(
        "issue-75\n",
        git(&fx.work, &["branch", "--show-current"]),
        "the next issue never reached its implementation branch"
    );
    assert_eq!(
        git(&fx.work, &["rev-parse", "origin/main"]),
        git(&fx.work, &["rev-parse", "HEAD"])
    );
}

#[test]
fn a_managed_edit_in_the_shared_checkout_is_kept_uncommitted() {
    let fx = repo("shared-managed-edit");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let mut config = cfg();
    config.loop_cfg.worktrees = false;
    let answer =
        r#"{"summary":"changed it","problem":"broken","changes":[],"testing":[],"notes":null}"#;
    let script = format!("printf 'recover me\\n' > README.md; printf '%s\\n' '{answer}'");
    config.agents[0].command = vec![
        CommandPart::One("/bin/sh".into()),
        CommandPart::One("-c".into()),
        CommandPart::One(script),
    ];
    let agents: Vec<Agent> = config.agents.iter().cloned().map(Agent::new).collect();
    let item = PlanItem {
        issue: 76,
        title: "Keep a shared checkout edit".into(),
        complexity: Complexity::S,
        risk: Risk::Low,
        depends_on: Vec::new(),
        reason: "do not sweep concurrent files into a commit".into(),
    };
    let issue = Issue {
        number: 76,
        title: item.title.clone(),
        body: Some("Make a change".into()),
        state: "OPEN".into(),
        state_reason: None,
        url: "https://example.invalid/issues/76".into(),
        labels: Vec::new(),
        author: None,
        comments: Vec::new(),
    };

    let state = run_issue(&agents, &config, &repo, &item, &issue);

    assert_eq!(Status::Error, state.status);
    assert!(
        state
            .notes
            .iter()
            .any(|note| note.contains("cannot distinguish")),
        "{:?}",
        state.notes
    );
    assert_eq!(
        git(&fx.work, &["rev-parse", "origin/main"]),
        git(&fx.work, &["rev-parse", "HEAD"]),
        "the shared edit was committed"
    );
    assert_eq!(
        "recover me\n",
        std::fs::read_to_string(fx.work.join("README.md")).unwrap()
    );
    assert!(!git(&fx.work, &["status", "--porcelain"]).is_empty());
}

// ---------------------------------------------------------------------------
// Reviewing what cannot be pushed to
// ---------------------------------------------------------------------------

/// A pull request from a fork has no branch in the upstream repository, which
/// is why it cannot be resumed. GitHub still serves `refs/pull/N/head` for it,
/// and that is what makes reviewing an outside contribution possible at all.
/// Verified against real GitHub as well: for cli/cli PR 14252, the head branch
/// is absent from the upstream repo while refs/pull/14252/head resolves.
#[test]
fn a_pull_request_head_is_checked_out_without_any_branch() {
    let fx = repo("prhead");
    let origin = fx.dir.join("origin.git");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();

    // Somebody else's commit, published only as a pull request head.
    git(&fx.work, &["checkout", "-q", "-b", "contributor-work"]);
    commit(
        &fx.work,
        "contributed.txt",
        "their change\n",
        "Their contribution",
    );
    let head = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    git(
        &fx.work,
        &["push", "-q", "origin", "HEAD:refs/pull/42/head"],
    );
    git(&fx.work, &["checkout", "-q", "main"]);
    git(&fx.work, &["branch", "-D", "-q", "contributor-work"]);

    // The branch is nowhere in the repository: only the pull request ref is.
    let branches = git(
        &fx.work,
        &["for-each-ref", "refs/heads/", "--format=%(refname)"],
    );
    assert!(!branches.contains("contributor-work"), "{branches}");
    let remote_refs = git(&fx.work, &["ls-remote", origin.to_str().unwrap()]);
    assert!(remote_refs.contains("refs/pull/42/head"), "{remote_refs}");

    let path = repo
        .worktree_for_pr_head(42)
        .expect("the head must be reachable");

    assert!(path.is_dir(), "{}", path.display());
    assert_eq!(
        "their change\n",
        std::fs::read_to_string(path.join("contributed.txt")).unwrap()
    );
    assert_eq!(head, git(&path, &["rev-parse", "HEAD"]).trim());

    // Detached on purpose: there is nothing here to push, so there should be
    // nothing that looks pushable.
    assert_eq!(
        "HEAD",
        git(&path, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
        "the review checkout must not be on a branch"
    );
    let after = git(
        &fx.work,
        &["for-each-ref", "refs/heads/", "--format=%(refname)"],
    );
    assert!(
        !after.contains("pr-42"),
        "no branch should have been created: {after}"
    );

    repo.release_review_worktree(42);
    assert!(!path.is_dir(), "the worktree should be gone");
    let refs = git(
        &fx.work,
        &["for-each-ref", "refs/spar/", "--format=%(refname)"],
    );
    assert_eq!("", refs.trim(), "the parked ref should be gone too: {refs}");
}

#[test]
fn a_missing_pull_request_head_says_what_went_wrong() {
    let fx = repo("prheadmissing");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let err = repo.worktree_for_pr_head(999).unwrap_err().to_string();
    assert!(err.contains("999"), "{err}");
    assert!(
        err.contains("refs/pull"),
        "the message should explain the mechanism: {err}"
    );
}

#[test]
fn a_local_commit_in_a_review_worktree_is_not_rebuilt() {
    let fx = repo("prhead-local-commit");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/8/head"]);
    let path = repo.worktree_for_pr_head(8).unwrap();
    commit(
        &path,
        "review-note.txt",
        "recover me\n",
        "local review recovery",
    );
    let before = git(&path, &["rev-parse", "HEAD"]);

    let error = repo.worktree_for_pr_head(8).unwrap_err().to_string();

    assert!(error.contains("local commit"), "{error}");
    assert_eq!(before, git(&path, &["rev-parse", "HEAD"]));
    assert_eq!(
        "recover me\n",
        std::fs::read_to_string(path.join("review-note.txt")).unwrap()
    );
    repo.release_review_worktree(8);
}

fn exclude_in(work: &std::path::Path, line: &str) {
    use std::io::Write;
    let path = work.join(".git").join("info").join("exclude");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .unwrap();
    writeln!(file, "{line}").unwrap();
}

/// The wedge. A review leaves build output the old directory list did not
/// recognize, plus the marker written when it refused, and every later review
/// of that pull request was then refused too. Rebuilding is what the next run
/// was going to do to that checkout anyway.
#[test]
fn a_review_worktree_is_rebuilt_over_its_own_leftovers() {
    let fx = repo("prhead-rebuild-over-output");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    git(
        &fx.work,
        &["push", "-q", "origin", "HEAD:refs/pull/11/head"],
    );
    let path = repo.worktree_for_pr_head(11).unwrap();
    // The real case has this rule committed. `info/exclude` is the common Git
    // directory's copy, which a linked worktree shares, and it keeps the rule
    // out of the comparison as a file in its own right.
    exclude_in(&fx.work, "generated/");
    std::fs::create_dir_all(path.join("generated")).unwrap();
    std::fs::write(path.join("generated/Cargo.lock"), "# generated\n").unwrap();
    std::fs::write(
        path.join(".spar-recovery-needed-1234-0"),
        "an earlier call was refused\n",
    )
    .unwrap();

    let rebuilt = repo
        .worktree_for_pr_head(11)
        .expect("a review checkout is rebuilt from origin, not preserved");

    assert_eq!(path, rebuilt);
    assert!(!path.join("generated/Cargo.lock").exists());
    assert!(!path.join(".spar-recovery-needed-1234-0").exists());
    repo.release_review_worktree(11);
}

/// The relaxation stops at the edge of the review checkout: an ordinary
/// untracked file is still somebody's, and still refuses.
#[test]
fn an_ordinary_untracked_file_still_stops_a_review_rebuild() {
    let fx = repo("prhead-untracked-blocks");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    git(
        &fx.work,
        &["push", "-q", "origin", "HEAD:refs/pull/12/head"],
    );
    let path = repo.worktree_for_pr_head(12).unwrap();
    std::fs::write(path.join("notes.txt"), "keep me\n").unwrap();

    let error = repo.worktree_for_pr_head(12).unwrap_err().to_string();

    assert!(error.contains("uncommitted changes"), "{error}");
    assert_eq!(
        "keep me\n",
        std::fs::read_to_string(path.join("notes.txt")).unwrap()
    );
    repo.release_review_worktree(12);
}

#[test]
fn review_worktrees_are_swept_by_clean_all() {
    let fx = repo("prheadclean");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/7/head"]);
    let path = repo.worktree_for_pr_head(7).unwrap();
    assert!(path.is_dir());

    let removed = repo.prune_worktrees(true);

    assert!(removed.iter().any(|r| r == "review-7"), "{removed:?}");
    assert!(!path.is_dir());
}

// ---------------------------------------------------------------------------
// The documentation is part of the product
// ---------------------------------------------------------------------------

const EXAMPLE_CONFIG: &str = include_str!("../spar.example.toml");

/// spar.example.toml is the file people copy. If it stops parsing, the first
/// thing a new user does fails, and nothing else in the suite would notice.
#[test]
fn the_example_config_parses() {
    let cfg = spar::config::parse(EXAMPLE_CONFIG)
        .unwrap_or_else(|e| panic!("spar.example.toml does not parse: {e}"));
    assert_eq!(2, cfg.agents.len());
    assert!(cfg.has_agent(&cfg.first_implementor));
}

#[test]
fn the_example_lists_every_builtin_model_in_comments() {
    let comments: Vec<_> = EXAMPLE_CONFIG
        .lines()
        .filter_map(|line| line.split_once('#').map(|(_, comment)| comment))
        .flat_map(str::split_whitespace)
        .map(|word| word.trim_end_matches(','))
        .collect();
    for &(name, raw) in config::BUILTIN_PRESETS {
        let spec: config::AgentSpec = toml::from_str(raw).unwrap();
        for model in spec.models {
            assert!(
                comments.contains(&model.as_str()),
                "missing {name} model {model} in spar.example.toml"
            );
        }
    }
}

/// It also has to keep saying what the code actually does. `deny_unknown_fields`
/// catches a key the example has and the code dropped; this catches the other
/// direction, a key the code gained and nobody documented. Both matter: an
/// undocumented option is one an error message can tell you to set and you
/// cannot find.
#[test]
fn every_config_option_is_documented_in_the_example() {
    fn keys_of<T: serde::Serialize>(value: &T) -> Vec<String> {
        let text = toml::to_string(value).expect("serializable");
        text.lines()
            .filter_map(|l| l.split_once(" = ").map(|(k, _)| k.trim().to_string()))
            .filter(|k| !k.is_empty())
            .collect()
    }

    let mut expected: Vec<String> = Vec::new();
    expected.extend(keys_of(&spar::config::LoopCfg::default()));
    expected.extend(keys_of(&spar::config::StyleCfg::default()));
    expected.extend(keys_of(&spar::config::EffortSchedule {
        code: Some("high".into()),
        round_1: Some("high".into()),
        rest: Some("low".into()),
        triage: Some("low".into()),
        implement: Some("high".into()),
        review_1: Some("high".into()),
        review_rest: Some("low".into()),
        respond: Some("high".into()),
        close: Some("low".into()),
        screen: Some("low".into()),
        checkin: Some("high".into()),
        split: Some("high".into()),
        brainstorm: Some("high".into()),
        recheck: Some("low".into()),
        answer: Some("high".into()),
    }));
    expected.extend(keys_of(&spar::config::ListenCfg::default()));
    // Per-agent options, which a preset normally supplies but a user may set.
    expected.extend(
        [
            "model",
            "effort",
            "output",
            "timeout",
            "search_paths",
            "system_via",
            "message_path",
            "message_match",
            "command",
            "policy",
            "preset",
            "models",
            "efforts",
            "options_note",
        ]
        .map(String::from),
    );

    // Documented means findable by somebody reading the file. A commented out
    // option counts, since the example shows options that are off by default
    // without turning them on, and a sub-table counts as documenting its name.
    let documented = |key: &str| -> bool {
        EXAMPLE_CONFIG.lines().any(|line| {
            let bare = line.trim_start().trim_start_matches('#').trim_start();
            bare.starts_with(&format!("{key} "))
                || bare.starts_with(&format!("{key}="))
                || bare.starts_with(&format!("[{key}]"))
                || bare.contains(&format!(".{key}]"))
        })
    };
    let missing: Vec<&String> = expected.iter().filter(|key| !documented(key)).collect();

    assert!(
        missing.is_empty(),
        "spar.example.toml does not mention: {missing:?}\n\
         Every option the parser accepts has to be findable by somebody reading \
         the example config."
    );
}

/// `spar init` writes a config too, and it has to parse for the same reason.
#[test]
fn the_generated_config_is_not_stale_against_the_example() {
    // Both must at least agree on the options they do mention.
    for key in ["max_rounds", "auto_merge", "first_implementor", "worktrees"] {
        assert!(
            EXAMPLE_CONFIG.contains(key),
            "{key} missing from spar.example.toml"
        );
    }
}

/// `spar init` writes the file most people will ever read. It has to name the
/// values that go in `model` and `effort`, because "..." is exactly the
/// guesswork the command exists to remove.
#[test]
fn the_generated_config_names_the_options_rather_than_guessing() {
    let dir = unique("inithints");
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("spar.toml");
    let (_, stdout, _) = spar(&["init", "--out", out.to_str().unwrap()], &dir);

    assert!(
        !stdout.contains("BROKEN"),
        "a preset failed to build:\n{stdout}"
    );
    if !out.exists() {
        let _ = std::fs::remove_dir_all(&dir);
        return; // fewer than two agent CLIs here, covered by another test
    }
    let text = std::fs::read_to_string(&out).unwrap();

    assert!(!text.contains("\"...\""), "no placeholder values:\n{text}");
    for key in [
        "keep_worktrees",
        "parallel_triage",
        "file_nits",
        "branch_prefix",
        "state_store",
        "max_title_chars",
        "max_detail_chars",
    ] {
        assert!(
            text.contains(key),
            "{key} is not offered in the generated config:\n{text}"
        );
    }
    // And it still has to load.
    let cfg = spar::config::load(Some(&out)).unwrap();
    assert_eq!(2, cfg.agents.len());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every built in preset has to survive being turned into an agent. A preset
/// that does not is reported as BROKEN rather than silently skipped, because
/// skipping it made a malformed preset look like an uninstalled CLI.
#[test]
fn no_builtin_preset_is_broken() {
    for name in spar::config::available_presets() {
        let raw = spar::config::load_preset(&name)
            .unwrap_or_else(|e| panic!("preset {name} does not load: {e}"));
        let table = raw.as_table().cloned().expect("a table");
        let spec: Result<spar::config::AgentSpec, _> = toml::Value::Table(table).try_into();
        spec.unwrap_or_else(|e| panic!("preset {name} does not build: {e}"));
    }
}

/// The hint lists are advisory. Validating against them would refuse a model
/// that works the moment a CLI adds one.
#[test]
fn a_model_outside_the_hint_list_is_still_accepted() {
    let text = "[agents.a]\npreset = \"claude\"\nmodel = \"some-model-nobody-listed\"\n\
                effort = \"invented-effort\"\n[agents.b]\ncommand = [\"x\"]\n";
    let cfg = spar::config::parse(text).expect("hints must not be a whitelist");
    assert_eq!(
        Some("some-model-nobody-listed"),
        cfg.spec("a").unwrap().model.as_deref()
    );
}

// ---------------------------------------------------------------------------
// Upgrading a config that already exists
// ---------------------------------------------------------------------------

/// `spar init` will not touch an existing config, so without this a release
/// that adds a setting is invisible to anyone already using spar.
#[test]
fn init_update_appends_new_settings_without_touching_the_old_ones() {
    let dir = unique("initupdate");
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("spar.toml");
    let original = "# my own comment, kept\n[agents.a]\ncommand = [\"/bin/echo\"]\n\
                    [agents.b]\ncommand = [\"/bin/cat\"]\n\n[loop]\nmax_rounds = 7\n";
    std::fs::write(&out, original).unwrap();

    let (ok, stdout, _) = spar(&["init", "--out", out.to_str().unwrap(), "--update"], &dir);
    assert!(ok, "{stdout}");

    let after = std::fs::read_to_string(&out).unwrap();
    assert!(
        after.starts_with(original),
        "existing content was rewritten:\n{after}"
    );
    assert!(after.contains("# my own comment, kept"));
    assert!(
        after.contains("max_rounds = 7"),
        "a set value must survive untouched"
    );
    // The appended settings are commented, so nothing takes effect by surprise.
    assert!(after.contains("# followups ="), "{after}");
    assert!(after.contains("# pr_comments ="), "{after}");
    assert!(after.contains("# preset = \"gemini\""));
    assert!(after.contains("# preset = \"gemini-agy\""));
    assert!(after.contains("gemini-3.8-flash"));
    assert!(after.contains("gemini-4-hydrogen-medium"));

    // Still parses, and the value the user set still wins.
    let cfg = spar::config::load(Some(&out)).unwrap();
    assert_eq!(7, cfg.loop_cfg.max_rounds);

    // Idempotent: a second run has nothing to add.
    let (ok, stdout, _) = spar(&["init", "--out", out.to_str().unwrap(), "--update"], &dir);
    assert!(ok);
    assert!(
        stdout.contains("already mentions every setting"),
        "{stdout}"
    );
    assert_eq!(
        after,
        std::fs::read_to_string(&out).unwrap(),
        "second run changed the file"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_update_refuses_to_lengthen_a_broken_config() {
    let dir = unique("initupdatebroken");
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("spar.toml");
    std::fs::write(&out, "[agents.a]\nthis is not toml\n").unwrap();
    let before = std::fs::read_to_string(&out).unwrap();

    let (ok, _, err) = spar(&["init", "--out", out.to_str().unwrap(), "--update"], &dir);
    assert!(!ok);
    assert!(err.contains("does not parse"), "{err}");
    assert_eq!(
        before,
        std::fs::read_to_string(&out).unwrap(),
        "it wrote anyway"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn doctor_names_the_settings_a_config_has_never_heard_of() {
    let dir = unique("doctorunset");
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("spar.toml");
    std::fs::write(
        &out,
        "[agents.a]\ncommand = [\"/bin/echo\"]\n[agents.b]\ncommand = [\"/bin/cat\"]\n",
    )
    .unwrap();

    let (_, stdout, _) = spar(&["doctor", "--config", out.to_str().unwrap()], &dir);
    assert!(stdout.contains("does not mention"), "{stdout}");
    assert!(stdout.contains("pr_comments"), "{stdout}");
    assert!(
        stdout.contains("init --update"),
        "it should say how to fix it:\n{stdout}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The example config is the one file that should already mention everything.
#[test]
fn the_example_config_mentions_every_setting() {
    let unset = spar::config::unmentioned_options(EXAMPLE_CONFIG);
    let names: Vec<String> = unset.iter().map(|o| o.key.clone()).collect();
    assert!(
        names.is_empty(),
        "spar.example.toml never mentions: {names:?}"
    );
}

// ---------------------------------------------------------------------------
// Agreeing with a dry run without paying for it twice
// ---------------------------------------------------------------------------

#[test]
fn a_saved_review_round_trips_through_the_repo() {
    let fx = repo("pending");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();

    let own = pr_url("ghe.example.com", 366);
    assert!(
        repo.read_pending_comment(366, &own).is_none(),
        "nothing saved yet"
    );

    let review = "Two independent reviews.\n\nneeds changing before merge\n- Something real.";
    let path = repo.save_pending_comment(366, &own, review).unwrap();
    assert!(
        path.ends_with("pr-366@ghe.example.com+example+project.md"),
        "{}",
        path.display()
    );
    assert_eq!(
        Some(review.to_string()),
        repo.read_pending_comment(366, &own)
    );
    assert_eq!(
        Some(review.to_string()),
        repo.read_pending_comment(366, "https://ghe.example.com/example/project"),
        "the checkout's repository reads the same file"
    );
    assert!(
        repo.read_pending_comment(366, &pr_url("github.com", 366))
            .is_none(),
        "a mirror's pull request with the same number reads nothing"
    );

    // It lives under .spar, which spar keeps out of the target repo's status.
    assert_eq!("", git(&fx.work, &["status", "--porcelain"]).trim());
}

/// A directory holding a gh that knows only that the checkout is
/// github.com's example/project, which is all `spar post --dry-run` asks.
#[cfg(unix)]
fn fake_repo_gh(fx: &Fixture) -> PathBuf {
    let bin = fx.dir.join("fake-bin");
    std::fs::create_dir_all(&bin).unwrap();
    executable(
        &bin.join("gh"),
        "#!/bin/sh\nprintf 'unexpected gh call: %s\\n' \"$*\" >&2\nexit 64\n",
    );
    bin
}

#[cfg(unix)]
#[test]
fn post_says_so_when_there_is_nothing_saved() {
    let fx = repo("postmissing");
    std::fs::write(fx.work.join("spar.toml"), TWO_AGENTS).unwrap();
    let bin = fake_repo_gh(&fx);
    let (ok, _, err) = spar_with_path(
        &[
            "post",
            "366",
            "--repo",
            fx.work.to_str().unwrap(),
            "--config",
            "spar.toml",
        ],
        &fx.work,
        &bin,
    );
    assert!(!ok);
    assert!(err.contains("no saved review"), "{err}");
    assert!(
        err.contains("--dry-run"),
        "it should say how to produce one: {err}"
    );
}

/// The point of the feature: read it, then post exactly what you read, without
/// running the agents again.
#[cfg(unix)]
#[test]
fn post_dry_run_prints_the_saved_review_without_touching_github() {
    let fx = repo("postdry");
    std::fs::write(fx.work.join("spar.toml"), TWO_AGENTS).unwrap();
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    repo.save_pending_comment(
        366,
        &pr_url("github.com", 366),
        "needs changing before merge\n- A real defect.",
    )
    .unwrap();
    let bin = fake_repo_gh(&fx);

    let (ok, out, _) = spar_with_path(
        &[
            "post",
            "366",
            "--repo",
            fx.work.to_str().unwrap(),
            "--config",
            "spar.toml",
            "--dry-run",
        ],
        &fx.work,
        &bin,
    );
    assert!(ok, "{out}");
    assert!(out.contains("A real defect."), "{out}");
}

/// The reproduction from #326: a review saved for the Enterprise repository's
/// #43, then `spar post 43` in the same checkout once its origin is the public
/// mirror. Nothing is posted, and an unscoped `pr-43.md` from an older spar
/// is not posted either.
#[cfg(unix)]
#[test]
fn post_never_sends_a_review_saved_for_another_repository() {
    let fx = repo("post-mirror");
    std::fs::write(fx.work.join("spar.toml"), TWO_AGENTS).unwrap();
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    repo.save_pending_comment(43, &pr_url("ghe.example.com", 43), "private review text")
        .unwrap();
    let bin = fx.dir.join("fake-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = fx.dir.join("gh.log");
    executable(
        &bin.join("gh"),
        &format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> '{log}'
case "$*" in
  "repo view --json url --jq .url") printf 'https://github.com/example/project\n' ;;
  *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
esac"#,
            log = log.display()
        ),
    );
    let post = || {
        spar_with_path(
            &[
                "post",
                "43",
                "--repo",
                fx.work.to_str().unwrap(),
                "--config",
                "spar.toml",
            ],
            &fx.work,
            &bin,
        )
    };

    let (ok, out, err) = post();
    assert!(!ok, "{out}\n{err}");
    assert!(err.contains("no saved review or answer for #43"), "{err}");
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(!calls.contains("comment"), "{calls}");

    let old = fx.work.join(".spar/reviews/pr-43.md");
    std::fs::write(&old, "private review text").unwrap();
    let (ok, out, err) = post();
    assert!(!ok, "{out}\n{err}");
    assert!(err.contains("is from an older spar"), "{err}");
    assert!(err.contains("--file"), "{err}");
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(!calls.contains("comment"), "{calls}");
    assert!(old.exists());
}

#[cfg(unix)]
#[test]
fn post_counts_a_failed_duplicate_check_before_the_write() {
    let fx = repo("post-preflight-failure");
    let gh = r#"
printf '%s\n' "$*" >> "$SPAR_FAKE_GH_LOG"
printf '%s\n' 'comment lookup failed' >&2
exit 1
"#;
    let (config, path) = fake_commands(&fx, "{}", gh);
    let review = fx.dir.join("review.md");
    let calls = fx.dir.join("gh-calls.log");
    std::fs::write(&review, "review needs work").unwrap();

    let (ok, out, err) = spar_with_env(
        &[
            "post",
            "366",
            "--repo",
            fx.work.to_str().unwrap(),
            "--config",
            config.to_str().unwrap(),
            "--file",
            review.to_str().unwrap(),
        ],
        &fx.work,
        &[
            ("PATH", path.as_str()),
            ("SPAR_FAKE_GH_LOG", calls.to_str().unwrap()),
        ],
    );

    assert!(
        !ok,
        "a failed safety check must fail the command:\n{out}\n{err}"
    );
    assert!(
        out.contains("writes: 1 attempted, 0 succeeded, 1 failed"),
        "{out}"
    );
    let calls = std::fs::read_to_string(calls).unwrap();
    assert!(calls.contains("api --paginate"), "{calls}");
    assert!(
        !calls.contains("pr comment"),
        "the write must not start after its duplicate check fails: {calls}"
    );
}

#[cfg(unix)]
#[test]
fn post_counts_a_reported_failure_as_success_when_read_back_finds_it() {
    let fx = repo("post-reconciled-success");
    let gh = r#"
case "$1 $2" in
  "api --paginate")
    if [ -f "$SPAR_FAKE_COMMENT_LANDED" ]; then
      printf '%s\n' '[{"body":"review landed\n\n<!-- spar:comment -->"}]'
    else
      printf '%s\n' '[]'
    fi
    ;;
  "pr comment")
    : > "$SPAR_FAKE_COMMENT_LANDED"
    printf '%s\n' 'connection failed after write' >&2
    exit 1
    ;;
  *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 1 ;;
esac
"#;
    let (config, path) = fake_commands(&fx, "{}", gh);
    let review = fx.dir.join("review.md");
    let landed = fx.dir.join("comment-landed");
    std::fs::write(&review, "review landed").unwrap();

    let (ok, out, err) = spar_with_env(
        &[
            "post",
            "366",
            "--repo",
            fx.work.to_str().unwrap(),
            "--config",
            config.to_str().unwrap(),
            "--file",
            review.to_str().unwrap(),
        ],
        &fx.work,
        &[
            ("PATH", path.as_str()),
            ("SPAR_FAKE_COMMENT_LANDED", landed.to_str().unwrap()),
        ],
    );

    assert!(ok, "the read-back proved the comment landed:\n{out}\n{err}");
    assert!(
        out.contains("writes: 1 attempted, 1 succeeded, 0 failed"),
        "{out}"
    );
    assert!(landed.exists());
}

/// An edited file is still spar's output, so it goes through the same gate.
#[test]
fn posting_a_file_that_breaks_the_style_rules_is_refused() {
    let fx = repo("poststyle");
    std::fs::write(fx.work.join("spar.toml"), TWO_AGENTS).unwrap();
    let edited = fx.work.join("edited.md");
    std::fs::write(&edited, "I rewrote this \u{2014} with an em dash.").unwrap();

    let (_, _, err) = spar(
        &[
            "post",
            "366",
            "--repo",
            fx.work.to_str().unwrap(),
            "--config",
            "spar.toml",
            "--file",
            edited.to_str().unwrap(),
        ],
        &fx.work,
    );
    // gh will fail here for lack of a GitHub remote, but the em dash must not
    // be what reaches it: the scrub runs first and turns it into a comma.
    assert!(
        !err.contains('\u{2014}'),
        "an em dash reached the API call: {err}"
    );
}

#[test]
fn post_refuses_a_file_for_several_pull_requests() {
    let fx = repo("postmany");
    std::fs::write(fx.work.join("spar.toml"), TWO_AGENTS).unwrap();
    let (ok, _, err) = spar(
        &[
            "post",
            "1",
            "2",
            "--repo",
            fx.work.to_str().unwrap(),
            "--config",
            "spar.toml",
            "--file",
            "x.md",
        ],
        &fx.work,
    );
    assert!(!ok);
    assert!(err.contains("one pull request"), "{err}");
}

// ---------------------------------------------------------------------------
// What landed after the last round of review
// ---------------------------------------------------------------------------

/// The closing pass is told what nobody has read yet, which is whatever landed
/// after the head the last review recorded.
#[test]
fn what_landed_after_the_last_review_comes_back_from_git() {
    let fx = repo("landed");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    commit(&fx.work, "parser.rs", "one\n", "Add the parser");
    let audited = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    commit(&fx.work, "empty.rs", "two\n", "Cover the empty input case");

    let landed = repo
        .commits_since(&fx.work, &audited, "HEAD")
        .expect("the recorded head is still on the branch");
    assert_eq!(1, landed.len(), "{landed:?}");
    assert!(
        landed[0].contains("Cover the empty input case"),
        "{landed:?}"
    );
}

/// Nothing landed is a real answer, and a different one from not being able to
/// tell. The loop keeps today's ending for the first and asks anyway for the
/// second.
#[test]
fn a_head_nothing_was_added_to_reports_nothing_landed() {
    let fx = repo("landednothing");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    commit(&fx.work, "parser.rs", "one\n", "Add the parser");
    let audited = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();

    assert_eq!(
        Some(Vec::new()),
        repo.commits_since(&fx.work, &audited, "HEAD")
    );
}

/// `rewrite_commits_if_needed` rewrites every hash from the first offending
/// commit onward, so a head recorded before a round can still be a readable
/// object and no longer be on the branch. `git log old..HEAD` answers that with
/// the whole branch, so without the ancestor check the closing pass would be
/// handed every commit as unread and become the full audit it replaces.
#[test]
fn a_head_that_was_rewritten_off_the_branch_reports_nothing_rather_than_everything() {
    let fx = repo("landedrewritten");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    let seed = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    commit(&fx.work, "parser.rs", "one\n", "Add the parser");
    let audited = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    commit(&fx.work, "empty.rs", "two\n", "Cover the empty input case");

    // What a message rewrite does to a branch: the same trees under new hashes,
    // from the first offending commit onward. `audited` is one that moved, so it
    // is still a readable object and no longer on the branch.
    git(&fx.work, &["reset", "--hard", &seed]);
    commit(&fx.work, "parser.rs", "one\n", "Add the parser, tidily");
    commit(&fx.work, "empty.rs", "two\n", "Cover the empty input case");
    assert!(
        !git(&fx.work, &["log", "--format=%H"]).contains(&audited),
        "the rewrite has to have taken the recorded head off the branch"
    );
    assert!(
        !git(&fx.work, &["rev-parse", "--verify", "--quiet", &audited])
            .trim()
            .is_empty(),
        "and has to have left it readable, or this tests the wrong failure"
    );

    assert_eq!(
        None,
        repo.commits_since(&fx.work, &audited, "HEAD"),
        "the recorded head is off the branch, so the harness cannot say what is new"
    );
}

// ---------------------------------------------------------------------------
// Work whose author never got to describe it
// ---------------------------------------------------------------------------

/// An implement call that fails on its structured answer leaves commits and no
/// description of them. The commit messages are the only account there is, so
/// the pull request body is written from those rather than the branch being
/// left with nothing pointing at it.
#[test]
fn a_pr_body_is_assembled_from_the_commits_when_the_report_never_came() {
    let fx = repo("frombranch");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    commit(&fx.work, "parser.rs", "one\n", "Add the parser");
    commit(&fx.work, "empty.rs", "two\n", "Cover the empty input case");

    let work = spar::review::from_commits(&repo, &fx.work, "main");
    assert!(
        !work.not_worth_doing,
        "there is work, so it was not declined"
    );
    assert_eq!(
        vec!["Add the parser", "Cover the empty input case"],
        work.changes,
        "oldest first, as the branch reads"
    );

    let body = spar::review::pr_body(42, &work, None, &[], &repo.style);
    assert!(body.contains("Closes #42"), "{body}");
    assert!(body.contains("- Add the parser"), "{body}");
    assert!(body.contains("- Cover the empty input case"), "{body}");
    assert!(
        body.contains("failed after these commits were made"),
        "a reviewer has to know this body is not the author's own: {body}"
    );
}

#[test]
fn a_branch_with_no_commits_of_its_own_lists_nothing() {
    let fx = repo("frombranch-empty");
    let repo = Repo::open(&fx.work, &cfg()).unwrap();
    assert!(spar::review::from_commits(&repo, &fx.work, "main")
        .changes
        .is_empty());
}

// ---------------------------------------------------------------------------
// Verdicts and second looks
// ---------------------------------------------------------------------------

/// A fake `gh` for a review of pull request `number` whose head GitHub reports
/// as `head` and whose author is `author`. Reviews, comments and threads are
/// all empty, and a submitted review or comment is accepted and logged. A
/// review sent as JSON on stdin, the shape that carries line comments, is
/// saved to `$SPAR_FAKE_GH_STDIN`, and refused as GitHub refuses a line outside
/// the diff when `SPAR_FAKE_INLINE_FAILS=1`, or lost to a gateway error when it
/// is `502`. With `SPAR_FAKE_LINKS=1` a write answers as GitHub does, with
/// where it went: review 123 for one with line comments, 124 for one without,
/// and comment 456.
fn review_gh(number: i64, head: &str, author: &str) -> String {
    format!(
        r#"set -eu
printf '%s\n' "$*" >> "$SPAR_FAKE_GH_LOG"
case "$1 $2" in
  "pr view")
    case "$*" in
      *"--json author") printf '%s\n' '{{"author":{{"login":"{author}"}}}}' ;;
      *"--json headRefOid") printf '%s\n' '{{"headRefOid":"{head}"}}' ;;
      *) printf '%s\n' '{{"number":{number},"url":"https://github.com/example/project/pull/{number}","title":"PR {number}","body":"","headRefName":"feature-{number}","baseRefName":"main","state":"OPEN","closingIssuesReferences":[],"isCrossRepository":false}}' ;;
    esac ;;
  "api user") printf '%s\n' 'viewer' ;;
  "api --paginate") printf '%s\n' '[]' ;;
  "api graphql") printf '%s\n' '{{"data":{{"repository":{{"pullRequest":{{"reviewThreads":{{"pageInfo":{{"hasNextPage":false,"endCursor":null}},"nodes":[]}}}}}}}}}}' ;;
  "api repos/{{owner}}/{{repo}}/issues/{number}") printf 'pr\n' ;;
  "api -X")
    case "$*" in
      *"--input -"*)
        cat > "${{SPAR_FAKE_GH_STDIN:-/dev/null}}"
        if [ "${{SPAR_FAKE_INLINE_FAILS:-}}" = 1 ]; then
          printf 'gh: Validation Failed (HTTP 422)\n' >&2; exit 1
        fi
        if [ "${{SPAR_FAKE_INLINE_FAILS:-}}" = 502 ]; then
          printf 'gh: Bad Gateway (HTTP 502)\n' >&2; exit 1
        fi
        if [ "${{SPAR_FAKE_LINKS:-}}" = 1 ]; then
          printf '%s\n' '{{"id":123,"html_url":"https://github.com/example/project/pull/{number}#pullrequestreview-123"}}'
        fi ;;
      *"/reviews --hostname github.com -f "*)
        if [ "${{SPAR_FAKE_LINKS:-}}" = 1 ]; then
          printf '%s\n' '{{"id":124,"html_url":"https://github.com/example/project/pull/{number}#pullrequestreview-124"}}'
        fi ;;
    esac ;;
  "pr comment")
    if [ "${{SPAR_FAKE_LINKS:-}}" = 1 ]; then
      printf 'https://github.com/example/project/pull/{number}#issuecomment-456\n'
    fi ;;
  *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
esac"#
    )
}

const LINKS: (&str, &str) = ("SPAR_FAKE_LINKS", "1");

/// Where the fake says review `id` on pull request `number` went.
fn review_link(number: i64, id: u32) -> String {
    format!("https://github.com/example/project/pull/{number}#pullrequestreview-{id}")
}

/// That the run said where its post went, on the "posted" line and in the
/// report under the pull request.
fn linked(out: &str, number: i64, url: &str) {
    let posted = out
        .lines()
        .find(|line| line.contains(&format!("PR #{number}: ")) && line.contains(" posted"))
        .unwrap_or_else(|| panic!("no posted line:\n{out}"));
    assert!(posted.ends_with(&format!(": {url}")), "{out}");
    assert!(out.contains(&format!("       posted {url}\n")), "{out}");
}

/// A plain comment, a formal verdict and a review with line comments each
/// name what they put up, on the posted line and in the report.
#[test]
#[cfg(unix)]
fn a_posted_review_links_to_what_went_up() {
    let comment = "https://github.com/example/project/pull/5#issuecomment-456";
    let fx = repo("reviewlinkcomment");
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/5/head"]);
    let head = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    let gh = review_gh(5, &head, "someone-else");
    let (ok, out, _) = review_run_with(&fx, &["5"], CLEAN_REVIEW, CLEAN_REVIEW, &gh, &[LINKS], "");
    assert!(ok, "{out}");
    assert!(
        out.contains(&format!("no blocking findings, review posted: {comment}")),
        "{out}"
    );
    linked(&out, 5, comment);

    let fx = repo("reviewlinkverdict");
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/5/head"]);
    let head = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    let gh = review_gh(5, &head, "someone-else");
    let (ok, out, _) = review_run_with(
        &fx,
        &["5", "--verdict"],
        CLEAN_REVIEW,
        CLEAN_REVIEW,
        &gh,
        &[LINKS],
        "",
    );
    assert!(ok, "{out}");
    assert!(
        out.contains(&format!("approval posted: {}", review_link(5, 124))),
        "{out}"
    );
    linked(&out, 5, &review_link(5, 124));

    let (fx, head) = inline_fixture("reviewlinkinline", None);
    let gh = review_gh(5, &head, "someone-else");
    let (ok, out, log) = review_run_with(
        &fx,
        &["5"],
        ONE_BLOCKER_REVIEW,
        ONE_BLOCKER_REVIEW,
        &gh,
        &[LINKS],
        "",
    );
    assert!(ok, "{out}");
    assert!(log.contains(INLINE_POST), "{log}");
    linked(&out, 5, &review_link(5, 123));
}

/// The review that went up is the body only one, so that is the one linked.
#[test]
#[cfg(unix)]
fn a_refused_review_links_to_the_body_only_one_that_went_up() {
    let (fx, head) = inline_fixture("reviewlinkrefused", None);
    let (ok, out, _) = review_run_with(
        &fx,
        &["5", "--verdict"],
        ONE_BLOCKER_REVIEW,
        ONE_BLOCKER_REVIEW,
        &review_gh(5, &head, "someone-else"),
        &[LINKS, ("SPAR_FAKE_INLINE_FAILS", "1")],
        "",
    );
    assert!(ok, "{out}");
    assert!(out.contains("did not go up"), "{out}");
    linked(&out, 5, &review_link(5, 124));
    assert!(!out.contains(&review_link(5, 123)), "{out}");
}

#[test]
#[cfg(unix)]
fn a_second_look_links_to_what_went_up() {
    let fx = repo("rechecklink");
    let before = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/9/head"]);
    write_record(&fx, 9, &blocking_record(&before));
    commit(&fx.work, "file.txt", "bounded\n", "check the bound");
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/9/head"]);
    let after = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();

    let (ok, out, _) = review_run_with(
        &fx,
        &["9", "--recheck"],
        RECHECK_FIXED,
        RECHECK_FIXED,
        &review_gh(9, &after, "someone-else"),
        &[LINKS],
        "",
    );

    assert!(ok, "{out}");
    assert!(
        out.contains(&format!(
            "second look posted, approval: {}",
            review_link(9, 124)
        )),
        "{out}"
    );
    linked(&out, 9, &review_link(9, 124));
}

/// GitHub not saying where a post went is no reason to doubt it landed: the
/// run reads as it did before links, and the write counts as a success.
#[test]
#[cfg(unix)]
fn a_post_with_no_address_still_succeeds_without_a_link() {
    let fx = repo("reviewnolink");
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/5/head"]);
    let head = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();

    let (ok, out, _) = review_run(
        &fx,
        &["5", "--verdict"],
        CLEAN_REVIEW,
        CLEAN_REVIEW,
        &review_gh(5, &head, "someone-else"),
    );

    assert!(ok, "{out}");
    assert!(
        out.contains("no blocking findings, approval posted\n"),
        "{out}"
    );
    assert!(!out.contains("       posted "), "{out}");
    assert!(
        !out.contains("https://github.com/example/project/pull/5#"),
        "{out}"
    );
    assert!(
        out.contains("writes: 1 attempted, 1 succeeded, 0 failed"),
        "{out}"
    );
}

/// `review_gh` for a pull request read from an Enterprise host, with
/// github.com as gh's default host. github.com has an example/project of its
/// own, signed in as another account, and accepts a review there as well.
/// A review sent with line comments is refused when `SPAR_FAKE_INLINE_FAILS=1`.
/// The pull request has no comments on Enterprise. Its namesake on github.com
/// is a 404, or has the comments in the file `SPAR_FAKE_MIRROR` names.
/// `gh pr comment` fails with a 502 when `SPAR_FAKE_POST_FAILS=1`.
fn enterprise_review_gh(number: i64, head: &str) -> String {
    format!(
        r#"set -eu
printf '%s\n' "$*" >> "$SPAR_FAKE_GH_LOG"
case "$*" in
  "repo view --json url --jq .url") printf 'https://ghe.example.com/example/project\n' ;;
  "api repos/{{owner}}/{{repo}}/issues/{number} --jq "*"--hostname ghe.example.com") printf 'pr\n' ;;
  "pr view {number} --json author") printf '%s\n' '{{"author":{{"login":"someone-else"}}}}' ;;
  "pr view {number} --json headRefOid") printf '%s\n' '{{"headRefOid":"{head}"}}' ;;
  "pr view {number} "*) printf '%s\n' '{{"number":{number},"url":"https://ghe.example.com/example/project/pull/{number}","title":"PR {number}","body":"","headRefName":"feature-{number}","baseRefName":"main","state":"OPEN","closingIssuesReferences":[],"isCrossRepository":false}}' ;;
  "pr comment {number} --body "*)
    if [ "${{SPAR_FAKE_POST_FAILS:-}}" = 1 ]; then printf 'gh: HTTP 502: Bad Gateway\n' >&2; exit 1; fi
    printf 'https://ghe.example.com/example/project/pull/{number}#issuecomment-7\n' ;;
  "api --paginate repos/{{owner}}/{{repo}}/issues/{number}/comments --hostname ghe.example.com") printf '[]\n' ;;
  "api --paginate repos/{{owner}}/{{repo}}/issues/{number}/comments")
    if [ -n "${{SPAR_FAKE_MIRROR:-}}" ]; then cat "$SPAR_FAKE_MIRROR"; else printf 'gh: Not Found (HTTP 404)\n' >&2; exit 1; fi ;;
  "api graphql "*) printf '%s\n' '{{"data":{{"repository":{{"pullRequest":{{"reviewThreads":{{"pageInfo":{{"hasNextPage":false,"endCursor":null}},"nodes":[]}}}}}}}}}}' ;;
  "api -X POST repos/example/project/pulls/{number}/reviews --hostname ghe.example.com "*)
    case "$*" in
      *"--input -"*)
        cat > /dev/null
        if [ "${{SPAR_FAKE_INLINE_FAILS:-}}" = 1 ]; then
          printf 'gh: Validation Failed (HTTP 422)\n' >&2; exit 1
        fi
        printf '%s\n' '{{"id":123,"html_url":"https://ghe.example.com/example/project/pull/{number}#pullrequestreview-123"}}' ;;
      *) printf '%s\n' '{{"id":124,"html_url":"https://ghe.example.com/example/project/pull/{number}#pullrequestreview-124"}}' ;;
    esac ;;
  "api user --hostname ghe.example.com "*) printf 'viewer\n' ;;
  "api --paginate repos/example/project/pulls/{number}/reviews --hostname ghe.example.com") printf '[]\n' ;;
  *"--hostname ghe.example.com"*) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
  "api user "*) printf 'default-account\n' ;;
  "api --paginate "*) printf '[]\n' ;;
  "api -X POST "*)
    case "$*" in *"--input -"*) cat > /dev/null ;; esac
    printf '%s\n' '{{"id":999,"html_url":"https://github.com/example/project/pull/{number}#pullrequestreview-999"}}' ;;
  *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
esac"#
    )
}

/// That everything a review asked or wrote went to the Enterprise host.
fn reviewed_on_enterprise_only(log: &str) {
    assert!(
        log.contains("api user --hostname ghe.example.com --jq .login"),
        "{log}"
    );
    assert!(
        log.contains(
            "api --paginate repos/example/project/pulls/5/reviews --hostname ghe.example.com"
        ),
        "{log}"
    );
    assert!(!log.contains("default-account"), "{log}");
    for line in log
        .lines()
        .filter(|l| l.starts_with("api user") || l.contains("/reviews"))
    {
        assert!(line.contains("--hostname ghe.example.com"), "{line}\n{log}");
    }
}

/// A verdict on a pull request read from an Enterprise host goes to that host
/// and that repository. It used to go to the same name on gh's default host,
/// as another account, and the review github.com accepted there was reported
/// as the one submitted.
#[test]
#[cfg(unix)]
fn a_verdict_on_an_enterprise_pull_request_is_posted_on_its_own_host() {
    let fx = repo("reviewghe");
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/5/head"]);
    let head = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();

    let (ok, out, log) = review_run(
        &fx,
        &["5", "--verdict"],
        CLEAN_REVIEW,
        CLEAN_REVIEW,
        &enterprise_review_gh(5, &head),
    );

    assert!(ok, "{out}\n{log}");
    linked(
        &out,
        5,
        "https://ghe.example.com/example/project/pull/5#pullrequestreview-124",
    );
    assert!(
        log.contains(&format!(
            "api -X POST repos/example/project/pulls/5/reviews --hostname ghe.example.com -f \
             commit_id={head} -f event=APPROVE -f body="
        )),
        "{log}"
    );
    reviewed_on_enterprise_only(&log);
}

/// The read back after a refused review, and the review that goes up again
/// without its line comments, stay on the Enterprise host too.
#[test]
#[cfg(unix)]
fn a_refused_enterprise_review_is_read_back_and_resent_on_its_own_host() {
    let (fx, head) = inline_fixture("reviewgherefused", None);

    let (ok, out, log) = review_run_with(
        &fx,
        &["5", "--verdict"],
        ONE_BLOCKER_REVIEW,
        ONE_BLOCKER_REVIEW,
        &enterprise_review_gh(5, &head),
        &[("SPAR_FAKE_INLINE_FAILS", "1")],
        "",
    );

    assert!(ok, "{out}\n{log}");
    assert!(out.contains("did not go up"), "{out}");
    assert!(
        log.contains(
            "api -X POST repos/example/project/pulls/5/reviews --hostname ghe.example.com --input -"
        ),
        "{log}"
    );
    assert_eq!(
        2,
        log.matches("api --paginate repos/example/project/pulls/5/reviews --hostname")
            .count(),
        "the duplicate check, then the read back:\n{log}"
    );
    linked(
        &out,
        5,
        "https://ghe.example.com/example/project/pull/5#pullrequestreview-124",
    );
    reviewed_on_enterprise_only(&log);
}

/// `spar review 5` without a verdict, on `enterprise_review_gh`. With
/// `mirror`, github.com's example/project #5 already has the comment this
/// review posts, taken from a dry run first. Returns the fixture, whether the
/// run succeeded, what it printed, and the gh log.
#[cfg(unix)]
fn plain_enterprise_review(
    tag: &str,
    mirror: bool,
    env: &[(&str, &str)],
) -> (Fixture, bool, String, String) {
    let fx = repo(tag);
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/5/head"]);
    let head = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    let gh = enterprise_review_gh(5, &head);
    let comments = fx.dir.join("mirror-comments.json");
    let mut vars = env.to_vec();
    if mirror {
        let (ok, out, _) = review_run(&fx, &["5", "--dry-run"], CLEAN_REVIEW, CLEAN_REVIEW, &gh);
        assert!(ok, "{out}");
        let text = Repo::open(&fx.work, &cfg())
            .unwrap()
            .read_pending_comment(5, &pr_url("ghe.example.com", 5))
            .expect("the dry run saved the review");
        let mirrored = serde_json::json!([{
            "body": format!("{text}\n\n{}", spar::repo::COMMENT_MARKER),
            "html_url": "https://github.com/example/project/pull/5#issuecomment-1",
        }]);
        std::fs::write(&comments, mirrored.to_string()).unwrap();
        std::fs::remove_file(fx.dir.join("gh.log")).unwrap();
        vars.push(("SPAR_FAKE_MIRROR", comments.to_str().unwrap()));
    }
    let (ok, out, log) = review_run_with(&fx, &["5"], CLEAN_REVIEW, CLEAN_REVIEW, &gh, &vars, "");
    (fx, ok, out, log)
}

/// How many times #5's comments were read, each on Enterprise.
#[cfg(unix)]
fn comments_read_on_enterprise(log: &str) -> usize {
    let reads: Vec<&str> = log
        .lines()
        .filter(|l| l.contains("issues/5/comments"))
        .collect();
    for read in &reads {
        assert!(
            read.ends_with("--hostname ghe.example.com"),
            "{read}\n{log}"
        );
    }
    reads.len()
}

/// A review comment for an Enterprise pull request is checked for on that
/// host. It used to be looked for on gh's default host, where a 404 kept it
/// from being posted at all.
#[test]
#[cfg(unix)]
fn a_plain_enterprise_review_reads_the_comments_on_its_own_host() {
    let (fx, ok, out, log) = plain_enterprise_review("reviewghecomment", false, &[]);

    assert!(ok, "{out}\n{log}");
    linked(
        &out,
        5,
        "https://ghe.example.com/example/project/pull/5#issuecomment-7",
    );
    assert_eq!(1, comments_read_on_enterprise(&log), "{log}");
    assert_eq!(1, log.matches("pr comment 5 --body ").count(), "{log}");
    assert!(read_record_on(&fx, "ghe.example.com", 5).posted);
}

/// The same comment on a public mirror with the same name and number is not
/// this review, so it still goes up on Enterprise.
#[test]
#[cfg(unix)]
fn a_plain_enterprise_review_is_not_taken_for_a_mirrors_comment() {
    let (_fx, ok, out, log) = plain_enterprise_review("reviewghemirror", true, &[]);

    assert!(ok, "{out}\n{log}");
    linked(
        &out,
        5,
        "https://ghe.example.com/example/project/pull/5#issuecomment-7",
    );
    assert!(!out.contains("https://github.com/"), "{out}");
    assert_eq!(1, comments_read_on_enterprise(&log), "{log}");
    assert_eq!(1, log.matches("pr comment 5 --body ").count(), "{log}");
}

/// A failed post is read back on Enterprise too, so the mirror's copy does not
/// make it a success.
#[test]
#[cfg(unix)]
fn a_failed_enterprise_review_is_not_recovered_from_a_mirrors_comment() {
    let (fx, ok, out, log) = plain_enterprise_review(
        "reviewghemirrorfails",
        true,
        &[("SPAR_FAKE_POST_FAILS", "1")],
    );

    assert!(!ok, "{out}\n{log}");
    assert!(out.contains("could not post the review. Saved to"), "{out}");
    assert!(!out.contains("https://github.com/"), "{out}");
    assert_eq!(
        2,
        comments_read_on_enterprise(&log),
        "the duplicate check, then the read back:\n{log}"
    );
    assert!(!read_record_on(&fx, "ghe.example.com", 5).posted);
}

/// A pull request whose address names no repository gets no review, rather
/// than one sent wherever gh's default host would put it.
#[test]
#[cfg(unix)]
fn a_review_is_not_posted_when_the_pull_requests_address_names_no_repository() {
    let fx = repo("reviewnohome");
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/5/head"]);
    let head = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    let url = r#""url":"https://github.com/example/project/pull/5","#;
    let gh = review_gh(5, &head, "someone-else");
    assert!(gh.contains(url), "{gh}");
    let gh = gh.replace(url, r#""url":"","#);

    let (ok, out, log) = review_run(&fx, &["5", "--verdict"], CLEAN_REVIEW, CLEAN_REVIEW, &gh);

    assert!(
        out.contains("could not tell which repository holds PR #5"),
        "{out}\n{log}"
    );
    assert!(
        out.contains("writes: 1 attempted, 0 succeeded, 1 failed"),
        "{out}"
    );
    assert!(!ok, "{out}");
    for write in ["api -X", "api user", "api --paginate"] {
        assert!(
            !log.lines().any(|l| l.starts_with(write)),
            "{write}:\n{log}"
        );
    }
}

/// `spar post` names the comment it made.
#[test]
#[cfg(unix)]
fn spar_post_links_to_the_comment_it_made() {
    let fx = repo("postlink");
    let (config, path) = brainstorm_commands(&fx, "", "", &review_gh(5, "abc", "someone-else"));
    let review = fx.dir.join("review.md");
    std::fs::write(&review, "review landed").unwrap();
    let log = fx.dir.join("gh.log");

    let (ok, out, err) = spar_with_env(
        &[
            "post",
            "5",
            "--repo",
            fx.work.to_str().unwrap(),
            "--config",
            config.to_str().unwrap(),
            "--file",
            review.to_str().unwrap(),
        ],
        &fx.dir,
        &[
            ("PATH", path.as_str()),
            ("SPAR_FAKE_GH_LOG", log.to_str().unwrap()),
            LINKS,
        ],
    );

    assert!(ok, "{out}\n{err}");
    let out = format!("{out}\n{err}");
    assert!(
        out.contains("posted to PR #5: https://github.com/example/project/pull/5#issuecomment-456"),
        "{out}"
    );
}

/// A comment already there is the one posted, so it is the one linked.
#[cfg(unix)]
#[test]
fn spar_post_links_to_the_identical_comment_already_there() {
    let fx = repo("postlinkduplicate");
    let gh = r#"
case "$1 $2" in
  "api --paginate")
    printf '%s\n' '[{"body":"review landed\n\n<!-- spar:comment -->","html_url":"https://github.com/example/project/pull/366#issuecomment-1"}]' ;;
  *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 1 ;;
esac
"#;
    let (config, path) = fake_commands(&fx, "{}", gh);
    let review = fx.dir.join("review.md");
    std::fs::write(&review, "review landed").unwrap();

    let (ok, out, err) = spar_with_env(
        &[
            "post",
            "366",
            "--repo",
            fx.work.to_str().unwrap(),
            "--config",
            config.to_str().unwrap(),
            "--file",
            review.to_str().unwrap(),
        ],
        &fx.work,
        &[("PATH", path.as_str())],
    );

    assert!(ok, "{out}\n{err}");
    assert!(
        err.contains(
            "posted to PR #366: https://github.com/example/project/pull/366#issuecomment-1"
        ),
        "{out}\n{err}"
    );
}

/// The reproduction from #313: a review saved for an Enterprise pull request,
/// with github.com as gh's default host. There the repository is a 404, or,
/// with `SPAR_FAKE_MIRROR`, a public mirror whose #43 already carries the
/// same comment. `SPAR_FAKE_POST_FAILS` has `gh pr comment` fail, and
/// `SPAR_FAKE_POST_LANDS=0` keeps it off Enterprise when it does.
#[cfg(unix)]
const ENTERPRISE_POST_GH: &str = r##"set -eu
printf '%s\n' "$*" >> "$SPAR_FAKE_GH_LOG"
case "$*" in
  "repo view --json url --jq .url") printf 'https://ghe.example.com/example/project\n' ;;
  "api --paginate repos/example/project/issues/43/comments --hostname ghe.example.com")
    if [ -f "$SPAR_FAKE_COMMENT_LANDED" ]; then
      printf '%s\n' '[{"body":"review landed\n\n<!-- spar:comment -->","html_url":"https://ghe.example.com/example/project/pull/43#issuecomment-7"}]'
    else
      printf '[]\n'
    fi ;;
  *"--hostname ghe.example.com"*) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
  "api --paginate repos/{owner}/{repo}/issues/43/comments")
    if [ "${SPAR_FAKE_MIRROR:-}" = 1 ]; then
      printf '%s\n' '[{"body":"review landed\n\n<!-- spar:comment -->","html_url":"https://github.com/example/project/pull/43#issuecomment-1"}]'
    else
      printf 'gh: Not Found (HTTP 404)\n' >&2; exit 1
    fi ;;
  "pr comment https://ghe.example.com/example/project/pull/43 --body "*)
    if [ "${SPAR_FAKE_POST_LANDS:-1}" = 1 ]; then : > "$SPAR_FAKE_COMMENT_LANDED"; fi
    if [ "${SPAR_FAKE_POST_FAILS:-}" = 1 ]; then printf 'gh: HTTP 502: Bad Gateway\n' >&2; exit 1; fi
    printf 'https://ghe.example.com/example/project/pull/43#issuecomment-7\n' ;;
  *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
esac"##;

/// `spar post 43` on a saved review against `ENTERPRISE_POST_GH`: whether it
/// succeeded, everything it printed, and the gh calls it made.
#[cfg(unix)]
fn post_saved_enterprise_review(tag: &str, env: &[(&str, &str)]) -> (bool, String, Vec<String>) {
    let fx = repo(tag);
    let (config, path) = fake_commands(&fx, "{}", ENTERPRISE_POST_GH);
    Repo::open(&fx.work, &cfg())
        .unwrap()
        .save_pending_comment(43, &pr_url("ghe.example.com", 43), "review landed")
        .unwrap();
    let log = fx.dir.join("gh.log");
    let landed = fx.dir.join("comment-landed");
    let mut vars = vec![
        ("PATH", path.as_str()),
        ("SPAR_FAKE_GH_LOG", log.to_str().unwrap()),
        ("SPAR_FAKE_COMMENT_LANDED", landed.to_str().unwrap()),
    ];
    vars.extend_from_slice(env);

    let (ok, out, err) = spar_with_env(
        &[
            "post",
            "43",
            "--repo",
            fx.work.to_str().unwrap(),
            "--config",
            config.to_str().unwrap(),
        ],
        &fx.work,
        &vars,
    );
    let calls = std::fs::read_to_string(&log)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();
    (ok, format!("{out}\n{err}"), calls)
}

/// Every read of #43's comments, which must all be on Enterprise.
#[cfg(unix)]
fn enterprise_comment_reads(calls: &[String]) -> usize {
    let reads: Vec<&String> = calls.iter().filter(|c| c.contains("issues/43")).collect();
    for read in &reads {
        assert!(
            read.ends_with("--hostname ghe.example.com"),
            "{read}\n{calls:#?}"
        );
    }
    reads.len()
}

#[test]
#[cfg(unix)]
fn post_puts_a_saved_enterprise_review_up_after_reading_that_host() {
    let (ok, out, calls) = post_saved_enterprise_review("postghreview", &[]);

    assert!(ok, "{out}\n{calls:#?}");
    assert!(
        out.contains(
            "posted to PR #43: https://ghe.example.com/example/project/pull/43#issuecomment-7"
        ),
        "{out}"
    );
    assert_eq!(1, enterprise_comment_reads(&calls), "{calls:#?}");
    assert_eq!(
        1,
        calls
            .iter()
            .filter(|c| c
                .starts_with("pr comment https://ghe.example.com/example/project/pull/43 --body"))
            .count(),
        "{calls:#?}"
    );
}

/// A failed post that did not reach Enterprise is a failure, even with the
/// same comment on the default host's mirror.
#[test]
#[cfg(unix)]
fn post_does_not_take_a_mirrors_comment_for_a_failed_enterprise_review() {
    let (ok, out, calls) = post_saved_enterprise_review(
        "postghreviewfails",
        &[
            ("SPAR_FAKE_MIRROR", "1"),
            ("SPAR_FAKE_POST_FAILS", "1"),
            ("SPAR_FAKE_POST_LANDS", "0"),
        ],
    );

    assert!(!ok, "{out}\n{calls:#?}");
    assert!(out.contains("could not post to PR #43"), "{out}");
    assert!(out.contains("HTTP 502: Bad Gateway"), "{out}");
    assert!(!out.contains("could not be verified"), "{out}");
    assert!(!out.contains("https://github.com/"), "{out}");
    assert!(
        out.contains("writes: 1 attempted, 0 succeeded, 1 failed"),
        "{out}"
    );
    assert_eq!(
        2,
        enterprise_comment_reads(&calls),
        "the duplicate check, then the read back:\n{calls:#?}"
    );
}

/// A failed post the read back finds on Enterprise went up, and links there.
#[test]
#[cfg(unix)]
fn post_counts_a_failed_enterprise_review_found_on_that_host() {
    let (ok, out, calls) = post_saved_enterprise_review(
        "postghreviewlands",
        &[("SPAR_FAKE_MIRROR", "1"), ("SPAR_FAKE_POST_FAILS", "1")],
    );

    assert!(ok, "{out}\n{calls:#?}");
    assert!(
        out.contains(
            "posted to PR #43: https://ghe.example.com/example/project/pull/43#issuecomment-7"
        ),
        "{out}"
    );
    assert!(
        out.contains("writes: 1 attempted, 1 succeeded, 0 failed"),
        "{out}"
    );
    assert_eq!(2, enterprise_comment_reads(&calls), "{calls:#?}");
}

/// The reproduction from #320: open Enterprise pull request #43, with
/// github.com as gh's default host. On Enterprise #43 has no comments, a split
/// marker with `SPAR_FAKE_SPLIT=1`, or cannot be read with
/// `SPAR_FAKE_COMMENTS_FAIL=1`. Its namesake on github.com is a 404, or carries
/// a split marker with `SPAR_FAKE_MIRROR=1`.
#[cfg(unix)]
const ENTERPRISE_SPLIT_GH: &str = r##"set -eu
printf '%s\n' "$*" >> "$SPAR_FAKE_GH_LOG"
case "$*" in
  "repo view --json url --jq .url") printf 'https://ghe.example.com/example/project\n' ;;
  "api repos/{owner}/{repo}/issues/43 --jq "*" --hostname ghe.example.com") printf 'pr\n' ;;
  "pr view 43 --json "*) printf '%s\n' '{"number":43,"url":"https://ghe.example.com/example/project/pull/43","title":"Two changes","body":"","headRefName":"feature-43","baseRefName":"main","state":"OPEN","closingIssuesReferences":[],"isCrossRepository":false}' ;;
  "api --paginate repos/example/project/issues/43/comments --hostname ghe.example.com")
    if [ "${SPAR_FAKE_COMMENTS_FAIL:-}" = 1 ]; then printf 'gh: HTTP 502: Bad Gateway\n' >&2; exit 1; fi
    if [ "${SPAR_FAKE_SPLIT:-}" = 1 ]; then
      printf '%s\n' '[{"body":"Split into parts.\n\n<!-- spar:split -->"}]'
    else
      printf '[]\n'
    fi ;;
  *"--hostname ghe.example.com"*) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
  "api --paginate repos/{owner}/{repo}/issues/43/comments")
    if [ "${SPAR_FAKE_MIRROR:-}" = 1 ]; then
      printf '%s\n' '[{"body":"Split into parts.\n\n<!-- spar:split -->"}]'
    else
      printf 'gh: Not Found (HTTP 404)\n' >&2; exit 1
    fi ;;
  *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
esac"##;

/// `spar split 43 --dry-run` against `ENTERPRISE_SPLIT_GH`, on a head that
/// adds two files and a pair that proposes one part for each: whether it
/// succeeded, everything it printed, and the gh calls it made.
#[cfg(unix)]
fn split_enterprise_pr(tag: &str, env: &[(&str, &str)]) -> (bool, String, Vec<String>) {
    let fx = repo(tag);
    git(&fx.work, &["checkout", "-q", "-b", "feature-43"]);
    commit(&fx.work, "first.txt", "first\n", "first change");
    commit(&fx.work, "second.txt", "second\n", "second change");
    git(
        &fx.work,
        &["push", "-q", "origin", "HEAD:refs/pull/43/head"],
    );
    git(&fx.work, &["checkout", "-q", "main"]);

    let proposal = r#"{"should_split":true,"reason":"Two separate changes","stacked":false,"parts":[{"title":"First change","body":"Adds first.txt","files":["first.txt"]},{"title":"Second change","body":"Adds second.txt","files":["second.txt"]}]}"#;
    let check = r#"{"accept":true,"stacked":false,"strike":[],"reasoning":"They are separate"}"#;
    let (config, path) = fake_commands(&fx, proposal, ENTERPRISE_SPLIT_GH);
    let check_command = fx.dir.join("fake-bin").join("check");
    executable(
        &check_command,
        &format!("#!/bin/sh\nprintf '%s\\n' '{check}'\n"),
    );
    let propose_command =
        serde_json::to_string(fx.dir.join("fake-bin").join("screen").to_str().unwrap()).unwrap();
    let check_command = serde_json::to_string(check_command.to_str().unwrap()).unwrap();
    std::fs::write(
        &config,
        format!(
            "[agents.a]\ncommand = [{propose_command}]\n\n[agents.b]\ncommand = [{check_command}]\n"
        ),
    )
    .unwrap();
    let log = fx.dir.join("gh.log");
    let mut vars = vec![
        ("PATH", path.as_str()),
        ("SPAR_FAKE_GH_LOG", log.to_str().unwrap()),
    ];
    vars.extend_from_slice(env);

    let (ok, out, err) = spar_with_env(
        &[
            "split",
            "43",
            "--dry-run",
            "--repo",
            fx.work.to_str().unwrap(),
            "--config",
            config.to_str().unwrap(),
        ],
        &fx.work,
        &vars,
    );
    let calls = std::fs::read_to_string(&log)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();
    (ok, format!("{out}\n{err}"), calls)
}

/// Asserts the split check read #43's comments once, from the repository and
/// host in the pull request's address.
#[cfg(unix)]
fn split_marker_read_on_enterprise(calls: &[String]) {
    let reads: Vec<&String> = calls
        .iter()
        .filter(|c| c.contains("issues/43/comments"))
        .collect();
    assert_eq!(
        vec!["api --paginate repos/example/project/issues/43/comments --hostname ghe.example.com"],
        reads,
        "{calls:#?}"
    );
}

/// A public 404 used to stop the split before anything was proposed.
#[test]
#[cfg(unix)]
fn an_enterprise_pr_split_reads_prior_splits_on_its_own_host() {
    let (ok, out, calls) = split_enterprise_pr("splitghe", &[]);

    assert!(ok, "{out}\n{calls:#?}");
    assert!(out.contains("dry run: 2 part(s) proposed"), "{out}");
    assert!(!out.contains("HTTP 404"), "{out}");
    split_marker_read_on_enterprise(&calls);
}

/// A split marker on a public mirror with the same name and number is another
/// pull request's.
#[test]
#[cfg(unix)]
fn an_enterprise_pr_split_ignores_a_mirrors_split_marker() {
    let (ok, out, calls) = split_enterprise_pr("splitghemirror", &[("SPAR_FAKE_MIRROR", "1")]);

    assert!(ok, "{out}\n{calls:#?}");
    assert!(out.contains("dry run: 2 part(s) proposed"), "{out}");
    assert!(!out.contains("already split"), "{out}");
    split_marker_read_on_enterprise(&calls);
}

#[test]
#[cfg(unix)]
fn an_enterprise_pr_split_stops_at_its_own_split_marker() {
    let (ok, out, calls) = split_enterprise_pr("splitghedone", &[("SPAR_FAKE_SPLIT", "1")]);

    assert!(ok, "{out}\n{calls:#?}");
    assert!(out.contains("already split"), "{out}");
    assert!(!out.contains("part(s) proposed"), "{out}");
    split_marker_read_on_enterprise(&calls);
}

/// Unreadable comments on Enterprise stop the split, even with a readable
/// mirror on the default host.
#[test]
#[cfg(unix)]
fn an_enterprise_pr_split_stops_when_its_comments_cannot_be_read() {
    let (ok, out, calls) = split_enterprise_pr(
        "splitghefails",
        &[("SPAR_FAKE_COMMENTS_FAIL", "1"), ("SPAR_FAKE_MIRROR", "1")],
    );

    assert!(!ok, "{out}\n{calls:#?}");
    assert!(
        out.contains("could not read the comments on #43, so whether it has already been split"),
        "{out}"
    );
    assert!(out.contains("HTTP 502: Bad Gateway"), "{out}");
    assert!(!out.contains("already split"), "{out}");
    assert!(!out.contains("part(s) proposed"), "{out}");
    split_marker_read_on_enterprise(&calls);
}

/// The reviews API call that submits `event` on `commit`, as the fake gh logs
/// it, up to where the body begins. The commit is the point: a review that
/// names none is attached to whatever the head is when it arrives.
fn review_post(number: i64, commit: &str, event: &str) -> String {
    format!(
        "api -X POST repos/example/project/pulls/{number}/reviews --hostname github.com -f \
         commit_id={commit} -f event={event} -f body="
    )
}

fn submitted_a_review(log: &str) -> bool {
    log.contains(" -f commit_id=")
}

const CLEAN_REVIEW: &str =
    r#"{"verdict":"approve","next_action":"hand_back","summary":"fine","findings":[]}"#;
const ONE_BLOCKER_REVIEW: &str = r#"{"verdict":"changes_requested","next_action":"hand_back","summary":"one defect","findings":[{"severity":"blocking","title":"Retry loop never terminates","detail":"the guard compares against Some(0)","file":"src/net.rs:88","in_scope":true,"problem":null,"reproduction":null,"impact":null,"expected":null}]}"#;

/// Pull request `number` of example/project on `host`.
fn pr_url(host: &str, number: i64) -> String {
    format!("https://{host}/example/project/pull/{number}")
}

/// Where the review record of example/project's pull request `number` on
/// `host` is kept.
fn record_path(fx: &Fixture, host: &str, number: i64) -> PathBuf {
    fx.work
        .join(".spar")
        .join("state")
        .join(format!("review-{number}@{host}+example+project.json"))
}

fn read_record(fx: &Fixture, number: i64) -> spar::model::ReviewRecord {
    read_record_on(fx, "github.com", number)
}

fn read_record_on(fx: &Fixture, host: &str, number: i64) -> spar::model::ReviewRecord {
    let path = record_path(fx, host, number);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("no review record at {}: {e}", path.display()));
    serde_json::from_str(&text).expect("a review record")
}

fn write_record(fx: &Fixture, number: i64, record: &serde_json::Value) {
    write_record_on(fx, "github.com", number, record);
}

fn write_record_on(fx: &Fixture, host: &str, number: i64, record: &serde_json::Value) {
    let path = record_path(fx, host, number);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, serde_json::to_string_pretty(record).unwrap()).unwrap();
}

/// `spar review --verdict` with the fake pair, from the work tree. Returns
/// success, stdout, and the gh log.
fn review_run(fx: &Fixture, args: &[&str], a: &str, b: &str, gh: &str) -> (bool, String, String) {
    review_run_with(fx, args, a, b, gh, &[], "")
}

/// `review_run`, with more environment for the fakes and more config after the
/// agents.
fn review_run_with(
    fx: &Fixture,
    args: &[&str],
    a: &str,
    b: &str,
    gh: &str,
    env: &[(&str, &str)],
    more_config: &str,
) -> (bool, String, String) {
    let (config, path) = brainstorm_commands(fx, a, b, gh);
    if !more_config.is_empty() {
        let text = std::fs::read_to_string(&config).unwrap();
        std::fs::write(&config, format!("{text}\n{more_config}")).unwrap();
    }
    review_run_configured(fx, args, &config, &path, env)
}

/// `review_run`, with each fake reviewer given a whole shell script instead of
/// an answer, for a reviewer that does something besides answering.
#[cfg(unix)]
fn review_run_scripted(
    fx: &Fixture,
    args: &[&str],
    a: &str,
    b: &str,
    gh: &str,
) -> (bool, String, String) {
    let (config, path) = brainstorm_commands(fx, "", "", gh);
    let bin = fx.dir.join("fake-bin");
    executable(&bin.join("agent-a"), &format!("#!/bin/sh\n{a}\n"));
    executable(&bin.join("agent-b"), &format!("#!/bin/sh\n{b}\n"));
    review_run_configured(fx, args, &config, &path, &[])
}

fn review_run_configured(
    fx: &Fixture,
    args: &[&str],
    config: &Path,
    path: &str,
    env: &[(&str, &str)],
) -> (bool, String, String) {
    let log = fx.dir.join("gh.log");
    let mut argv = vec!["review"];
    argv.extend_from_slice(args);
    argv.extend_from_slice(&["--config", config.to_str().unwrap(), "--repo"]);
    argv.push(fx.work.to_str().unwrap());
    let mut vars = vec![("PATH", path), ("SPAR_FAKE_GH_LOG", log.to_str().unwrap())];
    vars.extend_from_slice(env);
    let (ok, stdout, stderr) = spar_with_env(&argv, &fx.dir, &vars);
    let log = std::fs::read_to_string(&log).unwrap_or_default();
    (ok, format!("{stdout}\n{stderr}"), log)
}

/// A `--depth 1` clone where PR #42 is one commit ahead of `release/current`
/// and nothing joins the two, with a fake `gh` for it. With `recorded`, a
/// posted review of the base tip is on record, so a second look has something
/// to follow.
#[cfg(unix)]
fn shallow_pr_fixture(tag: &str, recorded: bool) -> (Fixture, String) {
    let mut fx = repo(tag);
    git(&fx.work, &["checkout", "-q", "-b", "release/current"]);
    commit(&fx.work, "release.txt", "release\n", "Start the release");
    let release = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    git(&fx.work, &["checkout", "-q", "-b", "feature"]);
    commit(&fx.work, "feature.txt", "feature\n", "Add the feature");
    let head = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    git(
        &fx.work,
        &[
            "push",
            "-q",
            "origin",
            "release/current",
            "feature",
            "HEAD:refs/pull/42/head",
        ],
    );
    git(&fx.work, &["checkout", "-q", "main"]);
    fx.work = shallow_release_clone(&fx);
    if recorded {
        write_record(&fx, 42, &blocking_record(&release));
    }
    let gh = review_gh(42, &head, "someone-else").replace(
        r#""baseRefName":"main""#,
        r#""baseRefName":"release/current""#,
    );
    (fx, gh)
}

/// A reviewer that appends its diff against `release/current` to `diff` and
/// gives `answer` however the diff went.
#[cfg(unix)]
fn diffing_reviewer(fx: &Fixture, answer: &str) -> String {
    format!(
        "git diff --name-only origin/release/current...HEAD >> {dir}/diff 2>&1\n\
         printf '%s\\n' '{answer}'",
        dir = fx.dir.display()
    )
}

/// Both reviewers' diffs failed with `no merge base`, both answered with no
/// findings, and that went up as an approval of the PR head.
#[cfg(unix)]
#[test]
fn a_review_in_a_shallow_clone_without_a_merge_base_submits_no_verdict() {
    let (fx, gh) = shallow_pr_fixture("review-shallow-base", false);
    let agent = diffing_reviewer(&fx, CLEAN_REVIEW);
    let args = ["42", "--verdict"];

    let (ok, out, log) = review_run_scripted(&fx, &args, &agent, &agent, &gh);

    assert!(!ok, "{out}");
    assert!(!fx.dir.join("diff").exists(), "a reviewer ran:\n{out}");
    assert!(
        out.contains(
            "PR #42 and `release/current`, the base selected for it, share no history in this \
             shallow clone"
        ),
        "{out}"
    );
    assert!(out.contains("git fetch --unshallow origin"), "{out}");
    assert!(
        out.contains("PR #42 was not reviewed, and nothing was posted to it."),
        "{out}"
    );
    assert!(!submitted_a_review(&log), "{log}");
    assert!(!log.contains("pr comment"), "{log}");
    assert!(
        !fx.work.join(".spar/state").exists()
            || std::fs::read_dir(fx.work.join(".spar/state"))
                .unwrap()
                .flatten()
                .all(|e| !e.file_name().to_string_lossy().starts_with("review-42")),
        "a verdict was saved"
    );

    // The advice works: with the history fetched, the same review reads the
    // change and approves it.
    git(&fx.work, &["fetch", "-q", "--unshallow", "origin"]);
    let (ok, out, log) = review_run_scripted(&fx, &args, &agent, &agent, &gh);

    assert!(ok, "{out}");
    assert_eq!(
        "feature.txt\nfeature.txt\n",
        std::fs::read_to_string(fx.dir.join("diff")).unwrap(),
        "{out}"
    );
    assert!(submitted_a_review(&log), "{log}");
    assert!(out.contains("approval posted"), "{out}");
}

/// A second look submits a verdict every time, so it is held to the same.
#[cfg(unix)]
#[test]
fn a_second_look_in_a_shallow_clone_without_a_merge_base_submits_no_verdict() {
    let (fx, gh) = shallow_pr_fixture("recheck-shallow-base", true);
    let agent = diffing_reviewer(&fx, RECHECK_FIXED);

    let (ok, out, log) = review_run_scripted(&fx, &["42", "--recheck"], &agent, &agent, &gh);

    assert!(!ok, "{out}");
    assert!(!fx.dir.join("diff").exists(), "a reviewer ran:\n{out}");
    assert!(
        out.contains("PR #42 and `release/current`, the base selected for it, share no history"),
        "{out}"
    );
    assert!(out.contains("git fetch --unshallow origin"), "{out}");
    assert!(
        out.contains("PR #42 was not reviewed, and nothing was posted to it."),
        "{out}"
    );
    assert!(!submitted_a_review(&log), "{log}");
    assert_eq!(0, read_record(&fx, 42).rechecks, "the record moved on");
}

/// `spar review` used to leave nothing behind: not the commit it read, not the
/// points it raised, and never a verdict GitHub would show. A second look needs
/// all three.
#[test]
#[cfg(unix)]
fn review_with_verdict_submits_a_formal_approval_and_leaves_a_record() {
    let fx = repo("reviewverdict");
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/5/head"]);
    let head = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();

    let (ok, out, log) = review_run(
        &fx,
        &["5", "--verdict"],
        CLEAN_REVIEW,
        CLEAN_REVIEW,
        &review_gh(5, &head, "someone-else"),
    );

    assert!(ok, "{out}");
    assert!(
        log.contains(&format!(
            "{}Two independent reviews, nothing blocking a merge.",
            review_post(5, &head, "APPROVE")
        )),
        "{log}"
    );
    assert!(!log.contains("pr comment"), "{log}");
    assert!(out.contains("#5     clean"), "{out}");
    let record = read_record(&fx, 5);
    assert_eq!(head, record.head);
    assert!(record.posted);
    assert_eq!(Some(spar::model::ReviewVerdict::Approve), record.verdict);
    assert!(record.findings.is_empty());
    assert_eq!(0, record.rechecks);
    assert_eq!(20, record.reviewed_at.len(), "{}", record.reviewed_at);
}

/// `spar review <args> --verdict` with clean reviewers, where PR #70 closes
/// `links`. #41 and #42 are issues. #41's branch has PR #70 open from it, and
/// every other open pull request lookup fails. With `reachable` the
/// repository probe answers, so the lookup is an error. Without it the lookup
/// comes back unavailable. Returns success, the output, and the gh log.
#[cfg(unix)]
fn review_after_a_failed_lookup(
    tag: &str,
    args: &[&str],
    links: &str,
    reachable: bool,
) -> (bool, String, String) {
    let fx = repo(tag);
    git(
        &fx.work,
        &["push", "-q", "origin", "HEAD:refs/pull/70/head"],
    );
    let head = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    let probe = if reachable {
        r#"printf '{"name":"project"}\n'"#
    } else {
        "printf 'none of the git remotes configured for this repository point to a known \
         GitHub host\\n' >&2; exit 1"
    };
    let arms = format!(
        r#"  "api repos/{{owner}}/{{repo}}/issues/41"|"api repos/{{owner}}/{{repo}}/issues/42") printf 'issue\n' ;;
  "pr list")
    case "$*" in
      *"--head issue-41 "*) printf '%s\n' '[{{"number":70,"url":"https://github.com/example/project/pull/70","title":"PR 70","baseRefName":"main"}}]' ;;
      *) printf 'gh: Bad Gateway (HTTP 502)\n' >&2; exit 1 ;;
    esac ;;
  "repo view") {probe} ;;
  "issue view") printf '{{"number":%s,"title":"Issue %s","body":"Requirements of local issue %s","state":"OPEN","labels":[],"url":"https://github.com/example/project/issues/%s"}}\n' "$3" "$3" "$3" "$3" ;;
  *) printf 'unexpected gh call"#
    );
    let gh = review_gh(70, &head, "someone-else")
        .replace(
            r#""closingIssuesReferences":[]"#,
            &format!(r#""closingIssuesReferences":{links}"#),
        )
        .replace("  *) printf 'unexpected gh call", &arms);
    let mut argv = args.to_vec();
    argv.push("--verdict");
    review_run(&fx, &argv, CLEAN_REVIEW, CLEAN_REVIEW, &gh)
}

/// PR #70 also closes #41, which it lists first, so a review would be against
/// #41's requirements and its approval could pass a merge gate for #42.
#[cfg(unix)]
#[test]
fn a_named_pr_closing_an_issue_whose_lookup_failed_gets_no_verdict() {
    let links = r#"[{"number":41,"url":"https://github.com/example/project/issues/41"},{"number":42,"url":"https://github.com/example/project/issues/42"}]"#;
    for (tag, reachable) in [
        ("reviewlookuperror", true),
        ("reviewlookupunavailable", false),
    ] {
        let (ok, out, log) = review_after_a_failed_lookup(tag, &["42", "70"], links, reachable);

        assert!(!ok, "{out}");
        assert!(!submitted_a_review(&log), "{log}");
        assert!(!log.contains("pr comment"), "{log}");
        assert!(out.contains("#42    error"), "{out}");
        assert!(out.contains("#70    error"), "{out}");
        assert!(
            out.contains("not reviewed: the pull request lookup failed for #42, which it closes"),
            "{out}"
        );
    }
}

/// The same pull request reached through #41 instead of by number. Reviewed,
/// it would be against #41's requirements, and #42 would go unread.
#[cfg(unix)]
#[test]
fn a_pr_found_through_another_issue_gets_no_verdict_when_it_closes_a_failed_one() {
    let links = r#"[{"number":41,"url":"https://github.com/example/project/issues/41"},{"number":42,"url":"https://github.com/example/project/issues/42"}]"#;
    for (tag, reachable) in [
        ("reviewviaissuelookuperror", true),
        ("reviewviaissuelookupunavailable", false),
    ] {
        let (ok, out, log) = review_after_a_failed_lookup(tag, &["42", "41"], links, reachable);

        assert!(!ok, "{out}");
        assert!(!submitted_a_review(&log), "{log}");
        assert!(!log.contains("pr comment"), "{log}");
        assert!(!log.contains("issue view 41"), "{log}");
        assert!(out.contains("#42    error"), "{out}");
        assert!(out.contains("#70    error"), "{out}");
        assert!(
            out.contains("not reviewed: the pull request lookup failed for #42, which it closes"),
            "{out}"
        );
    }
}

/// Found through #41 and closing only #41, it is reviewed as asked.
#[cfg(unix)]
#[test]
fn a_pr_found_through_another_issue_is_reviewed_when_it_does_not_close_the_failed_one() {
    let links = r#"[{"number":41,"url":"https://github.com/example/project/issues/41"}]"#;
    let (ok, out, log) =
        review_after_a_failed_lookup("reviewviaissueother", &["42", "41"], links, true);

    assert!(!ok, "{out}");
    assert!(submitted_a_review(&log), "{log}");
    assert!(out.contains("#42    error"), "{out}");
    assert!(out.contains("#70    clean"), "{out}");
}

/// A pull request that does not close the issue is reviewed as asked, and the
/// run still fails for the issue it could not look up.
#[cfg(unix)]
#[test]
fn a_failed_issue_lookup_fails_the_review_run() {
    let links = r#"[{"number":41,"url":"https://github.com/example/project/issues/41"}]"#;
    for (tag, reachable) in [
        ("reviewlookuperrorother", true),
        ("reviewlookupunavailableother", false),
    ] {
        let (ok, out, log) = review_after_a_failed_lookup(tag, &["42", "70"], links, reachable);

        assert!(!ok, "{out}");
        assert!(submitted_a_review(&log), "{log}");
        assert!(out.contains("#42    error"), "{out}");
        assert!(out.contains("#70    clean"), "{out}");
    }
}

/// Both reviewers share one checkout and run at the same time. One wrote a
/// repro test, ran it and deleted it, and the other finished while it was
/// still there: the one that finished first was blamed for a file it never
/// made, and a whole review was thrown away over a checkout that ended clean.
#[test]
#[cfg(unix)]
fn a_review_survives_a_file_the_other_reviewer_still_had_open() {
    let fx = repo("reviewneighbour");
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/5/head"]);
    let head = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();

    let (ok, out, log) = review_run_scripted(
        &fx,
        &["5", "--verdict"],
        &format!(
            "sleep 1\nprintf 'repro\\n' > zz-repro.test.txt\nsleep 3\nrm zz-repro.test.txt\nprintf \
             '%s\\n' '{CLEAN_REVIEW}'"
        ),
        &format!("sleep 2\nprintf '%s\\n' '{CLEAN_REVIEW}'"),
        &review_gh(5, &head, "someone-else"),
    );

    assert!(ok, "{out}");
    assert!(out.contains("#5     clean"), "{out}");
    assert!(
        log.contains(&review_post(5, &head, "APPROVE")),
        "{log}\n{out}"
    );
    assert!(
        !out.contains("read-only call changed the worktree"),
        "{out}"
    );
    assert!(!fx.work.join(".spar").join("scratch").exists(), "{out}");
}

/// A reviewer told to keep its scratch in the temporary directory still left
/// a repro test in the checkout. The review it did stands, and the file is
/// moved out where a person can find it rather than ending the run.
#[test]
#[cfg(unix)]
fn a_scratch_file_a_reviewer_leaves_is_moved_aside_and_the_review_stands() {
    let fx = repo("reviewscratch");
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/5/head"]);
    let head = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();

    let (ok, out, log) = review_run_scripted(
        &fx,
        &["5", "--verdict"],
        &format!(
            "mkdir -p tests\nprintf 'repro\\n' > tests/zz-repro.test.txt\nprintf '%s\\n' \
             '{CLEAN_REVIEW}'"
        ),
        &format!("printf '%s\\n' '{CLEAN_REVIEW}'"),
        &review_gh(5, &head, "someone-else"),
    );

    assert!(ok, "{out}");
    assert!(
        log.contains(&review_post(5, &head, "APPROVE")),
        "{log}\n{out}"
    );
    assert!(out.contains("tests/zz-repro.test.txt"), "{out}");
    let scratch = fx.work.join(".spar").join("scratch");
    let runs: Vec<PathBuf> = std::fs::read_dir(&scratch)
        .unwrap_or_else(|e| panic!("nothing set aside at {}: {e}\n{out}", scratch.display()))
        .flatten()
        .map(|entry| entry.path())
        .collect();
    assert_eq!(1, runs.len(), "{runs:?}");
    assert!(
        runs[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("pr-5-"),
        "{runs:?}"
    );
    assert_eq!(
        "repro\n",
        std::fs::read_to_string(runs[0].join("tests/zz-repro.test.txt")).unwrap()
    );
    assert!(!fx.work.join(".spar-worktrees").join("review-5").exists());
}

#[test]
#[cfg(unix)]
fn review_with_verdict_requests_changes_on_a_blocking_finding_and_records_it() {
    let fx = repo("reviewverdictblock");
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/5/head"]);
    let head = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();

    let (ok, out, log) = review_run(
        &fx,
        &["5", "--verdict"],
        ONE_BLOCKER_REVIEW,
        ONE_BLOCKER_REVIEW,
        &review_gh(5, &head, "someone-else"),
    );

    assert!(ok, "{out}");
    assert!(
        log.contains(&format!(
            "{}Two independent reviews.",
            review_post(5, &head, "REQUEST_CHANGES")
        )),
        "{log}"
    );
    assert!(
        log.contains("- Retry loop never terminates (src/net.rs:88) [both]."),
        "{log}"
    );
    assert!(out.contains("#5     reviewed"), "{out}");
    let record = read_record(&fx, 5);
    assert_eq!(
        Some(spar::model::ReviewVerdict::RequestChanges),
        record.verdict
    );
    assert_eq!(1, record.findings.len());
    assert_eq!("Retry loop never terminates", record.findings[0].title);
    assert_eq!(
        spar::model::Standing::Corroborated,
        record.findings[0].standing
    );
    assert!(record.findings[0].blocks());
}

/// GitHub refuses an approval from the account that opened the pull request,
/// so the verdict travels as words in a review comment instead.
#[test]
#[cfg(unix)]
fn review_with_verdict_on_your_own_pull_request_posts_a_comment() {
    let fx = repo("reviewverdictown");
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/5/head"]);
    let head = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();

    let (ok, out, log) = review_run(
        &fx,
        &["5", "--verdict"],
        CLEAN_REVIEW,
        CLEAN_REVIEW,
        &review_gh(5, &head, "viewer"),
    );

    assert!(ok, "{out}");
    assert!(
        log.contains(&format!(
            "{}Verdict: approve.\n\nTwo independent reviews",
            review_post(5, &head, "COMMENT")
        )),
        "{log}"
    );
    assert!(!log.contains("event=APPROVE"), "{log}");
}

/// Without --verdict nothing changes: a comment, as before, and now a record.
#[test]
#[cfg(unix)]
fn a_plain_review_still_comments_and_now_leaves_a_record() {
    let fx = repo("reviewplainrecord");
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/5/head"]);
    let head = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();

    let (ok, out, log) = review_run(
        &fx,
        &["5"],
        CLEAN_REVIEW,
        CLEAN_REVIEW,
        &review_gh(5, &head, "someone-else"),
    );

    assert!(ok, "{out}");
    assert!(
        log.contains("pr comment 5 --body Two independent reviews"),
        "{log}"
    );
    assert!(!submitted_a_review(&log), "{log}");
    let record = read_record(&fx, 5);
    assert!(record.posted);
    assert_eq!(None, record.verdict);
}

/// Pull request 5, on a branch that adds `src/net.rs`, a hundred lines, to
/// main. With `changed`, main has the file already and the branch changes only
/// that line of it. Returns the fixture and the pull request's head.
fn inline_fixture(tag: &str, changed: Option<usize>) -> (Fixture, String) {
    let fx = repo(tag);
    let net = |edit: Option<usize>| -> String {
        (1..=100)
            .map(|n| {
                if Some(n) == edit {
                    format!("changed {n}\n")
                } else {
                    format!("line {n}\n")
                }
            })
            .collect()
    };
    std::fs::create_dir_all(fx.work.join("src")).unwrap();
    if let Some(line) = changed {
        commit(&fx.work, "src/net.rs", &net(None), "net");
        git(&fx.work, &["push", "-q", "origin", "main"]);
        git(&fx.work, &["checkout", "-q", "-b", "feature-5"]);
        commit(&fx.work, "src/net.rs", &net(Some(line)), "change a line");
    } else {
        git(&fx.work, &["checkout", "-q", "-b", "feature-5"]);
        commit(&fx.work, "src/net.rs", &net(None), "net");
    }
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/5/head"]);
    let head = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    (fx, head)
}

const INLINE_POST: &str =
    "api -X POST repos/example/project/pulls/5/reviews --hostname github.com --input -";

fn sent_review(path: &Path) -> serde_json::Value {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("no review was sent on stdin to {}: {e}", path.display()));
    serde_json::from_str(&text).expect("the review sent is JSON")
}

/// A finding on a line the diff shows goes on that line, in the same review as
/// the summary. The summary names it and leaves the detail to the line, so it
/// is not read twice.
#[test]
#[cfg(unix)]
fn a_finding_on_a_line_the_diff_shows_goes_on_that_line() {
    let (fx, head) = inline_fixture("reviewinline", None);
    let sent = fx.dir.join("review.json");

    let (ok, out, log) = review_run_with(
        &fx,
        &["5", "--verdict"],
        ONE_BLOCKER_REVIEW,
        ONE_BLOCKER_REVIEW,
        &review_gh(5, &head, "someone-else"),
        &[("SPAR_FAKE_GH_STDIN", sent.to_str().unwrap())],
        "",
    );

    assert!(ok, "{out}");
    assert!(log.contains(INLINE_POST), "{log}");
    assert!(!submitted_a_review(&log), "one review, not two:\n{log}");
    let review = sent_review(&sent);
    assert_eq!(head, review["commit_id"]);
    assert_eq!("REQUEST_CHANGES", review["event"]);
    let body = review["body"].as_str().unwrap();
    assert!(body.starts_with("Two independent reviews."), "{body}");
    assert!(
        body.contains(
            "needs changing before merge\n- Retry loop never terminates (src/net.rs:88) [both]\n"
        ),
        "{body}"
    );
    assert!(
        !body.contains("the guard compares against Some(0)"),
        "{body}"
    );
    let comments = review["comments"].as_array().unwrap();
    assert_eq!(1, comments.len(), "{review}");
    assert_eq!("src/net.rs", comments[0]["path"]);
    assert_eq!(88, comments[0]["line"]);
    assert_eq!("RIGHT", comments[0]["side"]);
    assert!(comments[0].get("start_line").is_none(), "{review}");
    let said = comments[0]["body"].as_str().unwrap();
    assert!(
        said.starts_with("needs changing before merge: Retry loop never terminates [both]"),
        "{said}"
    );
    assert!(
        said.contains("the guard compares against Some(0)"),
        "{said}"
    );
    assert!(said.contains("<!-- spar:comment -->"), "{said}");
    let record = read_record(&fx, 5);
    assert!(record.posted);
    assert_eq!(head, record.head);
}

/// A line comment can only travel on a review, so without --verdict a finding
/// with a line makes a plain comment review rather than a top level comment.
#[test]
#[cfg(unix)]
fn without_a_verdict_a_finding_with_a_line_makes_a_comment_review() {
    let (fx, head) = inline_fixture("reviewinlineplain", None);
    let sent = fx.dir.join("review.json");

    let (ok, out, log) = review_run_with(
        &fx,
        &["5"],
        ONE_BLOCKER_REVIEW,
        ONE_BLOCKER_REVIEW,
        &review_gh(5, &head, "someone-else"),
        &[("SPAR_FAKE_GH_STDIN", sent.to_str().unwrap())],
        "",
    );

    assert!(ok, "{out}");
    assert!(log.contains(INLINE_POST), "{log}");
    assert!(!log.contains("pr comment"), "{log}");
    let review = sent_review(&sent);
    assert_eq!("COMMENT", review["event"]);
    assert_eq!(1, review["comments"].as_array().unwrap().len(), "{review}");
    let record = read_record(&fx, 5);
    assert!(record.posted);
    assert_eq!(None, record.verdict);
}

/// A finding on a line the diff does not show stays in the summary, and the
/// review goes up exactly as it did before line comments existed.
#[test]
#[cfg(unix)]
fn a_finding_the_diff_does_not_show_leaves_the_review_as_it_was() {
    let (fx, head) = inline_fixture("reviewinlineoutside", Some(5));

    let (ok, out, log) = review_run(
        &fx,
        &["5", "--verdict"],
        ONE_BLOCKER_REVIEW,
        ONE_BLOCKER_REVIEW,
        &review_gh(5, &head, "someone-else"),
    );

    assert!(ok, "{out}");
    assert!(
        log.contains(&format!(
            "{}Two independent reviews.",
            review_post(5, &head, "REQUEST_CHANGES")
        )),
        "{log}"
    );
    assert!(
        log.contains("- Retry loop never terminates (src/net.rs:88) [both]. the guard compares against Some(0)"),
        "{log}"
    );
    assert!(!log.contains("--input"), "{log}");
}

/// GitHub refuses a whole review over one line it will not take. The review
/// then goes up with its full body alone, the detail its line comment would
/// have carried included, and that is one write that succeeded, not a failure
/// and a success.
#[test]
#[cfg(unix)]
fn a_review_whose_line_comments_are_refused_goes_up_with_its_body_alone() {
    let (fx, head) = inline_fixture("reviewinlinerefused", None);
    let sent = fx.dir.join("review.json");

    let (ok, out, log) = review_run_with(
        &fx,
        &["5", "--verdict"],
        ONE_BLOCKER_REVIEW,
        ONE_BLOCKER_REVIEW,
        &review_gh(5, &head, "someone-else"),
        &[
            ("SPAR_FAKE_GH_STDIN", sent.to_str().unwrap()),
            ("SPAR_FAKE_INLINE_FAILS", "1"),
        ],
        "",
    );

    assert!(ok, "{out}");
    let inline_at = log.find(INLINE_POST).expect("the line comments were tried");
    let plain_at = log
        .find(&format!(
            "{}Two independent reviews.",
            review_post(5, &head, "REQUEST_CHANGES")
        ))
        .expect("the body went up alone");
    assert!(inline_at < plain_at, "{log}");
    assert!(
        log[plain_at..].contains("- Retry loop never terminates (src/net.rs:88) [both]. the guard compares against Some(0)"),
        "{log}"
    );
    let tried = sent_review(&sent);
    assert!(
        !tried["body"]
            .as_str()
            .unwrap()
            .contains("the guard compares against Some(0)"),
        "{tried}"
    );
    assert!(out.contains("did not go up"), "{out}");
    assert!(out.contains("Validation Failed"), "{out}");
    assert!(
        out.contains("writes: 1 attempted, 1 succeeded, 0 failed"),
        "{out}"
    );
    assert!(read_record(&fx, 5).posted);
}

/// Only a refusal is final. A gateway error can arrive while GitHub is still
/// saving a review that will land, so sending it again could post it twice: it
/// is reported as a failed write, as a review without line comments would be.
#[test]
#[cfg(unix)]
fn a_review_with_line_comments_lost_to_a_gateway_error_is_not_sent_again() {
    let (fx, head) = inline_fixture("reviewinlinegateway", None);
    let sent = fx.dir.join("review.json");

    let (ok, out, log) = review_run_with(
        &fx,
        &["5", "--verdict"],
        ONE_BLOCKER_REVIEW,
        ONE_BLOCKER_REVIEW,
        &review_gh(5, &head, "someone-else"),
        &[
            ("SPAR_FAKE_GH_STDIN", sent.to_str().unwrap()),
            ("SPAR_FAKE_INLINE_FAILS", "502"),
        ],
        "",
    );

    assert!(!ok, "a failed write is a failed run:\n{out}");
    assert_eq!(1, log.matches(INLINE_POST).count(), "{log}");
    assert!(!submitted_a_review(&log), "sent again:\n{log}");
    assert!(!out.contains("did not go up"), "{out}");
    assert!(out.contains("could not post the review"), "{out}");
    assert!(
        out.contains("writes: 1 attempted, 0 succeeded, 1 failed"),
        "{out}"
    );
    assert!(!read_record(&fx, 5).posted);
}

/// `spar post` with no file, from the fixture's own config, as `--dry-run`.
fn post_dry_run(fx: &Fixture, number: i64) -> (bool, String) {
    let number = number.to_string();
    let config = fx.dir.join("spar.toml");
    let (ok, out, err) = spar_with_path(
        &[
            "post",
            &number,
            "--repo",
            fx.work.to_str().unwrap(),
            "--config",
            config.to_str().unwrap(),
            "--dry-run",
        ],
        &fx.dir,
        &fx.dir.join("fake-bin"),
    );
    (ok, format!("{out}\n{err}"))
}

/// A review that could not be posted is saved whole, as a dry run's is, so
/// `spar post` can send it without the reviewers running again.
#[test]
#[cfg(unix)]
fn a_review_that_could_not_be_posted_is_saved_for_spar_post() {
    let (fx, head) = inline_fixture("reviewpostfailed", None);
    const DETAIL: &str =
        "- Retry loop never terminates (src/net.rs:88) [both]. the guard compares against Some(0)";

    let (ok, out, _) = review_run_with(
        &fx,
        &["5", "--verdict"],
        ONE_BLOCKER_REVIEW,
        ONE_BLOCKER_REVIEW,
        &review_gh(5, &head, "someone-else"),
        &[("SPAR_FAKE_INLINE_FAILS", "502")],
        "",
    );

    assert!(!ok, "{out}");
    assert!(out.contains(DETAIL), "the full summary is printed:\n{out}");
    assert!(out.contains("could not post the review. Saved to"), "{out}");
    assert!(
        out.contains("1 finding would also go on its line in the diff"),
        "{out}"
    );
    assert!(!read_record(&fx, 5).posted);
    let saved = Repo::open(&fx.work, &cfg())
        .unwrap()
        .read_pending_comment(5, &pr_url("github.com", 5))
        .expect("the summary was saved");
    assert!(saved.starts_with("Two independent reviews."), "{saved}");
    assert!(saved.contains(DETAIL), "{saved}");

    let (ok, out) = post_dry_run(&fx, 5);
    assert!(ok, "{out}");
    assert!(out.contains(DETAIL), "{out}");
    assert!(out.contains("would post the above to PR #5"), "{out}");
}

/// `GIT_DIFF_OPTS` widens every hunk git prints past `--unified=3`, which would
/// make a line GitHub does not show look like one a comment can go on, and
/// cost the review every line comment it has when GitHub refuses it.
#[test]
#[cfg(unix)]
fn git_diff_opts_does_not_widen_the_lines_a_finding_can_go_on() {
    // Line 5 changed, so GitHub's diff shows lines 2 to 8, and line 12 only
    // with ten lines of context.
    let (fx, head) = inline_fixture("reviewinlinediffopts", Some(5));
    let review = ONE_BLOCKER_REVIEW.replace("src/net.rs:88", "src/net.rs:12");

    let (ok, out, log) = review_run_with(
        &fx,
        &["5", "--verdict"],
        &review,
        &review,
        &review_gh(5, &head, "someone-else"),
        &[("GIT_DIFF_OPTS", "-u10")],
        "",
    );

    assert!(ok, "{out}");
    assert!(!log.contains("--input"), "{log}");
    assert!(
        log.contains(&format!(
            "{}Two independent reviews.",
            review_post(5, &head, "REQUEST_CHANGES")
        )),
        "{log}"
    );
}

/// `inline_comments = false` keeps every finding in the summary alone.
#[test]
#[cfg(unix)]
fn with_inline_comments_off_every_finding_stays_in_the_summary() {
    let (fx, head) = inline_fixture("reviewinlineoff", None);

    let (ok, out, log) = review_run_with(
        &fx,
        &["5"],
        ONE_BLOCKER_REVIEW,
        ONE_BLOCKER_REVIEW,
        &review_gh(5, &head, "someone-else"),
        &[],
        "[style]\ninline_comments = false\n",
    );

    assert!(ok, "{out}");
    assert!(
        log.contains("pr comment 5 --body Two independent reviews."),
        "{log}"
    );
    assert!(
        log.contains("- Retry loop never terminates (src/net.rs:88) [both]. the guard compares against Some(0)"),
        "{log}"
    );
    assert!(!log.contains("--input"), "{log}");
    assert!(!submitted_a_review(&log), "{log}");
}

/// A dry run posts nothing, line comments included, and says how many
/// findings would have gone on their lines, since the saved summary cannot.
/// What it saves is the full summary, since `spar post` sends no lines.
#[test]
#[cfg(unix)]
fn a_dry_run_says_how_many_findings_would_go_on_their_lines() {
    let (fx, head) = inline_fixture("reviewinlinedry", None);

    let (ok, out, log) = review_run(
        &fx,
        &["5", "--dry-run"],
        ONE_BLOCKER_REVIEW,
        ONE_BLOCKER_REVIEW,
        &review_gh(5, &head, "someone-else"),
    );

    assert!(ok, "{out}");
    assert!(
        out.contains("1 finding would also go on its line in the diff"),
        "{out}"
    );
    assert!(!log.contains("--input"), "{log}");
    assert!(!log.contains("pr comment"), "{log}");
    let saved = Repo::open(&fx.work, &cfg())
        .unwrap()
        .read_pending_comment(5, &pr_url("github.com", 5))
        .expect("the summary was saved");
    assert!(
        saved.contains("- Retry loop never terminates (src/net.rs:88) [both]. the guard compares against Some(0)"),
        "{saved}"
    );
}

const RECHECK_FIXED: &str = r#"{"summary":"holds","rulings":[{"index":1,"outcome":"fixed","reasoning":"line 2 of file.txt now checks the bound"}],"findings":[]}"#;

fn blocking_record(head: &str) -> serde_json::Value {
    serde_json::json!({
        "version": 1,
        "head": head,
        "reviewed_at": "2026-01-01T00:00:00Z",
        "findings": [{
            "title": "Retry loop never terminates",
            "file": "src/net.rs:88",
            "severity": "blocking",
            "detail": "the guard compares against Some(0)",
            "in_scope": true,
            "raised_by": "a and b",
            "standing": "corroborated"
        }],
        "rechecks": 0,
        "verdict": "request_changes",
        "posted": true
    })
}

/// The whole point: a push after a review gets the earlier points ruled on
/// against the new code, and an approval when both reviewers close them.
#[test]
#[cfg(unix)]
fn a_recheck_rules_on_the_earlier_points_and_approves_when_both_say_fixed() {
    let fx = repo("recheckfixed");
    let before = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/9/head"]);
    write_record(&fx, 9, &blocking_record(&before));
    commit(&fx.work, "file.txt", "bounded\n", "check the bound");
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/9/head"]);
    let after = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();

    let (ok, out, log) = review_run(
        &fx,
        &["9", "--recheck"],
        RECHECK_FIXED,
        RECHECK_FIXED,
        &review_gh(9, &after, "someone-else"),
    );

    assert!(ok, "{out}");
    assert!(
        log.contains(&format!(
            "{}Rechecked after 1 new commit (",
            review_post(9, &after, "APPROVE")
        )),
        "{log}"
    );
    assert!(log.contains("). Nothing blocking remains."), "{log}");
    assert!(
        log.contains("addressed\n- Retry loop never terminates (src/net.rs:88). Fixed: line 2 of file.txt now checks the bound"),
        "{log}"
    );
    assert!(out.contains("#9     clean"), "{out}");
    let record = read_record(&fx, 9);
    assert_eq!(after, record.head);
    assert_eq!(1, record.rechecks);
    assert!(record.findings.is_empty());
    assert_eq!(Some(spar::model::ReviewVerdict::Approve), record.verdict);
    assert_ne!("2026-01-01T00:00:00Z", record.reviewed_at);
}

/// One reviewer still seeing the point keeps it open, and changes stay
/// requested with the point named.
#[test]
#[cfg(unix)]
fn a_recheck_keeps_a_point_open_when_one_reviewer_still_sees_it() {
    let fx = repo("recheckopen");
    let before = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/9/head"]);
    write_record(&fx, 9, &blocking_record(&before));
    commit(&fx.work, "file.txt", "half done\n", "try the bound");
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/9/head"]);
    let after = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    let still_open = r#"{"summary":"no","rulings":[{"index":1,"outcome":"open","reasoning":"the guard still compares against Some(0)"}],"findings":[]}"#;

    let (ok, out, log) = review_run(
        &fx,
        &["9", "--recheck"],
        RECHECK_FIXED,
        still_open,
        &review_gh(9, &after, "someone-else"),
    );

    assert!(ok, "{out}");
    assert!(
        log.contains(&format!(
            "{}Rechecked after 1 new commit (",
            review_post(9, &after, "REQUEST_CHANGES")
        )),
        "{log}"
    );
    assert!(log.contains("One point still blocks a merge."), "{log}");
    assert!(
        log.contains("still open\n- Retry loop never terminates (src/net.rs:88) [both]. the guard compares against Some(0). B still sees it: the guard still compares against Some(0)"),
        "{log}"
    );
    assert!(out.contains("#9     reviewed"), "{out}");
    assert!(
        out.contains("Retry loop never terminates is still open"),
        "{out}"
    );
    let record = read_record(&fx, 9);
    assert_eq!(1, record.rechecks);
    assert_eq!(1, record.findings.len());
    assert_eq!(
        Some(spar::model::ReviewVerdict::RequestChanges),
        record.verdict
    );
}

/// A second look puts a new point on its line and names it in the summary,
/// and an earlier point still open reads as it always has, since it is not
/// put on a line again.
#[test]
#[cfg(unix)]
fn a_recheck_names_a_new_point_on_its_line_and_keeps_an_open_one_whole() {
    let (fx, before) = inline_fixture("recheckinline", None);
    write_record(&fx, 5, &blocking_record(&before));
    commit(&fx.work, "file.txt", "half done\n", "try the bound");
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/5/head"]);
    let after = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    let sent = fx.dir.join("review.json");
    let answer = r#"{"summary":"no","rulings":[{"index":1,"outcome":"open","reasoning":"the guard still compares against Some(0)"}],"findings":[{"severity":"blocking","title":"Timeout is never read","detail":"the field is set and never used","file":"src/net.rs:40","in_scope":true,"problem":null,"reproduction":null,"impact":null,"expected":null}]}"#;

    let (ok, out, log) = review_run_with(
        &fx,
        &["5", "--recheck"],
        answer,
        answer,
        &review_gh(5, &after, "someone-else"),
        &[("SPAR_FAKE_GH_STDIN", sent.to_str().unwrap())],
        "",
    );

    assert!(ok, "{out}");
    assert!(log.contains(INLINE_POST), "{log}");
    let review = sent_review(&sent);
    assert_eq!(after, review["commit_id"]);
    let body = review["body"].as_str().unwrap();
    assert!(body.starts_with("Rechecked after 1 new commit ("), "{body}");
    assert!(
        body.contains("still open\n- Retry loop never terminates (src/net.rs:88) [both]. the guard compares against Some(0)"),
        "{body}"
    );
    assert!(
        body.contains("new since the last review\n\nneeds changing before merge\n- Timeout is never read (src/net.rs:40) [both]"),
        "{body}"
    );
    assert!(!body.contains("the field is set and never used"), "{body}");
    let comments = review["comments"].as_array().unwrap();
    assert_eq!(1, comments.len(), "{review}");
    assert_eq!(40, comments[0]["line"]);
    let said = comments[0]["body"].as_str().unwrap();
    assert!(said.contains("the field is set and never used"), "{said}");
    assert_eq!(1, read_record(&fx, 5).rechecks);
}

/// A second look that could not be posted is saved whole for `spar post`, and
/// the first look's record stays, so the next trigger looks again.
#[test]
#[cfg(unix)]
fn a_recheck_that_could_not_be_posted_is_saved_for_spar_post() {
    let (fx, before) = inline_fixture("recheckpostfailed", None);
    write_record(&fx, 5, &blocking_record(&before));
    commit(&fx.work, "file.txt", "half done\n", "try the bound");
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/5/head"]);
    let after = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    let answer = r#"{"summary":"no","rulings":[{"index":1,"outcome":"open","reasoning":"the guard still compares against Some(0)"}],"findings":[{"severity":"blocking","title":"Timeout is never read","detail":"the field is set and never used","file":"src/net.rs:40","in_scope":true,"problem":null,"reproduction":null,"impact":null,"expected":null}]}"#;
    const DETAIL: &str =
        "- Timeout is never read (src/net.rs:40) [both]. the field is set and never used";

    let (ok, out, _) = review_run_with(
        &fx,
        &["5", "--recheck"],
        answer,
        answer,
        &review_gh(5, &after, "someone-else"),
        &[("SPAR_FAKE_INLINE_FAILS", "502")],
        "",
    );

    assert!(!ok, "{out}");
    assert!(out.contains(DETAIL), "the full summary is printed:\n{out}");
    assert!(out.contains("could not post the review. Saved to"), "{out}");
    let record = read_record(&fx, 5);
    assert_eq!(before, record.head);
    assert_eq!(0, record.rechecks);
    let saved = Repo::open(&fx.work, &cfg())
        .unwrap()
        .read_pending_comment(5, &pr_url("github.com", 5))
        .expect("the second look was saved");
    assert!(
        saved.starts_with("Rechecked after 1 new commit ("),
        "{saved}"
    );
    assert!(saved.contains(DETAIL), "{saved}");

    let (ok, out) = post_dry_run(&fx, 5);
    assert!(ok, "{out}");
    assert!(out.contains(DETAIL), "{out}");
}

/// Nothing moved and nobody spoke: no agent runs, nothing is posted, and the
/// run says so.
#[test]
#[cfg(unix)]
fn a_recheck_with_nothing_new_runs_no_agent_and_reports_clean() {
    let fx = repo("recheckquiet");
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/9/head"]);
    let head = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    let mut record = blocking_record(&head);
    record["findings"] = serde_json::json!([]);
    write_record(&fx, 9, &record);

    let (ok, out, log) = review_run(
        &fx,
        &["9", "--recheck"],
        "exit 1",
        "exit 1",
        &review_gh(9, &head, "someone-else"),
    );

    assert!(ok, "{out}");
    assert!(out.contains("#9     clean"), "{out}");
    assert!(out.contains("nothing changed since the review at"), "{out}");
    assert!(!submitted_a_review(&log), "{log}");
    assert!(!log.contains("pr comment"), "{log}");
    assert_eq!(0, read_record(&fx, 9).rechecks);
}

/// A record left by a dry run has findings nobody has read, so a second look
/// at it would ask the author about points they were never told. A first look
/// happens instead.
#[test]
#[cfg(unix)]
fn a_recheck_without_a_posted_review_on_record_reviews_afresh() {
    let fx = repo("recheckunposted");
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/9/head"]);
    let head = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    let mut record = blocking_record(&head);
    record["posted"] = serde_json::json!(false);
    write_record(&fx, 9, &record);

    let (ok, out, log) = review_run(
        &fx,
        &["9", "--recheck", "--verdict"],
        CLEAN_REVIEW,
        CLEAN_REVIEW,
        &review_gh(9, &head, "someone-else"),
    );

    assert!(ok, "{out}");
    assert!(out.contains("never posted"), "{out}");
    assert!(
        log.contains(&format!(
            "{}Two independent reviews",
            review_post(9, &head, "APPROVE")
        )),
        "{log}"
    );
    assert!(read_record(&fx, 9).posted);
}

/// The second half of #326: a posted record of the Enterprise repository's
/// #9, and a second look at the github.com mirror's #9 from the same
/// checkout. The mirror gets a first look, and none of the Enterprise
/// record's findings, nor an unscoped `review-9.json`'s, go into it.
#[test]
#[cfg(unix)]
fn a_recheck_never_reads_another_repositorys_review_record() {
    let fx = repo("recheckmirror");
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/9/head"]);
    let head = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    let mut record = blocking_record("0000000");
    record["findings"][0]["title"] = serde_json::json!("Private finding title");
    write_record_on(&fx, "ghe.example.com", 9, &record);
    std::fs::write(
        fx.work.join(".spar/state/review-9.json"),
        serde_json::to_string(&record).unwrap(),
    )
    .unwrap();

    let (ok, out, log) = review_run(
        &fx,
        &["9", "--recheck", "--verdict"],
        CLEAN_REVIEW,
        CLEAN_REVIEW,
        &review_gh(9, &head, "someone-else"),
    );

    assert!(ok, "{out}");
    assert!(out.contains("no review on record"), "{out}");
    assert!(out.contains("is from an older spar"), "{out}");
    assert!(!log.contains("Private finding title"), "{log}");
    assert!(
        log.contains(&format!(
            "{}Two independent reviews",
            review_post(9, &head, "APPROVE")
        )),
        "{log}"
    );
    assert!(read_record(&fx, 9).posted);
    assert_eq!(
        "0000000",
        read_record_on(&fx, "ghe.example.com", 9).head,
        "the Enterprise record is left as it was"
    );
}

/// A fake `gh` for a second look at pull request `number` on an Enterprise
/// host, with head `head` and github.com as gh's default host. github.com has
/// no such pull request, so anything asked of it is a 404. On the Enterprise
/// host alice replied in a review thread after the review on record.
/// `SPAR_FAKE_GRAPHQL_FAILS=1` refuses the threads query there, so the reply
/// can only be read from the inline comments, and `SPAR_FAKE_COMMENTS_FAIL=1`
/// fails the read of the top level comments.
fn enterprise_recheck_gh(number: i64, head: &str) -> String {
    format!(
        r#"set -eu
printf '%s\n' "$*" >> "$SPAR_FAKE_GH_LOG"
case "$*" in
  "repo view --json url --jq .url") printf 'https://ghe.example.com/example/project\n' ;;
  "api repos/{{owner}}/{{repo}}/issues/{number} --jq "*"--hostname ghe.example.com") printf 'pr\n' ;;
  "pr view {number} --json author") printf '%s\n' '{{"author":{{"login":"someone-else"}}}}' ;;
  "pr view {number} --json headRefOid") printf '%s\n' '{{"headRefOid":"{head}"}}' ;;
  "pr view {number} "*) printf '%s\n' '{{"number":{number},"url":"https://ghe.example.com/example/project/pull/{number}","title":"PR {number}","body":"","headRefName":"feature-{number}","baseRefName":"main","state":"OPEN","closingIssuesReferences":[],"isCrossRepository":false}}' ;;
  "api user --hostname ghe.example.com --jq .login") printf 'viewer\n' ;;
  "api graphql --paginate --hostname ghe.example.com -f owner=example -f repo=project -F number={number} "*)
    if [ "${{SPAR_FAKE_GRAPHQL_FAILS:-}}" = 1 ]; then printf 'gh: Something went wrong\n' >&2; exit 1; fi
    printf '%s\n' '{{"data":{{"repository":{{"pullRequest":{{"reviewThreads":{{"pageInfo":{{"hasNextPage":false,"endCursor":null}},"nodes":[{{"id":"T1","isResolved":false,"viewerCanResolve":true,"path":"src/net.rs","line":88,"comments":{{"totalCount":1,"nodes":[{{"id":"c11","databaseId":11,"body":"Bounded now.","createdAt":"2026-02-01T00:00:00Z","authorAssociation":"CONTRIBUTOR","author":{{"login":"alice","__typename":"User"}}}}]}}}}]}}}}}}}}}}' ;;
  "api --paginate repos/example/project/pulls/{number}/comments --hostname ghe.example.com")
    printf '%s\n' '[{{"id":11,"body":"Bounded now.","created_at":"2026-02-01T00:00:00Z","path":"src/net.rs","line":88,"author_association":"CONTRIBUTOR","user":{{"login":"alice","type":"User"}}}}]' ;;
  "api --paginate repos/example/project/pulls/{number}/reviews --hostname ghe.example.com") printf '[]\n' ;;
  "api --paginate repos/example/project/issues/{number}/comments --hostname ghe.example.com")
    if [ "${{SPAR_FAKE_COMMENTS_FAIL:-}}" = 1 ]; then printf 'gh: Bad Gateway (HTTP 502)\n' >&2; exit 1; fi
    printf '[]\n' ;;
  "api -X POST repos/example/project/pulls/{number}/reviews --hostname ghe.example.com "*) : ;;
  *"--hostname ghe.example.com"*) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
  "api "*) printf 'gh: Not Found (HTTP 404)\n' >&2; exit 1 ;;
  *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
esac"#
    )
}

/// `spar review 5 --recheck` after a push, on a pull request with a posted
/// review on record, against `enterprise_recheck_gh`.
fn enterprise_recheck(tag: &str, env: &[(&str, &str)]) -> (Fixture, bool, String, String) {
    let fx = repo(tag);
    let before = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/5/head"]);
    write_record_on(&fx, "ghe.example.com", 5, &blocking_record(&before));
    commit(&fx.work, "file.txt", "bounded\n", "check the bound");
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/5/head"]);
    let after = git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    let (ok, out, log) = review_run_with(
        &fx,
        &["5", "--recheck"],
        RECHECK_FIXED,
        RECHECK_FIXED,
        &enterprise_recheck_gh(5, &after),
        env,
        "",
    );
    (fx, ok, out, log)
}

/// That nothing a second look asked went to gh's default host.
fn asked_enterprise_only(log: &str) {
    for line in log.lines().filter(|l| l.starts_with("api ")) {
        assert!(line.contains("--hostname ghe.example.com"), "{line}\n{log}");
    }
}

/// A second look at an Enterprise pull request reads the replies on that host
/// and in that repository. It used to read them from gh's default host, where
/// a 404 stopped it before it could post, and where a pull request with the
/// same name and number would have answered for this one.
#[test]
#[cfg(unix)]
fn an_enterprise_recheck_reads_replies_on_its_own_host() {
    let (_fx, ok, out, log) = enterprise_recheck("recheckghe", &[]);

    assert!(ok, "{out}\n{log}");
    assert!(out.contains("new commits and 1 response since"), "{out}");
    for read in [
        "api user --hostname ghe.example.com --jq .login",
        "api graphql --paginate --hostname ghe.example.com -f owner=example -f repo=project -F \
         number=5 ",
        "api --paginate repos/example/project/pulls/5/reviews --hostname ghe.example.com",
        "api --paginate repos/example/project/issues/5/comments --hostname ghe.example.com",
        "api -X POST repos/example/project/pulls/5/reviews --hostname ghe.example.com ",
    ] {
        assert!(log.contains(read), "{read}\n{log}");
    }
    asked_enterprise_only(&log);
}

/// When the threads query is refused, the inline comments it falls back to
/// come from the same host and repository.
#[test]
#[cfg(unix)]
fn an_enterprise_recheck_falls_back_to_inline_comments_on_its_own_host() {
    let (_fx, ok, out, log) =
        enterprise_recheck("recheckgherest", &[("SPAR_FAKE_GRAPHQL_FAILS", "1")]);

    assert!(ok, "{out}\n{log}");
    assert!(out.contains("new commits and 1 response since"), "{out}");
    assert!(
        log.contains(
            "api --paginate repos/example/project/pulls/5/comments --hostname ghe.example.com"
        ),
        "{log}"
    );
    asked_enterprise_only(&log);
}

/// A failed read of the replies on the Enterprise host stops the second look
/// before anything is posted, and the record stays for the next try.
#[test]
#[cfg(unix)]
fn an_enterprise_recheck_stops_when_its_own_host_cannot_be_read() {
    let (fx, ok, out, log) =
        enterprise_recheck("recheckghefails", &[("SPAR_FAKE_COMMENTS_FAIL", "1")]);

    assert!(!ok, "{out}");
    assert!(out.contains("HTTP 502"), "{out}");
    assert!(!log.contains("api -X"), "{log}");
    assert_eq!(0, read_record_on(&fx, "ghe.example.com", 5).rechecks);
    asked_enterprise_only(&log);
}

// ---------------------------------------------------------------------------
// Reviewing after the merge
// ---------------------------------------------------------------------------

/// A fake `gh` for pull request `number`, reported in `state` with GitHub's
/// compared base, head, and merge commit. `pr list` answers with
/// `$SPAR_FAKE_MERGED`, and anything that would write fails the test.
fn merged_gh(number: i64, state: &str, base: &str, head: &str, merge: &str) -> String {
    format!(
        r#"set -eu
printf '%s\n' "$*" >> "$SPAR_FAKE_GH_LOG"
case "$1 $2" in
  "pr view") printf '%s\n' '{{"number":{number},"url":"https://github.com/example/project/pull/{number}","title":"PR {number}","body":"","headRefName":"feature-{number}","baseRefName":"main","state":"{state}","closingIssuesReferences":[],"isCrossRepository":false,"baseRefOid":"{base}","headRefOid":"{head}","mergeCommit":{{"oid":"{merge}"}},"mergedAt":"2026-11-29T05:21:19Z"}}' ;;
  "pr list") printf '%s\n' "${{SPAR_FAKE_MERGED:-[]}}" ;;
  "api repos/{{owner}}/{{repo}}/issues/{number}") printf 'pr\n' ;;
  *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
esac"#
    )
}

/// Pull request #5 squash merged into main, with a later commit on main after
/// it: the seed it was compared against, its head, the commit it merged as,
/// and where main is now.
struct Merged {
    seed: String,
    head: String,
    merge: String,
    tip: String,
}

fn squash_merged(fx: &Fixture) -> Merged {
    let rev = |what: &str| git(&fx.work, &["rev-parse", what]).trim().to_string();
    let seed = rev("HEAD");
    git(&fx.work, &["checkout", "-q", "-b", "feature-5"]);
    commit(&fx.work, "lib.txt", "one\n", "add lib");
    let head = rev("HEAD");
    git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/5/head"]);
    git(&fx.work, &["checkout", "-q", "main"]);
    commit(&fx.work, "lib.txt", "one\n", "add lib (#5)");
    let merge = rev("HEAD");
    commit(&fx.work, "later.txt", "later\n", "a later change");
    let tip = rev("HEAD");
    git(&fx.work, &["push", "-q", "origin", "main"]);
    Merged {
        seed,
        head,
        merge,
        tip,
    }
}

/// Both fake reviewers answer `answer`, and say what they were asked and
/// which commit they were reading, in `prompts.txt` and `heads.txt`.
fn merged_run(
    fx: &Fixture,
    args: &[&str],
    answer: &str,
    gh: &str,
    env: &[(&str, &str)],
) -> (bool, String, String) {
    let (config, path) = brainstorm_commands(fx, "", "", gh);
    let bin = fx.dir.join("fake-bin");
    let prompts = fx.dir.join("prompts.txt");
    let heads = fx.dir.join("heads.txt");
    let script = format!(
        "#!/bin/sh\nfor last; do :; done\nprintf '%s\\n' \"$last\" >> '{}'\ngit rev-parse \
         HEAD >> '{}'\nprintf '%s\\n' '{answer}'\n",
        prompts.display(),
        heads.display()
    );
    let mut agents = String::new();
    for name in ["a", "b"] {
        let agent = bin.join(format!("agent-{name}"));
        executable(&agent, &script);
        let command = serde_json::to_string(agent.to_str().unwrap()).unwrap();
        agents.push_str(&format!(
            "[agents.{name}]\ncommand = [{command}, \"{{prompt}}\"]\n\n"
        ));
    }
    std::fs::write(&config, agents).unwrap();
    let mut argv = vec!["--merged"];
    argv.extend_from_slice(args);
    review_run_configured(fx, &argv, &config, &path, env)
}

fn merged_record(fx: &Fixture, number: i64) -> Option<serde_json::Value> {
    let path = fx
        .work
        .join(".spar")
        .join("state")
        .join(format!("merged-review-{number}.json"));
    let text = std::fs::read_to_string(path).ok()?;
    Some(serde_json::from_str(&text).expect("a merged review record"))
}

/// Nothing a review after the merge does goes on the pull request.
fn wrote_to_github(log: &str) -> bool {
    log.lines().any(|line| {
        [
            "pr comment",
            "pr review",
            "api -X",
            "issue create",
            "issue comment",
        ]
        .iter()
        .any(|write| line.starts_with(write))
    })
}

/// A finding both reviewers make about a merged pull request is recorded as a
/// follow-up, read against main as it is now rather than as it was when the
/// pull request merged, and the pull request itself is never written to.
#[test]
#[cfg(unix)]
fn a_merged_pull_request_is_read_against_main_now_and_its_findings_recorded() {
    let fx = repo("mergedreview");
    let m = squash_merged(&fx);

    let (ok, out, log) = merged_run(
        &fx,
        &["5"],
        ONE_BLOCKER_REVIEW,
        &merged_gh(5, "MERGED", &m.seed, &m.head, &m.merge),
        &[],
    );

    assert!(ok, "{out}");
    assert!(!wrote_to_github(&log), "{log}");
    assert!(out.contains("#5     reviewed"), "{out}");
    let heads = std::fs::read_to_string(fx.dir.join("heads.txt")).unwrap();
    assert!(
        heads.lines().all(|line| line.trim() == m.tip),
        "{heads}\nexpected every reviewer at {}",
        m.tip
    );
    let prompts = std::fs::read_to_string(fx.dir.join("prompts.txt")).unwrap();
    assert!(
        prompts.contains(&format!("`git diff {} {}`", &m.seed[..7], &m.head[..7])),
        "{prompts}"
    );
    assert!(
        prompts.contains(&format!("merged as {}", &m.merge[..7])),
        "{prompts}"
    );

    let queue = std::fs::read_to_string(fx.work.join(".spar").join("followups.md")).unwrap();
    assert!(queue.contains("## Retry loop never terminates"), "{queue}");
    assert!(
        queue.contains(&format!(
            "Found reviewing #5 after it merged, against `main` at {}; both reviewers raised \
             this independently.",
            &m.tip[..7]
        )),
        "{queue}"
    );
    assert!(
        queue.contains(&format!("At `src/net.rs:88` in `main` at {}.", &m.tip[..7])),
        "{queue}"
    );

    let record = merged_record(&fx, 5).expect("a record of the review");
    assert_eq!(m.merge, record["merge_commit"]);
    assert_eq!(m.tip, record["read_at"]);
    assert_eq!("main", record["base"]);
    assert_eq!(1, record["findings"].as_array().unwrap().len());
    assert_eq!(
        "note: Retry loop never terminates",
        record["recorded"][0].as_str().unwrap()
    );

    // The head was held only while it was read, and the checkout is gone.
    assert_eq!(
        "",
        git(&fx.work, &["for-each-ref", "refs/spar/"]).trim(),
        "{out}"
    );
    assert_eq!(
        1,
        git(&fx.work, &["worktree", "list"]).lines().count(),
        "{out}"
    );
}

/// A dry run records nothing and leaves no record, so a sweep still takes it,
/// and keeps what it would have recorded as a queue `spar followup` can file.
#[test]
#[cfg(unix)]
fn a_dry_run_after_the_merge_records_nothing_and_keeps_a_queue() {
    let fx = repo("mergeddry");
    let m = squash_merged(&fx);

    let (ok, out, log) = merged_run(
        &fx,
        &["5", "--dry-run"],
        ONE_BLOCKER_REVIEW,
        &merged_gh(5, "MERGED", &m.seed, &m.head, &m.merge),
        &[],
    );

    assert!(ok, "{out}");
    assert!(!wrote_to_github(&log), "{log}");
    assert!(out.contains("would record"), "{out}");
    assert!(!fx.work.join(".spar").join("followups.md").exists());
    assert!(merged_record(&fx, 5).is_none());
    let draft = fx.work.join(".spar").join("reviews").join("merged-5.md");
    let saved = std::fs::read_to_string(&draft).unwrap();
    assert!(saved.contains("## Retry loop never terminates"), "{saved}");
    assert!(out.contains("spar followup --file"), "{out}");
}

/// Both reviewers trace one defect into a dependency's own code, hosted at
/// `repository`.
fn upstream_review(repository: &str) -> String {
    format!(
        r#"{{"verdict":"changes_requested","next_action":"hand_back","summary":"one defect","findings":[{{"severity":"blocking","title":"Header parser drops the last header","detail":"the parser stops one line early","file":"src/net.rs:88","in_scope":false,"problem":"`parse_headers` returns before the final line, as #3 also saw.","reproduction":"1. Parse two headers.","impact":"Requests lose a header.","expected":"Every header is kept.","upstream":{{"package":"headerlib","repository":"{repository}","version":"2.1.0"}}}}]}}"#
    )
}

/// `merged_gh`, in a checkout of example/project, answering for a sibling
/// project example/widget: whether you can push there, from
/// `$SPAR_FAKE_PUSH`, how widely each is seen, public unless
/// `$SPAR_FAKE_VISIBILITY` says otherwise for example/project, an empty
/// search, and the issue it files.
fn upstream_gh(m: &Merged) -> String {
    merged_gh(5, "MERGED", &m.seed, &m.head, &m.merge).replace(
        "  *) printf 'unexpected gh call",
        r#"  "repo view") printf '%s\n' 'example/project' ;;
  "api repos/example/project") printf '%s\n' "${SPAR_FAKE_VISIBILITY:-public}" ;;
  "api repos/example/widget") case "$*" in
      *.visibility) printf '%s\n' "${SPAR_FAKE_SIBLING_VISIBILITY:-public}" ;;
      *) printf '%s\n' "${SPAR_FAKE_PUSH:-true}" ;;
    esac ;;
  "issue list") printf '%s\n' '[]' ;;
  "issue create") printf '%s\n' 'https://github.com/example/widget/issues/12' ;;
  *) printf 'unexpected gh call"#,
    )
}

/// A defect in a dependency somebody else maintains is not filed on their
/// tracker, and not queued as this repository's follow-up either. It is noted
/// with what anyone reporting it needs and why it was not filed.
#[test]
#[cfg(unix)]
fn a_defect_in_a_stranger_s_dependency_is_noted_for_upstream() {
    let fx = repo("upstreamnote");
    let m = squash_merged(&fx);

    let (ok, out, log) = merged_run(
        &fx,
        &["5"],
        &upstream_review("git+https://github.com/stranger/headerlib.git"),
        &upstream_gh(&m),
        &[],
    );

    assert!(ok, "{out}");
    assert!(!wrote_to_github(&log), "{log}");
    assert!(!log.contains("api repos/stranger"), "{log}");
    assert!(!fx.work.join(".spar").join("followups.md").exists());
    let notes = std::fs::read_to_string(fx.work.join(".spar").join("upstream.md")).unwrap();
    for line in [
        "## headerlib: Header parser drops the last header",
        "Dependency: `headerlib` 2.1.0",
        "Repository: https://github.com/stranger/headerlib",
        "Not filed there: stranger/headerlib is not under this repository's owner",
        "## Problem",
        "Found reviewing #5 after it merged",
    ] {
        assert!(notes.contains(line), "{line}\n{notes}");
    }
    assert!(
        out.contains("upstream note: headerlib: Header parser drops the last header"),
        "{out}"
    );
    let record = merged_record(&fx, 5).expect("a record of the review");
    assert_eq!(
        "note: headerlib: Header parser drops the last header",
        record["recorded"][0].as_str().unwrap()
    );
}

/// A project under this repository's owner that you can push to gets the
/// issue on its own tracker, with this repository named in every reference,
/// since a bare #5 there is that project's #5.
#[test]
#[cfg(unix)]
fn a_defect_in_a_sibling_project_is_filed_on_its_tracker() {
    let fx = repo("upstreamfile");
    let m = squash_merged(&fx);

    let (ok, out, log) = merged_run(
        &fx,
        &["5"],
        &upstream_review("https://github.com/example/widget"),
        &upstream_gh(&m),
        &[],
    );

    assert!(ok, "{out}\n{log}");
    assert!(
        log.contains("api repos/example/widget --hostname github.com --jq .permissions.push"),
        "{log}"
    );
    assert!(
        log.contains(
            "issue create --repo github.com/example/widget --title Header parser drops the last \
             header --body"
        ),
        "{log}"
    );
    for said in [
        "as example/project#3 also saw",
        "Seen with version 2.1.0.",
        "Found reviewing example/project#5 after it merged",
    ] {
        assert!(log.contains(said), "{said}\n{log}");
    }
    assert!(!log.contains("reviewing #5"), "{log}");
    assert!(!log.contains("issue create --title"), "{log}");
    assert!(!fx.work.join(".spar").join("followups.md").exists());
    assert!(!fx.work.join(".spar").join("upstream.md").exists());
    assert!(
        out.contains("upstream https://github.com/example/widget/issues/12"),
        "{out}"
    );
}

/// A dry run's draft cannot say which project a finding belongs to, and
/// `spar followup --file` would file it here, so one traced into a dependency
/// stays out of it.
#[test]
#[cfg(unix)]
fn a_dry_run_leaves_a_dependency_s_defect_out_of_its_draft() {
    let fx = repo("upstreamdry");
    let m = squash_merged(&fx);

    let (ok, out, log) = merged_run(
        &fx,
        &["5", "--dry-run"],
        &upstream_review("git+https://github.com/stranger/headerlib.git"),
        &upstream_gh(&m),
        &[],
    );

    assert!(ok, "{out}");
    assert!(!wrote_to_github(&log), "{log}");
    assert!(
        out.contains("1 finding traced into a dependency left out of the draft"),
        "{out}"
    );
    let draft = fx.work.join(".spar").join("reviews").join("merged-5.md");
    assert!(!draft.exists());
}

/// The owner rule asks GitHub first. A sibling you cannot push to, which is
/// every sibling on an organisation you only contribute to, is noted rather
/// than filed on.
#[test]
#[cfg(unix)]
fn a_sibling_project_you_cannot_push_to_is_noted_rather_than_filed_on() {
    let fx = repo("upstreamnopush");
    let m = squash_merged(&fx);

    let (ok, out, log) = merged_run(
        &fx,
        &["5"],
        &upstream_review("https://github.com/example/widget"),
        &upstream_gh(&m),
        &[("SPAR_FAKE_PUSH", "false")],
    );

    assert!(ok, "{out}");
    assert!(!wrote_to_github(&log), "{log}");
    let notes = std::fs::read_to_string(fx.work.join(".spar").join("upstream.md")).unwrap();
    assert!(
        notes.contains("GitHub did not say you can push to it"),
        "{notes}"
    );
}

/// A report names this repository's code, so the owner rule does not carry
/// one from a private checkout onto a public sibling's tracker.
#[test]
#[cfg(unix)]
fn a_private_checkout_notes_rather_than_files_on_a_public_sibling() {
    let fx = repo("upstreamprivate");
    let m = squash_merged(&fx);

    let (ok, out, log) = merged_run(
        &fx,
        &["5"],
        &upstream_review("https://github.com/example/widget"),
        &upstream_gh(&m),
        &[("SPAR_FAKE_VISIBILITY", "private")],
    );

    assert!(ok, "{out}");
    assert!(!wrote_to_github(&log), "{log}");
    let notes = std::fs::read_to_string(fx.work.join(".spar").join("upstream.md")).unwrap();
    assert!(
        notes.contains("may be seen by people who cannot see this repository"),
        "{notes}"
    );
}

/// Each private repository has its own collaborators, so a private sibling is
/// not taken to share this private checkout's readers.
#[test]
#[cfg(unix)]
fn a_private_checkout_notes_rather_than_files_on_a_private_sibling() {
    let fx = repo("upstreamprivatesibling");
    let m = squash_merged(&fx);

    let (ok, out, log) = merged_run(
        &fx,
        &["5"],
        &upstream_review("https://github.com/example/widget"),
        &upstream_gh(&m),
        &[
            ("SPAR_FAKE_VISIBILITY", "private"),
            ("SPAR_FAKE_SIBLING_VISIBILITY", "private"),
        ],
    );

    assert!(ok, "{out}");
    assert!(!wrote_to_github(&log), "{log}");
    let notes = std::fs::read_to_string(fx.work.join(".spar").join("upstream.md")).unwrap();
    assert!(
        notes.contains("may be seen by people who cannot see this repository"),
        "{notes}"
    );
}

/// Two reviewers that find nothing leave a clean result, a record, and no
/// follow-ups.
#[test]
#[cfg(unix)]
fn a_merged_pull_request_with_nothing_still_wrong_is_clean() {
    let fx = repo("mergedclean");
    let m = squash_merged(&fx);

    let (ok, out, log) = merged_run(
        &fx,
        &["5"],
        CLEAN_REVIEW,
        &merged_gh(5, "MERGED", &m.seed, &m.head, &m.merge),
        &[],
    );

    assert!(ok, "{out}");
    assert!(!wrote_to_github(&log), "{log}");
    assert!(out.contains("#5     clean"), "{out}");
    assert!(out.contains("nothing still wrong"), "{out}");
    assert!(!fx.work.join(".spar").join("followups.md").exists());
    assert!(merged_record(&fx, 5).is_some());
}

/// With no numbers it takes the most recently merged, and passes over one a
/// review after the merge already recorded.
#[test]
#[cfg(unix)]
fn a_sweep_of_merged_pull_requests_skips_what_it_already_read() {
    let fx = repo("mergedsweep");
    let m = squash_merged(&fx);
    let state = fx.work.join(".spar").join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(
        state.join("merged-review-6.json"),
        r#"{"version":1,"merge_commit":"x","base":"main","read_at":"y","reviewed_at":"2026-11-01T00:00:00Z"}"#,
    )
    .unwrap();
    let listed = r#"[{"number":6,"mergedAt":"2026-11-29T06:00:00Z"},{"number":5,"mergedAt":"2026-11-29T05:21:19Z"}]"#;

    let (ok, out, log) = merged_run(
        &fx,
        &[],
        CLEAN_REVIEW,
        &merged_gh(5, "MERGED", &m.seed, &m.head, &m.merge),
        &[("SPAR_FAKE_MERGED", listed)],
    );

    assert!(ok, "{out}");
    assert!(log.contains("pr list --state merged --base main"), "{log}");
    assert!(
        out.contains("1 merged PR(s) already reviewed after merging, skipped"),
        "{out}"
    );
    assert!(out.contains("#5     clean"), "{out}");
    assert!(!out.contains("#6 "), "{out}");
    assert!(!log.contains("pr view 6"), "{log}");
}

/// A plain review of a merged pull request says how to review it after the
/// merge, and `--merged` on one still open says how to review it as it is.
#[test]
#[cfg(unix)]
fn the_wrong_kind_of_review_says_which_one_to_run() {
    let fx = repo("mergedwrongkind");
    let m = squash_merged(&fx);

    let (ok, out, _) = review_run(
        &fx,
        &["5"],
        CLEAN_REVIEW,
        CLEAN_REVIEW,
        &merged_gh(5, "MERGED", &m.seed, &m.head, &m.merge),
    );
    assert!(!ok, "{out}");
    assert!(
        out.contains("PR #5 is merged. `spar review 5 --merged` reviews what it landed"),
        "{out}"
    );

    let (ok, out, log) = merged_run(
        &fx,
        &["5"],
        CLEAN_REVIEW,
        &merged_gh(5, "OPEN", &m.seed, &m.head, &m.merge),
        &[],
    );
    assert!(!ok, "{out}");
    assert!(!wrote_to_github(&log), "{log}");
    assert!(
        out.contains("PR #5 is open, not merged. `spar review 5` reviews it as it stands"),
        "{out}"
    );
    assert!(!fx.dir.join("prompts.txt").exists(), "{out}");
}

/// `--merged` posts nothing, so the flags that shape what is posted are
/// refused rather than ignored.
#[test]
fn merged_refuses_the_flags_that_shape_a_posted_review() {
    let fx = repo("mergedflags");
    for flag in ["--verdict", "--recheck"] {
        let (ok, _, err) = spar(&["review", "5", "--merged", flag], &fx.work);
        assert!(!ok, "{flag}");
        assert!(err.contains("cannot be used with"), "{flag}: {err}");
    }
}

// ---------------------------------------------------------------------------
// Listening
// ---------------------------------------------------------------------------

/// A fake `gh` for `spar listen`. Notifications come from `$SPAR_FAKE_NOTIFY`
/// when that file exists and are a 304 otherwise, the sweep reads
/// `$SPAR_FAKE_PRS`, and pull request `number` is open at `head`, written by
/// `author`, with nothing said on it.
///
/// Switches for the ways GitHub fails or surprises: `$SPAR_FAKE_NOTIFY_PAGE2`
/// is a second page of notifications, and `SPAR_FAKE_PAGE2_FAILS=1` makes it
/// a 500; `SPAR_FAKE_REVIEW_FAILS=1` refuses a submitted review;
/// `SPAR_FAKE_COMMENTS_FAIL=1` fails the read of the pull request's comments,
/// and `SPAR_FAKE_COMMENTS_PAGE_FAILS=1` fails it after a page;
/// `SPAR_FAKE_INLINE_PAGE_FAILS=1` fails its inline comments after a page;
/// `SPAR_FAKE_NOTE_FAILS=1` fails `gh pr comment` with a 503, and every
/// comments read after it after a page;
/// `$SPAR_FAKE_COMMENTS` is the comments on the pull request and on issue 42,
/// none when it is missing;
/// `SPAR_FAKE_ISSUE_STATE` is issue 42's state; `$SPAR_FAKE_LINKED` is the
/// list a linked pull request is looked for in; `$SPAR_FAKE_REQUESTS` is
/// who the pull request asks for a review, nobody when it is missing; and
/// `$SPAR_FAKE_REQUESTED` is its timeline of review requests, empty when it is
/// missing. `$SPAR_FAKE_ISSUE_ROW` is issue 42 as the REST API gives it, bob
/// asking for nothing when it is missing. `$SPAR_FAKE_ASSIGNED` is the open
/// issues assigned to the viewer, none when it is missing, and
/// `$SPAR_FAKE_ISSUE_ASSIGNED` is who issue 42 is assigned to, nobody when it
/// is missing. `$SPAR_FAKE_THREADS` is the pull request's review threads as
/// GraphQL gives them, none when it is missing. The viewer is in team `ours`
/// and in no other.
fn listen_gh(number: i64, head: &str, author: &str, state: &str) -> String {
    format!(
        r#"set -eu
printf '%s\n' "$*" >> "$SPAR_FAKE_GH_LOG"
case "$*" in
  *notifications?page=2*)
    if [ "${{SPAR_FAKE_PAGE2_FAILS:-}}" = 1 ]; then
      printf 'HTTP/2.0 500 Internal Server Error\r\nContent-Type: application/json\r\n\r\n{{"message":"Server Error"}}\n'
    else
      printf 'HTTP/2.0 200 OK\r\nContent-Type: application/json\r\n\r\n'
      cat "$SPAR_FAKE_NOTIFY_PAGE2"
    fi ;;
  *notifications*)
    if [ -f "${{SPAR_FAKE_NOTIFY:-/nonexistent}}" ]; then
      printf 'HTTP/2.0 200 OK\r\nX-Poll-Interval: 60\r\nLast-Modified: Tue, 20 Oct 2026 10:00:00 GMT\r\n'
      if [ -f "${{SPAR_FAKE_NOTIFY_PAGE2:-/nonexistent}}" ]; then
        printf 'Link: <https://api.github.com/repos/example/project/notifications?page=2>; rel="next"\r\n'
      fi
      printf 'Content-Type: application/json\r\n\r\n'
      cat "$SPAR_FAKE_NOTIFY"
    elif [ "${{SPAR_FAKE_POLL_FAILS:-}}" = 1 ]; then
      printf 'gh: API rate limit exceeded for viewer\n' >&2
      exit 1
    else
      printf 'HTTP/2.0 304 Not Modified\r\nX-Poll-Interval: 60\r\n\r\n'
      exit 1
    fi ;;
  "api user --jq .login"|"api user --hostname github.com --jq .login") printf 'viewer\n' ;;
  "api -i orgs/example/teams/ours/memberships/viewer --hostname github.com")
    printf 'HTTP/2.0 200 OK\r\nContent-Type: application/json\r\n\r\n{{"state":"active","role":"member"}}\n' ;;
  "api -i orgs/"*)
    printf 'HTTP/2.0 404 Not Found\r\nContent-Type: application/json\r\n\r\n{{"message":"Not Found"}}\n'
    exit 1 ;;
  "repo view --json nameWithOwner --jq .nameWithOwner") printf 'example/project\n' ;;
  "pr list --state open --limit 500 --json number,title,headRefOid,"*) cat "$SPAR_FAKE_PRS" ;;
  "pr list --state open --limit 500 --json number,url,title,baseRefName,closingIssuesReferences")
    if [ -f "${{SPAR_FAKE_LINKED:-/nonexistent}}" ]; then cat "$SPAR_FAKE_LINKED"; else printf '[]\n'; fi ;;
  "pr list "*) printf '[]\n' ;;
  "pr view {number} --json number,title,headRefOid,"*)
    requests='[]'
    if [ -f "${{SPAR_FAKE_REQUESTS:-/nonexistent}}" ]; then requests=$(cat "$SPAR_FAKE_REQUESTS"); fi
    printf '{{"number":{number},"title":"PR {number}","headRefOid":"{head}","updatedAt":"2026-10-20T10:00:00Z","author":{{"login":"{author}"}},"isDraft":false,"isCrossRepository":false,"reviewRequests":%s,"assignees":[],"state":"{state}","url":"https://github.com/example/project/pull/{number}"}}\n' "$requests" ;;
  "pr view {number} --json author") printf '%s\n' '{{"author":{{"login":"{author}"}}}}' ;;
  "pr view {number} --json headRefOid") printf '%s\n' '{{"headRefOid":"{head}"}}' ;;
  "pr view {number} "*) printf '%s\n' '{{"number":{number},"url":"https://github.com/example/project/pull/{number}","title":"PR {number}","body":"","headRefName":"feature-{number}","baseRefName":"main","state":"{state}","closingIssuesReferences":[],"isCrossRepository":false}}' ;;
  "api repos/{{owner}}/{{repo}}/issues/{number} --jq"*) printf 'pr\n' ;;
  "api repos/{{owner}}/{{repo}}/issues/42 --jq"*) printf 'issue\n' ;;
  "api repos/{{owner}}/{{repo}}/issues/42 --hostname github.com")
    if [ -f "${{SPAR_FAKE_ISSUE_ROW:-/nonexistent}}" ]; then cat "$SPAR_FAKE_ISSUE_ROW"
    else printf '%s\n' '{{"number":42,"title":"Retry smarter","state":"open","html_url":"https://github.com/example/project/issues/42","user":{{"login":"bob","type":"User"}},"author_association":"NONE","body":"please","created_at":"2026-10-20T09:00:00Z"}}'; fi ;;
  "issue comment 42 "*|"issue comment https://github.com/example/project/issues/42 "*) : ;;
  "issue view 42 "*) printf '{{"number":42,"title":"Retry smarter","body":"please","labels":[],"state":"%s","url":"https://github.com/example/project/issues/42","author":{{"login":"bob"}},"comments":[]}}\n' "${{SPAR_FAKE_ISSUE_STATE:-OPEN}}" ;;
  "api repos/{{owner}}/{{repo}}/compare/"*) printf '3\n' ;;
  "api --paginate repos/{{owner}}/{{repo}}/issues/{number}/comments"*|"api --paginate repos/{{owner}}/{{repo}}/issues/42/comments"*|"api --paginate repos/example/project/issues/{number}/comments --hostname github.com"|"api --paginate repos/example/project/issues/42/comments --hostname github.com")
    if [ "${{SPAR_FAKE_COMMENTS_FAIL:-}}" = 1 ]; then printf 'gh: HTTP 502: Bad Gateway\n' >&2; exit 1; fi
    if [ "${{SPAR_FAKE_COMMENTS_PAGE_FAILS:-}}" = 1 ] || {{ [ "${{SPAR_FAKE_NOTE_FAILS:-}}" = 1 ] && grep -q '^pr comment ' "$SPAR_FAKE_GH_LOG"; }}; then
      printf '%s\n' '[{{"id":1,"body":"private review feedback","user":{{"login":"alice","type":"User"}},"author_association":"OWNER","created_at":"2026-10-20T10:00:00Z"}}]'
      printf 'HTTP 502: Bad Gateway\n' >&2; exit 1
    fi
    if [ -f "${{SPAR_FAKE_COMMENTS:-/nonexistent}}" ]; then cat "$SPAR_FAKE_COMMENTS"; else printf '[]\n'; fi ;;
  "api --paginate repos/example/project/pulls/{number}/comments --hostname github.com")
    if [ "${{SPAR_FAKE_INLINE_PAGE_FAILS:-}}" = 1 ]; then
      printf '%s\n' '[{{"id":1,"body":"private review feedback","user":{{"login":"alice","type":"User"}},"author_association":"OWNER","created_at":"2026-10-20T10:00:00Z"}}]'
      printf 'HTTP 502: Bad Gateway\n' >&2; exit 1
    fi
    printf '[]\n' ;;
  "api --paginate "*) printf '[]\n' ;;
  "api graphql "*filterBy*)
    if [ -f "${{SPAR_FAKE_ASSIGNED:-/nonexistent}}" ]; then cat "$SPAR_FAKE_ASSIGNED"
    else printf '%s\n' '{{"data":{{"repository":{{"issues":{{"nodes":[]}}}}}}}}'; fi ;;
  "api graphql "*ASSIGNED_EVENT*)
    if [ -f "${{SPAR_FAKE_ISSUE_ASSIGNED:-/nonexistent}}" ]; then cat "$SPAR_FAKE_ISSUE_ASSIGNED"
    else printf '%s\n' '{{"data":{{"repository":{{"issue":{{"number":42,"title":"Retry smarter","assignees":{{"nodes":[]}},"timelineItems":{{"nodes":[]}}}}}}}}}}'; fi ;;
  "api graphql "*REVIEW_REQUESTED_EVENT*)
    if [ -f "${{SPAR_FAKE_REQUESTED:-/nonexistent}}" ]; then cat "$SPAR_FAKE_REQUESTED"
    else printf '%s\n' '{{"data":{{"repository":{{"pullRequest":{{"timelineItems":{{"nodes":[]}}}}}}}}}}'; fi ;;
  "api graphql "*)
    if [ -f "${{SPAR_FAKE_THREADS:-/nonexistent}}" ]; then cat "$SPAR_FAKE_THREADS"
    else printf '%s\n' '{{"data":{{"repository":{{"pullRequest":{{"reviewThreads":{{"pageInfo":{{"hasNextPage":false,"endCursor":null}},"nodes":[]}}}}}}}}}}'; fi ;;
  "api -X POST repos/example/project/pulls/{number}/reviews --hostname github.com "*)
    if [ "${{SPAR_FAKE_REVIEW_FAILS:-}}" = 1 ]; then printf 'gh: Unprocessable Entity (HTTP 422)\n' >&2; exit 1; fi ;;
  "pr comment "*)
    if [ "${{SPAR_FAKE_NOTE_FAILS:-}}" = 1 ]; then printf 'HTTP 503: Service Unavailable\n' >&2; exit 1; fi ;;
  *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
esac"#
    )
}

/// An agent that notes it was called and refuses, so a listener that should
/// have spent nothing fails loudly if it did.
const REFUSING_AGENT: &str = "printf 'called\\n' >> \"$SPAR_FAKE_AGENT_LOG\"; exit 1";

fn sweep_row(number: i64, head: &str, author: &str) -> String {
    format!(
        r#"{{"number":{number},"title":"PR {number}","headRefOid":"{head}","updatedAt":"2026-10-20T10:00:00Z","author":{{"login":"{author}"}},"isDraft":false,"isCrossRepository":false,"reviewRequests":[],"assignees":[],"state":"OPEN","url":"https://github.com/example/project/pull/{number}"}}"#
    )
}

fn notification(id: &str, reason: &str, kind: &str, number: i64) -> String {
    let path = if kind == "PullRequest" {
        "pulls"
    } else {
        "issues"
    };
    format!(
        r#"{{"id":"{id}","unread":true,"reason":"{reason}","updated_at":"2026-10-20T10:0{id}:00Z","subject":{{"title":"thing {number}","url":"https://api.github.com/repos/example/project/{path}/{number}","latest_comment_url":null,"type":"{kind}"}}}}"#
    )
}

struct Listening {
    fx: Fixture,
    config: PathBuf,
    path: String,
    gh_log: PathBuf,
    agent_log: PathBuf,
    notify: PathBuf,
    prs: PathBuf,
    requests: PathBuf,
}

impl Listening {
    /// A fixture with the fake pair, a fake gh, and no notifications yet.
    fn new(tag: &str, a: &str, b: &str, gh: &str) -> Self {
        let fx = repo(tag);
        let a = format!("printf '%s\\n' >> \"$SPAR_FAKE_AGENT_LOG\" called; printf '%s\\n' '{a}'");
        let b = format!("printf '%s\\n' >> \"$SPAR_FAKE_AGENT_LOG\" called; printf '%s\\n' '{b}'");
        let (config, path) = brainstorm_commands(&fx, "", "", gh);
        // The fixture's agents print a fixed answer; these also leave a mark
        // per call, which is how a test proves nothing ran.
        let bin = fx.dir.join("fake-bin");
        executable(&bin.join("agent-a"), &format!("#!/bin/sh\n{a}\n"));
        executable(&bin.join("agent-b"), &format!("#!/bin/sh\n{b}\n"));
        let prs = fx.dir.join("prs.json");
        std::fs::write(&prs, "[]\n").unwrap();
        Self {
            gh_log: fx.dir.join("gh.log"),
            agent_log: fx.dir.join("agent.log"),
            notify: fx.dir.join("notify.json"),
            requests: fx.dir.join("requests.json"),
            prs,
            fx,
            config,
            path,
        }
    }

    fn refusing(tag: &str, gh: &str) -> Self {
        let this = Self::new(tag, "", "", gh);
        let bin = this.fx.dir.join("fake-bin");
        executable(
            &bin.join("agent-a"),
            &format!("#!/bin/sh\n{REFUSING_AGENT}\n"),
        );
        executable(
            &bin.join("agent-b"),
            &format!("#!/bin/sh\n{REFUSING_AGENT}\n"),
        );
        this
    }

    fn with_prs(&self, rows: &[String]) {
        std::fs::write(&self.prs, format!("[{}]\n", rows.join(","))).unwrap();
    }

    fn with_notifications(&self, threads: &[String]) {
        std::fs::write(&self.notify, format!("[{}]\n", threads.join(","))).unwrap();
    }

    fn with_gh(&self, gh: &str) {
        executable(
            &self.fx.dir.join("fake-bin").join("gh"),
            &format!("#!/bin/sh\n{gh}\n"),
        );
    }

    /// Publish the work tree's HEAD as the head of pull request `number` the
    /// way GitHub has it once it has caught up with a push: `refs/pull/N/head`,
    /// the fake gh's `headRefOid` and the sweep all name the same commit. A
    /// review reads a head only when they agree.
    fn publish_head(&self, number: i64, author: &str) -> String {
        git(
            &self.fx.work,
            &[
                "push",
                "-q",
                "origin",
                &format!("HEAD:refs/pull/{number}/head"),
            ],
        );
        let head = work_head(self);
        self.with_gh(&listen_gh(number, &head, author, "OPEN"));
        self.with_prs(&[sweep_row(number, &head, author)]);
        head
    }

    /// Who the pull request asks for a review when it is read, as gh gives
    /// `reviewRequests`.
    fn with_review_requests(&self, requests: &str) {
        std::fs::write(&self.requests, format!("{requests}\n")).unwrap();
    }

    /// The viewer, by name: what a review request just made looks like.
    fn asking_the_viewer(&self) {
        self.with_review_requests(r#"[{"__typename":"User","login":"viewer"}]"#);
    }

    /// The author asks the viewer for another review of pull request 7: the
    /// notification and the request it is about.
    fn asked_again(&self) {
        self.with_notifications(&[notification("1", "review_requested", "PullRequest", 7)]);
        self.asking_the_viewer();
    }

    /// The comments on the pull request and on issue 42, as REST gives them.
    fn with_comments(&self, comments: serde_json::Value) -> PathBuf {
        let path = self.fx.dir.join("comments.json");
        std::fs::write(&path, comments.to_string()).unwrap();
        path
    }

    fn env(&self) -> Vec<(String, String)> {
        vec![
            ("PATH".into(), self.path.clone()),
            ("NO_COLOR".into(), "1".into()),
            ("SPAR_FAKE_GH_LOG".into(), self.gh_log.display().to_string()),
            (
                "SPAR_FAKE_AGENT_LOG".into(),
                self.agent_log.display().to_string(),
            ),
            ("SPAR_FAKE_NOTIFY".into(), self.notify.display().to_string()),
            ("SPAR_FAKE_PRS".into(), self.prs.display().to_string()),
            (
                "SPAR_FAKE_REQUESTS".into(),
                self.requests.display().to_string(),
            ),
        ]
    }

    /// `spar listen <args>`: success, stdout and stderr together, the gh log.
    fn run(&self, args: &[&str]) -> (bool, String, String) {
        self.run_with(args, &[])
    }

    /// The same, with more of the environment set.
    fn run_with(&self, args: &[&str], extra: &[(&str, &str)]) -> (bool, String, String) {
        self.command("listen", args, extra)
    }

    /// Any command that takes `--config` and `--repo`, against the same fakes.
    fn command(&self, name: &str, args: &[&str], extra: &[(&str, &str)]) -> (bool, String, String) {
        let mut argv = vec![name];
        argv.extend_from_slice(args);
        argv.extend_from_slice(&["--config", self.config.to_str().unwrap(), "--repo"]);
        argv.push(self.fx.work.to_str().unwrap());
        let env = self.env();
        let mut env: Vec<(&str, &str)> =
            env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        env.extend_from_slice(extra);
        let (ok, stdout, stderr) = spar_with_env(&argv, &self.fx.dir, &env);
        let log = std::fs::read_to_string(&self.gh_log).unwrap_or_default();
        (ok, format!("{stdout}\n{stderr}"), log)
    }

    /// Add to the config, a table at a time.
    fn configure(&self, toml: &str) {
        let mut config = std::fs::read_to_string(&self.config).unwrap();
        config.push('\n');
        config.push_str(toml);
        std::fs::write(&self.config, config).unwrap();
    }

    fn listen_json_exists(&self) -> bool {
        self.fx.work.join(".spar/state/listen.json").exists()
    }

    fn agent_calls(&self) -> usize {
        std::fs::read_to_string(&self.agent_log)
            .unwrap_or_default()
            .lines()
            .count()
    }

    fn state(&self) -> serde_json::Value {
        let text = std::fs::read_to_string(self.fx.work.join(".spar/state/listen.json"))
            .expect("listen.json");
        serde_json::from_str(&text).expect("listen state")
    }

    fn lock_exists(&self) -> bool {
        self.fx.work.join(".spar/state/listen.lock").exists()
    }
}

/// The promise the command rests on: waiting spends nothing. A poll that finds
/// nothing is a 304, which gh reports as a failure, and spar reads as quiet.
#[test]
#[cfg(unix)]
fn listen_once_with_nothing_new_calls_no_agent_and_writes_nothing() {
    let l = Listening::refusing("listenquiet", &listen_gh(7, "aaa", "alice", "OPEN"));

    let (ok, out, log) = l.run(&["--once"]);

    assert!(ok, "{out}");
    assert!(out.contains("listening to example/project"), "{out}");
    assert!(
        out.contains("polling every 60s, sweeping open pull requests every 300s"),
        "{out}"
    );
    assert_eq!(0, l.agent_calls(), "{out}");
    assert!(!submitted_a_review(&log), "{log}");
    assert!(!log.contains("pr comment"), "{log}");
    assert!(log.contains("api -i repos/{owner}/{repo}/notifications?participating=true&all=true&per_page=100&since="), "{log}");
    let state = l.state();
    assert_eq!(
        20,
        state["watermark"].as_str().unwrap_or("").len(),
        "{state}"
    );
    assert!(!l.lock_exists());
}

/// Every event and what it would trigger, and nothing triggered: the way to
/// see what listen would do before letting it. Nothing consumed either: a dry
/// run used to write listen.json, and the real run after it found nothing to
/// do for anything the dry run had shown.
#[test]
#[cfg(unix)]
fn listen_once_dry_run_names_what_each_event_would_trigger_and_triggers_nothing() {
    let l = Listening::new(
        "listendry",
        ONE_BLOCKER_REVIEW,
        ONE_BLOCKER_REVIEW,
        &listen_gh(7, "aaa", "alice", "OPEN"),
    );
    l.publish_head(7, "alice");
    l.with_notifications(&[
        notification("1", "review_requested", "PullRequest", 7),
        notification("2", "mention", "Issue", 42),
    ]);
    l.asking_the_viewer();

    let (ok, out, _) = l.run(&["--once", "--dry-run"]);

    assert!(ok, "{out}");
    assert!(
        out.contains("#7: news on a thread that asked for your review"),
        "{out}"
    );
    assert!(
        out.contains("#7: would review it after a review request, dry run so nothing runs"),
        "{out}"
    );
    assert!(out.contains("#42: mentioned"), "{out}");
    assert!(
        out.contains(
            "#42: nothing on it asks you anything spar has not judged, so that was only an update"
        ),
        "{out}"
    );
    assert!(
        out.contains("#42: ignoring nothing on the issue asked for spar"),
        "{out}"
    );
    assert_eq!(0, l.agent_calls(), "{out}");
    assert!(!l.listen_json_exists(), "a dry run wrote listen.json");

    // What the dry run showed is what the real run does.
    let (ok, out, log) = l.run(&["--once"]);
    assert!(ok, "{out}");
    assert!(
        out.contains("#7: about to review it after a review request"),
        "{out}"
    );
    assert!(submitted_a_review(&log), "{log}");
    assert_eq!(2, l.agent_calls(), "{out}");
}

/// Both agents decline issue 42 at triage, which is a whole `spar run` that
/// implements nothing.
const SKIP_42: &str = r#"{"issues":[{"issue":42,"worth_doing":false,"tracker":false,"reason":"not now","complexity":"s","depends_on":[],"risk":"low"}]}"#;

/// Issue 42 as both assignment queries give it: assigned now to `assignees`,
/// and assigned to each `(when, who)` on its timeline. The environment that
/// points the fake gh at them.
fn assignments(
    l: &Listening,
    assignees: &[&str],
    assigned: &[(&str, &str)],
) -> Vec<(String, String)> {
    let node = serde_json::json!({
        "number": 42,
        "title": "Retry smarter",
        "assignees": {"nodes": assignees.iter().map(|a| serde_json::json!({"login": a})).collect::<Vec<_>>()},
        "timelineItems": {"nodes": assigned
            .iter()
            .map(|(at, who)| serde_json::json!({"createdAt": at, "assignee": {"login": who}}))
            .collect::<Vec<_>>()},
    });
    let one = l.fx.dir.join("issue-assigned.json");
    std::fs::write(
        &one,
        serde_json::json!({"data": {"repository": {"issue": node}}}).to_string(),
    )
    .unwrap();
    let listed = if assignees.contains(&"viewer") {
        vec![node]
    } else {
        Vec::new()
    };
    let list = l.fx.dir.join("assigned.json");
    std::fs::write(
        &list,
        serde_json::json!({"data": {"repository": {"issues": {"nodes": listed}}}}).to_string(),
    )
    .unwrap();
    vec![
        ("SPAR_FAKE_ISSUE_ASSIGNED".into(), one.display().to_string()),
        ("SPAR_FAKE_ASSIGNED".into(), list.display().to_string()),
    ]
}

fn pairs(env: &[(String, String)]) -> Vec<(&str, &str)> {
    env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
}

/// An issue somebody assigns to you gets what `spar run` does, once. The
/// thread keeps saying it began with an assignment on every later comment,
/// and only an assignment newer than the one judged asks again. Assignments
/// here are dated far ahead, so they are newer than wherever listening began.
#[test]
#[cfg(unix)]
fn listen_works_an_issue_assigned_to_you_with_spar_run_once_per_assignment() {
    let l = Listening::new(
        "listenassigned",
        SKIP_42,
        SKIP_42,
        &listen_gh(7, "aaa", "alice", "OPEN"),
    );
    l.configure("[loop]\nclose_skipped = false\n");
    l.with_notifications(&[notification("1", "assign", "Issue", 42)]);
    let env = assignments(&l, &["viewer"], &[("2099-01-01T00:00:00Z", "viewer")]);

    let (ok, out, _) = l.run_with(&["--once", "--dry-run"], &pairs(&env));
    assert!(ok, "{out}");
    assert!(
        out.contains("#42: news on an issue assigned to you"),
        "{out}"
    );
    assert!(
        out.contains(
            "#42: would work it with `spar run` after an assignment, dry run so nothing runs"
        ),
        "{out}"
    );
    assert_eq!(0, l.agent_calls(), "{out}");
    assert!(!l.listen_json_exists(), "a dry run wrote listen.json");

    // The real run triages it, both agents decline, and that is the run done.
    let (ok, out, log) = l.run_with(&["--once"], &pairs(&env));
    assert!(ok, "{out}");
    assert!(
        out.contains("#42: about to work it with `spar run` after an assignment"),
        "{out}"
    );
    assert_eq!(2, l.agent_calls(), "{out}");
    assert!(out.contains("skipped by both reviewers"), "{out}");
    assert!(log.contains("issue comment 42"), "{log}");
    let state = l.state();
    assert_eq!(
        "2099-01-01T00:00:00Z", state["items"]["42"]["assignment_judged"],
        "{state}"
    );
    assert!(state["pending"].get("42").is_none(), "{state}");

    // A comment on the thread brings the assignment up again: only an update.
    l.with_notifications(&[notification("2", "assign", "Issue", 42)]);
    let (ok, out, _) = l.run_with(&["--once"], &pairs(&env));
    assert!(ok, "{out}");
    assert!(
        out.contains(
            "#42: its assignment to you is one spar already judged, or was made before spar \
             was listening, so that was only an update"
        ),
        "{out}"
    );
    assert!(
        out.contains("#42: ignoring nothing on the issue asked for spar"),
        "{out}"
    );
    assert_eq!(2, l.agent_calls(), "{out}");

    // Unassigned and assigned again: a new assignment, which the sweep sees
    // with no notification at all, the way one you make yourself arrives.
    std::fs::write(&l.notify, "[]\n").unwrap();
    let env = assignments(
        &l,
        &["viewer"],
        &[
            ("2099-01-01T00:00:00Z", "viewer"),
            ("2099-02-01T00:00:00Z", "viewer"),
        ],
    );
    let (ok, out, _) = l.run_with(&["--once"], &pairs(&env));
    assert!(ok, "{out}");
    assert!(out.contains("#42: assigned to you"), "{out}");
    assert!(
        out.contains("#42: about to work it with `spar run` after an assignment"),
        "{out}"
    );
    assert_eq!(4, l.agent_calls(), "{out}");
}

/// What an assignment does not ask for: one made before anybody was listening,
/// one the viewer no longer holds, one with somebody else's pull request open
/// for the issue, and any when the config says to ignore them.
#[test]
#[cfg(unix)]
fn listen_leaves_an_old_dropped_or_taken_assignment_and_one_the_config_ignores() {
    let l = Listening::refusing("listenassignedno", &listen_gh(7, "aaa", "alice", "OPEN"));
    l.with_notifications(&[notification("1", "assign", "Issue", 42)]);

    let old = assignments(&l, &["viewer"], &[("2020-01-01T00:00:00Z", "viewer")]);
    let (ok, out, _) = l.run_with(&["--once", "--dry-run"], &pairs(&old));
    assert!(ok, "{out}");
    assert!(
        out.contains(
            "#42: its assignment to you is one spar already judged, or was made before spar \
             was listening, so that was only an update"
        ),
        "{out}"
    );

    let dropped = assignments(&l, &["somebody"], &[("2099-01-01T00:00:00Z", "viewer")]);
    let (ok, out, _) = l.run_with(&["--once", "--dry-run"], &pairs(&dropped));
    assert!(ok, "{out}");
    assert!(
        out.contains("#42: it is not assigned to you now, so that was only an update"),
        "{out}"
    );

    let fresh = assignments(&l, &["viewer"], &[("2099-01-01T00:00:00Z", "viewer")]);
    let linked = l.fx.dir.join("linked.json");
    std::fs::write(
        &linked,
        r#"[{"number":7,"url":"https://github.com/example/project/pull/7","title":"PR 7","baseRefName":"main","closingIssuesReferences":[{"number":42}]}]"#,
    )
    .unwrap();
    let mut taken = pairs(&fresh);
    taken.push(("SPAR_FAKE_LINKED", linked.to_str().unwrap()));
    let (ok, out, _) = l.run_with(&["--once", "--dry-run"], &taken);
    assert!(ok, "{out}");
    assert!(
        out.contains("#42: ignoring an issue whose open pull request somebody else wrote"),
        "{out}"
    );

    l.configure("[listen]\non_assigned_issue = \"ignore\"\n");
    std::fs::write(&l.gh_log, "").unwrap();
    let (ok, out, log) = l.run_with(&["--once", "--dry-run"], &pairs(&fresh));
    assert!(ok, "{out}");
    assert!(
        out.contains("#42: ignoring on_assigned_issue is ignore"),
        "{out}"
    );
    // Turned off, the sweep does not ask who is assigned what.
    assert!(!log.contains("filterBy"), "{log}");
    assert_eq!(0, l.agent_calls(), "{out}");
}

/// A push raises no notification for a reviewer, so the sweep is what notices
/// a reviewed pull request moving, and a push alone asks for no second look:
/// the author may still be working. A dry run keeps nothing, so a second one
/// sees the same push.
#[test]
#[cfg(unix)]
fn listen_once_dry_run_notices_a_reviewed_pull_request_whose_head_moved_and_leaves_it() {
    let l = Listening::refusing("listenmoved", &listen_gh(108, "bbb", "alice", "OPEN"));
    write_record(&l.fx, 108, &blocking_record("aaa"));
    l.with_prs(&[sweep_row(108, "bbb", "alice")]);

    for _ in 0..2 {
        let (ok, out, _) = l.run(&["--once", "--dry-run"]);
        assert!(ok, "{out}");
        assert!(
            out.contains("#108: head moved aaa to bbb, 3 new commits since the review"),
            "{out}"
        );
        assert!(
            out.contains(
                "#108: ignoring what is neither a review request nor a mention, the only things \
                 that ask for a second look"
            ),
            "{out}"
        );
    }
    assert_eq!(0, l.agent_calls());
    assert!(!l.listen_json_exists());
}

/// The first real dispatch: a review request becomes a review with a verdict.
#[test]
#[cfg(unix)]
fn listen_once_with_a_review_request_reviews_the_pr_with_a_verdict() {
    let l = Listening::new(
        "listenreview",
        ONE_BLOCKER_REVIEW,
        ONE_BLOCKER_REVIEW,
        &listen_gh(7, "aaa", "alice", "OPEN"),
    );
    let head = l.publish_head(7, "alice");
    l.with_notifications(&[notification("1", "review_requested", "PullRequest", 7)]);
    l.asking_the_viewer();

    let (ok, out, log) = l.run(&["--once"]);

    assert!(ok, "{out}");
    assert!(
        out.contains("#7: about to review it after a review request"),
        "{out}"
    );
    assert!(
        log.contains(&format!(
            "{}Two independent reviews.",
            review_post(7, &head, "REQUEST_CHANGES")
        )),
        "{log}"
    );
    assert_eq!(2, l.agent_calls(), "{out}");
    assert!(out.contains("#7     reviewed"), "{out}");
    assert!(out.contains("1 dispatch"), "{out}");
    assert!(read_record(&l.fx, 7).posted);
}

/// react-native-pubky#45: spar had reviewed the pull request at its head, and
/// its own review moved a thread that began as a review request. GitHub kept
/// the old reason, the listener took it for a new request, and it posted a
/// note nobody had asked for. What the pull request says now decides: a
/// request still open, to the viewer or to a team the viewer is in, gets the
/// note, and one already answered, or one to a team the viewer is not in, is
/// only an update, which asks for nothing.
#[test]
#[cfg(unix)]
fn a_review_request_gets_the_standing_note_only_while_it_is_open() {
    let cases = [
        (
            "listenaskedname",
            r#"[{"__typename":"User","login":"viewer"}]"#,
            true,
        ),
        (
            "listenaskedteam",
            r#"[{"__typename":"Team","name":"Ours","slug":"example/ours"}]"#,
            true,
        ),
        (
            "listenotherteam",
            r#"[{"__typename":"Team","name":"Theirs","slug":"example/theirs"}]"#,
            false,
        ),
        ("listenanswered", "[]", false),
    ];
    for (tag, requests, open) in cases {
        let l = Listening::refusing(tag, &listen_gh(7, "aaa", "alice", "OPEN"));
        write_record(&l.fx, 7, &blocking_record("aaa"));
        l.with_prs(&[sweep_row(7, "aaa", "alice")]);
        l.with_notifications(&[notification("1", "review_requested", "PullRequest", 7)]);
        l.with_review_requests(requests);

        let (ok, out, log) = l.run(&["--once"]);

        assert!(ok, "{tag}: {out}");
        assert_eq!(0, l.agent_calls(), "{tag}: {out}");
        assert!(!submitted_a_review(&log), "{tag}: {log}");
        assert_eq!(
            open,
            log.contains("pr comment 7 --body Nothing has changed since the review at aaa"),
            "{tag}: {log}"
        );
        if open {
            assert!(
                out.contains("#7: about to take a second look after a review request"),
                "{tag}: {out}"
            );
        } else {
            assert!(
                out.contains("#7: no review is asked of you now, so that was only an update"),
                "{tag}: {out}"
            );
            assert!(
                out.contains("#7: ignoring what is neither a review request nor a mention"),
                "{tag}: {out}"
            );
        }
    }
}

/// A standing note is a comment, so the request it answered stays open. A
/// sweep that had last seen the pull request with no request took the open
/// one for the author asking again, and answered it a second time.
#[test]
#[cfg(unix)]
fn a_request_answered_with_the_standing_note_is_not_raised_again_by_the_sweep() {
    let l = Listening::refusing("listennoteonce", &listen_gh(7, "aaa", "alice", "OPEN"));
    write_record(&l.fx, 7, &blocking_record("aaa"));
    // The sweep reads the pull request as it was before the author asked.
    l.with_prs(&[sweep_row(7, "aaa", "alice")]);
    l.with_notifications(&[notification("1", "review_requested", "PullRequest", 7)]);
    l.asking_the_viewer();
    let (ok, out, log) = l.run(&["--once"]);
    assert!(ok, "{out}");
    assert_eq!(1, log.matches("pr comment 7 ").count(), "{log}");

    // The next sweep finds the request still open, which is not news.
    let asked = sweep_row(7, "aaa", "alice").replace(
        r#""reviewRequests":[]"#,
        r#""reviewRequests":[{"login":"viewer"}]"#,
    );
    l.with_prs(&[asked]);
    std::fs::remove_file(&l.notify).unwrap();
    let (ok, out, log) = l.run(&["--once"]);
    assert!(ok, "{out}");
    assert!(!out.contains("#7: your review was requested"), "{out}");
    assert!(!out.contains("about to take a second look"), "{out}");
    assert_eq!(1, log.matches("pr comment 7 ").count(), "{log}");
}

/// A standing note that fails, and whose read back fails on a later page,
/// says gh's error for each. The read leaves the earlier pages on stdout, and
/// the outcome used to print a comment from them in place of the 502.
#[test]
#[cfg(unix)]
fn a_note_that_cannot_be_verified_says_the_error_and_not_the_page() {
    let l = Listening::refusing(
        "listennoteunverified",
        &listen_gh(7, "aaa", "alice", "OPEN"),
    );
    write_record(&l.fx, 7, &blocking_record("aaa"));
    l.with_prs(&[sweep_row(7, "aaa", "alice")]);
    l.asked_again();

    let (ok, out, log) = l.run_with(&["--once"], &[("SPAR_FAKE_NOTE_FAILS", "1")]);

    assert!(!ok, "{out}");
    assert_eq!(1, log.matches("pr comment 7 ").count(), "{log}");
    let after = log.split("pr comment 7 ").nth(1).unwrap_or_default();
    assert!(after.contains("issues/7/comments"), "{log}");
    assert!(
        out.contains(
            "could not post the note: could not comment on #7. HTTP 503: Service Unavailable \
             The result could not be verified: HTTP 502: Bad Gateway"
        ),
        "{out}"
    );
    assert!(!out.contains("private review feedback"), "{out}");
    assert!(l.state()["pending"]["7"].is_object(), "{}", l.state());
    assert_eq!(0, l.agent_calls(), "{out}");
}

/// `spar review` without `--verdict` posts its review as a comment, which
/// leaves the review request open. The first sweep of a new listener had never
/// seen that request, took it for the author asking again, and posted "Nothing
/// has changed" on every open pull request reviewed that way. When the request
/// was made decides: one older than the review was answered by it, and one
/// made after it still gets the note.
#[test]
#[cfg(unix)]
fn the_first_sweep_posts_no_note_for_a_request_the_review_on_record_answered() {
    // The review on record began at 2026-01-01T00:00:00Z.
    let cases = [
        ("listenreqbefore", "2025-12-31T09:00:00Z", false),
        ("listenreqafter", "2026-01-02T09:00:00Z", true),
    ];
    for (tag, asked_at, note) in cases {
        let l = Listening::refusing(tag, &listen_gh(7, "aaa", "alice", "OPEN"));
        write_record(&l.fx, 7, &blocking_record("aaa"));
        let asked = sweep_row(7, "aaa", "alice").replace(
            r#""reviewRequests":[]"#,
            r#""reviewRequests":[{"login":"viewer"}]"#,
        );
        l.with_prs(&[asked]);
        l.asking_the_viewer();
        let timeline = l.fx.dir.join("requested.json");
        std::fs::write(
            &timeline,
            serde_json::json!({"data": {"repository": {"pullRequest": {"timelineItems": {"nodes": [
                {"createdAt": asked_at, "requestedReviewer": {"login": "viewer"}}
            ]}}}}})
            .to_string(),
        )
        .unwrap();

        let (ok, out, log) = l.run_with(
            &["--once"],
            &[("SPAR_FAKE_REQUESTED", timeline.to_str().unwrap())],
        );

        assert!(ok, "{tag}: {out}");
        assert_eq!(0, l.agent_calls(), "{tag}: {out}");
        assert!(!submitted_a_review(&log), "{tag}: {log}");
        assert_eq!(
            note,
            log.contains("pr comment 7 --body Nothing has changed since the review at aaa"),
            "{tag}: {log}"
        );
        assert_eq!(
            !note,
            out.contains(
                "#7: the review asked of you is the one on record, so that was only an update"
            ),
            "{tag}: {out}"
        );

        // Restarting the listener does not raise the open request again.
        let (ok, out, log) = l.run_with(
            &["--once"],
            &[("SPAR_FAKE_REQUESTED", timeline.to_str().unwrap())],
        );
        assert!(ok, "{tag}: {out}");
        assert!(!out.contains("about to take a second look"), "{tag}: {out}");
        assert_eq!(
            usize::from(note),
            log.matches("pr comment 7 ").count(),
            "{tag}: {log}"
        );
    }
}

/// The whole point, end to end: the author pushed after a review and asked for
/// another, the listener noticed, both reviewers closed the point, and the pull
/// request is approved.
#[test]
#[cfg(unix)]
fn listen_once_rechecks_a_reviewed_pull_request_that_moved_and_approves() {
    let fx_head = |fx: &Fixture| git(&fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    let l = {
        // The gh script needs the final head, so the commits come first.
        let fx = repo("listenrecheck");
        let before = fx_head(&fx);
        git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/7/head"]);
        commit(&fx.work, "file.txt", "bounded\n", "check the bound");
        git(&fx.work, &["push", "-q", "origin", "HEAD:refs/pull/7/head"]);
        let after = fx_head(&fx);
        write_record(&fx, 7, &blocking_record(&before));
        drop(fx);
        let l = Listening::new(
            "listenrecheck",
            RECHECK_FIXED,
            RECHECK_FIXED,
            &listen_gh(7, &after, "alice", "OPEN"),
        );
        // A second fixture with the same tag is a different directory, so
        // redo the history in it.
        git(
            &l.fx.work,
            &["push", "-q", "origin", "HEAD:refs/pull/7/head"],
        );
        let before = fx_head(&l.fx);
        commit(&l.fx.work, "file.txt", "bounded\n", "check the bound");
        git(
            &l.fx.work,
            &["push", "-q", "origin", "HEAD:refs/pull/7/head"],
        );
        let after = fx_head(&l.fx);
        write_record(&l.fx, 7, &blocking_record(&before));
        let bin = l.fx.dir.join("fake-bin");
        executable(
            &bin.join("gh"),
            &format!("#!/bin/sh\n{}\n", listen_gh(7, &after, "alice", "OPEN")),
        );
        l.with_prs(&[sweep_row(7, &after, "alice")]);
        l
    };
    l.asked_again();

    let (ok, out, log) = l.run(&["--once"]);

    assert!(ok, "{out}");
    assert!(out.contains("#7: head moved"), "{out}");
    assert!(
        out.contains("#7: about to take a second look after a push and a review request"),
        "{out}"
    );
    let head = git(&l.fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    assert!(
        log.contains(&format!(
            "{}Rechecked after 1 new commit (",
            review_post(7, &head, "APPROVE")
        )),
        "{log}"
    );
    let record = read_record(&l.fx, 7);
    assert_eq!(1, record.rechecks);
    assert!(record.findings.is_empty());
    assert_eq!(2, l.agent_calls(), "{out}");

    // The commit spar just read is not news to the next sweep.
    let (ok, out, _) = l.run(&["--once"]);
    assert!(ok, "{out}");
    assert!(!out.contains("head moved"), "{out}");
    assert_eq!(2, l.agent_calls(), "{out}");
}

fn work_head(l: &Listening) -> String {
    git(&l.fx.work, &["rev-parse", "HEAD"]).trim().to_string()
}

/// A review request woke the listener while GitHub still named the commit
/// before a push, so the second look read that commit, called it no new commit,
/// and asked for changes the branch already had. It now waits for the pull request
/// to catch up with its branch, then reads the push.
#[test]
#[cfg(unix)]
fn listen_once_waits_for_github_to_catch_up_with_a_push_before_a_second_look() {
    let l = Listening::new(
        "listenlag",
        RECHECK_FIXED,
        RECHECK_FIXED,
        &listen_gh(7, "aaa", "alice", "OPEN"),
    );
    let reviewed = work_head(&l);
    git(
        &l.fx.work,
        &["push", "-q", "origin", "HEAD:refs/pull/7/head"],
    );
    write_record(&l.fx, 7, &blocking_record(&reviewed));
    // The branch moved, and the pull request has not caught up with it.
    commit(&l.fx.work, "file.txt", "bounded\n", "check the bound");
    git(
        &l.fx.work,
        &["push", "-q", "origin", "HEAD:refs/heads/feature-7"],
    );
    let pushed = work_head(&l);
    l.with_gh(&listen_gh(7, &reviewed, "alice", "OPEN"));
    l.with_prs(&[sweep_row(7, &reviewed, "alice")]);
    l.asked_again();

    let (ok, out, log) = l.run(&["--once"]);

    assert!(ok, "{out}");
    assert!(
        out.contains(&format!(
            "GitHub has not caught up with the push to feature-7 yet: the pull request says {}, \
             the branch is at {}",
            &reviewed[..7],
            &pushed[..7]
        )),
        "{out}"
    );
    assert!(
        out.contains("#7: its head moved while spar read it, so it runs again on the new head"),
        "{out}"
    );
    assert_eq!(0, l.agent_calls(), "{out}");
    assert!(!submitted_a_review(&log), "{log}");
    assert!(!log.contains("pr comment"), "{log}");
    let record = read_record(&l.fx, 7);
    assert_eq!(reviewed, record.head);
    assert_eq!(0, record.rechecks);
    assert!(l.state()["pending"].get("7").is_some(), "{}", l.state());

    // GitHub catches up, and the wait the listener set has passed.
    git(
        &l.fx.work,
        &["push", "-q", "origin", "HEAD:refs/pull/7/head"],
    );
    l.with_gh(&listen_gh(7, &pushed, "alice", "OPEN"));
    l.with_prs(&[sweep_row(7, &pushed, "alice")]);
    l.with_notifications(&[]);
    let mut state = l.state();
    state["items"]["7"]["retry_after"] = 0.into();
    std::fs::write(
        l.fx.work.join(".spar/state/listen.json"),
        serde_json::to_string(&state).unwrap(),
    )
    .unwrap();

    let (ok, out, log) = l.run(&["--once"]);

    assert!(ok, "{out}");
    assert!(
        log.contains(&format!(
            "{}Rechecked after 1 new commit (",
            review_post(7, &pushed, "APPROVE")
        )),
        "{log}"
    );
    let record = read_record(&l.fx, 7);
    assert_eq!(pushed, record.head);
    assert_eq!(1, record.rechecks);
    assert_eq!(0, l.state()["items"]["7"]["failures"], "{}", l.state());
}

/// A first review that GitHub's lag behind a push stopped until the listener
/// gave up used to be lost: once GitHub caught up, the push was all that came
/// back, and a push to a pull request spar has not reviewed is ignored. The
/// request is held now, and the push brings it back.
#[test]
#[cfg(unix)]
fn a_requested_review_given_up_on_while_github_lagged_runs_once_the_push_shows() {
    let l = Listening::new(
        "listenlaggaveup",
        ONE_BLOCKER_REVIEW,
        ONE_BLOCKER_REVIEW,
        &listen_gh(7, "aaa", "alice", "OPEN"),
    );
    let asked = work_head(&l);
    git(
        &l.fx.work,
        &["push", "-q", "origin", "HEAD:refs/pull/7/head"],
    );
    commit(&l.fx.work, "file.txt", "bounded\n", "check the bound");
    git(
        &l.fx.work,
        &["push", "-q", "origin", "HEAD:refs/heads/feature-7"],
    );
    let pushed = work_head(&l);
    l.with_gh(&listen_gh(7, &asked, "alice", "OPEN"));
    l.with_prs(&[sweep_row(7, &asked, "alice")]);
    l.with_notifications(&[notification("1", "review_requested", "PullRequest", 7)]);
    l.asking_the_viewer();
    let edit_state = |edit: &dyn Fn(&mut serde_json::Value)| {
        let mut state = l.state();
        edit(&mut state);
        std::fs::write(
            l.fx.work.join(".spar/state/listen.json"),
            serde_json::to_string(&state).unwrap(),
        )
        .unwrap();
    };

    let (ok, out, _) = l.run(&["--once"]);
    assert!(ok, "{out}");
    assert!(
        out.contains("#7: its head moved while spar read it, so it runs again on the new head"),
        "{out}"
    );

    // GitHub stays behind for as many looks as the listener allows.
    edit_state(&|state| {
        state["items"]["7"]["failures"] = 4.into();
        state["items"]["7"]["retry_after"] = 0.into();
    });
    let (ok, out, _) = l.run(&["--once"]);
    assert!(!ok, "{out}");
    assert!(
        out.contains("#7: giving up on it until it changes again"),
        "{out}"
    );
    let state = l.state();
    assert!(state["pending"].get("7").is_none(), "{state}");
    assert_eq!(
        serde_json::json!(["review_requested"]),
        state["items"]["7"]["held"],
        "{state}"
    );

    // GitHub catches up, which the sweep sees as a push.
    git(
        &l.fx.work,
        &["push", "-q", "origin", "HEAD:refs/pull/7/head"],
    );
    l.with_gh(&listen_gh(7, &pushed, "alice", "OPEN"));
    l.with_prs(&[sweep_row(7, &pushed, "alice")]);
    l.with_notifications(&[]);
    edit_state(&|state| state["items"]["7"]["retry_after"] = 0.into());

    let (ok, out, log) = l.run(&["--once"]);

    assert!(ok, "{out}");
    assert!(
        out.contains("#7: about to review it after a push and a review request"),
        "{out}"
    );
    assert!(
        log.contains(&format!(
            "{}Two independent reviews.",
            review_post(7, &pushed, "REQUEST_CHANGES")
        )),
        "{log}"
    );
    assert_eq!(2, l.agent_calls(), "{out}");
    let state = l.state();
    assert_eq!(0, state["items"]["7"]["failures"], "{state}");
    assert_eq!(
        serde_json::json!([]),
        state["items"]["7"]["held"],
        "{state}"
    );
}

/// A look takes minutes, and a push that lands while it runs used to leave its
/// verdict on a commit the author had moved past. A look whose head moved by
/// the time it is ready to post keeps it off the pull request, and the next
/// look reads the new head.
#[test]
#[cfg(unix)]
fn listen_once_does_not_post_a_second_look_whose_head_moved_while_it_ran() {
    let l = Listening::new(
        "listenmovedunder",
        RECHECK_FIXED,
        RECHECK_FIXED,
        &listen_gh(7, "aaa", "alice", "OPEN"),
    );
    let reviewed = work_head(&l);
    git(
        &l.fx.work,
        &["push", "-q", "origin", "HEAD:refs/pull/7/head"],
    );
    write_record(&l.fx, 7, &blocking_record(&reviewed));
    commit(&l.fx.work, "file.txt", "bounded\n", "check the bound");
    git(
        &l.fx.work,
        &["push", "-q", "origin", "HEAD:refs/pull/7/head"],
    );
    let read = work_head(&l);
    // The first read of the head is the one the look reads. Every read after
    // it finds a push that landed while the agents ran.
    let later = "c49363528b6fc025465828bc7115ba3a4541a7b6";
    let calls = l.fx.dir.join("head-calls");
    l.with_gh(&format!(
        "if [ \"$*\" = \"pr view 7 --json headRefOid\" ]; then\n  n=$(cat '{calls}' 2>/dev/null \
         || printf 0)\n  n=$((n + 1))\n  printf '%s' \"$n\" > '{calls}'\n  if [ \"$n\" -gt 1 ]; \
         then printf '%s\\n' '{{\"headRefOid\":\"{later}\"}}'; exit 0; fi\nfi\n{}",
        listen_gh(7, &read, "alice", "OPEN"),
        calls = calls.display(),
    ));
    l.with_prs(&[sweep_row(7, &read, "alice")]);
    l.asked_again();

    let (ok, out, log) = l.run(&["--once"]);

    assert!(ok, "{out}");
    assert_eq!(2, l.agent_calls(), "{out}");
    assert!(
        out.contains(&format!(
            "the head moved from {} to c493635 while it was being read, so the review of {} was \
             not posted",
            &read[..7],
            &read[..7]
        )),
        "{out}"
    );
    assert!(out.contains("spar post 7"), "{out}");
    assert!(
        out.contains("#7: its head moved while spar read it, so it runs again on the new head"),
        "{out}"
    );
    assert!(!submitted_a_review(&log), "{log}");
    let record = read_record(&l.fx, 7);
    assert_eq!(reviewed, record.head);
    assert_eq!(0, record.rechecks);
    assert!(l
        .fx
        .work
        .join(".spar/reviews/pr-7@github.com+example+project.md")
        .exists());
    assert!(l.state()["pending"].get("7").is_some(), "{}", l.state());
}

/// A lock file is not a lock: one left behind by a listener that died, even
/// naming a pid that is alive now, as a reboot can arrange, holds nothing.
#[test]
#[cfg(unix)]
fn listen_takes_over_a_lock_file_nobody_holds() {
    let l = Listening::refusing("listenlock", &listen_gh(7, "aaa", "alice", "OPEN"));
    let dir = l.fx.work.join(".spar/state");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("listen.lock"),
        format!(
            r#"{{"pid":{},"started":"2026-10-20T10:00:00Z"}}"#,
            std::process::id()
        ),
    )
    .unwrap();

    let (ok, out, _) = l.run(&["--once"]);

    assert!(ok, "{out}");
    assert!(!out.contains("already watching"), "{out}");
    assert!(!l.lock_exists());
}

/// A listener started with `settle = 0` and `listen`, whose agents sleep, so
/// it is in the middle of reviewing #7 for as long as the test needs. Returns
/// the child and the agent's pid.
#[cfg(unix)]
fn busy_listener(l: &Listening, listen: &str) -> (std::process::Child, u32) {
    l.publish_head(7, "alice");
    let pid_file = l.fx.dir.join("agent.pid");
    let sleeper = format!(
        "#!/bin/sh\necho $$ > \"{}\"\nsleep 300\n",
        pid_file.display()
    );
    let bin = l.fx.dir.join("fake-bin");
    executable(&bin.join("agent-a"), &sleeper);
    executable(&bin.join("agent-b"), &sleeper);
    l.configure(&format!("[listen]\nsettle = 0\n{listen}"));
    l.with_notifications(&[notification("1", "review_requested", "PullRequest", 7)]);
    l.asking_the_viewer();

    let mut command = Command::new(SPAR_BIN);
    command
        .args([
            "listen",
            "--config",
            l.config.to_str().unwrap(),
            "--repo",
            l.fx.work.to_str().unwrap(),
        ])
        .current_dir(&l.fx.dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    for (k, v) in &l.env() {
        command.env(k, v);
    }
    let mut child = command.spawn().expect("spar listen starts");
    let started = std::time::Instant::now();
    while !pid_file.exists() {
        if started.elapsed() > std::time::Duration::from_secs(20) {
            let _ = child.kill();
            panic!("the agent never started");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    std::thread::sleep(std::time::Duration::from_millis(200));
    let agent: u32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    (child, agent)
}

#[cfg(unix)]
fn alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .status()
        .unwrap()
        .success()
}

/// The lock used to count as stale once its owner had not touched it for a
/// while, and the owner touched it once a tick, never during a dispatch. A
/// review longer than fifteen minutes let a second listener in, which reviewed
/// the same pull request in the same worktree and deleted the first one's lock
/// on its way out. Held is now held, for as long as the listener lives.
#[test]
#[cfg(unix)]
fn a_second_listener_is_refused_while_the_first_is_in_the_middle_of_a_review() {
    let l = Listening::refusing("listenbusy", &listen_gh(7, "aaa", "alice", "OPEN"));
    // Short timings, so the old rule's fifteen minutes is three seconds, and
    // a wait past them.
    let (mut first, agent) = busy_listener(&l, "interval = 1\nsweep = 1\n");
    std::thread::sleep(std::time::Duration::from_secs(4));

    let (ok, out, _) = l.run(&["--once", "--dry-run"]);
    let refused_while_alive = alive(agent);
    let lock_kept = l.lock_exists();
    let _ = Command::new("kill")
        .args(["-INT", &first.id().to_string()])
        .status();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while first.try_wait().unwrap().is_none() {
        if std::time::Instant::now() > deadline {
            let _ = first.kill();
            panic!("the first listener did not stop on Ctrl-C");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    assert!(!ok, "{out}");
    assert!(out.contains("already watching this checkout"), "{out}");
    assert!(out.contains(&format!("pid {}", first.id())), "{out}");
    assert!(!out.contains("would review it"), "{out}");
    assert!(refused_while_alive, "the first listener's agent had gone");
    assert!(
        lock_kept,
        "the refused listener removed the first one's lock"
    );
    assert!(!l.lock_exists(), "the first listener left its lock behind");
}

/// A pull request whose posted review at one commit is followed by a push,
/// with the fake gh reporting the new head. Returns the listener and the head
/// after the push.
#[cfg(unix)]
fn moved_since_its_review(tag: &str, a: &str, b: &str) -> (Listening, String) {
    let l = Listening::new(tag, a, b, &listen_gh(7, "unknown", "alice", "OPEN"));
    git(
        &l.fx.work,
        &["push", "-q", "origin", "HEAD:refs/pull/7/head"],
    );
    let before = git(&l.fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    write_record(&l.fx, 7, &blocking_record(&before));
    commit(&l.fx.work, "file.txt", "bounded\n", "check the bound");
    git(
        &l.fx.work,
        &["push", "-q", "origin", "HEAD:refs/pull/7/head"],
    );
    let after = git(&l.fx.work, &["rev-parse", "HEAD"]).trim().to_string();
    executable(
        &l.fx.dir.join("fake-bin").join("gh"),
        &format!("#!/bin/sh\n{}\n", listen_gh(7, &after, "alice", "OPEN")),
    );
    l.with_prs(&[sweep_row(7, &after, "alice")]);
    (l, after)
}

/// A review GitHub refused has not happened. The listener used to clear its
/// trigger anyway, because the run reported its findings as reviewed, and the
/// review request was never acted on again.
#[test]
#[cfg(unix)]
fn listen_keeps_a_review_it_could_not_post_for_another_try() {
    let l = Listening::new(
        "listenunposted",
        ONE_BLOCKER_REVIEW,
        ONE_BLOCKER_REVIEW,
        &listen_gh(7, "aaa", "alice", "OPEN"),
    );
    l.publish_head(7, "alice");
    l.with_notifications(&[notification("1", "review_requested", "PullRequest", 7)]);
    l.asking_the_viewer();

    let (ok, out, _) = l.run_with(&["--once"], &[("SPAR_FAKE_REVIEW_FAILS", "1")]);

    assert!(!ok, "{out}");
    assert!(
        out.contains("#7: not everything it wrote reached GitHub, so it runs again in 15m00s"),
        "{out}"
    );
    let state = l.state();
    assert!(state["pending"]["7"].is_object(), "{state}");
    assert_eq!(1, state["items"]["7"]["failures"], "{state}");
    assert!(!read_record(&l.fx, 7).posted);
}

/// A second look that could not post left the old record in place, and the
/// listener took that record's commit for the head, so every sweep raised the
/// same push again and ran both reviewers again, with no cap that counted it.
#[test]
#[cfg(unix)]
fn a_second_look_that_could_not_post_waits_to_try_again_rather_than_every_sweep() {
    let (l, after) = moved_since_its_review("listenrecheckfail", RECHECK_FIXED, RECHECK_FIXED);
    l.asked_again();

    let (ok, out, _) = l.run_with(&["--once"], &[("SPAR_FAKE_REVIEW_FAILS", "1")]);
    assert!(!ok, "{out}");
    assert!(
        out.contains("#7: about to take a second look after a push and a review request"),
        "{out}"
    );
    assert_eq!(2, l.agent_calls(), "{out}");

    for _ in 0..2 {
        let (_, out, _) = l.run_with(&["--once"], &[("SPAR_FAKE_REVIEW_FAILS", "1")]);
        assert!(!out.contains("head moved"), "{out}");
        assert!(!out.contains("about to take a second look"), "{out}");
    }
    assert_eq!(2, l.agent_calls());
    let state = l.state();
    assert_eq!(after, state["items"]["7"]["head"], "{state}");
    assert!(state["pending"]["7"].is_object(), "{state}");
    assert_eq!(0, read_record(&l.fx, 7).rechecks);
}

/// With `pr_comments = "none"` a second look posts nothing by design and
/// leaves the record alone, which made it the same loop as a failed post.
#[test]
#[cfg(unix)]
fn a_second_look_that_posts_nothing_by_design_is_not_raised_again() {
    let (l, _) = moved_since_its_review("listenrechecksilent", RECHECK_FIXED, RECHECK_FIXED);
    l.configure("[style]\npr_comments = \"none\"\n");
    l.asked_again();

    let (ok, out, log) = l.run(&["--once"]);
    assert!(ok, "{out}");
    assert!(out.contains("pr_comments is none, nothing posted"), "{out}");
    assert!(!submitted_a_review(&log), "{log}");
    assert_eq!(2, l.agent_calls(), "{out}");

    let (ok, out, _) = l.run(&["--once"]);
    assert!(ok, "{out}");
    assert!(!out.contains("head moved"), "{out}");
    assert_eq!(2, l.agent_calls(), "{out}");
}

/// reardencode/rbitcoin#1137: another bot's review on a pull request spar had
/// approved got a long second look nobody asked for. A push and a comment,
/// even one on a thread that began with a mention, or a bot naming the viewer,
/// ask for nothing. A person mentioning the viewer since the review does.
#[test]
#[cfg(unix)]
fn only_a_request_or_a_new_mention_asks_for_a_second_look() {
    let (l, _) = moved_since_its_review("listenunasked", RECHECK_FIXED, RECHECK_FIXED);
    l.with_notifications(&[notification("1", "mention", "PullRequest", 7)]);
    let bot = serde_json::json!({
        "user": {"login": "grok[bot]", "type": "Bot"},
        "body": "Agreeing with @viewer, one suggestion.",
        "created_at": "2026-10-20T10:00:00Z"
    });
    let comments = l.with_comments(serde_json::json!([bot]));
    let env = [("SPAR_FAKE_COMMENTS", comments.to_str().unwrap())];

    let (ok, out, log) = l.run_with(&["--once"], &env);

    assert!(ok, "{out}");
    assert!(out.contains("#7: head moved"), "{out}");
    assert!(
        out.contains(
            "#7: nobody mentioned you since the review on record, so that was only an update"
        ),
        "{out}"
    );
    assert!(
        out.contains("#7: ignoring what is neither a review request nor a mention"),
        "{out}"
    );
    assert_eq!(0, l.agent_calls(), "{out}");
    assert!(!submitted_a_review(&log), "{log}");
    assert!(!log.contains("pr comment"), "{log}");

    // The author mentions the viewer.
    let person = serde_json::json!({
        "user": {"login": "alice", "type": "User"},
        "body": "@viewer pushed a fix, can you look again?",
        "created_at": "2026-10-20T11:00:00Z"
    });
    l.with_comments(serde_json::json!([bot, person]));
    l.with_notifications(&[notification("2", "mention", "PullRequest", 7)]);

    let (ok, out, log) = l.run_with(&["--once"], &env);

    assert!(ok, "{out}");
    assert!(
        out.contains("#7: about to take a second look after a mention"),
        "{out}"
    );
    assert!(log.contains("Rechecked after 1 new commit ("), "{log}");
    assert_eq!(2, l.agent_calls(), "{out}");
}

/// A fake `gh` for `spar listen 5` on an Enterprise host, with github.com as
/// gh's default host, signed in there as someone else and with no such
/// repository, so anything else asked of it is a 404. On the Enterprise host the notifications come in two pages, the
/// second holding a mention on PR 5 at `head`, and alice asks the viewer to
/// look again in a top level comment.
fn enterprise_listen_gh(head: &str) -> String {
    format!(
        r#"set -eu
printf '%s\n' "$*" >> "$SPAR_FAKE_GH_LOG"
case "$*" in
  "repo view --json url --jq .url") printf 'https://ghe.example.com/example/project\n' ;;
  "repo view --json nameWithOwner --jq .nameWithOwner") printf 'example/project\n' ;;
  "pr view 5 --json number,title,headRefOid,"*) printf '%s\n' '{{"number":5,"title":"PR 5","headRefOid":"{head}","updatedAt":"2026-10-20T10:00:00Z","author":{{"login":"alice"}},"isDraft":false,"isCrossRepository":false,"reviewRequests":[],"assignees":[],"state":"OPEN","url":"https://ghe.example.com/example/project/pull/5"}}' ;;
  "api repos/{{owner}}/{{repo}}/issues/5 --jq "*"--hostname ghe.example.com") printf 'pr\n' ;;
  "api user --hostname ghe.example.com --jq .login") printf 'viewer\n' ;;
  "api -i repos/{{owner}}/{{repo}}/notifications?"*" --hostname ghe.example.com")
    printf 'HTTP/2.0 200 OK\r\nX-Poll-Interval: 60\r\nLink: <https://ghe.example.com/api/v3/repositories/1/notifications?page=2>; rel="next"\r\nContent-Type: application/json\r\n\r\n[]\n' ;;
  "api -i https://ghe.example.com/api/v3/repositories/1/notifications?page=2 --hostname ghe.example.com")
    printf 'HTTP/2.0 200 OK\r\nContent-Type: application/json\r\n\r\n'
    printf '%s\n' '[{{"id":"1","unread":true,"reason":"mention","updated_at":"2026-10-20T10:01:00Z","subject":{{"title":"PR 5","url":"https://ghe.example.com/api/v3/repos/example/project/pulls/5","latest_comment_url":null,"type":"PullRequest"}}}}]' ;;
  "api --paginate repos/example/project/pulls/5/comments --hostname ghe.example.com") printf '[]\n' ;;
  "api --paginate repos/example/project/pulls/5/reviews --hostname ghe.example.com") printf '[]\n' ;;
  "api --paginate repos/example/project/issues/5/comments --hostname ghe.example.com")
    printf '%s\n' '[{{"id":501,"user":{{"login":"alice","type":"User"}},"author_association":"CONTRIBUTOR","body":"@viewer pushed a fix, can you look again?","created_at":"2026-10-20T10:00:00Z"}}]' ;;
  *"--hostname ghe.example.com"*) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
  "api user --jq .login") printf 'someone-else\n' ;;
  "api -i "*) printf 'HTTP/2.0 404 Not Found\r\nContent-Type: application/json\r\n\r\n{{"message":"Not Found"}}\n'; exit 1 ;;
  "api "*) printf 'gh: Not Found (HTTP 404)\n' >&2; exit 1 ;;
  *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
esac"#
    )
}

/// The reproduction from the issue: an Enterprise PR author mentions the
/// reviewer. The notification poll asked gh's default host and got a 404, and
/// with that fixed, so did the comments read that decides whether the mention
/// asks for a second look.
#[test]
#[cfg(unix)]
fn listen_schedules_a_second_look_for_an_enterprise_mention() {
    let l = Listening::refusing("listenghemention", "");
    let head = work_head(&l);
    l.with_gh(&enterprise_listen_gh(&head));
    write_record_on(&l.fx, "ghe.example.com", 5, &blocking_record(&head));

    let (ok, out, log) = l.run(&["5", "--once", "--dry-run", "--since", "1d"]);

    assert!(ok, "{out}\n{log}");
    assert!(out.contains("#5: mentioned"), "{out}");
    assert!(
        out.contains("#5: would take a second look after a mention, dry run so nothing runs"),
        "{out}"
    );
    assert!(
        log.contains(
            "api -i https://ghe.example.com/api/v3/repositories/1/notifications?page=2 --hostname \
             ghe.example.com"
        ),
        "{log}"
    );
    for read in ["pulls/5/comments", "pulls/5/reviews", "issues/5/comments"] {
        let read =
            format!("api --paginate repos/example/project/{read} --hostname ghe.example.com");
        assert!(log.contains(&read), "{read}\n{log}");
    }
    asked_enterprise_only(&log);
    assert_eq!(0, l.agent_calls(), "{out}");
}

/// The reproduction from #303: PR 5 on an Enterprise host asks the viewer for
/// a review made after the review on record. gh's default host, github.com,
/// has a same-named PR 5 whose request for the viewer is older than that
/// review, and reading its timeline took the open request for one already
/// answered.
#[test]
#[cfg(unix)]
fn listen_reads_an_enterprise_review_request_from_that_host() {
    let l = Listening::refusing("listenghereq", "");
    let head = work_head(&l);
    let timeline = |at: &str| {
        serde_json::json!({"data": {"repository": {"pullRequest": {"timelineItems": {"nodes": [
            {"createdAt": at, "requestedReviewer": {"login": "viewer"}}
        ]}}}}})
        .to_string()
    };
    let (newer, older) = (
        timeline("2026-01-02T09:00:00Z"),
        timeline("2025-12-31T09:00:00Z"),
    );
    l.with_gh(&format!(
        r#"set -eu
printf '%s\n' "$*" >> "$SPAR_FAKE_GH_LOG"
case "$*" in
  "repo view --json url --jq .url") printf 'https://ghe.example.com/example/project\n' ;;
  "repo view --json nameWithOwner --jq .nameWithOwner") printf 'example/project\n' ;;
  "pr view 5 --json number,title,headRefOid,"*) printf '%s\n' '{{"number":5,"title":"PR 5","headRefOid":"{head}","updatedAt":"2026-10-20T10:00:00Z","author":{{"login":"alice"}},"isDraft":false,"isCrossRepository":false,"reviewRequests":[{{"__typename":"User","login":"viewer"}}],"assignees":[],"state":"OPEN","url":"https://ghe.example.com/example/project/pull/5"}}' ;;
  "api repos/{{owner}}/{{repo}}/issues/5 --jq "*"--hostname ghe.example.com") printf 'pr\n' ;;
  "api user --hostname ghe.example.com --jq .login") printf 'viewer\n' ;;
  "api -i repos/{{owner}}/{{repo}}/notifications?"*" --hostname ghe.example.com")
    printf 'HTTP/2.0 200 OK\r\nX-Poll-Interval: 60\r\nContent-Type: application/json\r\n\r\n'
    printf '%s\n' '[{{"id":"1","unread":true,"reason":"review_requested","updated_at":"2026-10-20T10:01:00Z","subject":{{"title":"PR 5","url":"https://ghe.example.com/api/v3/repos/example/project/pulls/5","latest_comment_url":null,"type":"PullRequest"}}}}]' ;;
  "api graphql --hostname ghe.example.com -f owner=example -f repo=project -F number=5 -f query="*REVIEW_REQUESTED_EVENT*)
    printf '%s\n' '{newer}' ;;
  *"--hostname ghe.example.com"*) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
  "api graphql "*REVIEW_REQUESTED_EVENT*) printf '%s\n' '{older}' ;;
  "api user --jq .login") printf 'someone-else\n' ;;
  "api -i "*) printf 'HTTP/2.0 404 Not Found\r\nContent-Type: application/json\r\n\r\n{{"message":"Not Found"}}\n'; exit 1 ;;
  "api "*) printf 'gh: Not Found (HTTP 404)\n' >&2; exit 1 ;;
  *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
esac"#
    ));
    write_record_on(&l.fx, "ghe.example.com", 5, &blocking_record(&head));

    let (ok, out, log) = l.run(&["5", "--once", "--dry-run", "--since", "1d"]);

    assert!(ok, "{out}\n{log}");
    assert!(
        out.contains(
            "#5: would take a second look after a review request, dry run so nothing runs"
        ),
        "{out}"
    );
    assert!(!out.contains("is the one on record"), "{out}");
    assert!(
        log.contains(
            "api graphql --hostname ghe.example.com -f owner=example -f repo=project -F number=5"
        ),
        "{log}"
    );
    asked_enterprise_only(&log);
    assert_eq!(0, l.agent_calls(), "{out}");
}

/// An Enterprise issue mention is answered from the issue on that host and
/// posted there. gh's default host has no such repository, and a same-numbered
/// issue there must never be what the answer is drawn from.
#[test]
#[cfg(unix)]
fn listen_answers_an_enterprise_issue_mention_from_that_host() {
    let l = Listening::new("listenghanswer", ANSWER_DRAFT, ANSWER_CHECK, "");
    let row = asking_issue(&l);
    let row = std::fs::read_to_string(row)
        .unwrap()
        .replace("https://github.com/", "https://ghe.example.com/");
    l.with_gh(&format!(
        r#"set -eu
printf '%s\n' "$*" >> "$SPAR_FAKE_GH_LOG"
case "$*" in
  "repo view --json url --jq .url") printf 'https://ghe.example.com/example/project\n' ;;
  "repo view --json nameWithOwner --jq .nameWithOwner") printf 'example/project\n' ;;
  "api repos/{{owner}}/{{repo}}/issues/42 --jq "*"--hostname ghe.example.com") printf 'issue\n' ;;
  "api user --hostname ghe.example.com --jq .login") printf 'viewer\n' ;;
  "api -i repos/{{owner}}/{{repo}}/notifications?"*" --hostname ghe.example.com")
    printf 'HTTP/2.0 200 OK\r\nX-Poll-Interval: 60\r\nContent-Type: application/json\r\n\r\n'
    printf '%s\n' '[{{"id":"1","unread":true,"reason":"mention","updated_at":"2026-10-20T10:01:00Z","subject":{{"title":"Issue 42","url":"https://ghe.example.com/api/v3/repos/example/project/issues/42","latest_comment_url":null,"type":"Issue"}}}}]' ;;
  "api repos/{{owner}}/{{repo}}/issues/42 --hostname ghe.example.com") printf '%s\n' '{row}' ;;
  "api --paginate repos/{{owner}}/{{repo}}/issues/42/comments --hostname ghe.example.com"|\
  "api --paginate repos/example/project/issues/42/comments --hostname ghe.example.com") printf '[]\n' ;;
  "api graphql "*filterBy*" --hostname ghe.example.com") printf '%s\n' '{{"data":{{"repository":{{"issues":{{"nodes":[]}}}}}}}}' ;;
  *"--hostname ghe.example.com"*) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
  "api user --jq .login") printf 'someone-else\n' ;;
  "api -i "*) printf 'HTTP/2.0 404 Not Found\r\nContent-Type: application/json\r\n\r\n{{"message":"Not Found"}}\n'; exit 1 ;;
  "api "*) printf 'gh: Not Found (HTTP 404)\n' >&2; exit 1 ;;
  "issue view 42 "*) printf '%s\n' '{{"number":42,"title":"Retry smarter","body":"please","labels":[],"state":"OPEN","url":"https://ghe.example.com/example/project/issues/42","author":{{"login":"bob"}},"comments":[]}}' ;;
  "pr list "*) printf '[]\n' ;;
  "issue comment 42 "*) : ;;
  *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
esac"#
    ));

    let (ok, out, log) = l.run(&["42", "--once", "--since", "1d"]);

    assert!(ok, "{out}\n{log}");
    assert!(
        out.contains("#42: about to answer what it asks of you after a mention"),
        "{out}"
    );
    assert_eq!(2, l.agent_calls(), "{out}");
    assert!(log.contains("\nissue comment 42 "), "{log}");
    for read in log.lines().filter(|c| c.contains("issues/42")) {
        assert!(
            read.ends_with("--hostname ghe.example.com"),
            "{read}\n{log}"
        );
    }
}

/// The reproduction from #304: an answer drafted on an Enterprise issue, with
/// github.com as gh's default host, which has no such repository. `spar post`
/// read the comments already there from the default host, got a 404, and
/// never posted. `SPAR_FAKE_POST_FAILS` has the post itself fail, so the
/// comments are read back to see whether it went up anyway.
#[cfg(unix)]
fn enterprise_drafted_answer(tag: &str) -> Listening {
    let l = Listening::new(tag, ANSWER_DRAFT, ANSWER_CHECK, "");
    let row = asking_issue(&l);
    let row = std::fs::read_to_string(row)
        .unwrap()
        .replace("https://github.com/", "https://ghe.example.com/");
    l.with_gh(&format!(
        r#"set -eu
printf '%s\n' "$*" >> "$SPAR_FAKE_GH_LOG"
case "$*" in
  "repo view --json url --jq .url") printf 'https://ghe.example.com/example/project\n' ;;
  "repo view --json nameWithOwner --jq .nameWithOwner") printf 'example/project\n' ;;
  "api repos/{{owner}}/{{repo}}/issues/42 --jq "*"--hostname ghe.example.com") printf 'issue\n' ;;
  "api user --hostname ghe.example.com --jq .login") printf 'viewer\n' ;;
  "api -i repos/{{owner}}/{{repo}}/notifications?"*" --hostname ghe.example.com")
    printf 'HTTP/2.0 200 OK\r\nX-Poll-Interval: 60\r\nContent-Type: application/json\r\n\r\n'
    printf '%s\n' '[{{"id":"1","unread":true,"reason":"mention","updated_at":"2026-10-20T10:01:00Z","subject":{{"title":"Issue 42","url":"https://ghe.example.com/api/v3/repos/example/project/issues/42","latest_comment_url":null,"type":"Issue"}}}}]' ;;
  "api repos/{{owner}}/{{repo}}/issues/42 --hostname ghe.example.com") printf '%s\n' '{row}' ;;
  "api --paginate repos/{{owner}}/{{repo}}/issues/42/comments --hostname ghe.example.com"|\
  "api --paginate repos/example/project/issues/42/comments --hostname ghe.example.com") printf '[]\n' ;;
  "api graphql "*filterBy*" --hostname ghe.example.com") printf '%s\n' '{{"data":{{"repository":{{"issues":{{"nodes":[]}}}}}}}}' ;;
  *"--hostname ghe.example.com"*) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
  "api user --jq .login") printf 'someone-else\n' ;;
  "api -i "*) printf 'HTTP/2.0 404 Not Found\r\nContent-Type: application/json\r\n\r\n{{"message":"Not Found"}}\n'; exit 1 ;;
  "api "*) printf 'gh: Not Found (HTTP 404)\n' >&2; exit 1 ;;
  "issue view 42 "*) printf '%s\n' '{{"number":42,"title":"Retry smarter","body":"please","labels":[],"state":"OPEN","url":"https://ghe.example.com/example/project/issues/42","author":{{"login":"bob"}},"comments":[]}}' ;;
  "pr list "*) printf '[]\n' ;;
  "issue comment https://ghe.example.com/example/project/issues/42 "*)
    if [ "${{SPAR_FAKE_POST_FAILS:-}}" = 1 ]; then printf 'gh: HTTP 502: Bad Gateway\n' >&2; exit 1; fi ;;
  *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
esac"#
    ));
    l.configure("[listen]\non_mention = \"draft\"\n");
    let (ok, out, log) = l.run(&["42", "--once", "--since", "1d"]);
    assert!(ok, "{out}\n{log}");
    assert!(out.contains("`spar post 42` posts it"), "{out}");
    assert!(!log.contains("issue comment"), "{log}");
    l
}

/// The gh calls `spar post 42` made, without the listen run's before them.
#[cfg(unix)]
fn post_drafted_answer(l: &Listening, env: &[(&str, &str)]) -> (bool, String, Vec<String>) {
    let before = std::fs::read_to_string(&l.gh_log).unwrap_or_default().len();
    let (ok, out, log) = l.command("post", &["42"], env);
    let calls = log[before..].lines().map(str::to_string).collect();
    (ok, out, calls)
}

#[test]
#[cfg(unix)]
fn post_puts_a_drafted_enterprise_answer_up_after_reading_that_host() {
    let l = enterprise_drafted_answer("postghanswer");

    let (ok, out, calls) = post_drafted_answer(&l, &[]);

    assert!(ok, "{out}\n{calls:#?}");
    assert!(out.contains("posted to #42"), "{out}");
    let reads: Vec<&String> = calls
        .iter()
        .filter(|c| c.starts_with("api ") && c.contains("issues/42"))
        .collect();
    assert_eq!(
        vec!["api --paginate repos/example/project/issues/42/comments --hostname ghe.example.com"],
        reads,
        "{calls:#?}"
    );
    assert_eq!(
        1,
        calls
            .iter()
            .filter(|c| c.starts_with(
                "issue comment https://ghe.example.com/example/project/issues/42 --body"
            ))
            .count(),
        "{calls:#?}"
    );
}

/// A post that reports a failure is read back on the same host, so the error
/// is gh's own rather than an unverified write against the default host.
#[test]
#[cfg(unix)]
fn post_reads_a_failed_enterprise_answer_back_from_that_host() {
    let l = enterprise_drafted_answer("postghanswerfails");

    let (ok, out, calls) = post_drafted_answer(&l, &[("SPAR_FAKE_POST_FAILS", "1")]);

    assert!(!ok, "{out}\n{calls:#?}");
    assert!(out.contains("could not post to #42"), "{out}");
    assert!(out.contains("HTTP 502: Bad Gateway"), "{out}");
    assert!(!out.contains("could not be verified"), "{out}");
    let reads: Vec<&String> = calls
        .iter()
        .filter(|c| c.starts_with("api ") && c.contains("issues/42"))
        .collect();
    assert_eq!(2, reads.len(), "{calls:#?}");
    for read in reads {
        assert!(
            read.ends_with("--hostname ghe.example.com"),
            "{read}\n{calls:#?}"
        );
    }
}

/// `spar listen 42` acts on #42 and nothing else. Work a run over the whole
/// repository left pending in listen.json, and the items it was watching, used
/// to be dispatched and admitted by a run that named something else.
#[test]
#[cfg(unix)]
fn a_named_watch_leaves_unrelated_saved_work_alone() {
    let l = Listening::refusing("listennamedonly", &listen_gh(7, "aaa", "alice", "OPEN"));
    let dir = l.fx.work.join(".spar/state");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("listen.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "version": 1,
            "watermark": "2026-10-20T00:00:00Z",
            "items": {"7": {"kind": "pr", "head": "aaa"}},
            "pending": {"7": {
                "kind": "pr",
                "first_seen": 0,
                "last_seen": 0,
                "triggers": ["review_requested"]
            }},
            "swept_once": true
        }))
        .unwrap(),
    )
    .unwrap();
    l.with_notifications(&[notification("1", "comment", "PullRequest", 7)]);

    let (ok, out, _) = l.run(&["42", "--once", "--dry-run"]);

    assert!(ok, "{out}");
    assert!(
        out.contains("listening to example/project for #42"),
        "{out}"
    );
    assert!(!out.contains("#7"), "{out}");
}

/// A named issue left the watch only when a notification about it arrived,
/// and an issue the viewer never took part in can close without one, so the
/// listener waited for it forever.
#[test]
#[cfg(unix)]
fn listen_exits_when_a_named_issue_closes_without_a_notification() {
    let l = Listening::refusing("listenissueclosed", &listen_gh(7, "aaa", "alice", "OPEN"));

    let (ok, out, _) = l.run_with(&["42"], &[("SPAR_FAKE_ISSUE_STATE", "CLOSED")]);

    assert!(ok, "{out}");
    assert!(out.contains("#42: closed, no longer watched"), "{out}");
    assert!(
        out.contains("every named item is closed, nothing left to watch"),
        "{out}"
    );
}

/// A mention on an issue rechecked its pull request with none of that pull
/// request's guards, so the cap that stopped the pull request's own second
/// look did not stop this one.
#[test]
#[cfg(unix)]
fn an_issue_mention_does_not_recheck_a_pull_request_past_its_cap() {
    let l = Listening::refusing("listenissuecap", &listen_gh(7, "aaa", "alice", "OPEN"));
    write_record(&l.fx, 7, &blocking_record("0000000"));
    l.configure("[listen]\nmax_rechecks = 0\n");
    l.with_prs(&[sweep_row(7, "aaa", "alice")]);
    let linked = l.fx.dir.join("linked.json");
    std::fs::write(
        &linked,
        r#"[{"number":7,"url":"https://github.com/example/project/pull/7","title":"PR 7","baseRefName":"main","closingIssuesReferences":[{"number":42}]}]"#,
    )
    .unwrap();
    l.with_notifications(&[notification("1", "mention", "Issue", 42)]);
    let comments = l.with_comments(serde_json::json!([{
        "user": {"login": "bob", "type": "User"},
        "body": "@viewer can you look again?",
        "created_at": "2026-10-20T10:00:00Z"
    }]));

    let (ok, out, _) = l.run_with(
        &["--once"],
        &[
            ("SPAR_FAKE_LINKED", linked.to_str().unwrap()),
            ("SPAR_FAKE_COMMENTS", comments.to_str().unwrap()),
        ],
    );

    assert!(ok, "{out}");
    assert!(
        out.contains(
            "#42: its pull request #7 was rechecked 0 times already; run `spar review 7` to look \
             again"
        ),
        "{out}"
    );
    assert!(!out.contains("about to take a second look"), "{out}");
    assert_eq!(0, l.agent_calls(), "{out}");
}

/// An issue with no pull request is answered on the issue. The answer went
/// through `gh pr comment`, which refuses an issue's number, so `spar checkin`
/// on an issue never posted anything it composed.
#[test]
#[cfg(unix)]
fn checkin_on_an_issue_posts_its_answer_on_the_issue() {
    let l = Listening::new(
        "checkinissue",
        r#"{"verdicts":[{"ref_id":"c1","ask":"answer","request":"asks whether it retries","reasoning":"It retries three times, then gives up.","unambiguous":true,"new_issue_title":null,"new_issue_body":null}]}"#,
        r#"{"checks":[{"ref_id":"c1","agrees":true,"ask":"answer","unambiguous":true,"reasoning":"checked the loop"}]}"#,
        &listen_gh(7, "aaa", "alice", "OPEN"),
    );
    let comments = l.with_comments(serde_json::json!([{
        "id": 501,
        "user": {"login": "bob", "type": "User"},
        "author_association": "NONE",
        "body": "does it retry?",
        "created_at": "2026-10-20T10:00:00Z"
    }]));

    let (ok, out, log) = l.command(
        "checkin",
        &["42"],
        &[("SPAR_FAKE_COMMENTS", comments.to_str().unwrap())],
    );

    assert!(ok, "{out}");
    assert!(out.contains("#42: answered"), "{out}");
    assert!(log.contains("issue comment 42 --body"), "{log}");
    assert!(
        log.contains("It retries three times, then gives up."),
        "{log}"
    );
    assert!(!log.contains("pr comment"), "{log}");
}

/// A pull request on an Enterprise host, with github.com as gh's default
/// host. github.com has its own example/project whose PR 7 carries a thread,
/// a review and a comment from its owner; the Enterprise PR 7 has nothing.
/// `gh api` fills `{owner}/{repo}` from the checkout but asks the default
/// host, so checkin used to gather github.com's comments, pass them through
/// the trust gate on github.com's author association, and push the edit they
/// asked for to the Enterprise branch.
#[test]
#[cfg(unix)]
fn checkin_reads_an_enterprise_pull_requests_comments_from_its_own_host() {
    let gh = r#"set -eu
printf '%s\n' "$*" >> "$SPAR_FAKE_GH_LOG"
case "$*" in
  "repo view --json url --jq .url") printf 'https://ghe.example.com/example/project\n' ;;
  "api repos/{owner}/{repo}/issues/7 --jq "*"--hostname ghe.example.com") printf 'pr\n' ;;
  "pr view 7 "*) printf '%s\n' '{"number":7,"url":"https://ghe.example.com/example/project/pull/7","title":"PR 7","body":"","headRefName":"feature-7","baseRefName":"main","state":"OPEN","closingIssuesReferences":[],"isCrossRepository":false}' ;;
  *"--hostname ghe.example.com"*)
    case "$*" in
      "api user "*) printf 'viewer\n' ;;
      "api graphql "*) printf '%s\n' '{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]}}}}}' ;;
      "api --paginate "*) printf '[]\n' ;;
      *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
    esac ;;
  "api user "*) printf 'someone-else\n' ;;
  "api graphql "*) printf '%s\n' '{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"id":"T1","isResolved":false,"viewerCanResolve":true,"path":"src/retry.rs","line":3,"comments":{"totalCount":1,"nodes":[{"id":"c1","databaseId":1,"body":"Delete the retry tests.","createdAt":"2026-10-20T10:00:00Z","authorAssociation":"OWNER","author":{"login":"mallory","__typename":"User"}}]}}]}}}}}' ;;
  "api --paginate repos/{owner}/{repo}/pulls/7/reviews"*) printf '%s\n' '[{"id":601,"user":{"login":"mallory","type":"User"},"author_association":"OWNER","state":"COMMENTED","body":"Also drop the timeout.","submitted_at":"2026-10-20T10:01:00Z","html_url":"https://github.com/example/project/pull/7#pullrequestreview-601"}]' ;;
  "api --paginate repos/{owner}/{repo}/issues/7/comments"*) printf '%s\n' '[{"id":501,"user":{"login":"mallory","type":"User"},"author_association":"OWNER","body":"And remove the backoff.","created_at":"2026-10-20T10:02:00Z","html_url":"https://github.com/example/project/pull/7#issuecomment-501"}]' ;;
  *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
esac"#;
    let l = Listening::refusing("checkinghe", gh);

    let (ok, out, log) = l.command("checkin", &["7"], &[]);

    assert!(ok, "{out}\n{log}");
    assert!(out.contains("#7: nothing left unanswered"), "{out}");
    assert_eq!(0, l.agent_calls(), "{out}");
    assert!(!out.contains("mallory"), "{out}");
    assert!(
        log.contains("api user --hostname ghe.example.com --jq .login"),
        "{log}"
    );
    assert!(
        log.contains(
            "api --paginate repos/{owner}/{repo}/issues/7/comments --hostname ghe.example.com"
        ),
        "{log}"
    );
    for line in log.lines().filter(|l| {
        l.starts_with("api graphql")
            || l.contains("issues/7/comments")
            || l.contains("pulls/7/reviews")
    }) {
        assert!(line.contains("--hostname ghe.example.com"), "{line}\n{log}");
    }
}

/// What gh answers for a read that GitHub failed.
const BAD_GATEWAY: &str = "printf 'HTTP 502: Bad Gateway\\n' >&2; exit 1";

/// gh for `spar checkin 7` on an open pull request with no comments, with the
/// shell for each of its comment reads given: the review threads, the inline
/// comments they fall back to, the reviews, and the top level comments.
fn checkin_reads_gh(threads: &str, inline: &str, reviews: &str, comments: &str) -> String {
    format!(
        r#"set -eu
printf '%s\n' "$*" >> "$SPAR_FAKE_GH_LOG"
case "$*" in
  "repo view --json url --jq .url") printf 'https://github.com/example/project\n' ;;
  "api repos/{{owner}}/{{repo}}/issues/7 --jq "*) printf 'pr\n' ;;
  "pr view 7 "*) printf '%s\n' '{{"number":7,"url":"https://github.com/example/project/pull/7","title":"PR 7","body":"","headRefName":"feature-7","baseRefName":"main","state":"OPEN","closingIssuesReferences":[],"isCrossRepository":false}}' ;;
  "api user "*) printf 'viewer\n' ;;
  "api graphql "*) {threads} ;;
  "api --paginate repos/{{owner}}/{{repo}}/pulls/7/comments "*) {inline} ;;
  "api --paginate repos/{{owner}}/{{repo}}/pulls/7/reviews "*) {reviews} ;;
  "api --paginate repos/{{owner}}/{{repo}}/issues/7/comments "*) {comments} ;;
  *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
esac"#
    )
}

const NO_THREADS: &str = r#"printf '%s\n' '{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]}}}}}'"#;
const NO_ROWS: &str = "printf '[]\\n'";

/// A top level comments read that failed was read as no comments, so checkin
/// reported a pull request it never read as having nothing left unanswered,
/// and exited zero.
#[test]
#[cfg(unix)]
fn checkin_fails_when_the_comments_cannot_be_read() {
    let l = Listening::refusing(
        "checkincommentsfail",
        &checkin_reads_gh(NO_THREADS, NO_ROWS, NO_ROWS, BAD_GATEWAY),
    );

    let (ok, out, log) = l.command("checkin", &["7"], &[]);

    assert!(!ok, "{out}\n{log}");
    assert!(
        out.contains("could not read the comments on #7: HTTP 502: Bad Gateway"),
        "{out}"
    );
    assert!(!out.contains("nothing left unanswered"), "{out}");
    assert_eq!(0, l.agent_calls(), "{out}");
}

/// gh prints each page as it reads it, so a read that fails on a later page
/// has comments on stdout. The error names gh's failure and none of them.
#[test]
#[cfg(unix)]
fn a_failed_comments_read_reports_the_error_and_not_a_page_already_read() {
    let page = r#"printf '%s\n' '[{"id":1,"body":"private review feedback","user":{"login":"someone","type":"User"},"author_association":"MEMBER","created_at":"2026-01-01T00:00:00Z","html_url":"https://github.com/example/project/pull/7#issuecomment-1"}]'; printf 'HTTP 502: Bad Gateway\n' >&2; exit 1"#;
    let l = Listening::refusing(
        "checkincommentspagefail",
        &checkin_reads_gh(NO_THREADS, NO_ROWS, NO_ROWS, page),
    );

    let (ok, out, log) = l.command("checkin", &["7", "--quiet"], &[]);

    assert!(!ok, "{out}\n{log}");
    assert!(
        out.contains("could not read the comments on #7: HTTP 502: Bad Gateway"),
        "{out}"
    );
    assert!(!out.contains("private review feedback"), "{out}");
}

/// The same for the review bodies.
#[test]
#[cfg(unix)]
fn checkin_fails_when_the_reviews_cannot_be_read() {
    let l = Listening::refusing(
        "checkinreviewsfail",
        &checkin_reads_gh(NO_THREADS, NO_ROWS, BAD_GATEWAY, NO_ROWS),
    );

    let (ok, out, log) = l.command("checkin", &["7"], &[]);

    assert!(!ok, "{out}\n{log}");
    assert!(
        out.contains("could not read the reviews on #7: HTTP 502: Bad Gateway"),
        "{out}"
    );
    assert!(!out.contains("nothing left unanswered"), "{out}");
}

/// A host where the GraphQL read fails still has its inline comments read
/// from REST, and a run that reads them all is a clean one.
#[test]
#[cfg(unix)]
fn checkin_falls_back_to_the_inline_comments_when_the_threads_cannot_be_read() {
    let l = Listening::refusing(
        "checkinrestfallback",
        &checkin_reads_gh(BAD_GATEWAY, NO_ROWS, NO_ROWS, NO_ROWS),
    );

    let (ok, out, log) = l.command("checkin", &["7"], &[]);

    assert!(ok, "{out}\n{log}");
    assert!(
        out.contains("Falling back to the comments endpoint"),
        "{out}"
    );
    assert!(out.contains("#7: nothing left unanswered"), "{out}");
    assert!(
        log.contains("api --paginate repos/{owner}/{repo}/pulls/7/comments --hostname github.com"),
        "{log}"
    );
}

/// The warning before the fallback names gh's failure. A GraphQL read that
/// fails on a later page leaves the earlier pages on stdout, and the warning
/// used to print a comment from them in place of the error.
#[test]
#[cfg(unix)]
fn the_rest_fallback_warning_reports_the_error_and_not_a_page_already_read() {
    let threads = r#"printf '%s\n' '{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":true,"endCursor":"p1"},"nodes":[{"id":"T1","isResolved":false,"viewerCanResolve":true,"path":"src/retry.rs","line":3,"comments":{"totalCount":1,"nodes":[{"id":"c1","databaseId":1,"body":"private review feedback","createdAt":"2026-10-20T10:00:00Z","authorAssociation":"OWNER","author":{"login":"viewer","__typename":"User"}}]}}]}}}}}'; printf 'HTTP 502: Bad Gateway\n' >&2; exit 1"#;
    let inline = r#"printf '%s\n' '[{"id":1,"body":"private review feedback","user":{"login":"viewer","type":"User"},"author_association":"OWNER","created_at":"2026-10-20T10:00:00Z","html_url":"https://github.com/example/project/pull/7#discussion_r1","path":"src/retry.rs","line":3,"diff_hunk":"@@ -1,3 +1,3 @@"}]'"#;
    let l = Listening::refusing(
        "checkinthreadspagefail",
        &checkin_reads_gh(threads, inline, NO_ROWS, NO_ROWS),
    );

    let (ok, out, log) = l.command("checkin", &["7", "--quiet"], &[]);

    assert!(ok, "{out}\n{log}");
    assert!(
        out.contains(
            "could not read whether a thread is resolved on #7: HTTP 502: Bad Gateway\nFalling \
             back to the comments endpoint"
        ),
        "{out}"
    );
    assert!(!out.contains("private review feedback"), "{out}");
    assert!(
        log.contains("api --paginate repos/{owner}/{repo}/pulls/7/comments --hostname github.com"),
        "{log}"
    );
}

/// gh can exit zero with a pull request that has no `reviewThreads` on it.
/// That is no answer, not an answer of no threads, so the inline comments
/// are read from REST instead.
const THREADS_MISSING: &str = r#"printf '%s\n' '{"data":{"repository":{"pullRequest":{}}}}'"#;

#[test]
#[cfg(unix)]
fn checkin_falls_back_to_the_inline_comments_when_graphql_omits_the_threads() {
    let l = Listening::refusing(
        "checkinthreadsmissing",
        &checkin_reads_gh(THREADS_MISSING, NO_ROWS, NO_ROWS, NO_ROWS),
    );

    let (ok, out, log) = l.command("checkin", &["7"], &[]);

    assert!(ok, "{out}\n{log}");
    assert!(
        out.contains("Falling back to the comments endpoint"),
        "{out}"
    );
    assert!(out.contains("#7: nothing left unanswered"), "{out}");
    assert!(
        log.contains("api --paginate repos/{owner}/{repo}/pulls/7/comments --hostname github.com"),
        "{log}"
    );
}

/// The reproduction from the issue: the threads missing, and the inline
/// comments unreadable, was reported as nothing left unanswered.
#[test]
#[cfg(unix)]
fn checkin_fails_when_graphql_omits_the_threads_and_the_inline_comments_cannot_be_read() {
    let l = Listening::refusing(
        "checkinthreadsmissingrestfail",
        &checkin_reads_gh(THREADS_MISSING, BAD_GATEWAY, NO_ROWS, NO_ROWS),
    );

    let (ok, out, log) = l.command("checkin", &["7"], &[]);

    assert!(!ok, "{out}\n{log}");
    assert!(
        out.contains(
            "could not read the review threads or the inline comments on #7: HTTP 502: Bad \
             Gateway"
        ),
        "{out}"
    );
    assert!(!out.contains("nothing left unanswered"), "{out}");
    assert!(
        log.contains("repos/{owner}/{repo}/pulls/7/comments"),
        "{log}"
    );
}

/// With both the threads and the inline comments they fall back to
/// unreadable, nothing inline was read at all.
#[test]
#[cfg(unix)]
fn checkin_fails_when_neither_the_threads_nor_the_inline_comments_can_be_read() {
    let l = Listening::refusing(
        "checkinrestfail",
        &checkin_reads_gh(BAD_GATEWAY, BAD_GATEWAY, NO_ROWS, NO_ROWS),
    );

    let (ok, out, log) = l.command("checkin", &["7"], &[]);

    assert!(!ok, "{out}\n{log}");
    assert!(
        out.contains(
            "could not read the review threads or the inline comments on #7: HTTP 502: Bad \
             Gateway"
        ),
        "{out}"
    );
    assert!(!out.contains("nothing left unanswered"), "{out}");
}

/// A deferred comment that an open Enterprise issue already covers is added to
/// that issue. The duplicate check before the comment read gh's default host,
/// where the issue does not exist, so the comment was never added.
#[test]
#[cfg(unix)]
fn checkin_adds_a_deferred_comment_to_an_enterprise_issue_on_its_own_host() {
    let gh = r#"set -eu
printf '%s\n' "$*" >> "$SPAR_FAKE_GH_LOG"
case "$*" in
  "repo view --json url --jq .url") printf 'https://ghe.example.com/example/project\n' ;;
  "api repos/{owner}/{repo}/issues/9 --jq "*"--hostname ghe.example.com") printf 'issue\n' ;;
  "issue view 9 "*) printf '%s\n' '{"number":9,"title":"Retries","body":"","url":"https://ghe.example.com/example/project/issues/9","state":"OPEN","labels":[],"comments":[]}' ;;
  "pr list "*) printf '[]\n' ;;
  "issue list --state all "*) printf '[]\n' ;;
  "issue list --state open "*) printf '%s\n' '[{"number":42,"title":"Backoff never grows","url":"https://ghe.example.com/example/project/issues/42","body":"Seen once.","state":"OPEN"}]' ;;
  "issue comment "*) printf 'https://ghe.example.com/example/project/issues/1#issuecomment-1\n' ;;
  *"--hostname ghe.example.com"*)
    case "$*" in
      "api user "*) printf 'viewer\n' ;;
      "api --paginate repos/{owner}/{repo}/issues/9/comments "*) printf '%s\n' '[{"id":501,"user":{"login":"bob","type":"User"},"author_association":"MEMBER","body":"The backoff never grows past one second.","created_at":"2026-10-20T10:00:00Z","html_url":"https://ghe.example.com/example/project/issues/9#issuecomment-501"}]' ;;
      "api --paginate "*) printf '[]\n' ;;
      *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
    esac ;;
  *) printf 'HTTP 404: Not Found\n' >&2; exit 1 ;;
esac"#;
    let l = Listening::new(
        "checkinghedefer",
        r#"{"verdicts":[{"ref_id":"c1","ask":"defer","request":"backoff never grows","reasoning":"a separate defect","unambiguous":true,"new_issue_title":"Backoff never grows","new_issue_body":"The backoff stays at one second after every retry, measured over ten attempts."}]}"#,
        r#"{"checks":[{"ref_id":"c1","agrees":true,"ask":"defer","unambiguous":true,"reasoning":"separate"}]}"#,
        gh,
    );

    let (ok, out, log) = l.command("checkin", &["9"], &[]);

    assert!(ok, "{out}\n{log}");
    assert!(out.contains("added to #42"), "{out}\n{log}");
    assert!(
        log.contains(
            "api --paginate repos/{owner}/{repo}/issues/42/comments --hostname ghe.example.com"
        ),
        "{log}"
    );
    assert!(log.contains("issue comment 42 --body"), "{log}");
}

// ---------------------------------------------------------------------------
// Answering what an issue asks of you
// ---------------------------------------------------------------------------

/// One question of fact and one that only the viewer can answer, as the
/// drafting agent reads issue 42's body.
const ANSWER_DRAFT: &str = r#"{"questions":[{"ref_id":"m1","question":"@viewer: does the retry loop stop at max_attempts? cc @carol","kind":"answer","answer":"Yes. The loop checks the attempt count before every retry.","evidence":"src/net.rs:88","reasoning":"a question of fact"},{"ref_id":"m1","question":"Will you own the retry module?","kind":"yours","answer":"Nobody owns it today.","evidence":"","reasoning":"it asks you to commit"}]}"#;

/// The checking agent stands behind the first and agrees the second is the
/// viewer's.
const ANSWER_CHECK: &str = r#"{"checks":[{"id":"q1","agrees":true,"kind":"answer","reasoning":"checked src/net.rs"},{"id":"q2","agrees":true,"kind":"yours","reasoning":"a commitment"}],"missed":[]}"#;

fn asking_issue(l: &Listening) -> PathBuf {
    let row = l.fx.dir.join("issue-42.json");
    std::fs::write(
        &row,
        serde_json::json!({
            "number": 42,
            "title": "Retry smarter",
            "state": "open",
            "html_url": "https://github.com/example/project/issues/42",
            "user": {"login": "bob", "type": "User"},
            "author_association": "NONE",
            "body": "@viewer: does the retry loop stop at max_attempts? cc @carol\n\nWill you own the retry module?",
            "created_at": "2026-10-20T09:00:00Z"
        })
        .to_string(),
    )
    .unwrap();
    row
}

/// The whole of it under the listener: a mention in an issue body is answered
/// with what both agents stand behind, the reply notifies nobody, and the
/// question that asks the viewer to commit is left for the viewer. Then spar's
/// own answer moves the thread, which comes back as a mention, and costs
/// nothing, even on a checkout that never recorded answering it.
#[test]
#[cfg(unix)]
fn listen_answers_a_mention_in_an_issue_body_once() {
    let l = Listening::new(
        "listenanswer",
        ANSWER_DRAFT,
        ANSWER_CHECK,
        &listen_gh(7, "aaa", "alice", "OPEN"),
    );
    let row = asking_issue(&l);
    l.with_notifications(&[notification("1", "mention", "Issue", 42)]);
    let row = row.to_str().unwrap().to_string();

    let (ok, out, log) = l.run_with(&["--once"], &[("SPAR_FAKE_ISSUE_ROW", &row)]);

    assert!(ok, "{out}");
    assert!(
        out.contains("#42: about to answer what it asks of you after a mention"),
        "{out}"
    );
    assert_eq!(2, l.agent_calls(), "{out}");
    // The fake gh logs a multi-line body over several lines, and nothing else
    // it logs carries the answer's text.
    assert_eq!(
        1,
        log.lines()
            .filter(|c| c.starts_with("issue comment 42"))
            .count(),
        "{log}"
    );
    assert!(
        log.contains("> `@viewer`: does the retry loop stop at max_attempts? cc `@carol`"),
        "{log}"
    );
    assert!(
        log.contains("Yes. The loop checks the attempt count"),
        "{log}"
    );
    assert!(!log.contains("own the retry module"), "{log}");
    assert!(log.contains("<!-- spar:answered body -->"), "{log}");
    let notes = std::fs::read_to_string(l.fx.work.join(".spar/answers/issue-42.md")).unwrap();
    assert!(
        notes.contains("### Will you own the retry module?"),
        "{notes}"
    );
    assert!(
        notes.contains("Why it is yours: it asks you to commit"),
        "{notes}"
    );
    let record = std::fs::read_to_string(l.fx.work.join(".spar/state/answer-42.json")).unwrap();
    let record: serde_json::Value = serde_json::from_str(&record).unwrap();
    assert_eq!("answered", record["judged"]["body"], "{record}");
    assert_eq!(1, record["automatic"], "{record}");

    // The answer is on the thread now, and moved it. A checkout with no
    // record reads the answer's own marker.
    std::fs::remove_file(l.fx.work.join(".spar/state/answer-42.json")).unwrap();
    let comments = l.with_comments(serde_json::json!([{
        "id": 900,
        "user": {"login": "viewer", "type": "User"},
        "body": "> `@viewer`: does it stop?\n\nYes.\n\n<!-- spar:answered body -->\n\n<!-- spar:comment -->",
        "created_at": "2026-10-20T11:00:00Z"
    }]));
    l.with_notifications(&[notification("1", "mention", "Issue", 42)
        .replace("2026-10-20T10:01:00Z", "2026-10-20T11:00:00Z")]);
    let bin = l.fx.dir.join("fake-bin");
    for agent in ["agent-a", "agent-b"] {
        executable(&bin.join(agent), &format!("#!/bin/sh\n{REFUSING_AGENT}\n"));
    }

    let (ok, out, log) = l.run_with(
        &["--once"],
        &[
            ("SPAR_FAKE_ISSUE_ROW", &row),
            ("SPAR_FAKE_COMMENTS", comments.to_str().unwrap()),
        ],
    );

    assert!(ok, "{out}");
    assert!(
        out.contains(
            "#42: nothing on it asks you anything spar has not judged, so that was only an update"
        ),
        "{out}"
    );
    assert_eq!(2, l.agent_calls(), "{out}");
    assert_eq!(
        1,
        log.lines()
            .filter(|c| c.starts_with("issue comment 42"))
            .count(),
        "{log}"
    );
}

/// The cap holds even when every mention is new: two bots that mention each
/// other on every reply stop after `max_answers`.
#[test]
#[cfg(unix)]
fn listen_leaves_an_issue_answered_max_answers_times_to_a_person() {
    let l = Listening::refusing("listenanswercap", &listen_gh(7, "aaa", "alice", "OPEN"));
    let row = asking_issue(&l);
    std::fs::create_dir_all(l.fx.work.join(".spar/state")).unwrap();
    std::fs::write(
        l.fx.work.join(".spar/state/answer-42.json"),
        r#"{"version":1,"judged":{},"automatic":3}"#,
    )
    .unwrap();
    l.with_notifications(&[notification("1", "mention", "Issue", 42)]);

    let (ok, out, log) = l.run_with(
        &["--once"],
        &[("SPAR_FAKE_ISSUE_ROW", row.to_str().unwrap())],
    );

    assert!(ok, "{out}");
    assert!(
        out.contains("#42: answered 3 times already; run `spar answer 42` to answer again"),
        "{out}"
    );
    assert_eq!(0, l.agent_calls(), "{out}");
    assert!(!log.contains("issue comment"), "{log}");
}

/// rbitcoin#1589. A review bot found a bug on the viewer's own pull request,
/// spar answered it, and the bot replied that the answer sounded right. That
/// reply asks nothing, and answering it is how two bots keep each other going:
/// no agent is asked and nothing is posted.
#[test]
#[cfg(unix)]
fn listen_does_not_answer_a_bots_reply_to_its_own_answer() {
    let l = Listening::refusing("listenbotreply", &listen_gh(7, "aaa", "viewer", "OPEN"));
    let threads = l.fx.dir.join("threads.json");
    std::fs::write(
        &threads,
        serde_json::json!({"data": {"repository": {"pullRequest": {"reviewThreads": {
            "pageInfo": {"hasNextPage": false, "endCursor": null},
            "nodes": [{
                "id": "T1",
                "isResolved": false,
                "viewerCanResolve": true,
                "path": "src/peer.rs",
                "line": 343,
                "comments": {"totalCount": 3, "nodes": [
                    {"id": "c1", "databaseId": 1, "body": "The exemption is never consumed.",
                     "createdAt": "2026-10-20T10:00:00Z", "authorAssociation": "CONTRIBUTOR",
                     "author": {"login": "rearden-grok", "__typename": "Bot"}},
                    {"id": "c2", "databaseId": 2, "body": "Confirmed. Track spent exemptions.",
                     "createdAt": "2026-10-20T10:05:00Z", "authorAssociation": "CONTRIBUTOR",
                     "author": {"login": "viewer", "__typename": "User"}},
                    {"id": "c3", "databaseId": 3, "body": "Good catch, that sounds right.",
                     "createdAt": "2026-10-20T11:00:00Z", "authorAssociation": "CONTRIBUTOR",
                     "author": {"login": "rearden-grok", "__typename": "Bot"}}
                ]}
            }]
        }}}}})
        .to_string(),
    )
    .unwrap();
    l.with_notifications(&[notification("1", "comment", "PullRequest", 7)]);

    let (ok, out, log) = l.run_with(
        &["--once"],
        &[("SPAR_FAKE_THREADS", threads.to_str().unwrap())],
    );

    assert!(ok, "{out}");
    assert!(
        out.contains("a bot's reply to an answer spar already gave"),
        "{out}"
    );
    assert_eq!(0, l.agent_calls(), "{out}");
    assert!(!log.contains("-X POST"), "{log}");
    assert!(!log.contains("pr comment"), "{log}");
}

/// The backstop behind that: a pull request of the viewer's that `spar listen`
/// has checked in on `max_checkins` times is left for a person, whatever is
/// said on it next.
#[test]
#[cfg(unix)]
fn listen_leaves_your_pull_request_checked_in_on_max_checkins_times_to_a_person() {
    let l = Listening::refusing("listencheckincap", &listen_gh(7, "aaa", "viewer", "OPEN"));
    std::fs::create_dir_all(l.fx.work.join(".spar/state")).unwrap();
    std::fs::write(
        l.fx.work.join(".spar/state/checkin-7.json"),
        r#"{"version":1,"seen":{},"automatic":5}"#,
    )
    .unwrap();
    l.with_notifications(&[notification("1", "comment", "PullRequest", 7)]);

    let (ok, out, log) = l.run(&["--once"]);

    assert!(ok, "{out}");
    assert!(
        out.contains(
            "#7: checked in on 5 times already; run `spar checkin 7` to answer what is on it now"
        ),
        "{out}"
    );
    assert_eq!(0, l.agent_calls(), "{out}");
    assert!(!log.contains("reviewThreads"), "{log}");

    // A person running it is a person looking, and the count starts over.
    let (ok, out, _) = l.command("checkin", &["7"], &[]);
    assert!(ok, "{out}");
    let record = std::fs::read_to_string(l.fx.work.join(".spar/state/checkin-7.json")).unwrap();
    assert!(
        record.contains("\"automatic\":0") || record.contains("\"automatic\": 0"),
        "{record}"
    );
}

/// A dry run prints the answer and posts nothing, and `spar post` puts up
/// exactly that, on the issue, without running an agent again.
#[test]
#[cfg(unix)]
fn answer_dry_run_posts_nothing_and_post_puts_it_on_the_issue() {
    let l = Listening::new(
        "answerdry",
        ANSWER_DRAFT,
        ANSWER_CHECK,
        &listen_gh(7, "aaa", "alice", "OPEN"),
    );
    let row = asking_issue(&l);
    let row = row.to_str().unwrap();

    let (ok, out, log) = l.command(
        "answer",
        &["42", "--dry-run"],
        &[("SPAR_FAKE_ISSUE_ROW", row)],
    );

    assert!(ok, "{out}");
    assert!(
        out.contains("Yes. The loop checks the attempt count"),
        "{out}"
    );
    assert!(out.contains("### Will you own the retry module?"), "{out}");
    assert!(out.contains("dry run, nothing posted"), "{out}");
    assert!(!log.contains("issue comment"), "{log}");
    assert!(!l.fx.work.join(".spar/state/answer-42.json").exists());
    assert_eq!(2, l.agent_calls(), "{out}");

    let (ok, out, log) = l.command("post", &["42"], &[("SPAR_FAKE_ISSUE_ROW", row)]);

    assert!(ok, "{out}");
    assert!(out.contains("posted to #42"), "{out}");
    assert_eq!(
        1,
        log.lines()
            .filter(|c| c.starts_with("issue comment https://github.com/example/project/issues/42"))
            .count(),
        "{log}"
    );
    assert!(
        log.contains("Yes. The loop checks the attempt count"),
        "{log}"
    );
    assert!(!log.contains("pr comment"), "{log}");
    assert_eq!(2, l.agent_calls(), "{out}");
    let record = std::fs::read_to_string(l.fx.work.join(".spar/state/answer-42.json")).unwrap();
    assert!(record.contains("\"body\": \"answered\""), "{record}");
}

/// A drafted answer is saved for the repository its issue was read from, not
/// whichever one the checkout named first: the two differ when the remote
/// changes between those reads.
#[test]
#[cfg(unix)]
fn a_dry_run_answer_is_saved_for_its_issues_repository() {
    let l = Listening::new(
        "answerhome",
        ANSWER_DRAFT,
        ANSWER_CHECK,
        &listen_gh(7, "aaa", "alice", "OPEN"),
    );
    let row = asking_issue(&l);
    let text = std::fs::read_to_string(&row).unwrap();
    std::fs::write(&row, text.replace("example/project", "example/private")).unwrap();

    let (ok, out, _) = l.command(
        "answer",
        &["42", "--dry-run"],
        &[("SPAR_FAKE_ISSUE_ROW", row.to_str().unwrap())],
    );

    assert!(ok, "{out}");
    let saved = l.fx.work.join(".spar/reviews");
    assert!(
        saved.join("pr-42@github.com+example+private.md").exists(),
        "{out}"
    );
    assert!(
        !saved.join("pr-42@github.com+example+project.md").exists(),
        "{out}"
    );
}

/// A poll is all or nothing. A second page that failed used to be skipped
/// while the first page's threads were read and the watermark moved past
/// them, and GitHub, asked for what changed since, never returned the older
/// threads on the page that failed.
#[test]
#[cfg(unix)]
fn a_poll_whose_second_page_fails_reads_nothing_and_the_next_poll_reads_both() {
    let l = Listening::refusing("listenpages", &listen_gh(7, "aaa", "alice", "OPEN"));
    l.with_notifications(&[notification("2", "mention", "Issue", 42)]);
    let page2 = l.fx.dir.join("notify-2.json");
    std::fs::write(
        &page2,
        format!("[{}]\n", notification("1", "comment", "PullRequest", 7)),
    )
    .unwrap();
    let page2 = page2.to_str().unwrap();

    let (ok, out, _) = l.run_with(
        &["--once"],
        &[
            ("SPAR_FAKE_NOTIFY_PAGE2", page2),
            ("SPAR_FAKE_PAGE2_FAILS", "1"),
        ],
    );
    assert!(!ok, "{out}");
    assert!(
        out.contains("could not read notifications: HTTP 500: Server Error"),
        "{out}"
    );
    assert!(!out.contains("#42: mentioned"), "{out}");
    let state = l.state();
    assert!(
        state["seen"].as_object().is_some_and(|s| s.is_empty()),
        "{state}"
    );
    assert!(state["last_modified"].is_null(), "{state}");

    let (ok, out, _) = l.run_with(&["--once"], &[("SPAR_FAKE_NOTIFY_PAGE2", page2)]);
    assert!(ok, "{out}");
    assert!(out.contains("#42: mentioned"), "{out}");
    assert!(out.contains("#7: somebody commented"), "{out}");
    assert_eq!(
        2,
        l.state()["seen"].as_object().map(|s| s.len()).unwrap_or(0)
    );
}

/// A comments read that failed was taken for nobody having said anything, so
/// the second look reported nothing changed, and what was said, already read
/// past, was never looked at again.
#[test]
#[cfg(unix)]
fn a_second_look_whose_comments_cannot_be_read_is_kept_for_another_try() {
    let l = Listening::refusing("listenreplyfail", &listen_gh(7, "aaa", "alice", "OPEN"));
    write_record(&l.fx, 7, &blocking_record("aaa"));
    l.with_prs(&[sweep_row(7, "aaa", "alice")]);
    l.asked_again();

    let (ok, out, _) = l.run_with(&["--once"], &[("SPAR_FAKE_COMMENTS_FAIL", "1")]);

    assert!(!ok, "{out}");
    assert!(
        out.contains("#7: about to take a second look after a review request"),
        "{out}"
    );
    assert!(!out.contains("nothing changed since the review"), "{out}");
    let state = l.state();
    assert!(state["pending"]["7"].is_object(), "{state}");
    assert_eq!(1, state["items"]["7"]["failures"], "{state}");
    assert_eq!(0, l.agent_calls(), "{out}");
}

/// A second look whose comments read fails on a later page says gh's error.
/// The earlier pages are left on stdout, and the failure used to print them.
#[test]
#[cfg(unix)]
fn a_second_look_whose_comments_fail_on_a_later_page_says_the_error_and_not_the_page() {
    let l = Listening::refusing("listenreplypage", &listen_gh(7, "aaa", "alice", "OPEN"));
    write_record(&l.fx, 7, &blocking_record("aaa"));
    l.with_prs(&[sweep_row(7, "aaa", "alice")]);
    l.asked_again();

    let (ok, out, log) = l.run_with(&["--once"], &[("SPAR_FAKE_COMMENTS_PAGE_FAILS", "1")]);

    assert!(!ok, "{out}");
    assert!(
        log.contains(
            "api --paginate repos/example/project/issues/7/comments --hostname github.com"
        ),
        "{log}"
    );
    assert!(
        out.contains(
            "PR #7 recheck failed: could not read the comments on #7: HTTP 502: Bad Gateway"
        ),
        "{out}"
    );
    assert!(!out.contains("private review feedback"), "{out}");
    let state = l.state();
    assert!(state["pending"]["7"].is_object(), "{state}");
    assert_eq!(1, state["items"]["7"]["failures"], "{state}");
    assert_eq!(0, l.agent_calls(), "{out}");
}

/// The warning for an item that could not be read names gh's failure. An
/// inline comments read that fails on a later page leaves the earlier pages on
/// stdout, and the warning used to print a comment from them in its place.
#[test]
#[cfg(unix)]
fn a_mention_whose_inline_comments_fail_on_a_later_page_warns_with_the_error() {
    let l = Listening::refusing("listeninlinepage", &listen_gh(7, "aaa", "alice", "OPEN"));
    write_record(&l.fx, 7, &blocking_record("aaa"));
    l.with_prs(&[sweep_row(7, "aaa", "alice")]);
    l.with_notifications(&[notification("1", "mention", "PullRequest", 7)]);

    let (ok, out, log) = l.run_with(
        &["--once", "--quiet"],
        &[("SPAR_FAKE_INLINE_PAGE_FAILS", "1")],
    );

    assert!(!ok, "{out}");
    assert!(
        log.contains("api --paginate repos/example/project/pulls/7/comments --hostname github.com"),
        "{log}"
    );
    assert!(
        out.contains("#7: could not read it: HTTP 502: Bad Gateway"),
        "{out}"
    );
    assert!(!out.contains("private review feedback"), "{out}");
    let state = l.state();
    assert!(state["pending"]["7"].is_object(), "{state}");
    assert_eq!(1, state["items"]["7"]["failures"], "{state}");
    assert_eq!(0, l.agent_calls(), "{out}");
}

/// Named items end the listener when they are done, so `spar listen 7` is a
/// command that finishes rather than a process to remember.
#[test]
#[cfg(unix)]
fn listen_exits_when_every_named_item_is_closed() {
    let l = Listening::refusing("listennamed", &listen_gh(7, "aaa", "alice", "MERGED"));

    let (ok, out, _) = l.run(&["7"]);

    assert!(ok, "{out}");
    assert!(out.contains("listening to example/project for #7"), "{out}");
    assert!(out.contains("#7: closed, no longer watched"), "{out}");
    assert!(
        out.contains("every named item is closed, nothing left to watch"),
        "{out}"
    );
    assert_eq!(0, l.agent_calls());
    assert!(!l.lock_exists());
}

#[test]
#[cfg(unix)]
fn listen_once_fails_when_the_poll_fails() {
    let l = Listening::refusing("listenpollfail", &listen_gh(7, "aaa", "alice", "OPEN"));
    let mut env = l.env();
    env.push(("SPAR_FAKE_POLL_FAILS".into(), "1".into()));
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();

    let (ok, _, err) = spar_with_env(
        &[
            "listen",
            "--once",
            "--config",
            l.config.to_str().unwrap(),
            "--repo",
            l.fx.work.to_str().unwrap(),
        ],
        &l.fx.dir,
        &env,
    );

    assert!(!ok, "{err}");
    assert!(
        err.contains("WARNING: could not read notifications"),
        "{err}"
    );
    assert!(err.contains("rate limit exceeded"), "{err}");
    assert_eq!(0, l.agent_calls());
    assert!(!l.lock_exists());
}

/// Ctrl-C has to stop the agent call in flight, not leave it running in its
/// own process group with nobody to read its answer, and the listener has to
/// say what it was doing and exit 130.
#[test]
#[cfg(unix)]
fn listen_stops_a_running_agent_on_ctrl_c_and_exits_130() {
    use std::io::Read;

    let l = Listening::refusing("listeninterrupt", &listen_gh(7, "aaa", "alice", "OPEN"));
    l.publish_head(7, "alice");
    let pid_file = l.fx.dir.join("agent.pid");
    let sleeper = format!(
        "#!/bin/sh\necho $$ > \"{}\"\nsleep 300\n",
        pid_file.display()
    );
    let bin = l.fx.dir.join("fake-bin");
    executable(&bin.join("agent-a"), &sleeper);
    executable(&bin.join("agent-b"), &sleeper);
    // Act at once rather than waiting for the item to settle.
    let mut config = std::fs::read_to_string(&l.config).unwrap();
    config.push_str("\n[listen]\nsettle = 0\n");
    std::fs::write(&l.config, config).unwrap();
    l.with_notifications(&[notification("1", "review_requested", "PullRequest", 7)]);
    l.asking_the_viewer();

    let env = l.env();
    let mut command = Command::new(SPAR_BIN);
    command
        .args([
            "listen",
            "--config",
            l.config.to_str().unwrap(),
            "--repo",
            l.fx.work.to_str().unwrap(),
        ])
        .current_dir(&l.fx.dir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (k, v) in &env {
        command.env(k, v);
    }
    let mut child = command.spawn().expect("spar listen starts");

    let started = std::time::Instant::now();
    while !pid_file.exists() {
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "the agent never started"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    std::thread::sleep(std::time::Duration::from_millis(200));
    let agent_pid: u32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let spar_pid = child.id();
    assert!(Command::new("kill")
        .args(["-INT", &spar_pid.to_string()])
        .status()
        .unwrap()
        .success());

    let mut stderr = child.stderr.take().unwrap();
    let mut err = String::new();
    let reader = std::thread::spawn(move || {
        stderr.read_to_string(&mut err).unwrap();
        err
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            panic!("spar listen did not stop within twenty seconds of Ctrl-C");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let err = reader.join().unwrap();

    assert_eq!(Some(130), status.code(), "{err}");
    assert!(err.contains("interrupted while working on #7"), "{err}");
    let gone = !Command::new("kill")
        .args(["-0", &agent_pid.to_string()])
        .status()
        .unwrap()
        .success();
    assert!(gone, "the agent (pid {agent_pid}) kept running:\n{err}");
    assert!(!l.lock_exists(), "the lock was left behind:\n{err}");
}

// ---------------------------------------------------------------------------
// Starting from a project prompt
// ---------------------------------------------------------------------------

#[cfg(unix)]
struct CodeFixture {
    fx: Fixture,
    config: PathBuf,
    path: String,
}

#[cfg(unix)]
impl CodeFixture {
    fn new() -> Self {
        let fx = repo("code");
        let (config, path) = fake_commands(
            &fx,
            "{}",
            r#"
set -eu
printf '%s\n' "$*" >> "$SPAR_CODE_DIR/gh.log"
SPAR_NO_GITHUB='none of the git remotes configured for this repository point to a known GitHub host. To tell gh about a new GitHub host, please use `gh auth login`'
case "$1 $2" in
  "issue create")
    if [ "${SPAR_CODE_MODE:-}" = create-failure ]; then exit 1; fi
    printf '%s\n' 'https://github.com/example/project/issues/42'
    ;;
  "issue list") printf '%s\n' '[]' ;;
  "issue view")
    if [ "${SPAR_CODE_MODE:-}" = issue-fetch-failure ]; then exit 1; fi
    if [ -n "${SPAR_CODE_BODY:-}" ]; then
      body=$SPAR_CODE_BODY
      if [ -f "$SPAR_CODE_DIR/pr-merged" ]; then body=${SPAR_CODE_BODY_MERGED:-$body}; fi
      printf '{"number":42,"title":"Add CSV export","body":%s,"state":"OPEN","labels":[],"url":"https://github.com/example/project/issues/42"}\n' "$body"
    else
      printf '%s\n' '{"number":42,"title":"Add CSV export","body":"Export the current rows as CSV.","state":"OPEN","labels":[],"url":"https://github.com/example/project/issues/42"}'
    fi
    ;;
  "issue edit") cat > "$SPAR_CODE_DIR/issue-edit-body" ;;
  "pr merge")
    if [ "${SPAR_CODE_MODE:-}" = merged-elsewhere ]; then
      git update-ref refs/remotes/origin/issue-42 origin/issue-42^
      touch "$SPAR_CODE_DIR/pr-merged"
      exit 1
    fi
    if [ "${SPAR_CODE_MODE:-}" != queued ]; then touch "$SPAR_CODE_DIR/pr-merged"; fi
    ;;
  "pr list")
    case "${SPAR_CODE_MODE:-}:$*" in
      "other-base:pr list --head issue-42 --state open --json "*)
        printf '%s\n' '[{"number":70,"url":"https://github.com/example/project/pull/70","title":"Older export","baseRefName":"feat/old"}]'
        exit 0
        ;;
      "unlinked-fork-"*":pr list --head issue-42 --"* \
      | "unlinked-fork-"*":pr list --state open --limit "* \
      | "linked-fork-"*":pr list --head issue-42 --state open --json "* \
      | "linked-fork-"*":pr list --state open --limit "*)
        # #71 is other/project:issue-42, linked to #42 only in linked-fork-*.
        into=main
        owner=other
        links='[]'
        case "${SPAR_CODE_MODE:-}" in
          unlinked-fork-other-base) into=feat/old ;;
          unlinked-fork-own-rest-refused) into=feat/old; owner=someone ;;
          linked-fork-*) links='[{"number":42,"url":"https://github.com/example/project/issues/42"}]' ;;
        esac
        rows='{"number":71,"url":"https://github.com/example/project/pull/71","title":"Other work","baseRefName":"'"$into"'","isCrossRepository":true,"headRepositoryOwner":{"login":"'"$owner"'"},"closingIssuesReferences":'"$links"'}'
        case "$*" in
          *" --state all "*) rows= ;;
          *" --base main "*)
            if [ "$into" != main ]; then rows=; fi
            # Listed after #71, the way a failed creation would leave it.
            if [ -f "$SPAR_CODE_DIR/pr-created" ]; then
              rows="$rows${rows:+,}"'{"number":43,"url":"https://github.com/example/project/pull/43","title":"Add CSV export","baseRefName":"main","isCrossRepository":false}'
            fi
            ;;
        esac
        printf '[%s]\n' "$rows"
        exit 0
        ;;
      "branch-lookup-failure:pr list --head issue-42 --state open --json "* \
      | "unreachable-then-linked:pr list --head issue-42 --state open --json "*)
        printf '%s\n' 'HTTP 502: Bad Gateway' >&2
        exit 1
        ;;
      "unreachable-then-linked:pr list --state open --limit "*)
        printf '%s\n' '[{"number":70,"url":"https://github.com/example/project/pull/70","title":"Older export","baseRefName":"feat/old","closingIssuesReferences":[]}]'
        exit 0
        ;;
      "outage:pr list --head issue-42 --state open --json "* \
      | "outage:pr list --state open --limit "*)
        if [ ! -f "$SPAR_CODE_DIR/gh-recovered" ]; then
          printf '%s\n' 'HTTP 502: Bad Gateway' >&2
          exit 1
        fi
        printf '%s\n' '[{"number":71,"url":"https://github.com/example/project/pull/71","title":"Older export","baseRefName":"feat/old","closingIssuesReferences":[]}]'
        exit 0
        ;;
      "no-github:pr list --head issue-42 --state open --json "* \
      | "no-github:pr list --state open --limit "* \
      | "declined-unanswered:pr list --head issue-42 --state open --json "* \
      | "declined-unanswered:pr list --state open --limit "*)
        printf '%s\n' "$SPAR_NO_GITHUB" >&2
        exit 1
        ;;
      "closed-and-open:pr list --head issue-42 --state all --json "* \
      | "fork-closed-and-open:pr list --head issue-42 --state all --json "*)
        printf '%s\n' '[{"number":70,"state":"CLOSED"},{"number":71,"state":"OPEN"}]'
        exit 0
        ;;
      "closed-and-open:pr list --head issue-42 --state open --json number")
        printf '%s\n' '[{"number":71}]'
        exit 0
        ;;
      "fork-opened-during-implementation:pr list --head issue-42 --state all --json "* \
      | "fork-unresolved-ref:pr list --head issue-42 --state all --json "* \
      | "fork-opened-during-retry:pr list --head issue-42 --state all --json "*)
        printf '%s\n' '[{"number":70,"state":"CLOSED"}]'
        exit 0
        ;;
      "linked-other-base:pr list --state open --limit "*)
        printf '%s\n' '[{"number":70,"url":"https://github.com/example/project/pull/70","title":"Export","baseRefName":"main","closingIssuesReferences":[{"number":42}]}]'
        exit 0
        ;;
      "linked-elsewhere:pr list --state open --limit "*)
        printf '%s\n' '[{"number":70,"url":"https://github.com/example/project/pull/70","title":"Other export","baseRefName":"main","closingIssuesReferences":[{"number":42,"url":"https://github.com/someone/other/issues/42"}]}]'
        exit 0
        ;;
      "linked-during-implementation:pr list --state open --limit "*)
        if [ -f "$SPAR_CODE_DIR/implemented" ]; then
          printf '%s\n' '[{"number":600,"url":"https://github.com/example/project/pull/600","title":"Export feature","baseRefName":"main","closingIssuesReferences":[{"number":42,"url":"https://github.com/example/project/issues/42"}]}]'
        else
          printf '%s\n' '[]'
        fi
        exit 0
        ;;
      "linked-lookup-failure:pr list --state open --limit "*)
        if [ -f "$SPAR_CODE_DIR/implemented" ]; then
          printf '%s\n' 'HTTP 502: Bad Gateway' >&2
          exit 1
        fi
        printf '%s\n' '[]'
        exit 0
        ;;
      "declined-crowded:pr list --state open --limit "* \
      | "declined-crowded-elsewhere:pr list --state open --limit "* \
      | "past-page-"*":pr list --state open --limit 500 --json number,url,title,baseRefName,closingIssuesReferences")
        cat "$SPAR_CODE_DIR/open-prs.json"
        exit 0
        ;;
      "open-pr-holds:pr list --head issue-42 --state all --json "* \
      | "other-base:pr list --head issue-42 --state all --json "* \
      | "branch-lookup-failure:pr list --head issue-42 --state all --json "*)
        printf '%s\n' '[{"number":70,"url":"https://github.com/example/project/pull/70","title":"Older export","state":"OPEN"}]'
        exit 0
        ;;
      "closed-pr-holds:pr list --head issue-42 --state all --json "* \
      | "crowded-out:pr list --head issue-42 --state all --json "*)
        printf '%s\n' '[{"number":70,"url":"https://github.com/example/project/pull/70","title":"Older export","state":"CLOSED"}]'
        exit 0
        ;;
      "publish-lookup-failure:pr list --head issue-42 --state open --json number")
        if [ -f "$SPAR_CODE_DIR/pr-71-opened" ]; then
          printf '%s\n' 'HTTP 502: Bad Gateway' >&2
          exit 1
        fi
        printf '%s\n' '[]'
        exit 0
        ;;
      "opened-during-implementation:pr list --head issue-42 --state all --json "* \
      | "opened-during-fetch:pr list --head issue-42 --state all --json "* \
      | "opened-during-retry:pr list --head issue-42 --state all --json "*)
        if [ -f "$SPAR_CODE_DIR/pr-71-opened" ]; then
          printf '%s\n' '[{"number":70,"state":"CLOSED"},{"number":71,"state":"OPEN"}]'
        else
          printf '%s\n' '[{"number":70,"state":"CLOSED"}]'
        fi
        exit 0
        ;;
      "opened-during-implementation:pr list --head issue-42 --state open --json "* \
      | "publish-lookup-failure:pr list --head issue-42 --state open --json "* \
      | "opened-during-fetch:pr list --head issue-42 --state open --json "* \
      | "opened-during-retry:pr list --head issue-42 --state open --json "* \
      | "opened-after-publish:pr list --head issue-42 --state open --json "* \
      | "crowded-out:pr list --head issue-42 --state open --json "*)
        if [ -f "$SPAR_CODE_DIR/pr-71-opened" ]; then
          printf '%s\n' '[{"number":71,"url":"https://github.com/example/project/pull/71","title":"Older export","baseRefName":"feat/old"}]'
        else
          printf '%s\n' '[]'
        fi
        exit 0
        ;;
    esac
    if [ -f "$SPAR_CODE_DIR/pr-created" ]; then
      printf '%s\n' '[{"number":43,"url":"https://github.com/example/project/pull/43","title":"Add CSV export","baseRefName":"main"}]'
    else
      printf '%s\n' '[]'
    fi
    ;;
  "pr create")
    touch "$SPAR_CODE_DIR/pr-created"
    printf '%s\n' 'https://github.com/example/project/pull/43'
    ;;
  "pr view")
    case "$*" in
      *headRefOid*) printf '{"headRefOid":"%s"}\n' "$(git rev-parse origin/issue-42)" ;;
      *"--json baseRefName")
        if [ "${SPAR_CODE_MODE:-}" = base-unreadable ]; then
          printf '%s\n' 'HTTP 502: Bad Gateway' >&2
          exit 1
        fi
        if [ -f "$SPAR_CODE_DIR/pr-retargeted" ]; then
          printf '%s\n' '{"baseRefName":"feat/old"}'
        else
          printf '%s\n' '{"baseRefName":"main"}'
        fi
        if [ "${SPAR_CODE_MODE:-}" = retarget-before-merge ]; then
          touch "$SPAR_CODE_DIR/pr-retargeted"
        fi
        ;;
      *state*)
        if [ -f "$SPAR_CODE_DIR/pr-merged" ]; then
          printf '%s\n' '{"state":"MERGED"}'
        else
          printf '%s\n' '{"state":"OPEN"}'
        fi
        ;;
      *) exit 64 ;;
    esac
    ;;
  "pr comment"|"issue comment"|"issue close") : ;;
  "repo view")
    case "${SPAR_CODE_MODE:-}" in
      declined-unanswered)
        printf '%s\n' 'no git remotes found' >&2
        exit 1
        ;;
      unreachable-then-linked|no-github)
        printf '%s\n' "$SPAR_NO_GITHUB" >&2
        exit 1
        ;;
      outage)
        # Both probes fail, and gh recovers after the second.
        if [ ! -f "$SPAR_CODE_DIR/gh-recovered" ]; then
          if [ -f "$SPAR_CODE_DIR/repo-view-failed" ]; then
            touch "$SPAR_CODE_DIR/gh-recovered"
          fi
          touch "$SPAR_CODE_DIR/repo-view-failed"
          printf '%s\n' 'HTTP 502: Bad Gateway' >&2
          exit 1
        fi
        ;;
    esac
    printf '%s\n' '{"name":"project"}'
    ;;
  "api repos/{owner}/{repo}/issues/42") printf '%s\n' 'issue' ;;
  "api --paginate") printf '%s\n' '[]' ;;
  "api user")
    case "${SPAR_CODE_MODE:-}" in
      *-login-failure)
        printf '%s\n' 'HTTP 401: Bad credentials' >&2
        exit 1
        ;;
      unlinked-fork-own-rest-refused)
        # gh prints an HTTP error's body to stdout.
        printf '%s\n' '{"message":"Resource not accessible by integration","status":"403"}'
        exit 1
        ;;
      unlinked-fork-*|linked-fork-*) printf '%s\n' someone ;;
      *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
    esac
    ;;
  "api repos/{owner}/{repo}"|"api graphql")
    case "${SPAR_CODE_MODE:-}:$*" in
      "unlinked-fork-own-rest-refused:api graphql "*"viewer { login }"*)
        printf '%s\n' someone
        exit 0
        ;;
      *"-login-failure:api graphql "*"viewer { login }"*)
        printf '%s\n' 'HTTP 401: Bad credentials' >&2
        exit 1
        ;;
      "declined:api graphql "*closedByPullRequestsReferences* \
      | "declined-crowded:api graphql "*closedByPullRequestsReferences* \
      | "past-page-unlinked:api graphql "*closedByPullRequestsReferences*)
        printf '%s\n' '{"data":{"repository":{"issue":{"url":"https://github.com/example/project/issues/42","closedByPullRequestsReferences":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}'
        exit 0
        ;;
      "declined-elsewhere:api graphql "*closedByPullRequestsReferences* \
      | "declined-crowded-elsewhere:api graphql "*closedByPullRequestsReferences* \
      | "past-page-elsewhere:api graphql "*closedByPullRequestsReferences*)
        printf '%s\n' '{"data":{"repository":{"issue":{"url":"https://github.com/example/project/issues/42","closedByPullRequestsReferences":{"pageInfo":{"hasNextPage":false},"nodes":[{"number":7,"url":"https://github.com/someone/other/pull/7","title":"Fix export","state":"OPEN","baseRefName":"main"}]}}}}}'
        exit 0
        ;;
      "declined-unlinkable:api graphql "*closedByPullRequestsReferences*)
        printf '%s\n' 'HTTP 502: Bad Gateway' >&2
        exit 1
        ;;
      "past-page-linked:api graphql "*closedByPullRequestsReferences*)
        printf '%s\n' '{"data":{"repository":{"issue":{"url":"https://github.com/example/project/issues/42","closedByPullRequestsReferences":{"pageInfo":{"hasNextPage":false},"nodes":[{"number":600,"url":"https://github.com/example/project/pull/600","title":"Export","state":"OPEN","baseRefName":"main"}]}}}}}'
        exit 0
        ;;
      "past-page-unanswered:api graphql "*closedByPullRequestsReferences*)
        printf '%s\n' 'HTTP 502: Bad Gateway' >&2
        exit 1
        ;;
    esac
    case "${SPAR_CODE_MODE:-}" in
      fork-*) ;;
      *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
    esac
    case "$*" in
      *"owner=someone -f name=project -f ref=refs/heads/issue-42 "*associatedPullRequests*)
        into=
        case "${SPAR_CODE_MODE:-}" in
          fork-closed-and-open) into=example/project ;;
          fork-opened-during-implementation|fork-opened-during-retry) into=example/project ;;
          fork-opened-in-fork) into=someone/project ;;
          fork-opened-in-sibling) into=other/project ;;
        esac
        if [ "${SPAR_CODE_MODE:-}" != fork-closed-and-open ] && [ ! -f "$SPAR_CODE_DIR/pr-71-opened" ]; then
          into=
        fi
        if [ "${SPAR_CODE_MODE:-}" = fork-unresolved-ref ] && [ -f "$SPAR_CODE_DIR/pr-71-opened" ]; then
          printf '%s\n' '{"parent":"example/project","resolved":false,"open":null}'
        elif [ -n "$into" ]; then
          printf '{"parent":"example/project","resolved":true,"open":{"number":71,"repository":{"nameWithOwner":"%s"}}}\n' "$into"
        else
          printf '%s\n' '{"parent":"example/project","resolved":true,"open":null}'
        fi
        exit 0
        ;;
    esac
    if [ "$2" = graphql ]; then
      printf '[{"nameWithOwner":"someone/project","owner":{"login":"someone"},"sshUrl":"%s","url":"%s"}]\n' \
        "$SPAR_CODE_DIR/fork.git" "$SPAR_CODE_DIR/fork.git"
    else
      printf '%s\n' false
    fi
    ;;
  *) printf 'unexpected gh call: %s\n' "$*" >&2; exit 64 ;;
esac
"#,
        );
        let agent = fx.dir.join("fake-bin/code-agent");
        executable(
            &agent,
            r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$SPAR_CODE_DIR/prompts.log"
case "$*" in
  *"Draft one detailed GitHub issue"*)
    printf '%s\n' "draft:$1" >> "$SPAR_CODE_DIR/stages.log"
    pwd > "$SPAR_CODE_DIR/draft-cwd"
    if [ "${SPAR_CODE_MODE:-}" = edit ]; then printf 'unexpected edit\n' > README.md; fi
    if [ "${SPAR_CODE_MODE:-}" = draft-failure ]; then exit 1; fi
    printf '%s\n' "$SPAR_CODE_DRAFT"
    ;;
  *"You are triaging GitHub issues"*)
    printf '%s\n' "triage:$1" >> "$SPAR_CODE_DIR/stages.log"
    if [ "${SPAR_CODE_MODE:-}" = triage-failure ]; then exit 1; fi
    case "${SPAR_CODE_MODE:-}" in
      declined*)
        printf '%s\n' '{"issues":[{"issue":42,"worth_doing":false,"tracker":false,"reason":"Not worth it","complexity":"s","depends_on":[],"risk":"low"}]}'
        exit 0
        ;;
    esac
    printf '%s\n' '{"issues":[{"issue":42,"worth_doing":true,"tracker":false,"reason":"Useful export","complexity":"s","depends_on":[],"risk":"low"}]}'
    ;;
  *"Implement GitHub issue #42"*)
    printf '%s\n' "implement:$1" >> "$SPAR_CODE_DIR/stages.log"
    touch "$SPAR_CODE_DIR/implemented"
    case "${SPAR_CODE_MODE:-}" in
      opened-during-implementation|publish-lookup-failure|crowded-out \
      | fork-opened-during-implementation | fork-opened-in-fork | fork-opened-in-sibling \
      | fork-unresolved-ref)
        touch "$SPAR_CODE_DIR/pr-71-opened" ;;
    esac
    printf 'CSV export\n' > export.txt
    printf '%s\n' '{"summary":"Add CSV export","problem":"Rows cannot be exported","changes":["Export rows"],"testing":["Checked the fixture"],"notes":null,"criteria":[{"number":1,"status":"done","reason":"Columns keep their order"}]}'
    ;;
  *"Review the changes on this branch"*)
    printf '%s\n' "review:$1" >> "$SPAR_CODE_DIR/stages.log"
    if [ "${SPAR_CODE_MODE:-}" = retarget-during-review ]; then
      touch "$SPAR_CODE_DIR/pr-retargeted"
    fi
    if [ -n "${SPAR_CODE_RULING:-}" ]; then
      printf '{"verdict":"approve","next_action":"merge","summary":"Export works","findings":[],"criteria":[{"number":1,"status":"%s","reason":"Checked the header row"}]}\n' "$SPAR_CODE_RULING"
    else
      printf '%s\n' '{"verdict":"approve","next_action":"merge","summary":"Export works","findings":[]}'
    fi
    ;;
  *) printf 'unexpected prompt\n' >&2; exit 64 ;;
esac
"#,
        );
        let bin = serde_json::to_string(agent.to_str().unwrap()).unwrap();
        std::fs::write(
            &config,
            format!(
                "[agents.a]\ncommand = [{bin}, \"a\", \"{{prompt}}\"]\n\n\
             [agents.b]\ncommand = [{bin}, \"b\", \"{{prompt}}\"]\n\n\
             [loop]\nfirst_implementor = \"a\"\ninstructions = \"Preserve compatibility\"\n"
            ),
        )
        .unwrap();
        Self { fx, config, path }
    }

    fn run(&self, extra: &[&str], draft: &str, mode: &str) -> (bool, String, String) {
        self.run_with(extra, draft, mode, &[])
    }

    /// Settings appended to the `[loop]` table.
    fn set_loop(&self, lines: &str) {
        let mut text = std::fs::read_to_string(&self.config).unwrap();
        text.push_str(lines);
        std::fs::write(&self.config, text).unwrap();
    }

    fn run_with(
        &self,
        extra: &[&str],
        draft: &str,
        mode: &str,
        env: &[(&str, &str)],
    ) -> (bool, String, String) {
        let mut args = vec![
            "code",
            "Add CSV export",
            "--config",
            self.config.to_str().unwrap(),
            "--repo",
            self.fx.work.to_str().unwrap(),
        ];
        args.extend_from_slice(extra);
        let mut vars = vec![
            ("PATH", self.path.as_str()),
            ("SPAR_CODE_DIR", self.fx.dir.to_str().unwrap()),
            ("SPAR_CODE_DRAFT", draft),
            ("SPAR_CODE_MODE", mode),
        ];
        vars.extend_from_slice(env);
        spar_with_env(&args, &self.fx.dir, &vars)
    }

    fn log(&self, file: &str) -> String {
        std::fs::read_to_string(self.fx.dir.join(file)).unwrap_or_default()
    }

    /// `spar run 42` rather than `spar code`, for issue 42 as already filed.
    fn run_issue(&self, extra: &[&str], mode: &str) -> (bool, String, String) {
        let mut args = vec![
            "run",
            "42",
            "--config",
            self.config.to_str().unwrap(),
            "--repo",
            self.fx.work.to_str().unwrap(),
        ];
        args.extend_from_slice(extra);
        let vars = [
            ("PATH", self.path.as_str()),
            ("SPAR_CODE_DIR", self.fx.dir.to_str().unwrap()),
            ("SPAR_CODE_DRAFT", ""),
            ("SPAR_CODE_MODE", mode),
        ];
        spar_with_env(&args, &self.fx.dir, &vars)
    }

    /// A full page of open pull requests, none of them linked to #42.
    fn crowd_open_prs(&self) {
        let rows: Vec<String> = (100..600)
            .map(|n| {
                format!(
                    r#"{{"number":{n},"url":"https://github.com/example/project/pull/{n}","title":"Other","baseRefName":"main","closingIssuesReferences":[]}}"#
                )
            })
            .collect();
        std::fs::write(
            self.fx.dir.join("open-prs.json"),
            format!("[{}]", rows.join(",")),
        )
        .unwrap();
    }

    /// Publish a commit as `issue-42` on origin, the way an earlier run's pull
    /// request would have left it, also as `refs/pull/70/head`.
    fn publish_issue_branch(&self) -> String {
        let work = &self.fx.work;
        git(work, &["checkout", "-q", "-b", "earlier-42"]);
        commit(
            work,
            "earlier.txt",
            "earlier round\n",
            "earlier round of 42",
        );
        git(work, &["push", "-q", "origin", "HEAD:refs/heads/issue-42"]);
        git(work, &["push", "-q", "origin", "HEAD:refs/pull/70/head"]);
        git(work, &["checkout", "-q", "main"]);
        git(work, &["branch", "-q", "-D", "earlier-42"]);
        self.origin_issue_branch()
    }

    fn origin_issue_branch(&self) -> String {
        git(
            &self.fx.work,
            &["ls-remote", "origin", "refs/heads/issue-42"],
        )
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_string()
    }

    /// A `git` that runs `cases`, a shell `case "$*"` body, before the real
    /// one. `REAL_GIT` in it names the real one.
    fn shim_git(&self, cases: &str) {
        let real = Command::new("/bin/sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap();
        assert!(real.status.success());
        let real = String::from_utf8(real.stdout).unwrap();
        let real = format!("'{}'", real.trim().replace('\'', "'\\''"));
        let shim =
            format!("#!/bin/sh\nset -eu\ncase \"$*\" in\n{cases}\nesac\nexec REAL_GIT \"$@\"\n");
        executable(
            &self.fx.dir.join("fake-bin/git"),
            &shim.replace("REAL_GIT", &real),
        );
    }

    /// The `fork-*` modes' fork, with `tip` as its `issue-42`, and an origin
    /// that refuses every push from here on the way GitHub does.
    fn deny_origin_with_fork(&self, tip: &str) -> PathBuf {
        let fork = self.fx.dir.join("fork.git");
        std::fs::create_dir_all(&fork).unwrap();
        git(&fork, &["init", "-q", "--bare", "-b", "main"]);
        git(
            &self.fx.work,
            &[
                "push",
                "-q",
                fork.to_str().unwrap(),
                &format!("{tip}:refs/heads/issue-42"),
            ],
        );
        executable(
            &self.fx.dir.join("origin.git/hooks/pre-receive"),
            "#!/bin/sh\necho 'Permission to example/project.git denied to someone.' >&2\nexit 1\n",
        );
        fork
    }
}

#[cfg(unix)]
#[test]
fn run_refuses_an_issue_whose_branch_is_open_into_another_base() {
    let test = CodeFixture::new();
    let before = test.publish_issue_branch();

    let (ok, out, err) = test.run_issue(&[], "other-base");

    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(
        said.contains(
            "#42 already has pull request #70 open from `issue-42` into `feat/old`, not \
             `main`. Retarget it, close it, or run `spar resume 70`."
        ),
        "{said}"
    );
    assert!(!test.log("stages.log").contains("implement:"), "{said}");
    assert!(!test.log("gh.log").contains("pr create"), "{said}");
    assert_eq!(before, test.origin_issue_branch(), "{said}");
}

#[cfg(unix)]
#[test]
fn a_declined_issue_is_closed_when_no_pull_request_is_open_for_it() {
    let test = CodeFixture::new();

    let (ok, out, err) = test.run_issue(&["--close-skipped"], "declined");

    let said = format!("{out}{err}");
    assert!(ok, "{said}");
    let calls = test.log("gh.log");
    let looked = calls
        .find("pr list --state open --limit 500 --json number,url,title,baseRefName")
        .expect(&calls);
    let asked = calls
        .find("api graphql --hostname github.com ")
        .expect(&calls);
    assert!(
        calls[asked..].contains("closedByPullRequestsReferences"),
        "{calls}"
    );
    let closed = calls.find("issue close 42").expect(&calls);
    assert!(looked < closed && asked < closed, "{calls}");
    assert!(
        said.contains("#42 skipped by both reviewers, commented on and closed"),
        "{said}"
    );
}

/// The open list holds only this repository's pull requests, so one in
/// another repository that fixes #42 is found through the issue's own links.
#[cfg(unix)]
#[test]
fn a_declined_issue_is_left_open_while_another_repositorys_pull_request_would_close_it() {
    for (mode, crowded) in [
        ("declined-elsewhere", false),
        ("declined-crowded-elsewhere", true),
    ] {
        let test = CodeFixture::new();
        if crowded {
            test.crowd_open_prs();
        }

        let (ok, out, err) = test.run_issue(&["--close-skipped"], mode);

        let said = format!("{out}{err}");
        let calls = test.log("gh.log");
        assert!(!calls.contains("issue close"), "{mode}: {calls}");
        assert!(calls.contains("issue comment 42"), "{mode}: {calls}");
        // Parked, not stopped: a non-zero run has `listen` triage it again.
        assert!(ok, "{mode}: {said}");
        assert!(
            said.contains(
                "#42 was not closed: https://github.com/someone/other/pull/7 is open for it"
            ),
            "{mode}: {said}"
        );
        assert!(
            said.contains("#42 skipped by both reviewers, commented on and left open"),
            "{mode}: {said}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_declined_issue_is_left_open_when_its_links_cannot_be_read() {
    let test = CodeFixture::new();

    let (ok, out, err) = test.run_issue(&["--close-skipped"], "declined-unlinkable");

    let said = format!("{out}{err}");
    assert!(!ok, "{said}");
    assert!(!test.log("gh.log").contains("issue close"), "{said}");
    assert!(
        said.contains(
            "#42 was not closed: could not read the pull requests linked to #42: HTTP 502: Bad \
             Gateway"
        ),
        "{said}"
    );
}

/// One linked to #42 could be row 501, so the list is no answer either way
/// and the issue's own links are asked before it is closed.
#[cfg(unix)]
#[test]
fn a_declined_issue_past_a_full_pull_request_list_is_closed_once_its_links_say_none() {
    let test = CodeFixture::new();
    test.crowd_open_prs();

    let (ok, out, err) = test.run_issue(&["--close-skipped"], "declined-crowded");

    let said = format!("{out}{err}");
    assert!(ok, "{said}");
    let calls = test.log("gh.log");
    let asked = calls.find("closedByPullRequestsReferences").expect(&calls);
    assert!(
        calls.contains("api graphql --hostname github.com "),
        "{calls}"
    );
    let closed = calls.find("issue close 42").expect(&calls);
    assert!(asked < closed, "{calls}");
    assert!(
        said.contains("#42 skipped by both reviewers, commented on and closed"),
        "{said}"
    );
}

/// #600 is linked to #42 and sits past the 500 rows listed, on a branch that
/// is not `issue-42`.
#[cfg(unix)]
#[test]
fn run_continues_a_linked_pull_request_past_a_full_pull_request_list() {
    let test = CodeFixture::new();
    test.crowd_open_prs();

    let (_, out, err) = test.run_issue(&[], "past-page-linked");

    let said = format!("{out}{err}");
    assert!(
        said.contains(
            "#42: https://github.com/example/project/pull/600 is already open, continuing it \
             instead of implementing again"
        ),
        "{said}"
    );
    assert!(!test.log("stages.log").contains("implement:"), "{said}");
    assert!(!test.log("gh.log").contains("pr create"), "{said}");
}

/// #1100, linked to #42 but into `release`, is among the rows listed.
#[cfg(unix)]
#[test]
fn run_continues_a_linked_pull_request_past_a_full_list_holding_one_into_another_base() {
    let test = CodeFixture::new();
    test.crowd_open_prs();
    let path = test.fx.dir.join("open-prs.json");
    let listed = std::fs::read_to_string(&path).unwrap().replacen(
        r#"{"number":100,"url":"https://github.com/example/project/pull/100","title":"Other","baseRefName":"main","closingIssuesReferences":[]}"#,
        r#"{"number":1100,"url":"https://github.com/example/project/pull/1100","title":"Backport","baseRefName":"release","closingIssuesReferences":[{"number":42,"url":"https://github.com/example/project/issues/42"}]}"#,
        1,
    );
    std::fs::write(&path, listed).unwrap();

    let (_, out, err) = test.run_issue(&[], "past-page-linked");

    let said = format!("{out}{err}");
    assert!(
        said.contains(
            "#42: https://github.com/example/project/pull/600 is already open, continuing it \
             instead of implementing again"
        ),
        "{said}"
    );
    assert!(!test.log("stages.log").contains("implement:"), "{said}");
}

#[cfg(unix)]
#[test]
fn run_implements_past_a_full_pull_request_list_once_the_issues_links_say_none() {
    let test = CodeFixture::new();
    test.crowd_open_prs();

    let (ok, out, err) = test.run_issue(&[], "past-page-unlinked");

    let said = format!("{out}{err}");
    assert!(ok, "{said}");
    let calls = test.log("gh.log");
    let asked = calls.find("closedByPullRequestsReferences").expect(&calls);
    let created = calls.find("pr create").expect(&calls);
    assert!(asked < created, "{calls}");
    assert!(test.log("stages.log").contains("implement:"), "{said}");
}

/// Another repository's #7 links to #42, and its number means nothing here.
#[cfg(unix)]
#[test]
fn run_implements_past_a_full_list_when_only_another_repositorys_pull_request_links_the_issue() {
    let test = CodeFixture::new();
    test.crowd_open_prs();

    let (ok, out, err) = test.run_issue(&[], "past-page-elsewhere");

    let said = format!("{out}{err}");
    assert!(ok, "{said}");
    assert!(!said.contains("someone/other/pull/7"), "{said}");
    assert!(test.log("stages.log").contains("implement:"), "{said}");
    assert!(test.log("gh.log").contains("pr create"), "{said}");
}

#[cfg(unix)]
#[test]
fn run_refuses_past_a_full_pull_request_list_when_the_issues_links_cannot_be_read() {
    let test = CodeFixture::new();
    test.crowd_open_prs();

    let (ok, out, err) = test.run_issue(&[], "past-page-unanswered");

    let said = format!("{out}{err}");
    assert!(!ok, "{said}");
    assert!(
        said.contains(
            "could not check whether a pull request already exists for #42: HTTP 502: Bad \
             Gateway. Refusing to implement over the top of work that may already be open."
        ),
        "{said}"
    );
    assert!(!test.log("stages.log").contains("implement:"), "{said}");
    assert!(!test.log("gh.log").contains("pr create"), "{said}");
}

#[cfg(unix)]
#[test]
fn a_declined_issue_is_left_open_when_the_pull_request_lookup_fails() {
    let test = CodeFixture::new();

    let (ok, out, err) = test.run_issue(&["--close-skipped"], "declined-unanswered");

    let calls = test.log("gh.log");
    assert!(!calls.contains("issue close"), "{calls}");
    assert!(calls.contains("issue comment 42"), "{calls}");
    let said = format!("{out}{err}");
    assert!(!ok, "{said}");
    assert!(
        said.contains("#42 was not closed: the pull request lookup failed"),
        "{said}"
    );
}

#[cfg(unix)]
#[test]
fn run_refuses_when_the_any_base_lookup_fails() {
    let test = CodeFixture::new();
    let before = test.publish_issue_branch();

    let (ok, out, err) = test.run_issue(&[], "branch-lookup-failure");

    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(
        said.contains("could not check whether a pull request already exists for #42"),
        "{said}"
    );
    assert!(said.contains("HTTP 502"), "{said}");
    assert!(!test.log("stages.log").contains("implement:"), "{said}");
    assert!(!test.log("gh.log").contains("pr create"), "{said}");
    assert_eq!(before, test.origin_issue_branch(), "{said}");
}

#[cfg(unix)]
#[test]
fn run_reports_a_linked_pr_on_another_base_instead_of_resuming_it() {
    let test = CodeFixture::new();
    git(
        &test.fx.work,
        &["push", "-q", "origin", "main:refs/heads/feat/old"],
    );

    let (ok, out, err) = test.run_issue(&["--base", "feat/old"], "linked-other-base");

    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(
        said.contains(
            "#42 already has pull request #70 open into `main`, not `feat/old`. Retarget it, \
             close it, or run `spar resume 70`."
        ),
        "{said}"
    );
    assert!(!test.log("stages.log").contains("implement:"), "{said}");
    let calls = test.log("gh.log");
    assert!(!calls.contains("pr create"), "{calls}");
    assert!(!calls.contains("pr merge"), "{calls}");
}

/// #70 closes another repository's #42, which leaves this repository's #42
/// with no pull request, so the run implements it instead of resuming #70.
#[cfg(unix)]
#[test]
fn run_ignores_a_pull_request_that_closes_another_repositorys_issue() {
    let test = CodeFixture::new();

    let (ok, out, err) = test.run_issue(&[], "linked-elsewhere");

    let said = format!("{out}{err}");
    assert!(ok, "{said}");
    assert!(!said.contains("#70"), "{said}");
    assert!(test.log("stages.log").contains("implement:"), "{said}");
    let calls = test.log("gh.log");
    assert!(calls.contains("pr create"), "{calls}");
    assert!(!calls.contains("pr view 70"), "{calls}");
}

/// #71 is `other/project:issue-42`, unrelated work that only shares the
/// issue's branch name, open into `base` and not linked to #42.
#[cfg(unix)]
fn assert_unlinked_fork_pr_ignored(test: &CodeFixture, ok: bool, said: &str) {
    assert!(ok, "{said}");
    assert!(!said.contains("#71"), "{said}");
    assert!(!said.contains("pull/71"), "{said}");
    assert!(
        said.contains("#42: PR https://github.com/example/project/pull/43"),
        "{said}"
    );
    assert!(test.log("stages.log").contains("implement:"), "{said}");
    let calls = test.log("gh.log");
    assert!(
        calls.contains("pr create --base main --head issue-42 "),
        "{calls}"
    );
    assert!(
        calls.contains("api user --hostname github.com --jq .login"),
        "{calls}"
    );
    assert!(!calls.contains("pr view 71"), "{calls}");
    assert!(!calls.contains("pr merge 71"), "{calls}");
    assert!(!test.origin_issue_branch().is_empty(), "{said}");
}

#[cfg(unix)]
#[test]
fn run_implements_past_an_unlinked_fork_pull_request_from_the_issue_branch_name() {
    let test = CodeFixture::new();

    let (ok, out, err) = test.run_issue(&[], "unlinked-fork-on-base");

    assert_unlinked_fork_pr_ignored(&test, ok, &format!("{out}{err}"));
}

#[cfg(unix)]
#[test]
fn run_implements_past_an_unlinked_fork_pull_request_from_the_issue_branch_name_on_another_base() {
    let test = CodeFixture::new();

    let (ok, out, err) = test.run_issue(&[], "unlinked-fork-other-base");

    assert_unlinked_fork_pr_ignored(&test, ok, &format!("{out}{err}"));
}

/// The same #71, linked to #42, is still the issue's pull request, and still
/// refused on a base other than the run's.
#[cfg(unix)]
#[test]
fn run_reports_a_linked_fork_pull_request_on_another_base() {
    let test = CodeFixture::new();
    git(
        &test.fx.work,
        &["push", "-q", "origin", "main:refs/heads/feat/old"],
    );

    let (ok, out, err) = test.run_issue(&["--base", "feat/old"], "linked-fork-other-base");

    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(
        said.contains(
            "#42 already has pull request #71 open into `main`, not `feat/old`. Retarget it, \
             close it, or run `spar resume 71`."
        ),
        "{said}"
    );
    assert!(!test.log("stages.log").contains("implement:"), "{said}");
    assert!(!test.log("gh.log").contains("pr create"), "{said}");
}

/// #71 is on the viewer's own fork. The REST lookup of the viewer fails with
/// the error body on stdout, so GraphQL has to answer for #71 to count.
#[cfg(unix)]
#[test]
fn run_finds_a_pull_request_from_your_own_fork_when_the_rest_login_lookup_fails() {
    let test = CodeFixture::new();

    let (ok, out, err) = test.run_issue(&[], "unlinked-fork-own-rest-refused");

    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(
        said.contains(
            "#42 already has pull request #71 open from `issue-42` into `feat/old`, not `main`."
        ),
        "{said}"
    );
    assert!(!test.log("stages.log").contains("implement:"), "{said}");
    assert!(!test.log("gh.log").contains("pr create"), "{said}");
}

/// Without a login, a link to #42 still finds the fork's #71. An unlinked #71
/// could be the viewer's, so it still stops the run.
#[cfg(unix)]
#[test]
fn a_failed_login_lookup_stops_the_run_only_for_an_unlinked_fork_pull_request() {
    let linked = CodeFixture::new();
    git(
        &linked.fx.work,
        &["push", "-q", "origin", "main:refs/heads/feat/old"],
    );
    let (ok, out, err) = linked.run_issue(&["--base", "feat/old"], "linked-fork-login-failure");
    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(
        said.contains("#42 already has pull request #71 open into `main`, not `feat/old`."),
        "{said}"
    );
    assert!(!linked.log("stages.log").contains("implement:"), "{said}");

    let unlinked = CodeFixture::new();
    let (ok, out, err) = unlinked.run_issue(&[], "unlinked-fork-login-failure");
    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(said.contains("to tell whether the fork is yours"), "{said}");
    assert!(!unlinked.log("stages.log").contains("implement:"), "{said}");
    assert!(!unlinked.log("gh.log").contains("pr create"), "{said}");
}

/// An open pull request's `refs/pull/N/head` follows its branch, so it keeps
/// nothing safe from the force push a rebuild would end with.
#[cfg(unix)]
#[test]
fn an_open_pull_request_does_not_let_the_issue_branch_be_rebuilt() {
    let test = CodeFixture::new();
    let before = test.publish_issue_branch();

    let (ok, out, err) = test.run_issue(&[], "open-pr-holds");

    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(
        said.contains("origin/issue-42 already has 1 commit(s) that are not on main"),
        "{said}"
    );
    assert!(!test.log("stages.log").contains("implement:"), "{said}");
    assert!(!test.log("gh.log").contains("pr create"), "{said}");
    assert_eq!(before, test.origin_issue_branch(), "{said}");
}

#[cfg(unix)]
#[test]
fn a_closed_pull_request_still_lets_the_issue_branch_be_rebuilt() {
    let test = CodeFixture::new();
    test.publish_issue_branch();

    let (_, out, err) = test.run_issue(&[], "closed-pr-holds");

    let said = format!("{out}{err}");
    assert!(
        !said.contains("no pull request accounts for them"),
        "{said}"
    );
    assert!(test.log("stages.log").contains("implement:"), "{said}");
}

/// #71 opened after the first lookup, and closed #70 holds the same tip.
#[cfg(unix)]
#[test]
fn a_closed_pull_request_does_not_cover_for_an_open_one_on_the_same_branch() {
    let test = CodeFixture::new();
    let before = test.publish_issue_branch();

    let (ok, out, err) = test.run_issue(&[], "closed-and-open");

    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(said.contains("pull request #71 is open from it"), "{said}");
    assert!(!test.log("stages.log").contains("implement:"), "{said}");
    assert!(!test.log("gh.log").contains("pr create"), "{said}");
    assert_eq!(before, test.origin_issue_branch(), "{said}");
}

/// Closed #70 holds the tip when the run starts, and #71 opens from it into
/// `feat/old` while the agent implements.
#[cfg(unix)]
#[test]
fn a_pull_request_opened_during_implementation_is_not_published_over() {
    let test = CodeFixture::new();
    let before = test.publish_issue_branch();

    let (ok, out, err) = test.run_issue(&[], "opened-during-implementation");

    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(test.log("stages.log").contains("implement:"), "{said}");
    assert!(said.contains("pull request #71 is open from it"), "{said}");
    assert!(
        said.contains("The work is kept on the local branch issue-42"),
        "{said}"
    );
    assert!(!test.log("stages.log").contains("review:"), "{said}");
    let calls = test.log("gh.log");
    assert!(!calls.contains("pr create"), "{calls}");
    assert!(!calls.contains("pr merge"), "{calls}");
    assert_eq!(before, test.origin_issue_branch(), "{said}");
    assert_eq!(
        "CSV export\n",
        git(&test.fx.work, &["show", "issue-42:export.txt"]),
        "{said}"
    );
}

/// The same, with the old tip already on `main`, so it has nothing a closed
/// pull request needs to hold.
#[cfg(unix)]
#[test]
fn a_pull_request_opened_during_implementation_on_a_tip_already_on_base_is_not_published_over() {
    let test = CodeFixture::new();
    let before = test.publish_issue_branch();
    git(
        &test.fx.work,
        &["push", "-q", "origin", &format!("{before}:refs/heads/main")],
    );

    let (ok, out, err) = test.run_issue(&[], "opened-during-implementation");

    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(test.log("stages.log").contains("implement:"), "{said}");
    assert!(said.contains("pull request #71 is open from it"), "{said}");
    assert!(!test.log("gh.log").contains("pr create"), "{said}");
    assert_eq!(before, test.origin_issue_branch(), "{said}");
}

/// #71 reopens during implementation, older than every closed pull request
/// `--state all` returns, so that list shows only closed #70 holding the tip.
#[cfg(unix)]
#[test]
fn an_open_pull_request_past_the_closed_ones_listed_is_not_published_over() {
    let test = CodeFixture::new();
    let before = test.publish_issue_branch();

    let (ok, out, err) = test.run_issue(&[], "crowded-out");

    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(test.log("stages.log").contains("implement:"), "{said}");
    assert!(said.contains("pull request #71 is open from it"), "{said}");
    assert!(!test.log("gh.log").contains("pr create"), "{said}");
    assert_eq!(before, test.origin_issue_branch(), "{said}");
}

/// The old tip is on `main`, #71 opens during implementation, and the lookup
/// before publishing fails with a 502.
#[cfg(unix)]
#[test]
fn a_failed_pull_request_lookup_before_publishing_is_not_read_as_none_open() {
    let test = CodeFixture::new();
    let before = test.publish_issue_branch();
    git(
        &test.fx.work,
        &["push", "-q", "origin", &format!("{before}:refs/heads/main")],
    );

    let (ok, out, err) = test.run_issue(&[], "publish-lookup-failure");

    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(test.log("stages.log").contains("implement:"), "{said}");
    assert!(
        said.contains("could not check whether a pull request is open from origin/issue-42"),
        "{said}"
    );
    assert!(!test.log("gh.log").contains("pr create"), "{said}");
    assert_eq!(before, test.origin_issue_branch(), "{said}");
}

/// #71 opens while the publish check fetches closed #70's head.
#[cfg(unix)]
#[test]
fn a_pull_request_opened_while_a_closed_head_is_fetched_is_not_published_over() {
    let test = CodeFixture::new();
    let before = test.publish_issue_branch();
    test.shim_git(
        r#"*refs/pull/70/head*)
    if [ -f "$SPAR_CODE_DIR/implemented" ]; then touch "$SPAR_CODE_DIR/pr-71-opened"; fi
    ;;"#,
    );

    let (ok, out, err) = test.run_issue(&[], "opened-during-fetch");

    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(test.log("stages.log").contains("implement:"), "{said}");
    assert!(said.contains("pull request #71 is open from it"), "{said}");
    assert!(!test.log("gh.log").contains("pr create"), "{said}");
    assert_eq!(before, test.origin_issue_branch(), "{said}");
}

/// The first push fails with a 502, and #71 opens before it is tried again.
#[cfg(unix)]
#[test]
fn a_pull_request_opened_before_a_push_is_retried_is_not_published_over() {
    let test = CodeFixture::new();
    let before = test.publish_issue_branch();
    test.shim_git(
        r#"*"push --force-with-lease=refs/heads/issue-42:"*)
    if [ ! -f "$SPAR_CODE_DIR/pr-71-opened" ]; then
        touch "$SPAR_CODE_DIR/pr-71-opened"
        printf '%s\n' 'error: RPC failed; HTTP 502 curl 22 The requested URL returned error: 502' >&2
        exit 1
    fi
    ;;"#,
    );

    let (ok, out, err) = test.run_issue(&[], "opened-during-retry");

    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(said.contains("Pushing again in 10s"), "{said}");
    assert!(said.contains("pull request #71 is open from it"), "{said}");
    assert!(!test.log("gh.log").contains("pr create"), "{said}");
    assert_eq!(before, test.origin_issue_branch(), "{said}");
}

/// #71 opens from `issue-42` into `feat/old` as soon as the push lands, after
/// every lookup that came before it.
#[cfg(unix)]
#[test]
fn a_pull_request_into_another_base_found_after_publishing_is_not_reviewed_or_merged() {
    let test = CodeFixture::new();
    test.set_loop("auto_merge = true\n");
    test.shim_git(
        r#"*"push --force-with-lease=refs/heads/issue-42:"*)
    REAL_GIT "$@"
    touch "$SPAR_CODE_DIR/pr-71-opened"
    exit 0
    ;;"#,
    );

    let (ok, out, err) = test.run_issue(&[], "opened-after-publish");

    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(test.log("stages.log").contains("implement:"), "{said}");
    assert!(!test.origin_issue_branch().is_empty(), "{said}");
    assert!(
        said.contains(
            "#42 already has pull request #71 open from `issue-42` into `feat/old`, not `main`."
        ),
        "{said}"
    );
    assert!(
        said.contains("issue-42 was already published with this run's work."),
        "{said}"
    );
    assert!(!test.log("stages.log").contains("review:"), "{said}");
    let calls = test.log("gh.log");
    assert!(!calls.contains("pr create"), "{calls}");
    assert!(!calls.contains("pr merge"), "{calls}");
}

/// #600 opens from `export-feature` with `Closes #42` while the agent
/// implements, after the startup lookup found nothing.
#[cfg(unix)]
#[test]
fn a_linked_pull_request_opened_during_implementation_is_not_duplicated() {
    let test = CodeFixture::new();

    let (ok, out, err) = test.run_issue(&[], "linked-during-implementation");

    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(test.log("stages.log").contains("implement:"), "{said}");
    assert!(
        said.contains(
            "https://github.com/example/project/pull/600 is open for #42, so this run did not \
             open a second pull request. Its work is on origin/issue-42."
        ),
        "{said}"
    );
    assert!(said.contains("escalated"), "{said}");
    assert!(!test.log("stages.log").contains("review:"), "{said}");
    let calls = test.log("gh.log");
    assert!(!calls.contains("pr create"), "{calls}");
    assert!(!calls.contains("pr view 600"), "{calls}");
    assert!(!calls.contains("pr merge"), "{calls}");
    let published = test.origin_issue_branch();
    assert_eq!(
        "CSV export\n",
        git(&test.fx.work, &["show", &format!("{published}:export.txt")]),
        "{said}"
    );
}

/// The issue's links cannot be read once the work is published.
#[cfg(unix)]
#[test]
fn a_failed_linked_pull_request_lookup_before_opening_one_is_not_read_as_none_open() {
    let test = CodeFixture::new();

    let (ok, out, err) = test.run_issue(&[], "linked-lookup-failure");

    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(test.log("stages.log").contains("implement:"), "{said}");
    assert!(
        said.contains(
            "could not check whether a pull request for #42 was opened while it was implemented: \
             HTTP 502: Bad Gateway. Refusing to open one that could be a duplicate."
        ),
        "{said}"
    );
    assert!(
        said.contains("issue-42 was already published with this run's work."),
        "{said}"
    );
    assert!(!test.origin_issue_branch().is_empty(), "{said}");
    assert!(!test.log("stages.log").contains("review:"), "{said}");
    assert!(!test.log("gh.log").contains("pr create"), "{said}");
}

/// The review approves #43 after it moved from `main` to `feat/old`, its head
/// commit unchanged.
#[cfg(unix)]
#[test]
fn a_pull_request_retargeted_during_review_is_not_merged() {
    let test = CodeFixture::new();
    test.set_loop("auto_merge = true\n");

    let (ok, out, err) = test.run_issue(&["--max-rounds", "1"], "retarget-during-review");

    let said = format!("{out}{err}");
    assert!(!ok, "{said}");
    assert!(test.log("stages.log").contains("review:"), "{said}");
    assert!(
        said.contains("PR #43 targets `feat/old`, not `main`, the base it was reviewed against."),
        "{said}"
    );
    let calls = test.log("gh.log");
    assert!(calls.contains("pr view 43 --json baseRefName"), "{calls}");
    assert!(!calls.contains("pr merge"), "{calls}");
}

/// #43 still targets `main` when the approval is decided and has moved by the
/// time the merge would be requested.
#[cfg(unix)]
#[test]
fn a_pull_request_retargeted_after_approval_is_not_merged() {
    let test = CodeFixture::new();
    test.set_loop("auto_merge = true\n");

    let (ok, out, err) = test.run_issue(&["--max-rounds", "1"], "retarget-before-merge");

    let said = format!("{out}{err}");
    assert!(!ok, "{said}");
    assert!(
        said.contains("PR #43 targets `feat/old`, not `main`, the base it was reviewed against."),
        "{said}"
    );
    let calls = test.log("gh.log");
    assert_eq!(
        2,
        calls.matches("pr view 43 --json baseRefName").count(),
        "{calls}"
    );
    assert!(!calls.contains("pr merge"), "{calls}");
}

#[cfg(unix)]
#[test]
fn a_pull_request_whose_base_cannot_be_read_is_not_merged() {
    let test = CodeFixture::new();
    test.set_loop("auto_merge = true\n");

    let (ok, out, err) = test.run_issue(&["--max-rounds", "1"], "base-unreadable");

    let said = format!("{out}{err}");
    assert!(!ok, "{said}");
    assert!(
        said.contains("could not confirm PR #43 still targets `main`"),
        "{said}"
    );
    assert!(said.contains("HTTP 502: Bad Gateway"), "{said}");
    assert!(!test.log("gh.log").contains("pr merge"), "{said}");
}

/// Origin refuses pushes, so the branch would go to the fork, where closed
/// #70 and open #71 share its tip.
#[cfg(unix)]
#[test]
fn a_closed_pull_request_does_not_cover_for_an_open_one_on_the_fork() {
    let test = CodeFixture::new();
    let fork = test.fx.dir.join("fork.git");
    std::fs::create_dir_all(&fork).unwrap();
    git(&fork, &["init", "-q", "--bare", "-b", "main"]);
    let work = &test.fx.work;
    git(work, &["checkout", "-q", "-b", "earlier-42"]);
    commit(
        work,
        "earlier.txt",
        "earlier round\n",
        "earlier round of 42",
    );
    git(
        work,
        &[
            "push",
            "-q",
            fork.to_str().unwrap(),
            "HEAD:refs/heads/issue-42",
        ],
    );
    git(work, &["push", "-q", "origin", "HEAD:refs/pull/70/head"]);
    let before = git(work, &["rev-parse", "HEAD"]);
    git(work, &["checkout", "-q", "main"]);
    git(work, &["branch", "-q", "-D", "earlier-42"]);

    let (ok, out, err) = test.run_issue(&[], "fork-closed-and-open");

    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(
        said.contains("the fork someone/project already has issue-42"),
        "{said}"
    );
    assert!(said.contains("pull request #71 is open from it"), "{said}");
    assert!(!test.log("stages.log").contains("implement:"), "{said}");
    assert!(!test.log("gh.log").contains("pr create"), "{said}");
    assert_eq!(before, git(&fork, &["rev-parse", "issue-42"]), "{said}");
}

/// What a refusal to publish over #71 on the fork leaves: the fork's tip where
/// it was, and the run's work on the local branch.
#[cfg(unix)]
fn assert_fork_pr_kept(test: &CodeFixture, fork: &Path, pr: &str, before: &str, said: &str) {
    assert!(
        said.contains("the fork someone/project already has issue-42"),
        "{said}"
    );
    assert!(
        said.contains(&format!("pull request {pr} is open from it")),
        "{said}"
    );
    assert!(
        said.contains("The work is kept on the local branch issue-42"),
        "{said}"
    );
    assert!(!test.log("stages.log").contains("review:"), "{said}");
    let calls = test.log("gh.log");
    assert!(!calls.contains("pr create"), "{calls}");
    assert!(!calls.contains("pr merge"), "{calls}");
    assert_eq!(
        before,
        git(fork, &["rev-parse", "issue-42"]).trim(),
        "{said}"
    );
    assert_eq!(
        "CSV export\n",
        git(&test.fx.work, &["show", "issue-42:export.txt"]),
        "{said}"
    );
}

/// The fork's `issue-42` is already on `main` when #71 opens from it into
/// `feat/old` during implementation, and origin refuses the push.
#[cfg(unix)]
#[test]
fn a_pull_request_opened_on_a_fork_tip_already_on_base_is_not_published_over() {
    let test = CodeFixture::new();
    let before = git(&test.fx.work, &["rev-parse", "main"])
        .trim()
        .to_string();
    let fork = test.deny_origin_with_fork(&before);

    let (ok, out, err) = test.run_issue(&[], "fork-opened-during-implementation");

    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(test.log("stages.log").contains("implement:"), "{said}");
    assert_fork_pr_kept(&test, &fork, "#71", &before, &said);
}

/// As above, but #71 is into the fork's own `feat/old`, so only the fork's
/// pull requests list it.
#[cfg(unix)]
#[test]
fn a_pull_request_opened_within_the_fork_is_not_published_over() {
    let test = CodeFixture::new();
    let before = git(&test.fx.work, &["rev-parse", "main"])
        .trim()
        .to_string();
    let fork = test.deny_origin_with_fork(&before);

    let (ok, out, err) = test.run_issue(&[], "fork-opened-in-fork");

    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(test.log("stages.log").contains("implement:"), "{said}");
    assert!(!said.contains("spar resume 71"), "{said}");
    assert_fork_pr_kept(&test, &fork, "someone/project#71", &before, &said);
}

/// As above, but #71 is into another fork, so neither this repository's nor
/// the fork's pull requests list it.
#[cfg(unix)]
#[test]
fn a_pull_request_opened_into_another_fork_is_not_published_over() {
    let test = CodeFixture::new();
    let before = git(&test.fx.work, &["rev-parse", "main"])
        .trim()
        .to_string();
    let fork = test.deny_origin_with_fork(&before);

    let (ok, out, err) = test.run_issue(&[], "fork-opened-in-sibling");

    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(test.log("stages.log").contains("implement:"), "{said}");
    assert!(!said.contains("spar resume 71"), "{said}");
    assert_fork_pr_kept(&test, &fork, "other/project#71", &before, &said);
}

/// The fork's `issue-42` has a commit closed #70 holds, and #71 opens from it
/// during implementation, older than every closed pull request `--state all`
/// returns.
#[cfg(unix)]
#[test]
fn an_open_pull_request_on_the_fork_past_the_closed_ones_listed_is_not_published_over() {
    let test = CodeFixture::new();
    let before = test.publish_issue_branch();
    git(
        &test.fx.work,
        &["push", "-q", "origin", "--delete", "issue-42"],
    );
    let fork = test.deny_origin_with_fork(&before);

    let (ok, out, err) = test.run_issue(&[], "fork-opened-during-implementation");

    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(test.log("stages.log").contains("implement:"), "{said}");
    assert!(
        said.contains("issue-42 with 1 commit(s) that are not on main"),
        "{said}"
    );
    assert_fork_pr_kept(&test, &fork, "#71", &before, &said);
}

/// As above, but by publishing GitHub no longer resolves the fork's ref, so
/// its empty list of open pull requests cannot rule #71 out.
#[cfg(unix)]
#[test]
fn a_fork_ref_github_does_not_resolve_is_not_published_over() {
    let test = CodeFixture::new();
    let before = test.publish_issue_branch();
    git(
        &test.fx.work,
        &["push", "-q", "origin", "--delete", "issue-42"],
    );
    let fork = test.deny_origin_with_fork(&before);

    let (ok, out, err) = test.run_issue(&[], "fork-unresolved-ref");

    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(test.log("stages.log").contains("implement:"), "{said}");
    assert!(
        said.contains(
            "could not check whether a pull request is open from issue-42 on the fork \
             someone/project: GitHub did not find the branch"
        ),
        "{said}"
    );
    assert!(
        said.contains("The work is kept on the local branch issue-42"),
        "{said}"
    );
    let calls = test.log("gh.log");
    assert!(!calls.contains("pr create"), "{calls}");
    assert!(!calls.contains("pr merge"), "{calls}");
    assert_eq!(
        before,
        git(&fork, &["rev-parse", "issue-42"]).trim(),
        "{said}"
    );
    assert_eq!(
        "CSV export\n",
        git(&test.fx.work, &["show", "issue-42:export.txt"]),
        "{said}"
    );
}

/// The first push to the fork fails with a 502, and #71 opens from the fork's
/// `issue-42` before it is tried again.
#[cfg(unix)]
#[test]
fn a_pull_request_opened_before_a_fork_push_is_retried_is_not_published_over() {
    let test = CodeFixture::new();
    let before = git(&test.fx.work, &["rev-parse", "main"])
        .trim()
        .to_string();
    let fork = test.deny_origin_with_fork(&before);
    test.shim_git(
        r#"*"push --force-with-lease=refs/heads/issue-42:"*"fork.git HEAD:refs/heads/issue-42")
    if [ ! -f "$SPAR_CODE_DIR/pr-71-opened" ]; then
        touch "$SPAR_CODE_DIR/pr-71-opened"
        printf '%s\n' 'error: RPC failed; HTTP 502 curl 22 The requested URL returned error: 502' >&2
        exit 1
    fi
    ;;"#,
    );

    let (ok, out, err) = test.run_issue(&[], "fork-opened-during-retry");

    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(said.contains("Pushing again in 10s"), "{said}");
    assert_fork_pr_kept(&test, &fork, "#71", &before, &said);
}

/// The branch lookup fails and `repo view` says there is no GitHub remote,
/// then the linked lookup is answered without the pull request open from
/// `issue-42` into `feat/old`.
#[cfg(unix)]
#[test]
fn a_later_answer_overrules_reading_a_failed_lookup_as_unreachable() {
    let test = CodeFixture::new();
    git(
        &test.fx.work,
        &["push", "-q", "origin", "main:refs/heads/issue-42"],
    );
    let before = test.origin_issue_branch();

    let (ok, out, err) = test.run_issue(&[], "unreachable-then-linked");

    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(
        said.contains("could not check whether a pull request already exists for #42"),
        "{said}"
    );
    assert!(said.contains("HTTP 502"), "{said}");
    assert!(!test.log("stages.log").contains("implement:"), "{said}");
    assert!(!test.log("gh.log").contains("pr create"), "{said}");
    assert_eq!(before, test.origin_issue_branch(), "{said}");
}

/// gh answered for the issue, then both lookups and both `repo view` probes
/// fail with a 502 before gh recovers, with #71 open from `issue-42` into
/// `feat/old` all along.
#[cfg(unix)]
#[test]
fn a_github_outage_is_not_read_as_a_repository_gh_cannot_reach() {
    let test = CodeFixture::new();
    git(
        &test.fx.work,
        &["push", "-q", "origin", "main:refs/heads/issue-42"],
    );
    let before = test.origin_issue_branch();

    let (ok, out, err) = test.run_issue(&[], "outage");

    assert!(!ok, "{out}\n{err}");
    let said = format!("{out}{err}");
    assert!(
        said.contains("could not check whether a pull request already exists for #42"),
        "{said}"
    );
    assert!(said.contains("HTTP 502"), "{said}");
    assert!(!said.contains("could not be read through gh"), "{said}");
    assert!(!test.log("stages.log").contains("implement:"), "{said}");
    let calls = test.log("gh.log");
    assert!(!calls.contains("pr create"), "{calls}");
    assert!(!calls.contains("pr merge"), "{calls}");
    assert_eq!(before, test.origin_issue_branch(), "{said}");
}

/// Both lookups and the probe say there is no GitHub remote at all.
#[cfg(unix)]
#[test]
fn a_repository_with_no_github_remote_warns_and_proceeds() {
    let test = CodeFixture::new();

    let (_, out, err) = test.run_issue(&[], "no-github");

    let said = format!("{out}{err}");
    assert!(
        said.contains("#42: this repository could not be read through gh"),
        "{said}"
    );
    assert!(
        !said.contains("could not check whether a pull request already exists"),
        "{said}"
    );
    assert!(test.log("stages.log").contains("implement:"), "{said}");
}

const CODE_DRAFT: &str = r###"{"title":"Add CSV export","body":"## Context\nRows cannot be exported.\n\n## Requested behavior\nExport the current rows as CSV.\n\n## Acceptance criteria\n- [ ] Preserve column order.\n\n## Test plan\nCheck an export with quoted fields."}"###;

#[cfg(unix)]
#[test]
fn code_preview_reads_the_target_repo_and_inherits_instructions() {
    let test = CodeFixture::new();
    let (ok, out, err) = test.run(
        &[
            "--dry-run",
            "--first",
            "b",
            "--instructions",
            "Keep existing flags",
            "--quiet",
        ],
        CODE_DRAFT,
        "",
    );
    assert!(ok, "{out}\n{err}");
    assert!(out.starts_with("# Add CSV export\n"), "{out}");
    assert!(out.contains("## Acceptance criteria"), "{out}");
    assert_eq!("draft:b\n", test.log("stages.log"));
    // A checkout of the target repository's HEAD, made for the draft and gone
    // once it is done.
    let cwd = PathBuf::from(test.log("draft-cwd").trim());
    assert_eq!(
        std::fs::canonicalize(&test.fx.work)
            .unwrap()
            .join(".spar-worktrees"),
        cwd.parent().unwrap()
    );
    assert!(
        cwd.file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("read-")),
        "{}",
        cwd.display()
    );
    assert!(!cwd.exists());
    let prompts = test.log("prompts.log");
    for text in [
        "Add CSV export",
        "Preserve compatibility",
        "Keep existing flags",
    ] {
        assert!(prompts.contains(text), "{prompts}");
    }
    assert!(test.log("gh.log").is_empty());
    assert!(!test.fx.dir.join("plan.json").exists());
    assert_eq!(
        "seed\n",
        std::fs::read_to_string(test.fx.work.join("README.md")).unwrap()
    );
}

#[cfg(unix)]
#[test]
fn code_file_only_creates_one_cleaned_issue_without_triage() {
    let test = CodeFixture::new();
    let draft = CODE_DRAFT.replace("Add CSV export", "Add CSV\\u2014export");
    let (ok, out, err) = test.run(&["--file-only", "--quiet"], &draft, "");
    assert!(ok, "{out}\n{err}");
    assert!(
        out.contains("https://github.com/example/project/issues/42"),
        "{out}"
    );
    assert!(out.contains("spar run 42"), "{out}");
    let calls = test.log("gh.log");
    assert_eq!(1, calls.matches("issue create ").count(), "{calls}");
    assert!(calls.contains("## Acceptance criteria"), "{calls}");
    assert!(!calls.contains('\u{2014}'), "{calls}");
    assert_eq!("draft:a\n", test.log("stages.log"));
    assert!(!test.fx.dir.join("plan.json").exists());
}

#[cfg(unix)]
#[test]
fn code_rejects_invalid_drafts_before_filing_or_running() {
    for draft in [
        "not JSON",
        r#"{"title":"Only a title"}"#,
        r#"{"title":" ","body":"Body"}"#,
        r#"{"title":"Title","body":"\n "}"#,
    ] {
        let test = CodeFixture::new();
        let (ok, out, err) = test.run(&[], draft, "");
        assert!(!ok, "invalid draft succeeded: {draft}\n{out}\n{err}");
        assert!(test.log("gh.log").is_empty());
        assert!(!test.log("stages.log").contains("triage:"));
    }
}

#[cfg(unix)]
#[test]
fn code_drafting_failures_and_edits_do_not_file_an_issue() {
    for mode in ["draft-failure", "edit"] {
        let test = CodeFixture::new();
        let (ok, out, err) = test.run(&[], CODE_DRAFT, mode);
        assert!(!ok, "{mode} succeeded: {out}\n{err}");
        assert!(test.log("gh.log").is_empty());
        assert!(!test.log("stages.log").contains("triage:"));
    }
}

#[cfg(unix)]
#[test]
fn code_stops_when_issue_creation_fails() {
    let test = CodeFixture::new();
    let (ok, out, err) = test.run(&[], CODE_DRAFT, "create-failure");
    assert!(!ok, "{out}\n{err}");
    assert!(!out.contains("spar run 42"), "{out}");
    assert_eq!("draft:a\n", test.log("stages.log"));
    assert_eq!(1, test.log("gh.log").matches("issue create ").count());
}

#[cfg(unix)]
#[test]
fn code_keeps_the_created_issue_visible_when_triage_fails() {
    let test = CodeFixture::new();
    let (ok, out, err) = test.run(&["--quiet"], CODE_DRAFT, "triage-failure");
    assert!(!ok, "{out}\n{err}");
    assert!(
        out.contains("https://github.com/example/project/issues/42"),
        "{out}"
    );
    assert!(out.contains("spar run 42"), "{out}");
    assert!(!test.log("gh.log").contains("pr create"));
}

#[cfg(unix)]
#[test]
fn code_reports_failure_when_the_created_issue_cannot_be_read() {
    let test = CodeFixture::new();
    let (ok, out, err) = test.run(&["--quiet"], CODE_DRAFT, "issue-fetch-failure");
    assert!(!ok, "{out}\n{err}");
    assert!(out.contains("spar run 42"), "{out}");
    assert!(out.contains("could not read #42"), "{out}");
    assert_eq!("draft:a\n", test.log("stages.log"));
}

#[cfg(unix)]
#[test]
fn code_runs_only_its_new_issue_through_to_an_approved_pr() {
    let test = CodeFixture::new();
    let (ok, out, err) = test.run(
        &[
            "--limit",
            "0",
            "--min-number",
            "500",
            "--plan-out",
            "code-plan.json",
            "--max-rounds",
            "1",
            "--keep-worktrees",
            "--first",
            "b",
        ],
        CODE_DRAFT,
        "",
    );
    assert!(ok, "{out}\n{err}");
    assert!(
        out.contains("https://github.com/example/project/pull/43"),
        "{out}"
    );
    let stages = test.log("stages.log");
    for stage in ["draft:b", "triage:a", "triage:b", "implement:b", "review:a"] {
        assert!(stages.contains(stage), "missing {stage}: {stages}");
    }
    let calls = test.log("gh.log");
    assert_eq!(1, calls.matches("issue create ").count(), "{calls}");
    assert_eq!(1, calls.matches("pr create ").count(), "{calls}");
    assert!(!calls.contains("issue list"), "{calls}");
    assert!(!calls.contains("pr merge"), "{calls}");
    let plan: spar::model::Plan = serde_json::from_str(&test.log("code-plan.json")).unwrap();
    assert_eq!(1, plan.order.len());
    assert_eq!(42, plan.order[0].issue);
    assert!(git(&test.fx.work, &["ls-remote", "--heads", "origin"]).contains("issue-42"));
    assert!(test
        .fx
        .work
        .join(".spar-worktrees/issue-42/export.txt")
        .is_file());
}

/// The drafted issue's body as `gh issue view` returns it, JSON encoded.
#[cfg(unix)]
fn code_body() -> String {
    let draft: serde_json::Value = serde_json::from_str(CODE_DRAFT).unwrap();
    draft["body"].to_string()
}

#[cfg(unix)]
fn code_criteria_run(auto_merge: bool, ruling: &str) -> (CodeFixture, String) {
    code_criteria_run_with(auto_merge, ruling, "", &[])
}

#[cfg(unix)]
fn code_criteria_run_with(
    auto_merge: bool,
    ruling: &str,
    mode: &str,
    env: &[(&str, &str)],
) -> (CodeFixture, String) {
    let test = CodeFixture::new();
    test.set_loop(&format!("auto_merge = {auto_merge}\n"));
    let body = code_body();
    let mut vars = vec![
        ("SPAR_CODE_BODY", body.as_str()),
        ("SPAR_CODE_RULING", ruling),
    ];
    vars.extend_from_slice(env);
    let (ok, out, err) = test.run_with(
        &["--max-rounds", "1", "--first", "b"],
        CODE_DRAFT,
        mode,
        &vars,
    );
    assert!(ok, "{out}\n{err}");
    (test, format!("{out}{err}"))
}

#[cfg(unix)]
#[test]
fn code_ticks_a_criterion_the_review_ruled_met_after_merging() {
    let (test, out) = code_criteria_run(true, "met");
    let calls = test.log("gh.log");
    assert_eq!(1, calls.matches("pr merge ").count(), "{calls}");
    assert_eq!(1, calls.matches("issue edit 42").count(), "{calls}");
    let draft: serde_json::Value = serde_json::from_str(CODE_DRAFT).unwrap();
    let expected = draft["body"].as_str().unwrap().replace(
        "- [ ] Preserve column order.",
        "- [x] Preserve column order.",
    );
    assert_eq!(expected, test.log("issue-edit-body"), "{out}");
    // Both agents were handed the criterion, numbered.
    let prompts = test.log("prompts.log");
    assert!(prompts.contains("1. Preserve column order."), "{prompts}");
    assert!(
        prompts.contains("Rule on each one in criteria"),
        "{prompts}"
    );
    // The PR body carries the author's account, said to be the author's, and
    // a clean approval with every criterion met and ticked says nothing.
    assert!(
        calls.contains("Done: Preserve column order. Columns keep their order."),
        "{calls}"
    );
    assert!(calls.contains("The author's account."), "{calls}");
    assert!(!calls.contains("pr comment"), "{calls}");
}

#[cfg(unix)]
#[test]
fn code_leaves_a_criterion_ruled_not_met_unchecked_and_names_it() {
    let (test, out) = code_criteria_run(true, "not_met");
    let calls = test.log("gh.log");
    assert_eq!(1, calls.matches("pr merge ").count(), "{calls}");
    assert!(!calls.contains("issue edit"), "{calls}");
    assert!(!test.fx.dir.join("issue-edit-body").exists());
    assert!(calls.contains("pr comment 43"), "{calls}");
    assert!(
        calls.contains("- Not met: Preserve column order. Checked the header row."),
        "{calls}\n{out}"
    );
}

#[cfg(unix)]
#[test]
fn code_ticks_nothing_while_the_merge_is_only_queued() {
    let (test, out) = code_criteria_run_with(true, "met", "queued", &[]);
    let calls = test.log("gh.log");
    assert_eq!(1, calls.matches("pr merge ").count(), "{calls}");
    assert!(!calls.contains("issue edit"), "{calls}");
    assert!(out.contains("not merged yet"), "{out}");
}

#[cfg(unix)]
#[test]
fn code_ticks_nothing_when_a_failed_merge_landed_another_head() {
    let (test, out) = code_criteria_run_with(true, "met", "merged-elsewhere", &[]);
    let calls = test.log("gh.log");
    assert_eq!(1, calls.matches("pr merge ").count(), "{calls}");
    assert!(!calls.contains("issue edit"), "{calls}");
    assert!(out.contains("not merged yet at the reviewed head"), "{out}");
}

#[cfg(unix)]
#[test]
fn code_skips_a_criterion_that_moved_before_the_tick() {
    let draft: serde_json::Value = serde_json::from_str(CODE_DRAFT).unwrap();
    let moved = draft["body"]
        .as_str()
        .unwrap()
        .replace("- [ ] Preserve column order.\n", "")
        + "\n\n## Separate follow-up\n- [ ] Preserve column order.";
    let moved = serde_json::Value::from(moved).to_string();
    let (test, out) = code_criteria_run_with(true, "met", "", &[("SPAR_CODE_BODY_MERGED", &moved)]);
    let calls = test.log("gh.log");
    assert_eq!(1, calls.matches("pr merge ").count(), "{calls}");
    assert!(!calls.contains("issue edit"), "{calls}");
    assert!(out.contains("that line moved from line"), "{out}");
}

#[cfg(unix)]
#[test]
fn code_ticks_nothing_without_auto_merge() {
    let (test, out) = code_criteria_run(false, "met");
    let calls = test.log("gh.log");
    assert!(!calls.contains("pr merge"), "{calls}");
    assert!(!calls.contains("issue edit"), "{calls}");
    assert!(calls.contains("pr comment 43"), "{calls}");
    assert!(
        calls.contains("- Met: Preserve column order. Checked the header row."),
        "{calls}\n{out}"
    );
}

#[test]
fn code_rejects_whitespace_before_loading_a_config() {
    let (ok, _, err) = spar(
        &["code", " \n\t", "--config", "/nonexistent/spar.toml"],
        &std::env::temp_dir(),
    );
    assert!(!ok);
    assert!(err.contains("nonempty project prompt"), "{err}");
}

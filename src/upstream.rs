//! A defect whose cause is in a dependency's own code.
//!
//! Filing it here puts it on the wrong tracker: this repository can only work
//! around it, and the people who can fix it never hear of it. So it goes to
//! the dependency's own tracker when that is a project you maintain, and into
//! `.spar/upstream.md` when it is not, with everything needed to report it
//! there yourself.
//!
//! A project counts as yours when `maintained` lists it, or when it sits under
//! this repository's owner and GitHub says you can push to it. The push check
//! is what keeps the owner rule safe on a checkout of a large organisation's
//! repository you only contribute to: the owner matches every sibling project
//! there, and none of them is yours to file on.

use crate::config::{Config, Followups, Upstream as Mode};
use crate::error::{ErrorKind, Result};
use crate::model::{Followup, IssueRun, Upstream, UpstreamBug};
use crate::repo::Repo;
use crate::{logdim, logwarn, textsim};

/// The host a repository named as `owner/name` is taken to be on.
const DEFAULT_HOST: &str = "github.com";

/// A repository, as a dependency's metadata names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// Lowercase. `None` when the name gave none.
    pub host: Option<String>,
    pub owner: String,
    pub name: String,
}

impl Target {
    /// Read the forms a manifest's `repository` field takes: a URL, with or
    /// without `git+` and `.git`, an scp style `git@host:owner/name`, npm's
    /// `github:owner/name`, or a bare `owner/name`. Anything after the name,
    /// such as `/tree/main/crates/x`, is ignored.
    ///
    /// `None` for anything else, rather than a best guess: a wrong guess files
    /// somebody's bug report on a stranger's tracker.
    pub fn parse(text: &str) -> Option<Target> {
        let text = text.trim();
        let text = text.strip_prefix("git+").unwrap_or(text);
        let (mut host, rest, explicit) = if let Some(rest) = text.strip_prefix("github:") {
            (Some(DEFAULT_HOST.to_string()), rest.to_string(), false)
        } else if let Some((_, rest)) = text.split_once("://") {
            (None, rest.to_string(), true)
        } else {
            (None, text.to_string(), false)
        };
        let mut rest = rest.as_str();
        if let Some((user, after)) = rest.split_once('@') {
            if !user.contains('/') {
                rest = after;
            }
        }
        // `host:owner/name`, the scp form, has no scheme and a dot in the host.
        let joined;
        if !explicit && host.is_none() {
            if let Some((h, after)) = rest.split_once(':') {
                if !h.contains('/') && h.contains('.') {
                    joined = format!("{h}/{after}");
                    rest = &joined;
                }
            }
        }
        let rest = rest.split(['?', '#']).next().unwrap_or_default();
        let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
        let named_host = explicit || parts.first().is_some_and(|p| p.contains('.'));
        let (owner, name) = if named_host && host.is_none() {
            let [h, owner, name, ..] = parts.as_slice() else {
                return None;
            };
            let h = h.split(':').next().unwrap_or_default().to_ascii_lowercase();
            let h = h.strip_prefix("www.").unwrap_or(&h).to_string();
            if h.is_empty() {
                return None;
            }
            host = Some(h);
            (*owner, *name)
        } else {
            let [owner, name] = parts.as_slice() else {
                return None;
            };
            (*owner, *name)
        };
        let name = name.strip_suffix(".git").unwrap_or(name);
        let owner_ok = !owner.is_empty()
            && owner
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
        let name_ok = !name.is_empty()
            && name != "."
            && name != ".."
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        (owner_ok && name_ok).then(|| Target {
            host,
            owner: owner.to_string(),
            name: name.to_string(),
        })
    }

    pub fn host(&self) -> &str {
        self.host.as_deref().unwrap_or(DEFAULT_HOST)
    }

    /// `owner/name`, which GitHub links from any repository's text.
    pub fn slug(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    /// `HOST/OWNER/NAME`, the form gh's `--repo` takes.
    pub fn for_gh(&self) -> String {
        format!("{}/{}/{}", self.host(), self.owner, self.name)
    }

    pub fn url(&self) -> String {
        format!("https://{}/{}/{}", self.host(), self.owner, self.name)
    }

    fn same_as(&self, other: &Target) -> bool {
        self.host().eq_ignore_ascii_case(other.host())
            && self.owner.eq_ignore_ascii_case(&other.owner)
            && self.name.eq_ignore_ascii_case(&other.name)
    }
}

/// Whether a `maintained` entry names this project: `owner/name` or
/// `owner/*`, with an optional host in front, case ignored. An entry with no
/// host matches on any.
fn listed(pattern: &str, target: &Target) -> bool {
    let pattern = pattern.trim().trim_end_matches('/');
    let parts: Vec<&str> = pattern.split('/').collect();
    let (host, owner, name) = match parts.as_slice() {
        [owner, name] => (None, *owner, *name),
        [host, owner, name] => (Some(*host), *owner, *name),
        _ => return false,
    };
    host.is_none_or(|h| h.eq_ignore_ascii_case(target.host()))
        && owner.eq_ignore_ascii_case(&target.owner)
        && (name == "*" || name.eq_ignore_ascii_case(&target.name))
}

/// Where one defect goes, before anything is asked of GitHub.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Route {
    /// The repository named is this one, so it is an ordinary finding.
    Here,
    /// A project `maintained` lists.
    File(Target),
    /// A project under this repository's owner, which is yours to file on if
    /// GitHub says you can push to it.
    FileIfPush(Target),
    /// Noted locally, with the reason it was not filed.
    Note(String),
}

fn route(
    mode: Mode,
    target: Option<Target>,
    here: Option<&Target>,
    maintained: &[String],
    named: &str,
) -> Route {
    let Some(target) = target else {
        return Route::Note(if named.trim().is_empty() {
            "its repository was not named".to_string()
        } else {
            format!(
                "`{}` does not name a repository spar can file on",
                named.trim()
            )
        });
    };
    if here.is_some_and(|here| target.same_as(here)) {
        return Route::Here;
    }
    if mode == Mode::Local {
        return Route::Note("`upstream = \"local\"` in spar.toml".to_string());
    }
    let home = here.map_or(DEFAULT_HOST, Target::host);
    if !target.host().eq_ignore_ascii_case(DEFAULT_HOST)
        && !target.host().eq_ignore_ascii_case(home)
    {
        return Route::Note(format!(
            "it is hosted on {}, and spar files only on GitHub",
            target.host()
        ));
    }
    if maintained.iter().any(|pattern| listed(pattern, &target)) {
        return Route::File(target);
    }
    if let Some(here) = here {
        if target.host().eq_ignore_ascii_case(here.host())
            && target.owner.eq_ignore_ascii_case(&here.owner)
        {
            return Route::FileIfPush(target);
        }
    }
    Route::Note(format!(
        "{} is not under this repository's owner and `maintained` does not list it",
        target.slug()
    ))
}

/// This repository, as GitHub names it. `None` when gh cannot say which
/// repository or host this is, which costs only the owner rule: a listed
/// project is still filed on. Guessing the host would let an Enterprise
/// checkout file on a same-named owner on github.com.
///
/// `GH_REPO` names it first, as it does for `github_host` and every write:
/// `gh repo view` ignores it, and would answer with the checkout's remote.
fn here(repo: &Repo) -> Option<Target> {
    let named = std::env::var("GH_REPO")
        .ok()
        .filter(|n| !n.trim().is_empty());
    let mut here = Target::parse(&named.or_else(|| repo.repo_name())?)?;
    here.host = Some(repo.github_host().ok()?.to_ascii_lowercase());
    Some(here)
}

/// Whether everyone who can see `target` can already see this repository, by
/// GitHub's visibility. The owner rule files without being asked to, so it
/// must not carry a private repository's paths and commits onto a public
/// tracker. A private repository's readers are its own collaborators, so only
/// a public one is sure to cover them. False when either answer is missing.
fn no_wider_than_here(repo: &Repo, here: Option<&Target>, target: &Target) -> bool {
    let Some(here) = here else {
        return false;
    };
    let visibility = |t: &Target| repo.visibility_of(t.host(), &t.owner, &t.name);
    matches!(
        (visibility(here).as_str(), visibility(target).as_str()),
        ("public", "public" | "internal" | "private") | ("internal", "internal")
    )
}

/// Whether a defect traced into a dependency goes anywhere but this
/// repository's own follow-ups.
pub fn enabled(cfg: &Config) -> bool {
    cfg.loop_cfg.upstream != Mode::Off && cfg.loop_cfg.followups != Followups::None
}

/// Whether `record` would take this defect away from this repository's own
/// follow-ups, for a dry run that records nothing.
pub fn elsewhere(repo: &Repo, cfg: &Config, upstream: &Upstream) -> bool {
    enabled(cfg)
        && !Target::parse(&upstream.repository)
            .is_some_and(|t| here(repo).is_some_and(|here| t.same_as(&here)))
}

/// Record a defect in a dependency's own code with that project.
///
/// `None` when this is not the place for it: the feature is off, follow-ups
/// are off, or the repository named is this one. The caller then treats it as
/// it treats any other finding, so turning this off puts things back exactly
/// as they were.
///
/// `found` says where it was found, in this repository's terms. On another
/// repository a bare `#42` links to that repository's 42, so every bare
/// reference is spelled out with this repository's name there.
pub fn record(
    repo: &Repo,
    cfg: &Config,
    upstream: &Upstream,
    title: &str,
    report: &str,
    found: &str,
    state: &mut IssueRun,
) -> Option<Followup> {
    if !enabled(cfg) {
        return None;
    }
    let here = here(repo);
    let target = Target::parse(&upstream.repository);
    let route = route(
        cfg.loop_cfg.upstream,
        target.clone(),
        here.as_ref(),
        &cfg.loop_cfg.maintained,
        &upstream.repository,
    );
    if route == Route::Here {
        return None;
    }
    if state.recorded_followups() >= cfg.loop_cfg.max_followups {
        logwarn!(
            "already recorded {} follow-ups, not recording '{}' for {}. Raise max_followups if \
             you want them all.",
            state.recorded_followups(),
            title.trim(),
            dependency(upstream)
        );
        return Some(Followup::Dropped(
            "this run had already recorded as many follow-ups as it may",
        ));
    }
    let route = match route {
        Route::FileIfPush(t) if !no_wider_than_here(repo, here.as_ref(), &t) => {
            Route::Note(format!(
                "{} may be seen by people who cannot see this repository",
                t.slug()
            ))
        }
        Route::FileIfPush(t) if repo.can_push_to(t.host(), &t.owner, &t.name) => Route::File(t),
        Route::FileIfPush(t) => Route::Note(format!(
            "{} is under this repository's owner, but GitHub did not say you can push to it",
            t.slug()
        )),
        route => route,
    };
    let recorded = match route {
        Route::File(t) => {
            if state.followup_writes_uncertain {
                logdim!(
                    "not filing on {} after an earlier result could not be verified",
                    t.slug()
                );
                return Some(Followup::Failed);
            }
            let body = issue_body(upstream, report, found, here.as_ref(), repo);
            match file_on(repo, &t.for_gh(), title, &body) {
                Ok(url) => {
                    logdim!("'{}' recorded on {}: {url}", title.trim(), t.slug());
                    Followup::Recorded(url)
                }
                Err(e) if e.kind() == ErrorKind::UncertainWrite => {
                    crate::review::failed_followup(state, &e)
                }
                Err(e) => {
                    logdim!("could not file '{}' on {}: {e}", title.trim(), t.slug());
                    let why = format!("filing it on {} failed: {}", t.slug(), e.last_line());
                    note(repo, upstream, Some(&t), title, report, found, &why)
                }
            }
        }
        Route::Note(why) => note(repo, upstream, target.as_ref(), title, report, found, &why),
        Route::Here | Route::FileIfPush(_) => return None,
    };
    if let Followup::Recorded(reference) = &recorded {
        if !state.upstream.contains(reference) {
            state.upstream.push(reference.clone());
        }
    }
    Some(recorded)
}

/// Record what the implementor reported finding in a dependency. Where this
/// is not the place for one, it becomes an ordinary follow-up, as `record`
/// says.
pub fn record_reported(
    repo: &Repo,
    cfg: &Config,
    bugs: &[UpstreamBug],
    issue: i64,
    state: &mut IssueRun,
) {
    let found = format!("Found while working on #{issue}.");
    for bug in bugs {
        if bug.title.trim().is_empty() {
            continue;
        }
        let report = bug.report();
        if record(repo, cfg, &bug.upstream, &bug.title, &report, &found, state).is_some() {
            continue;
        }
        let recorded = crate::review::file_followup(repo, &bug.title, &report, issue, cfg, state);
        if let Some(url) = recorded.url() {
            if !state.filed.iter().any(|filed| filed == url) {
                state.filed.push(url.to_string());
            }
        }
    }
}

/// File on another repository, unless an open issue there already covers it.
/// A closed one with the same title is a defect that has come back, and is
/// filed again with a pointer to it, as here.
fn file_on(repo: &Repo, target: &str, title: &str, body: &str) -> Result<String> {
    let title = repo.clean_nonempty_title_for_write(title)?;
    let body = repo.record_failed_write(repo.clean_issue_body(body))?;
    let found = repo.record_failed_write(repo.search_issues_in(target, &title))?;
    if let Some(open) = found.iter().find(|issue| {
        issue.open
            && (issue.title.trim().eq_ignore_ascii_case(title.trim())
                || textsim::covers(&title, &body, &issue.title, &issue.body))
    }) {
        logdim!("'{title}' is already open on {target} as #{}", open.number);
        return Ok(open.url.clone());
    }
    let body = match found
        .iter()
        .find(|issue| !issue.open && issue.title == title)
    {
        Some(closed) => crate::review::regression_body(&body, closed.number),
        None => body,
    };
    repo.create_issue_in(target, &title, &body)
}

/// The body of an issue on the dependency's tracker: the report, the version
/// it was seen with, and where, with this repository named in every
/// reference.
fn issue_body(
    upstream: &Upstream,
    report: &str,
    found: &str,
    here: Option<&Target>,
    repo: &Repo,
) -> String {
    let mut text = report.trim().to_string();
    let version = upstream.version.trim();
    if !version.is_empty() {
        text.push_str(&format!("\n\nSeen with version {version}."));
    }
    let (text, found) = match here {
        Some(here) => (qualify(&text, &here.slug()), qualify(found, &here.slug())),
        // A bare reference would link to the wrong issue, and with no name to
        // spell it out with, saying nothing is better.
        None => (text, String::new()),
    };
    crate::review::followup_body(&text, found.trim(), &repo.style)
}

/// A note in `.spar/upstream.md`: which dependency, where it lives, why it was
/// not filed there, and the report ready to take upstream.
fn note(
    repo: &Repo,
    upstream: &Upstream,
    target: Option<&Target>,
    title: &str,
    report: &str,
    found: &str,
    why: &str,
) -> Followup {
    let title = match repo.clean_title(title) {
        Ok(title) if !title.trim().is_empty() => title,
        Ok(_) => {
            logdim!("nothing left of an upstream note's title after cleaning it");
            return Followup::Failed;
        }
        Err(e) => {
            logdim!("could not clean an upstream note's title: {e}");
            return Followup::Failed;
        }
    };
    let package = upstream.package.trim();
    let heading = if package.is_empty() {
        title.trim().to_string()
    } else {
        format!("{package}: {}", title.trim())
    };
    let repository = match target {
        Some(target) => target.url(),
        None if upstream.repository.trim().is_empty() => "not named".to_string(),
        None => upstream.repository.trim().to_string(),
    };
    let lead = [
        format!("Dependency: {}", dependency(upstream)),
        format!("Repository: {repository}"),
        format!("Not filed there: {why}."),
    ]
    .join("\n");
    let body = crate::review::followup_body(
        &format!("{lead}\n\n{}", report.trim()),
        found.trim(),
        &repo.style,
    );
    let recorded = repo.append_upstream_note(&heading, &body);
    if matches!(recorded, Followup::Recorded(_)) {
        logdim!(
            "'{heading}' noted in {} ({why})",
            repo.upstream_notes_path().display()
        );
    }
    recorded
}

/// `package` and its version, as a reader is shown them.
fn dependency(upstream: &Upstream) -> String {
    let package = upstream.package.trim();
    let version = upstream.version.trim();
    match (package.is_empty(), version.is_empty()) {
        (true, _) => "not named".to_string(),
        (false, true) => format!("`{package}`"),
        (false, false) => format!("`{package}` {version}"),
    }
}

/// Spell out every bare `#N` in `text` as `slug#N`, outside code.
///
/// GitHub links `#N` to an issue in whichever repository the text sits in, so
/// a reference written about this repository points at the wrong issue once
/// it is posted on another.
fn qualify(text: &str, slug: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut fenced = false;
    for line in text.split_inclusive('\n') {
        let lead = line.trim_start();
        if lead.starts_with("```") || lead.starts_with("~~~") {
            fenced = !fenced;
            out.push_str(line);
            continue;
        }
        if fenced {
            out.push_str(line);
            continue;
        }
        let chars: Vec<char> = line.chars().collect();
        let mut in_code = false;
        for (i, &c) in chars.iter().enumerate() {
            if c == '`' {
                in_code = !in_code;
            }
            if c == '#' && !in_code {
                let starts = i == 0
                    || !(chars[i - 1].is_alphanumeric()
                        || matches!(chars[i - 1], '/' | '-' | '_' | '.' | '#' | '&'));
                let digits = chars[i + 1..]
                    .iter()
                    .take_while(|d| d.is_ascii_digit())
                    .count();
                let ends = chars
                    .get(i + 1 + digits)
                    .is_none_or(|n| !(n.is_alphanumeric() || *n == '_'));
                if starts && digits > 0 && ends {
                    out.push_str(slug);
                }
            }
            out.push(c);
        }
    }
    out
}

/// `owner/name#N` for an issue URL, which reads as what it is in a list of
/// them, and the entry as it is for anything else, such as a note.
pub fn reference(entry: &str) -> String {
    let Some((_, rest)) = entry.split_once("://") else {
        return entry.to_string();
    };
    match rest.split('/').collect::<Vec<_>>().as_slice() {
        [_, owner, name, "issues", number, ..] if number.parse::<u64>().is_ok() => {
            format!("{owner}/{name}#{number}")
        }
        _ => entry.to_string(),
    }
}

/// Whether a recorded entry is a local note rather than an issue somewhere.
pub fn is_note(entry: &str) -> bool {
    entry.starts_with("note: ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(host: Option<&str>, owner: &str, name: &str) -> Target {
        Target {
            host: host.map(str::to_string),
            owner: owner.into(),
            name: name.into(),
        }
    }

    #[test]
    fn reads_the_forms_a_manifest_names_a_repository_in() {
        let gh = |owner: &str, name: &str| Some(t(Some("github.com"), owner, name));
        for (text, want) in [
            ("https://github.com/serde-rs/json", gh("serde-rs", "json")),
            (
                "https://github.com/serde-rs/json.git",
                gh("serde-rs", "json"),
            ),
            (
                "git+https://github.com/serde-rs/json.git",
                gh("serde-rs", "json"),
            ),
            ("git://github.com/serde-rs/json.git", gh("serde-rs", "json")),
            (
                "ssh://git@github.com/serde-rs/json.git",
                gh("serde-rs", "json"),
            ),
            ("git@github.com:serde-rs/json.git", gh("serde-rs", "json")),
            ("github:serde-rs/json", gh("serde-rs", "json")),
            ("github.com/serde-rs/json", gh("serde-rs", "json")),
            (
                "https://www.github.com/serde-rs/json",
                gh("serde-rs", "json"),
            ),
            ("https://GitHub.com/Serde-rs/json/", gh("Serde-rs", "json")),
            (
                "https://github.com/rust-lang/cargo/tree/master/crates/cargo-util",
                gh("rust-lang", "cargo"),
            ),
            (
                "https://github.com/serde-rs/json#readme",
                gh("serde-rs", "json"),
            ),
            ("serde-rs/json", Some(t(None, "serde-rs", "json"))),
            // A dot in the first part reads as a host, and GitHub owners
            // have none, so this is not a bare `owner/name`.
            ("socket.io/engine.io", None),
            (
                "https://gitlab.com/group/project",
                Some(t(Some("gitlab.com"), "group", "project")),
            ),
            (
                "https://ghe.example.com:8443/team/lib",
                Some(t(Some("ghe.example.com"), "team", "lib")),
            ),
        ] {
            assert_eq!(want, Target::parse(text), "{text}");
        }
    }

    #[test]
    fn refuses_what_it_cannot_read_rather_than_guessing() {
        for text in [
            "",
            "   ",
            "serde_json",
            "https://docs.rs/serde_json",
            "https://github.com/serde-rs",
            "a/b/c",
            "owner/..",
            "own er/name",
            "https://github.com/owner/na me",
        ] {
            assert_eq!(None, Target::parse(text), "{text}");
        }
    }

    #[test]
    fn a_maintained_entry_matches_by_owner_name_and_host() {
        let target = t(Some("github.com"), "Acme", "Widgets");
        assert!(listed("acme/widgets", &target));
        assert!(listed("acme/*", &target));
        assert!(listed("github.com/acme/*", &target));
        assert!(listed("  acme/widgets/ ", &target));
        assert!(!listed("acme/gadgets", &target));
        assert!(!listed("other/*", &target));
        assert!(!listed("ghe.example.com/acme/*", &target));
        assert!(!listed("acme", &target));
        assert!(!listed("*", &target));
    }

    fn here() -> Target {
        t(Some("github.com"), "me", "app")
    }

    #[test]
    fn a_listed_project_is_filed_on_and_a_sibling_waits_on_github() {
        let listed = vec!["friend/*".to_string()];
        let lib = t(Some("github.com"), "friend", "lib");
        assert_eq!(
            Route::File(lib.clone()),
            route(Mode::Issues, Some(lib), Some(&here()), &listed, "")
        );
        let sibling = t(None, "ME", "lib");
        assert_eq!(
            Route::FileIfPush(sibling.clone()),
            route(Mode::Issues, Some(sibling), Some(&here()), &[], "")
        );
    }

    #[test]
    fn anything_else_is_noted_with_the_reason() {
        let stranger = t(Some("github.com"), "stranger", "lib");
        let Route::Note(why) = route(Mode::Issues, Some(stranger), Some(&here()), &[], "") else {
            panic!("a stranger's project is not filed on");
        };
        assert!(why.contains("stranger/lib"), "{why}");

        let Route::Note(why) = route(Mode::Issues, None, Some(&here()), &[], "") else {
            panic!("an unnamed repository is not filed on");
        };
        assert!(why.contains("not named"), "{why}");

        let Route::Note(why) = route(Mode::Issues, None, Some(&here()), &[], "serde_json") else {
            panic!("an unreadable repository is not filed on");
        };
        assert!(why.contains("serde_json"), "{why}");

        let gitlab = t(Some("gitlab.com"), "me", "lib");
        let Route::Note(why) = route(
            Mode::Issues,
            Some(gitlab),
            Some(&here()),
            &["me/*".into()],
            "",
        ) else {
            panic!("spar cannot file on gitlab");
        };
        assert!(why.contains("gitlab.com"), "{why}");

        let mine = t(Some("github.com"), "me", "lib");
        let Route::Note(why) = route(Mode::Local, Some(mine), Some(&here()), &["me/*".into()], "")
        else {
            panic!("local notes even what is listed");
        };
        assert!(why.contains("local"), "{why}");
    }

    #[test]
    fn this_repository_is_not_upstream_of_itself() {
        let same = t(None, "Me", "App");
        assert_eq!(
            Route::Here,
            route(Mode::Issues, Some(same.clone()), Some(&here()), &[], "")
        );
        assert_eq!(
            Route::Here,
            route(Mode::Local, Some(same), Some(&here()), &[], "")
        );
    }

    /// Without knowing which repository this is, the owner rule has nothing to
    /// compare with, and only what is listed is filed on.
    #[test]
    fn an_unknown_checkout_files_only_on_what_is_listed() {
        let lib = t(None, "me", "lib");
        assert!(matches!(
            route(Mode::Issues, Some(lib.clone()), None, &[], ""),
            Route::Note(_)
        ));
        assert_eq!(
            Route::File(lib.clone()),
            route(Mode::Issues, Some(lib), None, &["me/lib".into()], "")
        );
    }

    #[test]
    fn a_bare_reference_names_this_repository_outside_code() {
        let text = "Found while working on #42, see (#7) and #3.\n\
                    Not `#5`, not a#6, not #8a, not ##9, not owner/x#10.\n\
                    ```\nlet x = \"#11\";\n```\n#12 at the start.";
        let want = "Found while working on me/app#42, see (me/app#7) and me/app#3.\n\
                    Not `#5`, not a#6, not #8a, not ##9, not owner/x#10.\n\
                    ```\nlet x = \"#11\";\n```\nme/app#12 at the start.";
        assert_eq!(want, qualify(text, "me/app"));
        assert_eq!(
            "## Problem\n\nNo refs.",
            qualify("## Problem\n\nNo refs.", "me/app")
        );
    }

    #[test]
    fn an_issue_url_reads_as_a_reference() {
        assert_eq!(
            "acme/lib#12",
            reference("https://github.com/acme/lib/issues/12")
        );
        assert_eq!("note: lib: Foo", reference("note: lib: Foo"));
        assert_eq!(
            "https://github.com/acme/lib/pull/3",
            reference("https://github.com/acme/lib/pull/3")
        );
        assert!(is_note("note: lib: Foo"));
        assert!(!is_note("https://github.com/acme/lib/issues/12"));
    }

    #[test]
    fn a_dependency_is_named_with_its_version_when_known() {
        let mut upstream = Upstream {
            package: "serde_json".into(),
            repository: String::new(),
            version: "1.0.140".into(),
        };
        assert_eq!("`serde_json` 1.0.140", dependency(&upstream));
        upstream.version.clear();
        assert_eq!("`serde_json`", dependency(&upstream));
        upstream.package.clear();
        assert_eq!("not named", dependency(&upstream));
    }
}

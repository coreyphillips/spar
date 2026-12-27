//! Driving one CLI.
//!
//! An agent is a command template plus an output adapter, not a class.
//! Supporting a new CLI is a preset file, which is the difference between a
//! tool that works for its author and one that works for anyone who installs
//! it.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde_json::Value;

use crate::config::{AgentSpec, CommandPart, OutputMode, SystemVia};
use crate::error::{ErrorKind, Result, SparError};
use crate::jsonx;
use crate::proc::{self, ExecOpts};
use crate::repo::{
    attribute_state, git_state, ignored_untracked_state, join_reasons, list_paths,
    note_ignored_leavings, probe_again_on_failure, safe_git_state, uncertain_worktree_change,
    AttributeState, GitState, IgnoredState, EDITED_GIT_MARKER as GIT_MARKER_RECOVERY,
};
use crate::{bail, log, logdim, logwarn, spar_err};

/// Injected into every request.
///
/// Prompting alone is not sufficient, which is why the rules about what spar
/// posts are also enforced deterministically on the way out; a model that was
/// asked leaves the gate less to fix.
///
/// The rule about comments in the code is the exception, and it is worth being
/// honest that it is one. Nothing can mechanically judge whether a comment
/// earned its length, so that rule is only ever asked for. It is here rather
/// than in the implement prompt because a reviewer that fixes a finding itself
/// writes code too, and a rule that applies to one and not the other produces a
/// file commented two ways.
pub const STYLE_RULES: &str = "\
Style rules for every artifact you produce (commits, PR titles, PR bodies, issue
titles, issue bodies, review comments, and the comments in code you write):
- Never use em-dashes or en-dashes. Use commas, colons, or parentheses.
- Never mention Claude, Codex, OpenAI, ChatGPT, Anthropic, AI, or any tooling
  used to produce the work.
- Never add a Co-Authored-By trailer or a \"Generated with\" footer to commits.
- Be brief. A human engineer with other work has to read this. Lead with the
  point, cut the preamble, stop when you are done. Do not restate the task, do
  not announce what you are about to do, do not summarise what the diff already
  shows.
- Brief means saying fewer things, never packing more into a sentence. Two
  plain sentences beat one that has to be read twice. Split a sentence that
  carries three facts, and split one that makes the reader hold an identifier
  in their head to parse the rest of the clause. A comma splice joining two
  ideas to save a full stop costs the reader more than the full stop would.
- No headings, bullet lists, or bold text in anything only a few sentences long.
- Comment code for the reason, not the change. A comment earns its length from
  what the code cannot say for itself: a constraint that is not local, an
  alternative that was tried and does not work, a surprise the next reader would
  otherwise trip on. Write the reason that holds now, not the investigation that
  found it. A paragraph above a three line change is almost always the debugging
  story, and the reader wants the conclusion of it.
Write as a human engineer would, because the reader neither knows nor cares what
produced the work.";

/// When the call will be stopped. A model that does not know starts a half
/// hour test suite forty minutes in, and the call is lost with its report.
fn deadline_rule(timeout_secs: u64, now_secs: u64) -> String {
    format!(
        "This call is stopped at {}, {} after it started, and a call stopped \
         before it answers loses its whole answer. Leave time to answer. When a \
         full test suite or a benchmark would not finish well before then, run \
         the tests that cover the change instead and say what you left out.",
        crate::clock::date_line(now_secs.saturating_add(timeout_secs)),
        crate::spend::clock(std::time::Duration::from_secs(timeout_secs)),
    )
}

const JSON_INSTRUCTION: &str = "Respond with ONLY a JSON object matching this \
schema. No prose, no markdown fences, no commentary before or after:";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access {
    Read,
    /// Read only, beside other calls running in the same checkout at the same
    /// time. A new untracked file there cannot be told apart from one a
    /// neighbour still has open, so it is left to the caller, which judges the
    /// checkout once every call beside this one is done.
    ReadAlongside,
    Edit,
}

/// What a run's own instructions arrive under.
///
/// Subordinate on purpose. A person adding "do not wait for CI" should not be
/// able to talk an agent out of the schema it was asked for, and a model told
/// where an instruction came from weighs it against the request rather than
/// over it.
const INSTRUCTIONS_HEADER: &str = "Additional instructions from the person who \
started this run. They change how you work, not what was asked for above and \
not the shape of your answer:";

pub struct Agent {
    pub spec: AgentSpec,
    /// Answers in this agent's place when it cannot answer at all. Never
    /// alongside it: the pair is still two, and the fallback only ever holds
    /// the turn the failed agent was already holding.
    fallback: Option<Box<Agent>>,
    /// Extra instructions for this run, carried onto every request.
    instructions: Option<String>,
    resolved: OnceLock<PathBuf>,
}

impl std::fmt::Debug for Agent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "<{} {}>", self.spec.name, self.spec.describe())
    }
}

/// What one call asks for, and what its stand in would ask for.
///
/// Two values rather than one because a fallback runs a different CLI, whose
/// effort words are its own. Handing the primary's word to it is wrong, and
/// dropping the schedule at the handover, which is what happened before, makes
/// a fallback ignore a configuration it has its own answer for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Effort {
    pub primary: Option<String>,
    pub fallback: Option<String>,
    /// The kind of call, as the effort schedule names it. Carried here because
    /// every call site already builds one of these, and the accounting needs to
    /// know what it was asked, not only who was asked.
    pub kind: &'static str,
    /// The issue or pull request the call is about, when it is about one.
    pub subject: Option<i64>,
    /// Set on the second ask after an unusable answer, and on a stand in, so
    /// the accounting can say which calls were not the first attempt.
    retry: bool,
    standing_in: bool,
}

impl Effort {
    /// One value, for a call with no fallback to think about.
    pub fn just(primary: Option<String>) -> Self {
        Self {
            primary,
            ..Self::default()
        }
    }

    /// Say which issue or pull request this call is about.
    pub fn about(mut self, subject: i64) -> Self {
        self.subject = Some(subject);
        self
    }

    fn asked(&self) -> Option<&str> {
        self.primary.as_deref()
    }

    /// What the stand in is asked for, once it is the one answering.
    fn handed_over(&self) -> Effort {
        Effort {
            primary: self.fallback.clone(),
            fallback: None,
            kind: self.kind,
            subject: self.subject,
            retry: false,
            standing_in: true,
        }
    }

    /// For a log line naming what a call was asked for.
    pub fn describe(&self) -> &str {
        self.primary.as_deref().unwrap_or("default effort")
    }

    /// The same call, asked again after an unusable answer.
    fn asked_again(&self) -> Effort {
        Effort {
            retry: true,
            ..self.clone()
        }
    }
}

/// What the call was actually asked for, which is the schedule's word or the
/// agent's own.
fn values_effort(effort: &Effort, spec: &AgentSpec) -> String {
    effort
        .asked()
        .map(str::to_string)
        .or_else(|| spec.effort.clone())
        .unwrap_or_default()
}

/// Tokens, where a CLI's event stream reports them.
///
/// Best effort by design: codex's `--json` carries a usage event and most CLIs
/// carry nothing, so this reads the last total it can find and leaves the field
/// blank otherwise rather than guessing.
fn tokens_used(stdout: &str) -> Option<u64> {
    let mut found = None;
    for line in stdout.lines().rev().take(200) {
        let line = line.trim();
        if !line.starts_with('{') || !line.contains("token") {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        found = total_tokens(&value);
        if found.is_some() {
            break;
        }
    }
    found
}

fn total_tokens(value: &Value) -> Option<u64> {
    if let Some(total) = value.get("total_tokens").and_then(Value::as_u64) {
        return Some(total);
    }
    match value {
        Value::Object(fields) => fields.values().find_map(total_tokens),
        _ => None,
    }
}

impl Agent {
    pub fn new(spec: AgentSpec) -> Self {
        let fallback = spec
            .fallback
            .clone()
            .map(|backup| Box::new(Agent::new(*backup)));
        Self {
            spec,
            fallback,
            instructions: None,
            resolved: OnceLock::new(),
        }
    }

    /// Carry this run's instructions, here and on the stand in.
    ///
    /// The fallback gets them too. It answers in this agent's place, so a run
    /// told not to wait on something should not start waiting the moment the
    /// primary hands over.
    pub fn with_instructions(mut self, text: &str) -> Self {
        let text = text.trim();
        if text.is_empty() {
            return self;
        }
        if let Some(backup) = self.fallback.take() {
            self.fallback = Some(Box::new(backup.with_instructions(text)));
        }
        self.instructions = Some(text.to_string());
        self
    }

    /// The request with this run's instructions after it.
    ///
    /// After, because the task is what the agent is doing and these modify how.
    /// Before the schema, which `ask_json` appends afterwards, so the shape of
    /// the answer stays the last thing read.
    fn instructed(&self, prompt: &str) -> String {
        match &self.instructions {
            Some(extra) => format!("{prompt}\n\n{INSTRUCTIONS_HEADER}\n{extra}"),
            None => prompt.to_string(),
        }
    }

    pub fn name(&self) -> &str {
        &self.spec.name
    }

    /// The stand in, if one is configured.
    pub fn fallback(&self) -> Option<&Agent> {
        self.fallback.as_deref()
    }

    /// The program the template names, before any resolution. What somebody
    /// has to install when spar reports it missing.
    pub fn program(&self) -> &str {
        match self.spec.command.first() {
            Some(CommandPart::One(program)) => program,
            _ => self.name(),
        }
    }

    /// The environment variable that points this agent's binary somewhere else.
    pub fn env_key(&self) -> String {
        format!(
            "SPAR_{}_BIN",
            self.spec.name.to_uppercase().replace('-', "_")
        )
    }

    /// Used by the tests, and by `doctor` when it wants to report a path it
    /// already knows.
    #[doc(hidden)]
    pub fn with_bin(spec: AgentSpec, bin: impl Into<PathBuf>) -> Self {
        let agent = Self::new(spec);
        let _ = agent.resolved.set(bin.into());
        agent
    }

    // -- binary resolution -------------------------------------------------

    /// `SPAR_<NAME>_BIN` first, then the template's own program name on PATH or
    /// as an absolute path, then the preset's search paths. Never guess
    /// silently: a miss reports every location tried, because a tool that
    /// quietly runs the wrong binary is worse than one that fails.
    pub fn resolve_bin(&self) -> Result<&Path> {
        if let Some(found) = self.resolved.get() {
            return Ok(found.as_path());
        }
        let found = self.locate()?;
        let _ = self.resolved.set(found);
        Ok(self.resolved.get().expect("just set").as_path())
    }

    fn locate(&self) -> Result<PathBuf> {
        let wanted = match self.spec.command.first() {
            Some(CommandPart::One(program)) => program.clone(),
            _ => bail!("agent '{}' has no command configured", self.spec.name),
        };

        let env_key = self.env_key();
        let env_override = std::env::var(&env_key)
            .ok()
            .filter(|v| !v.trim().is_empty());

        let mut tried: Vec<String> = Vec::new();

        for candidate in env_override
            .iter()
            .map(String::as_str)
            .chain([wanted.as_str()])
        {
            let path = Path::new(candidate);
            if path.is_absolute() || candidate.contains(std::path::MAIN_SEPARATOR) {
                let expanded = proc::expand_tilde(candidate);
                tried.push(expanded.display().to_string());
                if proc::is_executable(&expanded) {
                    return Ok(expanded);
                }
            } else {
                tried.push(format!("{candidate} (PATH)"));
                if let Some(found) = proc::which(candidate) {
                    return Ok(found);
                }
            }
        }

        for base in &self.spec.search_paths {
            let base = proc::expand_tilde(base);
            let candidate = if base.file_name().and_then(|n| n.to_str()) == Some(wanted.as_str()) {
                base
            } else {
                base.join(&wanted)
            };
            tried.push(candidate.display().to_string());
            if proc::is_executable(&candidate) {
                return Ok(candidate);
            }
        }

        Err(spar_err!(
            "could not find the binary for agent '{}'. Tried:\n  {}\nSet agents.{}.command[0] to \
             an absolute path, or {}=/path/to/binary.",
            self.spec.name,
            tried.join("\n  "),
            self.spec.name,
            env_key
        ))
    }

    // -- command rendering -------------------------------------------------

    /// Substitute placeholders. A group whose placeholder is unset is dropped
    /// whole, so omitting `model` drops `--model` with it rather than passing
    /// an empty string that the CLI would reject or, worse, accept.
    pub fn render(&self, values: &Placeholders) -> Result<Vec<String>> {
        self.render_for(values, Access::Read)
    }

    fn arguments(&self, access: Access) -> impl Iterator<Item = &CommandPart> {
        self.spec
            .command
            .iter()
            .skip(1)
            .filter(move |part| access == Access::Edit || !matches!(part, CommandPart::Edit { .. }))
    }

    fn render_for(&self, values: &Placeholders, access: Access) -> Result<Vec<String>> {
        let mut out = vec![self.resolve_bin()?.display().to_string()];
        for part in self.arguments(access) {
            let mut rendered = Vec::new();
            let mut skip = false;
            for arg in part.args() {
                match values.substitute(arg) {
                    Some(text) => rendered.push(text),
                    None => {
                        skip = true;
                        break;
                    }
                }
            }
            if !skip {
                out.extend(rendered);
            }
        }
        Ok(out)
    }

    /// True when the template has somewhere to put a schema, meaning the CLI can
    /// do structured output natively rather than being asked in the prompt.
    ///
    /// Either form counts: a path for a CLI that reads the schema from disk, or
    /// the schema itself for one that takes it as an argument.
    pub fn supports_schema(&self) -> bool {
        self.supports_schema_for(Access::Read)
    }

    fn supports_schema_for(&self, access: Access) -> bool {
        self.uses_placeholder("schema_file", access) || self.uses_placeholder("schema", access)
    }

    /// True when the template, as rendered for `access`, asks for `key`.
    fn uses_placeholder(&self, key: &str, access: Access) -> bool {
        let token = format!("{{{key}}}");
        self.arguments(access)
            .flat_map(|p| p.args())
            .any(|a| a.contains(&token))
    }

    // -- output adapters ---------------------------------------------------

    pub fn extract(&self, stdout: &str) -> Result<String> {
        match self.spec.output {
            OutputMode::Text => Ok(stdout.trim().to_string()),
            OutputMode::Json if self.reads_a_json_field() => self.extract_json(stdout),
            OutputMode::Json => Ok(stdout.trim().to_string()),
            OutputMode::Jsonl => self.extract_jsonl(stdout),
        }
    }

    /// True for a `json` agent whose answer is one field of the object rather
    /// than the whole of stdout.
    fn reads_a_json_field(&self) -> bool {
        self.spec.output == OutputMode::Json
            && !self
                .spec
                .message_path
                .as_deref()
                .unwrap_or("")
                .trim()
                .is_empty()
    }

    /// The answer inside a CLI's one JSON object.
    ///
    /// The object is read whole, not line by line, because the CLIs that print
    /// one print it pretty: Grok Build's `--output-format json` spreads a
    /// single object over a screenful of lines, none of which parses alone.
    ///
    /// Stdout that holds no object at all is returned as it is. A CLI that
    /// ignored the format flag and printed prose has still answered, and the
    /// parser that reads the answer says what is wrong with it better than an
    /// empty string would.
    fn extract_json(&self, stdout: &str) -> Result<String> {
        let objects = json_objects(stdout);
        if objects.is_empty() {
            return Ok(stdout.trim().to_string());
        }
        // The last object that carries the field, because a CLI that reports
        // a step before its answer reports it first. `message_match` narrows
        // the choice when one is given; with none, any object will do.
        let path = self.spec.message_path.as_deref().unwrap_or("");
        let wanted = &self.spec.message_match;
        // Some CLIs return an empty or partial response alongside a terminal
        // error. It must reach the fallback, even if the command exited zero.
        if let Some(reason) = self.response_error(&objects) {
            return Err(SparError::call_failed(format!(
                "agent '{}' failed: {reason}",
                self.spec.name
            )));
        }
        let answer = objects
            .iter()
            .rev()
            .filter(|object| wanted.is_empty() || matches(object, wanted))
            .find_map(|object| dig(object, path).and_then(as_text));
        if let Some(text) = answer {
            return Ok(text.trim().to_string());
        }
        let reasons = error_reasons(&objects);
        if !reasons.is_empty() {
            return Err(SparError::call_failed(format!(
                "agent '{}' failed: {}",
                self.spec.name,
                reasons.join("; ")
            )));
        }
        Ok(String::new())
    }

    fn extract_jsonl(&self, stdout: &str) -> Result<String> {
        let mut messages: Vec<String> = Vec::new();

        for line in stdout.lines() {
            let line = line.trim();
            if !line.starts_with('{') {
                continue;
            }
            let Ok(event) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if matches(&event, &self.spec.message_match) {
                if let Some(text) = dig(&event, self.spec.message_path.as_deref().unwrap_or("")) {
                    if let Some(text) = as_text(text) {
                        messages.push(text);
                    }
                }
            }
        }

        if messages.is_empty() {
            let reasons = self.error_events(stdout);
            if !reasons.is_empty() {
                // The CLI reported failure rather than answering badly, so this
                // is not something asking again corrects.
                return Err(SparError::call_failed(format!(
                    "agent '{}' failed: {}",
                    self.spec.name,
                    reasons.join("; ")
                )));
            }
        }
        Ok(messages.join("\n").trim().to_string())
    }

    /// Gemini CLI nests its reason under error.message. Antigravity reports
    /// a string beside the terminal status. Neither is a typed JSONL event.
    fn response_error(&self, objects: &[Value]) -> Option<String> {
        if self.spec.message_path.as_deref() != Some("response") {
            return None;
        }
        let last = objects.last()?;
        if let Some(error) = last.get("error") {
            let reason = error
                .get("message")
                .unwrap_or(error)
                .as_str()
                .map(str::trim);
            if let Some(reason) = reason.filter(|r| !r.is_empty()) {
                return Some(reason.to_string());
            }
        }
        denied_without_answering(last)
    }

    /// Why an event stream says it failed, in words rather than as JSON.
    ///
    /// The reason a CLI gives is a field inside the event, not the event, and
    /// printing the object around it is what made a failure unreadable.
    /// `error_reasons` finds it, for one event per line.
    fn error_events(&self, stdout: &str) -> Vec<String> {
        let events: Vec<Value> = stdout
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with('{'))
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect();
        error_reasons(&events)
    }

    /// Why the call failed, said in the agent's own terms.
    ///
    /// For a `jsonl` agent the streams are an event log, and `proc` tailing
    /// 1500 characters of one starts mid object: the reason is in there, after
    /// a thousand characters of whatever a tool call happened to return. The
    /// adapter already knows how to find the error events, so it finds them
    /// here too and the raw dump is what happens when there are none.
    ///
    /// stderr is kept either way. It is short, and it is where one CLI reports
    /// the condition that led to the refusal while the refusal itself goes to
    /// stdout.
    fn call_failure(&self, argv: &[String], out: &proc::Output) -> SparError {
        let reasons = match self.spec.output {
            OutputMode::Jsonl => self.error_events(&out.stdout),
            OutputMode::Json if self.reads_a_json_field() => {
                let objects = json_objects(&out.stdout);
                match self.response_error(&objects) {
                    Some(reason) => vec![reason],
                    None => error_reasons(&objects),
                }
            }
            _ => Vec::new(),
        };
        if reasons.is_empty() {
            return SparError::call_failed(proc::failure_message(argv, out));
        }
        let mut text = format!(
            "agent '{}' could not answer (exit {}): {}",
            self.spec.name,
            out.code,
            reasons.join("; ")
        );
        let stderr = out.stderr.trim();
        if !stderr.is_empty() {
            text.push_str(&format!("\n--- stderr ---\n{stderr}"));
        }
        text.push_str(&format!("\n--- command ---\n{}", proc::abbreviate(argv)));
        SparError::call_failed(text)
    }

    // -- the two operations everything else is built from -------------------

    pub fn ask(&self, prompt: &str, cwd: &Path, effort: &Effort) -> Result<String> {
        let baseline = EditBaseline::capture(cwd)?;
        self.ask_with_access(prompt, cwd, effort, Access::Read, Some(&baseline))
    }

    /// Ask for a call that may modify the working tree.
    ///
    /// The caller commits accepted edits after validating the response.
    pub fn edit(&self, prompt: &str, cwd: &Path, effort: &Effort) -> Result<String> {
        let baseline = EditBaseline::capture(cwd)?;
        self.ask_with_access(prompt, cwd, effort, Access::Edit, Some(&baseline))
    }

    fn ask_with_access(
        &self,
        prompt: &str,
        cwd: &Path,
        effort: &Effort,
        access: Access,
        baseline: Option<&EditBaseline>,
    ) -> Result<String> {
        let prompt = &self.instructed(prompt);
        let result = match self.ask_inner(prompt, cwd, effort, None, None, access) {
            Ok(text) => Ok(text),
            Err(e) => match recovery_error(&e, baseline, cwd, access) {
                Some(recovery) => Err(recovery),
                None => self.hand_over(e, |backup| {
                    backup.ask_with_access(prompt, cwd, &effort.handed_over(), access, baseline)
                }),
            },
        };
        finish_call(result, access, baseline, cwd)
    }

    /// What this agent, and its stand in, are asked for on one call.
    ///
    /// Both at once, because the fallback runs a different CLI: its effort word
    /// has to come from its own configuration rather than from the agent that
    /// just failed.
    pub fn effort(&self, cfg: &crate::config::Config, call: crate::config::Call) -> Effort {
        Effort {
            primary: cfg.effort_for(&self.spec, call),
            fallback: self
                .spec
                .fallback
                .as_deref()
                .and_then(|spec| cfg.effort_for(spec, call)),
            kind: call.key(),
            subject: None,
            retry: false,
            standing_in: false,
        }
    }

    /// Give a failed call to the fallback, if there is one.
    ///
    /// Every failure qualifies, a deadline included. Asking the same CLI again
    /// after a timeout buys another wait of the same length for the same
    /// answer, which is why `ask_json` does not; asking a different CLI is a
    /// different question, and the alternative here is losing the run.
    ///
    /// The primary's effort word is never passed on: effort words are each
    /// CLI's own vocabulary, and the one in hand belongs to the agent that just
    /// failed. What the fallback is asked for is resolved from its own
    /// configuration for this same call, so a schedule reaches a stand in
    /// rather than being dropped at the handover.
    fn hand_over<T>(&self, primary: SparError, run: impl FnOnce(&Agent) -> Result<T>) -> Result<T> {
        // A stop is not a failure to hand on: the stand in would be killed
        // before it had said anything.
        if primary.kind() == ErrorKind::Interrupted {
            return Err(primary);
        }
        let Some(backup) = self.fallback() else {
            return Err(primary);
        };
        logwarn!(
            "{} could not answer. Handing the call to {}.\n{primary}",
            self.name(),
            backup.name()
        );
        match run(backup) {
            Ok(answer) => {
                log!("{} answered in place of {}", backup.name(), self.name());
                Ok(answer)
            }
            // Both messages, primary first. The fallback's failure is usually
            // the less interesting of the two, and is often just "not
            // installed", which explains nothing about why the run stopped.
            Err(second) => {
                let message = format!(
                    "agent '{}' failed and its fallback '{}' could not stand in.\n{}\n\n{}: {}",
                    self.name(),
                    backup.name(),
                    primary.message(),
                    backup.name(),
                    second.message()
                );
                Err(second.with_message(message))
            }
        }
    }

    fn ask_inner(
        &self,
        prompt: &str,
        cwd: &Path,
        effort: &Effort,
        schema_file: Option<&Path>,
        schema: Option<&str>,
        access: Access,
    ) -> Result<String> {
        let system = format!(
            "{STYLE_RULES}\n\n{}",
            deadline_rule(self.spec.timeout, crate::clock::now_secs())
        );
        let body = match self.spec.system_via {
            SystemVia::Placeholder => prompt.to_string(),
            SystemVia::Prompt => format!("{system}\n\n{prompt}"),
        };
        let policy = self
            .spec
            .policy
            .as_ref()
            .map(|text| TempInput::write("policy", "toml", text.as_bytes()))
            .transpose()?;
        let values = Placeholders {
            prompt: Some(body),
            policy_file: policy.as_ref().map(|p| p.path().display().to_string()),
            system: Some(system),
            model: self.spec.model.clone(),
            effort: effort
                .asked()
                .map(str::to_string)
                .or_else(|| self.spec.effort.clone()),
            cwd: Some(cwd.display().to_string()),
            schema_file: schema_file.map(|p| p.display().to_string()),
            schema: schema.map(str::to_string),
            git_dir: self
                .uses_placeholder("git_dir", access)
                .then(|| git_dir_outside(cwd))
                .flatten(),
        };
        let argv = self.render_for(&values, access)?;
        // `check(false)` so the whole output is still in hand when the call
        // fails: `proc::run` would hand back a tail of it as a message, and a
        // tail of an event stream is the part this agent can read least.
        let opts = ExecOpts::new()
            .cwd(cwd)
            .timeout_secs(self.spec.timeout)
            .stop_descendants(true)
            .check(false);
        // Supported review commands can still write despite being asked not
        // to, so linked-worktree marker recovery applies to every agent call.
        let git_file = match access {
            Access::Read | Access::ReadAlongside | Access::Edit => GitFile::capture(cwd)?,
        };
        let started = std::time::Instant::now();
        let called = proc::exec(&argv, &opts);
        // Recorded whatever happened, including the failures: a run whose cost
        // was two timeouts and a hand-over is a run whose report should say so.
        crate::spend::record(crate::spend::Spent {
            agent: self.name().to_string(),
            kind: effort.kind.to_string(),
            effort: values_effort(effort, &self.spec),
            subject: effort.subject,
            seconds: started.elapsed().as_secs_f64(),
            retry: effort.retry,
            fallback: effort.standing_in,
            tokens: called
                .as_ref()
                .ok()
                .and_then(|out| tokens_used(&out.stdout)),
            ok: called.as_ref().is_ok_and(|out| out.ok()),
        });
        after_call_is_quiet(&called, || {
            if let Some(git_file) = git_file {
                git_file.restore_if_changed(cwd)?;
            }
            Ok(())
        })?;
        let out = called?;
        if !out.ok() {
            return Err(self.call_failure(&argv, &out));
        }
        self.extract(&out.stdout)
    }

    /// Structured output through the CLI's own mechanism when the template
    /// exposes one, otherwise by asking for JSON in the prompt and parsing it
    /// back out.
    pub fn ask_json<T: serde::de::DeserializeOwned>(
        &self,
        prompt: &str,
        schema: &Value,
        cwd: &Path,
        effort: &Effort,
    ) -> Result<T> {
        let baseline = EditBaseline::capture(cwd)?;
        self.ask_json_with_access(prompt, schema, cwd, effort, Access::Read, Some(&baseline))
    }

    /// `ask_json` for a call that shares its checkout with others running at
    /// the same time.
    ///
    /// Two reviewers read one checkout at once, and judging each call on its
    /// own snapshot blamed the one that finished first for a repro test the
    /// other still had open: a whole review was thrown away over a file its
    /// author deleted half a minute later. A new untracked file is the
    /// caller's to judge here, once both are done. Everything else is still
    /// judged per call.
    pub fn ask_json_alongside<T: serde::de::DeserializeOwned>(
        &self,
        prompt: &str,
        schema: &Value,
        cwd: &Path,
        effort: &Effort,
    ) -> Result<T> {
        let baseline = EditBaseline::capture(cwd)?;
        self.ask_json_with_access(
            prompt,
            schema,
            cwd,
            effort,
            Access::ReadAlongside,
            Some(&baseline),
        )
    }

    /// Ask for a structured call that may modify the working tree.
    ///
    /// The caller commits accepted edits after validating the response.
    pub fn edit_json<T: serde::de::DeserializeOwned>(
        &self,
        prompt: &str,
        schema: &Value,
        cwd: &Path,
        effort: &Effort,
    ) -> Result<T> {
        let baseline = EditBaseline::capture(cwd)?;
        self.ask_json_with_access(prompt, schema, cwd, effort, Access::Edit, Some(&baseline))
    }

    fn ask_json_with_access<T: serde::de::DeserializeOwned>(
        &self,
        prompt: &str,
        schema: &Value,
        cwd: &Path,
        effort: &Effort,
        access: Access,
        baseline: Option<&EditBaseline>,
    ) -> Result<T> {
        // Once here, not inside the retry, so the second ask carries the same
        // instructions as the first alongside the parser's complaint.
        let prompt = &self.instructed(prompt);
        let result = match self.ask_json_retrying(prompt, schema, cwd, effort, access, baseline) {
            Ok(parsed) => Ok(parsed),
            Err(e) => match recovery_error(&e, baseline, cwd, access) {
                Some(recovery) => Err(recovery),
                None => self.hand_over(e, |backup| {
                    backup.ask_json_retrying::<T>(
                        prompt,
                        schema,
                        cwd,
                        &effort.handed_over(),
                        access,
                        baseline,
                    )
                }),
            },
        };
        finish_call(result, access, baseline, cwd)
    }

    /// Whether to spend a second call on this same agent.
    ///
    /// The retry exists for an answer that arrived and could not be parsed.
    /// Models correct a shape error readily when told what was wrong, which is
    /// why the parser's own complaint goes back with the question.
    ///
    /// Two failures are not that. A deadline never is: the wait is the same
    /// length for the same answer. And a failure the CLI itself reported is not
    /// either, once there is a stand in to send the call to, because a
    /// different CLI is a different question while the same one twice is a
    /// refusal, a quota, or a crash repeated at full price. With no stand in
    /// configured the retry is the only thing left, so it still happens.
    fn worth_asking_again(&self, e: &SparError) -> bool {
        match e.kind() {
            ErrorKind::TimedOut => false,
            ErrorKind::UncertainWrite => false,
            ErrorKind::Interrupted => false,
            ErrorKind::PushDestination => false,
            ErrorKind::CallFailed => self.fallback().is_none(),
            ErrorKind::Other => true,
        }
    }

    /// The same question, asked at most twice of this agent alone.
    fn ask_json_retrying<T: serde::de::DeserializeOwned>(
        &self,
        prompt: &str,
        schema: &Value,
        cwd: &Path,
        effort: &Effort,
        access: Access,
        baseline: Option<&EditBaseline>,
    ) -> Result<T> {
        // One retry, with the parser's own complaint handed back.
        //
        // A single malformed answer used to cost half a review: the other agent
        // carried on alone, which is the one thing this design exists to avoid.
        // Models correct a shape error readily when told what was wrong.
        const ATTEMPTS: usize = 2;
        let mut last: Option<SparError> = None;

        for attempt in 1..=ATTEMPTS {
            let asked = match &last {
                None => prompt.to_string(),
                // No answer arrived, so there is nothing to correct. Handing
                // the CLI's reason back put a policy refusal inside the very
                // request the policy was about to judge again.
                Some(e) if e.kind() == ErrorKind::CallFailed => prompt.to_string(),
                Some(e) => format!(
                    "{prompt}\n\nYour previous answer could not be used: {}\nReturn the whole \
                     object this time, exactly matching the schema, and nothing else.",
                    e.first_line()
                ),
            };
            let effort = if attempt > 1 {
                effort.asked_again()
            } else {
                effort.clone()
            };
            match self.ask_json_once::<T>(&asked, schema, cwd, &effort, access) {
                Ok(parsed) => {
                    if attempt > 1 {
                        logdim!("{} answered on the retry", self.spec.name);
                    }
                    return Ok(parsed);
                }
                // A deadline is not a bad answer. Asking again buys another
                // wait of exactly the same length, which on a long review is
                // the most expensive way to learn nothing.
                Err(e) => {
                    if let Some(recovery) = recovery_error(&e, baseline, cwd, access) {
                        return Err(recovery);
                    }
                    if !self.worth_asking_again(&e) {
                        return Err(e);
                    }
                    if attempt < ATTEMPTS {
                        // The whole error, not its first line. The first line is
                        // the command; the reason is in the stderr underneath
                        // it, and printing only the first line made a retry
                        // impossible to diagnose from the log.
                        logwarn!("{} failed, asking again.\n{e}", self.spec.name);
                    }
                    last = Some(e);
                }
            }
        }
        Err(spar_err!(
            "agent '{}' was asked twice and gave no usable answer: {}",
            self.spec.name,
            last.expect("at least one attempt").message()
        ))
    }

    fn ask_json_once<T: serde::de::DeserializeOwned>(
        &self,
        prompt: &str,
        schema: &Value,
        cwd: &Path,
        effort: &Effort,
        access: Access,
    ) -> Result<T> {
        let text = if self.supports_schema_for(access) {
            let inline = serde_json::to_string(schema).unwrap_or_default();
            let file = TempInput::write("schema", "json", &serde_json::to_vec_pretty(schema)?)?;
            self.ask_inner(
                prompt,
                cwd,
                effort,
                Some(file.path()),
                Some(&inline),
                access,
            )?
        } else {
            let full = format!(
                "{prompt}\n\n{JSON_INSTRUCTION}\n{}",
                serde_json::to_string_pretty(schema).unwrap_or_default()
            );
            self.ask_inner(&full, cwd, effort, None, None, access)?
        };
        jsonx::extract_into(&text)
    }

    /// Review the branch against `base`.
    ///
    /// Deliberately generic. `codex exec review` was tried and rejected: it
    /// refuses a custom prompt alongside `--base` and returns prose regardless
    /// of `--output-schema`, so it cannot yield a machine checkable verdict.
    /// Running inside the worktree is what makes an agent repo aware, not a
    /// subcommand.
    ///
    /// The call has write access, so the paragraph saying not to write is not
    /// decoration: an agent that commits while reviewing ends up holding the
    /// head it is about to be handed back, which is the one thing the
    /// alternating loop exists to prevent. `review::review_loop` rolls back
    /// what this asks for anyway, because a prompt is not a permission.
    pub fn review<T: serde::de::DeserializeOwned>(
        &self,
        base: &str,
        prompt: &str,
        schema: &Value,
        cwd: &Path,
        effort: &Effort,
    ) -> Result<T> {
        self.ask_json(&scoped_review(base, prompt), schema, cwd, effort)
    }

    /// `review` for a reviewer that shares its checkout with another reading
    /// it at the same time. `ask_json_alongside` says what that changes.
    pub fn review_alongside<T: serde::de::DeserializeOwned>(
        &self,
        base: &str,
        prompt: &str,
        schema: &Value,
        cwd: &Path,
        effort: &Effort,
    ) -> Result<T> {
        self.ask_json_alongside(&scoped_review(base, prompt), schema, cwd, effort)
    }
}

/// A review prompt with what every review is told about its diff and about
/// keeping its hands off the checkout.
fn scoped_review(base: &str, prompt: &str) -> String {
    format!(
        "{prompt}\n\nThe changes under review are the diff between `{base}` and HEAD in your \
         working directory. Inspect them with git, then read the surrounding code before \
         judging. Do not review only the diff.\n\nThis call is a review and nothing else. Do \
         not edit the code under review, do not commit, and do not push: somebody else acts \
         on what you find, and a reviewer that writes ends up reviewing its own work. Put any \
         scratch file under the system temporary directory, not in the working tree."
    )
}

/// The repository state before a logical editing operation begins.
///
/// This is recovery tracking, not an operating-system security boundary. It
/// prevents a failed call, retry, or fallback from silently building on work
/// the same operation already left behind.
struct EditBaseline {
    attributes: AttributeState,
    git_state: GitState,
    git_entry: GitEntry,
    ignored_untracked: IgnoredState,
}

impl EditBaseline {
    fn capture(cwd: &Path) -> Result<Self> {
        let git_entry = GitEntry::capture(cwd)?;
        if matches!(&git_entry, GitEntry::File) {
            ensure_recovery_path_clear(cwd)?;
        }
        let attributes = attribute_state(cwd).map_err(|e| {
            e.with_message(format!(
                "could not record attribute files before a call in {}: {}",
                cwd.display(),
                e.last_line()
            ))
        })?;
        let git_state = safe_git_state(cwd).map_err(|e| {
            e.with_message(format!(
                "could not record a safe Git state before editing {}: {}",
                cwd.display(),
                e.last_line()
            ))
        })?;
        let ignored_untracked = ignored_untracked_state(cwd).map_err(|e| {
            e.with_message(format!(
                "could not record ignored files before editing {}: {}",
                cwd.display(),
                e.last_line()
            ))
        })?;
        Ok(Self {
            attributes,
            git_state,
            git_entry,
            ignored_untracked,
        })
    }

    /// What the call left behind, named, or `None` when the tree is where it
    /// was. `Err` means the question could not be answered at all.
    fn recovery_needed(&self, cwd: &Path, access: Access) -> Result<Option<String>> {
        if !self.git_entry.still_matches(cwd)? {
            return Err(uncertain_worktree_change(
                cwd,
                format!(
                    "the Git entry at {} changed type during the editing call. No Git recovery \
                     probe was run. Inspect the worktree before retrying.",
                    cwd.join(".git").display()
                ),
            ));
        }
        let attributes = probe_again_on_failure(|| attribute_state(cwd)).map_err(|e| {
            uncertain_worktree_change(
                cwd,
                format!(
                    "could not check attribute files after a call in {}: {}. Inspect the \
                     worktree before retrying.",
                    cwd.display(),
                    e.last_line()
                ),
            )
        })?;
        if attributes != self.attributes {
            return Err(uncertain_worktree_change(
                cwd,
                format!(
                    "an attribute file changed during a call in {}. The worktree was kept before \
                     running any Git operation that could select a new filter.",
                    cwd.display()
                ),
            ));
        }
        let current = probe_again_on_failure(|| git_state(cwd))
            .map_err(|e| recovery_probe_error(cwd, "state", &e))?;
        let ignored = probe_again_on_failure(|| ignored_untracked_state(cwd))
            .map_err(|e| recovery_probe_error(cwd, "ignored files", &e))?;
        // A call asked only to read is judged on what it left behind, and the
        // project's own ignore rules say which of that is build output. An
        // editing call is held to the stricter rule, because what it writes is
        // about to be staged.
        let untracked = match access {
            Access::Read | Access::ReadAlongside => {
                let mut leavings = self.ignored_untracked.read_only_leavings(&ignored);
                // Said even when the call is kept, though not as a warning and
                // not once per call. `note_ignored_leavings` carries why.
                note_ignored_leavings(cwd, "call", &leavings.tolerated);
                // Whose a new file is cannot be said from here when another
                // call shares the checkout. The caller checks it once they
                // have all finished.
                if access == Access::ReadAlongside {
                    let created = self.ignored_untracked.new_ordinary_paths(&ignored);
                    leavings.condemning.retain(|path| !created.contains(path));
                }
                (!leavings.condemning.is_empty()).then(|| {
                    format!(
                        "untracked file(s) changed: {}",
                        list_paths(&leavings.condemning)
                    )
                })
            }
            Access::Edit => self
                .ignored_untracked
                .changed_beyond_generated(&ignored)
                .then(|| "untracked or ignored file(s) changed".to_string()),
        };
        // A read-only call answers for what it wrote, not for the branch
        // moving under it while it read. Only in a primary checkout, the one a
        // person and their editor also work in: a linked worktree is spar's
        // own, so nothing there moves HEAD but the call itself, and a reviewer
        // that quietly committed is exactly what this check is for.
        let tracked = match (access, &self.git_entry) {
            (Access::Read | Access::ReadAlongside, GitEntry::Directory(_)) => {
                self.git_state.read_only_difference(&current, cwd)
            }
            _ => self.git_state.describe_difference(&current),
        };
        Ok(join_reasons(tracked, untracked))
    }
}

#[derive(Clone, PartialEq, Eq)]
enum GitEntry {
    Directory(GitDirectory),
    File,
}

#[derive(Clone, PartialEq, Eq)]
struct GitDirectory {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(not(unix))]
    created: Option<std::time::SystemTime>,
}

impl GitEntry {
    fn capture(cwd: &Path) -> Result<Self> {
        let path = cwd.join(".git");
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    Ok(Self::Directory(GitDirectory {
                        device: meta.dev(),
                        inode: meta.ino(),
                    }))
                }
                #[cfg(not(unix))]
                {
                    Ok(Self::Directory(GitDirectory {
                        created: meta.created().ok(),
                    }))
                }
            }
            Ok(meta) if meta.is_file() => Ok(Self::File),
            Ok(_) => bail!(
                "{} is not a regular Git directory or marker",
                path.display()
            ),
            Err(e) => Err(spar_err!("could not inspect {}: {e}", path.display())),
        }
    }

    fn still_matches(&self, cwd: &Path) -> Result<bool> {
        let path = cwd.join(".git");
        match (self, std::fs::symlink_metadata(path)) {
            (Self::Directory(before), Ok(meta)) if meta.is_dir() => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    Ok(before.device == meta.dev() && before.inode == meta.ino())
                }
                #[cfg(not(unix))]
                {
                    Ok(before.created == meta.created().ok())
                }
            }
            (Self::Directory(_), Ok(_)) => Ok(false),
            (Self::File, Ok(meta)) => Ok(meta.is_file()),
            (_, Err(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            (_, Err(e)) => Err(SparError::uncertain_write(format!(
                "could not inspect the Git entry at {} after the editing call: {e}",
                cwd.join(".git").display()
            ))),
        }
    }
}

fn recovery_probe_error(cwd: &Path, probe: &str, error: &SparError) -> SparError {
    uncertain_worktree_change(
        cwd,
        format!(
            "could not check the Git {probe} after an editing call in {}: {}. Inspect the \
             worktree before retrying.",
            cwd.display(),
            error.last_line()
        ),
    )
}

fn recovery_error(
    error: &SparError,
    baseline: Option<&EditBaseline>,
    cwd: &Path,
    access: Access,
) -> Option<SparError> {
    // A marker restoration failure must not be followed by a Git command. The
    // marker is exactly what Git would use to choose its metadata and config.
    if error.kind() == ErrorKind::UncertainWrite {
        return Some(error.clone());
    }
    let baseline = baseline?;
    match baseline.recovery_needed(cwd, access) {
        Ok(None) => None,
        Ok(Some(_)) if access == Access::Edit => Some(changed_edit_failure(error)),
        Ok(Some(reason)) => Some(uncertain_worktree_change(
            cwd,
            format!(
                "{}\nA read-only call changed the worktree before it failed: {reason}. Its \
                 answer was discarded and the worktree was kept for recovery.",
                error.message()
            ),
        )),
        Err(recovery) => Some(SparError::uncertain_write(format!(
            "{}\n{}",
            error.message(),
            recovery.message()
        ))),
    }
}

fn changed_edit_failure(error: &SparError) -> SparError {
    const NOTE: &str =
        "The call changed the worktree before it failed. It was not retried or handed to a fallback.";
    if error.message().contains(NOTE) {
        return error.clone();
    }
    error.with_message(format!("{}\n{NOTE}", error.message()))
}

fn finish_call<T>(
    result: Result<T>,
    access: Access,
    baseline: Option<&EditBaseline>,
    cwd: &Path,
) -> Result<T> {
    let value = result?;
    let Some(baseline) = baseline else {
        return Ok(value);
    };
    if access == Access::Edit {
        if baseline.git_entry.still_matches(cwd)? {
            return Ok(value);
        }
        return Err(uncertain_worktree_change(
            cwd,
            format!(
                "the Git entry at {} was replaced during an editing call. The result was \
                 discarded before any Git operation ran.",
                cwd.join(".git").display()
            ),
        ));
    }
    match baseline.recovery_needed(cwd, access) {
        Ok(None) => Ok(value),
        Ok(Some(reason)) => Err(uncertain_worktree_change(
            cwd,
            format!(
                "a read-only call changed the worktree: {reason}. Its answer was discarded and \
                 the worktree was kept for recovery."
            ),
        )),
        Err(error) => Err(error),
    }
}

/// The original linked-worktree marker for one editing attempt.
///
/// Restoring this file makes an accidental marker edit recoverable. It does not
/// confine the child or remove any Git metadata authority the child already has.
struct GitFile {
    bytes: Vec<u8>,
}

impl GitFile {
    fn capture(cwd: &Path) -> Result<Option<Self>> {
        let path = cwd.join(".git");
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => Ok(None),
            Ok(meta) if meta.is_file() => {
                ensure_recovery_path_clear(cwd)?;
                let bytes = std::fs::read(&path)
                    .map_err(|e| spar_err!("could not read {}: {e}", path.display()))?;
                Ok(Some(Self { bytes }))
            }
            Ok(_) => bail!(
                "{} is not a regular Git marker. Refusing to run an editing call.",
                path.display()
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(spar_err!("could not inspect {}: {e}", path.display())),
        }
    }

    fn restore_if_changed(self, cwd: &Path) -> Result<()> {
        let path = cwd.join(".git");
        let unchanged = std::fs::symlink_metadata(&path)
            .ok()
            .filter(|meta| meta.is_file())
            .and_then(|_| std::fs::read(&path).ok())
            .is_some_and(|bytes| bytes == self.bytes);
        let recovery = cwd.join(GIT_MARKER_RECOVERY);
        if unchanged {
            return match std::fs::symlink_metadata(&recovery) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Ok(_) => Err(SparError::uncertain_write(format!(
                    "the agent call created the reserved recovery path at {}. The Git marker was \
                     unchanged. Inspect or remove the recovery path before retrying.",
                    recovery.display()
                ))),
                Err(e) => Err(SparError::uncertain_write(format!(
                    "could not inspect {} after the agent call: {e}",
                    recovery.display()
                ))),
            };
        }

        let retained = match std::fs::symlink_metadata(&path) {
            Ok(_) => match std::fs::symlink_metadata(&recovery) {
                Ok(_) => {
                    return Err(SparError::uncertain_write(format!(
                        "the agent call changed the linked worktree Git marker at {}, but the \
                         changed entry could not be retained because {} already exists. The \
                         original marker was not restored, so no changed entry was deleted. \
                         Inspect the worktree before retrying.",
                        path.display(),
                        recovery.display()
                    )));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    match std::fs::rename(&path, &recovery) {
                        Ok(()) => true,
                        Err(e) => {
                            return Err(SparError::uncertain_write(format!(
                                "the agent call changed the linked worktree Git marker at {}, but \
                                 the changed entry could not be moved to {}: {e}. The original \
                                 marker was not restored, so no changed entry was deleted. Inspect \
                                 the worktree before retrying.",
                                path.display(),
                                recovery.display()
                            )));
                        }
                    }
                }
                Err(e) => {
                    return Err(SparError::uncertain_write(format!(
                        "the agent call changed the linked worktree Git marker at {}, but {} could \
                         not be inspected: {e}. The original marker was not restored, so no changed \
                         entry was deleted. Inspect the worktree before retrying.",
                        path.display(),
                        recovery.display()
                    )));
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => {
                return Err(SparError::uncertain_write(format!(
                    "the agent call changed the linked worktree Git marker at {}, but the changed \
                     entry could not be inspected: {e}. The original marker was not restored. \
                     Inspect the worktree before retrying.",
                    path.display()
                )));
            }
        };

        let restored = replace_git_marker(&path, &self.bytes);
        let restore_note = match &restored {
            Ok(()) => "The original marker was restored.".to_string(),
            Err(e) => format!("The original marker could not be restored: {e}."),
        };
        let retain_note = if retained {
            format!("The changed marker was kept at {}.", recovery.display())
        } else {
            "The agent call deleted the changed marker, so there was nothing to retain.".to_string()
        };
        Err(SparError::uncertain_write(format!(
            "the agent call changed the linked worktree Git marker at {}. {restore_note} \
             {retain_note} Inspect the worktree before retrying.",
            path.display()
        )))
    }
}

/// Run post-call filesystem recovery only after the process runner confirms
/// that no descendant may still be writing.
fn after_call_is_quiet<T>(called: &Result<T>, recover: impl FnOnce() -> Result<()>) -> Result<()> {
    if let Err(error) = called {
        if error.kind() == ErrorKind::UncertainWrite {
            return Err(error.clone());
        }
    }
    recover()
}

fn replace_git_marker(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut marker = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    marker.write_all(bytes)
}

fn ensure_recovery_path_clear(cwd: &Path) -> Result<()> {
    let recovery = cwd.join(GIT_MARKER_RECOVERY);
    match std::fs::symlink_metadata(&recovery) {
        Ok(_) => Err(SparError::uncertain_write(format!(
            "{} already exists. Recover or remove it before another agent call.",
            recovery.display()
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(SparError::uncertain_write(format!(
            "could not inspect {} before the agent call: {e}",
            recovery.display()
        ))),
    }
}

// ---------------------------------------------------------------------------
// Placeholders
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
pub struct Placeholders {
    pub prompt: Option<String>,
    pub system: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub cwd: Option<String>,
    /// A temporary TOML file containing the preset's tool policy.
    pub policy_file: Option<String>,
    /// A path to the schema, for a CLI that reads one from disk.
    pub schema_file: Option<String>,
    /// The schema itself, for a CLI that takes it as an argument.
    pub schema: Option<String>,
    /// The repository's git directory, set only when it lies outside `cwd`,
    /// as a linked worktree's does. See `git_dir_outside`.
    pub git_dir: Option<String>,
}

impl Placeholders {
    fn get(&self, key: &str) -> Option<&str> {
        let value = match key {
            "prompt" => self.prompt.as_deref(),
            "system" => self.system.as_deref(),
            "model" => self.model.as_deref(),
            "effort" => self.effort.as_deref(),
            "cwd" => self.cwd.as_deref(),
            "policy_file" => self.policy_file.as_deref(),
            "schema_file" => self.schema_file.as_deref(),
            "schema" => self.schema.as_deref(),
            "git_dir" => self.git_dir.as_deref(),
            _ => None,
        };
        value.filter(|v| !v.is_empty())
    }

    /// Substitute every placeholder in one argument. `None` means a placeholder
    /// in this argument had no value, so the whole group is dropped.
    ///
    /// Tokens are found in the template argument only. An inserted value is
    /// copied verbatim, so a prompt that quotes `{model}` reaches the agent as
    /// written instead of being rewritten or dropping the argument.
    fn substitute(&self, arg: &str) -> Option<String> {
        const KEYS: [&str; 9] = [
            "prompt",
            "system",
            "model",
            "effort",
            "cwd",
            "policy_file",
            "schema_file",
            "schema",
            "git_dir",
        ];
        let mut out = String::with_capacity(arg.len());
        let mut rest = arg;
        while let Some(open) = rest.find('{') {
            out.push_str(&rest[..open]);
            rest = &rest[open..];
            let token = KEYS.iter().find_map(|key| {
                let after = rest.strip_prefix('{')?.strip_prefix(key)?;
                after.starts_with('}').then_some((*key, key.len() + 2))
            });
            match token {
                Some((key, len)) => {
                    out.push_str(self.get(key)?);
                    rest = &rest[len..];
                }
                None => {
                    out.push('{');
                    rest = &rest[1..];
                }
            }
        }
        out.push_str(rest);
        Some(out)
    }
}

/// The repository's git directory, for a CLI confined to `cwd`, when it lies
/// outside it.
///
/// A linked worktree keeps its objects, refs, and its own HEAD under the main
/// checkout's git directory. A CLI that sandboxes its shell to the working
/// directory cannot see them there, so every git command it runs fails with
/// "not a git repository" and a review has nothing to read. In the main
/// checkout the directory is already inside, so this is unset and the group
/// that uses it drops out.
///
/// The value is inserted verbatim, and the preset that takes it writes it into
/// a JSON string. A path that would need escaping there is left unset rather
/// than passed broken, which leaves the call as it was without it.
fn git_dir_outside(cwd: &Path) -> Option<String> {
    let git_dir = crate::repo::common_git_dir(cwd).ok()?;
    let here = std::fs::canonicalize(cwd).ok()?;
    if git_dir.starts_with(&here) {
        return None;
    }
    let text = git_dir.to_str()?;
    let plain = !text
        .chars()
        .any(|c| c == '"' || c == '\\' || c.is_control());
    plain.then(|| text.to_string())
}

// ---------------------------------------------------------------------------
// JSONL helpers
// ---------------------------------------------------------------------------

/// Follow a dotted path, returning None if any hop is missing.
fn dig<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    if path.is_empty() {
        return None;
    }
    let mut node = value;
    for part in path.split('.') {
        node = node.as_object()?.get(part)?;
    }
    Some(node)
}

fn matches(event: &Value, wanted: &BTreeMap<String, String>) -> bool {
    if wanted.is_empty() {
        return false;
    }
    wanted
        .iter()
        .all(|(path, expected)| dig(event, path).and_then(Value::as_str) == Some(expected.as_str()))
}

fn as_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Null => None,
        other => Some(other.to_string()),
    }
}

fn truncate(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// Every JSON object on stdout, however many lines each one spans.
///
/// Reading starts at the first line that opens an object, so a notice a CLI
/// prints ahead of its output does not hide the object behind it. It stops at
/// the first thing that is not JSON, which keeps what was read before it.
fn json_objects(stdout: &str) -> Vec<Value> {
    let mut offset = 0;
    let mut start = None;
    for line in stdout.split_inclusive('\n') {
        if line.trim_start().starts_with('{') {
            start = Some(offset);
            break;
        }
        offset += line.len();
    }
    let Some(start) = start else {
        return Vec::new();
    };
    serde_json::Deserializer::from_str(&stdout[start..])
        .into_iter::<Value>()
        .map_while(|value| value.ok())
        .filter(Value::is_object)
        .collect()
}

/// Why a set of events says the call failed, in words rather than as JSON.
///
/// Two shapes cover what the CLIs here emit: a `message` on the event, and a
/// `message` on an `error` inside it. Deduplicated, because one refusal
/// reported as an `error` twice and a `turn.failed` once is one reason and not
/// three.
fn error_reasons(events: &[Value]) -> Vec<String> {
    let mut reasons: Vec<String> = Vec::new();
    for event in events {
        if !matches!(
            event.get("type").and_then(Value::as_str),
            Some("turn.failed") | Some("error")
        ) {
            continue;
        }
        let reason = dig(event, "message")
            .or_else(|| dig(event, "error.message"))
            .and_then(as_text)
            .unwrap_or_else(|| truncate(&event.to_string(), 400));
        if !reason.trim().is_empty() && !reasons.contains(&reason) {
            reasons.push(reason);
        }
    }
    reasons
}

/// Why an Antigravity call came back with nothing to read.
///
/// A headless call cannot ask for a permission, so `agy` refuses it, cancels
/// the turn, and still exits zero with a SUCCESS status and an empty response.
/// What it refused is in `denied_actions`. Without this the call read as an
/// answer with no JSON in it, which named nothing and sent the same refusal
/// back for a retry. A response that is not empty is still an answer, since
/// the model may have found another way after the refusal.
fn denied_without_answering(object: &Value) -> Option<String> {
    let answered = object
        .get("response")
        .and_then(Value::as_str)
        .is_some_and(|text| !text.trim().is_empty());
    if answered {
        return None;
    }
    let mut denied: Vec<&str> = Vec::new();
    for action in object.get("denied_actions")?.as_array()? {
        let name = action
            .get("action")
            .or_else(|| action.get("display_name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty());
        if let Some(name) = name {
            if !denied.contains(&name) {
                denied.push(name);
            }
        }
    }
    if denied.is_empty() {
        return None;
    }
    Some(format!(
        "it stopped without answering after it was refused {}, which a headless call cannot \
         ask permission for",
        denied.join(", ")
    ))
}

// ---------------------------------------------------------------------------
// Temporary CLI inputs
// ---------------------------------------------------------------------------

/// Keep schemas and tool policies outside the checkout and remove them even
/// if the command fails. Never follow an existing link in the temp directory.
struct TempInput {
    path: PathBuf,
}

impl TempInput {
    fn write(kind: &str, extension: &str, contents: &[u8]) -> Result<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "spar-{kind}-{}-{nanos}-{unique}.{extension}",
            std::process::id()
        ));
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&path)
            .map_err(|e| spar_err!("could not create {}: {e}", path.display()))?;
        let input = Self { path };
        file.write_all(contents)
            .map_err(|e| spar_err!("could not write {}: {e}", input.path.display()))?;
        Ok(input)
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempInput {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

// ---------------------------------------------------------------------------
// Correlation
// ---------------------------------------------------------------------------

/// Whether two paths name the same executable.
///
/// Comparing the raw strings misses aliases: a symlink or a hard link points at
/// the same binary under a different path, which would let two agents run the
/// identical CLI without tripping the warning below. Device and inode see
/// through both.
fn same_executable(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(x), Ok(y)) = (std::fs::metadata(a), std::fs::metadata(b)) {
            return x.dev() == y.dev() && x.ino() == y.ino();
        }
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// Two agents are only an independent review if they can actually disagree.
///
/// Config keys are arbitrary, so `alpha` and `beta` can both be Claude on the
/// same model. Compare what actually runs: the resolved binary and the
/// configured model, never the names.
pub fn correlation_warning(agents: &[Agent]) -> Option<String> {
    for i in 0..agents.len() {
        for j in (i + 1)..agents.len() {
            let (a, b) = (&agents[i], &agents[j]);
            let (Ok(pa), Ok(pb)) = (a.resolve_bin(), b.resolve_bin()) else {
                continue;
            };
            if !same_executable(pa, pb) || a.spec.model_key() != b.spec.model_key() {
                continue;
            }
            let model = if a.spec.model_key().is_empty() {
                "the CLI's default".to_string()
            } else {
                a.spec.model_key()
            };
            let where_at = if pa == pb {
                pa.display().to_string()
            } else {
                format!(
                    "the same executable ({} and {} are the same file)",
                    pa.display(),
                    pb.display()
                )
            };
            return Some(format!(
                "agents '{}' and '{}' both resolve to {where_at} at model {model}. Review \
                 findings will be correlated: the same model reviewing itself shares the blind \
                 spots of the model that wrote the code, so it is far less likely to catch what \
                 the implementer missed. That produces an approval indistinguishable from a real \
                 review, which is worse than no review at all. Give the two agents different \
                 CLIs or different models.",
                a.name(),
                b.name()
            ));
        }
    }
    None
}

/// The Cursor CLI's names, which Grok Build can take over.
const CURSOR_CLI_NAMES: &[&str] = &["cursor-agent", "agent"];

/// True when the file at the end of `bin`'s links is Grok Build.
///
/// Every route to it ends at the same file: its installer and the Cursor CLI's
/// `update --channel grok` both point names at `~/.grok/bin/agent-host`, which
/// links on to `downloads/agent-host-<version>-<platform>`. The legacy Cursor
/// CLI ends at a script called `cursor-agent` instead.
fn is_grok_build(bin: &Path) -> bool {
    std::fs::canonicalize(bin)
        .ok()
        .and_then(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .map(|name| name.starts_with("agent-host"))
        })
        .unwrap_or(false)
}

/// A Cursor CLI name that now runs Grok Build.
///
/// Cursor became Grok Build on 30 November 2026, and `cursor-agent update
/// --channel grok` repoints `agent`, `grok` and sometimes `cursor-agent` at the
/// new binary. Nothing about the run changes on spar's side, so nothing would
/// say so: the cursor preset keeps passing the legacy CLI's flags to a CLI that
/// only promises to keep `agent` automations working, and keeps describing
/// itself as Cursor. Said rather than refused, because those flags may well
/// still work.
pub fn switched_cli_warning(agent: &Agent) -> Option<String> {
    let program = Path::new(agent.program()).file_name()?.to_str()?;
    if !CURSOR_CLI_NAMES.contains(&program) {
        return None;
    }
    let bin = agent.resolve_bin().ok()?;
    if !is_grok_build(bin) {
        return None;
    }
    let target = std::fs::canonicalize(bin).unwrap_or_else(|_| bin.to_path_buf());
    Some(format!(
        "agent '{}' runs {program}, which now resolves to Grok Build ({}). Its command is the \
         legacy Cursor CLI's. Use preset = \"grok\" to drive Grok Build with its own flags, or \
         run `cursor-agent update --channel cursor` to go back to the Cursor CLI.",
        agent.name(),
        target.display()
    ))
}

/// Build every configured agent, resolving each binary up front so a missing
/// CLI fails before any model is billed.
pub fn build(cfg: &crate::config::Config) -> Result<Vec<Agent>> {
    let agents: Vec<Agent> = cfg
        .agents
        .iter()
        .cloned()
        .map(Agent::new)
        .map(|agent| agent.with_instructions(&cfg.loop_cfg.instructions))
        .collect();
    for agent in &agents {
        agent.resolve_bin()?;
        // A backup that is not installed must not stop a run whose pair is
        // fine. Said once here, at the start, rather than an hour in at the
        // moment it was needed and could not be reached.
        if let Some(backup) = agent.fallback() {
            if backup.resolve_bin().is_err() {
                logwarn!(
                    "{} has a fallback ({}) that is not installed, so it will not stand in",
                    agent.name(),
                    backup.program()
                );
            }
        }
        for one in std::iter::once(agent).chain(agent.fallback()) {
            if let Some(warning) = switched_cli_warning(one) {
                logwarn!("{warning}");
            }
        }
    }
    Ok(agents)
}

/// Look an agent up by name in a built list.
pub fn find<'a>(agents: &'a [Agent], name: &str) -> Result<&'a Agent> {
    agents.iter().find(|a| a.name() == name).ok_or_else(|| {
        SparError::new(format!(
            "no agent named '{name}' ({})",
            agents
                .iter()
                .map(Agent::name)
                .collect::<Vec<_>>()
                .join(", ")
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{OutputMode, SystemVia};

    fn spec(command: Vec<CommandPart>) -> AgentSpec {
        AgentSpec {
            name: "test".into(),
            command,
            policy: None,
            model: None,
            effort: None,
            effort_schedule: crate::config::EffortSchedule::default(),
            output: OutputMode::Text,
            message_match: BTreeMap::new(),
            message_path: None,
            search_paths: vec![],
            system_via: SystemVia::Prompt,
            timeout: 60,
            fallback: None,
            models: vec![],
            efforts: vec![],
            options_note: None,
        }
    }

    fn one(s: &str) -> CommandPart {
        CommandPart::One(s.into())
    }

    fn group(parts: &[&str]) -> CommandPart {
        CommandPart::Group(parts.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn an_uncertain_process_result_skips_post_call_recovery() {
        let called: Result<()> = Err(SparError::uncertain_write("descendants may still write"));
        let recovered = std::cell::Cell::new(false);

        let error = after_call_is_quiet(&called, || {
            recovered.set(true);
            Ok(())
        })
        .unwrap_err();

        assert_eq!(ErrorKind::UncertainWrite, error.kind());
        assert!(!recovered.get());
    }

    fn agent(command: Vec<CommandPart>) -> Agent {
        Agent::with_bin(spec(command), "/fake/bin")
    }

    fn values() -> Placeholders {
        Placeholders {
            prompt: Some("hi".into()),
            ..Default::default()
        }
    }

    // -- rendering -------------------------------------------------------

    #[test]
    fn placeholders_are_substituted() {
        let a = agent(vec![one("x"), group(&["-m", "{model}"]), one("{prompt}")]);
        let v = Placeholders {
            model: Some("m1".into()),
            ..values()
        };
        assert_eq!(vec!["/fake/bin", "-m", "m1", "hi"], a.render(&v).unwrap());
    }

    #[test]
    fn an_unset_placeholder_drops_the_whole_group() {
        let a = agent(vec![one("x"), group(&["-m", "{model}"]), one("{prompt}")]);
        assert_eq!(vec!["/fake/bin", "hi"], a.render(&values()).unwrap());
    }

    #[test]
    fn an_empty_string_drops_the_group_too() {
        let a = agent(vec![one("x"), group(&["-e", "{effort}"]), one("{prompt}")]);
        let v = Placeholders {
            effort: Some(String::new()),
            ..values()
        };
        assert_eq!(vec!["/fake/bin", "hi"], a.render(&v).unwrap());
    }

    #[test]
    fn a_bare_arg_with_an_unset_placeholder_drops() {
        let a = agent(vec![one("x"), one("{model}"), one("{prompt}")]);
        assert_eq!(vec!["/fake/bin", "hi"], a.render(&values()).unwrap());
    }

    #[test]
    fn literal_args_survive() {
        let a = agent(vec![
            one("x"),
            one("exec"),
            one("--json"),
            one("--"),
            one("{prompt}"),
        ]);
        assert_eq!(
            vec!["/fake/bin", "exec", "--json", "--", "hi"],
            a.render(&values()).unwrap()
        );
    }

    #[test]
    fn an_embedded_placeholder_substitutes_in_place() {
        let a = agent(vec![
            one("x"),
            group(&["-c", "model_reasoning_effort={effort}"]),
        ]);
        let v = Placeholders {
            effort: Some("ultra".into()),
            ..Default::default()
        };
        assert_eq!(
            vec!["/fake/bin", "-c", "model_reasoning_effort=ultra"],
            a.render(&v).unwrap()
        );
    }

    #[test]
    fn a_group_with_two_placeholders_needs_both() {
        let a = agent(vec![
            one("x"),
            group(&["--a", "{model}", "--b", "{effort}"]),
        ]);
        let v = Placeholders {
            model: Some("m".into()),
            ..Default::default()
        };
        assert_eq!(vec!["/fake/bin"], a.render(&v).unwrap());
    }

    /// Issue text that quotes a placeholder is data, not template.
    #[test]
    fn a_placeholder_quoted_in_the_prompt_is_kept_when_set() {
        let a = agent(vec![one("x"), group(&["-m", "{model}"]), one("{prompt}")]);
        let v = Placeholders {
            prompt: Some("Issue: Render {model} verbatim".into()),
            model: Some("m1".into()),
            ..Default::default()
        };
        assert_eq!(
            vec!["/fake/bin", "-m", "m1", "Issue: Render {model} verbatim"],
            a.render(&v).unwrap()
        );
    }

    #[test]
    fn a_placeholder_quoted_in_the_prompt_is_kept_when_unset() {
        let a = agent(vec![one("x"), group(&["-p", "{prompt}"])]);
        let v = Placeholders {
            prompt: Some("Render {model} and {effort} verbatim".into()),
            ..Default::default()
        };
        assert_eq!(
            vec!["/fake/bin", "-p", "Render {model} and {effort} verbatim"],
            a.render(&v).unwrap()
        );
    }

    /// One value is not rescanned for the placeholders that follow it either.
    #[test]
    fn an_inserted_value_is_not_rescanned_within_its_argument() {
        let a = agent(vec![one("x"), one("{system}:{model}")]);
        let v = Placeholders {
            system: Some("{effort}".into()),
            model: Some("m1".into()),
            ..Default::default()
        };
        assert_eq!(vec!["/fake/bin", "{effort}:m1"], a.render(&v).unwrap());
    }

    #[test]
    fn braces_that_are_not_placeholders_survive() {
        let a = agent(vec![one("x"), one("{{model}} {other} {"), one("{model")]);
        let v = Placeholders {
            model: Some("m1".into()),
            ..Default::default()
        };
        assert_eq!(
            vec!["/fake/bin", "{m1} {other} {", "{model"],
            a.render(&v).unwrap()
        );
    }

    #[test]
    fn supports_schema_detects_the_placeholder() {
        assert!(agent(vec![one("x"), group(&["--schema", "{schema_file}"])]).supports_schema());
        assert!(!agent(vec![one("x"), one("{prompt}")]).supports_schema());
    }

    // -- output adapters -------------------------------------------------

    #[test]
    fn text_passes_through_trimmed() {
        assert_eq!("hello", agent(vec![one("x")]).extract("  hello\n").unwrap());
    }

    #[test]
    fn jsonl_picks_the_matching_event() {
        let mut spec = spec(vec![one("x")]);
        spec.output = OutputMode::Jsonl;
        spec.message_path = Some("item.text".into());
        spec.message_match = BTreeMap::from([
            ("type".to_string(), "item.completed".to_string()),
            ("item.type".to_string(), "agent_message".to_string()),
        ]);
        let a = Agent::with_bin(spec, "/fake/bin");
        let stream = [
            r#"{"type":"thread.started","thread_id":"t1"}"#,
            r#"{"type":"item.completed","item":{"type":"command_execution","text":"ls"}}"#,
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"the answer"}}"#,
            "not json at all",
        ]
        .join("\n");
        assert_eq!("the answer", a.extract(&stream).unwrap());
    }

    #[test]
    fn jsonl_raises_on_an_error_with_no_message() {
        let mut spec = spec(vec![one("x")]);
        spec.output = OutputMode::Jsonl;
        spec.message_path = Some("item.text".into());
        spec.message_match = BTreeMap::from([("type".into(), "item.completed".into())]);
        let a = Agent::with_bin(spec, "/fake/bin");
        assert!(a
            .extract(r#"{"type":"turn.failed","error":"boom"}"#)
            .is_err());
    }

    #[test]
    fn jsonl_joins_several_agent_messages() {
        let mut spec = spec(vec![one("x")]);
        spec.output = OutputMode::Jsonl;
        spec.message_path = Some("text".into());
        spec.message_match = BTreeMap::from([("type".into(), "msg".into())]);
        let a = Agent::with_bin(spec, "/fake/bin");
        let stream = "{\"type\":\"msg\",\"text\":\"one\"}\n{\"type\":\"msg\",\"text\":\"two\"}";
        assert_eq!("one\ntwo", a.extract(stream).unwrap());
    }

    fn json_agent(path: Option<&str>) -> Agent {
        let mut spec = spec(vec![one("grok")]);
        spec.name = "grok".into();
        spec.output = OutputMode::Json;
        spec.message_path = path.map(str::to_string);
        Agent::with_bin(spec, "/fake/grok")
    }

    /// What Grok Build prints for `--output-format json`: one object, pretty,
    /// over many lines, none of which parses on its own.
    const GROK_JSON: &str = r#"{
  "text": "the answer\nover two lines",
  "stopReason": "end_turn",
  "sessionId": "abc123",
  "requestId": "xyz789",
  "num_turns": 7,
  "usage": {
    "input_tokens": 7210,
    "output_tokens": 1893
  },
  "total_cost_usd": 0.01268905
}
"#;

    #[test]
    fn json_with_a_path_reads_the_field_from_a_pretty_object() {
        assert_eq!(
            "the answer\nover two lines",
            json_agent(Some("text")).extract(GROK_JSON).unwrap()
        );
    }

    /// A notice ahead of the object does not hide it.
    #[test]
    fn json_with_a_path_skips_what_comes_before_the_object() {
        let stdout = format!("A new version is available.\n{GROK_JSON}");
        assert_eq!(
            "the answer\nover two lines",
            json_agent(Some("text")).extract(&stdout).unwrap()
        );
    }

    /// Without a path, `json` is what it always was: the whole of stdout.
    #[test]
    fn json_without_a_path_is_still_the_whole_of_stdout() {
        assert_eq!(
            GROK_JSON.trim(),
            json_agent(None).extract(GROK_JSON).unwrap()
        );
    }

    /// A CLI that printed prose instead has still answered.
    #[test]
    fn json_with_a_path_hands_back_prose_it_could_not_parse() {
        assert_eq!(
            "plain words",
            json_agent(Some("text")).extract("plain words\n").unwrap()
        );
    }

    /// Grok Build's failure shape, said in words.
    #[test]
    fn a_json_error_object_is_a_failure_with_its_reason() {
        let err = json_agent(Some("text"))
            .extract(r#"{"type":"error","message":"Couldn't start session: not signed in"}"#)
            .unwrap_err();
        assert!(err.message().contains("not signed in"), "{}", err.message());
    }

    #[test]
    fn a_failed_json_call_reports_the_reason_and_not_the_object() {
        let agent = json_agent(Some("text"));
        let err = agent.call_failure(
            &["grok".to_string()],
            &failed(
                "{\n  \"type\": \"error\",\n  \"message\": \"Run `grok login` first\"\n}\n",
                "",
            ),
        );
        let text = err.message();
        assert!(text.contains("Run `grok login` first"), "{text}");
        assert!(text.contains("could not answer"), "{text}");
    }

    #[test]
    fn gemini_errors_take_precedence_over_a_partial_response() {
        let agent = json_agent(Some("response"));
        for output in [
            r#"{"error":{"code":429,"message":"out of quota"},"response":"partial"}"#,
            r#"{"status":"ERROR","response":"","error":"out of quota"}"#,
        ] {
            let err = agent.extract(output).unwrap_err();
            assert_eq!(ErrorKind::CallFailed, err.kind());
            assert!(err.message().contains("out of quota"), "{err}");
            let failed = agent.call_failure(&["cli".into()], &failed(output, ""));
            assert!(failed.message().contains("out of quota"), "{failed}");
            assert!(!failed.message().contains("response"), "{failed}");
        }
    }

    /// What Antigravity printed for a review in a linked worktree: the model
    /// asked to read a file headless mode cannot approve, the turn was
    /// cancelled, and the CLI still exited zero with SUCCESS.
    const AGY_DENIED: &str = r#"{"conversation_id":"8c275c24","status":"SUCCESS","response":"","duration_seconds":13.9,"num_turns":1,"usage":{"input_tokens":16157,"output_tokens":718,"total_tokens":16875},"denied_actions":[{"action":"read_file","display_name":"ReadFile"},{"action":"read_file","display_name":"ReadFile"}]}"#;

    #[test]
    fn an_empty_answer_after_a_refused_permission_is_a_failed_call_naming_it() {
        let agent = json_agent(Some("response"));
        let err = agent.extract(AGY_DENIED).unwrap_err();
        assert_eq!(ErrorKind::CallFailed, err.kind());
        let text = err.message();
        assert!(text.contains("refused read_file,"), "{text}");
        assert_eq!(1, text.matches("read_file").count(), "named once: {text}");
        assert!(text.contains("headless"), "{text}");
        let failed = agent.call_failure(&["agy".into()], &failed(AGY_DENIED, ""));
        assert!(failed.message().contains("refused read_file"), "{failed}");
    }

    /// A refusal the model worked around is not a failure: it answered.
    #[test]
    fn an_answer_given_despite_a_refused_permission_is_still_the_answer() {
        let answered = AGY_DENIED.replace(r#""response":"""#, r#""response":"{\"ok\":true}""#);
        assert_eq!(
            r#"{"ok":true}"#,
            json_agent(Some("response")).extract(&answered).unwrap()
        );
    }

    /// An empty answer with nothing refused is left for the parser to call
    /// unusable, as before.
    #[test]
    fn an_empty_answer_with_nothing_refused_is_still_just_empty() {
        let agent = json_agent(Some("response"));
        for output in [
            r#"{"status":"SUCCESS","response":""}"#,
            r#"{"status":"SUCCESS","response":"","denied_actions":[]}"#,
        ] {
            assert_eq!("", agent.extract(output).unwrap(), "{output}");
        }
    }

    #[test]
    fn dig_walks_a_dotted_path() {
        let v: Value = serde_json::from_str(r#"{"a":{"b":{"c":1}}}"#).unwrap();
        assert_eq!(Some(&Value::from(1)), dig(&v, "a.b.c"));
        assert_eq!(None, dig(&v, "a.b.missing"));
        assert_eq!(None, dig(&v, ""));
    }

    // -- binary resolution -----------------------------------------------

    #[test]
    fn a_missing_binary_lists_everywhere_it_looked() {
        let mut s = spec(vec![one("definitely-not-installed-xyz")]);
        s.search_paths = vec!["/nowhere/at/all".into()];
        s.name = "codex".into();
        let err = Agent::new(s).resolve_bin().unwrap_err().to_string();
        assert!(err.contains("definitely-not-installed-xyz (PATH)"), "{err}");
        assert!(
            err.contains("/nowhere/at/all/definitely-not-installed-xyz"),
            "{err}"
        );
        assert!(err.contains("SPAR_CODEX_BIN"), "{err}");
    }

    #[test]
    fn a_search_path_that_already_names_the_binary_is_used_as_is() {
        let dir = std::env::temp_dir().join(format!("spar-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("mytool");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut s = spec(vec![one("mytool")]);
        s.search_paths = vec![bin.display().to_string()];
        assert_eq!(bin, Agent::new(s).resolve_bin().unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- correlation -----------------------------------------------------

    fn named(name: &str, bin: &str, model: Option<&str>) -> Agent {
        let mut s = spec(vec![one("prog")]);
        s.name = name.into();
        s.model = model.map(str::to_string);
        Agent::with_bin(s, bin)
    }

    #[test]
    fn same_bin_same_model_warns() {
        let agents = vec![
            named("alpha", "/usr/local/bin/claude", Some("fable")),
            named("beta", "/usr/local/bin/claude", Some("fable")),
        ];
        let msg = correlation_warning(&agents).expect("should warn");
        assert!(msg.contains("alpha") && msg.contains("beta"), "{msg}");
    }

    #[test]
    fn different_model_does_not_warn() {
        let agents = vec![
            named("a", "/usr/local/bin/claude", Some("fable")),
            named("b", "/usr/local/bin/claude", Some("opus")),
        ];
        assert!(correlation_warning(&agents).is_none());
    }

    #[test]
    fn different_bin_does_not_warn() {
        let agents = vec![
            named("a", "/usr/local/bin/claude", Some("fable")),
            named("b", "/usr/local/bin/codex", Some("fable")),
        ];
        assert!(correlation_warning(&agents).is_none());
    }

    #[test]
    fn unset_and_empty_model_both_mean_the_default_and_warn() {
        let agents = vec![
            named("a", "/usr/local/bin/claude", None),
            named("b", "/usr/local/bin/claude", Some("")),
        ];
        let msg = correlation_warning(&agents).expect("should warn");
        assert!(msg.contains("the CLI's default"), "{msg}");
    }

    #[test]
    fn a_padded_model_still_warns() {
        let agents = vec![
            named("a", "/usr/local/bin/claude", Some("fable")),
            named("b", "/usr/local/bin/claude", Some(" fable ")),
        ];
        assert!(correlation_warning(&agents).is_some());
    }

    #[test]
    fn an_empty_model_against_a_named_one_does_not_warn() {
        let agents = vec![
            named("a", "/usr/local/bin/claude", Some("")),
            named("b", "/usr/local/bin/claude", Some("fable")),
        ];
        assert!(correlation_warning(&agents).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_binary_warns_and_names_both_paths() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("spar-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("claude");
        let link = dir.join("claude-alias");
        std::fs::write(&real, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let agents = vec![
            named("alpha", real.to_str().unwrap(), Some("fable")),
            named("beta", link.to_str().unwrap(), Some("fable")),
        ];
        let msg = correlation_warning(&agents).expect("should warn");
        assert!(msg.contains(real.to_str().unwrap()), "{msg}");
        assert!(msg.contains(link.to_str().unwrap()), "{msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn two_distinct_real_binaries_stay_quiet() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("spar-distinct-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut paths = Vec::new();
        for name in ["claude", "codex"] {
            let path = dir.join(name);
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            paths.push(path);
        }
        let agents = vec![
            named("a", paths[0].to_str().unwrap(), Some("fable")),
            named("b", paths[1].to_str().unwrap(), Some("fable")),
        ];
        assert!(correlation_warning(&agents).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `name` linked to `target` in a fresh directory, as an installer leaves
    /// it, and an agent whose command names it.
    #[cfg(unix)]
    fn linked_cli(tag: &str, name: &str, target: &str) -> (PathBuf, Agent) {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("spar-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join(target);
        std::fs::write(&real, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = dir.join(name);
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let mut spec = spec(vec![one(name)]);
        spec.name = "codex-fallback".into();
        (dir, Agent::with_bin(spec, link))
    }

    /// `cursor-agent update --channel grok` leaves cursor-agent pointing at
    /// Grok Build, and nothing on spar's side would say so.
    #[cfg(unix)]
    #[test]
    fn a_cursor_agent_that_now_runs_grok_build_is_named() {
        let (dir, agent) = linked_cli("switched", "cursor-agent", "agent-host-2.0.7-macos-aarch64");
        let msg = switched_cli_warning(&agent).expect("should warn");
        assert!(msg.contains("codex-fallback"), "{msg}");
        assert!(msg.contains("agent-host-2.0.7-macos-aarch64"), "{msg}");
        assert!(msg.contains("preset = \"grok\""), "{msg}");
        assert!(msg.contains("--channel cursor"), "{msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The legacy Cursor CLI ends at a script named for itself.
    #[cfg(unix)]
    #[test]
    fn the_legacy_cursor_cli_stays_quiet() {
        let (dir, agent) = linked_cli("legacy", "cursor-agent", "cursor-agent-script");
        assert!(switched_cli_warning(&agent).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The grok preset reaching Grok Build is the point of it, not a switch.
    #[cfg(unix)]
    #[test]
    fn grok_reaching_grok_build_stays_quiet() {
        let (dir, agent) = linked_cli("native", "grok", "agent-host-2.0.7-macos-aarch64");
        assert!(switched_cli_warning(&agent).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_style_rules_ask_for_brevity_and_no_attribution() {
        let lower = STYLE_RULES.to_lowercase();
        assert!(lower.contains("brief"));
        assert!(lower.contains("co-authored-by"));
        assert!(lower.contains("em-dash"));
    }

    /// Brevity was measured in sentences, and "one sentence beats one paragraph"
    /// is what a model satisfies by joining three facts with commas. A summary
    /// came back as a changelog line the reader had to decipher, which is
    /// shorter and worse.
    #[test]
    fn brevity_is_about_facts_per_sentence_not_sentence_count() {
        let lower = STYLE_RULES.to_lowercase();
        assert!(lower.contains("saying fewer things"), "{STYLE_RULES}");
        assert!(
            !lower.contains("one sentence beats one paragraph"),
            "the rule that produced the density is still there"
        );
    }

    /// The rules were scoped to what spar posts, so nothing had ever asked an
    /// agent for anything about the comments it writes in the code. A three
    /// line change came back under eight lines of comment, most of it the
    /// debugging story rather than the reason.
    #[test]
    fn the_style_rules_reach_the_code_and_not_only_what_is_posted() {
        let lower = STYLE_RULES.to_lowercase();
        assert!(lower.contains("comments in code you write"), "not in scope");
        assert!(
            lower.contains("comment code for the reason"),
            "no rule for it"
        );
    }

    #[test]
    fn the_deadline_names_the_moment_and_how_long_the_call_has() {
        // 2026-10-25 01:44:33 UTC.
        let rule = deadline_rule(3600, 1_792_892_673);
        assert!(rule.contains("stopped at 2026-10-25 02:44 UTC"), "{rule}");
        assert!(rule.contains("60m00s after it started"), "{rule}");
        assert!(rule.contains("tests that cover the change"), "{rule}");
        assert!(!rule.contains(['\u{2013}', '\u{2014}']), "{rule}");
    }

    /// The deadline is the timeout of whichever agent answers, so a fallback
    /// with a shorter one is told its own.
    #[test]
    fn the_deadline_reaches_the_cli_whichever_way_it_takes_the_system_text() {
        let echo = |what: &str, via: SystemVia, timeout: u64| {
            let mut spec = spec(vec![
                one("sh"),
                one("-c"),
                one("printf %s \"$1\""),
                one("sh"),
                one(what),
            ]);
            spec.system_via = via;
            spec.timeout = timeout;
            Agent::with_bin(spec, "/bin/sh")
                .ask("the prompt", Path::new("."), &Effort::default())
                .unwrap()
        };

        let prompted = echo("{prompt}", SystemVia::Prompt, 60);
        assert!(prompted.starts_with("Style rules"), "{prompted}");
        assert!(prompted.contains("60s after it started"), "{prompted}");
        assert!(prompted.ends_with("the prompt"), "{prompted}");

        let placed = echo("{system}", SystemVia::Placeholder, 1800);
        assert!(placed.starts_with("Style rules"), "{placed}");
        assert!(placed.contains("30m00s after it started"), "{placed}");
    }

    // -- a failure said in the agent's own terms ---------------------------

    /// The event stream from the run that prompted this: a wall of file
    /// contents a tool call returned, with the reason as the last two lines.
    fn refusal_stream() -> String {
        let noise = "{\"type\":\"item.completed\",\"item\":{\"id\":\"i\",\"type\":\"command_execution\",\"output\":\"".to_string()
            + &"const x = 1;\\n".repeat(200)
            + "\"}}";
        [
            noise.as_str(),
            r#"{"type":"error","message":"This content was flagged for possible cybersecurity risk."}"#,
            r#"{"type":"error","message":"This content was flagged for possible cybersecurity risk."}"#,
            r#"{"type":"turn.failed","error":{"message":"This content was flagged for possible cybersecurity risk."}}"#,
        ]
        .join("\n")
    }

    fn jsonl_agent(name: &str) -> Agent {
        let mut spec = spec(vec![one("codex")]);
        spec.name = name.into();
        spec.output = OutputMode::Jsonl;
        spec.message_path = Some("item.text".into());
        Agent::with_bin(spec, "/fake/codex")
    }

    fn failed(stdout: &str, stderr: &str) -> proc::Output {
        proc::Output {
            stdout: stdout.to_string(),
            stdout_bytes: stdout.as_bytes().to_vec(),
            stderr: stderr.to_string(),
            code: 1,
        }
    }

    /// The reason a CLI gives is a field inside the event, not the event.
    /// Printing the object around it is what buried it.
    #[test]
    fn a_jsonl_failure_reports_the_reason_and_not_the_stream() {
        let agent = jsonl_agent("codex");
        let err = agent.call_failure(&["codex".to_string()], &failed(&refusal_stream(), ""));
        let text = err.message();
        assert!(
            text.contains("flagged for possible cybersecurity risk"),
            "{text}"
        );
        assert!(
            !text.contains("const x = 1;"),
            "the stream leaked in:\n{text}"
        );
        assert!(text.len() < 400, "still {} characters:\n{text}", text.len());
    }

    /// One refusal reported as two errors and a turn.failed is one reason.
    #[test]
    fn the_same_reason_reported_three_times_is_said_once() {
        let agent = jsonl_agent("codex");
        let err = agent.call_failure(&["codex".to_string()], &failed(&refusal_stream(), ""));
        assert_eq!(
            1,
            err.message().matches("flagged for possible").count(),
            "{}",
            err.message()
        );
    }

    /// stderr is where one CLI reports the condition behind the refusal, and it
    /// is short, so it survives whatever stdout turns out to hold.
    #[test]
    fn stderr_is_kept_because_it_is_where_the_other_half_arrives() {
        let agent = jsonl_agent("codex");
        let err = agent.call_failure(
            &["codex".to_string()],
            &failed(
                &refusal_stream(),
                "ERROR router: agent thread limit reached",
            ),
        );
        assert!(
            err.message().contains("agent thread limit reached"),
            "{}",
            err.message()
        );
    }

    /// A CLI that dies without emitting an error event leaves nothing else to
    /// go on, so the raw dump is still what happens.
    #[test]
    fn a_stream_with_no_error_event_falls_back_to_the_raw_output() {
        let agent = jsonl_agent("codex");
        let err = agent.call_failure(
            &["codex".to_string()],
            &failed("{\"type\":\"system\"}", "segmentation fault"),
        );
        assert!(
            err.message().contains("segmentation fault"),
            "{}",
            err.message()
        );
        assert!(
            err.message().starts_with("command failed"),
            "{}",
            err.message()
        );
    }

    /// A text agent has no events to read, so nothing changes for it.
    #[test]
    fn a_text_agent_is_reported_exactly_as_before() {
        let agent = agent(vec![one("mytool")]);
        let err = agent.call_failure(&["mytool".to_string()], &failed("some prose", "boom"));
        assert!(
            err.message().starts_with("command failed"),
            "{}",
            err.message()
        );
        assert!(err.message().contains("some prose"), "{}", err.message());
    }

    /// Whatever the shape, it is still the CLI failing rather than answering
    /// badly, so it still goes straight to the stand in.
    #[test]
    fn a_reworded_failure_is_still_a_failed_call() {
        let agent = jsonl_agent("codex");
        let err = agent.call_failure(&["codex".to_string()], &failed(&refusal_stream(), ""));
        assert_eq!(ErrorKind::CallFailed, err.kind());
    }

    // -- this run's own instructions --------------------------------------

    #[test]
    fn a_request_carries_the_instructions_after_the_task() {
        let agent = Agent::with_bin(shell("a", "true"), "/bin/sh")
            .with_instructions("Do not wait for CI. Pick it up next pass.");
        let asked = agent.instructed("Review the changes on this branch.");
        assert!(
            asked.starts_with("Review the changes on this branch."),
            "{asked}"
        );
        assert!(asked.contains("Do not wait for CI"), "{asked}");
    }

    /// A person adding an instruction should not be able to talk an agent out
    /// of the schema it was asked for, so where the instruction came from is
    /// said rather than left to read as part of the request.
    #[test]
    fn the_instructions_arrive_subordinate_to_the_request() {
        let agent = Agent::with_bin(shell("a", "true"), "/bin/sh").with_instructions("Be quick.");
        let asked = agent.instructed("Do the work.").to_lowercase();
        assert!(
            asked.contains("from the person who started this run"),
            "{asked}"
        );
        assert!(asked.contains("not the shape of your answer"), "{asked}");
    }

    #[test]
    fn nothing_is_added_when_there_are_none() {
        let agent = Agent::with_bin(shell("a", "true"), "/bin/sh");
        assert_eq!("Do the work.", agent.instructed("Do the work."));
        // Whitespace is not an instruction.
        let blank = Agent::with_bin(shell("b", "true"), "/bin/sh").with_instructions("   \n  ");
        assert_eq!("Do the work.", blank.instructed("Do the work."));
    }

    /// The stand in answers in this agent's place, so a run told not to wait on
    /// something must not start waiting the moment the primary hands over.
    #[test]
    fn the_stand_in_carries_them_too() {
        let agent = with_fallback(shell("primary", "true"), shell("backup", "true"))
            .with_instructions("Do not wait for CI.");
        let backup = agent.fallback().expect("a stand in");
        assert!(backup
            .instructed("Do the work.")
            .contains("Do not wait for CI."));
    }

    // -- fallback --------------------------------------------------------

    /// An agent whose command is a literal shell line, so a test can make the
    /// call succeed or fail on purpose.
    fn shell(name: &str, line: &str) -> AgentSpec {
        let mut spec = spec(vec![one("sh"), one("-c"), one(line)]);
        spec.name = name.into();
        spec
    }

    fn with_fallback(mut primary: AgentSpec, backup: AgentSpec) -> Agent {
        primary.fallback = Some(Box::new(backup));
        Agent::with_bin(primary, "/bin/sh")
    }

    fn git_at(cwd: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn committed_repo(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spar-agent-{name}-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        git_at(&dir, &["init", "-q", "-b", "main"]);
        git_at(&dir, &["config", "user.email", "spar@example.invalid"]);
        git_at(&dir, &["config", "user.name", "spar test"]);
        git_at(&dir, &["config", "commit.gpgsign", "false"]);
        std::fs::write(dir.join("README.md"), "seed\n").unwrap();
        git_at(&dir, &["add", "README.md"]);
        git_at(&dir, &["commit", "-q", "-m", "seed"]);
        dir
    }

    fn linked_worktree(name: &str) -> (PathBuf, PathBuf, PathBuf, Vec<u8>) {
        let root = std::env::temp_dir().join(format!(
            "spar-agent-{name}-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let _ = std::fs::remove_dir_all(&root);
        let main = root.join("main");
        std::fs::create_dir_all(&main).unwrap();
        git_at(&main, &["init", "-q", "-b", "main"]);
        git_at(&main, &["config", "user.email", "spar@example.invalid"]);
        git_at(&main, &["config", "user.name", "spar test"]);
        git_at(&main, &["config", "commit.gpgsign", "false"]);
        std::fs::write(main.join("README.md"), "seed\n").unwrap();
        git_at(&main, &["add", "README.md"]);
        git_at(&main, &["commit", "-q", "-m", "seed"]);
        let linked = root.join("linked");
        git_at(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "issue-test",
                linked.to_str().unwrap(),
            ],
        );
        let marker = std::fs::read(linked.join(".git")).unwrap();
        (root, main, linked, marker)
    }

    // -- {git_dir} -------------------------------------------------------

    #[test]
    fn git_dir_is_the_main_checkouts_git_directory_only_from_a_linked_worktree() {
        let (root, main, linked, _) = linked_worktree("git-dir-outside");
        let expected = std::fs::canonicalize(main.join(".git")).unwrap();
        assert_eq!(
            Some(expected.display().to_string()),
            git_dir_outside(&linked)
        );
        assert_eq!(
            None,
            git_dir_outside(&main),
            "already inside the main checkout"
        );
        assert_eq!(None, git_dir_outside(&root), "not a repository");
        let _ = std::fs::remove_dir_all(root);
    }

    /// The preset writes it into a JSON string, so a path that would need
    /// escaping there is left out rather than passed broken.
    #[test]
    fn a_git_dir_that_would_need_escaping_is_left_unset() {
        let (root, _, linked, _) = linked_worktree("git-dir-\"quoted\"");
        assert_eq!(None, git_dir_outside(&linked));
        let _ = std::fs::remove_dir_all(root);
    }

    /// Filled by the call itself, from the directory the call runs in.
    #[test]
    fn a_call_from_a_linked_worktree_is_given_the_git_dir() {
        let (root, main, linked, _) = linked_worktree("git-dir-call");
        let mut spec = spec(vec![
            one("sh"),
            one("-c"),
            one("printf 'dir=%s' \"$1\""),
            one("sh"),
            group(&["{git_dir}"]),
        ]);
        spec.name = "echo".into();
        let agent = Agent::with_bin(spec, "/bin/sh");
        let expected = std::fs::canonicalize(main.join(".git")).unwrap();
        assert_eq!(
            format!("dir={}", expected.display()),
            agent.ask("hi", &linked, &Effort::default()).unwrap()
        );
        assert_eq!("dir=", agent.ask("hi", &main, &Effort::default()).unwrap());
        let _ = std::fs::remove_dir_all(root);
    }

    /// The shipped preset grants the git directory read only, and only when
    /// there is one to grant.
    #[test]
    fn the_antigravity_preset_grants_a_linked_worktrees_git_dir_read_only() {
        let raw = crate::config::load_preset("gemini-agy").unwrap();
        let table = raw.as_table().cloned().unwrap();
        let mut spec: AgentSpec = toml::Value::Table(table).try_into().unwrap();
        spec.name = "gemini-agy".into();
        let agent = Agent::with_bin(spec, "/b/agy");
        let with = Placeholders {
            prompt: Some("p".into()),
            git_dir: Some("/r/.git".into()),
            ..Default::default()
        };
        let argv = agent.render(&with).unwrap();
        let at = argv
            .iter()
            .position(|a| a == "--settings")
            .expect("--settings");
        let settings: Value = serde_json::from_str(&argv[at + 1]).unwrap();
        assert_eq!(
            serde_json::json!({"permissions": {"allow": ["read_file(/r/.git)"]}}),
            settings
        );
        assert!(!argv.iter().any(|a| a == "--add-dir"), "writable: {argv:?}");
        let without = Placeholders {
            prompt: Some("p".into()),
            ..Default::default()
        };
        let argv = agent.render(&without).unwrap();
        assert!(!argv.iter().any(|a| a == "--settings"), "{argv:?}");
    }

    #[test]
    fn a_failed_call_is_answered_by_the_fallback() {
        let agent = with_fallback(
            shell("primary", "echo refused >&2; exit 1"),
            shell("backup", "echo stood in"),
        );
        let answer = agent
            .ask("hi", Path::new("."), &Effort::default())
            .expect("fallback");
        assert_eq!("stood in", answer);
    }

    #[test]
    fn a_failed_edit_with_files_left_does_not_run_the_fallback() {
        let dir = committed_repo("dirty-edit-recovery");

        let agent = with_fallback(
            shell(
                "primary",
                "printf 'recover me\\n' > README.md; printf refused >&2; exit 1",
            ),
            shell("backup", "printf 'fallback ran\\n' > fallback.txt"),
        );
        let err = agent
            .edit("change it", &dir, &Effort::default())
            .unwrap_err();

        assert!(err.message().contains("refused"), "{err}");
        assert_eq!(
            1,
            err.message()
                .matches("The call changed the worktree before it failed")
                .count(),
            "{err}"
        );
        assert_eq!(
            "recover me\n",
            std::fs::read_to_string(dir.join("README.md")).unwrap()
        );
        assert!(!dir.join("fallback.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_edit_with_a_new_ignored_file_does_not_run_the_fallback() {
        let dir = committed_repo("ignored-edit-recovery");
        std::fs::write(dir.join(".gitignore"), "ignored.txt\n").unwrap();
        git_at(&dir, &["add", ".gitignore"]);
        git_at(&dir, &["commit", "-q", "-m", "ignore fixture"]);
        let agent = with_fallback(
            shell(
                "primary",
                "printf 'recover me\n' > ignored.txt; printf refused >&2; exit 1",
            ),
            shell("backup", "printf 'fallback ran\n' > fallback.txt"),
        );

        let err = agent
            .edit("change it", &dir, &Effort::default())
            .unwrap_err();

        assert!(err.message().contains("refused"), "{err}");
        assert_eq!(
            "recover me\n",
            std::fs::read_to_string(dir.join("ignored.txt")).unwrap()
        );
        assert!(!dir.join("fallback.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_edit_that_overwrites_an_ignored_file_does_not_run_the_fallback() {
        let dir = committed_repo("changed-ignored-edit-recovery");
        std::fs::write(dir.join(".gitignore"), "ignored.txt\n").unwrap();
        git_at(&dir, &["add", ".gitignore"]);
        git_at(&dir, &["commit", "-q", "-m", "ignore fixture"]);
        std::fs::write(dir.join("ignored.txt"), "before\n").unwrap();
        let agent = with_fallback(
            shell(
                "primary",
                "printf 'after!\\n' > ignored.txt; printf refused >&2; exit 1",
            ),
            shell("backup", "printf 'fallback ran\n' > fallback.txt"),
        );

        let err = agent
            .edit("change it", &dir, &Effort::default())
            .unwrap_err();

        assert!(err.message().contains("refused"), "{err}");
        assert_eq!(
            "after!\n",
            std::fs::read_to_string(dir.join("ignored.txt")).unwrap()
        );
        assert!(!dir.join("fallback.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_edit_with_a_commit_does_not_run_the_fallback() {
        let dir = committed_repo("committed-edit-recovery");
        let agent = with_fallback(
            shell(
                "primary",
                "printf 'recover me\n' > README.md; git add README.md; \
                 git commit -q -m preserved; printf refused >&2; exit 1",
            ),
            shell("backup", "printf 'fallback ran\n' > fallback.txt"),
        );

        let err = agent
            .edit("change it", &dir, &Effort::default())
            .unwrap_err();

        assert!(err.message().contains("refused"), "{err}");
        assert_eq!("preserved", git_at(&dir, &["log", "-1", "--pretty=%s"]));
        assert_eq!(
            "recover me\n",
            std::fs::read_to_string(dir.join("README.md")).unwrap()
        );
        assert!(!dir.join("fallback.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_committed_edit_with_malformed_json_is_not_retried_or_handed_over() {
        let dir = committed_repo("committed-malformed-edit");
        let agent = with_fallback(
            shell(
                "primary",
                "printf 'once\n' >> attempts.txt; printf 'recover me\n' > README.md; \
                 git add -A; git commit -q -m preserved; printf 'not json\n'",
            ),
            shell(
                "backup",
                "printf 'fallback ran\n' > fallback.txt; printf '{}\n'",
            ),
        );

        let err = agent
            .edit_json::<Value>(
                "change it",
                &serde_json::json!({"type": "object"}),
                &dir,
                &Effort::default(),
            )
            .unwrap_err();

        assert!(err.message().contains("JSON"), "{err}");
        assert_eq!("preserved", git_at(&dir, &["log", "-1", "--pretty=%s"]));
        assert_eq!(
            1,
            std::fs::read_to_string(dir.join("attempts.txt"))
                .unwrap()
                .lines()
                .count()
        );
        assert!(!dir.join("fallback.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_edit_recovery_probe_does_not_retry_or_run_the_fallback() {
        let dir = committed_repo("failed-edit-probe");
        let agent = with_fallback(
            shell(
                "primary",
                "printf 'once\n' >> attempts.txt; mv .git .git-away; printf 'not json\n'",
            ),
            shell(
                "backup",
                "printf 'fallback ran\n' > fallback.txt; printf '{}\n'",
            ),
        );

        let err = agent
            .edit_json::<Value>(
                "change it",
                &serde_json::json!({"type": "object"}),
                &dir,
                &Effort::default(),
            )
            .unwrap_err();

        std::fs::rename(dir.join(".git-away"), dir.join(".git")).unwrap();
        assert_eq!(ErrorKind::UncertainWrite, err.kind());
        assert!(err.message().contains("JSON"), "{err}");
        assert_eq!(
            1,
            std::fs::read_to_string(dir.join("attempts.txt"))
                .unwrap()
                .lines()
                .count()
        );
        assert!(!dir.join("fallback.txt").exists());
        assert!(dir.join(".git").is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_linked_worktree_git_marker_is_restored_after_an_edit() {
        let (root, main, linked, marker) = linked_worktree("changed-git-marker");
        let agent = Agent::with_bin(
            shell(
                "editor",
                "printf 'gitdir: /tmp/not-the-repo\\n' > .git; echo done",
            ),
            "/bin/sh",
        );

        let err = agent
            .edit("change it", &linked, &Effort::default())
            .unwrap_err();

        assert_eq!(ErrorKind::UncertainWrite, err.kind());
        assert!(err.message().contains("Git marker"), "{err}");
        assert_eq!(marker, std::fs::read(linked.join(".git")).unwrap());
        assert_eq!(
            b"gitdir: /tmp/not-the-repo\n",
            std::fs::read(linked.join(GIT_MARKER_RECOVERY))
                .unwrap()
                .as_slice()
        );
        git_at(
            &main,
            &["worktree", "remove", "--force", linked.to_str().unwrap()],
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_read_call_also_restores_a_linked_worktree_git_marker() {
        let (root, main, linked, marker) = linked_worktree("read-call-git-marker");
        let agent = with_fallback(
            shell(
                "reader",
                "printf 'gitdir: /tmp/not-the-repo\n' > .git; echo done",
            ),
            shell("backup", "printf 'fallback ran\n' > fallback.txt"),
        );

        let err = agent
            .ask("read it", &linked, &Effort::default())
            .unwrap_err();

        assert_eq!(ErrorKind::UncertainWrite, err.kind());
        assert_eq!(marker, std::fs::read(linked.join(".git")).unwrap());
        assert!(!linked.join("fallback.txt").exists());
        git_at(
            &main,
            &["worktree", "remove", "--force", linked.to_str().unwrap()],
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_successful_read_that_writes_is_discarded() {
        let dir = committed_repo("successful-read-write");
        let agent = Agent::with_bin(
            shell("reader", "printf 'recover me\n' > README.md; echo reviewed"),
            "/bin/sh",
        );

        let err = agent.ask("read it", &dir, &Effort::default()).unwrap_err();

        assert_eq!(ErrorKind::UncertainWrite, err.kind());
        assert!(err.message().contains("read-only call"), "{err}");
        assert_eq!(
            "recover me\n",
            std::fs::read_to_string(dir.join("README.md")).unwrap()
        );
        assert!(std::fs::read_dir(&dir).unwrap().flatten().any(|entry| entry
            .file_name()
            .to_string_lossy()
            .starts_with(".spar-recovery-needed-")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn marked(dir: &Path) -> bool {
        std::fs::read_dir(dir).unwrap().flatten().any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".spar-recovery-needed-")
        })
    }

    /// Two reviewers read one checkout at once, and a repro test only one of
    /// them made ended the call of the other. Beside another call, a new file
    /// is left to whoever checks the checkout once both are done.
    #[test]
    fn a_read_alongside_another_is_not_judged_on_a_new_file() {
        let (root, main, linked, _marker) = linked_worktree("alongside-new-file");
        let agent = Agent::with_bin(
            shell("reader", "printf 'repro\\n' > zz-repro.test.txt; echo '{}'"),
            "/bin/sh",
        );
        let schema = serde_json::json!({"type": "object"});

        let answer: Value = agent
            .ask_json_alongside("read it", &schema, &linked, &Effort::default())
            .expect("the answer stands");

        assert!(answer.is_object());
        assert!(!marked(&linked));
        assert_eq!(
            "repro\n",
            std::fs::read_to_string(linked.join("zz-repro.test.txt")).unwrap()
        );

        // Alone in the checkout, the same call still answers for it.
        std::fs::remove_file(linked.join("zz-repro.test.txt")).unwrap();
        let err = agent
            .ask_json::<Value>("read it", &schema, &linked, &Effort::default())
            .unwrap_err();
        assert_eq!(ErrorKind::UncertainWrite, err.kind());
        assert!(err.message().contains("zz-repro.test.txt"), "{err}");

        git_at(
            &main,
            &["worktree", "remove", "--force", linked.to_str().unwrap()],
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Only a new file is left to the caller. Rewriting what was already there,
    /// tracked or not, is still the call's to answer for.
    #[test]
    fn a_read_alongside_another_still_answers_for_what_was_there() {
        let (root, main, linked, _marker) = linked_worktree("alongside-existing");
        std::fs::write(linked.join("notes.txt"), "before\n").unwrap();
        let schema = serde_json::json!({"type": "object"});

        for (line, path) in [
            ("printf 'rewritten\\n' > README.md; echo '{}'", "README.md"),
            ("printf 'after\\n' > notes.txt; echo '{}'", "notes.txt"),
        ] {
            let agent = Agent::with_bin(shell("reader", line), "/bin/sh");

            let err = agent
                .ask_json_alongside::<Value>("read it", &schema, &linked, &Effort::default())
                .unwrap_err();

            assert_eq!(ErrorKind::UncertainWrite, err.kind());
            assert!(err.message().contains(path), "{err}");
            git_at(&linked, &["checkout", "--", "README.md"]);
            for entry in std::fs::read_dir(&linked).unwrap().flatten() {
                if entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".spar-recovery-needed-")
                {
                    std::fs::remove_file(entry.path()).unwrap();
                }
            }
        }

        git_at(
            &main,
            &["worktree", "remove", "--force", linked.to_str().unwrap()],
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A repository whose `main` is one fast forward behind `advanced`, so a
    /// merge inside it moves HEAD and rewrites tracked files without dirtying
    /// anything, which is what a person pulling beside a run looks like.
    fn behind_repo(name: &str) -> PathBuf {
        let dir = committed_repo(name);
        git_at(&dir, &["checkout", "-q", "-b", "advanced"]);
        std::fs::write(dir.join("README.md"), "moved on\n").unwrap();
        std::fs::write(dir.join("CHANGELOG.md"), "new file\n").unwrap();
        git_at(&dir, &["add", "README.md", "CHANGELOG.md"]);
        git_at(&dir, &["commit", "-q", "-m", "advance"]);
        git_at(&dir, &["checkout", "-q", "main"]);
        dir
    }

    #[test]
    fn a_read_survives_the_branch_moving_under_it() {
        let dir = behind_repo("read-branch-moved");
        let agent = Agent::with_bin(
            shell("reader", "git merge -q --ff-only advanced; echo reviewed"),
            "/bin/sh",
        );

        let answer = agent.ask("read it", &dir, &Effort::default()).unwrap();

        assert_eq!("reviewed", answer.trim());
        assert_eq!(
            "moved on\n",
            std::fs::read_to_string(dir.join("README.md")).unwrap()
        );
        assert!(
            !std::fs::read_dir(&dir).unwrap().flatten().any(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with(".spar-recovery-needed-"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_read_that_writes_while_the_branch_moves_is_still_discarded() {
        let dir = behind_repo("read-branch-moved-and-written");
        let agent = Agent::with_bin(
            shell(
                "reader",
                "git merge -q --ff-only advanced; printf 'and mine\n' >> README.md; echo reviewed",
            ),
            "/bin/sh",
        );

        let err = agent.ask("read it", &dir, &Effort::default()).unwrap_err();

        assert_eq!(ErrorKind::UncertainWrite, err.kind());
        assert!(err.message().contains("read-only call"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_read_in_a_linked_worktree_still_answers_for_a_moved_head() {
        let (root, main, linked, _) = linked_worktree("read-worktree-commit");
        let agent = Agent::with_bin(
            shell(
                "reader",
                "printf 'mine\n' > README.md; git add -A; git commit -q -m mine; echo reviewed",
            ),
            "/bin/sh",
        );

        let err = agent
            .ask("read it", &linked, &Effort::default())
            .unwrap_err();

        assert_eq!(ErrorKind::UncertainWrite, err.kind());
        assert!(err.message().contains("read-only call"), "{err}");
        git_at(
            &main,
            &["worktree", "remove", "--force", linked.to_str().unwrap()],
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A repository that ignores build output, with one build already in it.
    fn built_repo(name: &str) -> PathBuf {
        let dir = committed_repo(name);
        std::fs::write(dir.join(".gitignore"), "dist/\nlocal.env\n").unwrap();
        git_at(&dir, &["add", ".gitignore"]);
        git_at(&dir, &["commit", "-q", "-m", "ignore build output"]);
        std::fs::create_dir_all(dir.join("dist")).unwrap();
        std::fs::write(dir.join("dist/index.js"), "first build\n").unwrap();
        dir
    }

    #[test]
    fn a_read_that_only_rebuilds_generated_output_keeps_its_answer() {
        let dir = built_repo("successful-read-build");
        let agent = Agent::with_bin(
            shell(
                "reader",
                "printf 'second build\n' > dist/index.js; printf 'more\n' > dist/extra.js; \
                 echo reviewed",
            ),
            "/bin/sh",
        );

        let answer = agent
            .ask("read it", &dir, &Effort::default())
            .expect("answer kept");

        assert_eq!("reviewed", answer.trim());
        assert_eq!(
            "second build\n",
            std::fs::read_to_string(dir.join("dist/index.js")).unwrap()
        );
        assert!(
            !std::fs::read_dir(&dir).unwrap().flatten().any(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with(".spar-recovery-needed-"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The list of build directories was always a guess. This is the case that
    /// proved it: a generator writing a lockfile beside its own manifest, which
    /// the project ignores and no directory name catches.
    #[test]
    fn a_read_that_writes_a_new_ignored_file_elsewhere_keeps_its_answer() {
        let dir = built_repo("successful-read-ignored");
        let agent = Agent::with_bin(
            shell(
                "reader",
                "printf 'second build\n' > dist/index.js; printf 'TOKEN=x\n' > local.env; \
                 echo reviewed",
            ),
            "/bin/sh",
        );

        let answer = agent
            .ask("read it", &dir, &Effort::default())
            .expect("answer kept");

        assert_eq!("reviewed", answer.trim());
        assert_eq!(
            "TOKEN=x\n",
            std::fs::read_to_string(dir.join("local.env")).unwrap()
        );
        assert!(
            !std::fs::read_dir(&dir).unwrap().flatten().any(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with(".spar-recovery-needed-"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_read_that_rewrites_an_existing_ignored_file_elsewhere_is_kept() {
        let dir = built_repo("successful-read-existing-ignored");
        std::fs::write(dir.join("local.env"), "TOKEN=before\n").unwrap();
        let agent = Agent::with_bin(
            shell(
                "reader",
                "printf 'TOKEN=after\n' > local.env; echo reviewed",
            ),
            "/bin/sh",
        );

        let answer = agent
            .ask("read it", &dir, &Effort::default())
            .expect("answer kept");

        assert_eq!("reviewed", answer.trim());
        assert_eq!(
            "TOKEN=after\n",
            std::fs::read_to_string(dir.join("local.env")).unwrap()
        );
        assert!(
            !std::fs::read_dir(&dir).unwrap().flatten().any(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with(".spar-recovery-needed-"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_read_that_deletes_an_existing_ignored_file_is_kept() {
        let dir = built_repo("successful-read-deleted-ignored");
        std::fs::write(dir.join("local.env"), "TOKEN=before\n").unwrap();
        let agent = Agent::with_bin(shell("reader", "rm local.env; echo reviewed"), "/bin/sh");

        let answer = agent
            .ask("read it", &dir, &Effort::default())
            .expect("answer kept");

        assert_eq!("reviewed", answer.trim());
        assert!(!dir.join("local.env").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_read_that_rewrites_an_existing_ordinary_untracked_file_is_discarded() {
        let dir = built_repo("successful-read-existing-ordinary");
        std::fs::write(dir.join("notes.md"), "before\n").unwrap();
        let agent = Agent::with_bin(
            shell("reader", "printf 'after\n' > notes.md; echo reviewed"),
            "/bin/sh",
        );

        let err = agent.ask("read it", &dir, &Effort::default()).unwrap_err();

        assert_eq!(ErrorKind::UncertainWrite, err.kind());
        assert!(err.message().contains("read-only call"), "{err}");
        assert!(err.message().contains("notes.md"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_read_that_writes_under_spars_own_state_is_not_a_change() {
        let dir = built_repo("successful-read-spar-state");
        let agent = Agent::with_bin(
            shell(
                "reader",
                "mkdir -p .spar/state; printf '[]' > .spar/state/spend.json; echo reviewed",
            ),
            "/bin/sh",
        );

        let answer = agent
            .ask("read it", &dir, &Effort::default())
            .expect("answer kept");

        assert_eq!("reviewed", answer.trim());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_read_that_changes_a_tracked_file_is_still_discarded() {
        let dir = built_repo("successful-read-tracked");
        let agent = Agent::with_bin(
            shell(
                "reader",
                "printf 'second build\n' > dist/index.js; printf 'recover me\n' > README.md; \
                 echo reviewed",
            ),
            "/bin/sh",
        );

        let err = agent.ask("read it", &dir, &Effort::default()).unwrap_err();

        assert_eq!(ErrorKind::UncertainWrite, err.kind());
        assert!(err.message().contains("read-only call"), "{err}");
        assert!(err.message().contains("README.md"), "{err}");
        assert_eq!(
            "recover me\n",
            std::fs::read_to_string(dir.join("README.md")).unwrap()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_successful_edit_cannot_replace_the_git_directory() {
        let dir = committed_repo("replaced-git-directory");
        let agent = Agent::with_bin(
            shell("editor", "mv .git .git-original; mkdir .git; echo done"),
            "/bin/sh",
        );

        let err = agent
            .edit("change it", &dir, &Effort::default())
            .unwrap_err();

        assert_eq!(ErrorKind::UncertainWrite, err.kind());
        assert!(err.message().contains("Git entry"), "{err}");
        assert!(dir.join(".git-original").is_dir());
        std::fs::remove_dir(dir.join(".git")).unwrap();
        std::fs::rename(dir.join(".git-original"), dir.join(".git")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_deleted_linked_worktree_git_marker_is_restored_without_a_fallback() {
        let (root, main, linked, marker) = linked_worktree("deleted-git-marker");
        let agent = with_fallback(
            shell("editor", "rm .git; echo done"),
            shell("backup", "printf 'fallback ran\n' > fallback.txt"),
        );

        let err = agent
            .edit("change it", &linked, &Effort::default())
            .unwrap_err();

        assert_eq!(ErrorKind::UncertainWrite, err.kind());
        assert!(err.message().contains("deleted"), "{err}");
        assert_eq!(marker, std::fs::read(linked.join(".git")).unwrap());
        assert!(!linked.join(GIT_MARKER_RECOVERY).exists());
        assert!(!linked.join("fallback.txt").exists());
        git_at(
            &main,
            &["worktree", "remove", "--force", linked.to_str().unwrap()],
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_occupied_marker_recovery_path_keeps_the_changed_marker() {
        let (root, main, linked, marker) = linked_worktree("occupied-marker-recovery");
        let agent = with_fallback(
            shell(
                "editor",
                "mkdir .spar-edited-git-marker; \
                 printf 'gitdir: /tmp/not-the-repo\n' > .git; echo done",
            ),
            shell("backup", "printf 'fallback ran\n' > fallback.txt"),
        );

        let err = agent
            .edit("change it", &linked, &Effort::default())
            .unwrap_err();

        assert_eq!(ErrorKind::UncertainWrite, err.kind());
        assert!(err.message().contains("already exists"), "{err}");
        assert_eq!(
            b"gitdir: /tmp/not-the-repo\n",
            std::fs::read(linked.join(".git")).unwrap().as_slice()
        );
        assert!(linked.join(GIT_MARKER_RECOVERY).is_dir());
        assert!(!linked.join("fallback.txt").exists());
        std::fs::write(linked.join(".git"), marker).unwrap();
        git_at(
            &main,
            &["worktree", "remove", "--force", linked.to_str().unwrap()],
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn without_a_fallback_the_original_error_is_what_surfaces() {
        let agent = Agent::with_bin(shell("primary", "echo refused >&2; exit 1"), "/bin/sh");
        let err = agent
            .ask("hi", Path::new("."), &Effort::default())
            .expect_err("no backup");
        assert!(err.message().contains("refused"), "{err}");
    }

    /// The reason the run stopped is the primary's, not the backup's, so it
    /// leads. A backup that is simply not installed explains nothing.
    #[test]
    fn both_failing_reports_the_primary_first() {
        let agent = with_fallback(
            shell("primary", "echo policy refusal >&2; exit 1"),
            shell("backup", "echo out of quota >&2; exit 1"),
        );
        let err = agent
            .ask("hi", Path::new("."), &Effort::default())
            .expect_err("both fail");
        let text = err.message();
        let primary_at = text.find("policy refusal").expect("primary reason");
        let backup_at = text.find("out of quota").expect("backup reason");
        assert!(primary_at < backup_at, "{text}");
        assert!(
            text.contains("primary") && text.contains("backup"),
            "{text}"
        );
    }

    /// A counter file, so a test can say how many times the CLI was actually
    /// run rather than only what came back.
    fn attempts(name: &str) -> (PathBuf, String) {
        let path = std::env::temp_dir().join(format!("spar-attempts-{name}"));
        let _ = std::fs::remove_file(&path);
        let line = format!("echo x >> {}", path.display());
        (path, line)
    }

    fn counted(path: &Path) -> usize {
        std::fs::read_to_string(path)
            .map(|t| t.lines().count())
            .unwrap_or(0)
    }

    /// The failure that prompted this. A policy refusal came back twice, at
    /// full effort, before the stand in was given the call. The second was
    /// never going to be different: nothing about a refusal, a quota, or a
    /// crash is corrected by being asked the same thing again.
    #[test]
    fn a_cli_that_could_not_answer_is_not_asked_twice_when_there_is_a_stand_in() {
        let (path, count) = attempts("refused-with-standin");
        let agent = with_fallback(
            shell("primary", &format!("{count}; echo refused >&2; exit 1")),
            shell("backup", "echo '{}'"),
        );
        let answer: Value = agent
            .ask_json(
                "q",
                &serde_json::json!({"type": "object"}),
                Path::new("."),
                &Effort::default(),
            )
            .expect("the stand in answers");
        assert!(answer.is_object());
        assert_eq!(1, counted(&path), "the primary was asked more than once");
    }

    /// With nowhere to send the call, the retry is the only thing left, so it
    /// still happens. A transient failure is the case it was there for.
    #[test]
    fn with_no_stand_in_a_failed_call_is_still_retried() {
        let (path, count) = attempts("refused-alone");
        let agent = Agent::with_bin(
            shell("solo", &format!("{count}; echo refused >&2; exit 1")),
            "/bin/sh",
        );
        let err = agent
            .ask_json::<Value>(
                "q",
                &serde_json::json!({"type": "object"}),
                Path::new("."),
                &Effort::default(),
            )
            .expect_err("nothing answers");
        assert!(err.message().contains("twice"), "{err}");
        assert_eq!(2, counted(&path));
    }

    /// Asks an agent that records each prompt it is given and answers with
    /// `first` the first time and `{}` after that. Returns the two prompts.
    fn prompts_across_a_retry(name: &str, first: &str) -> (String, String) {
        let dir = std::env::temp_dir().join(format!("spar-prompts-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let line = format!(
            "cd '{}'; if [ -e 1 ]; then printf %s \"$1\" > 2; echo '{{}}'; \
             else printf %s \"$1\" > 1; {first}; fi",
            dir.display()
        );
        let mut spec = shell("solo", &line);
        spec.command.extend([one("sh"), one("{prompt}")]);
        Agent::with_bin(spec, "/bin/sh")
            .ask_json::<Value>(
                "the question",
                &serde_json::json!({"type": "object"}),
                Path::new("."),
                &Effort::default(),
            )
            .expect("the retry answers");
        let read = |n: &str| std::fs::read_to_string(dir.join(n)).unwrap();
        let prompts = (read("1"), read("2"));
        let _ = std::fs::remove_dir_all(&dir);
        prompts
    }

    /// A refused review was asked again with "flagged for possible
    /// cybersecurity risk" at the end of its prompt, as though the refusal had
    /// been an answer of the wrong shape.
    #[test]
    fn a_failed_call_is_asked_again_without_the_failure_in_the_prompt() {
        let (first, second) =
            prompts_across_a_retry("refused", "echo flagged for risk >&2; exit 1");
        assert!(first.contains("the question"), "{first}");
        assert!(second.contains("the question"), "{second}");
        assert!(!second.contains("flagged for risk"), "{second}");
        assert!(!second.contains("Your previous answer"), "{second}");
    }

    #[test]
    fn an_unusable_answer_is_handed_back_with_the_complaint() {
        let (first, second) = prompts_across_a_retry("malformed", "echo not json at all");
        assert!(!first.contains("Your previous answer"), "{first}");
        assert!(
            second.contains("Your previous answer could not be used: "),
            "{second}"
        );
    }

    /// The retry that must survive. An answer that arrived and could not be
    /// parsed is exactly what it is for, and a model corrects a shape error
    /// readily when handed the parser's complaint.
    #[test]
    fn an_unusable_answer_is_still_worth_asking_again() {
        let (path, count) = attempts("unparsable");
        let agent = with_fallback(
            shell("primary", &format!("{count}; echo not json at all")),
            shell("backup", "echo '{}'"),
        );
        let answer: Value = agent
            .ask_json(
                "q",
                &serde_json::json!({"type": "object"}),
                Path::new("."),
                &Effort::default(),
            )
            .expect("the stand in answers in the end");
        assert!(answer.is_object());
        assert_eq!(2, counted(&path), "a shape error is worth one more ask");
    }

    /// A deadline is not worth asking the same CLI again, and `ask_json` does
    /// not. A different CLI is a different question, and the alternative is
    /// losing the run.
    #[test]
    fn a_timeout_still_reaches_the_fallback() {
        let mut primary = shell("primary", "sleep 30");
        primary.timeout = 1;
        let agent = with_fallback(primary, shell("backup", "echo stood in"));
        assert_eq!(
            "stood in",
            agent
                .ask("hi", Path::new("."), &Effort::default())
                .expect("fallback")
        );
    }

    /// The fallback is built with the agent, not looked up later, so a spec
    /// that carries one produces an agent that carries one.
    #[test]
    fn the_fallback_is_built_alongside_the_agent() {
        let mut primary = shell("primary", "true");
        primary.fallback = Some(Box::new(shell("backup", "true")));
        let agent = Agent::new(primary);
        assert_eq!(Some("backup"), agent.fallback().map(Agent::name));
        assert!(Agent::new(shell("solo", "true")).fallback().is_none());
    }
}

#[cfg(test)]
mod schema_placeholder_tests {
    use super::*;
    use crate::config::{OutputMode, SystemVia};

    fn spec_with(command: Vec<CommandPart>) -> AgentSpec {
        AgentSpec {
            name: "claude".into(),
            command,
            policy: None,
            model: None,
            effort: None,
            effort_schedule: crate::config::EffortSchedule::default(),
            output: OutputMode::Text,
            message_match: BTreeMap::new(),
            message_path: None,
            search_paths: vec![],
            system_via: SystemVia::Prompt,
            timeout: 60,
            fallback: None,
            models: vec![],
            efforts: vec![],
            options_note: None,
        }
    }

    fn one(s: &str) -> CommandPart {
        CommandPart::One(s.into())
    }
    fn group(parts: &[&str]) -> CommandPart {
        CommandPart::Group(parts.iter().map(|s| s.to_string()).collect())
    }

    /// Claude Code takes the schema as an argument, not a path, so the file
    /// form alone was not enough to give it native structured output.
    #[test]
    fn either_schema_form_counts_as_native_support() {
        let inline = Agent::with_bin(
            spec_with(vec![one("x"), group(&["--json-schema", "{schema}"])]),
            "/b",
        );
        let byfile = Agent::with_bin(
            spec_with(vec![one("x"), group(&["--output-schema", "{schema_file}"])]),
            "/b",
        );
        let neither = Agent::with_bin(spec_with(vec![one("x"), one("{prompt}")]), "/b");
        assert!(inline.supports_schema());
        assert!(byfile.supports_schema());
        assert!(!neither.supports_schema());
    }

    #[test]
    fn the_inline_schema_is_substituted_whole() {
        let agent = Agent::with_bin(
            spec_with(vec![
                one("x"),
                group(&["--json-schema", "{schema}"]),
                one("{prompt}"),
            ]),
            "/b",
        );
        let values = Placeholders {
            prompt: Some("review it".into()),
            schema: Some(r#"{"type":"object"}"#.into()),
            ..Default::default()
        };
        assert_eq!(
            vec!["/b", "--json-schema", r#"{"type":"object"}"#, "review it"],
            agent.render(&values).unwrap()
        );
    }

    /// A call that wants prose back passes no schema, and the flag must go with
    /// it rather than being handed an empty string.
    #[test]
    fn the_schema_flag_drops_when_no_schema_is_wanted() {
        let agent = Agent::with_bin(
            spec_with(vec![
                one("x"),
                group(&["--json-schema", "{schema}"]),
                one("{prompt}"),
            ]),
            "/b",
        );
        let values = Placeholders {
            prompt: Some("implement it".into()),
            ..Default::default()
        };
        assert_eq!(vec!["/b", "implement it"], agent.render(&values).unwrap());
    }

    /// `{schema_file}` must not be mistaken for `{schema}`.
    #[test]
    fn the_two_schema_placeholders_do_not_collide() {
        let agent = Agent::with_bin(
            spec_with(vec![one("x"), group(&["--output-schema", "{schema_file}"])]),
            "/b",
        );
        let values = Placeholders {
            schema: Some("INLINE".into()),
            schema_file: Some("/tmp/s.json".into()),
            ..Default::default()
        };
        assert_eq!(
            vec!["/b", "--output-schema", "/tmp/s.json"],
            agent.render(&values).unwrap()
        );
    }

    /// The preset that was failing in the field.
    #[test]
    fn the_shipped_claude_preset_now_has_native_structured_output() {
        let raw = crate::config::load_preset("claude").unwrap();
        let table = raw.as_table().cloned().unwrap();
        let mut spec: AgentSpec = toml::Value::Table(table).try_into().unwrap();
        spec.name = "claude".into();
        assert!(
            Agent::with_bin(spec, "/b").supports_schema(),
            "without this a long review is parsed out of prose and truncates"
        );
    }
}

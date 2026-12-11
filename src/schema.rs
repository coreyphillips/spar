//! JSON schemas for the three structured exchanges.
//!
//! These are what make convergence machine checkable instead of regex matching
//! prose for "LGTM". Three properties are load bearing for strict structured
//! output and are asserted in the tests: every property appears in `required`,
//! every object sets `additionalProperties: false`, and an optional field is
//! spelled as one that may be null rather than one that may be absent.
//!
//! The `description` on each field is also the cheapest place to ask for
//! brevity, since it travels with the request rather than sitting a thousand
//! tokens back in the prompt.

use serde_json::{json, Value};

/// A single actionable issue, drafted against the repository.
pub fn code_issue() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "title": {"type": "string", "description": "A concise, specific issue title."},
            "body": {"type": "string", "description": "A detailed Markdown issue with context, requested behavior, scope, acceptance criteria, and a test plan. Distinguish verified facts from assumptions."}
        },
        "required": ["title", "body"]
    })
}

pub fn triage() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "issues": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "issue": {"type": "integer", "description": "The issue number."},
                        "worth_doing": {
                            "type": "boolean",
                            "description": "False for duplicates, stale requests, things already fixed, vague reports with nothing reproducible, changes that would make the codebase worse, and tracking issues. Set tracker as well for the last of those."
                        },
                        "tracker": {
                            "type": "boolean",
                            "description": "True when the issue exists to hold context for work that is filed elsewhere: an umbrella, an epic, a meta issue whose parts are their own issues. Judge it by what the issue is, not by whether you agree with it. Nothing is opened for a tracker, but it is not finished either: its parts are still open, and the shared context and rejected alternatives it records are why somebody wrote it. False for an ordinary issue, whatever you decided about it."
                        },
                        "reason": {
                            "type": "string",
                            "description": "One sentence. This is posted verbatim on the issue when both agents decline it, and the issue may well stay open afterwards, so write it for the person who opened it rather than as a verdict."
                        },
                        "complexity": {
                            "type": "string",
                            "enum": ["s", "m", "l"],
                            "description": "How much work the change is. s: one file, or a handful of lines across two, covered by an existing test or one obvious one. m: several files in one area, or a new function others call, or one that needs its own tests written. l: a new module, a change to an interface other code depends on, a format that has to migrate, or anything you cannot verify by running something that already exists. This decides the order the run works in, cheapest first, and the larger of the two reviewers' answers is used."
                        },
                        "depends_on": {
                            "type": "array",
                            "items": {"type": "integer"},
                            "description": "Issue numbers from this same list that should land first. Empty if none."
                        },
                        "risk": {
                            "type": "string",
                            "enum": ["low", "med", "high"],
                            "description": "The blast radius if the change is wrong, and how easily it is undone. low: contained in one place and a revert puts everything back. med: other code calls into it, or it changes behaviour somebody may rely on, but the failure is visible. high: it touches data that persists, a security or permission boundary, or a path whose failure is silent. The larger of the two reviewers' answers is used."
                        }
                    },
                    "required": ["issue", "worth_doing", "tracker", "reason", "complexity", "depends_on", "risk"]
                }
            }
        },
        "required": ["issues"]
    })
}

pub fn review() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "verdict": {
                "type": "string",
                "enum": ["approve", "changes_requested"],
                "description": "Your overall call. The findings and next_action are what act, so this has to agree with them: approve means you raised nothing blocking. A disagreement between the two is reported and the findings decide."
            },
            "next_action": {"type": "string", "enum": ["merge", "fix_myself", "hand_back"]},
            "summary": {
                "type": "string",
                "description": "One sentence, at most 200 characters. No preamble, no restating the diff."
            },
            "findings": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "severity": {
                            "type": "string",
                            "enum": ["blocking", "non-blocking", "nit"],
                            "description": "blocking: this should not merge as is, real defects only. non-blocking: real, and smaller than holding the merge for. A minor defect belongs here as much as an improvement does. nit: style or taste."
                        },
                        "title": {
                            "type": "string",
                            "description": "Under 80 characters. State the defect, not the fix."
                        },
                        "detail": {
                            "type": "string",
                            "description": "Say what goes wrong, how to reproduce it, and where in the code. For a blocking finding, say what you did to confirm it. Do not restate the title. Lead with one sentence that stands on its own: a shortened form of this appears in the pull request thread, while the full text becomes the body if this is filed as its own issue. A fenced code block is welcome and is never truncated."
                        },
                        "file": {
                            "type": "string",
                            "description": "Path from the repository root, then :line or :first-last for the line in the branch's version of the file when you have one, as src/net.rs:88. Empty string if the finding is general."
                        },
                        "problem": {
                            "type": ["string", "null"],
                            "description": "Only when in_scope is false or upstream is set, null otherwise. What is wrong, with the specifics: the function, the call it does not make, the condition it does not check. Name things in backticks. This becomes the Problem section of an issue somebody picks up cold, so write what they need rather than what fits on a line."
                        },
                        "reproduction": {
                            "type": ["string", "null"],
                            "description": "Only when in_scope is false or upstream is set, null otherwise. Numbered steps to reproduce it, then a short 'Actual result:' list of what happens. If part of what happens is correct and only part is the defect, say which, so nobody chases the wrong thing."
                        },
                        "impact": {
                            "type": ["string", "null"],
                            "description": "Only when in_scope is false or upstream is set, null otherwise. What it costs somebody: what an operator or a user can do, or loses, because of this. One short paragraph."
                        },
                        "expected": {
                            "type": ["string", "null"],
                            "description": "Only when in_scope is false or upstream is set, null otherwise. What it should do instead, as a list of requirements specific enough to implement and to test. Say if the behaviour predates this branch."
                        },
                        "in_scope": {
                            "type": "boolean",
                            "description": "False only for a real defect that exists, that this PR did not cause, and that is worth somebody stopping to fix. It becomes a tracked item a maintainer has to read and triage, so the bar is a defect, not an observation. A thorough reviewer can always find something adjacent; that is not a reason to file it. If you are not sure it is worth a maintainer's time, say your piece in the finding and label it non-blocking."
                        },
                        "upstream": upstream_field()
                    },
                    "required": [
                        "severity",
                        "title",
                        "detail",
                        "file",
                        "in_scope",
                        "upstream",
                        "problem",
                        "reproduction",
                        "impact",
                        "expected"
                    ]
                }
            }
        },
        "required": ["verdict", "next_action", "summary", "findings"]
    })
}

/// What a dependency is called, where its source lives and which version is
/// in use: the three things anybody filing on its tracker needs, and the ones
/// that decide whether spar may file there at all.
fn upstream_properties() -> Value {
    json!({
        "package": {
            "type": "string",
            "description": "The dependency as this repository's manifest names it: the crate, package, module, or action."
        },
        "repository": {
            "type": "string",
            "description": "Where the dependency's source is hosted, as its own metadata says: the repository field of its Cargo.toml, package.json, pyproject.toml or equivalent, such as https://github.com/owner/name. Read it, do not guess it: a wrong one files the report on somebody else's tracker. Empty string if you could not find it."
        },
        "version": {
            "type": "string",
            "description": "The version this repository resolves, from the lockfile when there is one. Empty string if you could not tell."
        }
    })
}

/// The `upstream` field of a finding.
fn upstream_field() -> Value {
    json!({
        "type": ["object", "null"],
        "additionalProperties": false,
        "description": "Null unless the defect is in a dependency's own code rather than in how this repository uses it, and you confirmed that in the dependency's source rather than from its symptoms here. That is rare, so this is nearly always null. When set, the finding is recorded with that project: on its tracker when this repository's owner maintains it, otherwise in a local note for a person to take upstream. Fill problem, reproduction, impact and expected for whoever maintains it, who will not have this repository in front of them. in_scope and severity still say what it means for this pull request: a defect this change has to work around is in scope.",
        "properties": upstream_properties(),
        "required": ["package", "repository", "version"]
    })
}

/// `implementation()` with room to report a defect found in a dependency.
///
/// Only the call that implements an issue is asked. That is where a defect in
/// a dependency is met, since it is the call that runs the code, and every
/// other caller of `implementation()` would be asking for something it then
/// drops.
pub fn with_upstream(mut schema: Value) -> Value {
    let mut item = json!({
        "type": "object",
        "additionalProperties": false,
        "properties": upstream_properties(),
        "required": ["package", "repository", "version", "title", "problem", "reproduction", "expected", "workaround"]
    });
    let props = &mut item["properties"];
    props["title"] = json!({
        "type": "string",
        "description": "Under 80 characters. State the dependency's defect, not this repository's symptom of it."
    });
    props["problem"] = json!({
        "type": "string",
        "description": "What is wrong in the dependency's code, with the specifics: the function, the input, the case it does not handle. Written for its maintainer, who has never seen this repository."
    });
    props["reproduction"] = json!({
        "type": "string",
        "description": "Numbered steps that reproduce it using the dependency alone where you can, then what actually happens."
    });
    props["expected"] = json!({
        "type": "string",
        "description": "What the dependency should do instead."
    });
    props["workaround"] = json!({
        "type": ["string", "null"],
        "description": "What this change does about it, if anything, so the workaround can come out once the dependency is fixed. Null if nothing."
    });
    schema["properties"]["upstream"] = json!({
        "type": "array",
        "items": item,
        "description": "Defects you confirmed in a dependency's own code while doing this, as opposed to in how this repository uses it. Each is recorded with that project, on its tracker when this repository's owner maintains it, otherwise in a local note for a person to take upstream. Confirm it in the dependency's source before you report it. Empty when there are none, which is nearly always."
    });
    if let Some(required) = schema["required"].as_array_mut() {
        required.push(json!("upstream"));
    }
    schema
}

/// `review()` without the `upstream` field, for a review whose findings are
/// posted rather than recorded, where nothing would act on it.
pub fn without_upstream(mut schema: Value) -> Value {
    let item = "/properties/findings/items";
    if let Some(props) = schema
        .pointer_mut(&format!("{item}/properties"))
        .and_then(Value::as_object_mut)
    {
        props.remove("upstream");
    }
    if let Some(required) = schema
        .pointer_mut(&format!("{item}/required"))
        .and_then(Value::as_array_mut)
    {
        required.retain(|name| name != "upstream");
    }
    for part in ["problem", "reproduction", "impact", "expected"] {
        let path = format!("{item}/properties/{part}/description");
        if let Some(said) = schema.pointer_mut(&path) {
            if let Some(text) = said.as_str() {
                *said = json!(text.replace(
                    ONLY_OUT_OF_SCOPE,
                    "Only when in_scope is false, null otherwise. "
                ));
            }
        }
    }
    schema
}

/// The prefix `review()` puts on each part of a bug report, which only an out
/// of scope finding fills there.
const ONLY_OUT_OF_SCOPE: &str = "Only when in_scope is false or upstream is set, null otherwise. ";

/// `review()` for a pull request that has already merged.
///
/// Nothing gates a merge here, so the severities say how soon a defect wants
/// fixing, and every finding that stands becomes an issue, so every finding
/// carries the parts of one. Built from `review()` rather than beside it, so
/// the two cannot drift apart on anything else.
pub fn merged_review() -> Value {
    let mut schema = review();
    let Some(props) = schema.pointer_mut("/properties/findings/items/properties") else {
        return schema;
    };
    props["severity"]["description"] = json!(
        "blocking: a defect at HEAD worth fixing soon, such as wrong results, lost data, a crash, \
         or a security hole. Confirm it before you say so. non-blocking: a real defect smaller \
         than that. nit: style or taste."
    );
    props["file"]["description"] = json!(
        "Path from the repository root, then :line or :first-last for the line at HEAD, as \
         src/net.rs:88. Empty string if the finding is general."
    );
    props["in_scope"]["description"] = json!(
        "False for a real defect at HEAD that this pull request did not bring in. Either way it \
         is filed as an issue a maintainer has to read and triage, so the bar is a defect worth \
         somebody stopping to fix, not an observation."
    );
    for part in ["problem", "reproduction", "impact", "expected"] {
        let said = props[part]["description"].as_str().unwrap_or_default();
        let said = said.strip_prefix(ONLY_OUT_OF_SCOPE).unwrap_or(said);
        props[part]["description"] = json!(format!(
            "Always fill this: every finding becomes an issue. {said}"
        ));
    }
    schema
}

/// What the implementor reports back, and the pull request body it becomes.
///
/// The body used to be one scraped `SUMMARY:` line under a `Closes #N`, which
/// told a reviewer opening the diff cold nothing: not what was wrong, not what
/// the change does about it, not how to check it. Asking for those separately
/// is what puts them there, and composing the body from the fields rather than
/// from the model's prose is what keeps it short enough to read.
pub fn implementation() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "not_worth_doing": {
                "type": "boolean",
                "description": "True if, having read the code, this should not be implemented: a duplicate, already fixed, too vague to act on, or a change that would make the codebase worse. Make no changes when this is true."
            },
            "reason": {
                "type": "string",
                "description": "Only when not_worth_doing is true, empty string otherwise. One or two sentences, posted verbatim on the issue, so write it for the person who opened it."
            },
            "summary": {
                "type": "string",
                "description": "One plain sentence saying what changed, at most 200 characters. It leads the pull request body, and it carries one fact: what this does now that it did not before. Not the signatures, not the null handling, not the edge cases, all of which belong in changes. If it needs a comma to join two ideas, or reads like a changelog line, it is carrying too much."
            },
            "problem": {
                "type": "string",
                "description": "Two to four short sentences on what was actually wrong and what it cost, as you understand it now that you have read the code. One fact each: a sentence naming three functions and their signatures is one the reviewer has to decipher, and splitting it costs a few words and saves them that. Not a restatement of the issue, which the reviewer can open for themselves: what you found. Empty string for a feature request with no defect behind it, where a sentence on why it is worth having belongs here instead."
            },
            "changes": {
                "type": "array",
                "items": {"type": "string"},
                "description": "One short line per change that alters behaviour, in the order a reader should meet them. Say what the code now does, and name the function or file in backticks. This is where a signature or a null case belongs, one per line, rather than crowded into the summary. Not a list of touched files: the diff already has that. Empty when the summary covers it, which for a small change it does."
            },
            "testing": {
                "type": "array",
                "items": {"type": "string"},
                "description": "How a reviewer confirms this works, as lines they can act on: the exact command in backticks, or the steps and what to look for. Say what you actually ran, not what could be run. Name the test that covers the fix. Empty only when there is genuinely nothing to run."
            },
            "notes": {
                "type": ["string", "null"],
                "description": "Null unless there is something the reviewer would otherwise have to ask about: a deliberate omission, a decision worth defending, a risk you are taking knowingly. Not a summary of the above, and not an apology."
            }
        },
        "required": ["not_worth_doing", "reason", "summary", "problem", "changes", "testing", "notes"]
    })
}

pub fn response() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "summary": {
                "type": "string",
                "description": "One sentence, at most 200 characters."
            },
            "dispositions": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "title": {
                            "type": "string",
                            "description": "Copy the reviewer's finding title exactly, so the two can be matched up."
                        },
                        "file": {
                            "type": "string",
                            "description": "Copy the reviewer's file for this finding exactly. Empty string if it had none."
                        },
                        "action": {
                            "type": "string",
                            "enum": ["fixed", "refuted", "filed_issue"],
                            "description": "fixed: valid and in scope, you fixed it. refuted: the point is wrong or not worth acting on. filed_issue: valid but unrelated to this PR."
                        },
                        "reasoning": {
                            "type": "string",
                            "description": "One or two sentences. For a refutation this is the whole argument, so make it the reason and not an apology."
                        },
                        "new_issue_title": {
                            "type": ["string", "null"],
                            "description": "Only for filed_issue, null otherwise."
                        },
                        "new_issue_body": {
                            "type": ["string", "null"],
                            "description": "Only for filed_issue, null otherwise. This becomes an issue body somebody picks up cold, so use these markdown sections, skipping any that do not apply: `## Problem` with the specifics, `## Reproduction` with numbered steps and an Actual result list, `## Impact` with what it costs somebody, and `## Expected behavior` as requirements specific enough to implement and to test. Substance rather than length: no preamble, no restating the title. A fenced code block is welcome and is never truncated."
                        }
                    },
                    "required": ["title", "file", "action", "reasoning", "new_issue_title", "new_issue_body"]
                }
            }
        },
        "required": ["summary", "dispositions"]
    })
}

/// Who is answering for the acceptance criteria: the author, whose word is a
/// claim, or a reviewer, whose word is what ticks a box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CriteriaVoice {
    Author,
    Reviewer,
}

/// `schema` with a status asked for on each numbered acceptance criterion.
///
/// Added only when the issue has criteria, so an issue without any is asked
/// exactly what it was asked before.
pub fn with_criteria(mut schema: Value, voice: CriteriaVoice) -> Value {
    let (statuses, description) = match voice {
        CriteriaVoice::Author => (
            json!(["done", "not_done", "needs_person"]),
            "One entry per numbered acceptance criterion. done: the change does it. not_done: it does not. needs_person: the repository cannot show it, such as a run on a device. This is your account for the pull request body, and the reviewer rules on each one.",
        ),
        CriteriaVoice::Reviewer => (
            json!(["met", "not_met", "needs_person"]),
            "One entry per numbered acceptance criterion. met: you checked the branch does it. not_met: it does not, or you could not confirm it. needs_person: the repository cannot show it, such as a run on a device. A criterion ruled met is ticked on the issue when spar merges.",
        ),
    };
    let property = json!({
        "type": "array",
        "description": description,
        "items": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "number": {"type": "integer", "description": "The criterion's number as listed."},
                "status": {"type": "string", "enum": statuses},
                "reason": {
                    "type": "string",
                    "description": "One line: what you did or checked, or what is missing."
                }
            },
            "required": ["number", "status", "reason"]
        }
    });
    schema["properties"]["criteria"] = property;
    if let Some(required) = schema["required"].as_array_mut() {
        required.push(json!("criteria"));
    }
    schema
}

/// One reviewer judging the other reviewer's findings.
///
/// Used only in review only mode, where nobody is going to fix anything and the
/// product is the finding list itself. Asking each model to read the code and
/// rule on the other's claims is what separates a defect worth a maintainer's
/// attention from one model's pattern match.
pub fn adjudication() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "verdicts": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "title": {
                            "type": "string",
                            "description": "Copy the finding's title exactly, so it can be matched up."
                        },
                        "file": {
                            "type": "string",
                            "description": "Copy the finding's file exactly. Empty string if it had none."
                        },
                        "agrees": {
                            "type": "boolean",
                            "description": "True only if you read the code and the defect is real. Do not defer to the other reviewer, and do not agree to be agreeable: a finding you cannot confirm is one a maintainer should not have to spend time on."
                        },
                        "severity": {
                            "type": "string",
                            "enum": ["blocking", "non-blocking", "nit"],
                            "description": "Your own view of how badly it matters, even where you agree the defect is real."
                        },
                        "reasoning": {
                            "type": "string",
                            "description": "One or two sentences. If you disagree, this is the whole argument, so give the reason rather than an opinion."
                        }
                    },
                    "required": ["title", "file", "agrees", "severity", "reasoning"]
                }
            }
        },
        "required": ["verdicts"]
    })
}

/// Both agents, after a reviewed pull request moved: a ruling per earlier
/// finding, matched back by the number the prompt gave it, and ordinary
/// findings for anything new in the delta. The finding item is `review()`'s,
/// so there is one definition of a finding.
pub fn recheck() -> Value {
    let mut findings = review()["properties"]["findings"].clone();
    findings["description"] = json!(
        "Only what is new since the last review. An earlier point belongs in its ruling, not here."
    );
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "summary": {
                "type": "string",
                "description": "One sentence, at most 200 characters, on what changed since the last review and whether it holds up."
            },
            "rulings": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "index": {
                            "type": "integer",
                            "description": "The number the earlier finding was given in the list. Copy it exactly, so the ruling can be matched back to the point it is about."
                        },
                        "outcome": {
                            "type": "string",
                            "enum": ["fixed", "rebutted", "open"],
                            "description": "fixed: the code now answers the point. rebutted: the code did not change for it, and a quoted response shows the point was wrong or does not apply here. open: neither. Say open when you are unsure: an open point costs one more look, a wrongly closed one ships."
                        },
                        "reasoning": {
                            "type": "string",
                            "description": "One or two sentences. For fixed, the file and line that answers it and what you did to confirm that. For rebutted, which response and why it holds against the code. For open, what is still missing. This is posted for the author, so write it to them."
                        }
                    },
                    "required": ["index", "outcome", "reasoning"]
                }
            },
            "findings": findings
        },
        "required": ["summary", "rulings", "findings"]
    })
}

/// One agent ruling on recorded follow-ups, before any becomes an issue.
///
/// Deliberately not the triage schema. Triage asks whether an issue is worth a
/// pull request; this asks whether a note written weeks ago is still true of the
/// code, which is a different question with a different expensive mistake:
/// dropping something real, rather than scheduling something small.
pub fn screen() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "entries": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "entry": {
                            "type": "integer",
                            "description": "The number this entry was given in the list above. Copy it exactly, so the verdict can be matched back to the entry it is about."
                        },
                        "verdict": {
                            "type": "string",
                            "enum": ["still_relevant", "already_fixed", "not_worth_it", "duplicate"],
                            "description": "still_relevant files it as an issue. The other three take it out of the queue and file nothing, so say still_relevant when you are unsure: what survives is triaged by both agents afterwards and can be declined there, while what is dropped here is dropped."
                        },
                        "title": {
                            "type": "string",
                            "description": "The entry's title, which becomes the issue title. Copy it across unchanged unless it is wrong or says nothing, in which case write one that states the defect."
                        },
                        "reason": {
                            "type": "string",
                            "description": "One sentence. For already_fixed, name the function or the change that fixed it, so somebody can check you. For anything but still_relevant this is the only record of why the entry was dropped, so give the reason rather than the verdict again."
                        },
                        "duplicate_of_issue": {
                            "type": ["integer", "null"],
                            "description": "Only when the verdict is duplicate and an open issue already covers it. The issue number, null otherwise."
                        },
                        "duplicate_of_entry": {
                            "type": ["integer", "null"],
                            "description": "Only when the verdict is duplicate and another entry in this same list covers it. That entry's number from the list above, null otherwise. Kept apart from duplicate_of_issue because an entry is not an issue: it may itself be dropped, and then this one is kept rather than lost."
                        }
                    },
                    "required": ["entry", "verdict", "title", "reason", "duplicate_of_issue", "duplicate_of_entry"]
                }
            }
        },
        "required": ["entries"]
    })
}

/// One agent ruling on a whole queue at once: is this worth splitting.
///
/// One call rather than N, for the reason `screen` is one call: a repository
/// aware pass is the dominant cost, and "is this too big to work in one piece"
/// is partly a judgement across the queue rather than about each item alone.
pub fn split_screen() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "items": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "item": {
                            "type": "integer",
                            "description": "The issue or pull request number from the list above, copied exactly, so the verdict can be matched back to what it is about."
                        },
                        "split": {
                            "type": "boolean",
                            "description": "True only for something that is plainly several separate pieces of work and would be reviewed better as several. Say false when you are unsure: no is the common answer, and a split proposed on a whim is a proposal somebody now has to read. Size alone is not the test, since a forty file rename is one piece of work and a three file mess can be three."
                        },
                        "reason": {
                            "type": "string",
                            "description": "One sentence. For true, name the pieces you can see, so somebody can check you before two more agent calls are spent on it."
                        }
                    },
                    "required": ["item", "split", "reason"]
                }
            }
        },
        "required": ["items"]
    })
}

/// One agent decomposing one issue or one pull request.
///
/// The descriptions carry the two rules the command rests on: a part that
/// cannot stand on its own is not a part, and the whole value of splitting is
/// that each piece can be reviewed and merged by itself.
pub fn split_proposal() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "should_split": {
                "type": "boolean",
                "description": "False when this is one piece of work, however large. A rename across forty files is one change; three unrelated fixes in one file are three. False is a fine answer and costs one person one read of something that stays as it was."
            },
            "reason": {
                "type": "string",
                "description": "One or two sentences on why it should or should not be split. For false this is the whole argument, so give the reason rather than the verdict again."
            },
            "stacked": {
                "type": "boolean",
                "description": "True only when the parts are genuinely sequential, so each needs its predecessor to make sense. Stacked parts are created in order, each branched off the one before. False means each part stands on the base branch and can be reviewed and merged in any order, which is what makes the review loop cheaper, so prefer it wherever the change allows."
            },
            "parts": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "title": {
                            "type": "string",
                            "description": "Under 80 characters. States the piece of work, not the fact that it was split out."
                        },
                        "body": {
                            "type": "string",
                            "description": "For an issue, the body of the issue this part becomes, written for somebody picking it up cold with no sight of the parent: what is wrong, how to see it, what it should do instead. For a pull request slice, what this slice is and why it stands on its own. Either way, no preamble and no restating the title."
                        },
                        "files": {
                            "type": ["array", "null"],
                            "items": {"type": "string"},
                            "description": "Only when splitting a pull request, null when splitting an issue. The paths from the change that this slice carries, copied exactly from the list you were given. Every path belongs to at most one part, and a part whose files cannot build and pass on their own is not a part: fold it into another or leave it out."
                        }
                    },
                    "required": ["title", "body", "files"]
                }
            }
        },
        "required": ["should_split", "reason", "stacked", "parts"]
    })
}

/// The second agent ruling on the first one's decomposition.
///
/// Not a second proposal. Two decompositions of one thing cannot be reconciled
/// mechanically, so this agent rules on the one in front of it: accept, reject,
/// or accept with named parts struck.
pub fn split_check() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "accept": {
                "type": "boolean",
                "description": "True only if you read the code and this decomposition is right. Do not defer to the other agent and do not agree to be agreeable. Getting a rejection wrong costs one person one read of something that stays as it was; getting an acceptance wrong costs them issues to close, a checklist to strip out of somebody's body, and branches and pull requests to delete."
            },
            "stacked": {
                "type": "boolean",
                "description": "Your own view of whether the parts are sequential, whatever the other agent said. True means each part is branched off the one before it."
            },
            "strike": {
                "type": "array",
                "items": {"type": "integer"},
                "description": "The numbers of any parts, from 1, that should not be split out: a part that cannot stand on its own, one that is really the same work as another, one that is too small to be worth its own review. Empty to accept the parts as proposed. Striking so many that fewer than two remain means nothing is split, which is the right answer when that is what you think."
            },
            "reasoning": {
                "type": "string",
                "description": "One or two sentences saying what you checked and what it showed. Required when you reject or strike anything, and useful when you accept."
            }
        },
        "required": ["accept", "stacked", "strike", "reasoning"]
    })
}

/// One agent judging the comments other people left on a pull request.
///
/// The descriptions carry the asymmetry the whole command rests on, because
/// they travel with the request rather than sitting a thousand tokens back in
/// the prompt: getting a decline wrong costs a person one read of a thread that
/// stays open for them, and getting an implement wrong costs them a commit they
/// did not ask for on a branch they own.
pub fn checkin() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "verdicts": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "ref_id": {
                            "type": "string",
                            "description": "The comment's handle, such as c1: the word right after `comment` in the line that opens it, copied across exactly so your answer can be matched back to it. Not the bracketed code at the end of that line, which is the same on every comment."
                        },
                        "ask": {
                            "type": "string",
                            "enum": ["implement", "defer", "decline", "answer", "nothing"],
                            "description": "implement: the change is right and belongs on this branch. defer: the change is right and is really its own piece of work, so supply new_issue_title and new_issue_body. decline: the change should not be made. answer: a question somebody asked, which gets a reply. nothing: nothing is being asked for, such as praise, an approval, a review that found nothing to change, or a bot reporting a build; nothing is said in reply."
                        },
                        "request": {
                            "type": "string",
                            "description": "What is being asked for, in one sentence, in your own words. This is how the harness checks the comment was understood before acting on it, so restate the request rather than the comment."
                        },
                        "reasoning": {
                            "type": "string",
                            "description": "One or two sentences. For decline this is the whole argument and it is posted in the thread, so give the reason and write it for the person who raised the point, not for this harness."
                        },
                        "unambiguous": {
                            "type": "boolean",
                            "description": "False if the comment could be read more than one way, or if you are guessing at what it wants. False costs a reply asking what was meant; a wrong true costs somebody a commit on their branch that they did not ask for."
                        },
                        "new_issue_title": {
                            "type": ["string", "null"],
                            "description": "Only when ask is defer, null otherwise. States the defect, not the fix."
                        },
                        "new_issue_body": {
                            "type": ["string", "null"],
                            "description": "Only when ask is defer, null otherwise. Written for somebody picking it up cold months later, not for whoever is reading this thread today."
                        }
                    },
                    "required": ["ref_id", "ask", "request", "reasoning", "unambiguous", "new_issue_title", "new_issue_body"]
                }
            }
        },
        "required": ["verdicts"]
    })
}

/// The second agent ruling on the first one's calls.
pub fn checkin_check() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "checks": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "ref_id": {
                            "type": "string",
                            "description": "The comment's handle, such as c1: the word right after `comment` in the line that opens it, copied across exactly. Not the bracketed code at the end of that line, which is the same on every comment."
                        },
                        "agrees": {
                            "type": "boolean",
                            "description": "True only if you went to the code and confirmed the call. Do not defer to the other agent and do not agree to be agreeable: a decision you cannot confirm is one that is about to put a commit on somebody's branch in their name."
                        },
                        "ask": {
                            "type": "string",
                            "enum": ["implement", "defer", "decline", "answer", "nothing"],
                            "description": "What you would do instead. Read only when agrees is false."
                        },
                        "unambiguous": {
                            "type": "boolean",
                            "description": "False if the comment could be read more than one way, whatever the other agent said about it."
                        },
                        "reasoning": {
                            "type": "string",
                            "description": "One or two sentences saying what you checked and what it showed. Required when you disagree, and useful when you agree."
                        }
                    },
                    "required": ["ref_id", "agrees", "ask", "unambiguous", "reasoning"]
                }
            }
        },
        "required": ["checks"]
    })
}

/// What the fix pass reports back about each change it was asked to make.
pub fn checkin_fix() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "done": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "ref_id": {
                            "type": "string",
                            "description": "The comment's handle, such as c1: the word right after `comment` in the line that opens it, copied across exactly. Not the bracketed code at the end of that line, which is the same on every comment."
                        },
                        "changed": {
                            "type": "boolean",
                            "description": "False if the change turned out to be wrong once you were in the code. You are not obliged to make a change you now believe is a mistake, and saying so is a better answer than making it."
                        },
                        "summary": {
                            "type": "string",
                            "description": "One sentence naming what changed, or why it was left alone. This is posted in the thread the comment sits in, so write it for the person who asked rather than for this harness."
                        },
                        "files": {
                            "type": "array",
                            "items": {"type": "string"},
                            "description": "Repository relative paths this comment's change touched, empty when nothing was changed. Checked against the diff: a comment whose files are not in it is answered in words rather than reported as fixed."
                        }
                    },
                    "required": ["ref_id", "changed", "summary", "files"]
                }
            }
        },
        "required": ["done"]
    })
}

/// One agent drafting answers to what an issue asks of the viewer.
///
/// The line the whole command rests on travels with the request: a question
/// of fact is spar's to answer, and anything that commits the viewer is never
/// answered in their name.
pub fn answer() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "questions": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "ref_id": {
                            "type": "string",
                            "description": "The handle of the mention the question is in, such as m1: the word right after `mention` in the line that opens it, copied across exactly. Not the bracketed code at the end of that line, which is the same on every mention."
                        },
                        "question": {
                            "type": "string",
                            "description": "The question as it was put to the viewer, quoted from the issue where it reads on its own, and restated as briefly as possible where it does not."
                        },
                        "kind": {
                            "type": "string",
                            "enum": ["answer", "yours"],
                            "description": "answer: a question of fact or of how something works that the code, the issue, or what it links settles, and that you checked. yours: anything that asks the viewer to decide, agree, commit, own, schedule, approve, review, or give a view or a preference, and anything you could not check. Posted answers speak as the viewer, so a wrong answer is worse than none: when in doubt, yours."
                        },
                        "answer": {
                            "type": "string",
                            "description": "For answer, the reply as it would be posted under the viewer's name: direct, specific, citing what it rests on, and no longer than the question needs. For yours, what you found that would help the viewer answer it themselves, which is never posted."
                        },
                        "evidence": {
                            "type": "string",
                            "description": "What the answer rests on: repository paths with line numbers, commits, or links you read. Empty only for yours when there was nothing to check."
                        },
                        "reasoning": {
                            "type": "string",
                            "description": "One sentence saying why this kind. For yours, what makes it the viewer's to answer."
                        }
                    },
                    "required": ["ref_id", "question", "kind", "answer", "evidence", "reasoning"]
                }
            }
        },
        "required": ["questions"]
    })
}

/// The second agent ruling on the drafted answers.
pub fn answer_check() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "checks": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "id": {
                            "type": "string",
                            "description": "The handle printed beside the question, q1 and so on, copied across exactly."
                        },
                        "agrees": {
                            "type": "boolean",
                            "description": "True only if you checked the drafted answer yourself and it is right, complete, and fit to post under the viewer's name. Do not agree to be agreeable: anything you agree to is posted as the viewer's own words."
                        },
                        "kind": {
                            "type": "string",
                            "enum": ["answer", "yours"],
                            "description": "Who you say should answer it, on the same terms as the draft: yours for anything that asks the viewer to decide, commit, or give a view, and for anything you could not check."
                        },
                        "reasoning": {
                            "type": "string",
                            "description": "One or two sentences saying what you checked and what it showed. Required when you disagree."
                        }
                    },
                    "required": ["id", "agrees", "kind", "reasoning"]
                }
            },
            "missed": {
                "type": "array",
                "items": {"type": "string"},
                "description": "Questions the mentions put to the viewer that the draft left out, one per entry, quoted. Empty when it left none out. Never a question put to somebody else."
            }
        },
        "required": ["checks", "missed"]
    })
}

/// A reviewer's report on fixing its own findings.
///
/// Same shape as a response, minus the parts that only make sense from the
/// author's side: a reviewer fixing its own point cannot refute it, and filing
/// it as somebody else's issue is a decision for the round rather than for this
/// call.
pub fn own_fix() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "summary": {
                "type": "string",
                "description": "One sentence naming what changed, at most 200 characters. This becomes the commit subject, so write it as one."
            },
            "fixes": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "title": {
                            "type": "string",
                            "description": "Copy your own finding title exactly, so the two can be matched up."
                        },
                        "file": {
                            "type": "string",
                            "description": "Copy the file from that finding exactly. Empty string if it had none."
                        },
                        "fixed": {
                            "type": "boolean",
                            "description": "True only if this point is answered by a change in the working tree. False if you left it, whatever the reason."
                        },
                        "reason": {
                            "type": "string",
                            "description": "For a fix, what you changed and how it answers the point. For one you left, why, in a sentence the author will read: it stays open and goes to them."
                        }
                    },
                    "required": ["title", "file", "fixed", "reason"]
                }
            }
        },
        "required": ["summary", "fixes"]
    })
}

/// One idea's shape, shared by the diverge answer and a cross round's build.
///
/// `combines` is required and described at length because it is the whole
/// method: an idea that cannot name the existing pieces it pairs is a wish.
fn idea() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "title": {
                "type": "string",
                "description": "One line naming the idea by what it does, not by its ingredients. It becomes a heading, and may become an issue title."
            },
            "combines": {
                "type": "array",
                "items": {"type": "string"},
                "description": "The existing techniques, primitives, results, tools, or patterns this idea pairs, one per entry, each named specifically enough to look up. At least two. This is the whole method: the pieces exist already and the pairing is what is new."
            },
            "how_it_works": {
                "type": "string",
                "description": "The mechanism, concretely enough that somebody could start on it. A paragraph, not a pitch."
            },
            "why_new": {
                "type": "string",
                "description": "The nearest thing that already exists, named, and what this does that it does not. If you cannot name a nearest thing, look harder before claiming there is none."
            },
            "enables": {
                "type": "string",
                "description": "What becomes possible that was not, in one or two sentences."
            },
            "risks": {
                "type": "string",
                "description": "What would make it fail, honestly. The reader decides whether to try it on this."
            },
            "first_experiment": {
                "type": "string",
                "description": "The cheapest thing that would show whether it works: a prototype, a calculation, a query, a conversation with somebody who would know."
            }
        },
        "required": ["title", "combines", "how_it_works", "why_new", "enables", "risks", "first_experiment"]
    })
}

pub fn brainstorm_ideas() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "ideas": {
                "type": "array",
                "items": idea(),
                "description": "The ideas, best first. Each pairs existing pieces in a way that has not been done."
            }
        },
        "required": ["ideas"]
    })
}

/// A cross round: one agent ruling on ideas the other proposed.
///
/// Matched back by number rather than title, for the reason the screen schema
/// carries an entry number: a model rewrites titles.
pub fn brainstorm_cross() -> Value {
    let mut build = idea();
    build["type"] = json!(["object", "null"]);
    build["description"] = json!("The revised idea in full when the verdict is build, naming everything it combines including the new piece. Null for any other verdict.");
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "verdicts": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "idea": {
                            "type": "integer",
                            "description": "The number the idea was given in the list above. Copy it exactly, so the ruling can be matched back to the idea it is about."
                        },
                        "verdict": {
                            "type": "string",
                            "enum": ["build", "challenge", "keep"],
                            "description": "build: you can see a further piece that completes it or makes it stronger, and you have written the revised idea in build. challenge: it already exists and you can name where, or it cannot work and you can say why. keep: real and new as far as you can tell, nothing to add."
                        },
                        "reason": {
                            "type": "string",
                            "description": "For challenge, the thing that already exists or the reason it cannot work, specifically: the proposer answers this with specifics. For build, what the new piece adds. For keep, one sentence or empty."
                        },
                        "build": build
                    },
                    "required": ["idea", "verdict", "reason", "build"]
                }
            }
        },
        "required": ["verdicts"]
    })
}

/// The last round: defend or withdraw what was challenged, and rank the rest.
pub fn brainstorm_converge() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "defences": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "idea": {
                            "type": "integer",
                            "description": "The number of an idea you proposed that was challenged. One entry per challenged idea of yours, and none for anything else."
                        },
                        "stands": {
                            "type": "boolean",
                            "description": "True only if you can give the specific evidence that settles the objection in reply. False withdraws the idea, which is the right answer when the objection is correct."
                        },
                        "reply": {
                            "type": "string",
                            "description": "The evidence when it stands: the prior art that does not actually do this, the mechanism the objection missed, the number that makes it work. One sentence when it does not."
                        }
                    },
                    "required": ["idea", "stands", "reply"]
                }
            },
            "ranking": {
                "type": "array",
                "items": {"type": "integer"},
                "description": "Every idea number that is not withdrawn, best first, including your own and the ones you challenged. Novelty and feasibility together: an idea nobody has done that could be tried this month beats a moonshot, and a moonshot beats a small improvement on something that exists."
            }
        },
        "required": ["defences", "ranking"]
    })
}

pub fn all() -> Vec<(&'static str, Value)> {
    vec![
        ("code_issue", code_issue()),
        ("triage", triage()),
        ("implementation", implementation()),
        ("review", review()),
        ("merged_review", merged_review()),
        (
            "implementation_with_criteria",
            with_criteria(implementation(), CriteriaVoice::Author),
        ),
        (
            "review_with_criteria",
            with_criteria(review(), CriteriaVoice::Reviewer),
        ),
        (
            "implementation_with_upstream",
            with_upstream(implementation()),
        ),
        ("review_without_upstream", without_upstream(review())),
        ("recheck", recheck()),
        ("response", response()),
        ("own_fix", own_fix()),
        ("screen", screen()),
        ("checkin", checkin()),
        ("checkin_check", checkin_check()),
        ("checkin_fix", checkin_fix()),
        ("answer", answer()),
        ("answer_check", answer_check()),
        ("split_screen", split_screen()),
        ("split_proposal", split_proposal()),
        ("split_check", split_check()),
        ("brainstorm_ideas", brainstorm_ideas()),
        ("brainstorm_cross", brainstorm_cross()),
        ("brainstorm_converge", brainstorm_converge()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Yield every object schema, however deeply nested.
    fn objects(node: &Value, path: String, out: &mut Vec<(String, Value)>) {
        if let Some(map) = node.as_object() {
            // A nullable object spells its type as a list, and is held to the
            // same rules as any other.
            let is_object = match map.get("type") {
                Some(Value::String(t)) => t == "object",
                Some(Value::Array(ts)) => ts.iter().any(|t| t == "object"),
                _ => false,
            };
            if is_object && map.contains_key("properties") {
                out.push((path.clone(), node.clone()));
                if let Some(props) = map.get("properties").and_then(Value::as_object) {
                    for (key, child) in props {
                        objects(child, format!("{path}.{key}"), out);
                    }
                }
            }
            if let Some(items) = map.get("items") {
                objects(items, format!("{path}[]"), out);
            }
        }
    }

    fn walk(name: &str, schema: &Value) -> Vec<(String, Value)> {
        let mut out = Vec::new();
        objects(schema, name.to_string(), &mut out);
        out
    }

    /// Strict structured output rejects any property that is not also in
    /// `required`. The Python original violated this in the response schema
    /// from the start and nothing caught it, because the response schema is
    /// only reached when a review is handed back with blocking findings, and
    /// almost every run approved in round one.
    #[test]
    fn every_property_is_required() {
        for (name, schema) in all() {
            for (path, node) in walk(name, &schema) {
                let props: Vec<&String> = node["properties"].as_object().unwrap().keys().collect();
                let required: Vec<String> = node["required"]
                    .as_array()
                    .unwrap_or(&vec![])
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect();
                for prop in &props {
                    assert!(
                        required.contains(prop),
                        "{path}: {prop} is in properties but not in required. \
                         Make optional fields nullable instead."
                    );
                }
                assert_eq!(props.len(), required.len(), "{path}: required has extras");
            }
        }
    }

    /// After the merge every finding becomes an issue, so every part of a bug
    /// report is asked for, and nothing else about a finding changes.
    #[test]
    fn a_merged_review_asks_for_a_whole_report_on_every_finding() {
        let merged = merged_review();
        let plain = review();
        let item = "/properties/findings/items";
        for part in ["problem", "reproduction", "impact", "expected"] {
            let said = merged
                .pointer(&format!("{item}/properties/{part}/description"))
                .and_then(Value::as_str)
                .unwrap();
            assert!(said.starts_with("Always fill this"), "{part}: {said}");
            assert!(!said.contains(ONLY_OUT_OF_SCOPE.trim()), "{part}: {said}");
        }
        let severity = format!("{item}/properties/severity/description");
        let said = merged.pointer(&severity).and_then(Value::as_str).unwrap();
        assert!(!said.contains("should not merge"), "{said}");
        assert_eq!(
            plain.pointer(&format!("{item}/required")),
            merged.pointer(&format!("{item}/required"))
        );
        assert_eq!(
            plain.pointer(&format!("{item}/properties/severity/enum")),
            merged.pointer(&format!("{item}/properties/severity/enum"))
        );
    }

    /// Asked only when there are criteria, and then of both voices in the
    /// spelling each one's statuses parse back from.
    #[test]
    fn criteria_are_asked_only_when_added_and_parse_back() {
        use crate::model::{Implementation, Mark, Review};
        assert!(implementation()["properties"].get("criteria").is_none());
        assert!(review()["properties"].get("criteria").is_none());
        for (voice, met) in [
            (CriteriaVoice::Author, "done"),
            (CriteriaVoice::Reviewer, "met"),
        ] {
            let schema = with_criteria(review(), voice);
            let statuses =
                &schema["properties"]["criteria"]["items"]["properties"]["status"]["enum"];
            for status in statuses.as_array().unwrap() {
                assert!(Mark::parse_lenient(status.as_str().unwrap()).is_some());
            }
            assert_eq!(Some(Mark::Met), Mark::parse_lenient(met));
        }
        let work: Implementation = serde_json::from_value(json!({
            "criteria": [{"number": 1, "status": "needs_person", "reason": "a device"}]
        }))
        .unwrap();
        assert_eq!(Mark::NeedsPerson, work.criteria[0].status);
        let review: Review = serde_json::from_value(json!({
            "verdict": "approve", "next_action": "merge", "summary": "", "findings": [],
            "criteria": [{"number": 2, "status": "not_met", "reason": "no test"}]
        }))
        .unwrap();
        assert_eq!(Mark::NotMet, review.criteria[0].status);
    }

    /// The guard that was missing. A schema field can be added to the struct
    /// and forgotten in the schema, and every test still passes: the tests
    /// build the struct in Rust, so they never notice the model was never
    /// asked. That shipped once, as four bug-report fields the agents were
    /// never told about, which quietly did nothing.
    #[test]
    fn the_review_schema_asks_for_every_field_a_finding_holds() {
        use crate::model::Finding;

        let asked: Vec<String> = review()["properties"]["findings"]["items"]["properties"]
            .as_object()
            .expect("finding properties")
            .keys()
            .cloned()
            .collect();

        // Round-tripping a fully populated Finding names every field serde
        // knows about, without repeating the list here to drift out of date.
        let populated = Finding {
            problem: Some("p".into()),
            reproduction: Some("r".into()),
            impact: Some("i".into()),
            expected: Some("e".into()),
            upstream: Some(crate::model::Upstream::default()),
            ..Finding::default()
        };
        let held: Vec<String> = serde_json::to_value(&populated)
            .expect("serialisable")
            .as_object()
            .expect("object")
            .keys()
            .cloned()
            .collect();

        for field in &held {
            assert!(
                asked.contains(field),
                "a Finding holds `{field}` and the schema never asks for it, so the model will \
                 not fill it and the code reading it will always see nothing"
            );
        }
    }

    /// The same guard for the second look: its findings are `review()`'s
    /// items, and its rulings have to ask for every field a ruling holds.
    #[test]
    fn the_recheck_schema_asks_for_every_field_a_finding_and_a_ruling_hold() {
        use crate::model::{RecheckRuling, Ruling};

        assert_eq!(
            review()["properties"]["findings"]["items"],
            recheck()["properties"]["findings"]["items"],
            "a second look's findings are first look findings"
        );

        let asked: Vec<String> = recheck()["properties"]["rulings"]["items"]["properties"]
            .as_object()
            .expect("ruling properties")
            .keys()
            .cloned()
            .collect();
        let held: Vec<String> = serde_json::to_value(RecheckRuling {
            index: 1,
            outcome: Ruling::Open,
            reasoning: "r".into(),
        })
        .expect("serialisable")
        .as_object()
        .expect("object")
        .keys()
        .cloned()
        .collect();
        for field in &held {
            assert!(
                asked.contains(field),
                "a ruling holds `{field}`, unasked for"
            );
        }
    }

    /// Every outcome the schema offers is one the parser reads back.
    #[test]
    fn the_recheck_outcome_enum_matches_the_parser() {
        use crate::model::Ruling;

        let offered = recheck()["properties"]["rulings"]["items"]["properties"]["outcome"]["enum"]
            .as_array()
            .expect("an enum")
            .clone();
        assert_eq!(3, offered.len());
        for value in offered {
            let word = value.as_str().expect("a word");
            assert!(
                Ruling::parse_lenient(word).is_some(),
                "{word} is offered and cannot be read back"
            );
        }
    }

    /// The same guard for the check-in exchange. A field added to the struct
    /// and forgotten in the schema is one the model is never asked for, so the
    /// code reading it always sees nothing: an `unambiguous` that is never
    /// filled would default false and answer every comment in words.
    #[test]
    fn the_checkin_schema_asks_for_every_field_a_verdict_holds() {
        use crate::model::{Ask, CommentVerdict};

        let asked: Vec<String> = checkin()["properties"]["verdicts"]["items"]["properties"]
            .as_object()
            .expect("verdict properties")
            .keys()
            .cloned()
            .collect();

        let populated = CommentVerdict {
            ref_id: "c1".into(),
            ask: Ask::Decline,
            request: "r".into(),
            reasoning: "w".into(),
            unambiguous: true,
            new_issue_title: Some("t".into()),
            new_issue_body: Some("b".into()),
        };
        let held: Vec<String> = serde_json::to_value(&populated)
            .expect("serialisable")
            .as_object()
            .expect("object")
            .keys()
            .cloned()
            .collect();

        for field in &held {
            assert!(
                asked.contains(field),
                "a CommentVerdict holds `{field}` and the schema never asks for it, so the model \
                 will not fill it and the code reading it will always see nothing"
            );
        }
    }

    /// The same guard for the split exchange. A part field added to the struct
    /// and forgotten here is one the model is never asked for, so a slice would
    /// arrive with no files and carry nothing.
    #[test]
    fn the_split_schemas_ask_for_every_field_they_hold() {
        use crate::model::{SplitCheck, SplitPart, SplitProposal};

        let cases: Vec<(&str, Value, serde_json::Value)> = vec![
            (
                "SplitProposal",
                split_proposal()["properties"].clone(),
                serde_json::to_value(SplitProposal::default()).expect("serialisable"),
            ),
            (
                "SplitPart",
                split_proposal()["properties"]["parts"]["items"]["properties"].clone(),
                serde_json::to_value(SplitPart::default()).expect("serialisable"),
            ),
            (
                "SplitCheck",
                split_check()["properties"].clone(),
                serde_json::to_value(SplitCheck::default()).expect("serialisable"),
            ),
        ];
        for (what, asked, held) in cases {
            let asked: Vec<String> = asked
                .as_object()
                .expect("properties")
                .keys()
                .cloned()
                .collect();
            for field in held.as_object().expect("object").keys() {
                assert!(
                    asked.contains(field),
                    "a {what} holds `{field}` and the schema never asks for it, so the code \
                     reading it will always see nothing"
                );
            }
        }
    }

    /// A slice with no files carries nothing, so the one field that decides
    /// what a part is has to be spelled as nullable rather than left out.
    #[test]
    fn a_split_part_may_carry_no_files_without_omitting_the_field() {
        let types = split_proposal()["properties"]["parts"]["items"]["properties"]["files"]["type"]
            .to_string();
        assert!(types.contains("null"), "files must accept null: {types}");
    }

    /// Every value the schema offers has to be one the parser accepts, or an
    /// answer that matched the schema exactly is thrown away.
    #[test]
    fn the_checkin_ask_enum_matches_the_parser() {
        use crate::model::Ask;

        for schema in [
            checkin()["properties"]["verdicts"]["items"]["properties"]["ask"].clone(),
            checkin_check()["properties"]["checks"]["items"]["properties"]["ask"].clone(),
        ] {
            for value in schema["enum"].as_array().expect("an enum") {
                let text = value.as_str().expect("a string");
                assert!(
                    Ask::parse_lenient(text).is_some(),
                    "the schema offers `{text}` and the parser refuses it"
                );
            }
        }
    }

    /// The same guard for the implementation exchange, where a forgotten field
    /// means a pull request body with an empty section in it and nobody the
    /// wiser.
    #[test]
    fn the_implementation_schema_asks_for_every_field_it_holds() {
        use crate::model::Implementation;

        let asked: Vec<String> = implementation()["properties"]
            .as_object()
            .expect("properties")
            .keys()
            .cloned()
            .collect();

        let populated = Implementation {
            notes: Some("n".into()),
            ..Implementation::default()
        };
        let held: Vec<String> = serde_json::to_value(&populated)
            .expect("serialisable")
            .as_object()
            .expect("object")
            .keys()
            .cloned()
            .collect();

        for field in &held {
            assert!(
                asked.contains(field),
                "an Implementation holds `{field}` and the schema never asks for it, so the \
                 pull request body will always be missing that part"
            );
        }
    }

    /// Same guard for the other direction of the same exchange.
    #[test]
    fn the_response_schema_asks_for_every_field_a_disposition_holds() {
        use crate::model::{Action, Disposition};

        let asked: Vec<String> = response()["properties"]["dispositions"]["items"]["properties"]
            .as_object()
            .expect("disposition properties")
            .keys()
            .cloned()
            .collect();

        let populated = Disposition {
            title: "t".into(),
            file: "f".into(),
            action: Action::Fixed,
            reasoning: "r".into(),
            new_issue_title: Some("t".into()),
            new_issue_body: Some("b".into()),
        };
        let held: Vec<String> = serde_json::to_value(&populated)
            .expect("serialisable")
            .as_object()
            .expect("object")
            .keys()
            .cloned()
            .collect();

        for field in &held {
            assert!(
                asked.contains(field),
                "a Disposition holds `{field}`, unasked for"
            );
        }
    }

    /// The implementor is asked for a dependency's defect in the shape it is
    /// read back in, and a review that only posts is not asked at all.
    #[test]
    fn upstream_is_asked_where_it_is_acted_on() {
        use crate::model::{Implementation, Review};
        let asked = with_upstream(implementation());
        let item = &asked["properties"]["upstream"]["items"]["properties"];
        let work: Implementation = serde_json::from_value(json!({
            "upstream": [{
                "package": "widget", "repository": "https://github.com/acme/widget",
                "version": "1.2.3", "title": "t", "problem": "p", "reproduction": "r",
                "expected": "e", "workaround": null
            }]
        }))
        .unwrap();
        let held = serde_json::to_value(&work.upstream[0]).unwrap();
        for field in held.as_object().unwrap().keys() {
            assert!(
                item.get(field).is_some(),
                "an UpstreamBug holds `{field}`, unasked for"
            );
        }
        assert_eq!(
            "acme",
            crate::upstream::Target::parse(&work.upstream[0].upstream.repository)
                .unwrap()
                .owner
        );
        assert!(implementation()["properties"].get("upstream").is_none());

        let posted = without_upstream(review());
        let finding = &posted["properties"]["findings"]["items"];
        assert!(finding["properties"].get("upstream").is_none());
        assert!(!finding["required"].to_string().contains("upstream"));
        assert!(!finding.to_string().contains("upstream is set"));
        let review: Review = serde_json::from_value(json!({
            "verdict": "approve", "next_action": "merge", "summary": "", "findings": [{
                "severity": "non-blocking", "title": "t", "detail": "d", "file": "",
                "in_scope": false, "problem": "p", "reproduction": null, "impact": null,
                "expected": null, "upstream": {"package": "widget", "repository": "", "version": ""}
            }]
        }))
        .unwrap();
        assert_eq!(
            "widget",
            review.findings[0].upstream.as_ref().unwrap().package
        );
    }

    #[test]
    fn objects_forbid_additional_properties() {
        for (name, schema) in all() {
            for (path, node) in walk(name, &schema) {
                assert_eq!(
                    Some(false),
                    node["additionalProperties"].as_bool(),
                    "{path} allows additional properties"
                );
            }
        }
    }

    #[test]
    fn optional_fields_are_spelled_as_nullable() {
        let item = &response()["properties"]["dispositions"]["items"];
        for field in ["new_issue_title", "new_issue_body"] {
            let types = item["properties"][field]["type"].to_string();
            assert!(types.contains("null"), "{field} must accept null: {types}");
        }
    }

    /// The re-litigation guard hashes a refutation by title *and* file. If the
    /// disposition cannot carry the file, the key it records can never match
    /// the key the next round's finding hashes to, and the guard is dead code.
    #[test]
    fn a_disposition_carries_the_file_so_the_ledger_key_can_match() {
        let props = response()["properties"]["dispositions"]["items"]["properties"].clone();
        assert!(
            props.get("file").is_some(),
            "dispositions must carry a file"
        );
    }

    #[test]
    fn severity_and_verdict_enums_match_the_parser() {
        use crate::model::{Severity, Verdict};
        let sev =
            review()["properties"]["findings"]["items"]["properties"]["severity"]["enum"].clone();
        for value in sev.as_array().unwrap() {
            assert!(
                Severity::parse_lenient(value.as_str().unwrap()).is_some(),
                "schema offers {value} but the parser rejects it"
            );
        }
        let verdicts = review()["properties"]["verdict"]["enum"].clone();
        for value in verdicts.as_array().unwrap() {
            assert!(Verdict::parse_lenient(value.as_str().unwrap()).is_some());
        }
    }

    #[test]
    fn triage_enums_match_the_parser() {
        use crate::model::{Complexity, Risk};
        let item = &triage()["properties"]["issues"]["items"]["properties"];
        for value in item["complexity"]["enum"].as_array().unwrap() {
            assert!(Complexity::parse_lenient(value.as_str().unwrap()).is_some());
        }
        for value in item["risk"]["enum"].as_array().unwrap() {
            assert!(Risk::parse_lenient(value.as_str().unwrap()).is_some());
        }
    }

    #[test]
    fn response_action_enum_matches_the_parser() {
        use crate::model::Action;
        let actions = response()["properties"]["dispositions"]["items"]["properties"]["action"]
            ["enum"]
            .clone();
        for value in actions.as_array().unwrap() {
            assert!(Action::parse_lenient(value.as_str().unwrap()).is_some());
        }
    }
}

//! THE LOOP. One agent run, start to finish:
//!
//!   system prompt + ticket  ->  model  ->  tool calls  ->  results  ->  model  ...
//!
//! until the model calls a terminal tool (-> `Outcome`), or we run out of turns.
//!
//! Stateless by design: everything comes in through `RoleSpec` + `RunInput`,
//! everything goes out through the returned `Outcome` and the event callback.
//! Nothing here touches the board; the orchestrator applies the outcome.
//!
//! Feedback the loop gives the model, besides tool results (cheap,
//! deterministic sensors first, and a skeptical separate reviewer, because a
//! model is a poor judge of its own work):
//! - the project's checks, run before turn 1 (baseline) for coder and reviewer;
//! - a gate: `submit_for_review` is refused while a check that passed at
//!   baseline fails;
//! - on the coder's submit, a red-green proof that the new tests catch the
//!   change (`tdd.rs`), recorded with the outcome;
//! - a nudge when the model repeats the same call or the same mistake, or replies
//!   with plain text;
//! - when the conversation nears the model's window, the older turns are
//!   replaced by the model's own summary of them (`compact`), else old tool
//!   output is elided.

use std::time::{Duration, Instant};

use serde::Serialize;

use crate::config::Compaction;
use crate::llm::{ChatResponse, Delta, ModelError, ModelErrorKind, Msg, Provider, ToolCall, ToolSpec, Usage};
use crate::roles::RoleSpec;
use crate::tdd;
use crate::tools::shell::run_shell;
use crate::tools::{ToolCtx, ToolResult, truncate};
use crate::workflow::{Outcome, Response, ResponseStatus, Role};

/// Everything the agent may know, besides its role prompt and the repo.
#[derive(Default)]
pub struct RunInput {
    /// The ticket file, verbatim.
    pub ticket_markdown: String,
    /// Extra material, e.g. ("Diff", "...") for the reviewer.
    pub attachments: Vec<(String, String)>,
    /// Screenshots to show a vision model up front.
    pub images: Vec<NamedImage>,
    /// Blocking review items (`B1`...) the coder's submit must answer.
    pub open_items: Vec<String>,
    /// Coder only: prove the new tests catch the change on submit (`tdd.rs`).
    pub red_green: Option<tdd::Plan>,
}

/// A PNG with a name for the model, e.g. ("home (before)", bytes).
pub type NamedImage = (String, Vec<u8>);

/// Live progress, for the UI and the run transcript.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    Turn {
        n: u32,
    },
    Text {
        text: String,
    },
    /// Reasoning-model thinking, streamed live.
    Thinking {
        text: String,
    },
    ToolCall {
        name: String,
        arguments: String,
    },
    ToolOutput {
        name: String,
        output: String,
    },
    Usage(Usage),
    /// The exact prompt and input, logged at the start of each run (transcript only).
    Started {
        system_prompt: String,
        input: String,
    },
    /// The loop stepped in (a nudge, a refused submit, elided output...), so
    /// retros can count how often each harness component fires.
    Harness {
        kind: Harness,
        note: String,
    },
}

/// Ways the loop steps in. Each one encodes an assumption about what the
/// model can't do alone; the retro counts them to see which still pay off.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Harness {
    /// Replied with plain text instead of a tool call.
    TextNudge,
    /// Made the same call, or got the same error from a tool, 3 times in a row.
    RepeatNudge,
    /// A turn-budget note (check-in, wrap-up, last turn).
    Budget,
    /// The older turns were replaced by the model's summary of them.
    Compacted,
    /// Old tool output was elided to fit the context window.
    Elided,
    /// Submit refused: blocking review items not answered.
    ItemsUnanswered,
    /// Submit refused: a check that passed before the change fails now.
    ChecksBroken,
    /// Submit refused: a merge/rebase half done, or conflict markers left.
    GitUnfinished,
    /// Submit refused once: a named page failed on the after side.
    ShotsBroken,
    /// Submit refused once: a fix nobody looked at since the last edit.
    NotLookedAt,
    /// The model server was unreachable; waiting before asking again.
    ModelRetry,
    /// The model server takes only so many requests at once (`max_concurrent`);
    /// this run is queued behind others. Also tells the watchdog it is alive.
    ModelQueue,
}

const NUDGE: &str = "Reminder: plain text does nothing. Continue the work with tools, \
                     and finish by calling exactly one of your terminal tools.";
const REPEAT_NUDGE: &str = "You have made the same call 3 times in a row; the result won't change. \
                            Try a different approach, or finish with one of your terminal tools.";
const BAD_CALL_NUDGE: &str = "Your last tool call couldn't be read: its arguments weren't valid JSON. \
                              Make the call again, shorter, with complete JSON.";
/// How often one turn asks again after a tool call nobody could read.
const MAX_BAD_CALLS: usize = 2;
const MAX_TOOL_OUTPUT: usize = 30_000;
/// Screenshots kept in the conversation; older ones are replaced by a note.
const MAX_IMAGES: usize = 3;
/// How many turns before the limit the agent is told to wrap up.
pub(crate) const WRAP_UP_TURNS: u32 = 3;
/// Assumed context window when the model config doesn't say.
const DEFAULT_CONTEXT_TOKENS: u32 = 128_000;
/// Rough size of a token, for budgeting without a tokenizer.
pub(crate) const CHARS_PER_TOKEN: usize = 4;
/// The most recent tool outputs are never elided.
const KEEP_RECENT_OUTPUTS: usize = 6;
/// Seconds to wait before each retry when the model server is unreachable
/// (about three minutes in all), then the ticket goes back and the project waits.
pub const MODEL_RETRY_SECS: &[u64] = &[2, 5, 10, 20, 30, 60, 60];
/// Output of a failing check shown to the model.
const CHECK_OUTPUT: usize = 4_000;

/// Run one agent to completion: prompt the model, execute its tool calls, and return the `Outcome` it finished with.
pub fn run(
    spec: &RoleSpec,
    input: &RunInput,
    llm: &dyn Provider,
    ctx: &ToolCtx,
    max_turns: u32,
    on_event: &mut dyn FnMut(AgentEvent),
) -> Outcome {
    let mut user = format!("# Ticket\n\n{}", input.ticket_markdown);
    for (title, body) in &input.attachments {
        user.push_str(&format!("\n\n# {title}\n\n{body}"));
    }

    // The project's setup first (e.g. `npm ci`): a new worktree has no packages,
    // so every check would fail there for that reason alone.
    let setup = ctx.preview.setup.trim();
    if !spec.checks.is_empty() && !setup.is_empty() {
        let ran = run_checks(&[setup.to_string()], ctx, on_event);
        if ran.iter().any(|c| !c.passed) {
            user.push_str(&format!("\n\n# The project's setup failed here\n\n{}", report(&ran)));
        }
    }

    // 0. Baseline: run the project's checks before any change, so the model
    //    starts from facts and pre-existing failures are known up front.
    let baseline = run_checks(&spec.checks, ctx, on_event);
    if !baseline.is_empty() {
        let title = if spec.role == Role::Coder { "Checks before your change" } else { "Checks on this branch" };
        user.push_str(&format!("\n\n# {title}\n\n{}", report(&baseline)));
    }
    if ctx.cancelled() {
        return Outcome::Cancelled;
    }
    user.push_str(&format!(
        "\n\n# Budget\n\nYou have {max_turns} turns (model replies) for this run. A run that \
         reaches the limit without a terminal tool is lost, so finish with turns to spare."
    ));

    on_event(AgentEvent::Started { system_prompt: spec.system_prompt.clone(), input: user.clone() });
    let mut msgs = vec![Msg::System(spec.system_prompt.clone()), Msg::User(user)];
    let tools = spec.toolbox.specs();
    let terminal_tools = spec.toolbox.terminal_specs();
    let vision = llm.vision();
    if vision && !input.images.is_empty() {
        let names: Vec<&str> = input.images.iter().map(|(n, _)| n.as_str()).collect();
        msgs.push(Msg::UserImages {
            text: format!("Screenshots, in order: {}", names.join(", ")),
            images: input.images.iter().map(|(_, png)| png.clone()).collect(),
        });
    }
    // Context budget: past ~70% of the window, elide old tool output down to
    // ~50% in one step, and keep any single output well under the window.
    let window_chars = llm.context_tokens().unwrap_or(DEFAULT_CONTEXT_TOKENS) as usize * CHARS_PER_TOKEN;
    let high_water_chars = window_chars / 10 * 7;
    let target_chars = window_chars / 2;
    let max_output = MAX_TOOL_OUTPUT.min(window_chars / 8);
    let mut last_call = (String::new(), String::new());
    let mut repeats = 0;
    let mut last_error = None;
    let mut same_errors = 0;
    let mut shots_refused = false;
    let mut look = LastLook::default();

    for turn in 1..=max_turns {
        if ctx.cancelled() {
            return Outcome::Cancelled;
        }
        on_event(AgentEvent::Turn { n: turn });
        let last = turn == max_turns;
        if let Some(note) = budget_note(turn, max_turns) {
            on_event(AgentEvent::Harness { kind: Harness::Budget, note: format!("turn {turn} of {max_turns}") });
            msgs.push(Msg::User(note));
        }
        if spec.compaction == Compaction::Summary {
            match compact(spec, llm, &mut msgs, high_water_chars, ctx, on_event) {
                Ok(0) => {}
                Ok(n) => on_event(AgentEvent::Harness {
                    kind: Harness::Compacted,
                    note: format!("{n} older messages replaced by a summary"),
                }),
                Err(outcome) => return *outcome,
            }
        }
        // Also the fallback when there was nothing to sum up, or it didn't help enough.
        let elided = elide_old_outputs(&mut msgs, high_water_chars, target_chars);
        if elided > 0 {
            on_event(AgentEvent::Harness { kind: Harness::Elided, note: format!("{elided} old tool outputs") });
        }

        // 1. Ask the model (waiting out a server that is down or restarting).
        // On the last turn only the terminal tools are offered, so a run that
        // did the work isn't lost to one more look around.
        let offered = if last && !terminal_tools.is_empty() { &terminal_tools } else { &tools };
        let resp = match ask_model(spec, llm, &msgs, offered, ctx, on_event) {
            Ok(r) => r,
            Err(outcome) => return *outcome,
        };
        on_event(AgentEvent::Usage(resp.usage.clone()));
        msgs.push(Msg::Assistant { text: resp.text.clone(), tool_calls: resp.tool_calls.clone() });

        // 2. No tool calls? Nudge and go again.
        if resp.tool_calls.is_empty() {
            on_event(AgentEvent::Harness { kind: Harness::TextNudge, note: String::new() });
            msgs.push(Msg::User(NUDGE.into()));
            continue;
        }

        // 3. Run each tool call; a terminal tool ends the run.
        let mut stuck = None;
        for call in &resp.tool_calls {
            on_event(AgentEvent::ToolCall { name: call.name.clone(), arguments: call.arguments.clone() });
            let this_call = (call.name.clone(), call.arguments.trim().to_string());
            repeats = if this_call == last_call { repeats + 1 } else { 1 };
            last_call = this_call;
            if repeats == 3 {
                stuck = Some(REPEAT_NUDGE.to_string());
            }

            let result = spec.toolbox.run(call, ctx);
            // Rewording a call that is refused for the same reason each time is
            // a loop too, although no two calls are alike.
            let error = match &result {
                ToolResult::Output(out) if out.starts_with("error:") => Some((call.name.clone(), out.clone())),
                _ => None,
            };
            same_errors = if error.is_some() && error == last_error { same_errors + 1 } else { 1 };
            if same_errors == 3 && stuck.is_none() {
                stuck = error.as_ref().map(|(name, why)| same_error_nudge(name, why));
            }
            last_error = error;

            match result {
                ToolResult::Finish(mut outcome) => {
                    if let Outcome::SubmitForReview { responses, screenshots, .. } = &outcome {
                        let refusal = match (unanswered(&input.open_items, responses), unfinished_git(ctx)) {
                            (Some(r), _) => Some((Harness::ItemsUnanswered, r)),
                            (None, Some(r)) => Some((Harness::GitUnfinished, r)),
                            (None, None) if !last && look.is_due(responses, !screenshots.is_empty()) => {
                                Some((Harness::NotLookedAt, look.refuse(responses)))
                            }
                            (None, None) => {
                                format_tree(&spec.format, ctx, on_event);
                                gate(&baseline, ctx, on_event).map(|r| (Harness::ChecksBroken, r))
                            }
                        };
                        if let Some((kind, refusal)) = refusal {
                            on_event(AgentEvent::Harness { kind, note: String::new() });
                            // Refused on the last turn there is no turn left to fix it in:
                            // hand the work on to a fresh run, as an out-of-turns escalation
                            // would, instead of sending red work to review or losing it.
                            if last && let Outcome::SubmitForReview { work_log, .. } = &outcome {
                                return out_of_turns_handoff(spec.role, work_log, &refusal);
                            }
                            reply(&mut msgs, call, refusal, on_event);
                            continue;
                        }
                    }
                    if ctx.cancelled() {
                        return Outcome::Cancelled; // stopped mid-gate: the checks didn't finish
                    }
                    if let Outcome::SubmitForReview { screenshots, shots, .. } = &mut outcome {
                        *shots = take_screenshots(screenshots, ctx, on_event);
                        if let Some(refusal) = broken_shots(shots).filter(|_| !shots_refused && !last) {
                            shots_refused = true;
                            on_event(AgentEvent::Harness { kind: Harness::ShotsBroken, note: String::new() });
                            reply(&mut msgs, call, refusal, on_event);
                            continue;
                        }
                    }
                    if ctx.cancelled() {
                        return Outcome::Cancelled;
                    }
                    // Red-green: do the new tests fail on the code from before the change?
                    if let Outcome::SubmitForReview { proof, .. } = &mut outcome {
                        *proof = input.red_green.as_ref().map(|plan| {
                            let (green, broken): (Vec<&Check>, Vec<&Check>) = baseline.iter().partition(|c| c.passed);
                            let names = |some: Vec<&Check>| some.iter().map(|c| c.command.clone()).collect::<Vec<_>>();
                            on_event(AgentEvent::ToolCall {
                                name: "red-green".into(),
                                arguments: "new tests vs. the old code".into(),
                            });
                            let p = tdd::prove(plan, &names(green), &names(broken), ctx);
                            on_event(AgentEvent::ToolOutput { name: "red-green".into(), output: p.line() });
                            p
                        });
                    }
                    // What the work was grounded in, for the reviewer and the human.
                    let sources = ctx.web.sources();
                    if !sources.is_empty() {
                        let list = sources.iter().map(|s| format!("- {s}")).collect::<Vec<_>>().join("\n");
                        match &mut outcome {
                            Outcome::SubmitForReview { work_log: text, .. } | Outcome::Approve { notes: text, .. } => {
                                text.push_str(&format!("\n\nWeb pages read:\n{list}"));
                            }
                            _ => {}
                        }
                    }
                    if let Outcome::Escalate(e) = &mut outcome {
                        e.raised_by = Some(spec.role);
                    }
                    return outcome;
                }
                ToolResult::Output(out) => {
                    look.after(&call.name, !out.starts_with("error"));
                    reply(&mut msgs, call, truncate(&out, max_output), on_event)
                }
                ToolResult::Image { text, png } => {
                    look.after(&call.name, true);
                    let mut text = truncate(&text, max_output);
                    if !vision {
                        // Otherwise text-only models go looking for the PNG to "view" it.
                        text.push_str(
                            "\n(You can't view images, so the screenshot isn't shown to you. \
                             Judge the page from the text report above.)",
                        );
                    }
                    reply(&mut msgs, call, text, on_event);
                    // Tool messages are text-only in the OpenAI format: the
                    // picture follows as a user turn, for models that can see.
                    if vision {
                        msgs.push(Msg::UserImages {
                            text: format!("The screenshot from that {} call:", call.name),
                            images: vec![png],
                        });
                        forget_old_images(&mut msgs);
                    }
                }
            }
        }
        // User turns go after all of this turn's tool results.
        if let Some(nudge) = stuck {
            on_event(AgentEvent::Harness { kind: Harness::RepeatNudge, note: last_call.0.clone() });
            msgs.push(Msg::User(nudge));
        }
    }
    Outcome::Failed { error: format!("no result after {max_turns} turns") }
}

fn same_error_nudge(tool: &str, why: &str) -> String {
    format!(
        "`{tool}` has failed 3 times in a row for the same reason, whatever else you changed:\n{}\n\
         Change exactly what it names, or do without this call.",
        truncate(why, 500)
    )
}

/// One model call. A server that is unreachable (down, restarting, loading
/// the model) is retried with growing waits; each wait is announced, which
/// also tells the orchestrator's watchdog the run is alive. When the waiting
/// is used up, or the problem won't pass by itself, the run ends with the
/// outcome that says so.
pub(crate) fn ask_model(
    spec: &RoleSpec,
    llm: &dyn Provider,
    msgs: &[Msg],
    tools: &[ToolSpec],
    ctx: &ToolCtx,
    on_event: &mut dyn FnMut(AgentEvent),
) -> Result<ChatResponse, Box<Outcome>> {
    let mut waits = 0;
    let mut retried_plain = false;
    let mut bad_calls = 0;
    let mut msgs = std::borrow::Cow::Borrowed(msgs);
    loop {
        // A server with a request limit: queue for a slot, held for the whole reply
        // (and freed when `_slot` drops, whatever happens). Each "waiting" note
        // is a sign of life for the watchdog; a stop ends the wait.
        let Some(slot) = llm.acquire(&|| ctx.cancelled(), &mut |note| {
            on_event(AgentEvent::Harness { kind: Harness::ModelQueue, note: note.to_string() })
        }) else {
            return Err(Box::new(Outcome::Cancelled));
        };
        let mut stream = |d: Delta| match d {
            Delta::Text(t) => on_event(AgentEvent::Text { text: t.to_string() }),
            Delta::Thinking(t) => on_event(AgentEvent::Thinking { text: t.to_string() }),
        };
        let reply = llm.chat(&msgs, tools, &mut stream);
        drop(slot); // not while waiting to retry
        let err = match reply {
            Ok(r) => return Ok(r),
            Err(e) => e,
        };
        if ctx.cancelled() {
            return Err(Box::new(Outcome::Cancelled));
        }
        let error = format!("{err:#}");
        match ModelError::kind_of(&err) {
            Some(ModelErrorKind::Unreachable) => {
                let Some(&secs) = spec.retry_secs.get(waits) else {
                    return Err(Box::new(Outcome::ModelProblem { kind: ModelErrorKind::Unreachable, error }));
                };
                waits += 1;
                let short: String = error.chars().take(150).collect();
                let note = format!("model server unreachable; retry {waits} in {secs}s ({short})");
                on_event(AgentEvent::Harness { kind: Harness::ModelRetry, note });
                if !wait(Duration::from_secs(secs), ctx) {
                    return Err(Box::new(Outcome::Cancelled));
                }
            }
            Some(kind @ (ModelErrorKind::Auth | ModelErrorKind::UnknownModel | ModelErrorKind::NotConfigured)) => {
                return Err(Box::new(Outcome::ModelProblem { kind, error }));
            }
            Some(ModelErrorKind::ContextTooLong) => {
                let name = llm.model_name();
                return Err(Box::new(Outcome::Failed {
                    error: format!(
                        "the conversation outgrew the model's context window ({error}). Use a model with a \
                         bigger window, raise `context_tokens` under [models.{name}] in Dibber's config.toml \
                         (or in Settings), or split the ticket"
                    ),
                }));
            }
            // Sent again unchanged, it would most likely go wrong the same way.
            Some(ModelErrorKind::BadToolCall) if bad_calls < MAX_BAD_CALLS => {
                bad_calls += 1;
                on_event(AgentEvent::Harness { kind: Harness::ModelRetry, note: "unreadable tool call".into() });
                if bad_calls == 1 {
                    msgs.to_mut().push(Msg::User(BAD_CALL_NUDGE.into()));
                }
            }
            Some(ModelErrorKind::BadToolCall) => {
                return Err(Box::new(Outcome::Failed {
                    error: format!("the model kept writing tool calls that can't be read: {error}"),
                }));
            }
            Some(ModelErrorKind::Other) => {
                return Err(Box::new(Outcome::Failed {
                    error: format!("the model server refused the request: {error}"),
                }));
            }
            // Not a classified failure (a garbled reply...): one more try, as before.
            None if !retried_plain => retried_plain = true,
            None => return Err(Box::new(Outcome::Failed { error: format!("model call failed: {error}") })),
        }
    }
}

/// Sleep for `total`, in short slices so a stop is noticed at once.
/// False = the run was cancelled meanwhile.
fn wait(total: Duration, ctx: &ToolCtx) -> bool {
    let end = Instant::now() + total;
    while !ctx.cancelled() {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        std::thread::sleep(left.min(Duration::from_millis(250)));
    }
    false
}

/// The last turn's submit was refused: the run's handoff, raised as the
/// coder's own escalation so the orchestrator can carry it on in a fresh run.
fn out_of_turns_handoff(role: Role, work_log: &str, refusal: &str) -> Outcome {
    let why = refusal.trim_start_matches("error: ").lines().next().unwrap_or_default();
    Outcome::Escalate(crate::escalation::Escalation {
        summary: format!(
            "Ran out of turns before the checks passed. {why}\n\nThe run's own notes: {}",
            work_log.trim()
        ),
        decision: "Carry on with this ticket in a fresh run?".into(),
        options: vec![crate::escalation::Choice::new("Carry on", "A fresh run picks up the work in progress", None)],
        assumptions: vec![],
        raised_by: Some(role),
        repeats: 0,
    })
}

/// What the model is told about its turn budget at this turn, if anything:
/// a check-in two-thirds of the way, a wrap-up near the end, and the last turn.
fn budget_note(turn: u32, max_turns: u32) -> Option<String> {
    if turn == max_turns && max_turns > 1 {
        return Some(
            "Last turn: only your terminal tools are available now. Submit only if the checks \
             pass; state plainly what is unverified. If the work is unfinished or a check fails, \
             call `escalate` with what is done and what is left: a fresh run carries it on."
                .into(),
        );
    }
    if max_turns <= WRAP_UP_TURNS * 2 {
        return None;
    }
    if turn == max_turns - WRAP_UP_TURNS {
        return Some(format!(
            "Budget: only {WRAP_UP_TURNS} turns left. Stop exploring and finish now with one of your \
             terminal tools. If the work won't pass its checks in time, call `escalate` with what is \
             done and what is left, and a fresh run carries it on."
        ));
    }
    if turn == max_turns * 2 / 3 {
        return Some(format!(
            "Budget check: this is turn {turn} of {max_turns}. If the acceptance scenarios (and any \
             blocking review items) already have evidence, finish now; list polish as follow-ups \
             instead of doing it. Otherwise, do only what is left to get that evidence."
        ));
    }
    None
}

/// A tool's result goes back to the model (and to the UI/transcript).
/// Before/after screenshots of the pages the coder named, or on a fix round
/// that named none, of the pages named last time. No model involved.
fn take_screenshots(
    named: &[crate::shots::ShotRequest],
    ctx: &ToolCtx,
    on_event: &mut dyn FnMut(AgentEvent),
) -> Vec<crate::shots::Shot> {
    let Some(plan) = &ctx.shots else { return vec![] };
    let requests =
        if named.is_empty() { crate::shots::last_requests(&plan.repo, &plan.ticket) } else { named.to_vec() };
    if requests.is_empty() {
        return vec![];
    }
    ctx.close_browser(); // the capture starts its own app server
    on_event(AgentEvent::Text { text: "\n\nCapturing before/after screenshots...\n".into() });
    let plan =
        crate::shots::Plan { requests, env: ctx.env.clone(), toolchain: ctx.toolchain.clone(), ..(**plan).clone() };
    crate::shots::capture(&plan, &ctx.cancel)
}

/// A screenshot that doesn't show the page as intended is no proof for the
/// product manager: send the submission back once to fix the page or the steps.
fn broken_shots(shots: &[crate::shots::Shot]) -> Option<String> {
    let broken: Vec<String> =
        shots.iter().filter(|s| s.after_failed()).map(|s| format!("- {}: {}", s.name, s.note)).collect();
    (!broken.is_empty()).then(|| {
        format!(
            "error: submit refused: these screenshots didn't show the page as intended on your branch:\n{}\n\n\
             Dibber opens each page in a fresh browser with no cookies or saved state, and does only the \
             steps you gave. If the page itself is broken, fix it. If the steps are wrong, check them with \
             check_page and submit again with corrected `screenshots`. If the change has nothing to show, \
             submit again with `screenshots` naming pages that still work.",
            broken.join("\n")
        )
    })
}

fn reply(msgs: &mut Vec<Msg>, call: &ToolCall, content: String, on_event: &mut dyn FnMut(AgentEvent)) {
    on_event(AgentEvent::ToolOutput { name: call.name.clone(), output: content.clone() });
    msgs.push(Msg::Tool { call_id: call.id.clone(), content });
}

/// One project check, run once.
pub struct Check {
    pub command: String,
    pub passed: bool,
    /// `exit code: N (took ...)` and the command's output.
    pub output: String,
}

/// Run each command in turn (all of them, even after a failure), stopping
/// only if `ctx` is cancelled.
pub fn run_checks(checks: &[String], ctx: &ToolCtx, on_event: &mut dyn FnMut(AgentEvent)) -> Vec<Check> {
    let mut out = vec![];
    for command in checks {
        if ctx.cancelled() {
            break;
        }
        on_event(AgentEvent::ToolCall { name: "check".into(), arguments: command.clone() });
        let output = run_shell(command, ctx, ctx.check_timeout(command)).unwrap_or_else(|e| format!("error: {e:#}"));
        on_event(AgentEvent::ToolOutput { name: "check".into(), output: output.clone() });
        out.push(Check { command: command.clone(), passed: output.starts_with("exit code: 0"), output });
    }
    out
}

/// Markdown for the model: one line per check, output only for failures.
fn report(checks: &[Check]) -> String {
    checks
        .iter()
        .map(|c| {
            if c.passed {
                format!("- `{}`: passed", c.command)
            } else {
                format!("- `{}`: FAILED\n\n```\n{}\n```", c.command, truncate(&c.output, CHECK_OUTPUT))
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Re-run the checks on submit. `Some(refusal)` if a check that passed at
/// baseline fails now; failures that were there before never block.
/// A fix-round submit must answer every open blocking review item.
fn unanswered(open: &[String], responses: &[Response]) -> Option<String> {
    let missing: Vec<&str> =
        open.iter().filter(|id| !responses.iter().any(|r| r.item.trim() == id.as_str())).map(String::as_str).collect();
    if missing.is_empty() {
        return None;
    }
    Some(format!(
        "error: submit refused. Answer every blocking review item in `responses`: {} \
         (status `fixed` with the evidence that it works now, or `disputed` with why it isn't a problem). \
         Then call submit_for_review again.",
        missing.join(", ")
    ))
}

/// Has the coder looked at the page since it last changed a file? "Fixed" said
/// from memory sent the same defect back three times.
#[derive(Default)]
struct LastLook {
    looked: bool,
    edited_since: bool,
    refused: bool,
}

impl LastLook {
    fn after(&mut self, tool: &str, ok: bool) {
        match tool {
            "check_page" if ok => (self.looked, self.edited_since) = (true, false),
            "edit_file" | "write_file" if ok => self.edited_since = true,
            _ => {}
        }
    }

    /// Only for review items said to be fixed, on work users can see. Once: the
    /// last edit may have been a test.
    fn is_due(&self, responses: &[Response], visible: bool) -> bool {
        let fixed = responses.iter().any(|r| r.status == ResponseStatus::Fixed);
        fixed && self.edited_since && !self.refused && (visible || self.looked)
    }

    fn refuse(&mut self, responses: &[Response]) -> String {
        self.refused = true;
        let fixed: Vec<&str> =
            responses.iter().filter(|r| r.status == ResponseStatus::Fixed).map(|r| r.item.trim()).collect();
        format!(
            "error: submit refused. You changed files and haven't looked at the page since. Check each item you \
             call fixed ({}) with check_page, in the place the review names and with a screenshot, and say in its \
             `evidence` what you saw. Then call submit_for_review again. If the last edit can't change what \
             users see, submit again as it is.",
            fixed.join(", ")
        )
    }
}

/// Dibber commits the worktree on submit (and finishes a merge it started):
/// refuse while conflict markers are left or git is mid-operation.
fn unfinished_git(ctx: &ToolCtx) -> Option<String> {
    let why = crate::git::unfinished_operation(&ctx.root).ok().flatten()?;
    Some(format!(
        "error: submit refused: {why} in your worktree. Resolve every conflict by editing the files so no \
         conflict markers are left, then call submit_for_review again."
    ))
}

/// Run the project's formatter over the worktree: a fix step, never a gate.
/// A formatter that fails changes nothing we depend on; the checks judge.
fn format_tree(format: &[String], ctx: &ToolCtx, on_event: &mut dyn FnMut(AgentEvent)) {
    for command in format {
        if ctx.cancelled() {
            return;
        }
        on_event(AgentEvent::ToolCall { name: "format".into(), arguments: command.clone() });
        let output = run_shell(command, ctx, ctx.check_timeout(command)).unwrap_or_else(|e| format!("error: {e:#}"));
        on_event(AgentEvent::ToolOutput { name: "format".into(), output });
    }
}

/// Install the project's packages and run its formatter, for files Dibber wrote
/// itself. Like `format_tree`, never a gate.
pub fn format_project(format: &[String], ctx: &ToolCtx) {
    install_packages(ctx);
    format_tree(format, ctx, &mut |_| {});
}

/// The project's setup, such as `npm ci`, in a worktree no agent has worked in.
/// If it fails, what needs the packages says so.
pub fn install_packages(ctx: &ToolCtx) {
    let setup = ctx.preview.setup.trim();
    if !setup.is_empty() {
        let _ = run_shell(setup, ctx, ctx.check_timeout(setup));
    }
}

/// Run the project's checks once (no events). (all passed, markdown report).
pub fn run_project_checks(checks: &[String], ctx: &ToolCtx) -> (bool, String) {
    let done = run_checks(checks, ctx, &mut |_| {});
    (done.iter().all(|c| c.passed), report(&done))
}

fn gate(baseline: &[Check], ctx: &ToolCtx, on_event: &mut dyn FnMut(AgentEvent)) -> Option<String> {
    let was_green: Vec<String> = baseline.iter().filter(|c| c.passed).map(|c| c.command.clone()).collect();
    if was_green.is_empty() {
        return None;
    }
    let broken: Vec<Check> = run_checks(&was_green, ctx, on_event).into_iter().filter(|c| !c.passed).collect();
    if broken.is_empty() || ctx.cancelled() {
        return None;
    }
    Some(format!(
        "error: submit refused. These checks passed before your change and fail now:\n\n{}\n\n\
         Fix the cause (don't weaken or delete tests), run the check yourself until it passes, \
         then call submit_for_review again. If you cannot make it pass, call `escalate`.",
        report(&broken)
    ))
}

fn msg_chars(m: &Msg) -> usize {
    match m {
        Msg::System(s) | Msg::User(s) => s.len(),
        Msg::UserImages { text, .. } => text.len(),
        Msg::Assistant { text, tool_calls } => text.len() + tool_calls.iter().map(|c| c.arguments.len()).sum::<usize>(),
        Msg::Tool { content, .. } => content.len(),
    }
}

/// Past the high-water mark? Replace the oldest tool outputs (never the last
/// few) with a one-line note, all at once, until the conversation is down to
/// `target_chars`. Doing it in one big step means early messages change rarely,
/// so the server's prompt cache stays valid between elisions. The model can
/// re-run a tool if it needs an output again. Returns how many it elided.
fn elide_old_outputs(msgs: &mut [Msg], high_water_chars: usize, target_chars: usize) -> usize {
    let total: usize = msgs.iter().map(msg_chars).sum();
    if total <= high_water_chars {
        return 0;
    }
    let mut excess = total.saturating_sub(target_chars);
    let outputs: Vec<usize> = msgs
        .iter()
        .enumerate()
        .filter(|(_, m)| matches!(m, Msg::Tool { content, .. } if !content.starts_with(ELIDED)))
        .map(|(i, _)| i)
        .collect();
    let old = outputs.len().saturating_sub(KEEP_RECENT_OUTPUTS);
    let mut elided = 0;
    for &i in &outputs[..old] {
        if excess == 0 {
            break;
        }
        elided += 1;
        if let Msg::Tool { content, .. } = &mut msgs[i] {
            let first: String = content.lines().next().unwrap_or("").chars().take(120).collect();
            let note = format!("{ELIDED} it began: {first}. Re-run the tool if you need it again.]");
            excess = excess.saturating_sub(content.len().saturating_sub(note.len()));
            *content = note;
        }
    }
    elided
}

const ELIDED: &str = "[older output elided to save context;";

/// What the model is asked when its older turns are about to be cut.
const COMPACT_PROMPT: &str = "Context is running out, so the older part of this run is about to be \
replaced by your summary of it. Don't call any tools now. Write the summary you will continue \
from, under these headings:\n\
## Goal\nWhat the ticket asks, in a sentence or two.\n\
## Progress\nWhat is done and verified, and what isn't yet.\n\
## Decisions\nChoices made and why, including assumptions.\n\
## Next steps\n\
## Critical context\nExact names, errors, commands and their results you will need, and \
anything from an earlier summary that still matters.\n\n\
Be specific and brief. The ticket and your most recent turns stay as they are.";

/// The heading the summary goes under in the conversation.
const SUMMARY_HEADER: &str = "# Summary of this run so far (older turns were removed to save context)";

/// Past the high-water mark: ask the model to sum up the run so far, then
/// replace the older turns with that summary. The opening messages (system
/// prompt, ticket, screenshots) and the recent turns stay as they were. Like
/// `elide_old_outputs` it happens in one step, so the prompt cache stays
/// valid until the next time. Returns how many messages it replaced; 0 when
/// nothing is old enough to cut or the summary came back empty, and the
/// caller elides instead.
fn compact(
    spec: &RoleSpec,
    llm: &dyn Provider,
    msgs: &mut Vec<Msg>,
    high_water_chars: usize,
    ctx: &ToolCtx,
    on_event: &mut dyn FnMut(AgentEvent),
) -> Result<usize, Box<Outcome>> {
    let total: usize = msgs.iter().map(msg_chars).sum();
    if total <= high_water_chars {
        return Ok(0);
    }
    let Some((head, tail)) = compact_span(msgs) else { return Ok(0) };
    let mut ask = msgs.clone();
    ask.push(Msg::User(COMPACT_PROMPT.into()));
    let resp = ask_model(spec, llm, &ask, &[], ctx, on_event)?;
    on_event(AgentEvent::Usage(resp.usage.clone()));
    let summary = resp.text.trim();
    if summary.is_empty() {
        return Ok(0);
    }
    let (read, changed) = files_touched(&msgs[head..tail]);
    let mut note = format!("{SUMMARY_HEADER}\n\n{summary}");
    if !changed.is_empty() {
        note.push_str(&format!("\n\nFiles you changed: {}", changed.join(", ")));
    }
    if !read.is_empty() {
        note.push_str(&format!("\nFiles you read: {} (re-read any you need)", read.join(", ")));
    }
    msgs.splice(head..tail, [Msg::User(note)]);
    Ok(tail - head)
}

/// The messages `compact` replaces, as `head..tail`: from the first model
/// turn (or an earlier summary, which the new one carries forward) up to the
/// model turn that made the `KEEP_RECENT_OUTPUTS`-th most recent tool call.
/// A tail that starts on a model turn keeps every tool result next to the
/// call it answers. None when the cut would free less than a quarter of the
/// conversation: then a summary isn't worth a model call.
fn compact_span(msgs: &[Msg]) -> Option<(usize, usize)> {
    let head = msgs.iter().position(|m| match m {
        Msg::Assistant { .. } => true,
        Msg::User(text) => text.starts_with(SUMMARY_HEADER),
        _ => false,
    })?;
    let mut outputs = 0;
    let mut tail = None;
    for (i, m) in msgs.iter().enumerate().rev() {
        match m {
            Msg::Tool { .. } => outputs += 1,
            Msg::Assistant { .. } if outputs >= KEEP_RECENT_OUTPUTS => {
                tail = Some(i);
                break;
            }
            _ => {}
        }
    }
    let tail = tail?;
    let total: usize = msgs.iter().map(msg_chars).sum();
    let cut: usize = msgs[head..tail.max(head)].iter().map(msg_chars).sum();
    (tail > head && cut * 4 >= total).then_some((head, tail))
}

/// Paths the model read and changed in `msgs`, from its tool calls, in order.
fn files_touched(msgs: &[Msg]) -> (Vec<String>, Vec<String>) {
    let (mut read, mut changed) = (vec![], vec![]);
    for m in msgs {
        let Msg::Assistant { tool_calls, .. } = m else { continue };
        for c in tool_calls {
            let args: serde_json::Value = serde_json::from_str(&c.arguments).unwrap_or_default();
            let Some(path) = args.get("path").and_then(|p| p.as_str()) else { continue };
            let list = match c.name.as_str() {
                "read_file" => &mut read,
                "edit_file" | "write_file" => &mut changed,
                _ => continue,
            };
            if !list.iter().any(|p| p == path) {
                list.push(path.to_string());
            }
        }
    }
    read.retain(|p| !changed.contains(p));
    (read, changed)
}

/// Keep only the last `MAX_IMAGES` screenshots; they are large and old ones
/// rarely matter.
fn forget_old_images(msgs: &mut [Msg]) {
    let mut seen = 0;
    for m in msgs.iter_mut().rev() {
        if let Msg::UserImages { text, images } = m {
            if seen + images.len() > MAX_IMAGES {
                *m = Msg::User(format!("{text} [screenshot omitted to save space]"));
            } else {
                seen += images.len();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_broken_after_screenshot_sends_the_submit_back_with_what_failed() {
        use crate::shots::Shot;
        let ok = Shot { name: "home".into(), after: Some("home.after.png".into()), ..Default::default() };
        assert_eq!(broken_shots(std::slice::from_ref(&ok)), None);
        let bad = Shot {
            name: "checkout".into(),
            after: Some("checkout.after.png".into()),
            note: "after: HTTP 500".into(),
            ..Default::default()
        };
        let refusal = broken_shots(&[ok, bad]).unwrap();
        assert!(refusal.starts_with("error: submit refused"), "{refusal}");
        assert!(refusal.contains("- checkout: after: HTTP 500") && !refusal.contains("- home"), "{refusal}");
    }
    use crate::config::ProjectConfig;
    use crate::llm::ScriptedProvider as S;
    use crate::roles;
    use crate::workflow::Role;

    fn setup(name: &str) -> (std::path::PathBuf, ToolCtx) {
        let repo = std::env::temp_dir().join(format!("dibber-agent-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("hello.txt"), "hi\n").unwrap();
        let ctx = ToolCtx::new(&repo, ProjectConfig::default().shell_prefix());
        (repo, ctx)
    }

    fn input() -> RunInput {
        RunInput {
            ticket_markdown: "do the thing".into(),
            attachments: vec![],
            images: vec![],
            open_items: vec![],
            red_green: None,
        }
    }

    #[test]
    fn screenshots_only_go_to_vision_models() {
        let (repo, ctx) = setup("vision");
        let spec = roles::build(Role::Reviewer, &repo, &ProjectConfig::default()).unwrap();
        let input = RunInput { images: vec![("home.after".into(), vec![1, 2])], ..input() };
        let has_images = |llm: &S| llm.seen.lock().unwrap()[0].iter().any(|m| matches!(m, Msg::UserImages { .. }));
        for vision in [false, true] {
            let mut llm = S::new(vec![S::call("approve", json!({"notes":"ok","summary":"s"}))]);
            llm.vision = vision;
            run(&spec, &input, &llm, &ctx, 5, &mut |_| {});
            assert_eq!(has_images(&llm), vision);
        }
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn old_screenshots_are_dropped() {
        let img = |n: u8| Msg::UserImages { text: format!("shot {n}"), images: vec![vec![n]] };
        let mut msgs: Vec<Msg> = (1..=5).map(img).collect();
        forget_old_images(&mut msgs);
        assert!(matches!(&msgs[0], Msg::User(t) if t.contains("omitted")));
        assert!(matches!(&msgs[1], Msg::User(_)));
        assert!(matches!(&msgs[2], Msg::UserImages { .. }));
        assert!(matches!(&msgs[4], Msg::UserImages { .. }));
    }

    #[test]
    fn works_then_finishes_with_outcome() {
        let (repo, ctx) = setup("ok");
        let spec = roles::build(Role::Coder, &repo, &ProjectConfig::default()).unwrap();
        let llm = S::new(vec![
            S::say("Looking around first."),
            S::call("read_file", json!({"path":"hello.txt"})),
            S::call("edit_file", json!({"path":"hello.txt","old_text":"hi","new_text":"hello"})),
            S::call("submit_for_review", json!({"work_log":"changed greeting"})),
        ]);
        let mut events = vec![];
        let out = run(&spec, &input(), &llm, &ctx, 10, &mut |e| events.push(e));
        assert_eq!(
            out,
            Outcome::SubmitForReview {
                work_log: "changed greeting".into(),
                assumptions: vec![],
                screenshots: vec![],
                shots: vec![],
                responses: vec![],
                follow_ups: vec![],
                proof: None
            }
        );
        assert_eq!(std::fs::read_to_string(repo.join("hello.txt")).unwrap(), "hello\n");
        assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolOutput { output, .. } if output.contains("1	hi"))));
        let _ = std::fs::remove_dir_all(&repo);
    }

    use crate::llm::ModelErrorKind as K;

    /// A reviewer that approves on its first real reply, with instant retries.
    fn quick_reviewer(repo: &std::path::Path) -> RoleSpec {
        RoleSpec { retry_secs: &[0, 0], ..roles::build(Role::Reviewer, repo, &ProjectConfig::default()).unwrap() }
    }

    fn approve() -> crate::llm::ChatResponse {
        S::call("approve", json!({"notes":"ok","summary":"s"}))
    }

    #[test]
    fn unreachable_server_is_waited_out() {
        let (repo, ctx) = setup("retry-ok");
        let llm =
            S::with_steps(vec![S::fail(K::Unreachable, "refused"), S::fail(K::Unreachable, "loading"), Ok(approve())]);
        let mut events = vec![];
        let out = run(&quick_reviewer(&repo), &input(), &llm, &ctx, 5, &mut |e| events.push(e));
        assert!(matches!(out, Outcome::Approve { .. }), "{out:?}");
        let retries: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Harness { kind: Harness::ModelRetry, note } => Some(note.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(retries.len(), 2);
        assert!(retries[1].contains("retry 2 in 0s"), "{retries:?}");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn unreachable_for_too_long_is_a_model_problem() {
        let (repo, ctx) = setup("retry-out");
        let down = || S::fail(K::Unreachable, "refused");
        let llm = S::with_steps(vec![down(), down(), down(), Ok(approve())]);
        let out = run(&quick_reviewer(&repo), &input(), &llm, &ctx, 5, &mut |_| {});
        assert!(matches!(out, Outcome::ModelProblem { kind: K::Unreachable, .. }), "{out:?}");
        assert_eq!(llm.seen.lock().unwrap().len(), 3); // the first call and its two retries
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn auth_and_unknown_model_fail_fast() {
        for kind in [K::Auth, K::UnknownModel] {
            let (repo, ctx) = setup("fast");
            let llm = S::with_steps(vec![S::fail(kind, "no"), Ok(approve())]);
            let out = run(&quick_reviewer(&repo), &input(), &llm, &ctx, 5, &mut |_| {});
            assert!(matches!(out, Outcome::ModelProblem { kind: k, .. } if k == kind), "{out:?}");
            assert_eq!(llm.seen.lock().unwrap().len(), 1);
            let _ = std::fs::remove_dir_all(&repo);
        }
    }

    #[test]
    fn context_too_long_says_what_to_fix() {
        let (repo, ctx) = setup("ctx");
        let llm = S::with_steps(vec![S::fail(K::ContextTooLong, "exceeds the available context size"), Ok(approve())]);
        let out = run(&quick_reviewer(&repo), &input(), &llm, &ctx, 5, &mut |_| {});
        let Outcome::Failed { error } = out else { panic!("{out:?}") };
        assert!(error.contains("context_tokens") && error.contains("split the ticket"), "{error}");
        assert_eq!(llm.seen.lock().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn an_unreadable_tool_call_is_asked_for_again_without_waiting() {
        let (repo, ctx) = setup("bad-call");
        let spec =
            RoleSpec { retry_secs: &[], ..roles::build(Role::Reviewer, &repo, &ProjectConfig::default()).unwrap() };
        let bad = || S::fail(K::BadToolCall, "HTTP 500: Failed to parse tool call arguments as JSON");
        let llm = S::with_steps(vec![bad(), bad(), Ok(approve())]);
        assert!(ask_model(&spec, &llm, &[], &[], &ctx, &mut |_| {}).is_ok());
        let heard: Vec<usize> = llm.seen.lock().unwrap().iter().map(Vec::len).collect();
        assert_eq!(heard, [0, 1, 1], "told once");
        let llm = S::with_steps(vec![bad(), bad(), bad(), Ok(approve())]);
        let out = ask_model(&spec, &llm, &[], &[], &ctx, &mut |_| {}).map_err(|o| *o);
        assert!(matches!(&out, Err(Outcome::Failed { error }) if error.contains("can't be read")), "{out:?}");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_stop_ends_the_wait() {
        let (repo, ctx) = setup("cancel-wait");
        ctx.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        let spec =
            RoleSpec { retry_secs: &[600], ..roles::build(Role::Reviewer, &repo, &ProjectConfig::default()).unwrap() };
        let llm = S::with_steps(vec![S::fail(K::Unreachable, "refused"), Ok(approve())]);
        let out = ask_model(&spec, &llm, &[], &[], &ctx, &mut |_| {});
        assert!(matches!(out.map_err(|o| *o), Err(Outcome::Cancelled)));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn bad_terminal_args_are_fed_back_not_fatal() {
        let (repo, ctx) = setup("retry");
        let spec = roles::build(Role::Reviewer, &repo, &ProjectConfig::default()).unwrap();
        let llm = S::new(vec![
            S::call("approve", json!({"notes":"fine"})), // missing summary
            S::call("approve", json!({"notes":"fine","summary":"users can X"})),
        ]);
        let out = run(&spec, &input(), &llm, &ctx, 10, &mut |_| {});
        assert!(matches!(out, Outcome::Approve { .. }));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn tools_outside_the_role_are_refused() {
        let (repo, ctx) = setup("refuse");
        let spec = roles::build(Role::Reviewer, &repo, &ProjectConfig::default()).unwrap();
        let llm = S::new(vec![
            S::call("write_file", json!({"path":"hello.txt","content":"pwned"})),
            S::call("escalate", json!({"summary":"s","decision":"d","options":[{"label":"a"}]})),
        ]);
        let out = run(&spec, &input(), &llm, &ctx, 10, &mut |_| {});
        assert_eq!(std::fs::read_to_string(repo.join("hello.txt")).unwrap(), "hi\n");
        match out {
            Outcome::Escalate(e) => assert_eq!(e.raised_by, Some(Role::Reviewer)),
            o => panic!("{o:?}"),
        }
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn fix_round_submit_must_answer_each_blocking_item() {
        let (repo, ctx) = setup("answer");
        let spec = roles::build(Role::Coder, &repo, &ProjectConfig::default()).unwrap();
        let llm = S::new(vec![
            S::call("submit_for_review", json!({"work_log":"fixed it"})),
            S::call(
                "submit_for_review",
                json!({"work_log":"fixed it","responses":[
                {"item":"B1","status":"fixed","evidence":"test passes"},
                {"item":"B2","status":"disputed","evidence":"spec allows it"}]}),
            ),
        ]);
        let input = RunInput { open_items: vec!["B1".into(), "B2".into()], ..input() };
        let out = run(&spec, &input, &llm, &ctx, 10, &mut |_| {});
        assert!(matches!(&out, Outcome::SubmitForReview { responses, .. } if responses.len() == 2), "{out:?}");
        let seen = llm.seen.lock().unwrap();
        assert!(seen[1].iter().any(|m| matches!(m, Msg::Tool { content, .. } if content.contains("B1, B2"))));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_fix_users_can_see_is_looked_at_after_the_last_edit() {
        let fixed = [Response { item: "B1".into(), status: ResponseStatus::Fixed, evidence: "moved it".into() }];
        let disputed = [Response { status: ResponseStatus::Disputed, ..fixed[0].clone() }];
        let edited = || {
            let mut l = LastLook::default();
            l.after("check_page", true);
            l.after("edit_file", true);
            l
        };
        let mut l = edited();
        assert!(l.is_due(&fixed, false));
        assert!(l.refuse(&fixed).contains("(B1)"));
        assert!(!l.is_due(&fixed, false), "once");
        assert!(!edited().is_due(&disputed, true));
        assert!(!edited().is_due(&[], true), "not a fix round");

        let mut l = edited();
        l.after("check_page", false);
        assert!(l.is_due(&fixed, true), "a call that failed shows nothing");
        let mut l = edited();
        l.after("check_page", true);
        l.after("write_file", false);
        assert!(!l.is_due(&fixed, true));

        let mut l = LastLook::default();
        l.after("edit_file", true);
        assert!(!l.is_due(&fixed, false), "nothing to see");
        assert!(l.is_due(&fixed, true), "it names pages, so it can look at them");
    }

    #[test]
    fn last_turn_offers_only_terminal_tools() {
        let (repo, ctx) = setup("lastturn");
        let spec = roles::build(Role::Coder, &repo, &ProjectConfig::default()).unwrap();
        let llm =
            S::new(vec![S::call("list_dir", json!({})), S::call("submit_for_review", json!({"work_log":"done"}))]);
        let out = run(&spec, &input(), &llm, &ctx, 2, &mut |_| {});
        assert!(matches!(out, Outcome::SubmitForReview { .. }), "{out:?}");
        let offered = llm.tools_seen.lock().unwrap();
        assert!(offered[0].iter().any(|t| t == "edit_file"));
        assert!(offered[1].contains(&"submit_for_review".to_string()));
        assert!(!offered[1].iter().any(|t| t == "edit_file" || t == "run_command"));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn budget_notes_check_in_wrap_up_and_last_turn() {
        assert!(budget_note(40, 60).unwrap().contains("turn 40 of 60"));
        assert!(budget_note(57, 60).unwrap().contains("3 turns left"));
        assert!(budget_note(60, 60).unwrap().contains("Last turn"));
        assert!(budget_note(10, 60).is_none());
        assert!(budget_note(1, 4).is_none());
    }

    #[test]
    fn gives_up_after_max_turns() {
        let (repo, ctx) = setup("turns");
        let spec = roles::build(Role::Coder, &repo, &ProjectConfig::default()).unwrap();
        let llm = S::new(vec![S::say("hmm"), S::say("hmm"), S::say("hmm")]);
        let out = run(&spec, &input(), &llm, &ctx, 3, &mut |_| {});
        assert!(matches!(out, Outcome::Failed { .. }));
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// A check that passes while `hello.txt` contains "hi", in either shell.
    fn says_hi(ctx: &ToolCtx) -> String {
        if ctx.shell[0] == "cmd" { "findstr hi hello.txt".into() } else { "grep -q hi hello.txt".into() }
    }

    fn coder_with_checks(repo: &std::path::Path, checks: Vec<String>) -> RoleSpec {
        let cfg = ProjectConfig { checks, ..ProjectConfig::default() };
        roles::build(Role::Coder, repo, &cfg).unwrap()
    }

    /// The coffee store's T-002 used its last turn to submit work it said
    /// failed its checks. Refused then, it becomes a handoff to a fresh run.
    #[test]
    fn a_red_submit_on_the_last_turn_hands_the_work_on() {
        let (repo, ctx) = setup("lastred");
        let spec = coder_with_checks(&repo, vec![says_hi(&ctx)]);
        let llm = S::new(vec![
            S::call("edit_file", json!({"path":"hello.txt","old_text":"hi","new_text":"bye"})),
            S::call("submit_for_review", json!({"work_log":"join still broken"})),
        ]);
        let out = run(&spec, &input(), &llm, &ctx, 2, &mut |_| {});
        let Outcome::Escalate(e) = out else { panic!("{out:?}") };
        assert_eq!(e.raised_by, Some(Role::Coder), "so the orchestrator carries it on");
        assert!(e.summary.contains("checks passed") && e.summary.contains("join still broken"), "{}", e.summary);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn submit_is_refused_while_a_baseline_green_check_fails() {
        let (repo, ctx) = setup("gate");
        let spec = coder_with_checks(&repo, vec![says_hi(&ctx)]);
        let llm = S::new(vec![
            S::call("edit_file", json!({"path":"hello.txt","old_text":"hi","new_text":"bye"})),
            S::call("submit_for_review", json!({"work_log":"broke it"})),
            S::call("edit_file", json!({"path":"hello.txt","old_text":"bye","new_text":"hi there"})),
            S::call("submit_for_review", json!({"work_log":"fixed"})),
        ]);
        let out = run(&spec, &input(), &llm, &ctx, 10, &mut |_| {});
        assert!(matches!(out, Outcome::SubmitForReview { ref work_log, .. } if work_log == "fixed"), "{out:?}");
        let seen = llm.seen.lock().unwrap();
        assert!(
            matches!(&seen[0][1], Msg::User(u) if u.contains("# Checks before your change") && u.contains("passed"))
        );
        assert!(seen[2].iter().any(|m| matches!(m, Msg::Tool { content, .. } if content.contains("submit refused"))));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn the_formatter_runs_on_submit_before_the_checks() {
        let (repo, ctx) = setup("format");
        let cfg = ProjectConfig {
            checks: vec![says_hi(&ctx)],
            format: vec!["echo hi> hello.txt".into()],
            ..Default::default()
        };
        let spec = roles::build(Role::Coder, &repo, &cfg).unwrap();
        // The edit breaks the check; the formatter puts it right before the gate looks.
        let llm = S::new(vec![
            S::call("edit_file", json!({"path":"hello.txt","old_text":"hi","new_text":"bye"})),
            S::call("submit_for_review", json!({"work_log":"w"})),
        ]);
        let out = run(&spec, &input(), &llm, &ctx, 10, &mut |_| {});
        assert!(matches!(out, Outcome::SubmitForReview { .. }), "{out:?}");
        assert!(std::fs::read_to_string(repo.join("hello.txt")).unwrap().contains("hi"));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn coder_submit_carries_the_red_green_proof() {
        let repo = crate::git::testutil::temp_repo("agent-red-green");
        std::fs::write(repo.join("have.txt"), "1\n").unwrap();
        std::fs::create_dir_all(repo.join("tests")).unwrap();
        std::fs::write(repo.join("tests/want.txt"), "1\n").unwrap();
        crate::git::commit_all(&repo, "base").unwrap();
        let ctx = ToolCtx::new(&repo, ProjectConfig::default().shell_prefix());
        let spec = coder_with_checks(&repo, vec!["git diff --no-index --quiet have.txt tests/want.txt".into()]);
        let llm = S::new(vec![
            S::call("write_file", json!({"path":"tests/want.txt","content":"2\n"})),
            S::call("write_file", json!({"path":"have.txt","content":"2\n"})),
            S::call(
                "submit_for_review",
                json!({"work_log":"test first, then the code", "proof": {"verdict": "proven"}}),
            ),
        ]);
        let red_root = std::env::temp_dir().join(format!("dibber-agent-red-{}", std::process::id()));
        let plan = tdd::Plan { config: tdd::TddConfig::default(), base_ref: "HEAD".into(), red_root };
        let coder_input = RunInput { red_green: Some(plan), ..input() };
        let out = run(&spec, &coder_input, &llm, &ctx, 10, &mut |_| {});
        let Outcome::SubmitForReview { proof: Some(p), .. } = out else { panic!("{out:?}") };
        assert_eq!((p.verdict, p.tests), (tdd::Verdict::Proven, vec!["tests/want.txt".to_string()]));

        // Without a plan (not the coder), whatever the model claims is dropped.
        let llm = S::new(vec![S::call("submit_for_review", json!({"work_log":"w", "proof": {"verdict": "proven"}}))]);
        let out = run(&spec, &input(), &llm, &ctx, 10, &mut |_| {});
        assert!(matches!(out, Outcome::SubmitForReview { proof: None, .. }), "{out:?}");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn checks_red_before_the_change_never_block() {
        let (repo, ctx) = setup("gate-red");
        std::fs::write(repo.join("hello.txt"), "bye\n").unwrap();
        let spec = coder_with_checks(&repo, vec![says_hi(&ctx)]);
        let llm = S::new(vec![S::call("submit_for_review", json!({"work_log":"w"}))]);
        let out = run(&spec, &input(), &llm, &ctx, 10, &mut |_| {});
        assert!(matches!(out, Outcome::SubmitForReview { .. }), "{out:?}");
        assert!(matches!(&llm.seen.lock().unwrap()[0][1], Msg::User(u) if u.contains("FAILED")));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn repeating_the_same_call_gets_a_nudge() {
        let (repo, ctx) = setup("repeat");
        let spec = roles::build(Role::Coder, &repo, &ProjectConfig::default()).unwrap();
        let read = || S::call("read_file", json!({"path":"hello.txt"}));
        let llm = S::new(vec![read(), read(), read(), S::call("submit_for_review", json!({"work_log":"w"}))]);
        run(&spec, &input(), &llm, &ctx, 10, &mut |_| {});
        let seen = llm.seen.lock().unwrap();
        let nudged = |i: usize| seen[i].iter().any(|m| matches!(m, Msg::User(u) if u == REPEAT_NUDGE));
        assert!(!nudged(2) && nudged(3));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn the_same_error_from_different_calls_gets_a_nudge() {
        let (repo, ctx) = setup("same-error");
        let spec = roles::build(Role::Reviewer, &repo, &ProjectConfig::default()).unwrap();
        // Reworded every time, and `file` is still missing.
        let refused = |n: usize| {
            let item = json!({"description": format!("wrong {n}"), "failure": "it breaks", "evidence": "cargo test"});
            S::call("request_changes", json!({"blocking": [item], "suggestions": [], "summary": "s"}))
        };
        let read = || S::call("read_file", json!({"path":"hello.txt"}));
        let script = vec![refused(1), refused(2), read(), refused(3), refused(4), refused(5), approve()];
        let llm = S::new(script);
        run(&spec, &input(), &llm, &ctx, 10, &mut |_| {});
        let seen = llm.seen.lock().unwrap();
        let nudges = |i: usize| {
            seen[i].iter().filter(|m| matches!(m, Msg::User(u) if u.contains("for the same reason"))).count()
        };
        assert_eq!((nudges(5), nudges(6)), (0, 1), "{:?}", seen[6]);
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// System, ticket, then `n` turns that each read `f{i}` and got a big output.
    fn long_run(n: usize) -> Vec<Msg> {
        let mut msgs = vec![Msg::System("sys".into()), Msg::User("# Ticket".into())];
        for i in 0..n {
            let call = ToolCall {
                id: format!("c{i}"),
                name: "read_file".into(),
                arguments: json!({ "path": format!("f{i}") }).to_string(),
            };
            msgs.push(Msg::Assistant { text: String::new(), tool_calls: vec![call] });
            msgs.push(Msg::Tool { call_id: format!("c{i}"), content: format!("out {i}\n{}", "x".repeat(1000)) });
        }
        msgs
    }

    #[test]
    fn compaction_replaces_older_turns_with_the_models_summary() {
        let (repo, ctx) = setup("compact");
        let spec = quick_reviewer(&repo);
        let llm = S::new(vec![S::say("## Goal\nship it\n## Next steps\nrun the tests")]);
        let mut msgs = long_run(10);
        let mut events = vec![];

        assert_eq!(compact(&spec, &llm, &mut msgs, 100_000, &ctx, &mut |e| events.push(e)).unwrap(), 0, "under budget");
        let n = compact(&spec, &llm, &mut msgs, 5_000, &ctx, &mut |e| events.push(e)).unwrap();

        assert_eq!(n, 8, "4 older turns (call + output) replaced");
        assert!(llm.tools_seen.lock().unwrap()[0].is_empty(), "the summary call offers no tools");
        let Msg::User(summary) = &msgs[2] else { panic!("{:?}", msgs[2]) };
        assert!(summary.starts_with(SUMMARY_HEADER) && summary.contains("run the tests"), "{summary}");
        assert!(summary.contains("Files you read: f0, f1, f2, f3"), "{summary}");
        assert!(
            matches!(&msgs[3], Msg::Assistant { tool_calls, .. } if tool_calls[0].id == "c4"),
            "tail starts on a call"
        );
        assert_eq!(msgs.iter().filter(|m| matches!(m, Msg::Tool { .. })).count(), KEEP_RECENT_OUTPUTS);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn compaction_carries_an_earlier_summary_forward_and_skips_small_cuts() {
        let mut msgs = long_run(10);
        msgs.insert(2, Msg::User(format!("{SUMMARY_HEADER}\n\nold")));
        assert_eq!(compact_span(&msgs), Some((2, 11)), "the old summary is part of what's replaced");
        // Six recent turns hold nearly everything: cutting the rest isn't worth a call.
        let mut msgs = long_run(7);
        if let Msg::Tool { content, .. } = &mut msgs[3] {
            *content = "tiny".into();
        }
        assert_eq!(compact_span(&msgs), None);
        assert_eq!(compact_span(&long_run(6)), None, "nothing older than the recent turns");
    }

    #[test]
    fn an_empty_summary_falls_back_to_eliding() {
        let (repo, ctx) = setup("compact-empty");
        let spec = quick_reviewer(&repo);
        let llm = S::new(vec![S::say("   ")]);
        let mut msgs = long_run(10);
        let before = msgs.clone();
        assert_eq!(compact(&spec, &llm, &mut msgs, 5_000, &ctx, &mut |_| {}).unwrap(), 0);
        assert_eq!(msgs, before);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn old_tool_output_is_elided_over_budget() {
        let out = |i: usize| Msg::Tool { call_id: format!("c{i}"), content: format!("out {i}\n{}", "x".repeat(1000)) };
        let mut msgs: Vec<Msg> = vec![Msg::System("sys".into())];
        msgs.extend((0..10).map(out));
        elide_old_outputs(&mut msgs, 100_000, 50_000);
        assert!(
            msgs.iter().all(|m| !matches!(m, Msg::Tool { content, .. } if content.starts_with(ELIDED))),
            "under the high-water mark: untouched"
        );

        elide_old_outputs(&mut msgs, 7_000, 5_000);
        let elided: Vec<bool> =
            msgs[1..].iter().map(|m| matches!(m, Msg::Tool { content, .. } if content.starts_with(ELIDED))).collect();
        assert_eq!(elided, [true, true, true, true, false, false, false, false, false, false]);
        assert!(matches!(&msgs[1], Msg::Tool { content, .. } if content.contains("it began: out 0")));
    }

    #[test]
    fn elision_is_rare_and_big() {
        let (high, target) = (70_000, 50_000);
        let size = |msgs: &[Msg]| msgs.iter().map(msg_chars).sum::<usize>();
        let mut msgs = vec![Msg::System("sys".into())];
        let mut elisions = 0;
        for i in 0..60 {
            msgs.push(Msg::Tool { call_id: format!("c{i}"), content: format!("out {i}\n{}", "x".repeat(2000)) });
            let before = msgs.clone();
            if elide_old_outputs(&mut msgs, high, target) > 0 {
                elisions += 1;
                assert!(size(&before) > high);
                assert!(size(&msgs) <= target, "down to the target in one step");
            } else {
                assert_eq!(before, msgs, "between elisions earlier messages are unchanged");
            }
        }
        // 60 outputs of 2k grow to 120k: only a couple of elisions, not one per turn.
        assert!((1..=4).contains(&elisions), "{elisions}");
    }

    #[test]
    fn cancel_stops_before_next_turn() {
        let (repo, ctx) = setup("cancel");
        let spec = roles::build(Role::Coder, &repo, &ProjectConfig::default()).unwrap();
        ctx.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        let out = run(&spec, &input(), &S::new(vec![]), &ctx, 3, &mut |_| {});
        assert_eq!(out, Outcome::Cancelled);
        let _ = std::fs::remove_dir_all(&repo);
    }
}

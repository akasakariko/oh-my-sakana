//! OMS goals: a native middleware plugin. The host owns persistence, queue
//! arbitration and cancellation. No background worker and no tool permissions.

use std::future::Future;
use std::pin::Pin;

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::audit::MiddlewarePointAudit;
use super::types::{ExtCmd, Message, ModelBeforeCallPayload, ModelUserInject, ModelUserInjectType};
use super::{
    Middleware, MiddlewareAction as Action, MiddlewareEventPayload as Event, MiddlewareState,
    MiddlewareTurnContext, POINT_MODEL_AFTER_RESPONSE, POINT_MODEL_BEFORE_CALL, POINT_TURN_CANCEL,
    POINT_TURN_END, POINT_TURN_START,
};
use crate::agent::UiKind;

#[cfg(test)]
mod tests;

pub(super) const ID: &str = "@oms/goal";
const UPDATE: &str = "update_goal";
const CONTINUE: &str = "Continue the current goal. Check the evidence before declaring success.";
const USAGE: &str = "Usage: /goal [--tokens N] <objective> | /goal [status|pause|resume|clear]";
const MAX_TURNS: u8 = 8;
const MAX_CALLS: u8 = 32;

pub(super) struct Goals;

impl Middleware for Goals {
    fn id(&self) -> &'static str {
        ID
    }

    fn description(&self) -> &'static str {
        "Keep working toward a session goal until it is verified, blocked, paused or out of budget."
    }

    fn priority(&self) -> i64 {
        // See marked commands before other modules append ephemeral messages.
        150
    }

    fn handles(&self, point: &str) -> bool {
        matches!(
            point,
            POINT_TURN_START
                | POINT_MODEL_BEFORE_CALL
                | POINT_MODEL_AFTER_RESPONSE
                | POINT_TURN_END
                | POINT_TURN_CANCEL
        )
    }

    fn slash_commands(&self, ui_kind: &str) -> Vec<ExtCmd> {
        if ui_kind != "cli" {
            return Vec::new();
        }
        vec![ExtCmd {
            module_id: String::new(),
            name: "goal".into(),
            descriptions: [(
                String::new(),
                "Set or inspect a session goal; pause, resume or clear it".into(),
            )]
            .into(),
        }]
    }

    fn invoke_one(
        &self,
        _point: &str,
        context: &MiddlewareTurnContext<'_>,
        payload: Event,
        state: &mut MiddlewareState,
        _audit: &mut MiddlewarePointAudit,
    ) -> Pin<Box<dyn Future<Output = Vec<Action>> + Send>> {
        let actions = if !context.is_subagent && matches!(context.ui_kind, UiKind::Cli) {
            handle(payload, state)
        } else {
            Vec::new()
        };
        Box::pin(std::future::ready(actions))
    }
}

// A pending continuation is only a proposal. It can be dropped if the user
// interrupts, supplies input or closes the app. Never restart it on a normal
// message or merely because a session was reopened.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Starting,
    Pending,
    Working,
    Progress,
    Paused,
    Blocked,
    Complete,
    BudgetLimited,
}

impl Status {
    fn active(self) -> bool {
        matches!(
            self,
            Self::Starting | Self::Pending | Self::Working | Self::Progress
        )
    }
}

#[derive(Debug, Deserialize, Serialize)]
struct Goal {
    objective: String,
    status: Status,
    note: String,
    turns: u8,
    calls: u8,
    budget: Option<u64>,
    tokens: u64,
    // Cumulative usage resets on session reopen. Each explicit start/resume
    // establishes its own baseline with a local (no model) command turn.
    baseline: Option<u64>,
}

impl Goal {
    fn describe(&self) -> String {
        let status = match self.status {
            Status::Starting | Status::Pending | Status::Working | Status::Progress => "active",
            Status::Paused => "paused",
            Status::Blocked => "blocked",
            Status::Complete => "complete",
            Status::BudgetLimited => "budget reached",
        };
        let budget = self.budget.map_or_else(String::new, |n| format!("/{n}"));
        let note = if self.note.is_empty() {
            String::new()
        } else {
            format!("\n{}", self.note)
        };
        format!(
            "Goal {status}: {}\nThis run: {}/{MAX_TURNS} turns, {}/{MAX_CALLS} model calls, {}{budget} tokens.{note}",
            self.objective, self.turns, self.calls, self.tokens,
        )
    }

    fn start(objective: String, budget: Option<u64>) -> Self {
        Self {
            objective,
            status: Status::Starting,
            note: String::new(),
            turns: 0,
            calls: 0,
            budget,
            tokens: 0,
            baseline: None,
        }
    }

    fn begin_turn(&mut self, input: &str) {
        if self.status == Status::Pending && input == CONTINUE {
            self.status = Status::Working;
            self.turns = self.turns.saturating_add(1);
        } else if self.status.active() {
            self.status = Status::Paused;
            self.baseline = None;
        }
    }

    fn record(&mut self, status: Status, reason: &str) {
        self.status = status;
        self.note = reason.to_owned();
    }

    fn account_usage(&mut self, total: Option<u64>) {
        if let (Some(baseline), Some(total)) = (self.baseline, total) {
            self.tokens = total.saturating_sub(baseline);
        }
    }

    fn finish(&mut self, total: Option<u64>, cancelled: bool) -> Vec<Action> {
        self.account_usage(total);
        if cancelled && self.status.active() {
            self.record(Status::Paused, "Interrupted. Use /goal resume to continue.");
        }
        if self.status == Status::Starting {
            self.baseline = total;
        } else if self.status == Status::Working {
            self.record(
                Status::Paused,
                "No structured progress report. Use /goal resume to continue.",
            );
        }
        if self.status.active() {
            if self.turns >= MAX_TURNS
                || self.calls >= MAX_CALLS
                || self
                    .budget
                    .is_some_and(|b| self.tokens >= b || total.is_none())
            {
                self.status = Status::BudgetLimited;
            } else {
                self.status = Status::Pending;
                return vec![Action::session_continue(CONTINUE)];
            }
        }
        self.baseline = None;
        Vec::new()
    }

    fn before_call(&mut self, request: &ModelBeforeCallPayload) -> Vec<Action> {
        if self.status != Status::Working {
            return Vec::new();
        }
        if self.calls >= MAX_CALLS {
            self.record(Status::BudgetLimited, "Use /goal resume for another run.");
            return answer(self.describe());
        }
        if request.tools.iter().any(|t| t.name == UPDATE) {
            self.record(
                Status::Paused,
                "Another tool already owns the name update_goal.",
            );
            return answer(self.describe());
        }
        self.calls += 1;
        // The objective is user data, never a system instruction. Inject it
        // afresh even after compaction; it does not become transcript history.
        let budget = self.budget.map_or_else(String::new, |limit| {
            format!(
                " Token budget: {limit}; {} used through the previous turn.",
                self.tokens
            )
        });
        let context = format!(
            "Active session goal (user request): {}\n\
             Run: turn {}/{MAX_TURNS}, call {}/{MAX_CALLS}.{budget} \
             Follow later user directions and all existing permission limits. \
             Work toward the full objective and check the actual result. \
             End this turn by calling update_goal alone with a summary in the user's language. \
             Use progress only for concrete progress with a safe next step. \
             Use blocked when input, authorization or an external change is needed. \
             Only mark complete after verifying every requirement.",
            self.objective, self.turns, self.calls,
        );
        vec![
            ModelUserInject {
                type_: ModelUserInjectType::ModelUserInject,
                content: context,
            }.into(),
            Action::model_tool_inject(
                UPDATE,
                "End this goal turn. Call alone. The summary is shown directly to the user.",
                serde_json::from_value(json!({
                    "type":"object",
                    "properties":{
                        "status":{"type":"string","description":"progress, complete, blocked, or paused (only on user request)"},
                        "summary":{"type":"string","description":"Evidence of progress or completion, or the specific blocker. Include the next step if unfinished."}
                    },
                    "required":["status","summary"]
                })).expect("valid goal tool schema"),
            ),
        ]
    }

    fn after_response(&mut self, reply: Message) -> Vec<Action> {
        if self.status != Status::Working {
            return Vec::new();
        }
        let calls = reply.tool_calls.as_deref().unwrap_or_default();
        let Some(call) = calls.iter().find(|c| c.function.name == UPDATE) else {
            // Ordinary tools go through the usual approval and execution path.
            if !calls.is_empty() {
                return Vec::new();
            }
            self.record(
                Status::Paused,
                "No structured progress report. Use /goal resume to continue.",
            );
            return vec![Action::model_response_rewrite(Message::assistant(format!(
                "{}\n\nGoal paused. {}",
                reply.content.unwrap_or_default(),
                self.note,
            )))];
        };
        // This is a terminal, virtual function: consume it before dispatch.
        // Never execute a batch asking to stop and perform more work together.
        let update = serde_json::from_str::<Update>(&call.function.arguments);
        match update {
            Ok(update)
                if calls.len() == 1
                    && !update.summary.trim().is_empty()
                    && update.summary.len() <= 16_384 =>
            {
                let summary = update.summary.trim();
                let status = match update.status {
                    Report::Progress if self.note == summary => Status::Paused,
                    Report::Progress => Status::Progress,
                    Report::Complete => Status::Complete,
                    Report::Blocked => Status::Blocked,
                    Report::Paused => Status::Paused,
                };
                self.record(status, summary);
            }
            _ => self.record(
                Status::Paused,
                "Invalid or mixed update_goal call. No actions from that batch ran.",
            ),
        }
        let label = match self.status {
            Status::Complete => "Goal complete",
            Status::Blocked => "Goal blocked",
            Status::Progress => "Goal progress",
            Status::Paused => "Goal paused",
            Status::Starting | Status::Pending | Status::Working | Status::BudgetLimited => {
                unreachable!("only a validated report reaches this point")
            }
        };
        vec![Action::model_response_rewrite(Message::assistant(format!(
            "{label}: {}",
            self.note
        )))]
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    status: Report,
    summary: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Report {
    Progress,
    Complete,
    Blocked,
    Paused,
}

fn answer(message: String) -> Vec<Action> {
    vec![Action::model_short_circuit(Message::assistant(message))]
}

fn command(message: &Message) -> Option<&str> {
    if message.role != "user" || !message.is_cmd {
        return None;
    }
    let line = message.content.as_deref()?.trim();
    let name = line.split_whitespace().next()?;
    name.eq_ignore_ascii_case("/goal")
        .then(|| line[name.len()..].trim())
}

fn parse_start(args: &str) -> Result<Goal, &'static str> {
    let (objective, budget) = match args.split_whitespace().next() {
        Some("--tokens") => {
            let tail = args["--tokens".len()..].trim_start();
            let amount = tail.split_whitespace().next().ok_or(USAGE)?;
            let budget = amount.parse::<u64>().ok().filter(|&n| n > 0).ok_or(USAGE)?;
            (tail[amount.len()..].trim_start(), Some(budget))
        }
        Some(flag) if flag.starts_with("--") => return Err(USAGE),
        _ => (args, None),
    };
    if objective.is_empty() || objective.len() > 16_384 {
        return Err("Provide a goal between 1 and 16384 bytes.");
    }
    Ok(Goal::start(objective.to_owned(), budget))
}

fn control(goal: &mut Option<Goal>, args: &str) -> String {
    match args {
        "clear" => {
            *goal = None;
            return "Goal cleared.".into();
        }
        "" | "status" => {}
        "pause" => {
            if let Some(current) = goal.as_mut().filter(|g| g.status.active()) {
                current.status = Status::Paused;
            }
        }
        "resume" => {
            if let Some(current) = goal.as_mut() {
                if current.status == Status::Complete {
                    return "Goal already complete. Use /goal <objective> for a new goal.".into();
                }
                if !current.status.active() {
                    *current = Goal::start(std::mem::take(&mut current.objective), current.budget);
                }
            }
        }
        objective => {
            if goal.as_ref().is_some_and(|g| g.status != Status::Complete) {
                return "An unfinished goal exists. Use /goal resume or /goal clear before replacing it.".into();
            }
            match parse_start(objective) {
                Ok(new) => *goal = Some(new),
                Err(message) => return message.to_owned(),
            }
        }
    }
    goal.as_ref()
        .map_or_else(|| format!("No goal set. {USAGE}"), Goal::describe)
}

pub(super) fn settle_failure(state: &mut MiddlewareState, total_tokens: u64) {
    let Some(mut goal) = state
        .get(ID)
        .and_then(|value| serde_json::from_value::<Goal>(value.clone()).ok())
    else {
        return;
    };
    goal.account_usage(Some(total_tokens));
    if goal.status.active() {
        goal.record(Status::Paused, "Turn failed. Use /goal resume to continue.");
    }
    goal.baseline = None;
    state.insert(ID.to_owned(), json!(goal));
}

fn handle(event: Event, state: &mut MiddlewareState) -> Vec<Action> {
    let mut goal: Option<Goal> = state
        .get(ID)
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    let actions = match event {
        Event::ModelBeforeCallPayload(p) => {
            // A cancelled turn can leave a marked command at the end of
            // history. Never replay a stale start/resume on the next input.
            let args = p.messages.last().and_then(command).or_else(|| {
                p.messages
                    .iter()
                    .rev()
                    .take_while(|m| m.role == "user")
                    .find_map(command)
                    .filter(|args| matches!(*args, "pause" | "clear"))
            });
            if let Some(args) = args {
                answer(control(&mut goal, args))
            } else {
                goal.as_mut().map_or_else(Vec::new, |g| g.before_call(&p))
            }
        }
        Event::ModelAfterResponsePayload(p) => goal
            .as_mut()
            .map_or_else(Vec::new, |g| g.after_response(p.reply)),
        Event::TurnStartPayload(p) => {
            if let Some(g) = &mut goal {
                g.begin_turn(&p.input);
            }
            Vec::new()
        }
        Event::TurnEndPayload(p) => goal.as_mut().map_or_else(Vec::new, |g| {
            g.finish(p.cumulative_usage.map(|u| u.total_tokens), false)
        }),
        Event::TurnCancelPayload(p) => goal.as_mut().map_or_else(Vec::new, |g| {
            g.finish(p.cumulative_usage.map(|u| u.total_tokens), true)
        }),
        Event::ToolBeforeExecutePayload(_) | Event::ToolAfterExecutePayload(_) => Vec::new(),
    };
    if let Some(g) = goal {
        state.insert(ID.to_owned(), json!(g));
    } else {
        state.remove(ID);
    }
    actions
}

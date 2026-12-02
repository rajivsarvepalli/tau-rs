//! A limit on what a session may cost, and a word about it when the limit is reached.
//!
//! Tau counts tokens and estimates cost already — `/session` shows it, and so does the sidebar.
//! What it did not do is *act* on that number, which is the thing a person running a long
//! autonomous job wants: "stop when this has cost me two dollars and fifty cents, and tell me you
//! did."
//!
//! ```text
//! /budget $2.50      limit the session to two dollars and fifty cents
//! /budget 2m         or two million tokens, for a model with no price
//! /budget            where things stand
//! /budget off        stop limiting it
//! ```
//!
//! When the limit is passed, two things happen, in this order:
//!
//! - it is said in the conversation, where the model reads it on its next request: finish by
//!   describing what is done and what is left. A limit that only blocks leaves the model
//!   wondering why its tools stopped working, and a wondering model tries again.
//! - the tools that *do* something are held back — `write`, `edit`, `bash`, and a background
//!   command from the background extension. `read` and searching keep working, because a wrap-up
//!   often has to look something up in order to describe it.
//!
//! What it is not: a kill switch, or a bill. The answer in progress finishes; **Esc** stops it now.
//! The estimate is the same estimate `/session` shows — priced from the model catalogue, or from
//! what a provider reports about itself — and a model with neither has no cost to compare against.
//! That is why `/budget` also takes tokens, and why a cost limit that cannot be measured says so
//! instead of quietly never firing.

use std::sync::{Arc, Mutex};

use tau_coding::extensions::prelude::*;
use tau_coding::stats::SessionStats;

/// The tools whose job is to change something outside the conversation, or to start something
/// running. `read` and the search tools are deliberately absent: reading is how a model finds out
/// what it has done well enough to say so.
const DOING: [&str; 4] = ["write", "edit", "bash", "bg_start"];

/// What a session is being limited by.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Limit {
    /// US dollars, as the estimate puts them.
    Cost(f64),
    /// Tokens in and out, which works for a model with no price.
    Tokens(u64),
}

impl Limit {
    /// What the session has spent under this limit.
    fn spent(&self, stats: &SessionStats) -> f64 {
        match self {
            // `None` means the estimate cannot be made — no price and nothing reported — which is
            // not the same as the session being free. Reading it as zero means an unpriceable
            // model never stops on a cost limit, and `/budget` says that out loud instead.
            Self::Cost(_) => stats.estimated_cost.unwrap_or(0.0),
            Self::Tokens(_) => (stats.input_tokens + stats.output_tokens) as f64,
        }
    }

    /// Whether the limit has been reached or passed.
    fn passed(&self, stats: &SessionStats) -> bool {
        self.spent(stats) >= self.amount()
    }

    fn amount(&self) -> f64 {
        match self {
            Self::Cost(money) => *money,
            Self::Tokens(tokens) => *tokens as f64,
        }
    }

    /// The limit as a person would say it back.
    fn describe(&self) -> String {
        match self {
            Self::Cost(money) => format!("${money:.2}"),
            Self::Tokens(tokens) => format!("{} tokens", tau_coding::stats::format_tokens(*tokens)),
        }
    }

    /// What has been spent, in the same unit as the limit.
    fn spent_said(&self, stats: &SessionStats) -> String {
        match self {
            Self::Cost(_) => match stats.estimated_cost {
                Some(money) => tau_coding::stats::format_cost(money),
                None => "nothing measurable".to_owned(),
            },
            Self::Tokens(_) => format!("{} tokens", tau_coding::stats::format_tokens(stats.input_tokens + stats.output_tokens)),
        }
    }
}

/// What the model reads when the limit is passed. It says what to do rather than only what is
/// forbidden, because a model that is blocked without an alternative tries the next tool.
const WRAP_UP: &str = "The budget for this session is spent: {limit}, {spent} so far. Do not start \
                       anything new. Say what is done, what is not, and what you would do next, so \
                       the person can decide whether to raise it with /budget.";

/// What a held-back call is told.
const HELD: &str = "The session's budget is spent, so nothing further is changed or run. Finish by \
                    describing what is done and what is left.";

/// What the extension holds for one session: the limit, and whether it has been announced.
#[derive(Default)]
struct Guard {
    state: Mutex<Keeping>,
}

/// The two facts live together because they mean one thing: a limit without "have I said this"
/// repeats the message at every tool call, and raising a limit has to clear the announcement or the
/// next crossing is silent.
#[derive(Default)]
struct Keeping {
    limit: Option<Limit>,
    announced: bool,
}

impl Guard {
    /// Set a limit and forget any announcement: a raised limit is a fresh chance to be reached.
    fn set(&self, limit: Option<Limit>) {
        let mut keeping = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        keeping.limit = limit;
        keeping.announced = false;
    }

    fn limit(&self) -> Option<Limit> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).limit
    }

    /// Whether the limit is passed at all, whether or not it has been announced. This is what
    /// holds a call back. `crossing` is what says it out loud, and saying it twice would be
    /// noise — but a gate that only shuts on the way past lets everything after it through, which
    /// is the bug the third call in `one_crossing_is_said_once...` found.
    fn passed(&self, stats: &SessionStats) -> bool {
        self.limit().is_some_and(|limit| limit.passed(stats))
    }

    /// Whether the limit is passed, and this is the first time since it was set that the session
    /// noticed. What has been spent comes back in words, measured under the same lock as the
    /// limit, so the two cannot be from different moments.
    fn crossing(&self, stats: &SessionStats) -> Option<(Limit, String)> {
        let mut keeping = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let limit = keeping.limit?;
        if !limit.passed(stats) {
            return None;
        }
        let said = limit.spent_said(stats);
        let first = !keeping.announced;
        keeping.announced = true;
        first.then_some((limit, said))
    }
}

/// Say it: on the status line the person sees, and in the conversation the model reads.
async fn announce(limit: &Limit, spent: &str, context: &ExtensionContext) {
    context.set_status("budget", Some(&format!("{spent} spent, limit {}", limit.describe())));
    let notice = WRAP_UP.replace("{limit}", &limit.describe()).replace("{spent}", spent);
    if let Err(error) = context.session.send_custom_message("budget", notice, true, json!({"limit": limit.describe()}), false).await {
        // The holding back still happens; only the explanation to the model is missing, so the
        // person hears about that rather than finding out from a tool that will not run.
        context.notify(format!("The budget is spent but the conversation could not be told: {error}"), NoticeLevel::Warning);
    }
    context.notify("Budget reached: nothing further will be changed or run.", NoticeLevel::Warning);
}

/// Parse what a person typed after `/budget`: `$2.50` is money, `2m` and `200k` are tokens, and a
/// bare number is tokens, because a bare `2` would be an absurd amount of money.
fn parse_limit(written: &str) -> Result<Limit, String> {
    let written = written.trim();
    if let Some(money) = written.strip_prefix('$') {
        let amount: f64 = money.trim().parse().map_err(|_| format!("`{written}` is not an amount of money. Try /budget $2.50."))?;
        return positive(amount, "money", written).map(Limit::Cost);
    }
    let (digits, multiplier) = match written.chars().last() {
        Some('k') | Some('K') => (&written[..written.len() - 1], 1_000.0),
        Some('m') | Some('M') => (&written[..written.len() - 1], 1_000_000.0),
        _ => (written, 1.0),
    };
    let count: f64 = digits.trim().parse().map_err(|_| {
        format!("`{written}` is not a limit. Say `/budget $2.50` for money, or `/budget 2m` for tokens; `/budget off` stops limiting the session.")
    })?;
    positive(count, "tokens", written)?;
    Ok(Limit::Tokens((count * multiplier) as u64))
}

fn positive(amount: f64, unit: &str, written: &str) -> Result<f64, String> {
    if !amount.is_finite() || amount <= 0.0 {
        return Err(format!("`{written}` is not a {unit} limit. It has to be more than nothing."));
    }
    Ok(amount)
}

#[derive(Default)]
struct BudgetExtension {
    guard: Arc<Guard>,
}

impl Extension for BudgetExtension {
    fn name(&self) -> &str {
        "budget"
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        let guard = Arc::clone(&self.guard);
        api.register_command_with_details(
            "budget",
            "Limit what this session may spend: /budget $2.50, /budget 2m, /budget off.",
            "/budget [$<money> | <tokens>[k|m] | off]",
            &[],
            move |arguments: String, context: ExtensionContext| {
                let guard = Arc::clone(&guard);
                async move {
                    let asked = arguments.trim().to_ascii_lowercase();
                    if asked == "off" || asked == "none" {
                        guard.set(None);
                        context.set_status("budget", None);
                        return Ok(Some("The session is not limited by a budget any more.".to_owned()));
                    }
                    let stats = context.session.stats();
                    if asked.is_empty() {
                        // Asking with no argument is a question, not a mistake.
                        return Ok(Some(match guard.limit() {
                            Some(limit) => format!("The limit is {}. {} spent.", limit.describe(), limit.spent_said(&stats)),
                            None => "No budget is set. `/budget $2.50` limits the session by cost, `/budget 2m` by two million tokens.".to_owned(),
                        }));
                    }
                    let limit = parse_limit(&asked)?;
                    guard.set(Some(limit));
                    let said = limit.spent_said(&stats);
                    let already = limit.passed(&stats);
                    context.set_status("budget", Some(&format!("{said} of {}", limit.describe())));
                    let unmeasurable = matches!(limit, Limit::Cost(_)) && stats.estimated_cost.is_none();
                    Ok(Some(format!(
                        "This session is limited to {}{}. {}",
                        limit.describe(),
                        if already { ", which is already spent" } else { "" },
                        if unmeasurable {
                            "No price is known for this model and it reports no cost, so a limit in money cannot be measured; `/budget 2m` limits tokens instead."
                        } else {
                            "When it is reached, nothing further is changed or run, and the model is asked to wrap up."
                        }
                    )))
                }
            },
        );
    }

    fn on_event<'a>(&'a self, event: &'a SessionEvent, context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            // A status line lives only as long as a screen does, so it is said again whenever there
            // is a new number: a finished turn, or a session opened with a limit already in it.
            let worth_a_number = matches!(event, SessionEvent::Agent(AgentEvent::TurnEnd { .. }) | SessionEvent::SessionStart { .. });
            if !worth_a_number {
                return;
            }
            let stats = context.session.stats();
            if let Some(limit) = self.guard.limit() {
                context.set_status("budget", Some(&format!("{} of {}", limit.spent_said(&stats), limit.describe())));
            }
            if let Some((limit, spent)) = self.guard.crossing(&stats) {
                announce(&limit, &spent, context).await;
            }
        })
    }

    fn before_tool_call<'a>(&'a self, call: &'a ToolCall, context: &'a ExtensionContext) -> BoxFuture<'a, ToolGate> {
        Box::pin(async move {
            if !DOING.contains(&call.name.as_str()) {
                return ToolGate::Allow;
            }
            // Checked here as well as when a turn ends, because a turn makes many tool calls and
            // any one of them can be the one that crosses the line. Waiting for the turn to finish
            // would let the rest of them through.
            let stats = context.session.stats();
            if let Some((limit, spent)) = self.guard.crossing(&stats) {
                announce(&limit, &spent, context).await;
            }
            if self.guard.passed(&stats) {
                return ToolGate::Block(HELD.to_owned());
            }
            ToolGate::Allow
        })
    }
}

/// The entry point `tau install` looks for.
pub fn extension() -> Arc<dyn Extension> {
    Arc::new(BudgetExtension::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tau_ai::{Usage, UsageCost};
    use tau_coding::commands::CommandOutcome;
    use tau_coding::testing::ScriptedSession;
    use tau_coding::testing::fake::FakeTurn;

    /// A turn that reports what it cost. Money in it is what the extension measures a cost limit
    /// against, and tokens what it measures a token limit against; a fake model has no price in
    /// the catalogue, so the reported numbers are the only ones there are.
    fn turn(tokens: u64, money: f64) -> FakeTurn {
        FakeTurn {
            usage: Some(Usage {
                input: tokens / 2,
                output: tokens / 2,
                total_tokens: tokens,
                cost: UsageCost { total: money, ..Default::default() },
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// The same, asking for one tool. A turn that only says something ends the run, so a test
    /// about what happens to the *next* tool call has to put the cost and the call together.
    fn spend_and_call(tokens: u64, money: f64, tool: &str, arguments: Value) -> FakeTurn {
        turn(tokens, money).with_tool_call(tool, arguments)
    }

    fn write() -> Value {
        json!({"path": "made.txt", "content": "by the model"})
    }

    async fn command(session: &tau_coding::CodingSession, line: &str) -> String {
        match session.run_command(line).await {
            Ok(CommandOutcome::Done(text)) => text.unwrap_or_default(),
            Ok(other) => panic!("{line} is not a command that answers: {other:?}"),
            Err(error) => panic!("{line} was refused: {error}"),
        }
    }

    /// What a command line answered when it would not do the thing. A refused command is an
    /// answer in Tau, not a failure: the person sees the sentence and the session goes on.
    async fn refusal(session: &tau_coding::CodingSession, line: &str) -> String {
        match session.run_command(line).await {
            Ok(CommandOutcome::Done(Some(text))) => text,
            Ok(other) => panic!("{line} should have answered with a refusal: {other:?}"),
            Err(error) => panic!("{line} failed outright: {error}"),
        }
    }

    #[tokio::test]
    async fn a_cost_limit_holds_the_doing_tools_back_and_says_why_in_the_conversation() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![spend_and_call(1_000, 0.25, "write", write()), FakeTurn::text("that was the last of it")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        command(&scripted.session, "/budget $0.20").await;
        let events = scripted.ask("do something").await?;

        assert!(!scripted.cwd.join("made.txt").exists(), "a spent budget let a write through");
        let held = scripted.tool_results().into_iter().find(|(text, _)| text.contains("budget is spent")).expect("the write was held back");
        assert!(held.1, "a held-back call is an error the model reads");
        assert!(held.0.contains("describing what is done"), "the reason says what to do instead: {}", held.0);

        // And the model is told, in the conversation, before it has to find out by being blocked.
        let said = format!("{:?}", scripted.provider.requests());
        assert!(said.contains("The budget for this session is spent: $0.20"), "the model was never told: {said}");
        assert!(said.contains("Say what is done, what is not"), "{said}");
        let notices: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                SessionEvent::Notice { message, .. } => Some(message.as_str()),
                _ => None,
            })
            .collect();
        assert!(notices.iter().any(|notice| notice.contains("Budget reached")), "{notices:?}");
        Ok(())
    }

    #[tokio::test]
    async fn a_limit_in_tokens_works_for_a_model_with_no_price() -> Result<(), Box<dyn std::error::Error>> {
        // Nothing reported in money: a local model. Tokens still count, which is the whole reason
        // the command takes two units.
        let turns = vec![spend_and_call(3_000, 0.0, "write", write()), FakeTurn::text("done")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        let said = command(&scripted.session, "/budget 2k").await;
        assert!(said.contains("2.0k tokens"), "{said}");
        scripted.ask("go on").await?;
        assert!(!scripted.cwd.join("made.txt").exists(), "the token limit was passed and nothing was held back");
        let told = format!("{:?}", scripted.provider.requests());
        assert!(told.contains("is spent: 2.0k tokens"), "the model was not told about the tokens: {told}");
        Ok(())
    }

    #[tokio::test]
    async fn reading_still_works_when_the_budget_is_spent() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![
            spend_and_call(1_000, 0.5, "read", json!({"path": "notes.md"})),
            FakeTurn::tool_call("bash", json!({"command": "echo more work", "description": "still working"})),
            FakeTurn::text("finished, honestly"),
        ];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        std::fs::write(scripted.cwd.join("notes.md"), "what was learned\n")?;
        command(&scripted.session, "/budget $0.10").await;
        scripted.ask("wrap up").await?;

        let results = scripted.tool_results();
        assert!(results[0].0.contains("what was learned"), "reading was blocked: {}", results[0].0);
        assert!(results[1].0.contains("budget is spent"), "the command was not held back: {}", results[1].0);
        Ok(())
    }

    #[tokio::test]
    async fn one_crossing_is_said_once_however_many_calls_it_holds_back() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![
            spend_and_call(1_000, 0.5, "write", write()),
            FakeTurn::tool_call("edit", json!({"path": "made.txt", "edits": []})),
            FakeTurn::tool_call("bash", json!({"command": "echo again", "description": "once more"})),
            FakeTurn::text("three tries"),
        ];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        command(&scripted.session, "/budget $0.10").await;
        scripted.ask("go").await?;

        assert_eq!(scripted.tool_results().iter().filter(|(_, failed)| *failed).count(), 3, "all three were held back");
        // The message is in the conversation once. It is in every request after that, because the
        // conversation is what a request is made of — which is why this counts the session's
        // messages rather than the text the provider was sent.
        let told = scripted.session.messages().iter().filter(|message| message.text().contains("The budget for this session is spent")).count();
        assert_eq!(told, 1, "one crossing was announced {told} times");
        Ok(())
    }

    #[tokio::test]
    async fn raising_the_limit_opens_it_again_and_a_new_crossing_is_said_again() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![spend_and_call(1_000, 0.5, "write", write()), FakeTurn::text("blocked"), FakeTurn::text("written")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        command(&scripted.session, "/budget $0.10").await;
        scripted.ask("go").await?;
        assert!(!scripted.cwd.join("made.txt").exists());

        // The person raises it. The same call, in a new run, is allowed, and the announcement is
        // free to be made again if it is ever passed a second time.
        command(&scripted.session, "/budget $10").await;
        assert!(command(&scripted.session, "/budget").await.contains("$10.00"));
        scripted.session.prompt("write it now", tau_coding::session::PromptOptions::default()).await?;
        Ok(())
    }

    #[tokio::test]
    async fn the_status_line_says_where_the_money_went() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![spend_and_call(1_000, 0.25, "read", json!({"path": "notes.md"})), FakeTurn::text("more")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        std::fs::write(scripted.cwd.join("notes.md"), "notes\n")?;
        command(&scripted.session, "/budget $2.00").await;
        let events = scripted.ask("work").await?;
        let statuses: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                SessionEvent::Status { source, key, text: Some(text) } if source == "budget" && key == "budget" => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(!statuses.is_empty(), "the extension published no status");
        assert!(statuses.iter().all(|status| status.contains("of $2.00")), "{statuses:?}");
        assert!(statuses[0].contains("$0.25"), "the first number is what had been spent: {statuses:?}");
        Ok(())
    }

    #[tokio::test]
    async fn a_limit_that_cannot_be_measured_says_so_instead_of_never_firing() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![spend_and_call(1_000, 0.0, "read", json!({"path": "notes.md"})), FakeTurn::text("carried on")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        std::fs::write(scripted.cwd.join("notes.md"), "notes\n")?;
        let said = command(&scripted.session, "/budget $1").await;
        assert!(said.contains("No price is known"), "{said}");
        assert!(said.contains("/budget 2m"), "and it offers the thing that works: {said}");
        scripted.ask("go").await?;
        // Nothing was stopped, because a number that cannot be measured is not a limit. Saying so
        // is the whole behaviour; quietly never firing would be a lie by omission.
        assert!(scripted.tool_results().iter().all(|(_, failed)| !failed), "an unmeasurable cost stopped the work");
        Ok(())
    }

    #[tokio::test]
    async fn a_word_that_is_not_a_limit_is_refused_with_the_two_that_are() -> Result<(), Box<dyn std::error::Error>> {
        let scripted = ScriptedSession::open(vec![FakeTurn::text("hi")], vec![extension()]).await?;
        for written in ["/budget soon", "/budget $", "/budget 0", "/budget -5", "/budget 1.2.3", "/budget 2b"] {
            let problem = refusal(&scripted.session, written).await;
            assert!(problem.starts_with("/budget failed:"), "{written} was not refused: {problem}");
            assert!(problem.contains("/budget $2.50") || problem.contains("more than nothing"), "{written}: {problem}");
        }
        // Nothing was limited by a refusal, so the session is free to work.
        assert!(command(&scripted.session, "/budget").await.contains("No budget is set"));
        Ok(())
    }

    #[test]
    fn money_and_tokens_are_told_apart_by_how_they_are_written() {
        assert_eq!(parse_limit("$2.50"), Ok(Limit::Cost(2.50)));
        assert_eq!(parse_limit("200k"), Ok(Limit::Tokens(200_000)));
        assert_eq!(parse_limit("2m"), Ok(Limit::Tokens(2_000_000)));
        assert_eq!(parse_limit("1500"), Ok(Limit::Tokens(1_500)), "a bare number is tokens");
        assert_eq!(parse_limit(" $10 "), Ok(Limit::Cost(10.0)), "spaces and a round number");
        for wrong in ["2b", "$-1", "0", "", "plenty"] {
            assert!(parse_limit(wrong).is_err(), "{wrong} is not a limit");
        }
    }

    #[test]
    fn a_spent_limit_is_a_different_thing_from_an_unmeasurable_one() {
        let spent = SessionStats { estimated_cost: Some(0.30), input_tokens: 500, output_tokens: 500, ..Default::default() };
        let free = SessionStats { input_tokens: 500, output_tokens: 500, ..Default::default() };
        assert!(Limit::Cost(0.20).passed(&spent));
        assert!(!Limit::Cost(0.20).passed(&free), "no price is not the same as no cost");
        assert_eq!(Limit::Cost(0.20).spent_said(&free), "nothing measurable");
        assert!(Limit::Tokens(900).passed(&spent));
        assert_eq!(Limit::Tokens(1_000).describe(), "1.0k tokens", "the catalogue's own number format");
        assert_eq!(Limit::Cost(2.5).describe(), "$2.50");
    }

    #[test]
    fn a_raised_limit_is_a_fresh_chance_to_be_spent() {
        let guard = Guard::default();
        let spent = SessionStats { estimated_cost: Some(0.30), ..Default::default() };
        guard.set(Some(Limit::Cost(0.20)));
        assert!(guard.crossing(&spent).is_some(), "the first crossing is announced");
        assert!(guard.crossing(&spent).is_none(), "the second is not");
        guard.set(Some(Limit::Cost(0.25)));
        assert!(guard.crossing(&spent).is_some(), "raising a limit a session has already passed announces it again");
        guard.set(Some(Limit::Cost(10.0)));
        assert!(guard.crossing(&spent).is_none(), "and raising it past what is spent clears the whole thing");
    }
}

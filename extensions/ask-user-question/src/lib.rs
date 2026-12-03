//! A tool the model calls to ask the user a question with choices.
//!
//! It shows how a tool reaches the session it runs in: tools are registered before the
//! session exists, so they keep a [`SessionHandle`] and look the session up when they run.
//! The question goes through the session's [`UiBridge`], so it works in the terminal
//! interface and over RPC alike, and says so honestly when nobody is there to answer.
//!
//! The choices are a shortcut, not a fence: asked with [`UiBridge::select_or_type`], the person
//! can type an answer of their own instead of taking one of them, and that answer is reported as
//! what they said rather than squeezed into the nearest option.

use std::time::Duration;

use serde::Deserialize;
use tau_coding::extensions::prelude::*;

#[derive(Deserialize)]
struct Question {
    question: String,
    options: Vec<String>,
    /// How long to wait for an answer. Unset means wait as long as the run allows.
    #[serde(rename = "timeoutSeconds")]
    timeout_seconds: Option<f64>,
}

/// The words the model reads for an answer, and the record of it for the interface.
fn answered(choice: Option<Choice>, options: &[String]) -> AgentToolResult {
    match choice {
        Some(Choice::Selected(index)) => options.get(index).map_or_else(no_answer, |option| {
            AgentToolResult::text(format!("The user selected: {option}")).with_details(json!({ "selected": option, "typed": null }))
        }),
        Some(Choice::Typed(text)) => {
            AgentToolResult::text(format!("The user answered in their own words: {text}")).with_details(json!({ "selected": null, "typed": text }))
        }
        None => no_answer(),
    }
}

/// Nobody chose and nothing was typed. The wording says which, so the model does not read a
/// dismissal as agreement.
fn no_answer() -> AgentToolResult {
    AgentToolResult::text("The user did not answer: no option was chosen and nothing was typed.").with_details(json!({ "selected": null, "typed": null }))
}

async fn ask(session: SessionHandle, arguments: Question) -> ToolResult {
    let question = arguments.question.trim();
    let options: Vec<String> = arguments.options.iter().map(|option| option.trim().to_owned()).collect();
    if question.is_empty() || options.iter().any(String::is_empty) {
        return Err(ToolError::new("The question and every option must have text."));
    }
    let Some(session) = session.get() else { return Err(ToolError::new("The session is not available.")) };
    let ui = session.ui();
    if !ui.is_interactive() {
        return Ok(AgentToolResult::text(
            "Nobody is there to answer: this run has no interactive user. Do not assume an answer; say what you need to know and stop.",
        ));
    }
    let Some(limit) = arguments.timeout_seconds.filter(|seconds| *seconds > 0.0) else {
        return Ok(answered(ui.select_or_type(question, &options).await, &options));
    };

    // Dropping the future is what takes the question off the screen. The interface watches for a
    // closed reply channel and removes a modal nobody is waiting for any more, so a limit asked
    // for here does something a limit wrapped around the *tool call* from outside could not: it
    // leaves nothing behind. A stale dialog that the person answers a minute later would go to a
    // run that has already moved on.
    match tokio::time::timeout(Duration::from_secs_f64(limit), ui.select_or_type(question, &options)).await {
        Ok(choice) => Ok(answered(choice, &options)),
        Err(_elapsed) => Ok(AgentToolResult::text(format!(
            "Nobody answered within {}. The question has been taken off the screen. Do not assume an answer; say what you need to know and stop.",
            seconds(limit)
        ))
        .with_details(json!({"selected": null, "timedOut": true, "seconds": limit}))),
    }
}

/// A limit in the words a person would use: `30 seconds`, `2 minutes`, `1.5 seconds`.
fn seconds(limit: f64) -> String {
    if limit >= 60.0 && (limit / 60.0).fract() == 0.0 {
        return format!("{} minutes", (limit / 60.0) as u64);
    }
    if limit.fract() == 0.0 {
        return format!("{} seconds", limit as u64);
    }
    format!("{limit} seconds")
}

struct AskUserQuestion;

impl Extension for AskUserQuestion {
    fn name(&self) -> &str {
        "ask-user-question"
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        let parameters = json!({
            "type": "object",
            "properties": {
                "question": {"type": "string", "minLength": 1, "description": "The question to show the user."},
                "options": {"type": "array", "minItems": 2, "uniqueItems": true, "items": {"type": "string", "minLength": 1}, "description": "The available answers. The person may also type an answer that is not one of these."},
                "timeoutSeconds": {"type": "number", "exclusiveMinimum": 0, "maximum": 3600, "description": "Stop waiting after this many seconds and take the question off the screen. Without it the question stays until it is answered or the run ends."},
            },
            "required": ["question", "options"],
            "additionalProperties": false,
        });
        let session = api.session();
        let description = "Ask the user one question with options and wait for their answer. Use this when user input is needed before proceeding. They may pick an option or type their own answer.";
        let tool =
            AgentTool::typed("ask_user_question", description, parameters, move |arguments: Question, _context: ToolContext| ask(session.clone(), arguments))
                // One question at a time: two dialogs at once would fight for the screen.
                .sequential()
                .with_prompt_snippet("Ask the user a question with options when their input is needed; they can also type their own answer.")
                .with_prompt_guidelines([
                    "An ask_user_question answer may be one of the options or something the user typed; report what they said, not which option it resembled.",
                    "When ask_user_question reports no answer, do not assume one; ask how the user wants to proceed.",
                ]);
        api.register_tool(tool);
    }
}

/// The entry point `tau install` looks for.
pub fn extension() -> Arc<dyn Extension> {
    Arc::new(AskUserQuestion)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tau_coding::testing::ScriptedSession;
    use tau_coding::testing::fake::FakeTurn;

    /// A user who always picks the second option.
    struct PicksSecond;

    impl UiBridge for PicksSecond {
        fn is_interactive(&self) -> bool {
            true
        }

        fn select<'a>(&'a self, _title: &'a str, _options: &'a [String]) -> BoxFuture<'a, Option<usize>> {
            Box::pin(async { Some(1) })
        }
    }

    /// A user who types an answer instead of taking one of the options.
    struct TypesOwnAnswer;

    impl UiBridge for TypesOwnAnswer {
        fn is_interactive(&self) -> bool {
            true
        }

        fn select_or_type<'a>(&'a self, _title: &'a str, _options: &'a [String]) -> BoxFuture<'a, Option<Choice>> {
            Box::pin(async move { Some(Choice::Typed("neither: sqlite, and no ORM".to_owned())) })
        }
    }

    /// A frontend that answers with an index past the end of the options.
    struct AnswersNonsense;

    impl UiBridge for AnswersNonsense {
        fn is_interactive(&self) -> bool {
            true
        }

        fn select<'a>(&'a self, _title: &'a str, _options: &'a [String]) -> BoxFuture<'a, Option<usize>> {
            Box::pin(async { Some(7) })
        }
    }

    #[tokio::test]
    async fn an_answer_typed_in_rather_than_chosen_reaches_the_model_as_said() -> Result<(), Box<dyn std::error::Error>> {
        let scripted = ScriptedSession::open(script(), vec![extension()]).await?;
        scripted.session.set_ui(Arc::new(TypesOwnAnswer));
        scripted.ask("set up storage").await?;
        // The person's words, not the nearest option: an answer of their own is the finding.
        assert_eq!(scripted.tool_results(), [("The user answered in their own words: neither: sqlite, and no ORM".to_owned(), false)]);
        Ok(())
    }

    #[tokio::test]
    async fn a_frontend_with_no_way_to_type_still_answers_the_question() -> Result<(), Box<dyn std::error::Error>> {
        // The default `select_or_type` falls back to `select`, so a bridge that only knows about
        // options keeps working — which is what every existing bridge in the tree is.
        let scripted = ScriptedSession::open(script(), vec![extension()]).await?;
        scripted.session.set_ui(Arc::new(PicksSecond));
        scripted.ask("set up storage").await?;
        assert_eq!(scripted.tool_results(), [("The user selected: Postgres".to_owned(), false)]);
        Ok(())
    }

    #[tokio::test]
    async fn an_index_past_the_options_is_nobody_answered_and_not_a_panic() -> Result<(), Box<dyn std::error::Error>> {
        let scripted = ScriptedSession::open(script(), vec![extension()]).await?;
        scripted.session.set_ui(Arc::new(AnswersNonsense));
        scripted.ask("set up storage").await?;
        let results = scripted.tool_results();
        assert!(!results[0].1, "a nonsense answer is not a failed call");
        assert!(results[0].0.starts_with("The user did not answer"), "{}", results[0].0);
        assert!(results[0].0.contains("nothing was typed"), "{}", results[0].0);
        Ok(())
    }

    /// A user who never answers, which is what a timeout has to be tested against.
    struct NeverAnswers;

    impl UiBridge for NeverAnswers {
        fn is_interactive(&self) -> bool {
            true
        }

        fn select<'a>(&'a self, _title: &'a str, _options: &'a [String]) -> BoxFuture<'a, Option<usize>> {
            Box::pin(async { std::future::pending::<Option<usize>>().await })
        }
    }

    #[tokio::test]
    async fn a_question_with_a_limit_gives_up_and_says_so() -> Result<(), Box<dyn std::error::Error>> {
        let mut call = json!({"question": "Which database?", "options": ["SQLite", "Postgres"]});
        call["timeoutSeconds"] = json!(0.2);
        let scripted = ScriptedSession::open(vec![FakeTurn::tool_call("ask_user_question", call), FakeTurn::text("ok")], vec![extension()]).await?;
        scripted.session.set_ui(Arc::new(NeverAnswers));
        scripted.ask("set up storage").await?;
        let results = scripted.tool_results();
        assert_eq!(results.len(), 1, "{results:?}");
        assert!(results[0].0.starts_with("Nobody answered within 0.2 seconds"), "{}", results[0].0);
        // The words the model needs are the ones that stop it assuming: the question is gone, and
        // an unanswered question is not a yes.
        assert!(results[0].0.contains("taken off the screen"), "{}", results[0].0);
        assert!(results[0].0.contains("Do not assume an answer"), "{}", results[0].0);
        assert!(!results[0].1, "a timeout is an answer of its own, not a failed call");
        Ok(())
    }

    #[tokio::test]
    async fn an_answer_arriving_first_beats_the_limit() -> Result<(), Box<dyn std::error::Error>> {
        // The limit must not be a race the answer can lose: a user who is quick should not be told
        // they were too slow.
        let mut call = json!({"question": "Which database?", "options": ["SQLite", "Postgres"]});
        call["timeoutSeconds"] = json!(30.0);
        let scripted = ScriptedSession::open(vec![FakeTurn::tool_call("ask_user_question", call), FakeTurn::text("ok")], vec![extension()]).await?;
        scripted.session.set_ui(Arc::new(PicksSecond));
        scripted.ask("set up storage").await?;
        assert_eq!(scripted.tool_results(), [("The user selected: Postgres".to_owned(), false)]);
        Ok(())
    }

    #[test]
    fn the_limit_is_said_the_way_a_person_would_say_it() {
        assert_eq!(seconds(30.0), "30 seconds");
        assert_eq!(seconds(120.0), "2 minutes");
        assert_eq!(seconds(1.5), "1.5 seconds");
        // 90 is a minute and a half, which is not a whole number of minutes and says seconds.
        assert_eq!(seconds(90.0), "90 seconds");
    }

    fn script() -> Vec<FakeTurn> {
        let call = json!({"question": "Which database?", "options": ["SQLite", "Postgres"]});
        vec![FakeTurn::tool_call("ask_user_question", call), FakeTurn::text("Noted.")]
    }

    #[tokio::test]
    async fn the_answer_goes_back_to_the_model() -> Result<(), Box<dyn std::error::Error>> {
        let scripted = ScriptedSession::open(script(), vec![extension()]).await?;
        scripted.session.set_ui(Arc::new(PicksSecond));
        scripted.ask("set up storage").await?;
        assert_eq!(scripted.tool_results(), [("The user selected: Postgres".to_owned(), false)]);
        Ok(())
    }

    #[tokio::test]
    async fn without_a_user_the_tool_says_so_instead_of_guessing() -> Result<(), Box<dyn std::error::Error>> {
        let scripted = ScriptedSession::open(script(), vec![extension()]).await?;
        scripted.ask("set up storage").await?;
        let results = scripted.tool_results();
        assert!(results[0].0.starts_with("Nobody is there to answer"), "{results:?}");
        // Arguments that do not fit the schema never reach the tool.
        let bad = vec![FakeTurn::tool_call("ask_user_question", json!({"question": "Which?", "options": ["only one"]})), FakeTurn::text("ok")];
        let scripted = ScriptedSession::open(bad, vec![extension()]).await?;
        scripted.ask("go").await?;
        assert!(scripted.tool_results()[0].1);
        Ok(())
    }
}

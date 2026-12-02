//! A tool the model calls to ask the user a multiple-choice question.
//!
//! It shows how a tool reaches the session it runs in: tools are registered before the
//! session exists, so they keep a [`SessionHandle`] and look the session up when they run.
//! The question goes through the session's [`UiBridge`], so it works in the terminal
//! interface and over RPC alike, and says so honestly when nobody is there to answer.

use serde::Deserialize;
use tau_coding::extensions::prelude::*;

#[derive(Deserialize)]
struct Question {
    question: String,
    options: Vec<String>,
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
    Ok(match ui.select(question, &options).await {
        Some(index) => AgentToolResult::text(format!("The user selected: {}", options[index])).with_details(json!({"selected": options[index]})),
        None => AgentToolResult::text("The user did not select an option.").with_details(json!({"selected": null})),
    })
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
                "options": {"type": "array", "minItems": 2, "uniqueItems": true, "items": {"type": "string", "minLength": 1}, "description": "The available answers."},
            },
            "required": ["question", "options"],
            "additionalProperties": false,
        });
        let session = api.session();
        let description = "Ask the user one multiple-choice question and wait for their selection. Use this when user input is needed before proceeding.";
        let tool =
            AgentTool::typed("ask_user_question", description, parameters, move |arguments: Question, _context: ToolContext| ask(session.clone(), arguments))
                // One question at a time: two dialogs at once would fight for the screen.
                .sequential()
                .with_prompt_snippet("Ask the user a multiple-choice question when their input is needed.")
                .with_prompt_guidelines(["When ask_user_question reports no selection, do not assume an answer; ask how the user wants to proceed."]);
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

//! A final answer in a fixed shape.
//!
//! The model calls `structured_output` as its last action. The result is marked as
//! terminating, so the run ends there instead of asking the model for one more reply. The
//! answer reaches a person three ways: as text on standard output in print mode, as a
//! full-width uncollapsed block in the interface, and as structured data a program or a
//! renderer can read — in the tool result's `details`:
//!
//! ```text
//! tau --mode json -p "Summarize this repository and submit a structured output." \
//!   | jq 'select(.type == "tool_execution_end") | .result.details'
//! ```

use serde::Deserialize;
use tau_coding::extensions::prelude::*;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Answer {
    headline: String,
    summary: String,
    action_items: Vec<String>,
}

struct StructuredOutput;

impl Extension for StructuredOutput {
    fn name(&self) -> &str {
        "structured-output"
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        let parameters = json!({
            "type": "object",
            "properties": {
                "headline": {"type": "string"},
                "summary": {"type": "string"},
                "actionItems": {"type": "array", "items": {"type": "string"}},
            },
            "required": ["headline", "summary", "actionItems"],
        });
        let description = "Submit a final structured answer. Call this alone as your last action.";
        let tool = AgentTool::typed("structured_output", description, parameters, |answer: Answer, _context: ToolContext| async move {
            let items: String = answer.action_items.iter().map(|item| format!("\n- {item}")).collect();
            let details = json!({"headline": answer.headline, "summary": answer.summary, "actionItems": answer.action_items});
            Ok(AgentToolResult::text(format!("{}\n\n{}{items}", answer.headline, answer.summary)).with_details(details).terminating())
        });
        let tool = tool
            .with_prompt_snippet("Submit a final structured answer.")
            .with_prompt_guidelines(["For structured output, call structured_output alone as your final action."]);
        api.register_tool(tool);
    }
}

/// The entry point `tau install` looks for.
pub fn extension() -> Arc<dyn Extension> {
    Arc::new(StructuredOutput)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tau_coding::testing::ScriptedSession;
    use tau_coding::testing::fake::FakeTurn;

    #[tokio::test]
    async fn the_run_ends_with_the_structured_answer() -> Result<(), Box<dyn std::error::Error>> {
        let answer = json!({"headline": "Small and readable", "summary": "Three layers.", "actionItems": ["Read the README"]});
        // Only one scripted answer: a second model request would fail the run.
        let scripted = ScriptedSession::open(vec![FakeTurn::tool_call("structured_output", answer.clone())], vec![extension()]).await?;
        let events = scripted.ask("summarize").await?;
        assert_eq!(scripted.provider.requests().len(), 1);
        let details = events.iter().find_map(|event| match event {
            SessionEvent::Agent(AgentEvent::ToolExecutionEnd { result, is_error: false, .. }) => Some(result.details.clone()),
            _ => None,
        });
        assert_eq!(details, Some(answer));
        assert_eq!(scripted.tool_results()[0].0, "Small and readable\n\nThree layers.\n- Read the README");
        Ok(())
    }
}

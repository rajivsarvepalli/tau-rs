//! The smallest useful extension: one tool.
//!
//! Try it:
//!
//! ```text
//! tau install extensions/hello-tool
//! tau "greet Ada with the hello tool"
//! ```

use tau_coding::extensions::prelude::*;

struct HelloTool;

impl Extension for HelloTool {
    fn name(&self) -> &str {
        "hello-tool"
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        let parameters = json!({
            "type": "object",
            "properties": {"who": {"type": "string", "description": "Who to greet"}},
        });
        let tool = AgentTool::new("hello", "Greet someone by name.", parameters, |arguments: JsonObject, _context: ToolContext| async move {
            let who = arguments.get("who").and_then(Value::as_str).unwrap_or("world");
            Ok(AgentToolResult::text(format!("Hello, {who}!")))
        });
        api.register_tool(tool.with_prompt_snippet("Greet someone by name."));
    }
}

/// The entry point `tau install` looks for.
pub fn extension() -> Arc<dyn Extension> {
    Arc::new(HelloTool)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tau_coding::testing::ScriptedSession;
    use tau_coding::testing::fake::FakeTurn;

    #[tokio::test]
    async fn the_model_can_call_the_tool() -> Result<(), Box<dyn std::error::Error>> {
        let turns = vec![FakeTurn::tool_call("hello", json!({"who": "Ada"})), FakeTurn::text("Done.")];
        let scripted = ScriptedSession::open(turns, vec![extension()]).await?;
        assert!(scripted.session.system_prompt().text.contains("hello: Greet someone by name."));
        scripted.ask("greet Ada").await?;
        assert_eq!(scripted.tool_results(), [("Hello, Ada!".to_owned(), false)]);
        Ok(())
    }
}

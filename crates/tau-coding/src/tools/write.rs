//! The `write` tool: create or replace a whole UTF-8 text file.

use serde::Deserialize;
use serde_json::json;
use tau_agent::{AgentTool, AgentToolResult, ToolContext, ToolError};

use crate::tools::{ToolEnv, file_lock};

#[derive(Debug, Deserialize)]
struct WriteArgs {
    path: String,
    content: String,
}

pub fn write_tool(env: ToolEnv) -> AgentTool {
    AgentTool::typed(
        "write",
        "Write content to a file. Creates the file if it doesn't exist, overwrites if it does. \
         Automatically creates parent directories.",
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Path to the file to write"},
                "content": {"type": "string", "description": "Content to write to the file"},
            },
            "required": ["path", "content"],
        }),
        move |arguments: WriteArgs, _context: ToolContext| {
            let env = env.clone();
            async move {
                let path = env.resolve(&arguments.path);
                let lock = file_lock(&path);
                let _guard = lock.lock().await;
                if path.is_dir() {
                    return Err(ToolError::new(format!("Could not write file: {}. Path is a directory.", path.display())));
                }
                if let Some(parent) = path.parent() {
                    tokio::fs::create_dir_all(parent).await.map_err(|error| ToolError::new(format!("Could not create {}: {error}", parent.display())))?;
                }
                let created = !path.exists();
                tokio::fs::write(&path, arguments.content.as_bytes())
                    .await
                    .map_err(|error| ToolError::new(format!("Could not write {}: {error}", path.display())))?;
                Ok(AgentToolResult::text(format!("Successfully wrote to {}.", path.display())).with_details(json!({
                    "path": path.display().to_string(),
                    "bytes": arguments.content.len(),
                    "lines": arguments.content.lines().count(),
                    "created": created,
                })))
            }
        },
    )
    .with_prompt_snippet("Create or overwrite files")
    .with_prompt_guidelines(["Use write only for new files or complete rewrites."])
}

#[cfg(test)]
mod tests {
    use super::*;
    use tau_ai::{CancellationToken, JsonObject};

    async fn run(tool: &AgentTool, arguments: serde_json::Value) -> Result<AgentToolResult, ToolError> {
        let arguments: JsonObject = arguments.as_object().cloned().unwrap();
        let checked = tool.check_arguments(&arguments).map_err(ToolError::new)?;
        tool.execute(checked, ToolContext::new("call", CancellationToken::new())).await
    }

    #[tokio::test]
    async fn writes_create_parents_and_overwrite() {
        let directory = tempfile::tempdir().unwrap();
        let tool = write_tool(ToolEnv::new(directory.path()));
        let result = run(&tool, json!({"path": "deep/dir/file.txt", "content": "one\ntwo\n"})).await.unwrap();
        let target = directory.path().join("deep/dir/file.txt");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "one\ntwo\n");
        assert_eq!(result.details["created"], true);
        assert_eq!(result.details["lines"], 2);
        let result = run(&tool, json!({"path": "deep/dir/file.txt", "content": "replaced"})).await.unwrap();
        assert_eq!(result.details["created"], false);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "replaced");
        let error = run(&tool, json!({"path": "deep/dir", "content": "x"})).await.unwrap_err();
        assert!(error.message.contains("Path is a directory"), "{}", error.message);
        let error = run(&tool, json!({"path": "x.txt"})).await.unwrap_err();
        assert!(error.message.contains("content: missing required property"), "{}", error.message);
    }
}

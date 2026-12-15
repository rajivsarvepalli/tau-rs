//! Standing instructions, added to the system prompt of every session.
//!
//! A project's own instructions belong in its `AGENTS.md`. An extension is the place for
//! instructions that should follow *you* into every project.

use tau_coding::extensions::prelude::*;

const PROCEDURE: &str = "Read the complete diff before editing.\n\n\
Run the relevant checks before reporting success:\n\n\
```bash\ncargo test\ncargo clippy --all-targets\n```";

struct ReviewProcedure;

impl Extension for ReviewProcedure {
    fn name(&self) -> &str {
        "prompt-section"
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        api.add_prompt_section(Some("Review procedure"), PROCEDURE);
        api.add_prompt_guideline("Say which checks you ran and what they printed; never report a check you did not run.");
    }
}

/// The entry point `tau install` looks for.
pub fn extension() -> Arc<dyn Extension> {
    Arc::new(ReviewProcedure)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tau_coding::testing::ScriptedSession;

    #[tokio::test]
    async fn the_section_is_in_the_system_prompt_with_its_source() -> Result<(), Box<dyn std::error::Error>> {
        let scripted = ScriptedSession::open(Vec::new(), vec![extension()]).await?;
        let prompt = scripted.session.system_prompt();
        assert!(prompt.text.contains("Review procedure") && prompt.text.contains("cargo clippy --all-targets"));
        assert!(prompt.text.contains("never report a check you did not run"));
        assert!(prompt.sources.iter().any(|source| source.source == "extension prompt-section"));
        Ok(())
    }
}

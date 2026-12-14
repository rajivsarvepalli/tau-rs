//! Running slash commands.

use super::{CodingSession, SessionError, SessionTarget};
use crate::commands::{
    CommandOutcome, FrontendAction, ParsedCommand, Picker, find_builtin, help_text, parse_command, parse_export_args, reserved_command_names,
};
use crate::context_files::ContextFile;
use crate::context_window::estimate_text_tokens;
use crate::extensions::ExtensionContext;
use crate::login::{login_aliases, resolve_login_name};
use crate::prompt_templates::expand_prompt_template;
use crate::stats::{SessionStats, calculate_session_stats, format_cost, format_tokens};
use crate::suggest::closest;
use crate::thinking::ThinkingLevel;
use crate::trust::{TrustDecision, TrustSource};

fn message(text: impl Into<String>) -> CommandOutcome {
    CommandOutcome::Done(Some(text.into()))
}

/// What a person can copy: the answers this conversation has given, oldest first, with the empty
/// ones left out — there is nothing to put on a clipboard in a turn that said nothing.
fn copyable_answers(session: &CodingSession) -> Vec<String> {
    session.messages().iter().filter_map(|message| message.as_assistant()).map(|answer| answer.text()).filter(|text| !text.trim().is_empty()).collect()
}

/// The `back`th answer counting back from the last, and the line that says which one it was. The
/// count goes with the text because a number means nothing on its own: `/copy 2` of two answers is
/// the *first* thing the session ever said.
fn copy_answer(answers: &[String], back: usize) -> CommandOutcome {
    let text = answers[answers.len() - back].clone();
    let said = match back {
        1 => format!("Copied the last of {} answers to the clipboard.", answers.len()),
        back => format!("Copied the answer {back} back of {} to the clipboard.", answers.len()),
    };
    CommandOutcome::Frontend(FrontendAction::Copy { text, said })
}

/// One line of `/context`: the file, about how much it takes, and what share of the instruction
/// text that is. The share is left out when there is nothing to share out, because "0%" of an
/// empty context is a number with no meaning in it.
fn context_line(file: &ContextFile, total: u64) -> String {
    let tokens = estimate_text_tokens(&file.content);
    let share = if total > 0 && tokens > 0 { format!(" ({}%)", (100 * tokens) / total) } else { String::new() };
    format!("- {} — about {}{share}", file.path.display(), format_tokens(tokens))
}

impl CodingSession {
    /// Totals for the active branch, priced with the catalog.
    /// The tool names the run was narrowed to, if it was: what `--tools` and `--no-tools` leave
    /// behind, read back off the session that ran with them.
    pub fn allowed_tools(&self) -> Option<Vec<String>> {
        self.shared.options.allowed_tools.clone()
    }

    pub fn stats(&self) -> SessionStats {
        let core = self.core();
        let pricing = |provider: &str, model: &str, prompt_tokens: u64| core.catalog.provider(provider).and_then(|entry| entry.cost_for(model, prompt_tokens));
        calculate_session_stats(&core.state.path, &pricing)
    }

    /// The text of `/session`.
    pub fn status_text(&self) -> String {
        let model = self.model();
        let usage = self.context_usage();
        let (window, window_source) = self.context_window();
        let budget = self.compaction_budget();
        let stats = self.stats();
        let mut lines =
            vec![format!("Model: {}", model.key()), format!("Working directory: {}", self.cwd().display()), format!("Session: {}", self.session_id())];
        if let Some(name) = self.session_name() {
            lines.push(format!("Session name: {name}"));
        }
        match self.session_file() {
            Some(path) => lines.push(format!("Session file: {}", path.display())),
            None => lines.push("Session file: not written yet".to_owned()),
        }
        // The durable queue belongs in the session's own report: "what is still going to happen
        // here" is the question `/session` is asked, and a prompt queued with `/later` is part of
        // the answer even when nothing is running to say so.
        match self.later().len() {
            0 => {}
            1 => lines.push("Queued to run when this session is quiet: 1 prompt (`/later`)".to_owned()),
            count => lines.push(format!("Queued to run when this session is quiet: {count} prompts (`/later`)")),
        }
        match self.thinking_level() {
            Some(level) => lines.push(format!("Thinking: {level}")),
            None => lines.push("Thinking: not available for this model".to_owned()),
        }
        let percent = usage.fraction_of(window) * 100.0;
        lines.push(format!(
            "Context: about {} of {} tokens ({percent:.0}%), window from the {window_source}",
            format_tokens(usage.total_tokens),
            format_tokens(window)
        ));
        if usage.uses_provider_usage() {
            lines.push(format!(
                "  measured by the provider: {}, estimated since: {}",
                format_tokens(usage.provider_tokens),
                format_tokens(usage.trailing_tokens)
            ));
        } else {
            let parts = (format_tokens(usage.system_tokens), format_tokens(usage.message_tokens), format_tokens(usage.tool_tokens));
            lines.push(format!("  estimated: system {}, messages {}, tools {}", parts.0, parts.1, parts.2));
        }
        if let Some(error) = self.model_limits_error() {
            lines.push(format!("  the provider's own limits are unavailable: {error}"));
        }
        if self.auto_compaction_enabled() {
            lines.push(format!("Automatic compaction: above {} tokens", format_tokens(budget.threshold)));
        } else {
            lines.push("Automatic compaction: off".to_owned());
        }
        lines.push(format!("Turns: {}, tool calls: {}", stats.turn_count, stats.tool_call_count));
        let mut tokens = format!("Tokens: {} in, {} out", format_tokens(stats.input_tokens), format_tokens(stats.output_tokens));
        if let Some(rate) = stats.cache_hit_rate() {
            tokens.push_str(&format!(", {:.0}% of input from cache", rate * 100.0));
        }
        lines.push(tokens);
        if let Some(cost) = stats.estimated_cost {
            lines.push(format!("Estimated cost: {}", format_cost(cost)));
        }
        if let Some(speed) = stats.output_tokens_per_second() {
            lines.push(format!("Output speed: {speed:.0} tokens/s"));
        }
        let resources = self.resources();
        lines.push(format!(
            "Tools: {}, skills: {}, prompt templates: {}, instruction files: {}",
            self.tools().len(),
            resources.skills.len(),
            resources.prompt_templates.len(),
            resources.context_files.len()
        ));
        let extensions = self.extension_names();
        if !extensions.is_empty() {
            lines.push(format!("Extensions: {}", extensions.join(", ")));
        }
        lines.push(format!("Diagnostics: {}", self.diagnostics().len()));
        lines.join("\n")
    }

    fn diagnostics_text(&self, kind: Option<&str>) -> Vec<String> {
        let diagnostics: Vec<String> = self
            .diagnostics()
            .iter()
            .filter(|diagnostic| kind.is_none_or(|kind| diagnostic.kind == kind))
            .map(|diagnostic| format!("- {}", diagnostic.format()))
            .collect();
        if diagnostics.is_empty() {
            return vec!["Diagnostics: none".to_owned()];
        }
        std::iter::once("Diagnostics:".to_owned()).chain(diagnostics).collect()
    }

    fn thinking_command(&self, args: &str) -> Result<Option<ThinkingLevel>, String> {
        let available = self.available_thinking_levels();
        let model = self.model().key();
        if available.is_empty() {
            return Err(format!("Thinking levels are not available for {model}."));
        }
        let names: Vec<&str> = available.iter().map(|level| level.as_str()).collect();
        if args.is_empty() {
            let current = self.thinking_level().map_or("none".to_owned(), |level| level.to_string());
            return Err(format!("Thinking level: {current}\nAvailable levels: {}", names.join(", ")));
        }
        let level: ThinkingLevel = args.parse().map_err(|error: crate::thinking::UnknownThinkingLevel| error.to_string())?;
        Ok(Some(level))
    }

    async fn trust_command(&self, args: &str) -> Result<String, SessionError> {
        let (resources, resolution) = self.project_trust();
        let store = &self.shared.trust_store;
        // A decision is saved and applied in one go. While Tau works the project's files
        // cannot be loaded again, so nothing is saved then either.
        if !args.is_empty() {
            self.require_idle("changing what is trusted")?;
        }
        let saved = match args.to_lowercase().as_str() {
            "" => {
                let state = if resolution.trusted { "trusted" } else { "not trusted" };
                let source = match resolution.source {
                    TrustSource::Empty => "it has nothing that needs trust".to_owned(),
                    TrustSource::Override => "decided for this run only".to_owned(),
                    source => format!("decided by: {}", source.as_str()),
                };
                return Ok(format!(
                    "This project is {state} ({source}).\nProject files that need trust: {}\nUse /trust yes, /trust no or /trust forget to change the saved decision.",
                    resources.describe()
                ));
            }
            "yes" | "y" | "trust" => store.set(&resources.cwd, TrustDecision::Trusted).map(|()| "This project is now trusted.".to_owned()),
            "no" | "n" | "untrust" => store.set(&resources.cwd, TrustDecision::Untrusted).map(|()| "This project is now not trusted.".to_owned()),
            "forget" | "reset" => store.forget(&resources.cwd),
            _ => return Ok("Usage: /trust [yes|no|forget]".to_owned()),
        };
        let saved = saved.map_err(|error| SessionError::Setup(error.0))?;
        // What the user says now replaces what was decided for this run only, by a flag or
        // by an earlier answer.
        self.core().run_trust = None;
        let summary = self.reload().await?;
        let now = if self.project_trust().1.trusted { "Its files are loaded." } else { "Its files are not loaded." };
        Ok(format!("{saved} {now}\n{}", summary.format()))
    }

    /// Whether `text` names a slash command, built in or from an extension: something
    /// [`run_command`](Self::run_command) would run, not send on.
    pub fn is_command(&self, text: &str) -> bool {
        let Some(parsed) = parse_command(text) else { return false };
        if parsed.name.starts_with("skill:") || expand_prompt_template(text, &self.prompt_templates()).is_some() {
            return false;
        }
        find_builtin(&parsed.name).is_some() || self.extension_commands().iter().any(|command| command.answers_to(&parsed.name))
    }

    /// What to answer a `/word` that is nobody's command: the command it was a typo of, or `None`
    /// to send the line on as text.
    ///
    /// Only a plain word is answered. `/etc/hosts are world readable?` is a question about a path,
    /// and taking the slash away from it would be Tau deciding what the person meant to say — the
    /// same mistake in the other direction. The candidates are every name and alias a built-in
    /// command answers to plus the extensions', and the comparison is
    /// [`crate::suggest::closest`]: the bound that grows with the word, with the containment
    /// shortcut the model list uses left out, because `/me` sits inside `/memory` and is nobody's
    /// idea of that command.
    fn suggest_command(&self, parsed: &ParsedCommand) -> Option<String> {
        let name = parsed.name.as_str();
        if name.is_empty() || name.contains(['/', '\\', '.']) {
            return None;
        }
        let extension_commands = self.extension_commands();
        let mut names: Vec<&str> = reserved_command_names();
        names.extend(extension_commands.iter().flat_map(|command| command.names()));
        let mut found: Vec<&str> = Vec::new();
        // An alias is offered as the command it belongs to: `/exit` and `/quit` are the same
        // answer, and listing both reads as a choice between two things that are not different.
        for candidate in closest(name, &names, 3) {
            let wanted: &str = match find_builtin(candidate) {
                Some(spec) => spec.name,
                None => extension_commands
                    .iter()
                    .find(|command| command.names().any(|held| held == candidate))
                    .map(|command| command.name.as_str())
                    .unwrap_or(candidate),
            };
            if !found.contains(&wanted) {
                found.push(wanted);
            }
        }
        let first = *found.first()?;
        Some(match found.len() {
            1 if parsed.args.is_empty() => format!("There is no /{name} command. Did you mean /{first}?"),
            1 => format!("There is no /{name} command. Did you mean /{first} {}?", parsed.args),
            _ => format!(
                "There is no /{name} command. Did you mean {}? `/help` lists them.",
                found.iter().map(|candidate| format!("/{candidate}")).collect::<Vec<_>>().join(" or ")
            ),
        })
    }

    /// Run `text` if it is a slash command.
    ///
    /// Commands that only need the session run here and return their output. Commands that
    /// need a screen come back as a [`FrontendAction`]. Prompt templates and `/skill:` are
    /// not commands: they expand into a prompt, so they return `NotACommand`.
    pub async fn run_command(&self, text: &str) -> Result<CommandOutcome, SessionError> {
        if self.is_closed() {
            return Err(SessionError::Closed);
        }
        let Some(parsed) = parse_command(text) else { return Ok(CommandOutcome::NotACommand) };
        if parsed.name.starts_with("skill:") || expand_prompt_template(text, &self.prompt_templates()).is_some() {
            return Ok(CommandOutcome::NotACommand);
        }
        let Some(spec) = find_builtin(&parsed.name) else {
            let command = self.extension_commands().into_iter().find(|command| command.answers_to(&parsed.name));
            let Some(command) = command else {
                // A word that is one or two characters from a command is answered with the command it
                // meant. Sending it on is the wrong answer here: the model gets a sentence starting
                // with a slash that meant nothing, and the person gets an answer to a question they
                // did not ask. A word that is *nobody's* command is still sent on — see
                // [`suggest_command`] for what counts as one.
                return Ok(match self.suggest_command(&parsed) {
                    Some(said) => message(said),
                    None => CommandOutcome::NotACommand,
                });
            };
            let context = ExtensionContext::new(self.clone(), &command.source);
            let outcome = self.guarded(&command.source, "a command", || command.handler.run(&parsed.args, &context)).await;
            if self.is_closed() && outcome.is_none() {
                return Err(SessionError::Closed);
            }
            return Ok(match outcome {
                Some(Ok(output)) => CommandOutcome::Done(output),
                Some(Err(error)) => message(format!("/{} failed: {error}", command.name)),
                None => message(format!("/{} failed: the extension {} panicked.", command.name, command.source)),
            });
        };
        // A command that takes nothing, handed a word, has to say so. Dropping the word is the
        // failure someone finds out about later: `/new take me back to the tests` started a fresh
        // session and the rest of the sentence went nowhere. Answering `NotACommand` would be worse —
        // the frontend would send the line on as a prompt that begins with a slash nobody typed.
        if !spec.takes_arguments() && !parsed.args.is_empty() {
            return Ok(message(format!(
                "/{} takes nothing after it, so {:?} was not used. `/help` lists the commands and what each takes.",
                parsed.name, parsed.args
            )));
        }
        match self.run_builtin(spec.name, &parsed.args).await {
            // A command that cannot do what was asked says so; it is not a failure of Tau.
            Err(SessionError::Invalid(error) | SessionError::Busy(error)) => Ok(message(error)),
            Err(SessionError::Find(error)) => Ok(message(error.to_string())),
            other => other,
        }
    }

    async fn run_builtin(&self, name: &str, args: &str) -> Result<CommandOutcome, SessionError> {
        let open = |picker: Picker| CommandOutcome::Frontend(FrontendAction::Open(picker));
        Ok(match name {
            "help" => {
                let commands: Vec<(String, String)> = self
                    .extension_commands()
                    .into_iter()
                    .map(|command| {
                        let usage = if command.aliases.is_empty() {
                            command.usage
                        } else {
                            let aliases = command.aliases.iter().map(|alias| format!("/{alias}")).collect::<Vec<_>>().join(", ");
                            format!("{} ({aliases})", command.usage)
                        };
                        (usage, command.description)
                    })
                    .collect();
                message(help_text(&commands))
            }
            "quit" => CommandOutcome::Frontend(FrontendAction::Quit),
            "new" => CommandOutcome::Frontend(FrontendAction::SwitchSession(self.switch_to(SessionTarget::New).await?)),
            "resume" if args.is_empty() => open(Picker::Sessions),
            "resume" => CommandOutcome::Frontend(FrontendAction::SwitchSession(self.switch_to(SessionTarget::Resume(args.to_owned())).await?)),
            "tree" => open(Picker::Tree),
            "retry" => match self.retry(args).await {
                // The run is going, and the events will show it. `NotACommand` here would be the
                // worst possible answer: a frontend told "not a command" sends the line, so `/retry`
                // would type `/retry` to the model.
                Ok(_) => CommandOutcome::Frontend(FrontendAction::Resync(Some("Asking that again. /tree shows the answer you left behind.".to_owned()))),
                // A retry that cannot start is an answer, not a failure of Tau.
                Err(SessionError::Invalid(error) | SessionError::Busy(error)) => message(error),
                Err(error) => return Err(error),
            },
            "later" => self.later_command(args).await?,
            "fork" => CommandOutcome::Frontend(FrontendAction::SwitchSession(self.fork(None).await?)),
            "label" => {
                let Some(point) = self.tree().into_iter().find(|row| row.active) else { return Ok(message("There is nothing to bookmark yet.")) };
                self.set_label(&point.entry_id, Some(args)).await?;
                match args.is_empty() {
                    true => message("Removed the bookmark from this point."),
                    false => message(format!("Bookmarked this point as: {args}. /tree shows bookmarks.")),
                }
            }
            "name" if args.is_empty() => {
                let name = self.session_name().unwrap_or_else(|| "Untitled session".to_owned());
                message(format!("Current session name: {name}\nUsage: /name <new name>"))
            }
            "name" => message(format!("Session renamed: {}", self.set_session_name(args).await?)),
            "compact" => {
                let result = self.compact(Some(args).filter(|args| !args.is_empty())).await?;
                message(format!(
                    "Compacted {} context entries: about {} tokens before, {} after.",
                    result.replaced_entry_count,
                    format_tokens(result.tokens_before),
                    format_tokens(result.estimated_tokens_after)
                ))
            }
            "export" => {
                let request = parse_export_args(args).map_err(SessionError::Invalid)?;
                let report = self.export_report(request.format.unwrap_or_default(), request.destination.as_deref(), request.html)?;
                if let Some(warning) = report.warning {
                    self.notice(crate::events::NoticeLevel::Warning, warning);
                }
                message(format!("Exported the session to {}", report.path.display()))
            }
            "session" => message(self.status_text()),
            "system" => message(self.system_prompt().format_sources()),
            "context" if args == "browse" => open(Picker::Instructions),
            "context" => {
                let files = self.context_files();
                // The paths alone answer "which files"; the figures answer the question people
                // actually have when the context meter climbs, which is "and how much is each one
                // taking". Both are estimates from the file's size, the same rule the meters use,
                // so the two never disagree about what is big.
                let total: u64 = files.iter().map(|file| estimate_text_tokens(&file.content)).sum();
                let mut lines = match files.is_empty() {
                    true => vec!["No project instruction files are loaded.".to_owned()],
                    false => std::iter::once("Project instruction files, broadest first, and about how much each takes:".to_owned())
                        .chain(files.iter().map(|file| context_line(file, total)))
                        .chain(std::iter::once(format!("Total: about {} of instruction text, sent with every turn.", format_tokens(total))))
                        .collect(),
                };
                lines.push(String::new());
                lines.extend(self.diagnostics_text(Some("context")));
                message(lines.join("\n"))
            }
            "resources" => {
                // The counts alone answer "did it load". What people ask next is which ones, and
                // whether a thing costs the context now or only when it is used: that is the
                // difference between a skill folder with forty files in it and a problem.
                let resources = self.resources();
                let mut lines = Vec::new();
                // A mounted harness changes the meaning of every line below it -- its skills are
                // the ones that won, its standing text is what the prompt carries -- so it is said
                // first. Only when there is one: `/resources` is not a place to list what is absent.
                if let Some(mount) = self.harness_mount() {
                    lines.push(format!("Harness: {}", mount.describe()));
                    lines.push(String::new());
                }
                let skills = &resources.skills;
                let offered = skills.iter().filter(|skill| !skill.disable_model_invocation).count();
                lines.push(format!("Skills: {} ({offered} offered to the model)", skills.len()));
                listed(&mut lines, skills.iter().map(|skill| resource_line(&skill.name, estimate_text_tokens(&skill.content), &skill_cost(skill))).collect());
                let templates = &resources.prompt_templates;
                lines.push(format!("\nPrompt templates: {} (nothing is sent until one is used)", templates.len()));
                listed(
                    &mut lines,
                    templates.iter().map(|template| resource_line(&template.name, estimate_text_tokens(&template.content), "tokens when expanded")).collect(),
                );
                let files = &resources.context_files;
                let instruction_tokens: u64 = files.iter().map(|file| estimate_text_tokens(&file.content)).sum();
                lines.push(format!(
                    "\nInstruction files: {} (about {} of context, sent with every turn; /context lists them)",
                    files.len(),
                    format_tokens(instruction_tokens)
                ));
                lines.push(String::new());
                lines.extend(self.diagnostics_text(None));
                message(lines.join("\n"))
            }
            "harness" => message(self.harness_text(args)?),
            "reload" => message(self.reload().await?.format()),
            "model" if args.is_empty() => open(Picker::Models),
            "model" => message(format!("Model: {}", self.set_model_spec(args).await?.key())),
            "local" if args.is_empty() && self.ui().is_interactive() => open(Picker::Local),
            "local" => {
                let command = crate::local::LocalCommand::parse(args).map_err(|error| SessionError::Invalid(error.to_string()))?;
                if command.needs_network() && !self.config().model_discovery_offline() && self.ui().is_interactive() {
                    CommandOutcome::Frontend(FrontendAction::Local(command))
                } else if command.needs_network() && !self.config().model_discovery_offline() {
                    message("Use `tau local` to contact the server explicitly from a terminal.")
                } else {
                    message(self.run_local(command, &tau_ai::CancellationToken::new()).await?)
                }
            }
            "favorites" => open(Picker::Favorites),
            "thinking" => match self.thinking_command(args) {
                Ok(Some(level)) => message(format!("Thinking level: {}", self.set_thinking_level(level).await?)),
                Ok(None) => CommandOutcome::Done(None),
                Err(text) => message(text),
            },
            "tools" => open(Picker::Tools),
            "skills" => open(Picker::Skills),
            "skill" => message("Use /skill:<name> [request] to expand a loaded skill into your prompt."),
            "prompts" => open(Picker::Prompts),
            "theme" if args.is_empty() => open(Picker::Themes),
            "theme" => CommandOutcome::Frontend(FrontendAction::SetTheme(args.to_owned())),
            "sidebar" => CommandOutcome::Frontend(FrontendAction::ToggleSidebar),
            "hotkeys" => CommandOutcome::Frontend(FrontendAction::ShowHotkeys),
            // Only the frontend has the transcript, so it is asked: it knows what was drawn, how wide
            // the frame was, and where a thing scrolled to.
            "find" => CommandOutcome::Frontend(FrontendAction::Find(args.trim().to_owned())),
            "copy" => {
                // `/copy` takes a number to count back through the answers, and says so when it is
                // given anything else. Quietly copying the last answer in reply to `/copy 3` would
                // be worse than refusing: the person pastes the wrong text somewhere and finds out
                // later, from someone else.
                let answers = copyable_answers(self);
                let which = args.trim();
                if answers.is_empty() {
                    message("There is no answer to copy yet.".to_owned())
                } else if which.is_empty() {
                    copy_answer(&answers, 1)
                } else {
                    match which.parse::<usize>() {
                        Ok(back) if (1..=answers.len()).contains(&back) => copy_answer(&answers, back),
                        Ok(back) => message(format!(
                            "There are {} answers in this conversation, so /copy {back} is none of them. `/copy` takes the last; `/copy {}` takes the first.",
                            answers.len(),
                            answers.len()
                        )),
                        Err(_) => message(format!("`/copy` takes a number to count back through the answers, not \"{which}\". `/copy` alone takes the last.")),
                    }
                }
            }
            "edit" => {
                // `/edit review src/x.rs` is the template `/review src/x.rs`, rendered into the
                // input instead of sent. The whole line is handed to the same parser `/review` itself
                // goes through, so quoting and `$1` substitution cannot mean one thing here and
                // another thing there -- one expansion rule, not one per entry point.
                let line = args.trim();
                if line.is_empty() {
                    return Ok(message("Which template? /edit <name> [arguments]. /prompts lists the ones you have."));
                }
                let named = format!("/{line}");
                let templates = self.prompt_templates();
                match crate::prompt_templates::expand_prompt_template(&named, &templates) {
                    // Nothing was named by that line. Saying which word was not recognised is the
                    // only part of the answer a person can act on.
                    None => {
                        let first = line.split_whitespace().next().unwrap_or(line);
                        message(format!("There is no prompt template named \"{first}\". /prompts lists them."))
                    }
                    Some(expanded) => CommandOutcome::Frontend(FrontendAction::Compose(expanded)),
                }
            }
            "trust" => message(self.trust_command(args).await?),
            "login" if args.is_empty() => open(Picker::Login),
            "login" => {
                let (provider, method) = resolve_login_name(args);
                let catalog = self.catalog();
                if catalog.provider(&provider).is_none() {
                    let names: Vec<&str> = catalog.providers.iter().map(|entry| entry.name.as_str()).chain(login_aliases()).collect();
                    return Ok(message(format!("Unknown login provider: {provider}\nAvailable providers: {}", names.join(", "))));
                }
                CommandOutcome::Frontend(FrontendAction::Login { provider, method: method.map(|method| method.wire_name().to_owned()) })
            }
            "logout" if args.is_empty() => open(Picker::Logout),
            "logout" => message(self.logout(args)?),
            _ => CommandOutcome::NotACommand,
        })
    }
}

/// One line of `/resources`: the name, what it costs, and when that cost is paid.
/// A harness as a page: every component, what it costs, and what is wrong with it. The order is the
/// order the components are mounted in, so the always-on text a request pays for is at the top.
pub(crate) fn harness_report(harness: &crate::harness::Harness) -> String {
    use crate::harness::{ComponentKind, shown};

    let mut lines = vec![format!("Harness: {}", shown(harness.root())), harness.cost().format()];
    let mut problems = harness.validate();
    problems.retain(|note| note.severity != crate::resources::Severity::Info);
    for kind in ComponentKind::all() {
        let components = harness.of_kind(kind);
        if components.is_empty() {
            continue;
        }
        lines.push(format!("\n{} ({}):", kind.as_str(), components.len()));
        for component in components {
            let cost = if component.is_always_on() { "every request" } else { "when used" };
            let description = component.description.as_deref().unwrap_or("");
            lines.push(format!(
                "  {} · {} B · {cost}{}",
                component.path,
                component.bytes,
                if description.is_empty() { String::new() } else { format!(" · {description}") }
            ));
        }
    }
    if lines.len() == 2 {
        lines.push("\nNothing in it: a harness with no components changes nothing about a session.".to_owned());
    }
    if !problems.is_empty() {
        lines.push(String::new());
        for note in &problems {
            lines.push(format!("  {}", note.format()));
        }
    }
    lines.push(String::new());
    lines.push("`tau harness validate|diff|run|improve <DIR>` for the same outside a session.".to_owned());
    lines.join("\n")
}

fn resource_line(name: &str, tokens: u64, when: &str) -> String {
    format!("- {name} (about {} {when})", format_tokens(tokens))
}

/// How a skill's body is paid for, said as part of its line. An invocation costs the body, and a
/// skill the model is not offered costs nothing until someone names it -- which is the fact a
/// `disable-model-invocation` file exists to express, and one the counts alone never showed.
fn skill_cost(skill: &crate::skills::Skill) -> String {
    match skill.disable_model_invocation {
        true => "tokens when used, and the model is not offered it".to_owned(),
        false => "tokens when used".to_owned(),
    }
}

/// The rows under a heading, with a last line when there are more than fit. A folder of sixty
/// skills is a fact about the machine, not a page to read at the prompt.
fn listed(lines: &mut Vec<String>, rows: Vec<String>) {
    const LISTED: usize = 20;
    let more = rows.len().saturating_sub(LISTED);
    lines.extend(rows.into_iter().take(LISTED));
    if more > 0 {
        lines.push(format!("- … and {more} more"));
    }
}

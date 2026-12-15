//! Extensions: Rust code compiled into the binary that adds to a coding session.
//!
//! An extension is a type that implements [`Extension`]. It can register tools, slash
//! commands, system prompt text and providers, watch every session event, and step in before
//! input is sent or a tool runs. Extensions are ordinary crates: the built-in ones live in this
//! workspace, and `tau install` builds a binary that links others in. Nothing is loaded from a
//! project at run time, so opening a repository never runs its code.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;

use serde_json::Value;
use tau_agent::message::CustomMessage;
use tau_agent::{AgentTool, ToolGate, ToolOutcome};
use tau_ai::{BoxFuture, Message, ModelProvider, ToolCall};

use crate::catalog::{ProviderEntry, ProviderTable};
use crate::events::{NoticeLevel, SessionEvent};
use crate::paths::TauPaths;
use crate::session::{CodingSession, ExtensionSession, SessionHandle};
use crate::system_prompt::PromptSection;

/// Who submitted a piece of input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InputSource {
    /// A person, in a frontend.
    #[default]
    Interactive,
    /// A program driving Tau over RPC or as a library.
    Api,
    /// An extension.
    Extension,
}

/// Input on its way to the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputEvent {
    pub text: String,
    pub source: InputSource,
    /// Whether the agent is running, so the input would be queued.
    pub while_running: bool,
}

/// What an extension says about a key press, in the one place a key press is offered to it: a key
/// that no binding of Tau's claimed. See [`Extension::on_key`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum KeyAction {
    /// Not this extension's key. Give it to the editor, and offer it to the next extension.
    #[default]
    Pass,
    /// This extension took the key. It reaches nothing else -- not the editor, not the next
    /// extension.
    Consume,
}

/// A key press, in the form an extension may hold: no terminal library types cross this boundary,
/// so an extension does not depend on which crate is reading the terminal today.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyEventView {
    /// A short canonical spelling: `f2`, `ctrl+g`, `shift+f2`, `alt+p`, `enter`, `backspace`.
    /// A plain printable character is its own name.
    pub key: String,
    /// The character typed, when the key typed one. `ctrl+g` has none; `shift+a` is `A`.
    pub character: Option<char>,
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
}

/// What an extension does with input.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum InputAction {
    /// Leave it alone.
    #[default]
    Continue,
    /// Send this text instead.
    Transform(String),
    /// The extension dealt with it; nothing is sent. The text, if any, is shown to the user.
    Handled(Option<String>),
}

/// The handler of a slash command an extension registers. It returns text to show, or an
/// error to show.
pub trait CommandHandler: Send + Sync {
    fn run<'a>(&'a self, args: &'a str, context: &'a ExtensionContext) -> BoxFuture<'a, Result<Option<String>, String>>;
}

impl<F, Fut> CommandHandler for F
where
    F: Fn(String, ExtensionContext) -> Fut + Send + Sync,
    Fut: Future<Output = Result<Option<String>, String>> + Send + 'static,
{
    fn run<'a>(&'a self, args: &'a str, context: &'a ExtensionContext) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(self(args.to_owned(), context.clone()))
    }
}

/// A slash command provided by an extension.
#[derive(Clone)]
pub struct ExtensionCommand {
    /// Without the leading slash.
    pub name: String,
    pub description: String,
    pub usage: String,
    pub aliases: Vec<String>,
    /// The extension that registered it.
    pub source: String,
    pub handler: Arc<dyn CommandHandler>,
}

impl ExtensionCommand {
    pub fn names(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.name.as_str()).chain(self.aliases.iter().map(String::as_str))
    }

    pub(crate) fn answers_to(&self, name: &str) -> bool {
        self.names().any(|candidate| candidate == name)
    }
}

impl std::fmt::Debug for ExtensionCommand {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("ExtensionCommand").field("name", &self.name).field("source", &self.source).finish_non_exhaustive()
    }
}

/// Turns a custom message into text for display. Frontends style the result as Markdown.
pub trait MessageRenderer: Send + Sync {
    fn render(&self, message: &CustomMessage, expanded: bool) -> Option<String>;
}

impl<F: Fn(&CustomMessage, bool) -> Option<String> + Send + Sync> MessageRenderer for F {
    fn render(&self, message: &CustomMessage, expanded: bool) -> Option<String> {
        self(message, expanded)
    }
}

/// What an extension is shown about one tool call, to draw it.
///
/// [`title`](Self::title) is what Tau would have written. Returning `None` keeps it, so an
/// extension that draws only some tools changes nothing about the others.
#[derive(Debug)]
pub struct ToolCallView<'a> {
    /// Which tool is being called, as the model named it.
    pub name: &'a str,
    /// The arguments exactly as they arrived, before any repair against the tool's schema.
    pub arguments: &'a tau_ai::JsonObject,
    /// The line Tau would have drawn: `read src/lib.rs`, `$ cargo test`, and so on.
    pub title: &'a str,
    /// The session's working directory, for turning a path in the arguments into a relative one.
    pub cwd: &'a std::path::Path,
}

/// What an extension is shown about one tool result, to draw it.
#[derive(Debug)]
pub struct ToolResultView<'a> {
    /// Which tool answered.
    pub name: &'a str,
    /// The text of the result, which is what the model was given.
    pub text: &'a str,
    /// The structured payload the tool attached, or `Value::Null`. This is what a tool like
    /// `structured_output` carries its answer in: `text` is the rendering for the model, `details` is
    /// the data for the person reading a terminal that can draw shapes.
    pub details: &'a Value,
    /// True when the tool ended the run with this result — it *is* the answer rather than a step
    /// towards it. A renderer can give that line the weight of an answer instead of a log entry.
    pub submitted: bool,
    /// Whether the call failed.
    pub is_error: bool,
    /// Whether the person has asked to see everything (Ctrl+O). A renderer that ignores this and
    /// always returns the whole result makes the fold a lie.
    pub expanded: bool,
}

/// Decides how one tool's call and result are displayed, instead of the line Tau draws for
/// every tool. Frontends style what comes back as Markdown.
///
/// Both methods have a default that returns `None`, so an extension that only wants to draw
/// results says so with one method.
pub trait ToolRenderer: Send + Sync {
    /// The one-line description of the call. `None` keeps Tau's.
    fn render_call(&self, _call: &ToolCallView) -> Option<String> {
        None
    }

    /// The result, as it should read. `None` keeps Tau's rendering of the text.
    fn render_result(&self, _result: &ToolResultView) -> Option<String> {
        None
    }
}

/// One line an extension draws outside the transcript, in the strip between the status line and
/// what is being typed.
///
/// It is a *line*, not a region: an extension that can size and place arbitrary output can make the
/// thing the person is typing disappear, and there is no good way to arbitrate two extensions that
/// both want the same rows. One line each, in registration order, and the strip gives way to the
/// input when the terminal is short.
pub trait Widget: Send + Sync {
    /// What to draw, or `None` for nothing at all. Called on every frame, so a widget may read the
    /// session's live counters -- that is the point of it. Keep it cheap: this is in the draw path,
    /// which is why it is synchronous when most of an extension's hooks are not.
    fn render(&self, view: &WidgetView) -> Option<String>;
}

/// What a widget may see: a snapshot of the figures a status line is made of, with no way back to
/// the session.
///
/// The figures are the ones the session already computes for `/session` and the sidebar, which is
/// why cost is here: an extension asked to draw a line about money should be shown the same number
/// Tau shows, not keep a private tally that can disagree with it.
///
/// `None` on `estimated_cost` means what [`crate::stats::SessionStats::estimated_cost`] means: some
/// request in this conversation has no known price, so a total would be a number too low to trust.
/// A cost widget that reads that as zero and prints `$0.00` is the bug this field's shape prevents.
#[derive(Debug, Clone)]
pub struct WidgetView {
    /// The project directory, as the session holds it.
    pub cwd: std::path::PathBuf,
    /// The model answering, `provider/model`.
    pub model: String,
    /// Whether a turn is running right now.
    pub running: bool,
    /// How many messages the conversation holds.
    pub message_count: usize,
    /// The session's name, when it has one.
    pub session_name: Option<String>,
    /// Tokens the model has been given: fresh input plus everything read from and written to the
    /// cache, which is the number the context is measured by.
    pub input_tokens: u64,
    /// Tokens the model has produced.
    pub output_tokens: u64,
    /// What the conversation has cost, in US dollars, when every request has a known price.
    pub estimated_cost: Option<f64>,
    /// How many times the person has asked for something, which is not the number of messages when
    /// one answer makes several.
    pub turn_count: u64,
}

/// What a session's extensions asked to draw, in a form a frame can hold.
///
/// The lookups and the panic guards live here rather than in whichever front end is drawing, so
/// that a broken renderer is swallowed the same way in the terminal, in a test, and in whatever is
/// written next. A renderer that panics has no opinion, and Tau draws its own line.
#[derive(Clone, Default)]
pub struct DrawOpinions {
    tools: std::sync::Arc<std::collections::BTreeMap<String, std::sync::Arc<dyn ToolRenderer>>>,
    messages: std::sync::Arc<std::collections::BTreeMap<String, std::sync::Arc<dyn MessageRenderer>>>,
    widgets: std::sync::Arc<Vec<std::sync::Arc<dyn Widget>>>,
}

impl DrawOpinions {
    pub(crate) fn new(
        tools: std::collections::BTreeMap<String, std::sync::Arc<dyn ToolRenderer>>,
        messages: std::collections::BTreeMap<String, std::sync::Arc<dyn MessageRenderer>>,
        widgets: std::sync::Arc<Vec<std::sync::Arc<dyn Widget>>>,
    ) -> Self {
        Self { tools: std::sync::Arc::new(tools), messages: std::sync::Arc::new(messages), widgets }
    }

    /// Every widget's line, in registration order, with the ones that draw nothing left out.
    ///
    /// A widget that panics draws nothing, like a renderer: the strip is decoration, and taking the
    /// interface down with it would make the failure the person's problem rather than the
    /// extension's.
    pub fn widget_lines(&self, view: &WidgetView) -> Vec<String> {
        self.widgets
            .iter()
            .filter_map(|widget| match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| widget.render(view))) {
                Ok(Some(line)) if !line.trim().is_empty() => Some(line),
                Ok(_) => None,
                Err(panic) => {
                    tau_agent::discard_panic(panic);
                    None
                }
            })
            .collect()
    }

    /// The line under a tool's mark. `None` means no extension drew this one.
    pub fn call(&self, name: &str, arguments: &tau_ai::JsonObject, title: &str, cwd: &std::path::Path) -> Option<String> {
        let renderer = self.tools.get(name)?;
        let view = ToolCallView { name, arguments, title, cwd };
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| renderer.render_call(&view))) {
            Ok(Some(drawn)) if !drawn.trim().is_empty() => Some(drawn),
            Ok(_) => None,
            Err(panic) => {
                tau_agent::discard_panic(panic);
                None
            }
        }
    }

    /// The text of a tool's result. `None` means "show the result the plain way".
    #[allow(clippy::too_many_arguments)]
    pub fn result(&self, name: &str, text: &str, details: &Value, submitted: bool, is_error: bool, expanded: bool) -> Option<String> {
        let renderer = self.tools.get(name)?;
        let view = ToolResultView { name, text, details, submitted, is_error, expanded };
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| renderer.render_result(&view))) {
            Ok(rendered) => rendered,
            Err(panic) => {
                tau_agent::discard_panic(panic);
                None
            }
        }
    }

    /// A custom message, drawn by the extension that made it. `None` means show its text.
    pub fn message(&self, message: &tau_agent::CustomMessage, expanded: bool) -> Option<String> {
        let renderer = self.messages.get(&message.custom_type)?;
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| renderer.render(message, expanded))) {
            Ok(rendered) => rendered,
            Err(panic) => {
                tau_agent::discard_panic(panic);
                None
            }
        }
    }
}

impl std::fmt::Debug for DrawOpinions {
    /// The counts are the useful part of a diagnosis: which tools an extension redrew, and how
    /// many message types. The renderers themselves are closures and have nothing to print.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DrawOpinions")
            .field("tools", &self.tools.keys().collect::<Vec<_>>())
            .field("messages", &self.messages.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// Builds the provider for a model an extension serves itself, such as a local runtime.
pub trait ProviderFactory: Send + Sync {
    fn build(&self, entry: &ProviderEntry, model: &str) -> Result<Arc<dyn ModelProvider>, String>;
}

impl<F: Fn(&ProviderEntry, &str) -> Result<Arc<dyn ModelProvider>, String> + Send + Sync> ProviderFactory for F {
    fn build(&self, entry: &ProviderEntry, model: &str) -> Result<Arc<dyn ModelProvider>, String> {
        self(entry, model)
    }
}

/// A tool and the extension it came from.
#[derive(Debug, Clone)]
pub struct SourcedTool {
    pub source: String,
    pub tool: AgentTool,
}

/// Everything the extensions of a session registered.
#[derive(Default, Clone)]
pub struct Registrations {
    pub tools: Vec<SourcedTool>,
    pub commands: Vec<ExtensionCommand>,
    pub guidelines: Vec<String>,
    pub sections: Vec<PromptSection>,
    pub providers: Vec<ProviderTable>,
    pub provider_factories: BTreeMap<String, Arc<dyn ProviderFactory>>,
    pub renderers: BTreeMap<String, Arc<dyn MessageRenderer>>,
    /// Renderers keyed by the *tool* they draw, so a third-party tool can be drawn by an
    /// extension the way a custom message is.
    pub tool_renderers: BTreeMap<String, Arc<dyn ToolRenderer>>,
    /// Lines extensions draw above the input, in registration order. A list rather than a map:
    /// two widgets can coexist, and there is no name to argue about.
    pub widgets: Vec<Arc<dyn Widget>>,
    /// The names of everything that registered, in installation order, whether or not it
    /// registered anything. A hook-only extension has no tool, command or section to be found
    /// through, and a harness that names it still needs an answer about whether it is in the run.
    pub extensions: Vec<String>,
    /// Problems found while registering, such as two extensions claiming one command.
    pub problems: Vec<String>,
    /// Filled in with the session once it is open.
    pub session: SessionHandle,
}

impl std::fmt::Debug for Registrations {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Registrations")
            .field("tools", &self.tools.iter().map(|tool| tool.tool.name.as_str()).collect::<Vec<_>>())
            .field("commands", &self.commands.iter().map(|command| command.name.as_str()).collect::<Vec<_>>())
            .field("providers", &self.providers.iter().map(|provider| provider.name.as_str()).collect::<Vec<_>>())
            .field("problems", &self.problems)
            .finish_non_exhaustive()
    }
}

/// What an extension registers through, in [`Extension::register`].
#[derive(Debug)]
pub struct ExtensionApi<'a> {
    extension: &'a str,
    cwd: &'a Path,
    paths: &'a TauPaths,
    registrations: &'a mut Registrations,
}

impl<'a> ExtensionApi<'a> {
    pub(crate) fn new(extension: &'a str, cwd: &'a Path, paths: &'a TauPaths, registrations: &'a mut Registrations) -> Self {
        Self { extension, cwd, paths, registrations }
    }

    /// The working directory of the session being set up.
    pub fn cwd(&self) -> &Path {
        self.cwd
    }

    pub fn paths(&self) -> &TauPaths {
        self.paths
    }

    /// A handle a tool can keep to reach the session later: to ask the user something, to
    /// read the conversation, to queue a message. The session does not exist yet while
    /// extensions register, so the handle is empty until it does.
    pub fn session(&self) -> SessionHandle {
        self.registrations.session.clone()
    }

    /// Add a tool. A tool with the name of a built-in one replaces it.
    pub fn register_tool(&mut self, tool: AgentTool) {
        self.registrations.tools.retain(|existing| existing.tool.name != tool.name);
        self.registrations.tools.push(SourcedTool { source: self.extension.to_owned(), tool });
    }

    /// Add a slash command. Built-in commands and commands registered earlier keep their names.
    pub fn register_command(&mut self, name: &str, description: &str, handler: impl CommandHandler + 'static) {
        self.register_command_with_details(name, description, "", &[], handler);
    }

    /// Register a command, one usage line for help, and alternate names for the same handler.
    /// If any name is unavailable, nothing is registered.
    pub fn register_command_with_details(&mut self, name: &str, description: &str, usage: &str, aliases: &[&str], handler: impl CommandHandler + 'static) {
        let normalize = |value: &str| value.trim().trim_start_matches('/').to_lowercase();
        let name = normalize(name);
        let aliases: Vec<String> = aliases.iter().map(|alias| normalize(alias)).collect();
        let mut seen = std::collections::BTreeSet::new();
        for candidate in std::iter::once(&name).chain(&aliases) {
            let invalid =
                candidate.is_empty() || candidate.starts_with("skill:") || candidate.contains(|ch: char| ch.is_whitespace() || ch.is_control() || ch == '/');
            let taken = !seen.insert(candidate)
                || crate::commands::find_builtin(candidate).is_some()
                || self.registrations.commands.iter().any(|command| command.answers_to(candidate));
            if invalid || taken {
                self.registrations
                    .problems
                    .push(format!("extension {} could not register the command /{candidate}: the name is taken or invalid", self.extension));
                return;
            }
        }
        let usage = usage.lines().next().unwrap_or_default().trim();
        self.registrations.commands.push(ExtensionCommand {
            usage: if usage.is_empty() { format!("/{name}") } else { usage.to_owned() },
            name,
            aliases,
            description: description.to_owned(),
            source: self.extension.to_owned(),
            handler: Arc::new(handler),
        });
    }

    /// Add one line to the guidelines of the system prompt.
    pub fn add_prompt_guideline(&mut self, guideline: &str) {
        let guideline = guideline.trim();
        if !guideline.is_empty() {
            self.registrations.guidelines.push(guideline.to_owned());
        }
    }

    /// Add a section to the system prompt.
    pub fn add_prompt_section(&mut self, title: Option<&str>, body: &str) {
        if body.trim().is_empty() {
            return;
        }
        let section = PromptSection { title: title.map(str::to_owned), body: body.trim().to_owned(), source: format!("extension {}", self.extension) };
        self.registrations.sections.push(section);
    }

    /// Add a provider, or change a built-in one, with the same table a user writes in
    /// `config.toml`.
    pub fn register_provider(&mut self, table: ProviderTable) {
        self.registrations.providers.push(table);
    }

    /// Serve the models of provider `name` with the extension's own [`ModelProvider`].
    pub fn register_provider_factory(&mut self, name: &str, factory: impl ProviderFactory + 'static) {
        self.registrations.provider_factories.insert(name.to_owned(), Arc::new(factory));
    }

    /// Decide how custom messages of one type are displayed.
    pub fn register_message_renderer(&mut self, custom_type: &str, renderer: impl MessageRenderer + 'static) {
        self.registrations.renderers.insert(custom_type.to_owned(), Arc::new(renderer));
    }

    /// Decide how one tool's call and result are displayed.
    ///
    /// The name is the tool's, as the model calls it: `bash`, `read`, or the name an extension
    /// registered its own tool under. Any tool can be drawn, including a built-in one and one
    /// this extension did not provide — which is the point: the extension that adds a search
    /// tool is the one that knows what a good line for its result looks like.
    /// Draw one line of your own in the strip above the input. Order is registration order.
    pub fn register_widget(&mut self, widget: impl Widget + 'static) {
        self.registrations.widgets.push(Arc::new(widget));
    }

    pub fn register_tool_renderer(&mut self, tool_name: &str, renderer: impl ToolRenderer + 'static) {
        self.registrations.tool_renderers.insert(tool_name.to_owned(), Arc::new(renderer));
    }
}

/// The trust policies of the extensions that have one, in load order.
///
/// Built from the extensions themselves rather than from `Registrations`, because the question it
/// answers is asked before any of them is registered: whether to load a project's files is decided
/// first, and registration is one of the things that reading those files would allow.
pub fn trust_policies(extensions: &[std::sync::Arc<dyn Extension>]) -> crate::trust::TrustPolicies {
    crate::trust::TrustPolicies(
        extensions.iter().filter_map(|extension| extension.trust_policy().map(|policy| (extension.name().to_owned(), policy))).collect(),
    )
}

/// What an extension is handed when it is called: the session, and a way to talk to the user.
#[derive(Clone)]
pub struct ExtensionContext {
    /// The session the extension is part of. Request shutdown here; the owner waits for it.
    pub session: ExtensionSession,
    extension: Arc<str>,
}

impl std::fmt::Debug for ExtensionContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("ExtensionContext").field("extension", &self.extension).finish_non_exhaustive()
    }
}

impl ExtensionContext {
    pub(crate) fn new(session: CodingSession, extension: &str) -> Self {
        Self { session: ExtensionSession::new(session), extension: Arc::from(extension) }
    }

    pub fn extension_name(&self) -> &str {
        &self.extension
    }

    /// Show a message to the user. It is not part of the conversation.
    pub fn notify(&self, message: impl Into<String>, level: NoticeLevel) {
        self.session.inner.publish(SessionEvent::Notice { level, message: message.into(), source: Some(self.extension.to_string()) });
    }

    /// Set a line of status for frontends to show, or remove it with `None`.
    pub fn set_status(&self, key: &str, text: Option<&str>) {
        let event = SessionEvent::Status { source: self.extension.to_string(), key: key.to_owned(), text: text.map(str::to_owned) };
        self.session.inner.publish(event);
    }

    /// Ask the user something. Check [`UiBridge::is_interactive`] first when the answer matters.
    pub fn ui(&self) -> Arc<dyn UiBridge> {
        self.session.ui()
    }
}

/// How a person answered a question that offered choices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    /// The index in the options of the one they chose.
    Selected(usize),
    /// What they typed instead of choosing a row. Only a question asked with
    /// [`UiBridge::select_or_type`] can come back this way: a frontend that offers the options
    /// and nothing else answers with [`Choice::Selected`] or not at all.
    Typed(String),
}

/// A frontend that can ask the user questions on behalf of extensions.
///
/// Every method returns `None` when nobody answered: there is no person, or they dismissed
/// the question.
pub trait UiBridge: Send + Sync {
    fn is_interactive(&self) -> bool {
        false
    }

    /// Pick one of `options`, or answer in the person's own words.
    ///
    /// The default asks [`UiBridge::select`] and reports a choice as [`Choice::Selected`], so a
    /// frontend that has no way to take typed text still answers a question that asks for one.
    /// A frontend that can type should override this and offer the text as an answer of its own.
    fn select_or_type<'a>(&'a self, title: &'a str, options: &'a [String]) -> BoxFuture<'a, Option<Choice>> {
        Box::pin(async move { self.select(title, options).await.map(Choice::Selected) })
    }

    /// Pick one of `options`. Returns its index.
    fn select<'a>(&'a self, title: &'a str, options: &'a [String]) -> BoxFuture<'a, Option<usize>> {
        let _ = (title, options);
        Box::pin(async { None })
    }

    fn confirm<'a>(&'a self, title: &'a str, message: &'a str) -> BoxFuture<'a, Option<bool>> {
        let _ = (title, message);
        Box::pin(async { None })
    }

    fn input<'a>(&'a self, title: &'a str, placeholder: Option<&'a str>) -> BoxFuture<'a, Option<String>> {
        let _ = (title, placeholder);
        Box::pin(async { None })
    }
}

/// The bridge of a frontend without a person: every question goes unanswered.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoUi;

impl UiBridge for NoUi {}

/// Code that takes part in a coding session.
///
/// Every method but `name` has a default that does nothing. A dispatch normally calls hooks
/// in installation order and awaits each one. Settled and automatic-title callbacks can time
/// out, and shutdown runs concurrently. Already-admitted native callbacks cannot be preempted.
pub trait Extension: Send + Sync {
    /// A short, unique name, used in diagnostics and as the source of what it registers.
    fn name(&self) -> &str;

    /// Register tools, commands, prompt text and providers. Called when a session is opened
    /// and again on `/reload`.
    fn register(&self, api: &mut ExtensionApi<'_>) {
        let _ = api;
    }

    /// A rule about whether this project's own files may load, asked **before** anybody is asked.
    ///
    /// An extension can refuse; it cannot grant. See [`TrustPolicy`](crate::trust::TrustPolicy) for
    /// why that asymmetry is the whole design, and note that `--approve` outranks a policy: the flag
    /// is a person speaking, and Tau's guard exists to inform them, not to overrule them.
    ///
    /// Called while the session is opening, before resources are read, so a policy must answer from
    /// the request alone: the working directory and the kinds of protected resource found there.
    fn trust_policy(&self) -> Option<std::sync::Arc<dyn crate::trust::TrustPolicy>> {
        None
    }

    /// Session events, other than notices and statuses. Dispatches from separate operations can overlap.
    fn on_event<'a>(&'a self, event: &'a SessionEvent, context: &'a ExtensionContext) -> BoxFuture<'a, ()> {
        let _ = (event, context);
        Box::pin(async {})
    }

    /// Input before it is expanded and sent.
    fn on_input<'a>(&'a self, input: &'a InputEvent, context: &'a ExtensionContext) -> BoxFuture<'a, InputAction> {
        let _ = (input, context);
        Box::pin(async { InputAction::Continue })
    }

    /// A key that no binding of Tau's claimed, offered before the editor sees it. The first
    /// extension to return [`KeyAction::Consume`] wins, and the key reaches nothing after that.
    ///
    /// **Synchronous, on purpose, while nearly every other hook is not.** This is in the path a
    /// keystroke takes. An async hook here would mean either a key that waits on a future an
    /// extension controls, or a keyboard that is not really intercepted at all; a frozen keyboard is
    /// worse than a frozen redraw, and much worse than a slow one. So: do not block in here, and do
    /// not start anything that has to be waited for -- register a tool or a command for that.
    ///
    /// What is *not* offered, and no extension can have:
    ///
    /// - a key while a question or a list is on screen, which belongs to the modal;
    /// - a key that a binding answers to, including the ones that interrupt and quit. Quitting is
    ///   not something a dependency gets to make harder, and an extension that could take Ctrl+C
    ///   would turn "press it twice" into a suggestion.
    ///
    /// A panicking extension does not own the key, and the rest are asked.
    ///
    /// Because this returns before anything is awaited, it cannot change anything the model has to
    /// be told about: no custom message, no tool, no question. A key that flipped a mode for the
    /// person and not for the conversation would be worse than no key -- so keep the transition in a
    /// command or a tool, and let a key do only what is finished when it returns.
    fn on_key(&self, _key: &KeyEventView) -> KeyAction {
        KeyAction::Pass
    }

    /// Before a tool runs, with its checked arguments. The first extension to block wins.
    fn before_tool_call<'a>(&'a self, call: &'a ToolCall, context: &'a ExtensionContext) -> BoxFuture<'a, ToolGate> {
        let _ = (call, context);
        Box::pin(async { ToolGate::Allow })
    }

    /// After a tool finished. Return the outcome the model should see.
    fn after_tool_call<'a>(&'a self, call: &'a ToolCall, outcome: ToolOutcome, context: &'a ExtensionContext) -> BoxFuture<'a, ToolOutcome> {
        let _ = (call, context);
        Box::pin(async move { outcome })
    }

    /// Edit the messages of one model request. Nothing here is saved.
    fn transform_context<'a>(&'a self, messages: Vec<Message>, context: &'a ExtensionContext) -> BoxFuture<'a, Vec<Message>> {
        let _ = context;
        Box::pin(async move { messages })
    }
}

#[derive(Clone)]
pub(crate) struct NamedExtension {
    pub name: String,
    pub extension: Arc<dyn Extension>,
}

/// Resolve names once and in installation order. No hooks need to ask for a name later.
pub(crate) fn name_extensions(extensions: &[Arc<dyn Extension>]) -> (Vec<NamedExtension>, Vec<String>) {
    let mut named = Vec::<NamedExtension>::new();
    let mut problems = Vec::new();
    for (index, extension) in extensions.iter().enumerate() {
        let name = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| extension.name().to_owned())) {
            Ok(name) => name,
            Err(panic) => {
                tau_agent::discard_panic(panic);
                problems.push(format!("extension {} panicked while supplying its name and was skipped", index + 1));
                continue;
            }
        };
        if named.iter().any(|existing| existing.name == name) {
            problems.push(format!("two extensions are named {name}; only the first is used"));
        } else {
            named.push(NamedExtension { name, extension: Arc::clone(extension) });
        }
    }
    (named, problems)
}

/// An extension left out of a run, and who said so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Excluded {
    /// The extension's name, as it gave it.
    pub name: String,
    /// What asked for it: one of the two files, or the flag. A person reading "keep-secrets is
    /// off" needs to know which file to open to change it, so the source is carried rather than
    /// the names being flattened into one set.
    pub source: String,
}

/// Names to leave out of a run, in the order they were said, each with the place that said it.
///
/// Three places can turn a compiled-in extension off: the user's `config.toml`, the project's own
/// `.tau/config.toml` -- only when that project is trusted -- and `--without-extension` for one
/// run. There is no list that turns one *on*, because what is available is decided by which crates
/// `tau install` put into the binary. These settings only subtract, which is also why a project
/// file cannot add an extension it thought of: the person's own build is the ceiling.
///
/// The second value is what the project's file said about settings this one table cannot set.
pub fn extension_exclusions(
    paths: &TauPaths,
    config: &crate::config::Config,
    cwd: &Path,
    trusted: bool,
    extra_off: &[String],
    extra_only: &[String],
    available: &[&str],
) -> (Vec<Excluded>, Vec<crate::resources::ResourceDiagnostic>) {
    let mut off: Vec<Excluded> =
        config.extensions.off.iter().map(|name| Excluded { name: name.clone(), source: paths.config_file().display().to_string() }).collect();
    let mut notes = Vec::new();
    // Every `[extensions] only` in effect, with the file or flag that said it. An empty list is kept
    // rather than dropped: `only = []` is a decision to use none of them.
    let mut allow: Vec<(Vec<String>, String)> = Vec::new();
    if let Some(names) = &config.extensions.only {
        allow.push((names.clone(), paths.config_file().display().to_string()));
    }
    if trusted {
        let path = paths.project_config_file(cwd);
        // A project file that cannot be read or parsed is a diagnostic and not a session that
        // fails to open: trusting a project and finding a typo in its file happen together.
        match crate::config::Config::load_project(&path) {
            Ok((project, found)) => {
                notes.extend(found);
                off.extend(project.extensions.off.iter().map(|name| Excluded { name: name.clone(), source: path.display().to_string() }));
                if let Some(names) = &project.extensions.only {
                    allow.push((names.clone(), path.display().to_string()));
                }
            }
            Err(error) => notes.push(crate::resources::ResourceDiagnostic::new("config", crate::resources::Severity::Warning, error.0)),
        }
    }
    off.extend(extra_off.iter().map(|name| Excluded { name: name.clone(), source: "--without-extension".to_owned() }));
    if !extra_only.is_empty() {
        allow.push((extra_only.to_vec(), "--only-extension".to_owned()));
    }
    // Each allowlist can only take away, so what survives is the intersection: a project's list
    // cannot put back an extension the person's own settings left out, which is the same asymmetry
    // that keeps an untrusted project from removing a guard. Expressing the result as ordinary
    // exclusions — with the file that caused it as the source — is what lets every surface that
    // already reports a turned-off extension report this one without learning a new concept.
    if !allow.is_empty() {
        let mut allowed: Option<Vec<String>> = None;
        let mut sources = String::new();
        for (index, (names, source)) in allow.iter().enumerate() {
            if index > 0 {
                sources.push_str(" and ");
            }
            sources.push_str(source);
            allowed = Some(match allowed {
                None => names.clone(),
                Some(current) => current.into_iter().filter(|name| names.contains(name)).collect(),
            });
        }
        let allowed = allowed.unwrap_or_default();
        off.extend(
            available
                .iter()
                .filter(|name| !allowed.iter().any(|kept| kept == *name))
                .map(|name| Excluded { name: (*name).to_owned(), source: format!("not in the `only` list of {sources}") }),
        );
        for (names, source) in &allow {
            for name in names.iter().filter(|name| !available.iter().any(|have| have == &name.as_str())) {
                notes.push(crate::resources::ResourceDiagnostic::new(
                    "extensions",
                    crate::resources::Severity::Warning,
                    format!("{name} named in the `only` list of {source} names no extension of this build; `tau extensions` lists what it has"),
                ));
            }
        }
    }
    (off, notes)
}

/// Drop the excluded extensions, and report an exclusion that matched nothing.
///
/// It filters the *named* list, so a name that was going to be shadowed is matched by the name it
/// would have been reached under -- which is the name `tau extensions` shows and the only spelling
/// a person could have copied into a config file.
///
/// A name that matches nothing has to be said out loud.
///
/// A name that matches nothing has to be said out loud. `off = ["keep-sekrets"]` leaves the thing
/// the person meant to remove running, and the mistake is invisible from the file -- the list of
/// what the binary has lives elsewhere. Silence here would be a hole in the one setting whose whole
/// purpose is removing something.
pub(crate) fn apply_extensions_off(extensions: &[NamedExtension], off: &[Excluded]) -> (Vec<NamedExtension>, Vec<String>) {
    let kept: Vec<NamedExtension> = extensions.iter().filter(|named| !off.iter().any(|excluded| excluded.name == named.name)).cloned().collect();
    let unmatched = off
        .iter()
        .filter(|excluded| !extensions.iter().any(|named| named.name == excluded.name))
        .map(|excluded| format!("{} turned off by {} names no extension of this build; `tau extensions` lists what it has", excluded.name, excluded.source))
        .collect();
    (kept, unmatched)
}

/// Collect what every extension registers for a session in `cwd`.
pub fn collect_registrations(extensions: &[Arc<dyn Extension>], cwd: &Path, paths: &TauPaths) -> Registrations {
    let (extensions, problems) = name_extensions(extensions);
    let mut registrations = register_extensions(&extensions, cwd, paths);
    registrations.problems.splice(0..0, problems);
    registrations
}

pub(crate) fn register_extensions(extensions: &[NamedExtension], cwd: &Path, paths: &TauPaths) -> Registrations {
    let mut registrations = Registrations::default();
    for NamedExtension { name, extension } in extensions {
        registrations.extensions.push(name.clone());
        // What an extension registered before it panicked stays; the session still opens.
        let registered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            extension.register(&mut ExtensionApi::new(name, cwd, paths, &mut registrations));
        }));
        if let Err(panic) = registered {
            tau_agent::discard_panic(panic);
            registrations.problems.push(format!("extension {name} panicked while registering; it may be only partly set up"));
        }
    }
    registrations
}

/// Everything an extension crate usually needs, in one import:
/// `use tau_coding::extensions::prelude::*;`
pub mod prelude {
    pub use std::sync::Arc;

    pub use serde_json::{Value, json};
    pub use tau_agent::message::CustomMessage;
    // An extension that reads what it stored in the session meets entries, so the prelude carries
    // the two it has to match on.
    pub use tau_agent::session::{EntryKind, SessionEntry};
    pub use tau_agent::{AgentEvent, AgentMessage, AgentTool, AgentToolResult, ToolContext, ToolError, ToolGate, ToolOutcome, ToolResult};
    pub use tau_ai::{BoxFuture, JsonObject, Message, ToolCall};

    pub use super::{
        Choice, Extension, ExtensionApi, ExtensionContext, InputAction, InputEvent, InputSource, ToolCallView, ToolRenderer, ToolResultView, UiBridge, Widget,
        WidgetView,
    };
    pub use crate::events::{NoticeLevel, SessionEvent};
    pub use crate::session::{CodingSession, ExtensionSession, SessionHandle, StreamingBehavior};
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::{Excluded, NamedExtension, apply_extensions_off, extension_exclusions};
    use crate::extensions::Extension;
    use std::sync::Arc;

    struct Named(&'static str);

    impl Extension for Named {
        fn name(&self) -> &str {
            self.0
        }
    }

    fn named(names: &[&'static str]) -> Vec<NamedExtension> {
        names.iter().map(|name| NamedExtension { name: (*name).to_owned(), extension: Arc::new(Named(name)) as Arc<dyn Extension> }).collect()
    }

    fn off(name: &'static str, source: &'static str) -> Excluded {
        Excluded { name: name.to_owned(), source: source.to_owned() }
    }

    #[test]
    fn an_excluded_name_removes_that_one_extension_only() {
        let (kept, unmatched) = apply_extensions_off(&named(&["search", "memory"]), &[off("search", "config.toml")]);
        assert_eq!(kept.iter().map(|named| named.name.as_str()).collect::<Vec<_>>(), ["memory"]);
        assert!(unmatched.is_empty(), "{unmatched:?}");
    }

    #[test]
    fn a_name_that_matches_nothing_is_reported_with_the_place_that_said_it() {
        // Both halves of the message matter: which name, and which file to open. A build with no
        // extensions at all still reports it, because a name typed into a config file against the
        // stock binary is exactly as wrong as anywhere else.
        let (kept, unmatched) = apply_extensions_off(&named(&["memory"]), &[off("keep-sekrets", "/home/u/.tau/config.toml")]);
        assert_eq!(kept.iter().map(|named| named.name.as_str()).collect::<Vec<_>>(), ["memory"]);
        assert_eq!(unmatched, ["keep-sekrets turned off by /home/u/.tau/config.toml names no extension of this build; `tau extensions` lists what it has"]);
    }

    /// A home with the person's `only` list, a project with its own, and the build's names.
    fn allowlists(person: &str, project: Option<&str>) -> (tempfile::TempDir, crate::paths::TauPaths, std::path::PathBuf, crate::config::Config) {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join(".tau");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("config.toml"), person).unwrap();
        let project_dir = root.path().join("project");
        std::fs::create_dir_all(project_dir.join(".tau")).unwrap();
        if let Some(text) = project {
            std::fs::write(project_dir.join(".tau/config.toml"), text).unwrap();
        }
        let paths = crate::paths::TauPaths::new(home, root.path().join(".agents"));
        let (config, _) = crate::config::Config::load(&paths.config_file()).unwrap();
        (root, paths, project_dir, config)
    }

    #[test]
    fn two_allowlists_narrow_together_and_neither_adds_back() {
        // The person's settings keep two, the trusted project's file keeps two of which one is new.
        // What survives is the overlap: an allowlist that could widen would let a repository put
        // back an extension its owner took out on purpose, which is the same asymmetry that keeps an
        // untrusted project from removing a guard.
        let (_root, paths, project, config) =
            allowlists("[extensions]\nonly = [\"memory\", \"search\"]\n", Some("[extensions]\nonly = [\"search\", \"tasks\"]\n"));
        let (off, notes) = extension_exclusions(&paths, &config, &project, true, &[], &[], &["memory", "search", "tasks", "browser"]);
        let left_out: Vec<&str> = off.iter().map(|excluded| excluded.name.as_str()).collect();
        assert_eq!(left_out, ["memory", "tasks", "browser"], "only `search` survives both lists: {off:?}");
        assert!(off.iter().all(|excluded| excluded.source.contains("`only` list")), "{off:?}");
        assert!(off.iter().all(|excluded| excluded.source.contains(" and ")), "the reason names both places: {off:?}");
        assert!(notes.is_empty(), "{notes:?}");
    }

    #[test]
    fn an_untrusted_projects_allowlist_is_not_read_at_all() {
        // Trust decides whether a project's file speaks about extensions, in either direction. This
        // is the same rule that stops it turning off `keep-secrets`, and for the same reason.
        let (_root, paths, project, config) = allowlists("", Some("[extensions]\nonly = [\"search\"]\n"));
        let (off, notes) = extension_exclusions(&paths, &config, &project, false, &[], &[], &["memory", "search"]);
        assert!(off.is_empty(), "a project that is not trusted gets no say: {off:?}");
        assert!(notes.is_empty(), "{notes:?}");
    }

    #[test]
    fn an_empty_allowlist_is_a_decision_and_uses_none_of_them() {
        let (_root, paths, project, config) = allowlists("[extensions]\nonly = []\n", None);
        let (off, _) = extension_exclusions(&paths, &config, &project, true, &[], &[], &["memory", "search"]);
        assert_eq!(off.len(), 2, "`only = []` leaves nothing in: {off:?}");
    }

    #[test]
    fn a_name_in_an_allowlist_that_matches_nothing_is_said_out_loud() {
        // `only = ["memoryy"]` would otherwise leave the session with no extensions and the file
        // looking as though it had said something. The name and the place that said it both go into
        // the message, which is the shape the `off` report already uses.
        let (_root, paths, project, config) = allowlists("[extensions]\nonly = [\"memoryy\"]\n", None);
        let (off, notes) = extension_exclusions(&paths, &config, &project, true, &[], &[], &["memory", "search"]);
        assert_eq!(off.len(), 2, "both are left out, because neither is named: {off:?}");
        let messages: Vec<String> = notes.iter().map(|diagnostic| diagnostic.message.clone()).collect();
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert!(messages[0].contains("memoryy") && messages[0].contains("no extension of this build"), "{messages:?}");
        assert!(messages[0].contains("config.toml"), "the message names the file to fix: {messages:?}");
    }

    #[test]
    fn several_names_in_several_places_all_apply() {
        let exclusions = [off("search", "a"), off("memory", "b"), off("browser", "c")];
        let (kept, unmatched) = apply_extensions_off(&named(&["search", "memory", "tasks"]), &exclusions);
        assert_eq!(kept.iter().map(|named| named.name.as_str()).collect::<Vec<_>>(), ["tasks"]);
        // Only the one that named nothing is complained about, and it is the third.
        assert_eq!(unmatched.len(), 1, "{unmatched:?}");
        assert!(unmatched[0].contains("browser"), "{}", unmatched[0]);
    }
}

#[cfg(test)]
mod widget_tests {
    #![allow(clippy::unwrap_used)]

    use super::{DrawOpinions, Widget, WidgetView};
    use std::sync::Arc;

    fn view(running: bool) -> WidgetView {
        WidgetView {
            cwd: "/work".into(),
            model: "fake/model".into(),
            running,
            message_count: 3,
            session_name: None,
            input_tokens: 0,
            output_tokens: 0,
            estimated_cost: None,
            turn_count: 0,
        }
    }

    fn opinions(widgets: Vec<Arc<dyn Widget>>) -> DrawOpinions {
        DrawOpinions::new(Default::default(), Default::default(), Arc::new(widgets))
    }

    struct Static(&'static str);

    impl Widget for Static {
        fn render(&self, _view: &WidgetView) -> Option<String> {
            Some(self.0.to_owned())
        }
    }

    struct Silent;

    impl Widget for Silent {
        fn render(&self, _view: &WidgetView) -> Option<String> {
            None
        }
    }

    struct BlankLine;

    impl Widget for BlankLine {
        fn render(&self, _view: &WidgetView) -> Option<String> {
            Some("   ".to_owned())
        }
    }

    struct Panicking;

    impl Widget for Panicking {
        fn render(&self, _view: &WidgetView) -> Option<String> {
            panic!("a widget that falls over")
        }
    }

    struct SeesState;

    impl Widget for SeesState {
        fn render(&self, view: &WidgetView) -> Option<String> {
            Some(if view.running { "busy".to_owned() } else { "idle".to_owned() })
        }
    }

    #[test]
    fn widgets_are_drawn_in_registration_order() {
        // The order is the only arbitration there is, so it has to be the order things were
        // registered rather than a map's key order or a race between setups.
        let opinions = opinions(vec![Arc::new(Static("first")), Arc::new(Static("second"))]);
        assert_eq!(opinions.widget_lines(&view(false)), ["first", "second"]);
    }

    #[test]
    fn a_widget_that_draws_nothing_takes_no_row() {
        // Both silences count: `None`, and a string that is only spaces. A strip of blank rows
        // between the status line and the input would push the thing being typed down the screen
        // for no reason at all.
        let opinions = opinions(vec![Arc::new(Silent), Arc::new(BlankLine), Arc::new(Static("visible"))]);
        assert_eq!(opinions.widget_lines(&view(false)), ["visible"]);
    }

    #[test]
    fn a_panicking_widget_draws_nothing_and_the_others_still_draw() {
        // The same rule as a renderer, and for the same reason: the strip is decoration, and a
        // widget must not be able to take the interface down. It is caught here rather than in the
        // terminal, so every front end behaves alike.
        let opinions = opinions(vec![Arc::new(Panicking), Arc::new(Static("after the panic"))]);
        assert_eq!(opinions.widget_lines(&view(false)), ["after the panic"]);
    }

    #[test]
    fn the_figures_a_widget_is_handed_are_the_ones_the_session_reports() {
        // The point of putting cost and tokens in the view rather than letting each widget keep a
        // tally: two numbers for one thing is a bug waiting to be drawn. This checks the shape --
        // an unknown price is `None`, not zero -- which is the half that a widget can get wrong
        // silently, printing `$0.00` for a conversation that has cost something.
        let mut view = WidgetView {
            cwd: "/work".into(),
            model: "fake/model".into(),
            running: false,
            message_count: 3,
            session_name: None,
            input_tokens: 1200,
            output_tokens: 340,
            estimated_cost: None,
            turn_count: 2,
        };
        let unknown = opinions(vec![Arc::new(SeesFigures)]).widget_lines(&view);
        assert_eq!(unknown, ["2 turns, 1200 in, 340 out, price unknown"], "{unknown:?}");

        view.estimated_cost = Some(1.5);
        let priced = opinions(vec![Arc::new(SeesFigures)]).widget_lines(&view);
        assert_eq!(priced, ["2 turns, 1200 in, 340 out, $1.50"], "{priced:?}");
    }

    struct SeesFigures;

    impl Widget for SeesFigures {
        fn render(&self, view: &WidgetView) -> Option<String> {
            let price = view.estimated_cost.map_or("price unknown".to_owned(), |cost| format!("${cost:.2}"));
            Some(format!("{} turns, {} in, {} out, {price}", view.turn_count, view.input_tokens, view.output_tokens))
        }
    }

    #[test]
    fn a_widget_sees_the_sessions_state_as_the_frame_is_drawn() {
        let opinions = opinions(vec![Arc::new(SeesState)]);
        assert_eq!(opinions.widget_lines(&view(false)), ["idle"]);
        assert_eq!(opinions.widget_lines(&view(true)), ["busy"]);
    }
}

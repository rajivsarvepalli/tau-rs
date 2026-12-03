//! How the rest of Tau asks the interface for something.
//!
//! Extensions, the trust check and logins run on their own tasks. They cannot draw; they send
//! a request to the interface and wait for the answer.

use tau_ai::BoxFuture;
use tau_coding::CodingSession;
use tau_coding::commands::CommandOutcome;
use tau_coding::events::NoticeLevel;
use tau_coding::extensions::{Choice, UiBridge};
use tau_coding::oauth::{LoginUi, OAuthError};
use tau_coding::session::Submission;
use tau_coding::trust::{TrustChoice, TrustPrompt, TrustRequest};
use tokio::sync::{mpsc, oneshot};

/// A question for the person at the keyboard.
#[derive(Debug)]
pub enum Question {
    Select {
        title: String,
        options: Vec<String>,
        reply: oneshot::Sender<Option<usize>>,
    },
    /// A choice list that also takes an answer typed in place of one of the options.
    SelectFree {
        title: String,
        options: Vec<String>,
        reply: oneshot::Sender<Option<Choice>>,
    },
    Input {
        title: String,
        placeholder: Option<String>,
        masked: bool,
        reply: oneshot::Sender<Option<String>>,
    },
    Trust {
        request: TrustRequest,
        reply: oneshot::Sender<Option<TrustChoice>>,
    },
}

/// What background work reports to the interface.
#[derive(Debug)]
pub enum AppMessage {
    Ask(Question),
    Note(NoticeLevel, String),
    /// A session finished opening, or could not be opened.
    Opened(Box<Result<CodingSession, String>>),
    /// A line of input was handled.
    Submitted(Result<Submission, String>),
    /// A command started from a key or a picker finished.
    Command(Result<CommandOutcome, String>),
    /// A session-changing command or picker choice finished.
    SessionSwitched(Result<CommandOutcome, String>),
    /// A login finished: the provider's name, or what went wrong. The number is which login
    /// attempt this is, for `App` to tell from one that was superseded by another before it
    /// finished; `None` for one that was never tracked that way (saving an API key by hand).
    LoggedIn(Option<u64>, Result<String, String>),
    /// A model picker refresh, identified by the picker that requested it, and any notices.
    ModelsRefreshed(u64, Vec<String>),
    LocalFinished(u64, Result<String, String>),
    SessionList {
        generation: u64,
        rows: Vec<tau_coding::session_manager::SessionInfo>,
        notice: Option<Result<String, String>>,
        moved: bool,
    },
    /// The conversation moved to another point of the session.
    Moved(Result<tau_coding::session::BranchResult, String>),
    /// Put this text back into the prompt: messages that were queued when the run stopped.
    Restore(String),
}

/// The sending side, handed to whatever needs to reach the interface.
#[derive(Debug, Clone)]
pub struct Bridge {
    sender: mpsc::UnboundedSender<AppMessage>,
}

impl Bridge {
    pub fn new(sender: mpsc::UnboundedSender<AppMessage>) -> Self {
        Self { sender }
    }

    pub fn send(&self, message: AppMessage) {
        let _ = self.sender.send(message);
    }

    pub fn note(&self, level: NoticeLevel, text: impl Into<String>) {
        self.send(AppMessage::Note(level, text.into()));
    }

    async fn ask<T>(&self, question: Question, reply: oneshot::Receiver<Option<T>>) -> Option<T> {
        self.send(AppMessage::Ask(question));
        // A dropped sender means the interface is gone: nobody answered.
        reply.await.ok().flatten()
    }
}

impl UiBridge for Bridge {
    fn is_interactive(&self) -> bool {
        true
    }

    fn select<'a>(&'a self, title: &'a str, options: &'a [String]) -> BoxFuture<'a, Option<usize>> {
        Box::pin(async move {
            let (reply, answer) = oneshot::channel();
            self.ask(Question::Select { title: title.to_owned(), options: options.to_vec(), reply }, answer).await
        })
    }

    fn select_or_type<'a>(&'a self, title: &'a str, options: &'a [String]) -> BoxFuture<'a, Option<Choice>> {
        Box::pin(async move {
            let (reply, answer) = oneshot::channel();
            self.ask(Question::SelectFree { title: title.to_owned(), options: options.to_vec(), reply }, answer).await
        })
    }

    fn confirm<'a>(&'a self, title: &'a str, message: &'a str) -> BoxFuture<'a, Option<bool>> {
        Box::pin(async move {
            let (reply, answer) = oneshot::channel();
            let title = if message.is_empty() { title.to_owned() } else { format!("{title}: {message}") };
            let options = vec!["Yes".to_owned(), "No".to_owned()];
            self.ask(Question::Select { title, options, reply }, answer).await.map(|choice| choice == 0)
        })
    }

    fn input<'a>(&'a self, title: &'a str, placeholder: Option<&'a str>) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let (reply, answer) = oneshot::channel();
            let question = Question::Input { title: title.to_owned(), placeholder: placeholder.map(str::to_owned), masked: false, reply };
            self.ask(question, answer).await
        })
    }
}

impl TrustPrompt for Bridge {
    fn ask<'a>(&'a self, request: &'a TrustRequest) -> BoxFuture<'a, Option<TrustChoice>> {
        Box::pin(async move {
            let (reply, answer) = oneshot::channel();
            Bridge::ask(self, Question::Trust { request: request.clone(), reply }, answer).await
        })
    }
}

impl LoginUi for Bridge {
    fn show_url(&self, url: &str, instructions: &str) {
        self.note(NoticeLevel::Info, format!("{instructions}\n{url}"));
    }

    fn show_device_code(&self, user_code: &str, verification_uri: &str) {
        self.note(NoticeLevel::Info, format!("Open {verification_uri} and enter this code: {user_code}"));
    }

    fn progress(&self, message: &str) {
        self.note(NoticeLevel::Info, message.to_owned());
    }

    fn prompt<'a>(&'a self, message: &'a str, allow_empty: bool) -> BoxFuture<'a, Result<String, OAuthError>> {
        Box::pin(async move {
            let (reply, answer) = oneshot::channel();
            let question = Question::Input { title: message.to_owned(), placeholder: None, masked: false, reply };
            match Bridge::ask(self, question, answer).await {
                Some(text) if allow_empty || !text.trim().is_empty() => Ok(text),
                _ => Err(OAuthError("The login was cancelled.".to_owned())),
            }
        })
    }
}

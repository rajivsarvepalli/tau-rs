//! What the saved sessions of a scope spent, added up once.
//!
//! [`crate::session_manager`] answers "which sessions has this project had" and
//! [`crate::session_search`] answers "which of them say this". Both stop at the individual file.
//! The question that gets asked at the end of a week is about all of them at once: how much did
//! this project cost, on which model, and has the total moved since last month.
//!
//! The rule that shapes this module is in one sentence: **a response is counted once, however
//! many files carry it**. `/fork` copies its parent's entries with their ids; `/retry` and `/tree`
//! leave a branch behind whose messages are also in the file they came from. Adding the numbers in
//! each file together would bill the shared history once per copy, which is not what anyone spent.
//! So the walk keys on the entry id and lets the first file to hold a response speak for it, and
//! says how many it dropped for being a copy.
//!
//! What is *not* done here is a guess at what was billed. The figures are what the session files
//! say the provider reported, priced with the catalog the running `tau` has; a response with no
//! price anywhere makes its row's cost `None` rather than leaving a total that is too low.

use std::collections::{HashMap, HashSet};

use serde::Serialize;
use tau_agent::session::parse_session;

use crate::catalog::Cost;
use crate::session_manager::SessionInfo;
use crate::stats::{UsageRecord, recorded_spend, response_cost, usage_records};

/// What one row of the answer stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupBy {
    /// One row per provider and model that answered. The default: a price belongs to a model, so
    /// this is the grouping that answers "where did the money go".
    Model,
    /// One row per local calendar date, oldest first. This is the one that shows a week's shape.
    Day,
    /// One row per project directory the sessions were started in. Only tells you anything with
    /// `--all`, since one directory is the usual scope otherwise.
    Project,
}

impl GroupBy {
    /// The word the command line and the JSON use for this grouping.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::Day => "day",
            Self::Project => "project",
        }
    }
}

/// One row: one model, day or project, and what its responses cost.
#[derive(Debug, Clone, PartialEq, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct UsageRow {
    /// The model (`provider/model`), the local date (`2026-12-03`) or the project directory,
    /// depending on how the answer is grouped.
    pub key: String,
    /// Responses that asked for something. A response with no input and no output is left out,
    /// because there is nothing in it to bill and nothing to show.
    pub responses: u64,
    /// Prompt tokens: fresh input plus the cache reads and writes under it.
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_write_tokens: u64,
    /// US dollars, or `None` when some response in the row has no known price. A number that
    /// quietly skipped the unpriced responses would read as a cheap month.
    pub estimated_cost: Option<f64>,
    /// Whether that `None` has a reason: at least one response here could not be priced. Kept
    /// beside the cost it undid so a caller can say why there is no figure.
    pub unpriced: bool,
}

impl UsageRow {
    fn new(key: &str) -> Self {
        Self { key: key.to_owned(), ..UsageRow::default() }
    }

    /// Take one response. `rates` is what the catalog says this model costs at this prompt size,
    /// or `None` when it says nothing, which is the case that takes the row's cost away.
    fn add(&mut self, record: &UsageRecord, rates: Option<Cost>) {
        let usage = record.usage;
        self.responses += record.responses;
        self.input_tokens += usage.prompt_tokens();
        self.output_tokens += usage.output;
        self.cached_input_tokens += usage.cache_read;
        self.cache_write_tokens += usage.cache_write;
        let cost = match rates {
            Some(rates) => response_cost(&usage, &rates),
            // No catalog price: trust a cost the provider reported itself, if it did.
            None if usage.cost.total > 0.0 => usage.cost.total,
            None => {
                self.unpriced = true;
                self.estimated_cost = None;
                return;
            }
        };
        if self.unpriced {
            return;
        }
        *self.estimated_cost.get_or_insert(0.0) += cost;
    }

    /// Fold a finished row into a running total. Both rows have already decided about their price,
    /// so the total is only a cost when neither had an unpriced response.
    fn fold(&mut self, row: &UsageRow) {
        self.responses += row.responses;
        self.input_tokens += row.input_tokens;
        self.output_tokens += row.output_tokens;
        self.cached_input_tokens += row.cached_input_tokens;
        self.cache_write_tokens += row.cache_write_tokens;
        self.unpriced |= row.unpriced;
        self.estimated_cost = match (self.estimated_cost, row.estimated_cost) {
            (Some(total), Some(added)) => Some(total + added),
            (None, Some(added)) => Some(added),
            (total, None) => total,
        };
        if self.unpriced {
            self.estimated_cost = None;
        }
    }
}

/// The answer: the rows, their total, and what the walk had to leave out.
#[derive(Debug, Clone, PartialEq, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct UsageReport {
    /// `model`, `day` or `project`.
    pub group_by: String,
    /// Session files that gave up their entries.
    pub sessions_read: usize,
    /// Session files that are listed but could not be read at all. Silence here would be a total
    /// that nobody can tell is short.
    pub files_unread: usize,
    /// Lines in those files that are not entries this Tau can read.
    pub lines_skipped: u64,
    /// Responses a second file also carried -- a fork and the session it came from -- and so were
    /// counted once rather than twice.
    pub shared_responses: u64,
    /// Records of work that happened in a session that was never saved, kept in the file of the
    /// session that asked for it: a subagent's run. They are in the totals; this says how much of
    /// the total is that, because "this project spent $4" reads differently when $2 of it was
    /// answers nobody will ever open a session for.
    pub recorded_elsewhere: u64,
    /// The responses those records stand for. One record is a whole run, not one answer.
    pub recorded_responses: u64,
    /// Everything above, added together. Its `key` is the word `total`.
    pub total: UsageRow,
    pub rows: Vec<UsageRow>,
}

/// Add up the responses of these session files, counting each one once.
///
/// `pricing` returns the rates for a provider, a model and a prompt size; pass what a session
/// would have passed, so that this answer and the `/session` figures agree. `since_ms` leaves out
/// everything older, judged by the timestamp of the entry that carries the usage.
pub fn usage_over(sessions: &[SessionInfo], group: GroupBy, since_ms: Option<i64>, pricing: &dyn Fn(&str, &str, u64) -> Option<Cost>) -> UsageReport {
    let mut rows: HashMap<String, UsageRow> = HashMap::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut report = UsageReport { group_by: group.as_str().to_owned(), ..UsageReport::default() };
    for session in sessions {
        let Ok(text) = std::fs::read_to_string(&session.path) else {
            report.files_unread += 1;
            continue;
        };
        let read = parse_session(&text);
        report.sessions_read += 1;
        report.lines_skipped += read.skipped.len() as u64;
        // The session's own responses first, then the records of work done in a session that was
        // never saved. Both go through the same rules: a response with nothing in it is left out,
        // `since_ms` judges by the entry that carries it, and an id counts once.
        for record in usage_records(&read.entries).into_iter().chain(recorded_spend(&read.entries)) {
            if record.usage.prompt_tokens() == 0 && record.usage.output == 0 {
                continue;
            }
            if since_ms.is_some_and(|since| record.timestamp < since) {
                continue;
            }
            if !seen.insert(record.entry_id.clone()) {
                report.shared_responses += 1;
                continue;
            }
            let key = key_for(group, &record, session);
            let row = rows.entry(key.clone()).or_insert_with(|| UsageRow::new(&key));
            row.add(&record, pricing(&record.provider, &record.model, record.usage.prompt_tokens()));
            if record.recorded_elsewhere {
                report.recorded_elsewhere += 1;
                report.recorded_responses += record.responses;
            }
        }
    }
    report.rows = rows.into_values().collect();
    sort_rows(&mut report.rows, group);
    report.total = UsageRow::new("total");
    for row in &report.rows {
        report.total.fold(row);
    }
    report
}

/// The row a response belongs to.
fn key_for(group: GroupBy, record: &UsageRecord, session: &SessionInfo) -> String {
    match group {
        GroupBy::Model => format!("{}/{}", record.provider, record.model),
        GroupBy::Day => chrono::DateTime::from_timestamp_millis(record.timestamp)
            .map(|time| time.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string())
            .unwrap_or_else(|| "(no date)".to_owned()),
        GroupBy::Project => session.cwd.clone().unwrap_or_else(|| "(no directory)".to_owned()),
    }
}

/// Days go oldest first, because a week read backwards is not a shape. Models and projects go by
/// what they spent, biggest first, because the person asking wants the top of the list.
fn sort_rows(rows: &mut [UsageRow], group: GroupBy) {
    rows.sort_by(|left, right| match group {
        GroupBy::Day => left.key.cmp(&right.key),
        GroupBy::Model | GroupBy::Project => {
            let spent = |row: &UsageRow| row.input_tokens + row.output_tokens;
            spent(right).cmp(&spent(left)).then_with(|| left.key.cmp(&right.key))
        }
    });
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use tau_agent::AgentMessage;
    use tau_agent::session::{EntryKind, JsonlSessionStorage, SessionEntry, SessionHeader, SessionStorage};
    use tau_ai::{AssistantMessage, Usage, now_ms};

    use super::*;
    use crate::paths::TauPaths;
    use crate::session_manager::SessionManager;
    use crate::stats::calculate_session_stats;

    const DAY_MS: i64 = 86_400_000;

    /// A project with its sessions written the way the program writes them.
    struct Fixture {
        _root: tempfile::TempDir,
        manager: SessionManager,
        cwd: PathBuf,
    }

    fn fixture() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let manager = SessionManager::new(TauPaths::new(root.path().join(".tau"), root.path().join(".agents")));
        let cwd = root.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        Fixture { _root: root, manager, cwd }
    }

    impl Fixture {
        /// Write `entries` as the session `id`, and return what the listing knows about it.
        async fn write(&self, id: &str, entries: &[SessionEntry]) -> SessionInfo {
            let path = self.manager.session_path(&self.cwd, id).unwrap();
            let storage = JsonlSessionStorage::new(&path, Some(SessionHeader::new(id, Some(self.cwd.display().to_string()))));
            storage.append(entries).await.unwrap();
            self.manager.list(&self.cwd).into_iter().find(|session| session.id == id).unwrap()
        }
    }

    fn usage(input: u64, output: u64) -> Usage {
        Usage { input, output, ..Usage::default() }
    }

    /// One answer from `model`, with the usage the provider reported for it.
    fn answered(model: &str, at: i64, usage: Usage) -> SessionEntry {
        let mut message = AssistantMessage::new("api", "anthropic", model);
        message.usage = usage;
        let mut entry = SessionEntry::new(None, EntryKind::Message { message: Arc::new(AgentMessage::Assistant(message)) });
        entry.timestamp = at;
        entry
    }

    /// A branch is a chain: each entry sits under the one before it, as the writer leaves them.
    fn chain(entries: Vec<SessionEntry>) -> Vec<SessionEntry> {
        let mut parent = None;
        entries
            .into_iter()
            .map(|mut entry| {
                entry.parent_id = parent.take();
                parent = Some(entry.id.clone());
                entry
            })
            .collect()
    }

    fn rates(_provider: &str, model: &str, _prompt: u64) -> Option<Cost> {
        (model == "priced").then_some(Cost { input: 3.0, output: 15.0, cache_read: 0.3, cache_write: 3.75, cache_write_1h: Some(6.0) })
    }

    #[tokio::test]
    async fn a_fork_bills_the_history_it_copied_only_once() {
        let fixture = fixture();
        let shared = chain(vec![answered("priced", now_ms(), usage(1_000, 100)), answered("priced", now_ms(), usage(2_000, 200))]);
        let parent = fixture.write("parent", &shared).await;
        // A fork carries its parent's entries with their ids, and adds one of its own.
        let mut forked = shared.clone();
        forked.push(answered("priced", now_ms(), usage(500, 50)));
        let fork = fixture.write("fork", &forked).await;

        let report = usage_over(&[fork, parent], GroupBy::Model, None, &rates);
        assert_eq!(report.total.responses, 3, "three answers were paid for, whatever the number of files");
        assert_eq!(report.shared_responses, 2, "the two the files have in common were named as copies");
        assert_eq!(report.total.input_tokens, 3_500);
        assert_eq!(report.total.output_tokens, 350);
    }

    #[tokio::test]
    async fn one_row_per_model_with_the_biggest_spend_first() {
        let fixture = fixture();
        let session =
            fixture.write("one", &chain(vec![answered("priced", now_ms(), usage(1_000, 100)), answered("dearer", now_ms(), usage(4_000, 400))])).await;
        let report = usage_over(&[session], GroupBy::Model, None, &rates);
        assert_eq!(report.rows.iter().map(|row| row.key.as_str()).collect::<Vec<_>>(), ["anthropic/dearer", "anthropic/priced"]);
        assert_eq!(report.total.responses, 2);
        assert_eq!(report.total.input_tokens, 5_000);
        // The rows and the total are the same addition, so they cannot disagree.
        let costed: Vec<f64> = report.rows.iter().filter_map(|row| row.estimated_cost).collect();
        assert_eq!(costed.len(), 1, "only the priced model has a cost");
        assert_eq!(report.total.estimated_cost, None, "one unpriced row takes the total's cost away");
    }

    #[tokio::test]
    async fn a_response_the_catalog_cannot_price_takes_the_cost_off_rather_than_understating_it() {
        let fixture = fixture();
        let session = fixture
            .write("one", &chain(vec![answered("priced", now_ms(), usage(1_000, 0)), answered("unknown-to-the-catalog", now_ms(), usage(1_000, 0))]))
            .await;
        let report = usage_over(&[session], GroupBy::Model, None, &rates);
        let priced = report.rows.iter().find(|row| row.key.ends_with("priced")).unwrap();
        let unpriced = report.rows.iter().find(|row| row.key.ends_with("catalog")).unwrap();
        assert!(priced.estimated_cost.is_some() && !priced.unpriced);
        assert_eq!(unpriced.estimated_cost, None);
        assert!(unpriced.unpriced, "the row says why it has no figure");
        assert_eq!(report.total.estimated_cost, None);
        assert!(report.total.unpriced);
    }

    #[tokio::test]
    async fn a_cost_the_provider_reported_is_believed_when_the_catalog_is_silent() {
        let fixture = fixture();
        let mut billed = usage(0, 1_000);
        billed.cost.total = 0.25;
        let session = fixture.write("one", &chain(vec![answered("unpriced-but-told-me", now_ms(), billed)])).await;
        let report = usage_over(&[session], GroupBy::Model, None, &rates);
        assert_eq!(report.total.estimated_cost, Some(0.25));
        assert!(!report.total.unpriced);
    }

    #[tokio::test]
    async fn a_day_at_a_time_oldest_first_and_only_the_days_asked_for() {
        let fixture = fixture();
        let today = now_ms();
        let session =
            fixture.write("one", &chain(vec![answered("priced", today - DAY_MS, usage(1_000, 100)), answered("priced", today, usage(2_000, 200))])).await;
        let report = usage_over(std::slice::from_ref(&session), GroupBy::Day, None, &rates);
        assert_eq!(report.rows.len(), 2, "two days apart are two rows whatever the timezone");
        assert!(report.rows[0].key < report.rows[1].key, "the older day leads");
        assert_eq!(report.rows[1].responses, 1);

        // A scope of "since now" leaves out yesterday without being asked about dates.
        let recent = usage_over(&[session], GroupBy::Day, Some(today), &rates);
        assert_eq!(recent.rows.len(), 1);
        assert_eq!(recent.total.input_tokens, 2_000);
        assert_eq!(report.total.input_tokens, 3_000, "the same session read whole is bigger, as it should be");
    }

    #[tokio::test]
    async fn a_file_that_gives_nothing_up_is_counted_as_a_file_that_gave_nothing_up() {
        let fixture = fixture();
        let session = fixture.write("one", &chain(vec![answered("priced", now_ms(), usage(1_000, 100))])).await;
        let listed = session.path.clone();
        let mut lost = session;
        lost.path = listed.with_file_name("not-here.jsonl");
        let report = usage_over(&[lost], GroupBy::Model, None, &rates);
        assert_eq!(report.sessions_read, 0);
        assert_eq!(report.files_unread, 1, "the total is short, and says so");
        assert_eq!(report.total.responses, 0);
    }

    #[tokio::test]
    async fn the_parts_and_the_branch_sum_are_the_same_addition() {
        // `calculate_session_stats` and `usage_records` walk the same entries for different
        // shapes. If one starts to skip what the other counts, this is where it shows.
        let fixture = fixture();
        let entries = chain(vec![answered("priced", now_ms(), usage(1_000, 100)), answered("priced", now_ms(), usage(2_000, 200))]);
        let session = fixture.write("one", &entries).await;
        let read = parse_session(&std::fs::read_to_string(&session.path).unwrap());
        let branch = calculate_session_stats(&read.entries, &rates);
        let report = usage_over(&[session], GroupBy::Model, None, &rates);
        assert_eq!(report.total.input_tokens, branch.input_tokens);
        assert_eq!(report.total.output_tokens, branch.output_tokens);
        assert_eq!(report.total.cached_input_tokens, branch.cached_input_tokens);
        assert_eq!(report.total.estimated_cost, branch.estimated_cost);
    }

    #[tokio::test]
    async fn a_response_with_nothing_in_it_and_nothing_out_is_not_a_response() {
        let fixture = fixture();
        let session = fixture.write("one", &chain(vec![answered("priced", now_ms(), usage(0, 0)), answered("priced", now_ms(), usage(10, 1))])).await;
        let report = usage_over(&[session], GroupBy::Model, None, &rates);
        assert_eq!(report.total.responses, 1);
    }

    /// What the session that asked keeps about a run that has no file of its own: the shape an
    /// extension writes for a child run, which is the convention `recorded_spend` reads.
    fn recorded(model: &str, at: i64, responses: u64, input: u64, output: u64, cost: Option<f64>) -> SessionEntry {
        let data = serde_json::json!({
            "task": "how does the retry loop actually work",
            "outcome": "answered",
            "model": model,
            "responses": responses,
            "toolCalls": 6,
            "inputTokens": input,
            "outputTokens": output,
            "estimatedCost": cost,
        });
        let mut entry = SessionEntry::new(None, EntryKind::Custom { custom_type: "subagent".to_owned(), data });
        entry.timestamp = at;
        entry
    }

    #[tokio::test]
    async fn a_run_that_was_never_saved_is_still_in_the_totals() {
        let fixture = fixture();
        let entries = chain(vec![answered("priced", now_ms(), usage(1_000, 100)), recorded("anthropic/priced", now_ms(), 4, 8_000, 400, Some(0.0312))]);
        let session = fixture.write("asking", &entries).await;
        let report = usage_over(&[session], GroupBy::Model, None, &rates);

        // The child's answers belong to the model they ran on, whether or not a session file exists
        // to show them: $ was spent by this project on that model.
        assert_eq!(report.total.responses, 5, "the session's own answer, and the four the child paid for");
        assert_eq!((report.total.input_tokens, report.total.output_tokens), (9_000, 500));
        assert_eq!(report.rows.len(), 1, "one model, one row");
        assert!(report.rows[0].estimated_cost.is_some_and(|cost| cost > 0.0), "{:?}", report.rows[0]);
        assert_eq!(report.recorded_elsewhere, 1);
        assert_eq!(report.recorded_responses, 4);
    }

    #[tokio::test]
    async fn a_fork_vouches_for_the_same_run_once() {
        let fixture = fixture();
        let shared = chain(vec![answered("priced", now_ms(), usage(1_000, 100)), recorded("anthropic/priced", now_ms(), 4, 8_000, 400, None)]);
        let parent = fixture.write("parent", &shared).await;
        // `/fork` copies the parent's entries with their ids, the record of the child's run among
        // them: the same rule that keeps a shared answer from being billed twice keeps this there.
        let mut forked = shared.clone();
        forked.push(answered("priced", now_ms(), usage(500, 50)));
        let fork = fixture.write("fork", &forked).await;

        let report = usage_over(&[fork, parent], GroupBy::Model, None, &rates);
        assert_eq!(report.recorded_elsewhere, 1, "the record was seen once and dropped once");
        assert_eq!(report.recorded_responses, 4);
        assert_eq!(report.total.responses, 6, "two own answers, four the child paid for");
        assert_eq!(report.total.input_tokens, 9_500);
        assert_eq!(report.shared_responses, 2, "the copied answer and the copied record");
    }

    #[tokio::test]
    async fn an_entry_is_only_a_spend_record_when_the_figures_are_figures() {
        let fixture = fixture();
        let text_figures = SessionEntry::new(
            None,
            EntryKind::Custom { custom_type: "something-else".to_owned(), data: serde_json::json!({ "inputTokens": "8000", "outputTokens": "400" }) },
        );
        let unrelated = SessionEntry::new(None, EntryKind::Custom { custom_type: "state".to_owned(), data: serde_json::json!({ "n": 1 }) });
        let half_a_record = SessionEntry::new(None, EntryKind::Custom { custom_type: "notes".to_owned(), data: serde_json::json!({ "inputTokens": 5 }) });
        let entries = chain(vec![answered("priced", now_ms(), usage(1_000, 100)), text_figures, unrelated, half_a_record]);
        let session = fixture.write("one", &entries).await;

        let report = usage_over(&[session], GroupBy::Model, None, &rates);
        assert_eq!(report.recorded_elsewhere, 0, "a number written as text is not a number anyone reported");
        assert_eq!(report.total.responses, 1);
        assert_eq!(report.total.input_tokens, 1_000);
    }

    #[tokio::test]
    async fn a_record_for_a_model_with_no_price_takes_the_cost_off_the_total() {
        let fixture = fixture();
        let entries = chain(vec![answered("priced", now_ms(), usage(1_000, 100)), recorded("anthropic/unlisted-model", now_ms(), 2, 100, 20, None)]);
        let session = fixture.write("one", &entries).await;
        let report = usage_over(&[session], GroupBy::Model, None, &rates);

        assert_eq!(report.total.responses, 3, "it was spent whether or not the catalog can price it");
        assert_eq!(report.total.estimated_cost, None, "and the total says it has no figure rather than a small one");
    }
}

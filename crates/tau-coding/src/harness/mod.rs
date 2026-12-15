//! The harness: the files around a model, and the machinery that reads, mounts and compares them.
//!
//! [`components`] holds the model — eight kinds of component, one directory. [`mount`] turns a
//! harness into what a session runs with. [`task`] is the work a harness is judged on, [`run`] runs it
//! and keeps what happened, [`improve`] turns a run into a better harness, and [`library`] carries what
//! the steps learned to the next task.
//!
//! The three fit together as one claim: a harness is a directory, a task is a directory, and the
//! difference between two runs of the same task is the difference between two harnesses. That is
//! the whole basis for improving a harness without a grader — see [`run::matched`] for what has to
//! be equal for the comparison to mean anything.
//!
//! [`Harness::copy_to`] and [`Harness::diff`] are what a proposal is made of: a step copies the base
//! aside, lets sessions edit their own copies, and diffs what they left. [`improve`] is that step, and
//! [`library`] is where the steps leave what they learned for the next task.

pub mod components;
pub mod guard;
pub mod improve;
pub mod library;
pub mod mount;
pub mod run;
pub mod task;

pub use components::{
    Activation, ChangeKind, Component, ComponentChange, ComponentKind, Contents, Cost, Harness, HarnessDiff, HarnessError, MAX_COMPONENT_BYTES,
    PluginDeclaration, SubagentDefinition, is_harness_like, shown,
};
pub use improve::{
    CandidateRecord, Decision, DecisionAction, Dimension, EDITOR_TOOLS, EditorConfig, ImproveConfig, RoundRecord, RunDir, SeriesConfig, SeriesRecord,
    StageOutcome, StepOutcome, StepRecord, contrastive_step, improve_series, partition_notes,
};
pub use library::{Entry, Kind as EntryKind, Library, cited_in, slugify};
pub use mount::{Availability, Mount};
pub use run::{Deliverable, ExecutionRecord, Outcome, RunConditions, RunConfig, Workspace, execute, matched};
pub use task::{SOURCE_DIRECTORY, TASK_FILE, Task, TaskError};

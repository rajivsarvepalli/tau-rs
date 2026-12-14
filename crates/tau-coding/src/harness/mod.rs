//! The harness: the files around a model, and the machinery that reads, mounts and compares them.
//!
//! [`components`] holds the model — eight kinds of component, one directory. [`mount`] turns a
//! harness into what a session runs with. Nothing here improves a harness on its own: what exists
//! is the part that has to come first. [`Harness::copy_to`], [`Harness::write_component`] and
//! [`Harness::diff`] are the precondition for measuring one change against another, and they are
//! tested. The improve loop is not written.

pub mod components;
pub mod mount;

pub use components::{
    Activation, ChangeKind, Component, ComponentChange, ComponentKind, Contents, Cost, Harness, HarnessDiff, HarnessError, MAX_COMPONENT_BYTES,
    PluginDeclaration, SubagentDefinition, is_harness_like,
};
pub use mount::{Availability, Mount};

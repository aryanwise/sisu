//! Workspace setup, context, file actions, and snapshots.

pub mod context;
mod create;
pub mod files;
pub mod snapshot;

pub use create::{CreateError, CreateReport, ProjectTemplate, create_project};

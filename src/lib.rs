//! spar: two coding agents alternate implementing and reviewing GitHub issues
//! until a pull request converges.
//!
//! A single model reviewing its own work grades its own homework. Two models
//! with different training and different failure modes catch different things,
//! and the disagreements are the useful part.

pub mod agent;
pub mod answer;
pub mod brainstorm;
pub mod checkin;
pub mod cli;
pub mod clock;
pub mod code;
pub mod comments;
pub mod config;
pub mod error;
pub mod followups;
pub mod jsonx;
pub mod listen;
pub mod logging;
pub mod model;
pub mod proc;
pub mod progress;
pub mod repo;
pub mod review;
pub mod review_merged;
pub mod review_only;
pub mod schema;
pub mod spend;
pub mod split;
pub mod style;
pub mod template;
pub mod textsim;
pub mod tracker;
pub mod triage;
pub mod upstream;

pub use error::{Result, SparError};

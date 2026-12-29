//! Compact folded span snapshots and before/after trace diffs for `tracing`.
//!
//! A *spanshot* is a compact, folded snapshot of a run's spans. Take one
//! before a fix and one after it, then diff them to see what changed.
//!
//! [`CompactTreeLayer`] is the opt-in `tracing-subscriber` layer that records
//! them. When a root span closes, it writes one JSON line holding the whole
//! span tree. Each child is folded into its parent as it closes, so memory
//! stays bounded:
//!
//! - A child span stays in full when it is slow, carries an `ERROR`/`WARN`
//!   event, or has a child that stayed in full.
//! - Other children fold into a counted group (`db.query ×14`).
//! - Field values are reduced to their shape (`str(12)`, `u64`) unless the
//!   field name is on the plain-text allowlist, so traces do not hold secrets
//!   by default.
//!
//! [`diff::diff_traces`] compares a trace captured before a fix with one
//! captured after it, and reports the first divergence, error changes, new or
//! removed call paths, call counts, and per-call duration changes.
//!
//! The `show`/`diff`/`view` reporting CLI lives in [`cli`], and is also
//! available as a `spanshot` binary under the `cli` feature.
//!
//! # Recording
//!
//! Every environment variable is derived from a prefix your application picks,
//! so two crates in one process never collide. With the prefix `MY_APP_TRACE`,
//! recording is off until `MY_APP_TRACE_FILE` is set:
//!
//! ```no_run
//! # fn main() -> anyhow::Result<()> {
//! // Installs a registry with the layer, or returns Ok(false) when
//! // MY_APP_TRACE_FILE is unset.
//! let recording = spanshot::try_init_from_env("MY_APP_TRACE")?;
//! # let _ = recording;
//! # Ok(())
//! # }
//! ```
//!
//! To add the layer next to an existing subscriber stack instead, build it
//! yourself and keep the rest of the stack unchanged:
//!
//! ```no_run
//! use tracing_subscriber::layer::SubscriberExt as _;
//! use tracing_subscriber::util::SubscriberInitExt as _;
//!
//! # fn main() -> anyhow::Result<()> {
//! let compact = match spanshot::TraceConfig::from_env_prefix("MY_APP_TRACE")? {
//!     Some((path, config)) => Some(spanshot::CompactTreeLayer::append_to(&path, config)?),
//!     None => None,
//! };
//! tracing_subscriber::registry()
//!     .with(tracing_subscriber::EnvFilter::from_default_env())
//!     .with(tracing_subscriber::fmt::layer())
//!     // `Option<Layer>` is a no-op layer when it is `None`.
//!     .with(compact)
//!     .try_init()?;
//! # Ok(())
//! # }
//! ```
//!
//! | Variable | Effect |
//! | --- | --- |
//! | `<PREFIX>_FILE` | Appends one JSON line per finished root span to this file. Unset turns recording off. |
//! | `<PREFIX>_SLOW_MS` | Keeps spans at least this slow in full. The default is 5. |
//! | `<PREFIX>_PLAIN_FIELDS` | Comma-separated field names to record as plain text. Add `message` to keep event messages. |
//!
//! The layer creates the trace file owner-only (`0600` on Unix). Do not commit
//! trace files: allowlisted plain-text fields can hold private data.
//!
//! # Instrumenting large async futures
//!
//! Prefer call-site `.instrument(span)` over `#[tracing::instrument]` on very
//! large async functions. The attribute wraps the body in another async block,
//! and a debug-build poll frame holds that extra state on the stack; on the
//! largest futures that has overflowed a 2 MiB thread stack.
//!
//! ```no_run
//! use tracing::Instrument as _;
//!
//! # async fn run_everything() {}
//! # async fn call() {
//! run_everything()
//!     .instrument(tracing::info_span!("run.everything"))
//!     .await;
//! # }
//! ```

#![forbid(unsafe_code)]

pub mod cli;
pub mod diff;
pub mod fold;
pub mod layer;
pub mod model;
pub mod render;
pub mod view;

pub use layer::{
    try_init_for_tests, try_init_from_env, CompactTreeLayer, EnvKeys, TraceConfig,
    DEFAULT_ENV_PREFIX,
};

/// Compiles the README's Rust examples as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
pub struct ReadmeDoctests;
pub use model::{read_traces, Child, FoldedGroup, Mark, MarkLevel, SpanNode, TraceRecord};

//! Record a toy workload twice, then show the tree and diff the two runs.
//!
//! ```sh
//! cargo run --example record
//! ```

use std::thread::sleep;
use std::time::Duration;

use tracing_compact_tree::cli::run_with_output;
use tracing_compact_tree::{CompactTreeLayer, TraceConfig};
use tracing_subscriber::layer::SubscriberExt as _;

/// `slow_render` stands in for the bug: one call path is slow and errors.
fn workload(slow_render: bool) {
    let _root = tracing::info_span!("handle_request", user = "alice").entered();
    for _ in 0..14 {
        let _query = tracing::debug_span!("db_query").entered();
        sleep(Duration::from_micros(200));
    }
    let _render = tracing::info_span!("render").entered();
    if slow_render {
        sleep(Duration::from_millis(20));
        tracing::error!("render failed");
    } else {
        sleep(Duration::from_millis(1));
    }
}

fn record(path: &std::path::Path, slow_render: bool) -> anyhow::Result<()> {
    let config = TraceConfig::default().with_slow(Duration::from_millis(5));
    let subscriber =
        tracing_subscriber::registry().with(CompactTreeLayer::append_to(path, config)?);
    tracing::subscriber::with_default(subscriber, || workload(slow_render));
    Ok(())
}

fn main() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let before = dir.path().join("before.jsonl");
    let after = dir.path().join("after.jsonl");
    record(&before, true)?;
    record(&after, false)?;

    let mut out = std::io::stdout().lock();
    run_with_output(&["show".into(), before.display().to_string()], &mut out)?;
    run_with_output(
        &[
            "diff".into(),
            before.display().to_string(),
            after.display().to_string(),
        ],
        &mut out,
    )?;
    Ok(())
}

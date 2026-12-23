# tracing-compact-tree

[![crates.io](https://img.shields.io/crates/v/tracing-compact-tree.svg)](https://crates.io/crates/tracing-compact-tree)
[![docs.rs](https://docs.rs/tracing-compact-tree/badge.svg)](https://docs.rs/tracing-compact-tree)
[![CI](https://github.com/tee8z/tracing-compact-tree/actions/workflows/ci.yml/badge.svg)](https://github.com/tee8z/tracing-compact-tree/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/crates/l/tracing-compact-tree.svg)](#license)

A `tracing-subscriber` layer that writes one compact span tree per request, and a diff that compares a run from before a fix with a run from after it.

## The problem it solves

A fix compiles and the tests pass. Did the failing code path actually change, or did this run just avoid it?

Logs do not answer that. They are long, they interleave, and comparing two of them by eye is guesswork. A full tracing backend answers it, but standing one up to debug one bug is a lot of work, and the answer still has to be read off a timeline by hand.

This crate takes a smaller path. Record the run that fails. Apply the fix. Record it again. Then diff the two recordings and read what changed:

- the first point where the two call trees stop matching
- errors that appeared or went away, with the source location of each
- call paths that are new or gone
- call counts that moved, such as an N+1 query
- per-call durations that got faster or slower

That output is short enough to paste into a pull request as evidence, and short enough for a coding agent to read and act on.

## Example

The crate ships a runnable example. It records a toy request twice — once with a slow, failing `render`, once fixed — and then shows and diffs the recordings:

```sh
cargo run --example record
```

A tree, from `show`:

```text
1 trace(s) in before.jsonl, showing 1
#1 handle_request 23.8ms user=str(5) @examples/record.rs:16
  db_query ×14 total 3.6ms max 276us
  render 20.1ms @examples/record.rs:21
    ! ERROR examples/record.rs:24 (record)
```

Fourteen quiet `db_query` spans collapsed into one counted line. `render` stayed in full because it was slow and because it logged an error. The error carries its `file:line`, not its message, and `user` was recorded as `str(5)` — its shape — rather than `alice`.

The diff of the before and after runs:

```text
before: 1 trace(s), after: 1 trace(s)
first divergence under handle_request: before render (error), after render ×1
- error  handle_request > render: 1 -> 0 gone from examples/record.rs:24
~ faster handle_request: 23.8ms -> 4.6ms per call
~ faster handle_request > render: 20.1ms -> 1.1ms per call
```

The error is gone from the exact line it came from, and the path that held it got faster. That is the proof the fix touched the right code.

## Install

```toml
[dependencies]
tracing-compact-tree = "0.1"
```

## Add the layer to an existing subscriber

The layer sits next to whatever you already run — `fmt`, `EnvFilter`, an OTLP exporter — and does not change their behaviour. Build it only when its environment variable is set, and add it as an `Option`, which `tracing-subscriber` treats as a no-op layer when it is `None`:

```rust,no_run
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_compact_tree::{CompactTreeLayer, TraceConfig};

# fn main() -> anyhow::Result<()> {
let compact = match TraceConfig::from_env_prefix("MY_APP_TRACE")? {
    Some((path, config)) => Some(CompactTreeLayer::append_to(&path, config)?),
    None => None,
};

tracing_subscriber::registry()
    .with(tracing_subscriber::EnvFilter::from_default_env())
    .with(tracing_subscriber::fmt::layer())
    .with(compact)
    .try_init()?;
# Ok(())
# }
```

With `MY_APP_TRACE_FILE` unset, nothing is recorded and nothing else changes.

If a binary has no subscriber of its own, one call installs a registry holding just this layer:

```rust,no_run
# fn main() -> anyhow::Result<()> {
let recording: bool = tracing_compact_tree::try_init_from_env("MY_APP_TRACE")?;
# let _ = recording;
# Ok(())
# }
```

You can also build a config in code instead of from the environment:

```rust
use std::time::Duration;
use tracing_compact_tree::TraceConfig;

let config = TraceConfig::default()
    .with_slow(Duration::from_millis(5))
    .with_max_kept_children(32)
    .with_plain_fields(["message", "request_id"]);
```

## Environment variables

Every variable name comes from a prefix you choose, so two crates in one process never collide. With the prefix `MY_APP_TRACE`:

| Variable | Effect |
| --- | --- |
| `MY_APP_TRACE_FILE` | Append one JSON line per finished root span to this file. Unset turns recording off. |
| `MY_APP_TRACE_SLOW_MS` | Keep spans at least this slow in full. Default `5`. |
| `MY_APP_TRACE_PLAIN_FIELDS` | Comma-separated field names to record in plain text. Add `message` to keep event messages. |

`TraceConfig::from_env_prefix` and `try_init_from_env` both take the prefix. `EnvKeys::with_prefix` gives the three names if you want to print them in your own `--help`. The default prefix, when you do not pick one, is `COMPACT_TREE`.

## What gets recorded

The layer records `tracing` spans, so a code path only appears once it is instrumented. Events are recorded only at `ERROR` and `WARN`, and only inside a span.

One JSON line is written per closed root span. Children are folded into their parent as they close, so memory stays bounded no matter how many spans a request opens.

**Folding rules**

- A span stays in full when it is slow, when it has an `ERROR` or `WARN` event, or when it kept a child in full.
- A parent keeps at most 32 such children, or 64 when the extra ones contain errors, so errors survive a parent crowded with merely slow children.
- Other sibling spans sharing a name and target fold into one counted group — `db_query ×14` — with its call count, total and maximum duration, and a count of any folded calls that held an error.

**Redaction to shape**

Field values are reduced to their shape by default: `str(12)`, `u64`, `bool`, `error`. Nothing a span records reaches the file unless you name that field in the plain-text allowlist. `ERROR` and `WARN` events record their `file:line` and target, which points at the code without copying any value out of it; the message is kept only if you allowlist `message`.

The trace file is created owner-only (`0600` on Unix). Still, do not commit trace files: anything you allowlist is stored verbatim.

## The CLI

Both reports are library functions (`cli::run_with_output`), so a host binary can expose them as its own subcommand with `cli::run_as("my-app trace", ..)`. The `cli` feature also builds them as a small standalone binary named `spantree`:

```sh
cargo install tracing-compact-tree --features cli
```

```sh
spantree show before.jsonl --errors
spantree show before.jsonl --root 3 --json
spantree diff before.jsonl after.jsonl
spantree diff before.jsonl after.jsonl --min-delta-ms 5 --json
```

`show` takes `--root N` to pick one trace, `--errors` to keep only traces containing an error, `--limit N`, and `--json`. `diff` takes `--max N` for the change limit, `--min-delta-ms N` for the duration threshold, and `--json`.

Record both runs with the same settings. A different slow threshold can move the first divergence. When one run folded a path that the other kept, the diff counts it as hidden rather than reporting it as added or removed; lower the slow threshold to expand it.

## Instrumenting large async futures

Prefer call-site `.instrument(span)` over `#[tracing::instrument]` on very large async functions:

```rust,no_run
use tracing::Instrument as _;

# async fn run_everything() {}
# async fn call() {
run_everything()
    .instrument(tracing::info_span!("run.everything"))
    .await;
# }
```

`#[instrument]` wraps the function body in another async block, and in a debug build the poll frame holds that extra state on the stack. On the largest futures that has been enough to overflow a 2 MiB thread stack. `.instrument(..)` at the call site attaches the same span without growing the future.

Small futures are fine either way.

## Development

```sh
just check     # fmt, clippy -D warnings, rustdoc -D warnings, tests
just mutants   # mutation testing
```

`nix develop` provides a shell with the pinned toolchain.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this crate by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.

//! `spantree show|diff` over JSONL trace files written by `CompactTreeLayer`.

fn main() -> anyhow::Result<()> {
    tracing_compact_tree::cli::run_cli(std::env::args_os().skip(1).collect())
}

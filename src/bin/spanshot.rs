//! `spanshot show|diff|view` over JSONL trace files written by `CompactTreeLayer`.

fn main() -> anyhow::Result<()> {
    spanshot::cli::run_cli(std::env::args_os().skip(1).collect())
}

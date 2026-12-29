use std::process::Command;

use spanshot::{read_traces, try_init_from_env, TraceConfig};

#[cfg(feature = "cli")]
#[test]
fn binary_reads_the_selected_file_and_reports_invalid_flags() {
    let binary = env!("CARGO_BIN_EXE_spanshot");
    let report = Command::new(binary)
        .args(["show", "tests/seeds/simple.jsonl", "--json"])
        .output()
        .unwrap();
    assert!(report.status.success(), "{report:?}");
    assert_eq!(
        report.stdout,
        include_bytes!("seeds/simple.jsonl").as_slice()
    );

    let bad = Command::new(binary)
        .args(["diff", "--bogus"])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    assert!(String::from_utf8(bad.stderr)
        .unwrap()
        .contains("unknown flag '--bogus'"));
}

// Keep environment changes and the global subscriber in a separate process.
#[test]
fn environment_enables_recording() {
    const PREFIX: &str = "SPANSHOT_PROCESS_TEST";
    if std::env::var_os("SPANSHOT_TEST_CHILD").is_some() {
        assert!(!try_init_from_env("SPANSHOT_DISABLED_TEST").unwrap());
        let (_, config) = TraceConfig::from_env_prefix(PREFIX).unwrap().unwrap();
        assert_eq!(config.fold.slow, std::time::Duration::from_millis(17));
        assert!(try_init_from_env(PREFIX).unwrap());
        tracing::info_span!("process", task = "test").in_scope(|| {});
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("trace.jsonl");
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "environment_enables_recording"])
        .env("SPANSHOT_TEST_CHILD", "1")
        .env_remove("SPANSHOT_DISABLED_TEST_FILE")
        .env("SPANSHOT_PROCESS_TEST_FILE", &path)
        .env("SPANSHOT_PROCESS_TEST_SLOW_MS", "17")
        .env("SPANSHOT_PROCESS_TEST_PLAIN_FIELDS", "task")
        .status()
        .unwrap();
    assert!(status.success());
    let records = read_traces(&path).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].root.name, "process");
    assert_eq!(records[0].root.fields["task"], "test");
}

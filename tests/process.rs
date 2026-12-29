use std::process::Command;

use spanshot::{read_traces, try_init_for_tests, try_init_from_env, MarkLevel, TraceConfig};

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

    let dir = tempfile::tempdir().unwrap();
    let html_out = dir.path().join("diff.html");
    let view = Command::new(binary)
        .args([
            "view",
            "tests/seeds/simple.jsonl",
            "tests/seeds/mixed.jsonl",
            "--output",
            &html_out.to_string_lossy(),
        ])
        .output()
        .unwrap();
    assert!(view.status.success(), "{view:?}");
    let html = std::fs::read_to_string(&html_out).unwrap();
    assert!(html.contains("<!DOCTYPE html>") && html.contains(r#""mode":"diff""#));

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

#[test]
fn test_initializer_is_idempotent_and_marks_panics_without_leaking_payloads() {
    const PREFIX: &str = "SPANSHOT_UNIT_TEST";
    if std::env::var_os("SPANSHOT_PANIC_CHILD").is_some() {
        assert!(!try_init_for_tests("SPANSHOT_UNSET_PREFIX").unwrap());
        assert!(try_init_for_tests(PREFIX).unwrap());
        // Calling a second time in the same test process is a clean no-op.
        assert!(!try_init_for_tests(PREFIX).unwrap());
        let _ = std::panic::catch_unwind(|| {
            let _root = tracing::info_span!("failing_case").entered();
            let _inner = tracing::info_span!("check_invariant").entered();
            panic!("secret-assertion-token-999");
        });
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("panic.jsonl");
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "test_initializer_is_idempotent_and_marks_panics_without_leaking_payloads",
        ])
        .env("SPANSHOT_PANIC_CHILD", "1")
        .env_remove("SPANSHOT_UNSET_PREFIX_FILE")
        .env("SPANSHOT_UNIT_TEST_FILE", &path)
        .env("SPANSHOT_UNIT_TEST_SLOW_MS", "0")
        .env_remove("SPANSHOT_UNIT_TEST_PLAIN_FIELDS")
        .status()
        .unwrap();
    assert!(status.success());

    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(
        !raw.contains("secret-assertion-token-999"),
        "panic payload must not leak into trace file: {raw}"
    );
    let records = read_traces(&path).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].root.name, "failing_case");
    assert!(
        records[0].root.marks.is_empty(),
        "outer root should not duplicate panic mark: {:?}",
        records[0].root.marks
    );
    assert!(records[0].root.has_error(), "{records:?}");
    let spanshot::Child::Span(inner) = &records[0].root.children[0] else {
        panic!("expected errored inner span to stay expanded: {records:?}");
    };
    assert_eq!(inner.name, "check_invariant");
    assert_eq!(inner.marks.len(), 1);
    assert_eq!(inner.marks[0].level, MarkLevel::Error);
    assert!(inner.marks[0].at.starts_with("panic@"), "{:?}", inner.marks);
    assert_eq!(inner.marks[0].message, None);
}

#[test]
fn test_initializer_errors_when_external_global_subscriber_exists() {
    const PREFIX: &str = "SPANSHOT_CONFLICT_TEST";
    if std::env::var_os("SPANSHOT_CONFLICT_CHILD").is_some() {
        tracing::subscriber::set_global_default(tracing_subscriber::registry()).unwrap();
        assert!(try_init_for_tests(PREFIX).is_err());
        // Failure must not poison state into silently returning Ok(false).
        assert!(try_init_for_tests(PREFIX).is_err());
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("conflict.jsonl");
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "test_initializer_errors_when_external_global_subscriber_exists",
        ])
        .env("SPANSHOT_CONFLICT_CHILD", "1")
        .env("SPANSHOT_CONFLICT_TEST_FILE", &path)
        .status()
        .unwrap();
    assert!(status.success());
}

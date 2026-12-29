//! Reporting CLI: `show` renders trace files, `diff` compares two of them,
//! and `view` opens or exports an interactive HTML viewer.
//!
//! [`run_with_output`] is the whole command, so a host binary can expose it as
//! its own subcommand. The `cli` feature builds it as a `spanshot` binary.

use std::ffi::OsString;
use std::io::Write;
use std::num::NonZeroUsize;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};

use crate::diff::{diff_traces, DiffOptions};
use crate::model::read_traces;
use crate::render::{render_diff, render_tree};
use crate::view::{
    render_diff_html_with_labels, render_trace_html, serve_loopback, write_html_file,
};

/// Command name printed in usage text when a host does not supply its own.
pub const DEFAULT_PROGRAM: &str = "spanshot";

fn usage(program: &str) -> String {
    format!(
        "usage:
  {program} show FILE [--root N] [--errors] [--limit N] [--json]
  {program} diff BEFORE AFTER [--max N] [--min-delta-ms N] [--json]
  {program} view FILE [AFTER] [--output FILE.html] [--port N] [--min-delta-ms N]

Capture a trace by running a binary that installs CompactTreeLayer with
<PREFIX>_FILE=path.jsonl (optional: <PREFIX>_SLOW_MS,
<PREFIX>_PLAIN_FIELDS=field,message)."
    )
}

const DEFAULT_SHOW_LIMIT: usize = 20;
const DEFAULT_MAX_CHANGES: usize = 40;

/// Run the CLI over process arguments, writing to stdout.
pub fn run_cli(args: Vec<OsString>) -> Result<()> {
    let args: Vec<String> = args
        .into_iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let stdout = std::io::stdout();
    run_with_output(&args, &mut stdout.lock())
}

/// Run a subcommand, writing its report to `out`.
pub fn run_with_output(args: &[String], out: &mut impl Write) -> Result<()> {
    run_as(DEFAULT_PROGRAM, args, out)
}

/// Run a subcommand under a host's own command name, such as `my-app trace`,
/// so its usage text matches how a user invoked it.
pub fn run_as(program: &str, args: &[String], out: &mut impl Write) -> Result<()> {
    let usage = usage(program);
    match args.first().map(String::as_str) {
        None | Some("--help" | "-h" | "help") => writeln!(out, "{usage}")?,
        Some("show") => run_show(&args[1..], &usage, out)?,
        Some("diff") => run_diff(&args[1..], &usage, out)?,
        Some("view") => run_view(&args[1..], &usage, out)?,
        Some(other) => bail!("unknown subcommand '{other}'\n{usage}"),
    }
    Ok(())
}

enum Selection {
    All,
    Errors,
    Root(NonZeroUsize),
}

impl Selection {
    fn with(self, next: Self) -> Result<Self> {
        match (self, next) {
            (Self::Errors, Self::Root(_)) | (Self::Root(_), Self::Errors) => {
                bail!("--root and --errors cannot be combined")
            }
            (_, selection) => Ok(selection),
        }
    }
}

fn run_show(args: &[String], usage: &str, out: &mut impl Write) -> Result<()> {
    let mut parser = args.iter().map(String::as_str);
    let mut file = None;
    let mut selection = Selection::All;
    let (mut limit, mut json) = (DEFAULT_SHOW_LIMIT, false);
    while let Some(arg) = parser.next() {
        match arg {
            "--root" => {
                let number =
                    NonZeroUsize::new(number(arg, parser.next())?).context("--root is 1-based")?;
                selection = selection.with(Selection::Root(number))?;
            }
            "--errors" => selection = selection.with(Selection::Errors)?,
            "--limit" => limit = number(arg, parser.next())?,
            "--json" => json = true,
            "--help" | "-h" => {
                writeln!(out, "{usage}")?;
                return Ok(());
            }
            flag if flag.starts_with('-') => bail!("unknown flag '{flag}'\n{usage}"),
            path if file.is_none() => file = Some(PathBuf::from(path)),
            extra => bail!("unexpected argument '{extra}'\n{usage}"),
        }
    }
    let file = file.with_context(|| format!("missing trace FILE\n{usage}"))?;
    let records = read_traces(&file)?;

    let selected: Vec<(usize, _)> = match selection {
        Selection::Root(number) => {
            let n = number.get();
            let record = records
                .get(n - 1)
                .with_context(|| format!("--root {n}: file has {} trace(s)", records.len()))?;
            vec![(n, record)]
        }
        Selection::All | Selection::Errors => records
            .iter()
            .enumerate()
            .map(|(index, record)| (index + 1, record))
            .filter(|(_, record)| matches!(selection, Selection::All) || record.root.has_error())
            .collect(),
    };

    if json {
        for (_, record) in selected.iter().take(limit) {
            writeln!(out, "{}", serde_json::to_string(record)?)?;
        }
        return Ok(());
    }
    writeln!(
        out,
        "{} trace(s) in {}, showing {}",
        records.len(),
        file.display(),
        selected.len().min(limit)
    )?;
    for (number, record) in selected.iter().take(limit) {
        write!(out, "#{number} {}", render_tree(&record.root))?;
    }
    if selected.len() > limit {
        writeln!(
            out,
            "... {} more (use --limit or --root N)",
            selected.len() - limit
        )?;
    }
    Ok(())
}

fn run_diff(args: &[String], usage: &str, out: &mut impl Write) -> Result<()> {
    let mut parser = args.iter().map(String::as_str);
    let mut files = Vec::new();
    let mut options = DiffOptions::default();
    let (mut max_changes, mut json) = (DEFAULT_MAX_CHANGES, false);
    while let Some(arg) = parser.next() {
        match arg {
            "--max" => max_changes = number(arg, parser.next())?,
            "--min-delta-ms" => {
                let millis: u64 = number(arg, parser.next())?;
                options.min_delta_us = millis.saturating_mul(1_000);
            }
            "--json" => json = true,
            "--help" | "-h" => {
                writeln!(out, "{usage}")?;
                return Ok(());
            }
            flag if flag.starts_with('-') => bail!("unknown flag '{flag}'\n{usage}"),
            path => files.push(PathBuf::from(path)),
        }
    }
    let [before, after] = files.as_slice() else {
        bail!("diff needs exactly BEFORE and AFTER files\n{usage}");
    };
    let diff = diff_traces(&read_traces(before)?, &read_traces(after)?, options);
    if json {
        writeln!(out, "{}", serde_json::to_string(&diff)?)?;
    } else {
        write!(out, "{}", render_diff(&diff, max_changes))?;
    }
    Ok(())
}

fn run_view(args: &[String], usage: &str, out: &mut impl Write) -> Result<()> {
    let mut parser = args.iter().map(String::as_str);
    let mut files = Vec::new();
    let mut output: Option<PathBuf> = None;
    let mut port: Option<u16> = None;
    let mut min_delta_set = false;
    let mut options = DiffOptions::default();
    while let Some(arg) = parser.next() {
        match arg {
            "--output" | "-o" => {
                let value = parser
                    .next()
                    .filter(|v| !v.is_empty() && !v.starts_with('-'))
                    .with_context(|| format!("{arg} needs a file path"))?;
                output = Some(PathBuf::from(value));
            }
            "--port" => port = Some(number(arg, parser.next())?),
            "--min-delta-ms" => {
                let millis: u64 = number(arg, parser.next())?;
                options.min_delta_us = millis.saturating_mul(1_000);
                min_delta_set = true;
            }
            "--help" | "-h" => {
                writeln!(out, "{usage}")?;
                return Ok(());
            }
            flag if flag.starts_with('-') => bail!("unknown flag '{flag}'\n{usage}"),
            path => files.push(PathBuf::from(path)),
        }
    }
    if output.is_some() && port.is_some() {
        bail!("--output and --port cannot be combined");
    }
    if files.len() == 1 && min_delta_set {
        bail!("--min-delta-ms requires BEFORE and AFTER files");
    }
    if let Some(ref out_path) = output {
        let out_canon = std::fs::canonicalize(out_path).ok();
        for input in &files {
            if input == out_path
                || out_canon
                    .as_ref()
                    .is_some_and(|oc| std::fs::canonicalize(input).ok().as_ref() == Some(oc))
            {
                bail!("--output cannot overwrite input trace {}", input.display());
            }
        }
    }
    let html = match files.as_slice() {
        [single] => {
            let label = single
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| single.display().to_string());
            let records = read_traces(single)?;
            render_trace_html(&records, &label)?
        }
        [before, after] => {
            let before_label = before
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| before.display().to_string());
            let after_label = after
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| after.display().to_string());
            let before_records = read_traces(before)?;
            let after_records = read_traces(after)?;
            let diff = diff_traces(&before_records, &after_records, options);
            let title = format!("{before_label} vs {after_label}");
            render_diff_html_with_labels(
                &before_records,
                &after_records,
                &diff,
                &title,
                &before_label,
                &after_label,
            )?
        }
        [] => bail!("view needs FILE or BEFORE AFTER\n{usage}"),
        _ => bail!("view accepts at most BEFORE and AFTER files\n{usage}"),
    };

    if let Some(path) = output {
        write_html_file(&path, &html)?;
        writeln!(out, "{}", path.display())?;
        return Ok(());
    }
    serve_loopback(&html, port.unwrap_or(0), out)
}

fn number<T: std::str::FromStr>(flag: &str, value: Option<&str>) -> Result<T> {
    let value = value.with_context(|| format!("{flag} needs a value"))?;
    value
        .parse()
        .map_err(|_| anyhow::anyhow!("{flag} must be a whole number, got '{value}'"))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    use super::*;
    use crate::model::{Child, FoldedGroup, Mark, MarkLevel, SpanNode, TraceRecord};

    fn root(name: &str, error: bool, calls: u64) -> TraceRecord {
        TraceRecord::new(SpanNode {
            name: name.into(),
            target: "t".into(),
            at: None,
            dur_us: 100,
            fields: BTreeMap::new(),
            marks: error
                .then(|| Mark {
                    level: MarkLevel::Error,
                    at: "src/a.rs:1".into(),
                    target: "t".into(),
                    message: None,
                })
                .into_iter()
                .collect(),
            children: vec![Child::Folded(FoldedGroup {
                name: "q".into(),
                target: "t".into(),
                count: calls,
                total_us: calls * 10,
                max_us: 10,
                errors: 0,
            })],
        })
    }

    fn write_trace(dir: &Path, name: &str, records: &[TraceRecord]) -> String {
        let path = dir.join(name);
        let body: String = records
            .iter()
            .map(|r| serde_json::to_string(r).unwrap() + "\n")
            .collect();
        std::fs::write(&path, body).unwrap();
        path.display().to_string()
    }

    fn run(args: &[&str]) -> Result<String> {
        let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let mut out = Vec::new();
        run_with_output(&args, &mut out)?;
        Ok(String::from_utf8(out).unwrap())
    }

    #[test]
    fn show_filters_selects_and_limits() {
        let dir = tempfile::tempdir().unwrap();
        let file = write_trace(
            dir.path(),
            "t.jsonl",
            &[root("a", false, 1), root("b", true, 2), root("c", false, 3)],
        );

        let errors = run(&["show", &file, "--errors"]).unwrap();
        assert!(
            errors.contains("showing 1") && errors.contains("#2 b 100us"),
            "{errors}"
        );
        assert!(!errors.contains("#1 a"), "{errors}");

        let all = run(&["show", &file, "--limit", "3"]).unwrap();
        assert!(all.contains("#3 c 100us"), "{all}");
        assert!(!all.contains("more"), "{all}");

        let limited = run(&["show", &file, "--limit", "1"]).unwrap();
        assert!(
            limited.contains("#1 a") && limited.contains("... 2 more"),
            "{limited}"
        );

        let json = run(&["show", &file, "--root", "3", "--json"]).unwrap();
        assert_eq!(json.lines().count(), 1);
        assert!(json.contains(r#""name":"c""#), "{json}");

        assert!(run(&["show", &file, "--root", "2", "--errors"]).is_err());
        assert!(run(&["show", "--help"]).unwrap().contains("spanshot show"));
        assert!(run(&["diff", "-h"]).unwrap().contains("spanshot diff"));
        assert!(run(&["show", &file, "--root", "0"]).is_err());
        assert!(run(&["show", &file, "--root", "9"]).is_err());
        assert!(run(&["show"]).is_err());
        for command in ["show", "diff"] {
            let err = run(&[command, &file, "--bogus"]).unwrap_err();
            assert!(
                err.to_string().starts_with("unknown flag '--bogus'"),
                "{err}"
            );
        }
        let err = run(&["show", &file, "second"]).unwrap_err();
        assert!(
            err.to_string().starts_with("unexpected argument 'second'"),
            "{err}"
        );
    }

    #[test]
    fn diff_reports_text_and_json() {
        let dir = tempfile::tempdir().unwrap();
        let before = write_trace(dir.path(), "before.jsonl", &[root("a", true, 2)]);
        let after = write_trace(dir.path(), "after.jsonl", &[root("a", false, 5)]);

        let text = run(&["diff", &before, &after]).unwrap();
        assert!(text.contains("- error  a: 1 -> 0"), "{text}");
        assert!(text.contains("~ calls  a > q: 2 -> 5"), "{text}");

        let json = run(&["diff", &before, &after, "--json", "--min-delta-ms", "0"]).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["changes"][0]["kind"], "errors");

        assert!(run(&["diff", &before]).is_err());
        assert!(run(&["diff", &before, &after, "--max", "x"]).is_err());
    }

    #[test]
    fn help_and_unknown_subcommands() {
        assert!(run(&[]).unwrap().contains("spanshot show"));
        assert!(run(&["--help"]).unwrap().contains("spanshot diff"));
        assert!(run(&["nope"]).is_err());

        let mut out = Vec::new();
        run_as("my-app trace", &["--help".to_owned()], &mut out).unwrap();
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("my-app trace show"));
    }

    #[test]
    fn invalid_selection_fails_before_opening_the_file() {
        for args in [
            vec!["show", "missing", "--errors", "--root", "1"],
            vec!["show", "missing", "--root", "1", "--errors"],
        ] {
            assert_eq!(
                run(&args).unwrap_err().to_string(),
                "--root and --errors cannot be combined"
            );
        }
        assert_eq!(
            run(&["show", "missing", "--root", "0"])
                .unwrap_err()
                .to_string(),
            "--root is 1-based"
        );
        assert!(run(&["show", "--limit"])
            .unwrap_err()
            .to_string()
            .contains("needs a value"));
    }

    #[test]
    fn diff_converts_milliseconds_and_limits_text_output() {
        let dir = tempfile::tempdir().unwrap();
        let mut record = root("a", false, 1);
        let before = write_trace(dir.path(), "before", &[record.clone()]);
        record.root.dur_us += 2000;
        let after = write_trace(dir.path(), "after", &[record]);
        let diff = |ms| run(&["diff", &before, &after, "--min-delta-ms", ms]).unwrap();
        assert!(diff("2").contains("~ slower a:"));
        assert!(diff("3").contains("no differences"));
        assert!(run(&["diff", &before, &after, "--max", "0"])
            .unwrap()
            .contains("... 1 more"));
    }

    #[test]
    fn view_writes_single_and_diff_html_and_rejects_bad_flags() {
        let dir = tempfile::tempdir().unwrap();
        let before = write_trace(dir.path(), "before.jsonl", &[root("a", true, 2)]);
        let after = write_trace(dir.path(), "after.jsonl", &[root("a", false, 5)]);
        let single_out = dir.path().join("single.html");
        let diff_out = dir.path().join("diff.html");

        let printed = run(&["view", &before, "--output", &single_out.to_string_lossy()]).unwrap();
        assert!(printed.contains("single.html"), "{printed}");
        let single_html = std::fs::read_to_string(&single_out).unwrap();
        assert!(single_html.contains(r#""mode":"single""#));
        assert!(single_html.contains("before.jsonl"));

        let printed_diff = run(&[
            "view",
            &before,
            &after,
            "-o",
            &diff_out.to_string_lossy(),
            "--min-delta-ms",
            "0",
        ])
        .unwrap();
        assert!(printed_diff.contains("diff.html"), "{printed_diff}");
        let diff_html = std::fs::read_to_string(&diff_out).unwrap();
        assert!(diff_html.contains(r#""mode":"diff""#));
        assert!(diff_html.contains(r#""kind":"errors""#));

        assert!(run(&["view", "--help"]).unwrap().contains("spanshot view"));
        assert!(run(&["view"]).is_err());
        assert!(run(&["view", &before, &after, &before]).is_err());
        assert_eq!(
            run(&["view", "missing", "--output", "x.html", "--port", "4747"])
                .unwrap_err()
                .to_string(),
            "--output and --port cannot be combined"
        );
        assert!(run(&["view", &before, "--output", "--port"])
            .unwrap_err()
            .to_string()
            .contains("--output needs a file path"));
        assert_eq!(
            run(&[
                "view",
                &before,
                "--output",
                &single_out.to_string_lossy(),
                "--min-delta-ms",
                "5"
            ])
            .unwrap_err()
            .to_string(),
            "--min-delta-ms requires BEFORE and AFTER files"
        );
        assert!(run(&["view", &before, "--output", &before])
            .unwrap_err()
            .to_string()
            .contains("cannot overwrite input trace"));
    }
}

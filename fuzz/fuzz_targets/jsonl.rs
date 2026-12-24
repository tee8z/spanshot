#![no_main]

use libfuzzer_sys::fuzz_target;
use spanshot::diff::{diff_traces, DiffOptions};
use spanshot::model::parse_traces;
use spanshot::render::{render_diff, render_tree};

fuzz_target!(|data: &[u8]| {
    let Ok(records) = parse_traces(data) else {
        return;
    };
    let mut canonical = Vec::new();
    for record in &records {
        serde_json::to_writer(&mut canonical, record).unwrap();
        canonical.push(b'\n');
        let _ = render_tree(&record.root);
    }
    assert_eq!(parse_traces(canonical.as_slice()).unwrap(), records);
    assert!(diff_traces(&records, &records, DiffOptions::default()).is_empty());
    let (before, after) = records.split_at(records.len() / 2);
    let diff = diff_traces(before, after, DiffOptions::default());
    let _ = render_diff(&diff, 10);
    serde_json::to_vec(&diff).unwrap();
});

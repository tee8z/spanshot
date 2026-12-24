use std::collections::BTreeMap;
use std::time::Duration;

use proptest::prelude::*;
use spanshot::diff::{diff_traces, Change, DiffOptions};
use spanshot::fold::{FoldPolicy, NodeBuilder};
use spanshot::model::parse_traces;
use spanshot::{Child, Mark, MarkLevel, SpanNode, TraceRecord};

fn leaf(name: String, target: String, micros: u64) -> SpanNode {
    NodeBuilder::default().finish(name, target, None, Duration::from_micros(micros))
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Totals {
    calls: u64,
    micros: u64,
    errors: u64,
}

proptest! {
    #[test]
    fn folding_preserves_calls_time_and_errors(
        calls in prop::collection::vec((0..3u8, 0..2u8, 0..10u64, any::<bool>()), 0..48),
        cap in 0..8usize,
    ) {
        let mut builder = NodeBuilder::default();
        let policy = FoldPolicy { slow: Duration::from_micros(5), max_kept_children: cap };
        let mut expected = BTreeMap::<_, Totals>::new();
        for &(name, target, micros, error) in &calls {
            let entry = expected.entry((name.to_string(), target.to_string())).or_default();
            entry.calls += 1;
            entry.micros += micros;
            entry.errors += u64::from(error);
            let mut span = leaf(name.to_string(), target.to_string(), micros);
            if error {
                span.marks.push(Mark {
                    level: MarkLevel::Error, at: "src:1".into(), target: span.target.clone(), message: None,
                });
            }
            builder.absorb(span, &policy);
        }
        let root = builder.finish("root".into(), "app".into(), None, Duration::ZERO);
        prop_assert_eq!(root.has_error(), calls.iter().any(|call| call.3));
        let kept = root.children.iter().filter(|c| matches!(c, Child::Span(_))).count();
        prop_assert!(kept <= 2 * cap);
        let mut actual = BTreeMap::<_, Totals>::new();
        for slot in &root.children {
            let (target, errors) = match slot {
                Child::Span(s) => (&s.target, s.error_count()),
                Child::Folded(g) => (&g.target, g.errors),
            };
            let entry = actual.entry((slot.name().to_owned(), target.clone())).or_default();
            entry.calls += slot.calls();
            entry.micros += slot.total_us();
            entry.errors += errors;
        }
        prop_assert_eq!(actual, expected);
        let records = [TraceRecord::new(root)];
        let bytes = serde_json::to_vec(&records[0]).unwrap();
        prop_assert_eq!(parse_traces(&bytes[..]).unwrap(), &records[..]);
        prop_assert!(diff_traces(&records, &records, DiffOptions::default()).is_empty());
    }

    #[test]
    fn duration_thresholds_are_inclusive_in_both_directions(
        name in ".{0,16}", low in 0..10_000u64, delta in 0..5000u64,
    ) {
        let trace = |time| [TraceRecord::new(leaf(name.clone(), "app".into(), time))];
        let high = low + delta;
        let expected = delta >= 1000 && 2 * high >= 3 * low;
        for (a, b) in [(low, high), (high, low)] {
            let diff = diff_traces(&trace(a), &trace(b), DiffOptions::default());
            prop_assert_eq!(diff.changes.len(), usize::from(expected));
            if let [Change::Duration(d)] = diff.changes.as_slice() {
                prop_assert_eq!((&d.path, d.before_mean_us, d.after_mean_us), (&name, a, b));
            } else {
                prop_assert!(!expected);
            }
        }
    }
}

#[test]
fn folded_and_kept_errors_on_one_path_saturate() {
    let records = parse_traces(&include_bytes!("seeds/mixed.jsonl")[..]).unwrap();
    let diff = diff_traces(&records, &records, DiffOptions::default());
    assert!(diff.is_empty());
    let mut clean = records[0].clone();
    clean.root.children.truncate(1);
    let Child::Folded(group) = &mut clean.root.children[0] else {
        unreachable!()
    };
    group.errors = 0;
    let diff = diff_traces(&records[..1], &[clean], DiffOptions::default());
    assert!(
        matches!(diff.changes.as_slice(), [Change::Errors(e)] if e.before == u64::MAX && e.after == 0)
    );
}

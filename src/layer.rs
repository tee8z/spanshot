//! `tracing-subscriber` layer that writes folded span trees as JSON lines.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::LookupSpan;

use crate::fold::{FoldPolicy, NodeBuilder};
use crate::model::{Mark, MarkLevel, SpanNode, TraceRecord};

/// Environment-variable prefix used when an application does not pick one.
pub const DEFAULT_ENV_PREFIX: &str = "SPANSHOT";

/// Field name that, when allowlisted, keeps `ERROR`/`WARN` event messages.
pub const MESSAGE_FIELD: &str = "message";

/// The three environment variable names derived from an application prefix.
///
/// ```
/// let keys = spanshot::EnvKeys::with_prefix("MY_APP_TRACE");
/// assert_eq!(keys.file, "MY_APP_TRACE_FILE");
/// assert_eq!(keys.slow_ms, "MY_APP_TRACE_SLOW_MS");
/// assert_eq!(keys.plain_fields, "MY_APP_TRACE_PLAIN_FIELDS");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvKeys {
    /// Names the JSONL file to append traces to. Unset turns recording off.
    pub file: String,
    /// Slow-span threshold in whole milliseconds.
    pub slow_ms: String,
    /// Comma-separated field names recorded in plain text.
    pub plain_fields: String,
}

impl EnvKeys {
    /// Derive the variable names from `prefix`. A trailing `_` is ignored, so
    /// `MY_APP_TRACE` and `MY_APP_TRACE_` name the same variables.
    pub fn with_prefix(prefix: &str) -> Self {
        let prefix = prefix.trim().trim_end_matches('_');
        Self {
            file: format!("{prefix}_FILE"),
            slow_ms: format!("{prefix}_SLOW_MS"),
            plain_fields: format!("{prefix}_PLAIN_FIELDS"),
        }
    }
}

impl Default for EnvKeys {
    fn default() -> Self {
        Self::with_prefix(DEFAULT_ENV_PREFIX)
    }
}

/// Layer settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TraceConfig {
    pub fold: FoldPolicy,
    /// Field names whose values are recorded in plain text. Every other value
    /// is reduced to its shape. Add `message` to keep event messages.
    pub plain_fields: BTreeSet<String>,
}

impl TraceConfig {
    /// Keep spans at least this slow in full.
    #[must_use]
    pub fn with_slow(mut self, slow: Duration) -> Self {
        self.fold.slow = slow;
        self
    }

    /// Cap how many children one parent keeps in full.
    #[must_use]
    pub fn with_max_kept_children(mut self, max: usize) -> Self {
        self.fold.max_kept_children = max;
        self
    }

    /// Record these field names in plain text instead of as a shape.
    #[must_use]
    pub fn with_plain_fields<I, S>(mut self, fields: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.plain_fields = fields.into_iter().map(Into::into).collect();
        self
    }

    /// Build settings from the process environment under `prefix`. Returns
    /// `Ok(None)` when `<PREFIX>_FILE` is unset or blank.
    pub fn from_env_prefix(prefix: &str) -> Result<Option<(PathBuf, Self)>> {
        Self::from_lookup(&EnvKeys::with_prefix(prefix), |key| std::env::var(key).ok())
    }

    /// Build settings from an environment lookup. Returns the target file, if
    /// tracing is enabled, together with the settings.
    pub fn from_lookup(
        keys: &EnvKeys,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Option<(PathBuf, Self)>> {
        let Some(path) = lookup(&keys.file).filter(|value| !value.trim().is_empty()) else {
            return Ok(None);
        };
        let mut config = Self::default();
        if let Some(raw) = lookup(&keys.slow_ms) {
            let millis: u64 = raw
                .trim()
                .parse()
                .with_context(|| format!("{} must be whole milliseconds", keys.slow_ms))?;
            config.fold.slow = Duration::from_millis(millis);
        }
        if let Some(raw) = lookup(&keys.plain_fields) {
            config.plain_fields = raw
                .split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect();
        }
        Ok(Some((PathBuf::from(path), config)))
    }

    fn is_plain(&self, field: &str) -> bool {
        self.plain_fields.contains(field)
    }
}

type Sink = Arc<Mutex<Box<dyn Write + Send>>>;

/// Writes one [`TraceRecord`] line per closed root span.
pub struct CompactTreeLayer {
    sink: Sink,
    config: TraceConfig,
    mark_panics: bool,
}

impl CompactTreeLayer {
    pub fn new(writer: impl Write + Send + 'static, config: TraceConfig) -> Self {
        Self {
            sink: Arc::new(Mutex::new(Box::new(writer))),
            config,
            mark_panics: false,
        }
    }

    /// Mark the innermost span exited during a panic unwind with an `ERROR`
    /// mark (without copying panic payloads). Private to `try_init_for_tests`
    /// which pairs it with the per-thread panic-epoch hook.
    #[must_use]
    pub(crate) fn with_panic_marks(mut self, enabled: bool) -> Self {
        self.mark_panics = enabled;
        self
    }

    /// Append to `path`, creating it owner-only (`0600` on Unix) if needed.
    pub fn append_to(path: &Path, config: TraceConfig) -> io::Result<Self> {
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(path)?;
        Ok(Self::new(file, config))
    }

    fn emit(&self, root: SpanNode) {
        let Ok(mut line) = serde_json::to_vec(&TraceRecord::new(root)) else {
            return;
        };
        line.push(b'\n');
        let mut sink = self
            .sink
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        // A tracing layer must never panic or block the app on trace I/O.
        let _ = sink.write_all(&line).and_then(|()| sink.flush());
    }
}

/// Install a registry holding only [`CompactTreeLayer`], when `<PREFIX>_FILE`
/// is set. Returns `Ok(false)` when recording is not enabled.
///
/// Use [`TraceConfig::from_env_prefix`] instead when the process already
/// builds its own subscriber stack.
pub fn try_init_from_env(prefix: &str) -> Result<bool> {
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::util::SubscriberInitExt as _;

    let keys = EnvKeys::with_prefix(prefix);
    let Some((path, config)) = TraceConfig::from_lookup(&keys, |key| std::env::var(key).ok())?
    else {
        return Ok(false);
    };
    let layer = CompactTreeLayer::append_to(&path, config)
        .with_context(|| format!("open {}={}", keys.file, path.display()))?;
    tracing_subscriber::registry()
        .with(layer)
        .try_init()
        .context("install trace subscriber")?;
    Ok(true)
}

static TEST_TRACE_INSTALLED: Mutex<bool> = Mutex::new(false);

thread_local! {
    static THREAD_PANIC_EPOCH: Cell<u64> = const { Cell::new(0) };
    static MARKED_PANIC_EPOCH: Cell<u64> = const { Cell::new(0) };
}

fn bump_thread_panic_epoch() {
    THREAD_PANIC_EPOCH.with(|epoch| {
        let next = epoch.get().wrapping_add(1);
        epoch.set(if next == 0 { 1 } else { next });
    });
}

/// Idempotent test-process initializer for `cargo test` binaries.
///
/// - When `<PREFIX>_FILE` is unset or blank, returns `Ok(false)` without
///   installing a subscriber or changing the panic hook.
/// - On the first enabled call in a test process, installs [`CompactTreeLayer`]
///   with panic-unwind marking via [`tracing::subscriber::set_global_default`]
///   and chains a lock-free panic hook that bumps a per-thread panic epoch so
///   the innermost unwinding span receives a single shape-only `ERROR` mark
///   without dispatching tracing events from the panic hook or copying panic
///   message payloads.
/// - Later calls in the same process after installation return `Ok(false)`.
/// - Returns `Err` if another global tracing subscriber was already installed.
pub fn try_init_for_tests(prefix: &str) -> Result<bool> {
    use tracing_subscriber::layer::SubscriberExt as _;

    let mut installed = TEST_TRACE_INSTALLED
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    if *installed {
        return Ok(false);
    }

    let keys = EnvKeys::with_prefix(prefix);
    let Some((path, config)) = TraceConfig::from_lookup(&keys, |key| std::env::var(key).ok())?
    else {
        return Ok(false);
    };
    let layer = CompactTreeLayer::append_to(&path, config)
        .with_context(|| format!("open {}={}", keys.file, path.display()))?
        .with_panic_marks(true);
    let subscriber = tracing_subscriber::registry().with(layer);
    tracing::subscriber::set_global_default(subscriber).context("install test trace subscriber")?;

    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Never dispatch tracing events or take locks from the panic hook.
        // Only bump a lock-free thread-local epoch; CompactTreeLayer::on_exit
        // records one ERROR mark on the innermost unwinding span.
        bump_thread_panic_epoch();
        previous_hook(info);
    }));
    *installed = true;
    Ok(true)
}

struct OpenSpan {
    started: Instant,
    node: NodeBuilder,
}

impl OpenSpan {
    fn close(self, metadata: &Metadata<'_>) -> SpanNode {
        self.node.finish(
            metadata.name().to_owned(),
            metadata.target().to_owned(),
            callsite(metadata),
            self.started.elapsed(),
        )
    }
}

impl<S> Layer<S> for CompactTreeLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let mut node = NodeBuilder::default();
        attrs.record(&mut FieldRecorder {
            config: &self.config,
            out: &mut node.fields,
        });
        span.extensions_mut().insert(OpenSpan {
            started: Instant::now(),
            node,
        });
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        // Format any allowlisted fields outside the span extension write lock so
        // a panicking Debug impl cannot deadlock a panic hook that touches tracing.
        let mut recorded = BTreeMap::new();
        values.record(&mut FieldRecorder {
            config: &self.config,
            out: &mut recorded,
        });
        let mut extensions = span.extensions_mut();
        if let Some(open) = extensions.get_mut::<OpenSpan>() {
            open.node.fields.extend(recorded);
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let metadata = event.metadata();
        let level = match *metadata.level() {
            Level::ERROR => MarkLevel::Error,
            Level::WARN => MarkLevel::Warn,
            _ => return,
        };
        let Some(span) = ctx.event_span(event) else {
            return;
        };
        let message = self.config.is_plain(MESSAGE_FIELD).then(|| {
            let mut capture = MessageCapture::default();
            event.record(&mut capture);
            capture.0.unwrap_or_default()
        });
        let mark = Mark {
            level,
            at: callsite(metadata).unwrap_or_else(|| metadata.name().to_owned()),
            target: metadata.target().to_owned(),
            message,
        };
        let mut extensions = span.extensions_mut();
        if let Some(open) = extensions.get_mut::<OpenSpan>() {
            open.node.marks.push(mark);
        }
    }

    fn on_exit(&self, id: &Id, ctx: Context<'_, S>) {
        if !self.mark_panics || !std::thread::panicking() {
            return;
        }
        let epoch = THREAD_PANIC_EPOCH.with(Cell::get);
        if epoch == 0 {
            return;
        }
        let already_marked = MARKED_PANIC_EPOCH.with(|marked| {
            if marked.get() == epoch {
                true
            } else {
                marked.set(epoch);
                false
            }
        });
        if already_marked {
            return;
        }
        let Some(span) = ctx.span(id) else { return };
        let metadata = span.metadata();
        let mark = Mark {
            level: MarkLevel::Error,
            at: callsite(metadata)
                .map(|site| format!("panic@{site}"))
                .unwrap_or_else(|| "panic".to_owned()),
            target: metadata.target().to_owned(),
            message: None,
        };
        let mut extensions = span.extensions_mut();
        if let Some(open) = extensions.get_mut::<OpenSpan>() {
            open.node.marks.push(mark);
        }
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(&id) else { return };
        let Some(open) = span.extensions_mut().remove::<OpenSpan>() else {
            return;
        };
        let node = open.close(span.metadata());
        // The registry keeps a parent open until all its children close, so
        // the parent's builder is still present here.
        if let Some(parent) = span.parent() {
            let mut extensions = parent.extensions_mut();
            if let Some(parent_open) = extensions.get_mut::<OpenSpan>() {
                parent_open.node.absorb(node, &self.config.fold);
                return;
            }
        }
        self.emit(node);
    }
}

fn callsite(metadata: &Metadata<'_>) -> Option<String> {
    Some(format!("{}:{}", metadata.file()?, metadata.line()?))
}

struct FieldRecorder<'a> {
    config: &'a TraceConfig,
    out: &'a mut BTreeMap<String, String>,
}

impl FieldRecorder<'_> {
    fn put(
        &mut self,
        field: &Field,
        plain: impl FnOnce() -> String,
        shape: impl FnOnce() -> String,
    ) {
        let value = if self.config.is_plain(field.name()) {
            plain()
        } else {
            shape()
        };
        self.out.insert(field.name().to_owned(), value);
    }
}

impl Visit for FieldRecorder<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        self.put(field, || format!("{value:?}"), || "dbg".to_owned());
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.put(
            field,
            || value.to_owned(),
            || format!("str({})", value.chars().count()),
        );
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.put(field, || value.to_string(), || "i64".to_owned());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.put(field, || value.to_string(), || "u64".to_owned());
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.put(field, || value.to_string(), || "f64".to_owned());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.put(field, || value.to_string(), || "bool".to_owned());
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.put(field, || value.to_string(), || "error".to_owned());
    }
}

#[derive(Default)]
struct MessageCapture(Option<String>);

impl Visit for MessageCapture {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == MESSAGE_FIELD {
            self.0 = Some(format!("{value:?}"));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == MESSAGE_FIELD {
            self.0 = Some(value.to_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{parse_traces, Child};
    use tracing_subscriber::layer::SubscriberExt as _;

    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn capture(config: TraceConfig, body: impl FnOnce()) -> Vec<TraceRecord> {
        let buf = SharedBuf::default();
        let subscriber =
            tracing_subscriber::registry().with(CompactTreeLayer::new(buf.clone(), config));
        tracing::subscriber::with_default(subscriber, body);
        let bytes = buf.0.lock().unwrap().clone();
        parse_traces(bytes.as_slice()).unwrap()
    }

    fn never_slow() -> TraceConfig {
        TraceConfig {
            fold: FoldPolicy {
                slow: Duration::from_secs(3600),
                max_kept_children: 32,
            },
            plain_fields: BTreeSet::new(),
        }
    }

    #[test]
    fn writes_one_folded_tree_per_root_and_keeps_error_paths() {
        let records = capture(never_slow(), || {
            let root = tracing::info_span!("handle", token = "s3cret", attempt = 3_u64);
            let _root = root.enter();
            for _ in 0..3 {
                let _q = tracing::debug_span!("db_query").entered();
            }
            {
                let _render = tracing::info_span!("render").entered();
                tracing::error!(secret = "hunter2", "render failed for hunter2");
            }
            tracing::info!("ignored info event");
        });

        assert_eq!(records.len(), 1);
        let root = &records[0].root;
        assert_eq!(root.name, "handle");
        assert_eq!(root.fields["token"], "str(6)");
        assert_eq!(root.fields["attempt"], "u64");
        assert!(root
            .at
            .as_deref()
            .is_some_and(|at| at.contains("layer.rs:")));
        assert!(root.marks.is_empty());
        assert_eq!(root.children.len(), 2);
        assert_eq!(root.children[0].name(), "db_query");
        assert_eq!(root.children[0].calls(), 3);
        let Child::Span(render) = &root.children[1] else {
            panic!("render must stay in full: {:?}", root.children[1]);
        };
        assert_eq!(render.marks.len(), 1);
        assert_eq!(render.marks[0].level, MarkLevel::Error);
        assert_eq!(render.marks[0].message, None);
        let line = serde_json::to_string(&records[0]).unwrap();
        assert!(
            !line.contains("hunter2") && !line.contains("s3cret"),
            "{line}"
        );
    }

    #[test]
    fn allowlisted_fields_and_messages_are_plain() {
        let mut config = never_slow();
        config.plain_fields = ["attempt", "message"].map(str::to_owned).into();
        let records = capture(config, || {
            let span = tracing::info_span!("job", attempt = 2_u64, branch = tracing::field::Empty);
            let _guard = span.enter();
            span.record("branch", "main");
            tracing::warn!("retrying");
        });
        let root = &records[0].root;
        assert_eq!(root.fields["attempt"], "2");
        assert_eq!(root.fields["branch"], "str(4)");
        assert_eq!(root.marks[0].level, MarkLevel::Warn);
        assert_eq!(root.marks[0].message.as_deref(), Some("retrying"));
    }

    #[test]
    fn events_outside_spans_and_sibling_roots_are_handled() {
        let records = capture(never_slow(), || {
            tracing::error!("no span");
            tracing::info_span!("first").in_scope(|| {});
            tracing::info_span!("second").in_scope(|| {});
        });
        let names: Vec<_> = records.iter().map(|r| r.root.name.as_str()).collect();
        assert_eq!(names, ["first", "second"]);
    }

    #[test]
    fn env_keys_derive_from_a_prefix_and_ignore_a_trailing_underscore() {
        assert_eq!(
            EnvKeys::with_prefix("APP_TRACE_"),
            EnvKeys::with_prefix("APP_TRACE")
        );
        assert_eq!(EnvKeys::default().file, "SPANSHOT_FILE");
    }

    #[test]
    fn config_from_lookup_parses_env_and_defaults_off() {
        let keys = EnvKeys::with_prefix("APP_TRACE");
        assert_eq!(TraceConfig::from_lookup(&keys, |_| None).unwrap(), None);
        assert_eq!(
            TraceConfig::from_lookup(&keys, |key| (key == keys.file).then(|| "  ".into())).unwrap(),
            None
        );
        let (path, config) = TraceConfig::from_lookup(&keys, |key| match key {
            "APP_TRACE_FILE" => Some("/tmp/t.jsonl".into()),
            "APP_TRACE_SLOW_MS" => Some("12".into()),
            "APP_TRACE_PLAIN_FIELDS" => Some("a, b,,".into()),
            _ => None,
        })
        .unwrap()
        .unwrap();
        assert_eq!(path, PathBuf::from("/tmp/t.jsonl"));
        assert_eq!(config.fold.slow, Duration::from_millis(12));
        assert_eq!(config.plain_fields, ["a", "b"].map(str::to_owned).into());

        let error = TraceConfig::from_lookup(&keys, |key| match key {
            "APP_TRACE_FILE" => Some("x".into()),
            "APP_TRACE_SLOW_MS" => Some("fast".into()),
            _ => None,
        })
        .unwrap_err();
        assert!(error.to_string().contains("APP_TRACE_SLOW_MS"), "{error}");
    }

    #[test]
    fn builder_sets_policy_and_plain_fields() {
        let config = TraceConfig::default()
            .with_slow(Duration::from_millis(50))
            .with_max_kept_children(4)
            .with_plain_fields(["message", "entry_id"]);
        assert_eq!(config.fold.slow, Duration::from_millis(50));
        assert_eq!(config.fold.max_kept_children, 4);
        assert!(config.is_plain("entry_id") && config.is_plain(MESSAGE_FIELD));
        assert!(!config.is_plain("token"));
    }

    #[test]
    fn append_to_creates_and_appends() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trace.jsonl");
        for _ in 0..2 {
            let layer = CompactTreeLayer::append_to(&path, never_slow()).unwrap();
            let subscriber = tracing_subscriber::registry().with(layer);
            tracing::subscriber::with_default(subscriber, || {
                tracing::info_span!("run").in_scope(|| {});
            });
        }
        assert_eq!(crate::model::read_traces(&path).unwrap().len(), 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn typed_fields_and_event_messages_respect_the_allowlist() {
        let record = || {
            let err = io::Error::other("private");
            let _guard = tracing::info_span!("typed", text = "é🦀", signed = -2_i64,
                float = 1.5_f64, flag = true, debug = ?vec![3], error = &err as &dyn std::error::Error).entered();
            tracing::warn!(message = "only this", other = "private", detail = ?vec![4]);
            tracing::error!(other = "private");
        };
        let redacted = capture(never_slow(), record);
        let plain = capture(
            never_slow().with_plain_fields([
                "text", "signed", "float", "flag", "debug", "error", "message",
            ]),
            record,
        );
        for (key, shape, value) in [
            ("text", "str(2)", "é🦀"),
            ("signed", "i64", "-2"),
            ("float", "f64", "1.5"),
            ("flag", "bool", "true"),
            ("debug", "dbg", "[3]"),
            ("error", "error", "private"),
        ] {
            assert_eq!(redacted[0].root.fields[key], shape);
            assert_eq!(plain[0].root.fields[key], value);
        }
        assert_eq!(redacted[0].root.marks[0].message, None);
        assert_eq!(plain[0].root.marks[0].message.as_deref(), Some("only this"));
        assert_eq!(plain[0].root.marks[1].message.as_deref(), Some(""));
    }

    #[test]
    fn children_closing_on_workers_finish_before_the_root_is_emitted() {
        let records = capture(never_slow(), || {
            let root = tracing::info_span!("root");
            let children: Vec<_> = (0..4)
                .map(|_| tracing::info_span!(parent: &root, "worker"))
                .collect();
            drop(root);
            // The registry releases the parent through the closing thread's
            // default dispatcher. Scoped subscribers aren't inherited.
            let dispatch = tracing::dispatcher::get_default(Clone::clone);
            std::thread::scope(|scope| {
                for child in children {
                    scope.spawn(|| tracing::dispatcher::with_default(&dispatch, || drop(child)));
                }
            });
        });
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].root.name, "root");
        assert_eq!(records[0].root.children.len(), 1);
        assert_eq!(records[0].root.children[0].calls(), 4);
    }

    #[test]
    fn panicking_debug_in_record_does_not_deadlock_and_marks_unwinding_span() {
        struct BoomDebug;
        impl Debug for BoomDebug {
            fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                bump_thread_panic_epoch();
                panic!("debug-payload-should-not-leak");
            }
        }

        let buf = SharedBuf::default();
        let config = never_slow().with_plain_fields(["boom"]);
        let subscriber = tracing_subscriber::registry()
            .with(CompactTreeLayer::new(buf.clone(), config).with_panic_marks(true));
        tracing::subscriber::with_default(subscriber, || {
            let _ = std::panic::catch_unwind(|| {
                let span = tracing::info_span!("recording", boom = tracing::field::Empty);
                let _guard = span.enter();
                span.record("boom", tracing::field::debug(&BoomDebug));
            });
        });

        let bytes = buf.0.lock().unwrap().clone();
        let raw = String::from_utf8(bytes.clone()).unwrap();
        assert!(!raw.contains("debug-payload-should-not-leak"), "{raw}");
        let records = parse_traces(bytes.as_slice()).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].root.name, "recording");
        assert_eq!(records[0].root.marks.len(), 1);
        assert_eq!(records[0].root.marks[0].level, MarkLevel::Error);
        assert!(records[0].root.marks[0].at.starts_with("panic@"));
        assert_eq!(records[0].root.marks[0].message, None);
    }

    #[test]
    fn panic_marks_only_innermost_unwinding_span_and_handles_multiple_panics() {
        let buf = SharedBuf::default();
        let subscriber = tracing_subscriber::registry()
            .with(CompactTreeLayer::new(buf.clone(), never_slow()).with_panic_marks(true));
        tracing::subscriber::with_default(subscriber, || {
            let retained_inner = tracing::info_span!("retained");
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _outer = tracing::info_span!("outer").entered();
                // Existing unrelated error must not suppress the panic mark.
                tracing::error!("prior");
                let _inner_guard = retained_inner.enter();
                bump_thread_panic_epoch();
                panic!("first");
            }));
            drop(retained_inner);
        });
        let records = parse_traces(buf.0.lock().unwrap().as_slice()).unwrap();
        let outer = records.iter().find(|r| r.root.name == "outer").unwrap();
        assert_eq!(
            outer.root.marks.len(),
            1,
            "outer should keep only its prior error and not duplicate the panic mark: {:?}",
            outer.root.marks
        );
        assert!(!outer.root.marks[0].at.starts_with("panic@"));
        let retained = records.iter().find(|r| r.root.name == "retained").unwrap();
        assert_eq!(retained.root.marks.len(), 1);
        assert!(retained.root.marks[0].at.starts_with("panic@"));
    }
}

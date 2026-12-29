//! Standalone offline HTML viewer and loopback HTTP server for trace inspection.

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::Serialize;

use crate::diff::{resolve_diff_paths, TraceDiff};
use crate::model::TraceRecord;

const VIEW_TEMPLATE: &str = include_str!("view_template.html");
const TITLE_PLACEHOLDER: &str = "__SPANSHOT_TITLE__";
const DATA_PLACEHOLDER: &str = "__SPANSHOT_DATA__";
const MAX_REQUEST_HEAD_BYTES: usize = 8 * 1024;
const CONNECTION_DEADLINE: Duration = Duration::from_secs(5);
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Typed document payload embedded in the standalone HTML viewer.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
enum ViewDocument<'a> {
    Single(SingleViewData<'a>),
    Diff(DiffViewData<'a>),
}

#[derive(Debug, Clone, Serialize)]
struct SingleViewData<'a> {
    title: &'a str,
    label: &'a str,
    traces: &'a [TraceRecord],
}

#[derive(Debug, Clone, Serialize)]
struct DiffViewData<'a> {
    title: &'a str,
    before_label: &'a str,
    after_label: &'a str,
    before: &'a [TraceRecord],
    after: &'a [TraceRecord],
    diff: &'a TraceDiff,
    divergence_segments: Option<Vec<String>>,
    change_segments: Vec<Option<Vec<String>>>,
}

/// Render a self-contained offline HTML viewer for a single trace recording.
pub fn render_trace_html(records: &[TraceRecord], title: &str) -> Result<String> {
    render_document(
        &ViewDocument::Single(SingleViewData {
            title,
            label: title,
            traces: records,
        }),
        title,
    )
}

/// Render a self-contained offline HTML viewer comparing before and after traces.
pub fn render_diff_html(
    before: &[TraceRecord],
    after: &[TraceRecord],
    diff: &TraceDiff,
    title: &str,
) -> Result<String> {
    render_diff_html_with_labels(before, after, diff, title, "Before", "After")
}

/// Render a self-contained offline HTML diff viewer with explicit side labels.
pub fn render_diff_html_with_labels(
    before: &[TraceRecord],
    after: &[TraceRecord],
    diff: &TraceDiff,
    title: &str,
    before_label: &str,
    after_label: &str,
) -> Result<String> {
    let resolved = resolve_diff_paths(before, after, diff);
    render_document(
        &ViewDocument::Diff(DiffViewData {
            title,
            before_label,
            after_label,
            before,
            after,
            diff,
            divergence_segments: resolved.divergence_segments,
            change_segments: resolved.change_segments,
        }),
        title,
    )
}

fn render_document(doc: &ViewDocument<'_>, title: &str) -> Result<String> {
    let raw_json = serde_json::to_string(doc).context("serialize view payload")?;
    let safe_json = escape_json_for_html_script(&raw_json);
    let safe_title = escape_html_text(title);

    // Substitute both placeholders in a single pass over the static template so
    // an untrusted title containing `__SPANSHOT_DATA__` can never expand data into <title>.
    let (prefix, rest) = VIEW_TEMPLATE
        .split_once(TITLE_PLACEHOLDER)
        .context("view template missing title placeholder")?;
    let (middle, suffix) = rest
        .split_once(DATA_PLACEHOLDER)
        .context("view template missing data placeholder")?;

    let mut out = String::with_capacity(
        prefix.len() + safe_title.len() + middle.len() + safe_json.len() + suffix.len(),
    );
    out.push_str(prefix);
    out.push_str(&safe_title);
    out.push_str(middle);
    out.push_str(&safe_json);
    out.push_str(suffix);
    Ok(out)
}

/// Escape JSON so it cannot break out of a `<script type="application/json">` element.
pub(crate) fn escape_json_for_html_script(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for ch in json.chars() {
        match ch {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            other => out.push(other),
        }
    }
    out
}

fn escape_html_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

/// Write an HTML report atomically with owner-only permissions (`0600` on Unix).
///
/// Refuses to overwrite an existing symlink, and writes via a fresh `create_new`
/// private temporary file in the destination directory before renaming so
/// existing broader-permission files never retain loose permissions.
pub fn write_html_file(path: &Path, html: &str) -> Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            bail!("refusing to overwrite symlink {}", path.display());
        }
        if meta.is_dir() {
            bail!("output path {} is a directory", path.display());
        }
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    let (temp_path, mut file) = create_private_sibling(parent, pid, nanos)
        .with_context(|| format!("create temporary report beside {}", path.display()))?;

    let write_res = file
        .write_all(html.as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&temp_path);
        return Err(err).with_context(|| format!("write view HTML {}", path.display()));
    }
    if let Err(err) = std::fs::rename(&temp_path, path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(err).with_context(|| format!("install view HTML {}", path.display()));
    }
    Ok(())
}

fn create_private_sibling(
    parent: &Path,
    pid: u32,
    nanos: u128,
) -> std::io::Result<(PathBuf, std::fs::File)> {
    for _ in 0..32 {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".spanshot-view-{pid}-{nanos}-{seq}.tmp"));
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        match options.open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate unique temporary filename",
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HttpResponse {
    pub status: &'static str,
    pub content_type: &'static str,
    pub content_length: usize,
    pub body: String,
}

impl HttpResponse {
    fn text(status: &'static str, body: &str) -> Self {
        Self {
            status,
            content_type: "text/plain; charset=utf-8",
            content_length: body.len(),
            body: body.to_owned(),
        }
    }

    fn into_bytes(self) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 {}\r\n\
             Content-Type: {}\r\n\
             Content-Length: {}\r\n\
             Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'\r\n\
             X-Content-Type-Options: nosniff\r\n\
             Referrer-Policy: no-referrer\r\n\
             Cache-Control: no-store\r\n\
             Connection: close\r\n\r\n",
            self.status, self.content_type, self.content_length
        )
        .into_bytes();
        out.extend_from_slice(self.body.as_bytes());
        out
    }
}

/// Pure HTTP request validator for the loopback viewer server.
///
/// Rejects DNS rebinding (`Host` must appear exactly once and match `127.0.0.1`
/// or `localhost` on the bound port), non-GET/HEAD methods, and unknown paths.
pub(crate) fn route_http_request(request_head: &str, html: &str, bound_port: u16) -> HttpResponse {
    let mut lines = request_head.lines();
    let Some(request_line) = lines.next() else {
        return HttpResponse::text("400 Bad Request", "bad request\n");
    };
    let mut parts = request_line.split_whitespace();
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return HttpResponse::text("400 Bad Request", "bad request\n");
    };
    if !version.starts_with("HTTP/1.") {
        return HttpResponse::text("400 Bad Request", "unsupported HTTP version\n");
    }

    let mut host_header: Option<&str> = None;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("host") {
                if host_header.is_some() {
                    return HttpResponse::text("400 Bad Request", "duplicate Host header\n");
                }
                host_header = Some(value.trim());
            }
        }
    }
    if !is_allowed_loopback_host(host_header, bound_port) {
        return HttpResponse::text("403 Forbidden", "loopback Host header required\n");
    }

    if method != "GET" && method != "HEAD" {
        return HttpResponse::text("405 Method Not Allowed", "method not allowed\n");
    }

    let path = target.split('?').next().unwrap_or(target);
    if path != "/" && path != "/index.html" {
        return HttpResponse::text("404 Not Found", "not found\n");
    }

    HttpResponse {
        status: "200 OK",
        content_type: "text/html; charset=utf-8",
        content_length: html.len(),
        body: if method == "HEAD" {
            String::new()
        } else {
            html.to_owned()
        },
    }
}

fn is_allowed_loopback_host(host: Option<&str>, bound_port: u16) -> bool {
    let Some(raw) = host else {
        return false;
    };
    let lower = raw.to_ascii_lowercase();
    let expected_ip = format!("127.0.0.1:{bound_port}");
    let expected_localhost = format!("localhost:{bound_port}");
    lower == expected_ip
        || lower == expected_localhost
        || (bound_port == 80 && (lower == "127.0.0.1" || lower == "localhost"))
}

enum HeadRead {
    Complete(String),
    TooLarge,
    Incomplete,
    TimedOut,
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|pos| pos + 4)
        .or_else(|| buf.windows(2).position(|w| w == b"\n\n").map(|pos| pos + 2))
}

fn read_request_head(stream: &mut TcpStream, deadline: Instant) -> HeadRead {
    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0_u8; 1024];
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return HeadRead::TimedOut;
        };
        if remaining.is_zero() || stream.set_read_timeout(Some(remaining)).is_err() {
            return HeadRead::TimedOut;
        }
        let room = MAX_REQUEST_HEAD_BYTES.saturating_sub(buf.len());
        if room == 0 {
            return HeadRead::TooLarge;
        }
        let to_read = chunk.len().min(room);
        match stream.read(&mut chunk[..to_read]) {
            Ok(0) => return HeadRead::Incomplete,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(end) = find_header_end(&buf) {
                    return match String::from_utf8(buf[..end].to_vec()) {
                        Ok(head) => HeadRead::Complete(head),
                        Err(_) => HeadRead::Incomplete,
                    };
                }
                if buf.len() >= MAX_REQUEST_HEAD_BYTES {
                    return HeadRead::TooLarge;
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return HeadRead::TimedOut;
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return HeadRead::Incomplete,
        }
    }
}

/// Bind a loopback-only HTTP viewer (`127.0.0.1:<port>`).
pub(crate) fn bind_loopback(port: u16) -> Result<(TcpListener, SocketAddr)> {
    let listener = TcpListener::bind(("127.0.0.1", port))
        .with_context(|| format!("bind loopback viewer on 127.0.0.1:{port}"))?;
    let addr = listener.local_addr().context("read bound viewer address")?;
    Ok((listener, addr))
}

fn write_response_with_deadline(stream: &mut TcpStream, bytes: &[u8], deadline: Instant) -> bool {
    let mut offset = 0;
    while offset < bytes.len() {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        if remaining.is_zero() || stream.set_write_timeout(Some(remaining)).is_err() {
            return false;
        }
        match stream.write(&bytes[offset..]) {
            Ok(0) => return false,
            Ok(n) => offset += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
        return false;
    };
    if remaining.is_zero() || stream.set_write_timeout(Some(remaining)).is_err() {
        return false;
    }
    stream.flush().is_ok()
}

pub(crate) fn serve_one_connection(mut stream: TcpStream, html: &str, bound_port: u16) {
    let deadline = Instant::now() + CONNECTION_DEADLINE;
    let response = match read_request_head(&mut stream, deadline) {
        HeadRead::Complete(head) => route_http_request(&head, html, bound_port),
        HeadRead::TooLarge => {
            HttpResponse::text("431 Request Header Fields Too Large", "headers too large\n")
        }
        HeadRead::TimedOut => HttpResponse::text("408 Request Timeout", "request timeout\n"),
        HeadRead::Incomplete => HttpResponse::text("400 Bad Request", "incomplete request\n"),
    };
    let bytes = response.into_bytes();
    if !write_response_with_deadline(&mut stream, &bytes, deadline) {
        return;
    }
    // Half-close the write side and drain a bounded amount of queued input within
    // the remaining connection deadline so closing after an early 431/400 response
    // does not trigger TCP RST before the client reads the status line.
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
        return;
    };
    let drain_timeout = remaining.min(Duration::from_millis(50));
    if drain_timeout.is_zero() || stream.set_read_timeout(Some(drain_timeout)).is_err() {
        return;
    }
    let mut drain = [0_u8; 1024];
    for _ in 0..8 {
        if deadline.checked_duration_since(Instant::now()).is_none() {
            break;
        }
        match stream.read(&mut drain) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

/// Serve `html` strictly on `127.0.0.1:<port>`, printing the URL to `out`.
pub fn serve_loopback(html: &str, port: u16, out: &mut impl Write) -> Result<()> {
    let (listener, addr) = bind_loopback(port)?;
    writeln!(out, "http://{addr}/")?;
    out.flush().context("flush viewer URL")?;
    loop {
        match listener.accept() {
            Ok((stream, _)) => serve_one_connection(stream, html, addr.port()),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err).context("accept loopback viewer connection"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::diff::{diff_traces, DiffOptions};
    use crate::model::{Child, FoldedGroup, Mark, MarkLevel, SpanNode, TraceRecord};

    fn sample_trace(name: &str, with_error: bool) -> TraceRecord {
        let mut child = SpanNode {
            name: "render".into(),
            target: "app::render".into(),
            at: Some("src/render.rs:12".into()),
            dur_us: 8_200,
            fields: BTreeMap::from([("note".into(), "</script><img onerror=alert(1)>".into())]),
            marks: Vec::new(),
            children: Vec::new(),
        };
        if with_error {
            child.marks.push(Mark {
                level: MarkLevel::Error,
                at: "src/render.rs:24".into(),
                target: "app::render".into(),
                message: None,
            });
        }
        TraceRecord::new(SpanNode {
            name: name.into(),
            target: "app".into(),
            at: Some("src/main.rs:8".into()),
            dur_us: 10_000,
            fields: BTreeMap::new(),
            marks: Vec::new(),
            children: vec![
                Child::Folded(FoldedGroup {
                    name: "db_query".into(),
                    target: "app::db".into(),
                    count: 5,
                    total_us: 1_100,
                    max_us: 300,
                    errors: 0,
                }),
                Child::Span(child),
            ],
        })
    }

    #[test]
    fn renders_single_and_diff_html_without_script_breakout_or_placeholder_injection() {
        let before = vec![sample_trace("handle_request", true)];
        let after = vec![sample_trace("handle_request", false)];
        let single = render_trace_html(&before, "bad <title> __SPANSHOT_DATA__").unwrap();
        assert!(single.contains("<title>bad &lt;title&gt; __SPANSHOT_DATA__</title>"));
        assert!(!single.contains("</script><img"));
        assert!(single.contains("\\u003c/script\\u003e\\u003cimg"));

        let diff = diff_traces(&before, &after, DiffOptions::default());
        let html = render_diff_html(&before, &after, &diff, "before vs after").unwrap();
        assert!(html.contains(r#""mode":"diff""#));
        assert!(html.contains("handle_request"));
        assert!(!html.contains("</script><img"));
        assert!(html.contains(r#"["handle_request","render"]"#));
    }

    #[test]
    fn resolved_diff_paths_disambiguate_literal_separator_in_span_names() {
        let literal_unchanged = TraceRecord::new(SpanNode {
            name: "a > b".into(),
            target: "t".into(),
            at: None,
            dur_us: 100,
            fields: BTreeMap::new(),
            marks: Vec::new(),
            children: Vec::new(),
        });
        let make_nested = |with_error: bool| {
            TraceRecord::new(SpanNode {
                name: "a".into(),
                target: "t".into(),
                at: None,
                dur_us: 100,
                fields: BTreeMap::new(),
                marks: Vec::new(),
                children: vec![Child::Span(SpanNode {
                    name: "b".into(),
                    target: "t".into(),
                    at: None,
                    dur_us: 50,
                    fields: BTreeMap::new(),
                    marks: with_error
                        .then(|| Mark {
                            level: MarkLevel::Error,
                            at: "src/x.rs:1".into(),
                            target: "t".into(),
                            message: None,
                        })
                        .into_iter()
                        .collect(),
                    children: Vec::new(),
                })],
            })
        };
        let before = vec![literal_unchanged.clone(), make_nested(true)];
        let after = vec![literal_unchanged, make_nested(false)];
        let diff = diff_traces(&before, &after, DiffOptions::default());
        let resolved = resolve_diff_paths(&before, &after, &diff);
        assert_eq!(resolved.change_segments.len(), 1);
        assert_eq!(
            resolved.change_segments[0],
            Some(vec!["a".to_owned(), "b".to_owned()])
        );

        // Even when both colliding paths carry identical change stats, each change
        // resolves 1-to-1 to its own structured segment path.
        let make_literal = |with_error: bool| {
            TraceRecord::new(SpanNode {
                name: "a > b".into(),
                target: "t".into(),
                at: None,
                dur_us: 50,
                fields: BTreeMap::new(),
                marks: with_error
                    .then(|| Mark {
                        level: MarkLevel::Error,
                        at: "src/x.rs:1".into(),
                        target: "t".into(),
                        message: None,
                    })
                    .into_iter()
                    .collect(),
                children: Vec::new(),
            })
        };
        let both_before = vec![make_literal(true), make_nested(true)];
        let both_after = vec![make_literal(false), make_nested(false)];
        let both_diff = diff_traces(&both_before, &both_after, DiffOptions::default());
        let both_resolved = resolve_diff_paths(&both_before, &both_after, &both_diff);
        assert_eq!(
            both_resolved.change_segments,
            vec![
                Some(vec!["a".to_owned(), "b".to_owned()]),
                Some(vec!["a > b".to_owned()]),
            ]
        );

        // One-sided suppression: when `before` is empty and `after` has both
        // `a -> b` (where `b` is suppressed under added parent `a`) and literal
        // `a > b`, `Added("a > b")` must resolve to `["a > b"]`, never `["a", "b"]`.
        let added_only_after = vec![make_nested(false), make_literal(false)];
        let added_diff = diff_traces(&[], &added_only_after, DiffOptions::default());
        let added_resolved = resolve_diff_paths(&[], &added_only_after, &added_diff);
        assert_eq!(
            added_resolved.change_segments,
            vec![Some(vec!["a".to_owned()]), Some(vec!["a > b".to_owned()])]
        );
    }

    #[test]
    fn route_http_request_enforces_loopback_host_method_path_and_head_length() {
        let html = "<html>ok</html>";
        let ok = route_http_request("GET / HTTP/1.1\r\nHost: 127.0.0.1:4747\r\n\r\n", html, 4747);
        assert_eq!(ok.status, "200 OK");
        assert_eq!(ok.content_length, html.len());
        assert_eq!(ok.body, html);

        let head = route_http_request(
            "HEAD / HTTP/1.1\r\nHost: localhost:4747\r\n\r\n",
            html,
            4747,
        );
        assert_eq!(head.status, "200 OK");
        assert_eq!(head.content_length, html.len());
        assert!(head.body.is_empty());

        let dup_host = route_http_request(
            "GET / HTTP/1.1\r\nHost: evil.example:4747\r\nHost: 127.0.0.1:4747\r\n\r\n",
            html,
            4747,
        );
        assert_eq!(dup_host.status, "400 Bad Request");

        let rebind = route_http_request(
            "GET / HTTP/1.1\r\nHost: evil.example:4747\r\n\r\n",
            html,
            4747,
        );
        assert_eq!(rebind.status, "403 Forbidden");

        let post = route_http_request(
            "POST / HTTP/1.1\r\nHost: 127.0.0.1:4747\r\n\r\n",
            html,
            4747,
        );
        assert_eq!(post.status, "405 Method Not Allowed");

        let missing = route_http_request(
            "GET /secret HTTP/1.1\r\nHost: 127.0.0.1:4747\r\n\r\n",
            html,
            4747,
        );
        assert_eq!(missing.status, "404 Not Found");
    }

    #[test]
    fn loopback_server_serves_html_rejects_bad_host_and_oversized_headers() {
        let (listener, addr) = bind_loopback(0).unwrap();
        let port = addr.port();
        let html = "<!DOCTYPE html><html><body>spanshot-ok</body></html>";
        let server_html = html.to_owned();
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming().take(3).flatten() {
                serve_one_connection(stream, &server_html, port);
            }
        });

        let mut ok_conn = TcpStream::connect(addr).unwrap();
        write!(ok_conn, "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").unwrap();
        let mut ok_resp = String::new();
        ok_conn.read_to_string(&mut ok_resp).unwrap();
        assert!(ok_resp.starts_with("HTTP/1.1 200 OK\r\n"), "{ok_resp}");
        assert!(ok_resp.contains("Content-Security-Policy:"), "{ok_resp}");
        assert!(ok_resp.contains("spanshot-ok"), "{ok_resp}");

        let mut bad_conn = TcpStream::connect(addr).unwrap();
        write!(
            bad_conn,
            "GET / HTTP/1.1\r\nHost: attacker.test:{port}\r\n\r\n"
        )
        .unwrap();
        let mut bad_resp = String::new();
        bad_conn.read_to_string(&mut bad_resp).unwrap();
        assert!(
            bad_resp.starts_with("HTTP/1.1 403 Forbidden\r\n"),
            "{bad_resp}"
        );

        let mut huge_conn = TcpStream::connect(addr).unwrap();
        let huge = format!(
            "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Pad: {}\r\n\r\n",
            "a".repeat(MAX_REQUEST_HEAD_BYTES + 256)
        );
        let _ = huge_conn.write_all(huge.as_bytes());
        let _ = huge_conn.shutdown(std::net::Shutdown::Write);
        let mut huge_resp = String::new();
        huge_conn.read_to_string(&mut huge_resp).unwrap();
        assert!(
            huge_resp.starts_with("HTTP/1.1 431 Request Header Fields Too Large\r\n"),
            "{huge_resp}"
        );

        handle.join().unwrap();
    }

    #[test]
    fn write_html_file_replaces_loose_mode_and_refuses_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("report.html");
        std::fs::write(&out, "old").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        write_html_file(&out, "<html>ok</html>").unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "<html>ok</html>");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&out).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);

            let link = dir.path().join("link.html");
            std::os::unix::fs::symlink(&out, &link).unwrap();
            assert!(write_html_file(&link, "<html>bad</html>").is_err());
        }
    }
}

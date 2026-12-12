//! apitape — offline API replay proxy.
//!
//! Modes:
//! - `record`: forward to upstream, store request/response pairs in a JSON tape.
//! - `replay`: answer only from the tape, fully offline.
//! - `mimic`: replay on a tape hit, record on a miss.
//!
//! Secrets are scrubbed before anything is written to the tape by default:
//! Authorization/Cookie/API-key style headers, secret-looking query params,
//! and secret-looking JSON/form body fields become `<redacted>`.

use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const REDACTED: &str = "<redacted>";
const DEFAULT_PORT: u16 = 8787;
const DEFAULT_MAX_BODY: usize = 1_048_576; // 1 MiB
const MAX_TAPE_BYTES: u64 = 16 * 1_048_576;
const MAX_ENTRIES: usize = 10_000;
const MAX_HEADERS: usize = 64;
const MAX_HEADER_LINE: usize = 8_192;
const MAX_REQUEST_LINE: usize = 8_192;

const HELP: &str = "\
apitape — offline API replay proxy (secrets scrubbed by default)

USAGE:
  apitape record --upstream <URL> [--tape <FILE>] [--port <N>] [--host <ADDR>]
  apitape replay --tape <FILE> [--port <N>] [--host <ADDR>]
  apitape mimic  --upstream <URL> --tape <FILE> [--port <N>] [--host <ADDR>]

OPTIONS:
  --upstream <URL>     Upstream base URL, http:// or https:// (record/mimic)
  --tape <FILE>        Tape JSON file (default: tapes/api.json)
  --port <N>           Listen port (default: 8787)
  --host <ADDR>        Listen address (default: 127.0.0.1, localhost only)
  --max-body-bytes <N> Max request/response body size (default: 1048576)
  --no-scrub           Store secrets in the tape verbatim (dangerous!)
  -h, --help           Show this help
  -V, --version        Show version

Replay matching: method + path + sorted query + exact body (after scrubbing).
A miss returns 404 JSON naming the closest recorded requests.

Exit codes: 0 ok, 1 runtime error, 2 usage/config error.
";

// ---------- tape model ----------

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Tape {
    version: u32,
    entries: Vec<Entry>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Entry {
    request: RecordedRequest,
    response: RecordedResponse,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct RecordedRequest {
    method: String,
    path: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    query: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    headers: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    body: String,
    #[serde(default = "default_encoding", skip_serializing_if = "is_utf8_encoding")]
    body_encoding: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct RecordedResponse {
    status: u16,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    headers: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    body: String,
    #[serde(default = "default_encoding", skip_serializing_if = "is_utf8_encoding")]
    body_encoding: String,
}

fn default_encoding() -> String {
    "utf8".to_string()
}

fn is_utf8_encoding(s: &String) -> bool {
    s == "utf8"
}

impl Default for Tape {
    fn default() -> Self {
        Tape {
            version: 1,
            entries: Vec::new(),
        }
    }
}

// ---------- config ----------

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Record,
    Replay,
    Mimic,
}

#[derive(Clone)]
struct Config {
    mode: Mode,
    upstream: Option<String>,
    tape_path: PathBuf,
    host: String,
    port: u16,
    max_body: usize,
    scrub: bool,
}

fn usage_err(msg: &str) -> ! {
    eprintln!("apitape: {msg}\n\n{HELP}");
    std::process::exit(2);
}

fn parse_args(args: &[String]) -> Config {
    let mut iter = args.iter();
    let mode = match iter.next().map(String::as_str) {
        Some("record") => Mode::Record,
        Some("replay") => Mode::Replay,
        Some("mimic") => Mode::Mimic,
        Some("-h" | "--help") => {
            print!("{HELP}");
            std::process::exit(0);
        }
        Some("-V" | "--version") => {
            println!("apitape {VERSION}");
            std::process::exit(0);
        }
        _ => usage_err("expected subcommand: record, replay, or mimic"),
    };
    let mut cfg = Config {
        mode,
        upstream: None,
        tape_path: PathBuf::from("tapes/api.json"),
        host: "127.0.0.1".to_string(),
        port: DEFAULT_PORT,
        max_body: DEFAULT_MAX_BODY,
        scrub: true,
    };
    let rest: Vec<&String> = iter.collect();
    let mut i = 0;
    while i < rest.len() {
        let arg = rest[i].as_str();
        let (flag, inline_val) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_string())),
            _ => (arg, None),
        };
        let mut take = |cfg_flag: &str| -> String {
            if let Some(v) = &inline_val {
                return v.clone();
            }
            i += 1;
            match rest.get(i) {
                Some(v) => (*v).clone(),
                None => usage_err(&format!("{cfg_flag} needs a value")),
            }
        };
        match flag {
            "--upstream" => cfg.upstream = Some(take("--upstream")),
            "--tape" => cfg.tape_path = PathBuf::from(take("--tape")),
            "--host" => cfg.host = take("--host"),
            "--port" => {
                let v = take("--port");
                cfg.port = v
                    .parse()
                    .unwrap_or_else(|_| usage_err("--port must be 0-65535"));
            }
            "--max-body-bytes" => {
                let v = take("--max-body-bytes");
                cfg.max_body = v
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n > 0 && *n <= 64 * 1_048_576)
                    .unwrap_or_else(|| usage_err("--max-body-bytes must be 1..=67108864"));
            }
            "--no-scrub" => cfg.scrub = false,
            "-h" | "--help" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            other => usage_err(&format!("unknown argument: {}", sanitize(other))),
        }
        i += 1;
    }
    if mode != Mode::Replay && cfg.upstream.is_none() {
        usage_err("record/mimic need --upstream <URL>");
    }
    if let Some(up) = &cfg.upstream {
        if !(up.starts_with("http://") || up.starts_with("https://")) {
            usage_err("--upstream must start with http:// or https://");
        }
        if up.contains(|c: char| c.is_control() || c == ' ') {
            usage_err("--upstream contains invalid characters");
        }
    }
    // Tape path traversal guard: refuse `..` components outright so a tape
    // path copied from somewhere untrusted cannot escape the working tree.
    if cfg
        .tape_path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        usage_err("--tape must not contain `..` path components");
    }
    if !cfg.scrub {
        eprintln!(
            "apitape: WARNING --no-scrub is on: Authorization/Cookie/API keys \
             will be stored in the tape verbatim. Do not commit that tape."
        );
    }
    if cfg.host != "127.0.0.1" && cfg.host != "::1" && cfg.host != "localhost" {
        eprintln!(
            "apitape: WARNING binding to {} exposes the proxy beyond localhost.",
            cfg.host
        );
    }
    cfg
}

/// Strip control/ANSI characters before echoing untrusted input to a terminal.
fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .take(200)
        .collect()
}

// ---------- scrubbing ----------

fn is_secret_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    const EXACT: &[&str] = &[
        "authorization",
        "proxy-authorization",
        "cookie",
        "set-cookie",
        "x-api-key",
        "api-key",
        "apikey",
        "api_key",
        "x-auth-token",
        "access_token",
        "refresh_token",
        "token",
        "key",
        "secret",
        "password",
        "passwd",
        "pwd",
        "session",
        "x-session-id",
        "private-key",
        "client-secret",
        "client_secret",
    ];
    if EXACT.contains(&n.as_str()) {
        return true;
    }
    [
        "token", "secret", "password", "api-key", "apikey", "api_key", "auth",
    ]
    .iter()
    .any(|needle| n.contains(needle))
}

fn scrub_pairs(pairs: &[(String, String)], scrub: bool) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| {
            if scrub && is_secret_name(k) {
                (k.clone(), REDACTED.to_string())
            } else {
                (k.clone(), v.clone())
            }
        })
        .collect()
}

/// Scrub secret-looking fields inside a JSON or form-encoded body.
/// Returns the (possibly rewritten) body bytes.
fn scrub_body(body: &[u8], content_type: Option<&str>, scrub: bool) -> Vec<u8> {
    if !scrub || body.is_empty() {
        return body.to_vec();
    }
    let ct = content_type.unwrap_or("");
    if ct.contains("json") {
        if let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(body) {
            scrub_json(&mut value);
            if let Ok(out) = serde_json::to_vec(&value) {
                return out;
            }
        }
        return body.to_vec();
    }
    if ct.contains("application/x-www-form-urlencoded") {
        if let Ok(text) = std::str::from_utf8(body) {
            let pairs = parse_query(text);
            let scrubbed = scrub_pairs(&pairs, true);
            return build_query(&scrubbed).into_bytes();
        }
    }
    body.to_vec()
}

fn scrub_json(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if is_secret_name(k) {
                    *v = serde_json::Value::String(REDACTED.to_string());
                } else {
                    scrub_json(v);
                }
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(scrub_json),
        _ => {}
    }
}

// ---------- body encoding (utf8 or base64) ----------

fn encode_body(bytes: &[u8]) -> (String, String) {
    match std::str::from_utf8(bytes) {
        Ok(s) => (s.to_string(), "utf8".to_string()),
        Err(_) => (base64_encode(bytes), "base64".to_string()),
    }
}

fn decode_body(body: &str, encoding: &str) -> Result<Vec<u8>, String> {
    match encoding {
        "utf8" | "" => Ok(body.as_bytes().to_vec()),
        "base64" => base64_decode(body).ok_or_else(|| "invalid base64 body in tape".to_string()),
        other => Err(format!(
            "unknown body_encoding in tape: {}",
            sanitize(other)
        )),
    }
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut vals = Vec::with_capacity(s.len());
    for c in s.bytes() {
        if c == b'=' {
            break;
        }
        let v = B64.iter().position(|&x| x == c)? as u32;
        vals.push(v);
    }
    let mut out = Vec::with_capacity(vals.len() * 3 / 4);
    for chunk in vals.chunks(4) {
        if chunk.len() < 2 {
            return None;
        }
        let mut n: u32 = 0;
        for (i, v) in chunk.iter().enumerate() {
            n |= v << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

// ---------- query handling ----------

fn parse_query(q: &str) -> Vec<(String, String)> {
    if q.is_empty() {
        return Vec::new();
    }
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((k, v)) => (k.to_string(), v.to_string()),
            None => (pair.to_string(), String::new()),
        })
        .collect()
}

fn build_query(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| {
            if v.is_empty() {
                k.clone()
            } else {
                format!("{k}={v}")
            }
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn sorted_query(pairs: &[(String, String)]) -> Vec<(String, String)> {
    let mut v = pairs.to_vec();
    v.sort();
    v
}

// ---------- tape io ----------

fn load_tape(path: &Path) -> Result<Tape, String> {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Tape::default()),
        Err(e) => return Err(format!("cannot read tape {}: {e}", path.display())),
    };
    if meta.len() > MAX_TAPE_BYTES {
        return Err(format!(
            "tape {} is {} bytes, over the {MAX_TAPE_BYTES}-byte limit",
            path.display(),
            meta.len()
        ));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read tape {}: {e}", path.display()))?;
    if text.trim().is_empty() {
        return Ok(Tape::default());
    }
    let tape: Tape = serde_json::from_str(&text)
        .map_err(|e| format!("tape {} is not valid apitape JSON: {e}", path.display()))?;
    if tape.version != 1 {
        return Err(format!("unsupported tape version {}", tape.version));
    }
    if tape.entries.len() > MAX_ENTRIES {
        return Err(format!(
            "tape has {} entries, over the {MAX_ENTRIES} limit",
            tape.entries.len()
        ));
    }
    Ok(tape)
}

fn save_tape(path: &Path, tape: &Tape) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
    }
    let text = serde_json::to_string_pretty(tape).map_err(|e| e.to_string())? + "\n";
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("cannot replace {}: {e}", path.display()))
}

// ---------- matching ----------

struct Incoming {
    method: String,
    path: String,
    query: Vec<(String, String)>, // raw, as received
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Incoming {
    fn content_type(&self) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            .map(|(_, v)| v.as_str())
    }

    /// The scrubbed, matchable form of this request.
    fn recorded_form(&self, scrub: bool) -> RecordedRequest {
        let body = scrub_body(&self.body, self.content_type(), scrub);
        let (body_text, body_encoding) = encode_body(&body);
        RecordedRequest {
            method: self.method.clone(),
            path: self.path.clone(),
            query: sorted_query(&scrub_pairs(&self.query, scrub)),
            headers: scrub_pairs(&filter_headers(&self.headers), scrub),
            body: body_text,
            body_encoding,
        }
    }
}

fn request_matches(recorded: &RecordedRequest, candidate: &RecordedRequest) -> bool {
    recorded.method == candidate.method
        && recorded.path == candidate.path
        && recorded.query == candidate.query
        && recorded.body == candidate.body
        && recorded.body_encoding == candidate.body_encoding
}

fn find_entry<'a>(tape: &'a Tape, candidate: &RecordedRequest) -> Option<&'a Entry> {
    tape.entries
        .iter()
        .find(|e| request_matches(&e.request, candidate))
}

/// Closest recorded requests for a helpful 404: same path first, then same method.
fn closest(tape: &Tape, candidate: &RecordedRequest) -> Vec<String> {
    let mut scored: Vec<(u8, String)> = tape
        .entries
        .iter()
        .map(|e| {
            let score = if e.request.path == candidate.path {
                0
            } else if e.request.method == candidate.method {
                1
            } else {
                2
            };
            (score, format!("{} {}", e.request.method, e.request.path))
        })
        .collect();
    scored.sort();
    scored.dedup();
    scored.into_iter().take(5).map(|(_, s)| s).collect()
}

// ---------- http server ----------

const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "content-length",
    "host",
];

fn filter_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|(k, _)| !HOP_BY_HOP.contains(&k.to_ascii_lowercase().as_str()))
        .cloned()
        .collect()
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Payload Too Large",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {status} {}\r\n", reason(status));
    for (k, v) in filter_headers(headers) {
        // Header injection guard: never emit CR/LF from recorded values.
        if k.contains(['\r', '\n', ':']) || v.contains(['\r', '\n']) {
            continue;
        }
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str(&format!(
        "content-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    ));
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn write_json_error(stream: &mut TcpStream, status: u16, payload: serde_json::Value) {
    let body = serde_json::to_vec(&payload).unwrap_or_default();
    let _ = write_response(
        stream,
        status,
        &[("content-type".to_string(), "application/json".to_string())],
        &body,
    );
}

enum ReadOutcome {
    Request(Box<Incoming>),
    /// (status, message) to send back
    Reject(u16, String),
    Closed,
}

fn read_line_limited(reader: &mut impl BufRead, limit: usize) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        match chunk.iter().position(|&b| b == b'\n') {
            Some(pos) => {
                buf.extend_from_slice(&chunk[..=pos]);
                reader.consume(pos + 1);
                break;
            }
            None => {
                buf.extend_from_slice(chunk);
                let n = chunk.len();
                reader.consume(n);
                if buf.len() > limit {
                    break;
                }
            }
        }
    }
    if buf.len() > limit {
        return Ok(Some(String::new())); // signal: too long (empty sentinel checked by caller via len)
    }
    Ok(Some(
        String::from_utf8_lossy(&buf)
            .trim_end_matches(['\r', '\n'])
            .to_string(),
    ))
}

fn read_request(stream: &TcpStream, max_body: usize) -> ReadOutcome {
    let mut reader = BufReader::new(stream);
    let request_line = match read_line_limited(&mut reader, MAX_REQUEST_LINE) {
        Ok(Some(line)) if !line.is_empty() => line,
        Ok(Some(_)) => return ReadOutcome::Reject(400, "request line too long".into()),
        Ok(None) => return ReadOutcome::Closed,
        Err(_) => return ReadOutcome::Closed,
    };
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() != 3 || !parts[2].starts_with("HTTP/") {
        return ReadOutcome::Reject(400, "malformed request line".into());
    }
    let method = parts[0].to_ascii_uppercase();
    let target = parts[1];
    // Not an open proxy: absolute-form targets (http://other-host/...) are refused.
    if target.contains("://") {
        return ReadOutcome::Reject(
            403,
            "absolute-form request target refused: apitape only forwards to its configured upstream".into(),
        );
    }
    if !target.starts_with('/') {
        return ReadOutcome::Reject(400, "request target must be a path".into());
    }
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), parse_query(q)),
        None => (target.to_string(), Vec::new()),
    };

    let mut headers: Vec<(String, String)> = Vec::new();
    loop {
        match read_line_limited(&mut reader, MAX_HEADER_LINE) {
            Ok(Some(line)) if line.is_empty() => break,
            Ok(Some(line)) => {
                if headers.len() >= MAX_HEADERS {
                    return ReadOutcome::Reject(400, "too many headers".into());
                }
                match line.split_once(':') {
                    Some((k, v)) => {
                        let key = k.trim().to_ascii_lowercase();
                        if key.is_empty() || key.contains(|c: char| c.is_control() || c == ' ') {
                            return ReadOutcome::Reject(400, "malformed header name".into());
                        }
                        headers.push((key, v.trim().to_string()));
                    }
                    None => return ReadOutcome::Reject(400, "malformed header line".into()),
                }
            }
            Ok(None) => return ReadOutcome::Closed,
            Err(_) => return ReadOutcome::Closed,
        }
    }

    if headers
        .iter()
        .any(|(k, v)| k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked"))
    {
        return ReadOutcome::Reject(
            501,
            "chunked request bodies are not supported; send content-length".into(),
        );
    }
    let content_length: usize = match headers.iter().find(|(k, _)| k == "content-length") {
        Some((_, v)) => match v.parse() {
            Ok(n) => n,
            Err(_) => return ReadOutcome::Reject(400, "invalid content-length".into()),
        },
        None => 0,
    };
    if content_length > max_body {
        return ReadOutcome::Reject(
            413,
            format!("request body {content_length} bytes exceeds --max-body-bytes {max_body}"),
        );
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body).is_err() {
        return ReadOutcome::Closed;
    }
    ReadOutcome::Request(Box::new(Incoming {
        method,
        path,
        query,
        headers,
        body,
    }))
}

// ---------- upstream ----------

fn upstream_url(base: &str, req: &Incoming) -> String {
    let base = base.trim_end_matches('/');
    let mut url = format!("{base}{}", req.path);
    if !req.query.is_empty() {
        url.push('?');
        url.push_str(&build_query(&req.query));
    }
    url
}

type UpstreamResponse = (u16, Vec<(String, String)>, Vec<u8>);

fn fetch_upstream(
    agent: &ureq::Agent,
    cfg: &Config,
    req: &Incoming,
) -> Result<UpstreamResponse, String> {
    let base = cfg.upstream.as_deref().unwrap_or_default();
    let url = upstream_url(base, req);
    let mut builder = ureq::http::Request::builder()
        .method(req.method.as_str())
        .uri(&url);
    for (k, v) in filter_headers(&req.headers) {
        builder = builder.header(&k, &v);
    }
    let request = builder
        .body(&req.body[..])
        .map_err(|e| format!("invalid upstream request: {}", sanitize(&e.to_string())))?;
    let mut response = agent
        .run(request)
        .map_err(|e| format!("upstream request failed: {}", sanitize(&e.to_string())))?;

    let status = response.status().as_u16();
    let mut headers: Vec<(String, String)> = Vec::new();
    for (name, value) in response.headers() {
        if let Ok(v) = value.to_str() {
            headers.push((name.as_str().to_ascii_lowercase(), v.to_string()));
        }
    }
    let mut body = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take(cfg.max_body as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|e| format!("reading upstream body failed: {e}"))?;
    if body.len() > cfg.max_body {
        return Err(format!(
            "upstream response body exceeds --max-body-bytes {}",
            cfg.max_body
        ));
    }
    Ok((status, headers, body))
}

// ---------- request handling ----------

struct Shared {
    cfg: Config,
    tape: Mutex<Tape>,
    agent: ureq::Agent,
}

fn handle(stream: &mut TcpStream, shared: &Shared) {
    let cfg = &shared.cfg;
    let req = match read_request(stream, cfg.max_body) {
        ReadOutcome::Request(r) => *r,
        ReadOutcome::Reject(status, message) => {
            write_json_error(stream, status, serde_json::json!({"error": message}));
            return;
        }
        ReadOutcome::Closed => return,
    };
    let candidate = req.recorded_form(cfg.scrub);

    if cfg.mode != Mode::Record {
        let hit = {
            let tape = shared.tape.lock().unwrap();
            find_entry(&tape, &candidate).cloned()
        };
        if let Some(entry) = hit {
            match decode_body(&entry.response.body, &entry.response.body_encoding) {
                Ok(body) => {
                    let _ = write_response(
                        stream,
                        entry.response.status,
                        &entry.response.headers,
                        &body,
                    );
                    eprintln!(
                        "apitape: replay {} {} -> {}",
                        req.method,
                        sanitize(&req.path),
                        entry.response.status
                    );
                }
                Err(e) => write_json_error(stream, 500, serde_json::json!({"error": e})),
            }
            return;
        }
        if cfg.mode == Mode::Replay {
            let tape = shared.tape.lock().unwrap();
            write_json_error(
                stream,
                404,
                serde_json::json!({
                    "error": "no tape entry matches this request",
                    "request": format!("{} {}", req.method, req.path),
                    "closest": closest(&tape, &candidate),
                    "hint": "matching is method + path + sorted query + exact body (after scrubbing)"
                }),
            );
            eprintln!(
                "apitape: replay miss {} {}",
                req.method,
                sanitize(&req.path)
            );
            return;
        }
        // mimic: fall through to record
    }

    match fetch_upstream(&shared.agent, cfg, &req) {
        Ok((status, headers, body)) => {
            let resp_ct = headers
                .iter()
                .find(|(k, _)| k == "content-type")
                .map(|(_, v)| v.clone());
            let stored_body = scrub_body(&body, resp_ct.as_deref(), cfg.scrub);
            let (body_text, body_encoding) = encode_body(&stored_body);
            let entry = Entry {
                request: candidate.clone(),
                response: RecordedResponse {
                    status,
                    headers: scrub_pairs(&filter_headers(&headers), cfg.scrub),
                    body: body_text,
                    body_encoding,
                },
            };
            {
                let mut tape = shared.tape.lock().unwrap();
                if let Some(existing) = tape
                    .entries
                    .iter_mut()
                    .find(|e| request_matches(&e.request, &candidate))
                {
                    *existing = entry;
                } else if tape.entries.len() < MAX_ENTRIES {
                    tape.entries.push(entry);
                } else {
                    eprintln!("apitape: tape entry limit {MAX_ENTRIES} reached, not recording");
                }
                if let Err(e) = save_tape(&cfg.tape_path, &tape) {
                    eprintln!("apitape: {e}");
                }
            }
            let _ = write_response(stream, status, &headers, &body);
            eprintln!(
                "apitape: record {} {} -> {status}",
                req.method,
                sanitize(&req.path)
            );
        }
        Err(e) => {
            write_json_error(stream, 502, serde_json::json!({"error": e}));
            eprintln!("apitape: {e}");
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let cfg = parse_args(&args);

    let tape = match load_tape(&cfg.tape_path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("apitape: {e}");
            std::process::exit(2);
        }
    };
    if cfg.mode == Mode::Replay && tape.entries.is_empty() {
        eprintln!(
            "apitape: warning: tape {} has no entries; every request will 404",
            cfg.tape_path.display()
        );
    }

    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .http_status_as_error(false)
        .max_redirects(0)
        .build()
        .into();

    let listener = match TcpListener::bind((cfg.host.as_str(), cfg.port)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("apitape: cannot bind {}:{}: {e}", cfg.host, cfg.port);
            std::process::exit(1);
        }
    };
    let mode_name = match cfg.mode {
        Mode::Record => "record",
        Mode::Replay => "replay",
        Mode::Mimic => "mimic",
    };
    eprintln!(
        "apitape {VERSION} {mode_name} listening on http://{}:{} tape={} entries={}{}",
        cfg.host,
        cfg.port,
        cfg.tape_path.display(),
        tape.entries.len(),
        cfg.upstream
            .as_ref()
            .map(|u| format!(" upstream={u}"))
            .unwrap_or_default()
    );

    let shared = Arc::new(Shared {
        cfg,
        tape: Mutex::new(tape),
        agent,
    });
    for stream in listener.incoming() {
        match stream {
            Ok(mut s) => {
                let shared = Arc::clone(&shared);
                std::thread::spawn(move || {
                    let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
                    handle(&mut s, &shared);
                });
            }
            Err(e) => eprintln!("apitape: accept failed: {e}"),
        }
    }
}

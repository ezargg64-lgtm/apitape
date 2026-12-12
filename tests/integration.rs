use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Dummy upstream: echoes a JSON body, sets a secret cookie.
fn spawn_upstream() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            std::thread::spawn(move || {
                let mut buf = [0u8; 16384];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let body = if req.contains("/echo") {
                    "{\"ok\":true,\"token\":\"upstream-secret-value\"}"
                } else {
                    "{\"hello\":\"world\"}"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nset-cookie: session=upstream-cookie-secret\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes());
            });
        }
    });
    port
}

struct Proxy {
    child: Child,
    port: u16,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_apitape(args: &[&str], cwd: &PathBuf) -> Proxy {
    let port = free_port();
    let port_s = port.to_string();
    let mut full: Vec<&str> = args.to_vec();
    full.extend(["--port", &port_s]);
    let child = Command::new(env!("CARGO_BIN_EXE_apitape"))
        .args(&full)
        .current_dir(cwd)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn apitape");
    // Wait until it accepts connections.
    for _ in 0..100 {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return Proxy { child, port };
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut child = child;
    let _ = child.kill();
    let _ = child.wait();
    panic!("apitape did not start on {port}");
}

fn raw_request(port: u16, request: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.write_all(request.as_bytes()).unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    out
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("apitape-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn record_scrubs_secrets_then_replay_offline() {
    let dir = temp_dir("record-replay");
    let upstream = spawn_upstream();
    let upstream_url = format!("http://127.0.0.1:{upstream}");
    let tape = "tapes/api.json";

    {
        let proxy = spawn_apitape(
            &["record", "--upstream", &upstream_url, "--tape", tape],
            &dir,
        );
        let resp = raw_request(
            proxy.port,
            "GET /echo?b=2&api_key=SUPERSECRETKEY&a=1 HTTP/1.1\r\nhost: x\r\nauthorization: Bearer SUPERSECRETTOKEN\r\ncookie: session=SUPERSECRETCOOKIE\r\n\r\n",
        );
        assert!(resp.contains("200"), "record resp: {resp}");
        assert!(resp.contains("\"ok\":true"), "record resp: {resp}");
        // POST with secret JSON field
        let body = "{\"name\":\"ezar\",\"password\":\"SUPERSECRETPASS\"}";
        let resp = raw_request(
            proxy.port,
            &format!(
                "POST /login HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                body.len(),
                body
            ),
        );
        assert!(resp.contains("200"), "post resp: {resp}");
    } // proxy killed

    let tape_text = std::fs::read_to_string(dir.join(tape)).unwrap();
    for secret in [
        "SUPERSECRETKEY",
        "SUPERSECRETTOKEN",
        "SUPERSECRETCOOKIE",
        "SUPERSECRETPASS",
        "upstream-cookie-secret",
        "upstream-secret-value",
    ] {
        assert!(
            !tape_text.contains(secret),
            "tape leaked {secret}:\n{tape_text}"
        );
    }
    assert!(tape_text.contains("<redacted>"));

    // Replay with NO upstream running for this proxy (offline).
    let proxy = spawn_apitape(&["replay", "--tape", tape], &dir);
    // Query order differs and secret value differs: still matches after scrub+sort.
    let resp = raw_request(
        proxy.port,
        "GET /echo?a=1&api_key=DIFFERENTKEY&b=2 HTTP/1.1\r\nhost: x\r\nauthorization: Bearer OTHER\r\n\r\n",
    );
    assert!(resp.contains("200"), "replay resp: {resp}");
    assert!(resp.contains("\"ok\":true"), "replay resp: {resp}");
    assert!(
        resp.contains("<redacted>"),
        "replayed body is scrubbed: {resp}"
    );

    // Body mismatch -> clear 404 with closest entries.
    let body = "{\"name\":\"ezar\",\"password\":\"whatever\",\"extra\":1}";
    let resp = raw_request(
        proxy.port,
        &format!(
            "POST /login HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
            body.len(),
            body
        ),
    );
    assert!(resp.contains("404"), "mismatch resp: {resp}");
    assert!(resp.contains("closest"), "mismatch resp: {resp}");
    assert!(resp.contains("POST /login"), "mismatch resp: {resp}");

    // Unknown path -> 404 JSON, not a hang or empty reply.
    let resp = raw_request(proxy.port, "GET /nope HTTP/1.1\r\nhost: x\r\n\r\n");
    assert!(resp.contains("404"), "unknown resp: {resp}");
}

#[test]
fn refuses_open_proxy_and_oversized_body() {
    let dir = temp_dir("guards");
    let upstream = spawn_upstream();
    let upstream_url = format!("http://127.0.0.1:{upstream}");
    let proxy = spawn_apitape(
        &[
            "record",
            "--upstream",
            &upstream_url,
            "--tape",
            "t.json",
            "--max-body-bytes",
            "64",
        ],
        &dir,
    );
    // Absolute-form target to another host must be refused.
    let resp = raw_request(
        proxy.port,
        "GET http://evil.example/steal HTTP/1.1\r\nhost: evil.example\r\n\r\n",
    );
    assert!(resp.contains("403"), "open proxy resp: {resp}");

    // Oversized body -> 413.
    let body = "x".repeat(100);
    let resp = raw_request(
        proxy.port,
        &format!(
            "POST /big HTTP/1.1\r\nhost: x\r\ncontent-length: {}\r\n\r\n{}",
            body.len(),
            body
        ),
    );
    assert!(resp.contains("413"), "oversized resp: {resp}");

    // Header injection attempt in a value cannot split the response:
    // a recorded response header with CRLF is dropped on replay (unit-level
    // behavior covered by write_response filter; here just ensure no crash).
    let resp = raw_request(proxy.port, "GET / HTTP/1.1\r\nhost: x\r\nx-test: a\r\n\r\n");
    assert!(resp.contains("200"), "normal resp: {resp}");
}

#[test]
fn mimic_records_on_miss_then_replays() {
    let dir = temp_dir("mimic");
    let upstream = spawn_upstream();
    let upstream_url = format!("http://127.0.0.1:{upstream}");
    let proxy = spawn_apitape(
        &["mimic", "--upstream", &upstream_url, "--tape", "t.json"],
        &dir,
    );
    let first = raw_request(proxy.port, "GET /hello HTTP/1.1\r\nhost: x\r\n\r\n");
    assert!(first.contains("\"hello\":\"world\""), "{first}");
    let second = raw_request(proxy.port, "GET /hello HTTP/1.1\r\nhost: x\r\n\r\n");
    assert!(second.contains("\"hello\":\"world\""), "{second}");
    let tape_text = std::fs::read_to_string(dir.join("t.json")).unwrap();
    assert_eq!(
        tape_text.matches("\"path\": \"/hello\"").count(),
        1,
        "one entry: {tape_text}"
    );
}

#[test]
fn cli_rejects_traversal_and_broken_tape() {
    let dir = temp_dir("cli");
    let bin = env!("CARGO_BIN_EXE_apitape");

    let out = Command::new(bin)
        .args(["replay", "--tape", "../escape.json"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "traversal: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    std::fs::write(dir.join("broken.json"), "{not json").unwrap();
    let out = Command::new(bin)
        .args(["replay", "--tape", "broken.json"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "broken tape: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out = Command::new(bin).args(["--help"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).contains("record"));

    let out = Command::new(bin)
        .args(["record"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "record without upstream must fail"
    );
}

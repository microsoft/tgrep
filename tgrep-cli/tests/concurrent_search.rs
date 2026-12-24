//! Integration tests for concurrent search requests to the tgrep server.
//!
//! Starts a `tgrep serve` instance and fires multiple parallel search requests
//! over TCP to verify the server handles concurrency correctly.

pub mod rpc;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

/// Create a temp directory with enough files to make concurrent searches meaningful.
fn setup_fixture() -> TempDir {
    let dir = TempDir::new().unwrap();
    let sub = dir.path().join("src");
    fs::create_dir_all(&sub).unwrap();

    // Create a variety of source files
    for i in 0..20 {
        let content = format!(
            "fn function_{i}() {{\n    let value = {i};\n    println!(\"result: {{}}\", value);\n}}\n\n\
             pub struct Widget{i} {{\n    name: String,\n    count: u32,\n}}\n\n\
             impl Widget{i} {{\n    pub fn new() -> Self {{\n        Widget{i} {{ name: String::new(), count: 0 }}\n    }}\n}}\n"
        );
        fs::write(sub.join(format!("mod_{i}.rs")), content).unwrap();
    }

    // A few files with unique content for targeted searches
    fs::write(
        sub.join("unique_alpha.rs"),
        "fn alpha_handler() {\n    let alpha_value = 42;\n    process_alpha(alpha_value);\n}\n",
    )
    .unwrap();

    fs::write(
        sub.join("unique_beta.rs"),
        "fn beta_handler() {\n    let beta_value = 99;\n    process_beta(beta_value);\n}\n",
    )
    .unwrap();

    dir
}

/// Returns the path to the tgrep binary, located by Cargo.
fn tgrep_bin() -> std::path::PathBuf {
    assert_cmd::cargo::cargo_bin("tgrep")
}

struct ServerGuard {
    child: Child,
    endpoint: rpc::Endpoint,
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Starts a tgrep server and waits until it's ready to accept connections.
fn start_server(root: &Path) -> ServerGuard {
    let index_dir = root.join(".tgrep_test_index");
    fs::create_dir_all(&index_dir).unwrap();

    let child = Command::new(tgrep_bin())
        .args([
            "serve",
            "--no-watch",
            "--index-path",
            index_dir.to_str().unwrap(),
            root.to_str().unwrap(),
        ])
        .stderr(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("failed to start tgrep serve");

    let (_, endpoint) = rpc::wait_for_server(&index_dir);

    // Wait for indexing to complete by polling status
    let start = Instant::now();
    loop {
        if start.elapsed() > Duration::from_secs(60) {
            // Proceed anyway; tests may still pass with partial index
            break;
        }
        if let Ok(resp) =
            rpc::send_request(endpoint, r#"{"jsonrpc":"2.0","method":"status","id":0}"#)
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&resp)
        {
            let indexing = v
                .pointer("/result/indexing")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            if !indexing {
                break;
            }
        }
        thread::sleep(Duration::from_millis(200));
    }

    ServerGuard { child, endpoint }
}

/// Build a search JSON-RPC request.
fn search_request(id: u64, pattern: &str) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": "search",
        "id": id,
        "params": { "pattern": pattern }
    })
    .to_string()
}

fn search_request_with_opts(id: u64, pattern: &str, opts: serde_json::Value) -> String {
    let mut params = opts;
    params.as_object_mut().unwrap().insert(
        "pattern".to_string(),
        serde_json::Value::String(pattern.to_string()),
    );
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": "search",
        "id": id,
        "params": params
    })
    .to_string()
}

#[test]
fn every_request_requires_the_current_private_credential() {
    use serde_json::{Value, json};
    use tgrep_core::managed::read_private_control_file;

    let dir = setup_fixture();
    let root = dir.path().join("src");
    let marker = root.join(".tgrep_test_index").join("serve.json");
    let first = start_server(&root);
    let old = read_private_control_file(&marker).unwrap();
    drop(first);
    let server = start_server(&root);
    let info = read_private_control_file(&marker).unwrap();
    assert!(info["authorization"] != old["authorization"]);
    assert!(info["authorization"] != info["instance"]);
    let endpoint = server.endpoint;
    let denied = json!({
        "jsonrpc": "2.0", "id": null,
        "error": {"code": -32000, "message": "Unauthorized"}
    });
    for method in ["search", "files", "status", "reload"] {
        for auth in [
            None,
            Some(&info["instance"]),
            Some(&old["authorization"]),
            Some(&Value::Null),
        ] {
            let mut stream = TcpStream::connect(("127.0.0.1", endpoint.port)).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = json!({
                "jsonrpc": "2.0", "id": 42, "method": method,
                "params": {"pattern": "alpha_handler", "stream": true}
            });
            if let Some(auth) = auth {
                request["authorization"] = auth.clone();
            }
            writeln!(stream, "{request}").unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), denied);
            assert_eq!(reader.read_line(&mut line).unwrap(), 0);
        }
    }

    let mut stream = TcpStream::connect(("127.0.0.1", endpoint.port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let status = json!({"jsonrpc": "2.0", "id": 1, "method": "status"});
    endpoint.write(&mut stream, status.clone()).unwrap();
    writeln!(stream, "{status}").unwrap();
    let mut lines = BufReader::new(stream).lines();
    let first = lines.next().unwrap().unwrap();
    assert!(!first.contains(info["authorization"].as_str().unwrap()));
    let reply: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(reply["instance"], info["instance"]);
    assert!(reply["result"]["num_files"].is_number());
    assert_eq!(
        serde_json::from_str::<Value>(&lines.next().unwrap().unwrap()).unwrap(),
        denied
    );
}

// ─── Concurrent search tests ─────────────────────────────────────────

#[test]
fn concurrent_identical_searches() {
    let dir = setup_fixture();
    let server = start_server(dir.path().join("src").as_path());
    let endpoint = server.endpoint;

    // Fire 10 identical search requests in parallel
    let handles: Vec<_> = (0..10)
        .map(|i| {
            thread::spawn(move || {
                let req = search_request(i, "function");
                let resp = rpc::send_request(endpoint, &req).expect("request failed");
                let v: serde_json::Value = serde_json::from_str(&resp).expect("invalid JSON");
                assert!(v.get("error").is_none(), "got error: {v}");
                let num_matches = v
                    .pointer("/result/num_matches")
                    .and_then(|n| n.as_u64())
                    .expect("missing num_matches");
                (i, num_matches)
            })
        })
        .collect();

    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();

    // All concurrent requests should return the same result count
    let first_count = results[0].1;
    assert!(first_count > 0, "expected matches for 'function'");
    for (id, count) in &results {
        assert_eq!(
            *count, first_count,
            "request {id} got {count} matches, expected {first_count}"
        );
    }
}

#[test]
fn concurrent_different_searches() {
    let dir = setup_fixture();
    let server = start_server(dir.path().join("src").as_path());
    let endpoint = server.endpoint;

    let patterns = vec![
        "function",
        "Widget",
        "String",
        "println",
        "pub struct",
        "impl",
        "new",
        "count",
        "value",
        "let",
    ];

    let patterns = Arc::new(patterns);

    // Fire different searches concurrently
    let handles: Vec<_> = (0..patterns.len())
        .map(|i| {
            let patterns = Arc::clone(&patterns);
            thread::spawn(move || {
                let req = search_request(i as u64, patterns[i]);
                let resp = rpc::send_request(endpoint, &req).expect("request failed");
                let v: serde_json::Value = serde_json::from_str(&resp).expect("invalid JSON");
                assert!(
                    v.get("error").is_none(),
                    "got error for '{}': {v}",
                    patterns[i]
                );
                let num_matches = v
                    .pointer("/result/num_matches")
                    .and_then(|n| n.as_u64())
                    .expect("missing num_matches");
                (patterns[i], num_matches)
            })
        })
        .collect();

    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();

    // Each pattern should have at least one match
    for (pattern, count) in &results {
        assert!(
            *count > 0,
            "expected matches for pattern '{pattern}', got 0"
        );
    }
}

#[test]
fn server_supports_negative_lookahead_fallback() {
    let dir = setup_fixture();
    let server = start_server(dir.path().join("src").as_path());

    let req = search_request(1, r"alpha_handler(?!\()");
    let resp = rpc::send_request(server.endpoint, &req).expect("request failed");
    let v: serde_json::Value = serde_json::from_str(&resp).expect("invalid JSON");
    assert!(v.get("error").is_none(), "got error: {v}");
    assert_eq!(
        v.pointer("/result/num_matches").and_then(|n| n.as_u64()),
        Some(0)
    );

    let req = search_request(2, r"alpha_handler(?!_missing)");
    let resp = rpc::send_request(server.endpoint, &req).expect("request failed");
    let v: serde_json::Value = serde_json::from_str(&resp).expect("invalid JSON");
    assert!(v.get("error").is_none(), "got error: {v}");
    assert!(
        v.pointer("/result/num_matches")
            .and_then(|n| n.as_u64())
            .is_some_and(|count| count > 0),
        "expected matches for lookahead fallback, got {v}"
    );
}

#[test]
fn concurrent_searches_with_different_options() {
    let dir = setup_fixture();
    let server = start_server(dir.path().join("src").as_path());
    let endpoint = server.endpoint;

    // Fire searches with varying options concurrently
    let handles: Vec<_> = vec![
        thread::spawn(move || {
            let req = search_request_with_opts(
                1,
                "widget",
                serde_json::json!({"case_insensitive": true}),
            );
            let resp = rpc::send_request(endpoint, &req).expect("request failed");
            let v: serde_json::Value = serde_json::from_str(&resp).expect("invalid JSON");
            assert!(
                v.get("error").is_none(),
                "case insensitive search failed: {v}"
            );
            let n = v
                .pointer("/result/num_matches")
                .and_then(|n| n.as_u64())
                .unwrap();
            assert!(
                n > 0,
                "case_insensitive search for 'widget' should match Widget"
            );
            ("case_insensitive", n)
        }),
        thread::spawn(move || {
            let req = search_request_with_opts(2, "fn", serde_json::json!({"files_only": true}));
            let resp = rpc::send_request(endpoint, &req).expect("request failed");
            let v: serde_json::Value = serde_json::from_str(&resp).expect("invalid JSON");
            assert!(v.get("error").is_none(), "files_only search failed: {v}");
            let n = v
                .pointer("/result/num_matches")
                .and_then(|n| n.as_u64())
                .unwrap();
            assert!(n > 0, "files_only search for 'fn' should find files");
            ("files_only", n)
        }),
        thread::spawn(move || {
            // max_count is per-file, so use max_count=1 to limit each file to 1 match
            let req = search_request_with_opts(3, "value", serde_json::json!({"max_count": 1}));
            let resp = rpc::send_request(endpoint, &req).expect("request failed");
            let v: serde_json::Value = serde_json::from_str(&resp).expect("invalid JSON");
            assert!(v.get("error").is_none(), "max_count search failed: {v}");
            let matches = v
                .pointer("/result/matches")
                .and_then(|m| m.as_array())
                .unwrap();
            // With max_count=1, each file should contribute at most 1 match
            let mut files_seen = std::collections::HashMap::new();
            for m in matches {
                let file = m.get("file").and_then(|f| f.as_str()).unwrap_or("");
                *files_seen.entry(file.to_string()).or_insert(0u64) += 1;
            }
            for (file, count) in &files_seen {
                assert!(
                    *count <= 1,
                    "file {file} has {count} matches with max_count=1"
                );
            }
            ("max_count", matches.len() as u64)
        }),
        thread::spawn(move || {
            let req =
                search_request_with_opts(4, "alpha_handler", serde_json::json!({"glob": ["*.rs"]}));
            let resp = rpc::send_request(endpoint, &req).expect("request failed");
            let v: serde_json::Value = serde_json::from_str(&resp).expect("invalid JSON");
            assert!(v.get("error").is_none(), "glob search failed: {v}");
            let n = v
                .pointer("/result/num_matches")
                .and_then(|n| n.as_u64())
                .unwrap();
            assert!(n > 0, "glob search for 'alpha_handler' should find matches");
            ("glob_filter", n)
        }),
        thread::spawn(move || {
            let req =
                search_request_with_opts(5, "String", serde_json::json!({"fixed_string": true}));
            let resp = rpc::send_request(endpoint, &req).expect("request failed");
            let v: serde_json::Value = serde_json::from_str(&resp).expect("invalid JSON");
            assert!(v.get("error").is_none(), "fixed_string search failed: {v}");
            let n = v
                .pointer("/result/num_matches")
                .and_then(|n| n.as_u64())
                .unwrap();
            assert!(
                n > 0,
                "fixed_string search for 'String' should find matches"
            );
            ("fixed_string", n)
        }),
    ];

    for h in handles {
        h.join().unwrap();
    }
}

#[test]
fn concurrent_high_volume_searches() {
    let dir = setup_fixture();
    let server = start_server(dir.path().join("src").as_path());
    let endpoint = server.endpoint;

    // Stress test: 50 concurrent requests
    let num_requests = 50;
    let handles: Vec<_> = (0..num_requests)
        .map(|i| {
            thread::spawn(move || {
                let pattern = match i % 5 {
                    0 => "fn",
                    1 => "struct",
                    2 => "impl",
                    3 => "pub",
                    _ => "let",
                };
                let req = search_request(i, pattern);
                let resp = rpc::send_request(endpoint, &req).expect("request failed");
                let v: serde_json::Value = serde_json::from_str(&resp).expect("invalid JSON");
                assert!(
                    v.get("error").is_none(),
                    "request {i} (pattern={pattern}) got error: {v}"
                );
                let num_matches = v
                    .pointer("/result/num_matches")
                    .and_then(|n| n.as_u64())
                    .expect("missing num_matches");
                assert!(
                    num_matches > 0,
                    "request {i} (pattern={pattern}) got 0 matches"
                );
                num_matches
            })
        })
        .collect();

    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();

    // Verify all requests completed successfully (they did if we got here)
    assert_eq!(results.len(), num_requests as usize);
}

#[test]
fn concurrent_searches_on_single_connection() {
    let dir = setup_fixture();
    let server = start_server(dir.path().join("src").as_path());
    let endpoint = server.endpoint;

    // Multiple threads sharing separate connections but also test pipelining
    // on a single connection: send multiple requests before reading responses
    let mut stream = TcpStream::connect(("127.0.0.1", endpoint.port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();

    let patterns = ["fn", "struct", "impl", "pub", "let"];

    // Send all requests
    for (i, pattern) in patterns.iter().enumerate() {
        let req = search_request(i as u64, pattern);
        endpoint
            .write(&mut stream, serde_json::from_str(&req).unwrap())
            .unwrap();
    }
    stream.flush().unwrap();

    // Read all responses
    let mut reader = BufReader::new(stream);
    for (i, pattern) in patterns.iter().enumerate() {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let v: serde_json::Value = serde_json::from_str(&line).expect("invalid JSON response");
        assert!(
            v.get("error").is_none(),
            "pipelined request {i} (pattern={pattern}) got error: {v}"
        );
        let num_matches = v
            .pointer("/result/num_matches")
            .and_then(|n| n.as_u64())
            .expect("missing num_matches");
        assert!(
            num_matches > 0,
            "pipelined request {i} (pattern={pattern}) got 0 matches"
        );
    }
}

#[test]
fn concurrent_search_and_status_requests() {
    let dir = setup_fixture();
    let server = start_server(dir.path().join("src").as_path());
    let endpoint = server.endpoint;

    // Mix search and status requests concurrently
    let handles: Vec<_> = (0..20)
        .map(|i| {
            thread::spawn(move || {
                if i % 3 == 0 {
                    // Status request
                    let req = r#"{"jsonrpc":"2.0","method":"status","id":100}"#;
                    let resp = rpc::send_request(endpoint, req).expect("status request failed");
                    let v: serde_json::Value = serde_json::from_str(&resp).expect("invalid JSON");
                    assert!(v.get("error").is_none(), "status request failed: {v}");
                    assert!(
                        v.pointer("/result/num_files").is_some(),
                        "status missing num_files"
                    );
                } else {
                    // Search request
                    let req = search_request(i, "fn");
                    let resp = rpc::send_request(endpoint, &req).expect("search request failed");
                    let v: serde_json::Value = serde_json::from_str(&resp).expect("invalid JSON");
                    assert!(v.get("error").is_none(), "search request {i} failed: {v}");
                }
            })
        })
        .collect();

    for h in handles {
        h.join().unwrap();
    }
}

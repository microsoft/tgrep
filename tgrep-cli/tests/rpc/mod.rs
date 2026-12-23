//! Direct clients for ordinary `serve` integration tests.
use serde_json::Value;
use std::io::{self, BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::{Duration, Instant};
use tgrep_core::managed;

pub fn publish_stub(index: &Path, listener: &std::net::TcpListener, instance: &str) {
    managed::publish_private_control_file(
        &index.join("serve.json"),
        &serde_json::json!({
            "pid": std::process::id(),
            "port": listener.local_addr().unwrap().port(),
            "instance": instance,
            "authorization": managed::Id::new().unwrap(),
        }),
    )
    .unwrap();
}

#[derive(Clone, Copy)]
pub struct Endpoint {
    pub port: u16,
    authorization: [u8; 32],
}

impl Endpoint {
    pub fn from_info(info: &Value) -> Self {
        Self {
            port: info["port"].as_u64().unwrap().try_into().unwrap(),
            authorization: info["authorization"]
                .as_str()
                .unwrap()
                .as_bytes()
                .try_into()
                .unwrap(),
        }
    }

    pub fn write(self, stream: &mut TcpStream, mut request: Value) -> io::Result<()> {
        request["authorization"] = std::str::from_utf8(&self.authorization).unwrap().into();
        writeln!(stream, "{request}")
    }
}

pub fn wait_for_server(index: &Path) -> (u32, Endpoint) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        assert!(Instant::now() < deadline, "tgrep serve did not start");
        if let Ok(info) = managed::read_private_control_file(&index.join("serve.json")) {
            let endpoint = Endpoint::from_info(&info);
            if TcpStream::connect(("127.0.0.1", endpoint.port)).is_ok() {
                return (info["pid"].as_u64().unwrap() as u32, endpoint);
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub fn send_request(endpoint: Endpoint, request: &str) -> io::Result<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", endpoint.port))?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    endpoint.write(&mut stream, serde_json::from_str(request)?)?;
    let mut response = String::new();
    BufReader::new(stream).read_line(&mut response)?;
    Ok(response)
}

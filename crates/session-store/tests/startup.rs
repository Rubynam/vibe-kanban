//! Runs the real `session-store-server` binary to check fatal startup paths
//! and that two boots get different `store_instance_id`s, unless a database
//! keeps it.

mod common;

use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

const BIN: &str = env!("CARGO_BIN_EXE_session-store-server");

fn example_config() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("session-store.example.toml")
}

/// `envs` come on top of valid auth variables.
fn command(envs: &[(&str, &str)]) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.env_clear()
        .env("RUST_LOG", "info")
        .env("SESSION_STORE_PUBLIC_URL", "http://localhost:8090")
        .env("SESSION_STORE_JWT_SECRET", "A".repeat(44))
        .envs(envs.iter().copied())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn run_to_exit(envs: &[(&str, &str)]) -> Output {
    let mut child = command(envs).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("process did not exit");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn logs(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn embedder_var_is_fatal() {
    let cfg = example_config();
    let out = run_to_exit(&[
        ("SESSION_STORE_CONFIG", cfg.to_str().unwrap()),
        ("SESSION_STORE_EMBEDDER_MODEL", "x"),
    ]);
    assert!(!out.status.success());
    assert!(logs(&out).contains("embedder_unsupported"));
}

#[test]
fn missing_config_var_is_fatal() {
    let out = run_to_exit(&[]);
    assert!(!out.status.success());
    assert!(logs(&out).contains("SESSION_STORE_CONFIG"));
    assert!(logs(&out).contains("invalid_config"));
}

#[test]
fn unreadable_config_file_is_fatal() {
    let out = run_to_exit(&[("SESSION_STORE_CONFIG", "/no/such/session-store.toml")]);
    assert!(!out.status.success());
    assert!(logs(&out).contains("/no/such/session-store.toml"));
    assert!(logs(&out).contains("invalid_config"));
}

#[test]
fn invalid_config_file_is_fatal() {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    writeln!(
        file,
        "[[orgs]]\nid = \"11111111-1111-4111-8111-111111111111\"\nname = \"a\"\n\
         [[orgs]]\nid = \"11111111-1111-4111-8111-111111111111\"\nname = \"b\""
    )
    .unwrap();
    let out = run_to_exit(&[("SESSION_STORE_CONFIG", file.path().to_str().unwrap())]);
    assert!(!out.status.success());
    assert!(logs(&out).contains("orgs[1]"));
    assert!(logs(&out).contains("invalid_config"));
}

#[test]
fn invalid_max_bytes_is_fatal() {
    let cfg = example_config();
    for raw in ["abc", "0"] {
        let out = run_to_exit(&[
            ("SESSION_STORE_CONFIG", cfg.to_str().unwrap()),
            ("SESSION_STORE_MAX_BYTES", raw),
        ]);
        assert!(!out.status.success(), "{raw}");
        assert!(logs(&out).contains("SESSION_STORE_MAX_BYTES"));
        assert!(logs(&out).contains("invalid_config"));
    }
}

/// CT-AG-06, and the other fatal auth settings.
#[test]
fn invalid_auth_vars_are_fatal() {
    let cfg = example_config();
    for (var, value) in [
        ("SESSION_STORE_AGENT_TOKEN_TTL_SECS", "901"),
        ("SESSION_STORE_JWT_SECRET", ""),
        ("SESSION_STORE_JWT_SECRET", "c2hvcnQtc2VjcmV0"),
        ("SESSION_STORE_PUBLIC_URL", ""),
        ("SESSION_STORE_PUBLIC_URL", "http://store.example.com"),
        ("SESSION_STORE_GITHUB_CLIENT_ID", "only-the-id"),
    ] {
        let out = run_to_exit(&[
            ("SESSION_STORE_CONFIG", cfg.to_str().unwrap()),
            (var, value),
        ]);
        assert!(!out.status.success(), "{var}={value}");
        let logs = logs(&out);
        assert!(
            logs.contains(var) && logs.contains("invalid_config"),
            "{logs}"
        );
        assert!(!logs.contains("c2hvcnQtc2VjcmV0"));
    }
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_addr() -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().to_string()
}

/// Boots the server and returns the `X-Store-Instance` header and the
/// `store_instance_id` from `/readyz`.
fn boot_and_read_instance(database_url: &str) -> (String, String) {
    let addr = free_addr();
    let cfg = example_config();
    let _server = Server(
        command(&[
            ("SESSION_STORE_CONFIG", cfg.to_str().unwrap()),
            ("SESSION_STORE_LISTEN_ADDR", &addr),
            ("SESSION_STORE_EMBEDDER_MODEL", ""),
            ("SESSION_STORE_DATABASE_URL", database_url),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap(),
    );

    let deadline = Instant::now() + Duration::from_secs(20);
    let raw = loop {
        if let Ok(mut stream) = TcpStream::connect(&addr) {
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            stream
                .write_all(b"GET /readyz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
                .unwrap();
            let mut buf = String::new();
            stream.read_to_string(&mut buf).unwrap();
            break buf;
        }
        assert!(Instant::now() < deadline, "server did not start");
        std::thread::sleep(Duration::from_millis(50));
    };

    assert!(raw.starts_with("HTTP/1.1 200"), "{raw}");
    let header = raw
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("x-store-instance: ")
                .map(|v| v.trim().to_string())
        })
        .expect("X-Store-Instance header");
    let body = raw.split("\r\n\r\n").nth(1).unwrap();
    let json: serde_json::Value = serde_json::from_str(body).unwrap();
    let id = json["store_instance_id"].as_str().unwrap().to_string();
    (header, id)
}

#[test]
fn two_boots_have_different_instance_ids() {
    let (header_a, id_a) = boot_and_read_instance("");
    let (header_b, id_b) = boot_and_read_instance("");
    assert_eq!(header_a, id_a);
    assert_eq!(header_b, id_b);
    assert_ne!(id_a, id_b);
}

#[tokio::test]
async fn a_database_keeps_the_instance_id() {
    let Some(url) = common::empty_database().await else {
        return;
    };
    let other = common::empty_database().await.unwrap();
    let (header, id) = boot_and_read_instance(&url);
    assert_eq!(header, id);
    assert_eq!(boot_and_read_instance(&url), (id.clone(), id.clone()));
    assert_ne!(boot_and_read_instance(&other).1, id);
}

/// It must not start over with an empty store in memory instead.
#[test]
fn an_unusable_database_is_fatal() {
    let cfg = example_config();
    let closed = format!("postgres://u:hunter2@{}/x", free_addr());
    for (url, code) in [
        (closed.as_str(), "database_unavailable"),
        ("mysql://u:hunter2@localhost/x", "invalid_config"),
    ] {
        let out = run_to_exit(&[
            ("SESSION_STORE_CONFIG", cfg.to_str().unwrap()),
            ("SESSION_STORE_DATABASE_URL", url),
            ("RUST_LOG", "trace"),
        ]);
        assert!(!out.status.success());
        let logs = logs(&out);
        assert!(logs.contains(code), "{logs}");
        assert!(!logs.contains("hunter2"), "{logs}");
    }
}

//! `tg serve`'s own faults, as the `tg` binary sends them (src/faults.rs): the address comes from
//! `TG_FAULTS_URL` alone, and no command but `serve` ever uses it. Hermetic: no TDLib client is
//! started, the socket is a stand-in, and the session's folder an empty one.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{Arc, Mutex};

use tempfile::TempDir;

/// A receiver that takes everything: its address, and the body of each request.
fn receiver() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1/faults", listener.local_addr().unwrap());
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let taken = bodies.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0; 4096];
            let body = loop {
                let n = stream.read(&mut chunk).unwrap();
                request.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&request);
                let whole = text.split_once("\r\n\r\n").filter(|(head, body)| {
                    let length = head.lines().find_map(|l| {
                        l.to_lowercase()
                            .strip_prefix("content-length: ")
                            .map(str::to_string)
                    });
                    length.is_some_and(|l| l.parse() == Ok(body.len()))
                });
                if whole.is_some() || n == 0 {
                    break whole.map_or(String::new(), |(_, body)| body.to_string());
                }
            };
            taken.lock().unwrap().push(body);
            let answer = r#"{"results":["filed"]}"#;
            write!(
                stream,
                "HTTP/1.1 202 Accepted\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                answer.len()
            )
            .unwrap();
        }
    });
    (url, bodies)
}

/// tg's data directory under `home`, holding fictional credentials and no session.
fn data_dir(home: &Path) -> PathBuf {
    let data = if cfg!(target_os = "macos") {
        home.join("Library/Application Support/tg")
    } else {
        home.join(".local/share/tg")
    };
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(
        data.join("credentials.json"),
        r#"{"api_id": 1, "api_hash": "fictional"}"#,
    )
    .unwrap();
    data
}

fn tg(home: &Path, socket: &Path, faults: Option<&str>, args: &[&str]) -> Output {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_tg"));
    command
        .args(args)
        .env("HOME", home)
        .env_remove("XDG_DATA_HOME")
        .env_remove("TG_SERVE_READ_SOCKET")
        .env_remove("TG_FAULTS_URL")
        .env("TG_SERVE_SOCKET", socket)
        .stdin(std::process::Stdio::null());
    if let Some(url) = faults {
        command.env("TG_FAULTS_URL", url);
    }
    command.output().unwrap()
}

#[test]
fn tg_serve_reports_what_ends_it_only_when_it_is_given_an_address() {
    let home = TempDir::new().unwrap();
    let data = data_dir(home.path());
    // Somebody else's file where the socket goes: tg serve refuses before TDLib starts.
    let socket = home.path().join("not-a-socket");
    std::fs::write(&socket, "somebody else's").unwrap();
    let (url, bodies) = receiver();

    let without = tg(home.path(), &socket, None, &["serve"]);
    assert!(!without.status.success());
    assert!(!data.join("faults").exists());
    assert!(bodies.lock().unwrap().is_empty());

    let with = tg(home.path(), &socket, Some(&url), &["serve"]);
    assert!(!with.status.success());
    assert_eq!(
        String::from_utf8_lossy(&with.stderr),
        String::from_utf8_lossy(&without.stderr),
        "the same lines either way"
    );
    let bodies = bodies.lock().unwrap();
    let [body] = bodies.as_slice() else {
        panic!("one report, not {bodies:?}");
    };
    let sent: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(sent["faults"][0]["site"], "socket.prepare");
    assert_eq!(sent["faults"][0]["app"], "tg");
    assert!(!body.contains("not-a-socket"), "{body}");
    assert_eq!(std::fs::read_dir(data.join("faults")).unwrap().count(), 0);
}

#[test]
fn no_other_command_ever_sends_a_fault() {
    let home = TempDir::new().unwrap();
    let data = data_dir(home.path());
    // What an earlier tg serve could not send is its to send, not theirs.
    let kept = data.join("faults/tdlib.sync--TimedOut.json");
    std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
    std::fs::write(&kept, "{}").unwrap();
    let (url, bodies) = receiver();

    // A server that hangs up on everybody: every command fails.
    let socket = home.path().join("tg.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || listener.incoming().for_each(drop));
    for args in [
        &["whoami"][..],
        &["chats"],
        &["messages", "--chat", "42"],
        &["user", "555000111"],
        &["stream"],
        &["auth"],
    ] {
        let out = tg(home.path(), &socket, Some(&url), args);
        assert!(!out.status.success(), "{args:?}: {out:?}");
    }
    assert!(bodies.lock().unwrap().is_empty());
    assert!(kept.exists());
}

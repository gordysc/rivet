//! Exercises the released command line through pipes and a real local socket.
#![cfg(target_os = "linux")]

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::time::timeout;

/// Writes exactly one request to the child.
async fn send(input: &mut ChildStdin, value: Value) {
    input.write_all(format!("{value}\n").as_bytes()).await.expect("the bridge accepts a request");
}

/// Any stdout noise before a frame fails the test.
async fn receive(output: &mut BufReader<ChildStdout>) -> Value {
    let mut line = String::new();
    output.read_line(&mut line).await.expect("the test stream returns a frame");
    serde_json::from_str(&line).expect("the test frame contains JSON")
}

/// Discovery works offline. A lost call fails once and the next call reaches the new listener.
#[tokio::test]
async fn bridge_survives_restart() {
    let exercise = async {
        let runtime = tempfile::tempdir().unwrap();
        fs::set_permissions(runtime.path(), Permissions::from_mode(0o700)).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_rivet"))
            .arg("mcp")
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        send(
            &mut input,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                "protocolVersion":"2099-01-01","capabilities":{},"clientInfo":{"name":"test","version":"1"}
            }}),
        )
        .await;
        assert_eq!(receive(&mut output).await["result"]["protocolVersion"], "2025-11-25");
        send(&mut input, json!({"jsonrpc":"2.0","method":"notifications/initialized"})).await;
        send(&mut input, json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
        assert!(receive(&mut output).await["result"]["tools"].as_array().is_some_and(|list| !list.is_empty()));
        let call = |id| json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"preferences.get"}});
        send(&mut input, call(3)).await;
        let offline = receive(&mut output).await;
        assert_eq!(offline["result"]["isError"], true);
        assert!(offline["result"]["content"][0]["text"].as_str().unwrap().contains("Preferences"));
        let folder = runtime.path().join("rivet");
        assert!(!folder.exists());
        fs::create_dir(&folder).unwrap();
        fs::set_permissions(&folder, Permissions::from_mode(0o700)).unwrap();
        let path = folder.join("mcp.sock");
        for id in [4, 5] {
            let listener = UnixListener::bind(&path).unwrap();
            fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
            send(&mut input, call(id)).await;
            let mut stream = BufReader::new(listener.accept().await.unwrap().0);
            let mut line = String::new();
            stream.read_line(&mut line).await.expect("the test stream returns a frame");
            let request: Value = serde_json::from_str(&line).expect("the test frame contains JSON");
            assert_eq!(request["params"]["name"], "preferences.get");
            if id == 5 {
                let reply = json!({
                    "jsonrpc":"2.0", "id":request["id"],
                    "result":{"isError":false,"content":[],"structuredContent":{"data":{"mcp":true}}}
                });
                stream.get_mut().write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            }
            drop(stream);
            drop(listener);
            fs::remove_file(&path).unwrap();
            let response = receive(&mut output).await;
            assert_eq!(response["id"], id);
            if id == 4 {
                assert_eq!(response["result"], offline["result"]);
            } else {
                assert_eq!(response["result"]["structuredContent"]["data"]["mcp"], true);
            }
        }
        drop(input);
        assert!(child.wait().await.unwrap().success());
    };
    timeout(Duration::from_secs(20), exercise).await.unwrap();
}

/// Without the app, the check says what to turn on and fails. A wrong option names the right ones.
#[tokio::test]
async fn check_explains_a_closed_app() {
    let runtime = tempfile::tempdir().unwrap();
    fs::set_permissions(runtime.path(), Permissions::from_mode(0o700)).unwrap();
    for (option, code, words) in [("--check", 1, "Allow local agents"), ("--chek", 2, "rivet mcp --check")] {
        let run = Command::new(env!("CARGO_BIN_EXE_rivet"))
            .args(["mcp", option])
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .output();
        let result = timeout(Duration::from_secs(20), run).await.unwrap().unwrap();
        let shown = if code == 1 { result.stdout } else { result.stderr };
        assert_eq!(result.status.code(), Some(code));
        assert!(String::from_utf8(shown).unwrap().contains(words), "{option}");
    }
}

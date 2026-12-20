//! Exercises the same standard streams as an agent without opening a window.

use std::{process::Stdio, time::Duration};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::time::timeout;

#[tokio::test]
async fn agents_can_discover_read_only_tools_before_the_console_starts() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rivet-diagnostics"))
        .arg("--mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    let requests = [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}
        }}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"samples","arguments":{"limit":51}}}),
    ];
    timeout(Duration::from_secs(10), async {
        for request in requests {
            input.write_all(format!("{request}\n").as_bytes()).await.unwrap();
            let Some(id) = request.get("id") else { continue };
            let line = output.next_line().await.unwrap().unwrap();
            let reply: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(&reply["id"], id);
            let result = &reply["result"];
            match id.as_u64().unwrap() {
                1 => assert_eq!(result["serverInfo"]["name"], "rivet-diagnostics"),
                2 => {
                    let tools = result["tools"].as_array().unwrap();
                    let mut names = Vec::new();
                    for tool in tools {
                        assert_eq!(tool["annotations"]["readOnlyHint"], true);
                        names.push(tool["name"].as_str().unwrap());
                    }
                    names.sort_unstable();
                    assert_eq!(
                        names,
                        [
                            "compare",
                            "events",
                            "frames",
                            "health",
                            "in_flight",
                            "incidents",
                            "methods",
                            "overview",
                            "samples",
                            "slowest",
                            "trace"
                        ]
                    );
                }
                _ => assert_eq!(result["isError"], true),
            }
        }
        drop(input);
        assert!(child.wait().await.unwrap().success());
    })
    .await
    .unwrap();
}

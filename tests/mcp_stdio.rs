use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn mcp_stdio_outputs_only_jsonrpc_frames_on_stdout() {
    let exe = env!("CARGO_BIN_EXE_gh-scout");
    let mut child = Command::new(exe)
        .arg("--mcp-stdio")
        .arg("--no-ai")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mcp stdio");

    let input = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        "this is not valid json",
        r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#,
    ]
    .join("\n")
        + "\n";

    {
        let mut stdin = child.stdin.take().expect("stdin");
        stdin.write_all(input.as_bytes()).expect("write stdin");
        stdin.flush().expect("flush stdin");
        // drop(stdin) 关闭标准输入，MCP 服务收到 EOF 应正常退出（退出码 0）。
    }

    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        match child.try_wait().expect("try_wait") {
            Some(status) => break status,
            None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            None => {
                let _ = child.kill();
                panic!("MCP stdio 进程在 stdin EOF 后未在预期时间内退出");
            }
        }
    };
    assert!(status.success(), "退出码非 0：{status}");

    let mut stdout = String::new();
    child
        .stdout
        .take()
        .expect("stdout")
        .read_to_string(&mut stdout)
        .expect("read stdout");
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .expect("stderr")
        .read_to_string(&mut stderr)
        .expect("read stderr");

    let lines: Vec<&str> = stdout.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(
        lines.len(),
        4,
        "应只有 4 条带 id 或解析错误的响应（通知不回复）。stdout={stdout}\nstderr={stderr}"
    );

    for line in &lines {
        let value: serde_json::Value =
            serde_json::from_str(line).expect("stdout 每一行都必须是合法 JSON（严禁日志混入）");
        assert_eq!(value["jsonrpc"], "2.0");
    }

    let parsed: Vec<serde_json::Value> = lines
        .iter()
        .map(|l| serde_json::from_str(l).expect("json"))
        .collect();

    assert_eq!(parsed[0]["id"], 1);
    assert_eq!(parsed[0]["result"]["serverInfo"]["name"], "gh-scout");

    assert_eq!(parsed[1]["id"], 2);
    let tools = parsed[1]["result"]["tools"]
        .as_array()
        .expect("tools array");
    let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    assert!(names.contains(&"search_repositories"));
    assert!(names.contains(&"weekly_trending"));

    assert_eq!(parsed[2]["error"]["code"], -32700);
    assert_eq!(parsed[3]["id"], 3);
    assert_eq!(parsed[3]["result"], serde_json::json!({}));
}

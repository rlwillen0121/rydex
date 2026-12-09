use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::thread;
use std::time::Duration;

use serde_json::json;

fn read_request(stream: &mut TcpStream) {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(stream);
    let mut length = 0;
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap();
        }
    }
    reader.read_exact(&mut vec![0; length]).unwrap();
}

#[test]
fn incomplete_stream_commits_no_tool_actions() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let responder = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        read_request(&mut stream);
        let arguments = json!({"path":"file.txt","old":"old","new":"new"}).to_string();
        let chunk = json!({
            "model":"fixture",
            "choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{
                "name":"edit_file","arguments":arguments,
            }}]},"finish_reason":"tool_calls"}]
        });
        let body = format!("data: {chunk}\n\n");
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ).unwrap();
    });

    let fixture = tempfile::tempdir().unwrap();
    let workspace = fixture.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let target = workspace.join("file.txt");
    let trace = fixture.path().join("run.jsonl");
    fs::write(&target, "old").unwrap();
    let run = Command::new(env!("CARGO_BIN_EXE_rydex"))
        .env_remove("HARNESS_API_KEY")
        .env_remove("RYDEX_API_KEY")
        .args([
            "--base-url",
            &endpoint,
            "--model",
            "fixture",
            "--seconds",
            "5",
            "--allow-edits",
        ])
        .arg("--workspace")
        .arg(workspace)
        .arg("--trace")
        .arg(&trace)
        .arg("Change the file")
        .output()
        .unwrap();
    responder.join().unwrap();
    assert!(!run.status.success());
    assert_eq!(fs::read_to_string(target).unwrap(), "old");
    let evidence = fs::read_to_string(trace).unwrap();
    assert!(evidence.contains("model stream ended without a terminal event"));
    assert!(!evidence.contains("tool_intent"));
}

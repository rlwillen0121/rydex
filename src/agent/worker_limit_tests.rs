//! Deadline pauses and the final no-tools report of a worker at its limits.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{Value, json};

use crate::app::App;
use crate::permissions::{Mode, Permissions};
use crate::run_store::{RunRecord, RunStatus};

use super::{Deadline, Options};

enum Reply {
    ListDir(&'static str),
    Text(&'static str, &'static str),
}

fn body(reply: &Reply) -> String {
    let (delta, finish) = match reply {
        Reply::ListDir(id) => (
            json!({"tool_calls":[{"index":0,"id":id,"type":"function",
                "function":{"name":"list_dir","arguments":"{\"path\":\".\"}"}}]}),
            "tool_calls",
        ),
        Reply::Text(text, finish) => (json!({"content":text}), *finish),
    };
    let event = json!({
        "model":"fixture",
        "usage":{"prompt_tokens":16,"completion_tokens":4},
        "choices":[{"delta":delta,"finish_reason":finish}]
    });
    format!("data: {event}\n\ndata: [DONE]\n\n")
}

fn read_request(stream: &mut TcpStream) -> Value {
    stream
        .set_read_timeout(Some(Duration::from_secs(8)))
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
    let mut data = vec![0; length];
    reader.read_exact(&mut data).unwrap();
    serde_json::from_slice(&data).unwrap()
}

fn server(replies: Vec<Reply>) -> (String, Receiver<Value>, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let (sender, receiver) = mpsc::channel();
    let thread = thread::spawn(move || {
        for reply in replies {
            let (mut stream, _) = listener.accept().unwrap();
            sender.send(read_request(&mut stream)).unwrap();
            let body = body(&reply);
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            stream.flush().unwrap();
        }
    });
    (endpoint, receiver, thread)
}

/// An explore helper of a running lead session, with `max_turns` turns.
fn helper(app: &App, workspace: &std::path::Path, endpoint: &str, max_turns: u64) -> Options {
    let lead = RunRecord::pending(
        &workspace.canonicalize().unwrap(),
        "lead task",
        "fixture",
        endpoint,
        "low",
    );
    let (lead, owner) = app.runs.start(lead).unwrap();
    // Keep the lead's record owned (running) for the rest of the test.
    std::mem::forget(owner);
    let mut options = app.options(workspace.to_path_buf());
    options.base_url = endpoint.to_owned();
    options.model = "fixture".into();
    options.protocol = crate::model::Protocol::ChatCompletions;
    options.team_run_id = Some(lead.id);
    options.decision_policy = Some(crate::decisions::Policy::default());
    options.permissions = Some(Permissions {
        mode: Mode::ReadOnly,
        ..Permissions::default()
    });
    options.permission_mode_explicit = true;
    app.use_role(&mut options, None, Some("builtin-explore"), 1)
        .unwrap();
    assert_eq!(options.max_turns, 24, "helpers get the kind's turn limit");
    options.max_turns = max_turns;
    options.seconds = 30;
    options
}

fn execute(app: &App, options: Options) -> RunRecord {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(app.execute(
            options,
            "Map the files.".into(),
            Vec::new(),
            std::future::pending(),
            &mut |_| {},
        ))
        .unwrap()
}

fn tool_names(request: &Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn a_helper_at_its_turn_limit_writes_a_final_report_without_tools() {
    let fixture = tempfile::tempdir().unwrap();
    let workspace = fixture.path().join("work");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("a.txt"), "a\n").unwrap();
    let app = App::open(Some(fixture.path().join("state"))).unwrap();
    let (endpoint, requests, thread) = server(vec![
        Reply::ListDir("first"),
        Reply::ListDir("second"),
        Reply::Text("Findings: a.txt:1 holds a.\nNot checked: the rest.", "stop"),
    ]);
    let record = execute(&app, helper(&app, &workspace, &endpoint, 2));
    thread.join().unwrap();
    let requests = requests.try_iter().collect::<Vec<_>>();
    assert_eq!(requests.len(), 3);
    let first = tool_names(&requests[0]);
    assert!(first.contains(&"list_dir".to_owned()));
    for interactive in ["ask_user", "request_permission_rule", "propose_change"] {
        assert!(
            !first.contains(&interactive.to_owned()),
            "offered {interactive}"
        );
    }
    assert!(
        tool_names(&requests[2]).is_empty(),
        "the final turn has no tools"
    );
    let messages = requests[2]["messages"].as_array().unwrap();
    let last = messages.last().unwrap();
    assert_eq!(last["role"], "user");
    assert!(last["content"].as_str().unwrap().contains("turn limit"));
    // The unanswered second call was closed before the final turn.
    assert!(
        messages
            .iter()
            .any(|message| message["tool_call_id"] == "second")
    );

    assert_eq!(record.status, RunStatus::Paused, "{:?}", record.error);
    let answer = record.answer.unwrap();
    assert!(answer.starts_with("Partial report (stopped at the turn limit):"));
    assert!(answer.contains("a.txt:1"));
}

#[test]
fn a_helper_whose_turn_hits_the_output_limit_rewrites_a_complete_report() {
    let fixture = tempfile::tempdir().unwrap();
    let workspace = fixture.path().join("work");
    std::fs::create_dir(&workspace).unwrap();
    let app = App::open(Some(fixture.path().join("state"))).unwrap();
    let (endpoint, requests, thread) = server(vec![
        Reply::Text("Findings: a very long report", "length"),
        Reply::Text("Findings: nothing found.\nNot checked: everything.", "stop"),
    ]);
    let record = execute(&app, helper(&app, &workspace, &endpoint, 6));
    thread.join().unwrap();
    let requests = requests.try_iter().collect::<Vec<_>>();
    assert_eq!(requests.len(), 2);
    // Every turn, including the rewrite, gets the full per-turn allowance.
    for request in &requests {
        let cap = request["max_tokens"]
            .as_u64()
            .or_else(|| request["max_completion_tokens"].as_u64())
            .unwrap();
        assert_eq!(cap, super::MAX_TURN_COMPLETION_TOKENS, "{request}");
    }
    assert!(
        tool_names(&requests[1]).is_empty(),
        "the rewrite has no tools"
    );
    let instruction = requests[1]["messages"].as_array().unwrap().last().unwrap();
    assert!(
        instruction["content"]
            .as_str()
            .unwrap()
            .contains("cut off at the per-turn output limit")
    );
    // The rewrite finished normally, so nothing in the answer was cut: it is
    // a complete report, not a partial one.
    assert_eq!(record.status, RunStatus::Completed, "{:?}", record.error);
    assert_eq!(
        record.answer.as_deref(),
        Some("Findings: nothing found.\nNot checked: everything.")
    );
}

#[test]
fn a_helper_whose_report_rewrite_is_cut_again_fails_clearly() {
    let fixture = tempfile::tempdir().unwrap();
    let workspace = fixture.path().join("work");
    std::fs::create_dir(&workspace).unwrap();
    let app = App::open(Some(fixture.path().join("state"))).unwrap();
    let (endpoint, _requests, thread) = server(vec![
        Reply::Text("Findings: a very long report", "length"),
        Reply::Text("Findings: still too long", "length"),
    ]);
    let record = execute(&app, helper(&app, &workspace, &endpoint, 6));
    thread.join().unwrap();
    assert_eq!(record.status, RunStatus::Failed);
    assert!(record.answer.is_none());
    assert!(
        record.error.unwrap().contains(
            "worker reached its per-turn output limit and could not write a final report"
        )
    );
}

#[test]
fn a_failed_final_report_is_a_clear_error() {
    let fixture = tempfile::tempdir().unwrap();
    let workspace = fixture.path().join("work");
    std::fs::create_dir(&workspace).unwrap();
    let app = App::open(Some(fixture.path().join("state"))).unwrap();
    let (endpoint, _requests, thread) = server(vec![
        Reply::ListDir("only"),
        Reply::Text("still thinking", "length"),
    ]);
    let record = execute(&app, helper(&app, &workspace, &endpoint, 1));
    thread.join().unwrap();
    assert_eq!(record.status, RunStatus::Failed);
    assert!(record.answer.is_none());
    assert!(
        record
            .error
            .unwrap()
            .contains("worker reached its turn limit and could not write a final report"),
    );
}

#[test]
fn a_paused_deadline_does_not_run_down() {
    let deadline = Deadline::new(Duration::from_millis(200));
    {
        let _waiting = deadline.pause();
        let _nested = deadline.pause();
        assert!(deadline.remaining().is_none());
        std::thread::sleep(Duration::from_millis(300));
    }
    let left = deadline.remaining().expect("running again");
    assert!(left > Duration::from_millis(100), "{left:?}");
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(deadline.remaining(), Some(Duration::ZERO));
}

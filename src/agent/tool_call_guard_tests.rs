//! Tool calls are checked before anyone is asked about them: malformed
//! arguments, edits that cannot apply, calls the user already declined and
//! identical failing retries never raise an approval card or loop forever.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{Value, json};

use crate::app::App;
use crate::decisions::ApprovalChoice;
use crate::permissions::{Mode, Permissions};
use crate::run_store::{Outcome, RunRecord, RunStatus};

use super::{Event, Options};

enum Reply {
    Call(&'static str, &'static str, Value),
    Text(&'static str),
}

fn body(reply: &Reply) -> String {
    let (delta, finish) = match reply {
        Reply::Call(id, name, arguments) => (
            json!({"tool_calls":[{"index":0,"id":id,"type":"function",
                "function":{"name":name,"arguments":arguments.to_string()}}]}),
            "tool_calls",
        ),
        Reply::Text(text) => (json!({"content":text}), "stop"),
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

fn options(app: &App, workspace: &Path, endpoint: &str, mode: Mode) -> Options {
    let mut options = app.options(PathBuf::from(workspace));
    options.base_url = endpoint.to_owned();
    options.model = "fixture".into();
    options.effort = "low".into();
    options.key_env = None;
    options.connection_id = None;
    options.protocol = crate::model::Protocol::ChatCompletions;
    options.permissions = Some(Permissions {
        mode,
        ..Permissions::default()
    });
    options.permission_mode_explicit = true;
    options.interactive = true;
    options.check = Vec::new();
    options.seconds = 20;
    options.max_turns = 10;
    options
}

struct Execution {
    record: RunRecord,
    /// The detail of each approval card shown, in order.
    cards: Vec<String>,
}

fn execute(
    app: &App,
    options: Options,
    choices: impl IntoIterator<Item = ApprovalChoice>,
) -> Execution {
    let mut choices = VecDeque::from_iter(choices);
    let mut cards = Vec::new();
    let mut observer = |event| {
        if let Event::Approval { prompt, reply } = event {
            cards.push(prompt.detail.clone());
            let _ = reply.send(choices.pop_front().unwrap_or(ApprovalChoice::Deny));
        }
    };
    let record = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(app.execute(
            options,
            "Fix the display struct.".into(),
            Vec::new(),
            std::future::pending(),
            &mut observer,
        ))
        .unwrap();
    drop(observer);
    Execution { record, cards }
}

/// The tool results the model saw in its last request, in order.
fn tool_results(request: &Value) -> Vec<Value> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| serde_json::from_str(message["content"].as_str().unwrap()).unwrap())
        .collect()
}

fn workspace(fixture: &Path) -> PathBuf {
    let workspace = fixture.join("work");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(
        workspace.join("display.rs"),
        "struct Display {\n    width: u16,\n}\n",
    )
    .unwrap();
    workspace
}

#[test]
fn malformed_edit_arguments_never_reach_approval_and_identical_retries_end_the_attempt() {
    let fixture = tempfile::tempdir().unwrap();
    let workspace = workspace(fixture.path());
    let app = App::open(Some(fixture.path().join("state"))).unwrap();
    let malformed = json!({"path":"display.rs","edits":[{"old":"u16","replacement":"u32"}]});
    let (endpoint, requests, thread) = server(
        ["a", "b", "c", "d", "e"]
            .into_iter()
            .map(|id| Reply::Call(id, "edit_file", malformed.clone()))
            .collect(),
    );
    let run = execute(&app, options(&app, &workspace, &endpoint, Mode::Ask), []);
    thread.join().unwrap();
    assert!(run.cards.is_empty(), "no card for malformed calls");
    assert_eq!(
        std::fs::read_to_string(workspace.join("display.rs")).unwrap(),
        "struct Display {\n    width: u16,\n}\n"
    );
    let requests = requests.try_iter().collect::<Vec<_>>();
    assert_eq!(requests.len(), 5);
    let results = tool_results(&requests[4]);
    assert_eq!(results.len(), 4);
    for result in &results[..3] {
        let error = result["error"].as_str().unwrap();
        assert!(
            error.contains("edit_file arguments invalid: unknown field `replacement`"),
            "{error}"
        );
        assert!(
            error.contains(r#"Use {"path", "edits": [{"old", "new"}]}"#),
            "{error}"
        );
    }
    let firm = results[3]["error"].as_str().unwrap();
    assert!(
        firm.contains("already failed 3 times with identical arguments"),
        "{firm}"
    );
    // The fifth identical call ends the attempt instead of looping.
    assert_eq!(run.record.status, RunStatus::Paused);
    assert_eq!(run.record.outcome, Some(Outcome::Blocked));
    let error = run.record.error.unwrap();
    assert!(
        error.contains("kept repeating the same failing edit_file call"),
        "{error}"
    );
}

#[test]
fn aliased_edit_fields_are_accepted_and_the_card_shows_a_context_diff() {
    let fixture = tempfile::tempdir().unwrap();
    let workspace = workspace(fixture.path());
    let app = App::open(Some(fixture.path().join("state"))).unwrap();
    let (endpoint, requests, thread) = server(vec![
        Reply::Call(
            "edit",
            "edit_file",
            json!({"file_path":"display.rs","edits":[{
                "old_text":"struct Display {\n    width: u16,\n}",
                "new_text":"struct Display {\n    width: u32,\n}"
            }]}),
        ),
        Reply::Text("Widened the field."),
    ]);
    let run = execute(
        &app,
        options(&app, &workspace, &endpoint, Mode::Ask),
        [ApprovalChoice::Once],
    );
    thread.join().unwrap();
    assert_eq!(
        run.record.status,
        RunStatus::Completed,
        "{:?}",
        run.record.error
    );
    assert_eq!(
        run.cards,
        [
            "Target: display.rs\nProposed change:\n    struct Display {\n  -     width: u16,\n  +     width: u32,\n    }"
        ]
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("display.rs")).unwrap(),
        "struct Display {\n    width: u32,\n}\n"
    );
    let requests = requests.try_iter().collect::<Vec<_>>();
    assert_eq!(tool_results(&requests[1])[0]["edited"], true);
}

#[test]
fn an_edit_that_cannot_apply_fails_before_the_card() {
    let fixture = tempfile::tempdir().unwrap();
    let workspace = workspace(fixture.path());
    let app = App::open(Some(fixture.path().join("state"))).unwrap();
    let (endpoint, requests, thread) = server(vec![
        Reply::Call(
            "edit",
            "edit_file",
            json!({"path":"display.rs","edits":[{"old":"height: u16","new":"height: u32"}]}),
        ),
        Reply::Text("The field does not exist."),
    ]);
    let run = execute(&app, options(&app, &workspace, &endpoint, Mode::Ask), []);
    thread.join().unwrap();
    assert!(run.cards.is_empty());
    assert_eq!(run.record.status, RunStatus::Completed);
    let requests = requests.try_iter().collect::<Vec<_>>();
    let error = tool_results(&requests[1])[0]["error"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(error.contains("replacement 1"), "{error}");
}

#[test]
fn an_identical_retry_of_a_declined_call_raises_no_second_card() {
    let fixture = tempfile::tempdir().unwrap();
    let workspace = workspace(fixture.path());
    let app = App::open(Some(fixture.path().join("state"))).unwrap();
    let edit = json!({"path":"display.rs","edits":[{"old":"u16","new":"u32"}]});
    // Keys in another order are the same call.
    let reordered = json!({"edits":[{"new":"u32","old":"u16"}],"path":"display.rs"});
    let (endpoint, requests, thread) = server(vec![
        Reply::Call("first", "edit_file", edit),
        Reply::Call("second", "edit_file", reordered),
        Reply::Text("I will ask before changing the width."),
    ]);
    let run = execute(
        &app,
        options(&app, &workspace, &endpoint, Mode::Ask),
        [ApprovalChoice::Deny, ApprovalChoice::Once],
    );
    thread.join().unwrap();
    assert_eq!(run.cards.len(), 1, "the retry must not ask again");
    assert_eq!(run.record.status, RunStatus::Completed);
    let requests = requests.try_iter().collect::<Vec<_>>();
    let results = tool_results(&requests[2]);
    let denied = results[0]["error"].as_str().unwrap();
    assert!(
        denied.contains("permission denied for edit_file: the user declined this action"),
        "{denied}"
    );
    let retried = results[1]["error"].as_str().unwrap();
    assert!(
        retried.contains("the user declined this exact edit_file call"),
        "{retried}"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("display.rs")).unwrap(),
        "struct Display {\n    width: u16,\n}\n"
    );
}

/// Regression: a search without `path` targets the workspace root, not an
/// empty (credential-like) target that read-only mode denied and Ask/Auto
/// sent to a person.
#[test]
fn workspace_searches_without_a_path_need_no_approval_in_any_native_mode() {
    for mode in [Mode::ReadOnly, Mode::Ask, Mode::Auto] {
        let fixture = tempfile::tempdir().unwrap();
        let workspace = workspace(fixture.path());
        let app = App::open(Some(fixture.path().join("state"))).unwrap();
        let (endpoint, requests, thread) = server(vec![
            Reply::Call("grep", "grep", json!({"pattern":"width"})),
            Reply::Call("glob", "glob", json!({"pattern":"*.rs"})),
            Reply::Text("display.rs:2 holds the width."),
        ]);
        let run = execute(&app, options(&app, &workspace, &endpoint, mode), []);
        thread.join().unwrap();
        assert!(run.cards.is_empty(), "{mode:?} asked for approval");
        assert_eq!(
            run.record.status,
            RunStatus::Completed,
            "{mode:?} {:?}",
            run.record.error
        );
        let requests = requests.try_iter().collect::<Vec<_>>();
        assert_eq!(requests.len(), 3, "{mode:?} made an extra (review) request");
        let results = tool_results(&requests[2]);
        assert!(results[0]["error"].is_null(), "{mode:?} {}", results[0]);
        assert!(
            results[0]["results"]
                .as_str()
                .unwrap()
                .contains("display.rs:2:"),
            "{mode:?} {}",
            results[0]
        );
        assert!(results[1]["error"].is_null(), "{mode:?} {}", results[1]);
        assert_eq!(results[1]["files"], json!(["display.rs"]), "{mode:?}");
    }
}

#[test]
fn git_changes_is_offered_and_allowed_in_read_only_mode() {
    let fixture = tempfile::tempdir().unwrap();
    let workspace = workspace(fixture.path());
    let app = App::open(Some(fixture.path().join("state"))).unwrap();
    let (endpoint, requests, thread) = server(vec![
        Reply::Call("changes", "git_changes", json!({})),
        Reply::Text("Not a repository."),
    ]);
    let run = execute(
        &app,
        options(&app, &workspace, &endpoint, Mode::ReadOnly),
        [],
    );
    thread.join().unwrap();
    assert!(run.cards.is_empty());
    assert_eq!(run.record.status, RunStatus::Completed);
    let requests = requests.try_iter().collect::<Vec<_>>();
    assert!(
        requests[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| { tool["function"]["name"] == "git_changes" })
    );
    let result = &tool_results(&requests[1])[0];
    assert!(result["error"].is_null(), "{result}");
    if result["repository"] == false {
        assert!(
            result["message"]
                .as_str()
                .unwrap()
                .contains("not inside a Git repository")
        );
    }
}

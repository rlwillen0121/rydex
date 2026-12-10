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
        .map(|message| super::tool_text::parse(message["content"].as_str().unwrap()))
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

/// Run with a custom answer to each approval card; returns the record and
/// each card's title and detail.
fn execute_answering(
    app: &App,
    options: Options,
    mut answer: impl FnMut(&super::ApprovalPrompt) -> ApprovalChoice + Send,
) -> (RunRecord, Vec<(String, String)>) {
    let mut cards = Vec::new();
    let mut observer = |event| {
        if let Event::Approval { prompt, reply } = event {
            cards.push((prompt.title.to_owned(), prompt.detail.clone()));
            let _ = reply.send(answer(&prompt));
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
    (record, cards)
}

const WIDENED: &str = "struct Display {\n    width: u32,\n}\n";

#[test]
fn write_file_replacing_a_file_asks_with_a_diff_and_creating_one_still_works() {
    let fixture = tempfile::tempdir().unwrap();
    let workspace = workspace(fixture.path());
    let app = App::open(Some(fixture.path().join("state"))).unwrap();
    let (endpoint, requests, thread) = server(vec![
        Reply::Call(
            "replace",
            "write_file",
            json!({"path":"display.rs","content":WIDENED}),
        ),
        Reply::Call(
            "create",
            "write_file",
            json!({"path":"main.rs","content":"fn main() {}\n"}),
        ),
        Reply::Text("Rewrote the file."),
    ]);
    let (record, cards) = execute_answering(
        &app,
        options(&app, &workspace, &endpoint, Mode::Ask),
        |_| ApprovalChoice::Once,
    );
    thread.join().unwrap();
    assert_eq!(record.status, RunStatus::Completed, "{:?}", record.error);
    assert_eq!(cards.len(), 2);
    assert_eq!(cards[0].0, "Allow this file to be replaced?");
    assert_eq!(
        cards[0].1,
        "Target: display.rs\nProposed change:\n    struct Display {\n  -     width: u16,\n  +     width: u32,\n    }"
    );
    assert_eq!(cards[1].0, "Allow this file to be created?");
    assert!(
        cards[1]
            .1
            .starts_with("Target: main.rs\nProposed content:\n  + fn main() {}"),
        "{}",
        cards[1].1
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("display.rs")).unwrap(),
        WIDENED
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("main.rs")).unwrap(),
        "fn main() {}\n"
    );
    let requests = requests.try_iter().collect::<Vec<_>>();
    let results = tool_results(&requests[2]);
    assert_eq!(results[0]["overwritten"], true, "{}", results[0]);
    assert_eq!(results[0]["created"], false, "{}", results[0]);
    assert_eq!(results[1]["created"], true, "{}", results[1]);
}

#[test]
fn write_file_replacement_follows_each_modes_edit_policy() {
    for (mode, replaced) in [
        (Mode::AcceptEdits, true),
        (Mode::Auto, true),
        (Mode::ReadOnly, false),
        (Mode::Plan, false),
    ] {
        let fixture = tempfile::tempdir().unwrap();
        let workspace = workspace(fixture.path());
        let app = App::open(Some(fixture.path().join("state"))).unwrap();
        let (endpoint, requests, thread) = server(vec![
            Reply::Call(
                "replace",
                "write_file",
                json!({"path":"display.rs","content":WIDENED}),
            ),
            Reply::Text("Done."),
        ]);
        let (record, cards) =
            execute_answering(&app, options(&app, &workspace, &endpoint, mode), |_| {
                ApprovalChoice::Once
            });
        thread.join().unwrap();
        assert!(cards.is_empty(), "{mode:?} asked: {cards:?}");
        assert_eq!(
            record.status,
            RunStatus::Completed,
            "{mode:?} {:?}",
            record.error
        );
        let content = std::fs::read_to_string(workspace.join("display.rs")).unwrap();
        assert_eq!(content == WIDENED, replaced, "{mode:?}");
        let requests = requests.try_iter().collect::<Vec<_>>();
        let result = &tool_results(&requests[1])[0];
        assert_eq!(result["error"].is_null(), replaced, "{mode:?} {result}");
    }
}

#[test]
fn write_file_approval_is_bound_to_the_file_state_shown_on_the_card() {
    // The file changes while the replacement card is open.
    let fixture = tempfile::tempdir().unwrap();
    let workspace = workspace(fixture.path());
    let app = App::open(Some(fixture.path().join("state"))).unwrap();
    let (endpoint, requests, thread) = server(vec![
        Reply::Call(
            "replace",
            "write_file",
            json!({"path":"display.rs","content":WIDENED}),
        ),
        Reply::Call(
            "create",
            "write_file",
            json!({"path":"main.rs","content":"fn main() {}\n"}),
        ),
        Reply::Text("The files changed underneath me."),
    ]);
    let display = workspace.join("display.rs");
    let main = workspace.join("main.rs");
    let (record, cards) = execute_answering(
        &app,
        options(&app, &workspace, &endpoint, Mode::Ask),
        |prompt| {
            if prompt.title == "Allow this file to be replaced?" {
                std::fs::write(&display, "struct Display;\n").unwrap();
            } else {
                // Another process creates the file a new-file card offered.
                std::fs::write(&main, "// theirs\n").unwrap();
            }
            ApprovalChoice::Once
        },
    );
    thread.join().unwrap();
    assert_eq!(record.status, RunStatus::Completed, "{:?}", record.error);
    assert_eq!(cards.len(), 2);
    assert_eq!(
        std::fs::read_to_string(&display).unwrap(),
        "struct Display;\n"
    );
    assert_eq!(std::fs::read_to_string(&main).unwrap(), "// theirs\n");
    let requests = requests.try_iter().collect::<Vec<_>>();
    let results = tool_results(&requests[2]);
    let changed = results[0]["error"].as_str().unwrap();
    assert!(
        changed.contains("file changed since the approved write"),
        "{changed}"
    );
    let created = results[1]["error"].as_str().unwrap();
    assert!(created.contains("file was created since"), "{created}");
}

#[test]
fn write_file_into_a_symlink_fails_before_the_card() {
    let fixture = tempfile::tempdir().unwrap();
    let workspace = workspace(fixture.path());
    let outside = fixture.path().join("outside.rs");
    std::fs::write(&outside, "outside\n").unwrap();
    std::os::unix::fs::symlink(&outside, workspace.join("link.rs")).unwrap();
    let app = App::open(Some(fixture.path().join("state"))).unwrap();
    let (endpoint, requests, thread) = server(vec![
        Reply::Call(
            "replace",
            "write_file",
            json!({"path":"link.rs","content":"replaced\n"}),
        ),
        Reply::Text("That is a link."),
    ]);
    let (record, cards) = execute_answering(
        &app,
        options(&app, &workspace, &endpoint, Mode::Ask),
        |_| ApprovalChoice::Once,
    );
    thread.join().unwrap();
    assert!(cards.is_empty(), "{cards:?}");
    assert_eq!(record.status, RunStatus::Completed, "{:?}", record.error);
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "outside\n");
    let requests = requests.try_iter().collect::<Vec<_>>();
    assert!(!tool_results(&requests[1])[0]["error"].is_null());
}

/// Run one attempt whose observer queues `note` the first time `trigger`
/// matches an event, and return every request the model received.
fn execute_steered(
    replies: Vec<Reply>,
    note: &str,
    trigger: impl Fn(&Event) -> bool + Sync,
) -> (RunRecord, Vec<Value>, Vec<String>) {
    let fixture = tempfile::tempdir().unwrap();
    let workspace = workspace(fixture.path());
    let app = App::open(Some(fixture.path().join("state"))).unwrap();
    let (endpoint, requests, thread) = server(replies);
    let mut options = options(&app, &workspace, &endpoint, Mode::Auto);
    let steering = super::Steering::default();
    options.steering = Some(steering.clone());
    let mut sent = false;
    let mut delivered = Vec::new();
    let mut observer = |event: Event| {
        if !sent && trigger(&event) {
            sent = true;
            steering.lock().unwrap().push(note.to_owned());
        }
        if let Event::Steered(text) = event {
            delivered.push(text);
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
    thread.join().unwrap();
    assert!(steering.lock().unwrap().is_empty(), "the note was taken");
    (record, requests.try_iter().collect(), delivered)
}

#[test]
fn a_message_queued_during_a_tool_call_reaches_the_model_after_its_result() {
    let (record, requests, delivered) = execute_steered(
        vec![
            Reply::Call("grep", "grep", json!({"pattern":"width"})),
            Reply::Text("Switched to the height field as asked."),
        ],
        "Actually look at height instead.",
        |event| matches!(event, Event::Tool { running: true, .. }),
    );
    assert_eq!(record.status, RunStatus::Completed, "{:?}", record.error);
    assert_eq!(delivered, ["Actually look at height instead."]);
    assert_eq!(requests.len(), 2);
    let messages = requests[1]["messages"].as_array().unwrap();
    let tool = messages
        .iter()
        .position(|message| message["role"] == "tool")
        .expect("tool result");
    let note = messages
        .iter()
        .position(|message| message["content"] == "Actually look at height instead.")
        .expect("steering message");
    assert_eq!(messages[note]["role"], "user");
    assert_eq!(note, tool + 1, "the note follows the tool result");
}

#[test]
fn a_message_queued_while_the_final_answer_arrives_still_gets_a_reply() {
    let (record, requests, delivered) = execute_steered(
        vec![
            Reply::Text("The width is a u16."),
            Reply::Text("And the height is missing."),
        ],
        "What about the height?",
        |event| matches!(event, Event::Text(_)),
    );
    assert_eq!(record.status, RunStatus::Completed, "{:?}", record.error);
    assert_eq!(delivered, ["What about the height?"]);
    assert_eq!(
        requests.len(),
        2,
        "the run continued for the queued message"
    );
    let last = requests[1]["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["role"], "user");
    assert_eq!(last["content"], "What about the height?");
    assert_eq!(record.answer.as_deref(), Some("And the height is missing."));
}

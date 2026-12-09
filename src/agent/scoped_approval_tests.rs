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
use crate::run_store::{RunRecord, RunStatus};

use super::{Event, Options};

#[derive(Clone, Copy)]
enum Reply {
    Text(&'static str),
    RunCheck(&'static str),
}

fn sse(reply: Reply) -> String {
    let delta = match reply {
        Reply::Text(text) => json!({"content":text}),
        Reply::RunCheck(id) => json!({"tool_calls":[{
            "index":0,
            "id":id,
            "type":"function",
            "function":{"name":"run_check","arguments":"{}"}
        }]}),
    };
    let finish_reason = if matches!(reply, Reply::RunCheck(_)) {
        "tool_calls"
    } else {
        "stop"
    };
    let event = json!({
        "model":"fixture",
        "usage":{"prompt_tokens":16,"completion_tokens":4},
        "choices":[{"delta":delta,"finish_reason":finish_reason}]
    });
    format!("data: {event}\n\ndata: [DONE]\n\n")
}

fn read_request(stream: &mut TcpStream) -> Value {
    stream
        .set_read_timeout(Some(Duration::from_secs(8)))
        .unwrap();
    let mut reader = BufReader::new(stream);
    let mut content_length = 0;
    loop {
        let mut line = String::new();
        assert_ne!(
            reader.read_line(&mut line).unwrap(),
            0,
            "request ended in headers"
        );
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse().unwrap();
        }
    }
    assert!(content_length > 0, "expected a JSON request body");
    let mut body = vec![0; content_length];
    reader.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

fn write_reply(stream: &mut TcpStream, reply: Reply) {
    let body = sse(reply);
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )
    .unwrap();
    stream.flush().unwrap();
}

fn scripted_server(replies: Vec<Reply>) -> (String, Receiver<Value>, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let (observed_tx, observed_rx) = mpsc::channel();
    let thread = thread::spawn(move || {
        for reply in replies {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_request(&mut stream);
            observed_tx.send(request).unwrap();
            write_reply(&mut stream, reply);
        }
    });
    (endpoint, observed_rx, thread)
}

struct Execution {
    record: RunRecord,
    approvals: Vec<ApprovalChoice>,
    checks_started: usize,
}

fn execute(
    app: &App,
    options: Options,
    prompt: &str,
    choices: impl IntoIterator<Item = ApprovalChoice>,
) -> Execution {
    let mut choices = VecDeque::from_iter(choices);
    let mut approvals = Vec::new();
    let mut checks_started = 0;
    let mut observer = |event| match event {
        Event::Approval { reply, .. } => {
            let choice = choices.pop_front().unwrap_or(ApprovalChoice::Deny);
            approvals.push(choice);
            let _ = reply.send(choice);
        }
        Event::CheckResult { started: true, .. } => checks_started += 1,
        _ => {}
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let record = runtime
        .block_on(app.execute(
            options,
            prompt.to_owned(),
            Vec::new(),
            std::future::pending(),
            &mut observer,
        ))
        .unwrap();
    drop(observer);
    Execution {
        record,
        approvals,
        checks_started,
    }
}

fn ask_options(
    app: &App,
    workspace: &Path,
    endpoint: &str,
    check: &[String],
    project_id: Option<&str>,
) -> Options {
    let mut options = app.options(PathBuf::from(workspace));
    options.base_url = endpoint.to_owned();
    options.model = "fixture".into();
    options.effort = "low".into();
    options.key_env = None;
    options.connection_id = None;
    options.protocol = crate::model::Protocol::ChatCompletions;
    options.permissions = Some(Permissions {
        mode: Mode::Ask,
        ..Permissions::default()
    });
    options.permission_mode_explicit = true;
    options.interactive = true;
    options.check = check.to_vec();
    options.check_is_explicit = true;
    options.project_scope = project_id.map(str::to_owned);
    options.seconds = 12;
    options.max_turns = 8;
    options
}

fn assert_no_provider_credentials_in_environment() {
    assert!(
        std::env::var_os("RYDEX_API_KEY").is_none()
            && std::env::var_os("HARNESS_API_KEY").is_none(),
        "run this local mock test with provider-key environment variables unset"
    );
}

fn assert_check_tool(request: &Value) {
    assert!(request["tools"].as_array().is_some_and(|tools| {
        tools
            .iter()
            .any(|tool| tool["function"]["name"] == "run_check")
    }));
}

#[test]
fn session_grant_reuses_on_resume_but_prompts_in_a_new_session() {
    if crate::tools::confined_checks_unavailable() {
        return;
    }
    assert_no_provider_credentials_in_environment();
    let fixture = tempfile::tempdir().unwrap();
    let state = fixture.path().join("state");
    let workspace = fixture.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let check = vec!["/usr/bin/true".to_owned()];
    let (endpoint, observed, server) = scripted_server(vec![
        Reply::RunCheck("session-first"),
        Reply::Text("first check completed"),
        Reply::RunCheck("session-resumed"),
        Reply::Text("resumed check completed"),
        Reply::RunCheck("new-session"),
        Reply::Text("the new session was denied safely"),
    ]);
    let app = App::open(Some(state.clone())).unwrap();

    let first = execute(
        &app,
        ask_options(&app, &workspace, &endpoint, &check, None),
        "Run the configured verification command.",
        [ApprovalChoice::Session],
    );
    assert_eq!(first.record.status, RunStatus::Completed);
    assert_eq!(first.approvals, [ApprovalChoice::Session]);
    assert_eq!(first.checks_started, 1);

    let mut resumed_options = ask_options(&app, &workspace, &endpoint, &check, None);
    resumed_options.resumed_from = Some(first.record.id.clone());
    let resumed = execute(
        &app,
        resumed_options,
        "Repeat the configured verification command.",
        [],
    );
    assert_eq!(resumed.record.status, RunStatus::Completed);
    assert_eq!(resumed.record.session_id, first.record.session_id);
    assert!(
        resumed.approvals.is_empty(),
        "same-session grant should be reused"
    );
    assert_eq!(resumed.checks_started, 1);

    let fresh = execute(
        &app,
        ask_options(&app, &workspace, &endpoint, &check, None),
        "Run the configured verification command in a fresh session.",
        [ApprovalChoice::Deny],
    );
    assert_eq!(fresh.record.status, RunStatus::Completed);
    assert_ne!(fresh.record.session_id, first.record.session_id);
    assert_eq!(fresh.approvals, [ApprovalChoice::Deny]);
    assert_eq!(
        fresh.checks_started, 0,
        "denial must precede check execution"
    );

    let requests = observed.try_iter().collect::<Vec<_>>();
    assert_eq!(requests.len(), 6);
    for request in &requests {
        assert_check_tool(request);
    }
    server.join().unwrap();
}

#[test]
fn project_grant_survives_app_restart_only_for_its_checkout_and_check_argv() {
    if crate::tools::confined_checks_unavailable() {
        return;
    }
    assert_no_provider_credentials_in_environment();
    let fixture = tempfile::tempdir().unwrap();
    let state = fixture.path().join("state");
    let workspace = fixture.path().join("workspace");
    let other_workspace = fixture.path().join("other-workspace");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::create_dir(&other_workspace).unwrap();
    let check = vec!["/usr/bin/true".to_owned()];
    let changed_check = vec!["/usr/bin/false".to_owned()];
    let (endpoint, observed, server) = scripted_server(vec![
        Reply::RunCheck("project-first"),
        Reply::Text("project check completed"),
        Reply::RunCheck("project-restarted"),
        Reply::Text("persistent project check completed"),
        Reply::RunCheck("project-changed-argv"),
        Reply::Text("changed argv was denied safely"),
        Reply::RunCheck("project-changed-workspace"),
        Reply::Text("changed workspace was denied safely"),
    ]);
    let app = App::open(Some(state.clone())).unwrap();
    let project = app.projects.add(&workspace, None).unwrap();
    let other_project = app.projects.add(&other_workspace, None).unwrap();

    let first = execute(
        &app,
        ask_options(&app, &workspace, &endpoint, &check, Some(&project.id)),
        "Run the configured verification command.",
        [ApprovalChoice::Project],
    );
    assert_eq!(first.record.status, RunStatus::Completed);
    assert_eq!(first.approvals, [ApprovalChoice::Project]);
    assert_eq!(first.checks_started, 1);
    drop(app);

    // Reopening App over the same state directory models a new process/session.
    let restarted_app = App::open(Some(state)).unwrap();
    let restarted = execute(
        &restarted_app,
        ask_options(
            &restarted_app,
            &workspace,
            &endpoint,
            &check,
            Some(&project.id),
        ),
        "Run the configured verification command in a fresh session.",
        [],
    );
    assert_eq!(restarted.record.status, RunStatus::Completed);
    assert_ne!(restarted.record.session_id, first.record.session_id);
    assert!(
        restarted.approvals.is_empty(),
        "project grant should survive restart"
    );
    assert_eq!(restarted.checks_started, 1);

    let changed_argv = execute(
        &restarted_app,
        ask_options(
            &restarted_app,
            &workspace,
            &endpoint,
            &changed_check,
            Some(&project.id),
        ),
        "Run the changed verification command.",
        [ApprovalChoice::Deny],
    );
    assert_eq!(changed_argv.record.status, RunStatus::Completed);
    assert_eq!(changed_argv.approvals, [ApprovalChoice::Deny]);
    assert_eq!(changed_argv.checks_started, 0);

    let changed_checkout = execute(
        &restarted_app,
        ask_options(
            &restarted_app,
            &other_workspace,
            &endpoint,
            &check,
            Some(&other_project.id),
        ),
        "Run the verification command in another checkout.",
        [ApprovalChoice::Deny],
    );
    assert_eq!(changed_checkout.record.status, RunStatus::Completed);
    assert_eq!(changed_checkout.approvals, [ApprovalChoice::Deny]);
    assert_eq!(changed_checkout.checks_started, 0);

    let requests = observed.try_iter().collect::<Vec<_>>();
    assert_eq!(requests.len(), 8);
    for request in &requests {
        assert_check_tool(request);
    }
    server.join().unwrap();
}

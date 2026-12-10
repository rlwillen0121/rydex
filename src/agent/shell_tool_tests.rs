//! Which sessions offer the `bash` tool and how each permission mode
//! authorizes a call.

use std::path::Path;

use serde_json::json;

use super::{ActionContext, Agent, Event, Options, action_review};
use crate::app::App;
use crate::decisions::{ApprovalChoice, NeedsDecision};
use crate::model::ToolCall;
use crate::permissions::{Mode, Permissions, Rule};
use crate::trace::Trace;
use crate::workers::helpers::HelperKind;

struct Fixture {
    _data: tempfile::TempDir,
    workspace: tempfile::TempDir,
    app: App,
}

impl Fixture {
    fn new() -> Self {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let app = App::open(Some(data.path().join("state"))).unwrap();
        Self {
            _data: data,
            workspace,
            app,
        }
    }

    fn options(&self, mode: Mode, rules: &[&str]) -> Options {
        let mut options = self.app.options(self.workspace.path().to_owned());
        options.interactive = true;
        options.permissions = Some(Permissions {
            mode,
            rules: rules
                .iter()
                .map(|rule| Rule::parse(rule).unwrap())
                .collect(),
            ..Default::default()
        });
        options
    }

    fn trace(&self) -> Trace {
        let (run, _owner) = self
            .app
            .runs
            .start(crate::run_store::RunRecord::pending(
                self.workspace.path(),
                "run the tests",
                "test-model",
                "http://127.0.0.1:9/v1",
                "low",
            ))
            .unwrap();
        Trace::create(&self.app.runs.trace_path(&run.id).unwrap()).unwrap()
    }
}

fn offers_bash(options: Options) -> bool {
    Agent::new(options)
        .unwrap()
        .workspace
        .definitions()
        .iter()
        .any(|tool| tool["function"]["name"] == "bash")
}

fn bash_call(command: &str, description: &str) -> ToolCall {
    let mut call = ToolCall::default();
    call.id = "bash-1".into();
    call.function.name = "bash".into();
    call.function.arguments = json!({"command":command,"description":description}).to_string();
    call
}

fn context() -> ActionContext<'static> {
    ActionContext {
        session_id: "shell-test-session",
        intent: action_review::intent_from_prompt("run the tests"),
        tainted: false,
        budgeted: false,
        deadline: None,
    }
}

/// Authorize one call, answering any approval with `choice`. Returns the
/// outcome and the approval prompt that was shown, if any.
async fn authorize(
    agent: &Agent,
    trace: &mut Trace,
    call: &ToolCall,
    choice: ApprovalChoice,
) -> (anyhow::Result<()>, Option<super::ApprovalPrompt>) {
    let mut shown = None;
    let mut approval = None;
    let result = agent
        .authorize(
            call,
            trace,
            &mut |event| {
                if let Event::Approval { prompt, reply } = event {
                    shown = Some(prompt);
                    let _ = reply.send(choice);
                }
            },
            None,
            &mut approval,
            context(),
        )
        .await
        .map(drop);
    (result, shown)
}

#[test]
fn bash_is_offered_with_edits_and_never_to_read_only_sessions_or_helpers() {
    let fixture = Fixture::new();
    for mode in [Mode::Yolo, Mode::Ask, Mode::Auto, Mode::AcceptEdits] {
        assert!(offers_bash(fixture.options(mode, &[])), "{mode:?}");
    }
    // Headless `rydex exec` offers it exactly as the TUI does.
    let mut headless = fixture.options(Mode::Yolo, &[]);
    headless.interactive = false;
    assert!(offers_bash(headless));
    for mode in [Mode::ReadOnly, Mode::Plan, Mode::DontAsk] {
        assert!(!offers_bash(fixture.options(mode, &[])), "{mode:?}");
    }
    // Rules a command could bypass, or a blanket deny, withdraw the tool.
    assert!(!offers_bash(fixture.options(Mode::Yolo, &["deny:bash"])));
    assert!(!offers_bash(
        fixture.options(Mode::Yolo, &["deny:read_file:.env"])
    ));
    assert!(offers_bash(
        fixture.options(Mode::Yolo, &["deny:bash:git push"])
    ));
    // A session limited to writing one file cannot run commands.
    let mut scoped = fixture.options(Mode::Yolo, &[]);
    scoped.write_scope = Some("notes.md".into());
    assert!(!offers_bash(scoped));
    // A read-only role, and the read-only built-in helpers, never see it,
    // even in Yolo; the build helper, which may edit, does.
    let mut reviewer = fixture.options(Mode::Yolo, &[]);
    reviewer.role_slug = Some("reviewer".into());
    assert!(!offers_bash(reviewer));
    let project = fixture
        .app
        .projects
        .add(fixture.workspace.path(), None)
        .unwrap();
    for (kind, expected) in [
        (HelperKind::Explore, false),
        (HelperKind::Review, false),
        (HelperKind::Build, true),
    ] {
        let mut helper = fixture.options(Mode::Yolo, &[]);
        helper.interactive = false;
        helper.team = Some(crate::workers::Plan::helper(
            fixture.app.data_dir.clone(),
            &project,
            true,
            kind,
            1,
        ));
        assert_eq!(offers_bash(helper), expected, "{kind:?}");
    }
}

#[tokio::test]
async fn ask_shows_the_command_and_a_session_grant_covers_the_same_command() {
    let fixture = Fixture::new();
    let agent = Agent::new(fixture.options(Mode::Ask, &[])).unwrap();
    let mut trace = fixture.trace();

    let (denied, prompt) = authorize(
        &agent,
        &mut trace,
        &bash_call("npm test", "Run the unit tests"),
        ApprovalChoice::Deny,
    )
    .await;
    assert!(denied.is_err());
    let prompt = prompt.expect("Ask mode asks before running a command");
    assert_eq!(prompt.title, "Run this shell command?");
    assert_eq!(prompt.detail, "$ npm test\nPurpose: Run the unit tests");
    assert!(prompt.offers(ApprovalChoice::Session) && prompt.offers(ApprovalChoice::Project));

    let (allowed, prompt) = authorize(
        &agent,
        &mut trace,
        &bash_call("npm test", "Run the unit tests"),
        ApprovalChoice::Session,
    )
    .await;
    assert!(allowed.is_ok() && prompt.is_some());
    // The grant names the exact command, whatever the stated purpose.
    let (again, prompt) = authorize(
        &agent,
        &mut trace,
        &bash_call("npm test", "Re-run the tests"),
        ApprovalChoice::Deny,
    )
    .await;
    assert!(again.is_ok() && prompt.is_none());
    // A different command, even one that starts the same way, asks again.
    let (other, prompt) = authorize(
        &agent,
        &mut trace,
        &bash_call("npm test && rm -rf build", "Run the unit tests"),
        ApprovalChoice::Deny,
    )
    .await;
    assert!(other.is_err() && prompt.is_some());
}

#[tokio::test]
async fn yolo_runs_without_asking_but_deny_rules_still_win() {
    let fixture = Fixture::new();
    let agent = Agent::new(fixture.options(Mode::Yolo, &["deny:bash:git push"])).unwrap();
    let mut trace = fixture.trace();
    let (allowed, prompt) = authorize(
        &agent,
        &mut trace,
        &bash_call("git status && npm test", ""),
        ApprovalChoice::Deny,
    )
    .await;
    assert!(allowed.is_ok() && prompt.is_none());
    for denied in ["git push", "npm test && git push origin main"] {
        let (result, prompt) = authorize(
            &agent,
            &mut trace,
            &bash_call(denied, ""),
            ApprovalChoice::Once,
        )
        .await;
        assert!(prompt.is_none(), "{denied}");
        assert!(
            format!("{:#}", result.unwrap_err()).contains("permission denied for bash"),
            "{denied}"
        );
    }
}

#[tokio::test]
async fn auto_sends_commands_to_a_person_and_headless_ask_records_a_decision() {
    let fixture = Fixture::new();
    // Auto's local classifier has no read-only command patterns, so every
    // shell string needs a human.
    let auto = Agent::new(fixture.options(Mode::Auto, &[])).unwrap();
    let mut trace = fixture.trace();
    let (result, prompt) = authorize(
        &auto,
        &mut trace,
        &bash_call("ls", ""),
        ApprovalChoice::Once,
    )
    .await;
    assert!(result.is_ok());
    assert_eq!(prompt.unwrap().title, "Run this shell command?");
    drop(auto);

    let mut options = fixture.options(Mode::Ask, &[]);
    options.interactive = false;
    let headless = Agent::new(options).unwrap();
    let (result, prompt) = authorize(
        &headless,
        &mut trace,
        &bash_call("npm test", "tests"),
        ApprovalChoice::Once,
    )
    .await;
    assert!(prompt.is_none());
    let error = result.unwrap_err();
    let card = &error.downcast_ref::<NeedsDecision>().unwrap().0;
    assert_eq!(card.request["tool"], "bash");
    assert_eq!(card.request["target"], "npm test");
    let approval = card
        .approved_call()
        .expect("a shell card can be approved once");
    assert!(approval.matches(
        "bash",
        &json!({"command":"npm test","description":"tests"}),
        headless.workspace(),
        &[],
    ));
    assert!(!approval.matches(
        "bash",
        &json!({"command":"npm test; rm x","description":"tests"}),
        headless.workspace(),
        &[],
    ));
    assert!(!approval.matches(
        "bash",
        &json!({"command":"npm test","description":"tests"}),
        Path::new("/"),
        &[],
    ));
}

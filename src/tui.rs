use std::io::{self, IsTerminal, Write};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, ensure};
use crossterm::event::{Event as Input, EventStream, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures_util::StreamExt;
use ratatui::{Terminal, backend::CrosstermBackend};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::agent::{Event, Options, PlanStep};
use crate::app::App;
use crate::run_store::{RunRecord, RunStatus};
use crate::tui_view::{Entry, View, draw};

const COMMANDS: &str =
    "/sessions  /open <run>  /new  /model [id]  /team  /plan  /worktrees  /settings  /quit";

enum Update {
    Part(Event),
    Done(Box<Result<RunRecord>>),
}

struct Display {
    rows: Vec<(String, String)>,
    plan: Vec<PlanStep>,
    composer: String,
    cursor: usize,
    status: String,
    scroll_back: usize,
    current_answer: Option<usize>,
}

impl Display {
    fn new(previous: Option<&RunRecord>) -> Self {
        let mut display = Self {
            rows: Vec::new(),
            plan: Vec::new(),
            composer: String::new(),
            cursor: 0,
            status: "ready".into(),
            scroll_back: 0,
            current_answer: None,
        };
        if let Some(run) = previous {
            display.push("you", run.prompt.clone());
            if let Some(answer) = &run.answer {
                display.push("assistant", answer.clone());
            }
            if let Some(error) = &run.error {
                display.push("error", error.clone());
            }
        }
        display
    }

    fn push(&mut self, label: &str, text: impl Into<String>) {
        self.rows.push((label.to_owned(), text.into()));
    }

    fn insert(&mut self, text: &str) {
        self.composer.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    fn previous(&self) -> usize {
        self.composer[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(index, _)| index)
    }

    fn next(&self) -> usize {
        self.cursor
            + self.composer[self.cursor..]
                .chars()
                .next()
                .map_or(0, char::len_utf8)
    }

    fn apply(&mut self, event: Event) {
        match event {
            Event::Text(text) => {
                let index = if let Some(index) = self.current_answer {
                    index
                } else {
                    self.push("assistant", "");
                    let index = self.rows.len() - 1;
                    self.current_answer = Some(index);
                    index
                };
                self.rows[index].1.push_str(&text);
                self.status = "responding".into();
            }
            Event::Tool { name, running, ok } => {
                self.current_answer = None;
                self.status = if running {
                    format!("running {name}")
                } else {
                    "working".into()
                };
                if !running {
                    self.push(
                        "tool",
                        format!("{name} {}", if ok { "completed" } else { "failed" }),
                    );
                }
            }
            Event::Plan(steps) => self.plan = steps,
            Event::Approval { .. } => {}
        }
    }
}

struct AlternateScreen;

impl AlternateScreen {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        if let Err(error) = execute!(io::stdout(), EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(error.into());
        }
        Ok(Self)
    }
}

impl Drop for AlternateScreen {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, crossterm::cursor::Show);
    }
}

pub async fn open(
    app: App,
    mut options: Options,
    previous: Option<RunRecord>,
    plain: bool,
    inline: bool,
) -> Result<()> {
    ensure!(
        io::stdin().is_terminal() && io::stdout().is_terminal(),
        "use exec for a non-interactive run"
    );
    if inline {
        return open_inline(app, options, previous).await;
    }
    options.interactive = true;
    let mut history = previous
        .as_ref()
        .filter(|run| run.status != RunStatus::Running)
        .map(|run| app.history(run))
        .transpose()?
        .unwrap_or_default();
    let mut display = Display::new(previous.as_ref());
    let _screen = AlternateScreen::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    terminal.hide_cursor()?;
    let mut inputs = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(32));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let (updates, mut events) = mpsc::unbounded_channel();
    let mut cancel = None;
    let mut approval: Option<oneshot::Sender<bool>> = None;
    let mut busy = false;
    let mut quit = false;
    let mut dirty = true;
    let app = Arc::new(app);
    let project = options
        .workspace
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();

    while !quit || busy {
        tokio::select! {
            _ = tick.tick(), if dirty => {
                let transcript = display.rows.iter().map(|(label, text)| Entry { label, text }).collect::<Vec<_>>();
                let mut roster = vec![Entry { label: "Assistant", text: &display.status }];
                if let Some(team) = &options.team {
                    roster.extend(team.roles.iter().map(|role| Entry { label: &role.name, text: "Available" }));
                }
                if !display.plan.is_empty() {
                    roster.push(Entry { label: "Plan", text: "" });
                    roster.extend(display.plan.iter().map(|step| Entry { label: step.status.label(), text: &step.task }));
                }
                terminal.draw(|frame| {
                    let mut composer = display.composer.clone();
                    composer.insert_str(display.cursor, if plain { "_" } else { "▏" });
                    draw(frame, &View {
                        project: &project, model: &options.model, effort: &options.effort,
                        status: &display.status, prompt: &composer, transcript: &transcript,
                        roster: &roster, scroll: display.scroll_back.min(usize::from(u16::MAX)) as u16, plain,
                    });
                })?;
                dirty = false;
            }
            input = inputs.next(), if !quit => {
                let Some(input) = input else {
                    quit = true;
                    stop(&mut cancel);
                    continue;
                };
                match input? {
                    Input::Resize(_, _) => dirty = true,
                    Input::Paste(text) => { display.insert(&text); dirty = true; }
                    Input::Key(key) if key.kind == KeyEventKind::Press => {
                        dirty = true;
                        match key.code {
                            KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                quit = true;
                                stop(&mut cancel);
                            }
                            KeyCode::Esc if busy => { stop(&mut cancel); display.status = "stopping".into(); }
                            KeyCode::Esc => { display.composer.clear(); display.cursor = 0; }
                            KeyCode::Char('y' | 'n') if approval.is_some() => {
                                if let Some(reply) = approval.take() {
                                    let _ = reply.send(key.code == KeyCode::Char('y'));
                                }
                                display.status = "working".into();
                            }
                            KeyCode::Char(ch) if key.modifiers.intersection(KeyModifiers::CONTROL | KeyModifiers::ALT).is_empty() =>
                                display.insert(ch.encode_utf8(&mut [0; 4])),
                            KeyCode::Backspace => {
                                let previous = display.previous();
                                display.composer.replace_range(previous..display.cursor, "");
                                display.cursor = previous;
                            }
                            KeyCode::Delete => {
                                let next = display.next();
                                display.composer.replace_range(display.cursor..next, "");
                            }
                            KeyCode::Left => display.cursor = display.previous(),
                            KeyCode::Right => display.cursor = display.next(),
                            KeyCode::Home => display.cursor = 0,
                            KeyCode::PageUp => display.scroll_back = display.scroll_back.saturating_add(5),
                            KeyCode::PageDown => display.scroll_back = display.scroll_back.saturating_sub(5),
                            KeyCode::End if key.modifiers.contains(KeyModifiers::CONTROL) => display.scroll_back = 0,
                            KeyCode::End => display.cursor = display.composer.len(),
                            KeyCode::Enter if key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) =>
                                display.insert("\n"),
                            KeyCode::Enter if !busy && !display.composer.trim().is_empty() => {
                                display.scroll_back = 0;
                                let prompt = std::mem::take(&mut display.composer);
                                display.cursor = 0;
                                if prompt.starts_with('/') {
                                    match command(&app, &mut options, &prompt, &mut history, &mut display) {
                                        Ok(exit) => quit = exit,
                                        Err(error) => display.push("command", format!("{error:#}")),
                                    }
                                    continue;
                                }
                                display.push("you", prompt.clone());
                                display.current_answer = None;
                                display.status = "working".into();
                                busy = true;
                                let (request_stop, receive_stop) = oneshot::channel();
                                cancel = Some(request_stop);
                                let app = Arc::clone(&app);
                                let options = options.clone();
                                let history = history.clone();
                                let updates = updates.clone();
                                tokio::spawn(async move {
                                    let result = app.execute(options, prompt, history, async { let _ = receive_stop.await; }, &mut |event| {
                                        let _ = updates.send(Update::Part(event));
                                    }).await;
                                    let _ = updates.send(Update::Done(Box::new(result)));
                                });
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
            Some(update) = events.recv(), if busy => {
                dirty = true;
                match update {
                    Update::Part(Event::Approval { tool, target, reply }) => {
                        display.push("approval", format!("{tool} {target}   y allow once, n deny"));
                        display.status = "needs approval".into();
                        approval = Some(reply);
                    }
                    Update::Part(event) => display.apply(event),
                    Update::Done(result) => {
                        match *result {
                            Ok(run) if run.status == RunStatus::Completed => {
                                history = app.history(&run)?;
                                display.status = "completed".into();
                                if display.current_answer.is_none() && let Some(answer) = run.answer {
                                    display.push("assistant", answer);
                                }
                            }
                            Ok(run) => {
                                display.status = crate::cli::label(run.status).into();
                                if let Some(error) = run.error { display.push("error", error); }
                            }
                            Err(error) => { display.status = "failed".into(); display.push("error", format!("{error:#}")); }
                        }
                        display.current_answer = None;
                        busy = false;
                        cancel = None;
                        approval = None;
                    }
                }
            }
        }
    }
    Ok(())
}

fn stop(cancel: &mut Option<oneshot::Sender<()>>) {
    if let Some(sender) = cancel.take() {
        let _ = sender.send(());
    }
}

fn command(
    app: &App,
    options: &mut Options,
    prompt: &str,
    history: &mut Vec<Value>,
    display: &mut Display,
) -> Result<bool> {
    let (name, argument) = prompt.trim().split_once(' ').unwrap_or((prompt.trim(), ""));
    let argument = argument.trim();
    match name {
        "/quit" | "/exit" => return Ok(true),
        "/new" => {
            history.clear();
            display.rows.clear();
            display.plan.clear();
            display.status = "ready".into();
        }
        "/help" => display.push("commands", COMMANDS),
        "/model" => {
            if !argument.is_empty() {
                app.use_connection(options, None, Some(argument))?;
            }
            display.push("model", format!("{}  {}", options.model, options.effort));
        }
        "/open" => {
            ensure!(!argument.is_empty(), "provide a run id or R number");
            let run = app.pick_run(Some(argument), Some(&options.workspace))?;
            *history = app.history(&run)?;
            let route = app.options_for_run(&run);
            options.model = route.model;
            options.base_url = route.base_url;
            options.effort = route.effort;
            options.key_env = route.key_env;
            options.connection_id = route.connection_id;
            *display = Display::new(Some(&run));
        }
        "/team" => {
            let mut summary = format!("Assistant  {}", options.model);
            if let Some(plan) = &options.team {
                for role in &plan.roles {
                    summary.push_str(&format!(
                        "\n{}  {}",
                        role.name,
                        role.model.as_deref().unwrap_or(&options.model)
                    ));
                }
            }
            display.push("team", summary);
        }
        "/plan" => {
            let plan = display
                .plan
                .iter()
                .map(|step| format!("{}  {}", step.status.label(), step.task))
                .collect::<Vec<_>>();
            display.push(
                "plan",
                if plan.is_empty() {
                    "No plan yet".into()
                } else {
                    plan.join("\n")
                },
            );
        }
        "/worktrees" => {
            display.push(
                "worktrees",
                serde_json::to_string_pretty(&crate::worktrees::list(&options.workspace)?)?,
            );
        }
        "/settings" => display.push("settings", serde_json::to_string_pretty(&app.settings)?),
        "/sessions" | "/runs" => {
            let runs = app
                .runs
                .list()?
                .into_iter()
                .filter(|run| run.project == options.workspace)
                .take(10)
                .map(|run| {
                    format!(
                        "{}  {}  {}",
                        run.id,
                        crate::cli::label(run.status),
                        run.prompt.lines().next().unwrap_or("")
                    )
                })
                .collect::<Vec<_>>();
            display.push(
                "sessions",
                if runs.is_empty() {
                    "No runs in this workspace".into()
                } else {
                    runs.join("\n")
                },
            );
        }
        _ => display.push("commands", COMMANDS),
    }
    Ok(false)
}

async fn open_inline(app: App, mut options: Options, previous: Option<RunRecord>) -> Result<()> {
    let mut history = previous
        .as_ref()
        .filter(|run| run.status != RunStatus::Running)
        .map(|run| app.history(run))
        .transpose()?
        .unwrap_or_default();
    let mut display = Display::new(previous.as_ref());
    println!(
        "Rust Agent Harness  {}  {}",
        options.workspace.display(),
        options.model
    );
    for (label, text) in &display.rows {
        println!("{label}: {text}");
    }
    display.rows.clear();
    loop {
        print!("> ");
        io::stdout().flush()?;
        let mut prompt = String::new();
        if io::stdin().read_line(&mut prompt)? == 0 {
            break;
        }
        let prompt = prompt.trim_end();
        if prompt.starts_with('/') {
            match command(&app, &mut options, prompt, &mut history, &mut display) {
                Ok(true) => break,
                Ok(false) => {}
                Err(error) => display.push("command", format!("{error:#}")),
            }
            for (label, text) in display.rows.drain(..) {
                println!("{label}: {text}");
            }
        } else if !prompt.is_empty() {
            let record = app
                .execute(
                    options.clone(),
                    prompt.to_owned(),
                    history.clone(),
                    async {
                        let _ = tokio::signal::ctrl_c().await;
                    },
                    &mut |event| match event {
                        Event::Text(text) => {
                            print!("{text}");
                            let _ = io::stdout().flush();
                        }
                        Event::Tool {
                            name,
                            running: true,
                            ..
                        } => println!("\ntool {name}"),
                        Event::Plan(steps) => {
                            for step in &steps {
                                println!("{}  {}", step.status.label(), step.task);
                            }
                            display.plan = steps;
                        }
                        _ => {}
                    },
                )
                .await?;
            println!();
            if record.status == RunStatus::Completed {
                history = app.history(&record)?;
            } else if let Some(error) = record.error {
                eprintln!("{error}");
            }
        }
    }
    Ok(())
}

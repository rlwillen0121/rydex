mod admin;
mod agent;
mod app;
mod brand;
mod budget;
mod cli;
mod connections;
mod decisions;
mod knowledge;
mod library;
mod mcp;
mod model;
mod org;
mod outputs;
mod permissions;
mod prices;
mod projects;
mod run_peers;
mod run_store;
mod skills;
mod state;
mod team;
mod theme;
mod tools;
mod trace;
mod tui;
mod tui_view;
mod tuning;
mod vault;
mod workers;
mod worktrees;

use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::Parser;

use crate::agent::{Agent, Event, Options};
use crate::app::{env_preferred, parse_check};

#[derive(Parser)]
#[command(about = "Execute a single task with an explicit trace path")]
struct LegacyArgs {
    #[arg(long, default_value = ".")]
    workspace: PathBuf,
    #[arg(long)]
    base_url: Option<String>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long, default_value = "low")]
    effort: String,
    #[arg(long)]
    trace: PathBuf,
    #[arg(long)]
    allow_edits: bool,
    #[arg(long)]
    check: Option<String>,
    #[arg(long, default_value_t = 12, value_parser = clap::value_parser!(u64).range(1..=100))]
    max_turns: u64,
    #[arg(long, default_value_t = 120, value_parser = clap::value_parser!(u64).range(1..=3600))]
    seconds: u64,
    #[arg(long, default_value_t = 8192, value_parser = clap::value_parser!(u32).range(1..=131072))]
    completion_budget: u32,
    prompt: String,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let legacy = std::env::args_os()
        .skip(1)
        .take_while(|arg| arg != "--")
        .any(|arg| arg == "--trace" || arg.to_string_lossy().starts_with("--trace="));
    if !legacy {
        if let Err(error) = cli::main().await {
            eprintln!("Error: {}", cli::stderr_text(&format!("{error:#}")));
            let code = if error.is::<tools::WorkspaceBusy>() {
                6
            } else if let Some(outcome) = error.downcast_ref::<run_store::Outcome>() {
                outcome.exit_code()
            } else {
                error
                    .downcast_ref::<cli::Exit>()
                    .map_or(1, |exit| exit.code)
            };
            std::process::exit(i32::from(code));
        }
        return Ok(());
    }
    let args = LegacyArgs::parse();
    let base_url = args
        .base_url
        .or_else(|| env_preferred("RYDEX_BASE_URL", "HARNESS_BASE_URL"))
        .ok_or_else(|| anyhow::anyhow!("provide --base-url or RYDEX_BASE_URL"))?;
    let model = args
        .model
        .or_else(|| env_preferred("RYDEX_MODEL", "HARNESS_MODEL"))
        .ok_or_else(|| anyhow::anyhow!("provide --model or RYDEX_MODEL"))?;
    let agent = Agent::new(Options {
        steering: None,
        swarm: false,
        swarm_cap: None,
        workspace: args.workspace,
        base_url,
        model,
        effort: args.effort,
        explicit_model: true,
        explicit_effort: true,
        protocol: Default::default(),
        key_env: None,
        connection_id: None,
        data_dir: None,
        team: None,
        delegation_mode: Default::default(),
        role_slug: None,
        team_run_id: None,
        allow_peer_messages: false,
        resumed_from: None,
        strict_delegation: false,
        staffing_goal: Default::default(),
        instructions: String::new(),
        permissions: None,
        permission_mode_explicit: false,
        approval_session_id: None,
        decision_policy: None,
        approval: None,
        mcp: Vec::new(),
        project_scope: None,
        knowledge_tools: false,
        interactive: false,
        images: Vec::new(),
        stall_timeout: 60,
        wait_for_reset: false,
        max_budget: None,
        budget_owner: None,
        allow_unpriced_budget: false,
        auto_continues: 0,
        allow_edits: args.allow_edits,
        write_scope: None,
        check: parse_check(args.check.as_deref())?,
        check_is_explicit: args.check.is_some(),
        check_override: args.check.is_some(),
        check_approved_for_attempt: false,
        max_turns: args.max_turns,
        seconds: args.seconds,
        completion_budget: args.completion_budget,
    })?;
    let mut observer = |event| {
        if let Event::Tool {
            name,
            running: false,
            ..
        } = event
        {
            eprintln!("tool {}", cli::stderr_text(&name));
        }
    };
    tokio::select! {
        response = agent.run(&args.prompt, Vec::new(), &args.trace, &mut observer) => {
            println!("{}", cli::stdout_text(&response?.answer));
            Ok(())
        }
        _ = tokio::signal::ctrl_c() => bail!("task interrupted"),
    }
}

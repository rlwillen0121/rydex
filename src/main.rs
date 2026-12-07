mod admin;
mod agent;
mod app;
mod cli;
mod connections;
mod tuning;
mod knowledge;
mod library;
mod mcp;
mod model;
mod org;
mod outputs;
mod permissions;
mod prices;
mod projects;
mod run_store;
mod skills;
mod state;
mod team;
mod tools;
mod trace;
mod tui;
mod tui_view;
mod vault;
mod workers;
mod worktrees;

use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::Parser;

use crate::agent::{Agent, Event, Options};
use crate::app::parse_check;

#[derive(Parser)]
#[command(about = "Execute a single task with an explicit trace path")]
struct LegacyArgs {
    #[arg(long, default_value = ".")]
    workspace: PathBuf,
    #[arg(long, env = "HARNESS_BASE_URL")]
    base_url: String,
    #[arg(long, env = "HARNESS_MODEL")]
    model: String,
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
        return cli::main().await;
    }
    let args = LegacyArgs::parse();
    let agent = Agent::new(Options {
        workspace: args.workspace,
        base_url: args.base_url,
        model: args.model,
        effort: args.effort,
        key_env: None,
        connection_id: None,
        data_dir: None,
        team: None,
        role_slug: None,
        strict_delegation: false,
        instructions: String::new(),
        permissions: None,
        mcp: Vec::new(),
        interactive: false,
        images: Vec::new(),
        stall_timeout: 60,
        max_budget: None,
        allow_unpriced_budget: false,
        auto_continues: 0,
        allow_edits: args.allow_edits,
        write_scope: None,
        check: parse_check(args.check.as_deref())?,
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
            eprintln!("tool {name}");
        }
    };
    tokio::select! {
        response = agent.run(&args.prompt, Vec::new(), &args.trace, &mut observer) => {
            println!("{}", response?.answer);
            Ok(())
        }
        _ = tokio::signal::ctrl_c() => bail!("task interrupted"),
    }
}

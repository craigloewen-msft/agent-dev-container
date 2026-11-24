//! # agency-dev-container
//!
//! Runs AI agent CLIs (the [supported] agents, e.g. Claude Code) interactively in **agent
//! dev containers**: WSL containers, run through MXC, built from the workspace's
//! `devcontainer.json` and kept between runs.
//!
//! ```text
//! agency-dev-container <agent> [--agent <name> | --temporary] [--config <file>] [--rebuild] [--shell] [arguments...]
//! agency-dev-container --list-agents
//! agency-dev-container --delete-agent [<name>]
//! ```
//!
//! [`agents`] finds the workspace (the nearest folder with a `.devcontainer`, else the git
//! root, else the current folder), writes the supported agent's template definition if it
//! has none, builds it ([`devcontainer`], reading it with the `devcontainer-spec` crate) and
//! opens its container, recreating it (after asking) when the definition changed. The agent
//! uses the user's Windows config, shared live ([`HostConfig`]), and is told where its
//! definition is; when it changes during a run, the container is recreated (after asking)
//! and the agent continues the conversation.
//!
//! [`Sandbox`] runs a container through `mxc_sdk`'s WSLC backend with full network access,
//! sharing only the workspace, the definition's mounts and paths in the arguments, at their
//! WSL location ([`paths::container_path`]: `C:\src\app` → `/mnt/c/src/app`). WSLC has no
//! TTY yet, so [`Sandbox::run_interactive`] starts the agent under `agency-dev-container-pty-shim`, a
//! static Linux binary embedded in this executable by `build.rs` and mounted read-only
//! into the container; it allocates a pseudo-terminal and talks to the host over MXC's
//! stdio pipes (`agency-dev-container-protocol`), while the host console is switched to raw VT mode.
//!
//! `wslcsdk.dll` (produced by the `mxc-sdk` build) must ship next to `agency-dev-container.exe`.

#[cfg(not(windows))]
compile_error!("agency-dev-container runs on Windows");

mod agents;
mod config;
mod console;
mod containers;
mod devcontainer;
mod error;
mod git;
mod interactive;
mod nfs;
mod paths;
mod progress;
mod sandbox;
mod shim;
mod supported;
mod wsl;

use agents::{AgentArgs, Agents, Session};
use anyhow::{bail, Context};
use clap::{Args, CommandFactory, FromArgMatches, Parser};
use config::HostConfig;
use devcontainer::{Messages, CONFIG_ENV};
use owo_colors::OwoColorize;
use error::{Error, Result};
use sandbox::Sandbox;
use std::io::IsTerminal;
use std::path::Path;
use std::process::ExitCode;
use supported::Supported;

/// Runs AI agent CLIs in agent dev containers: WSL containers built from the workspace's
/// devcontainer.json and kept between runs.
#[derive(Debug, Parser)]
#[command(
    name = "agency-dev-container",
    bin_name = "agency-dev-container",
    version,
    arg_required_else_help = true,
    args_conflicts_with_subcommands = true,
    disable_help_subcommand = true,
    subcommand_value_name = "AGENT",
    subcommand_help_heading = "Agents"
)]
struct Cli {
    /// List the agent dev containers
    #[arg(long, conflicts_with = "delete_agent")]
    list_agents: bool,
    /// Delete agent dev container NAME (default: the current workspace's), not its folder
    #[arg(long, value_name = "NAME", num_args = 0..=1)]
    delete_agent: Option<Option<String>>,
}

/// The options of `agency-dev-container <agent>`.
#[derive(Debug, Args)]
struct RunArgs {
    #[command(flatten)]
    container: AgentArgs,
    /// Run bash instead of the agent
    #[arg(long)]
    shell: bool,
    /// Arguments for the agent (or bash)
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "ARGS")]
    args: Vec<String>,
}

/// The command line: [`Cli`], with a [`RunArgs`] subcommand per supported agent.
fn command() -> clap::Command {
    supported::ALL.iter().fold(Cli::command(), |cli, agent| {
        let run = RunArgs::augment_args(clap::Command::new(agent.name))
            .about(format!("Run {} in this folder's agent dev container", agent.title))
            .after_help(format!("Use `agency-dev-container {} -- --help` for {}'s own help.", agent.name, agent.program))
            .mut_arg("shell", |a| a.help(format!("Run bash instead of {}", agent.program)))
            .mut_arg("args", |a| a.help(format!("Arguments for {} (or bash)", agent.program)));
        cli.subcommand(run)
    })
}

fn main() -> ExitCode {
    let matches = command().get_matches();
    let result = match matches.subcommand() {
        Some((name, matches)) => {
            let agent = supported::find(name).expect("the subcommands are the supported agents");
            run(agent, RunArgs::from_arg_matches(matches).unwrap_or_else(|e| e.exit()))
        }
        None => {
            let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
            match cli.delete_agent {
                Some(name) => delete(name),
                None => list(),
            }
        }
    };
    match result {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(e) => {
            log(&format!("{} {e:#}", "error:".red().bold()));
            ExitCode::FAILURE
        }
    }
}

fn agents() -> Agents {
    Agents::new(Messages::new(log))
}

fn cwd() -> anyhow::Result<std::path::PathBuf> {
    std::env::current_dir().context("cannot determine the current directory")
}

fn list() -> anyhow::Result<i32> {
    match agents().table()? {
        Some(table) => {
            print!("{table}");
            println!();
            println!(
                "Running agency-dev-container <agent> in a folder resumes its agent dev container. Run one by name with \
                 agency-dev-container <agent> --agent <name>, delete one with agency-dev-container --delete-agent <name>."
            );
        }
        None => println!("No agent dev containers yet. Running agency-dev-container <agent> in a folder creates one for it."),
    }
    Ok(0)
}

fn delete(name: Option<String>) -> anyhow::Result<i32> {
    let agents = agents();
    let name = match name {
        Some(name) => name,
        None => {
            let cwd = cwd()?;
            let found = agents.workspace_agents(&cwd)?;
            match found.as_slice() {
                [] => bail!("{} has no agent dev container", cwd.display()),
                [agent] => agent.name.clone(),
                _ => {
                    let names: Vec<&str> = found.iter().map(|a| a.name.as_str()).collect();
                    bail!(
                        "{} has several agent dev containers ({}); name the one to delete",
                        cwd.display(),
                        names.join(", ")
                    )
                }
            }
        }
    };
    let agent = agents.delete(&name)?;
    if agent.folder.as_os_str().is_empty() {
        log(&format!("Deleted agent dev container '{name}'").green().to_string());
    } else {
        log(&format!(
            "{} (its folder {} and definition are untouched)",
            format!("Deleted agent dev container '{name}'").green(),
            agent.folder.display()
        ));
    }
    Ok(0)
}

/// Runs `agent` in this folder's agent dev container, and again (continuing) each time the
/// definition changed during the run and the container was recreated for it.
fn run(agent: &'static Supported, args: RunArgs) -> anyhow::Result<i32> {
    let cwd = cwd()?;
    let mut session = agents().up(agent, &args.container, &cwd)?;
    describe(agent, &session, &cwd);
    let mut code = run_in(agent, &session, &cwd, args.shell, args.args)?;
    // The agent may have changed its definition: apply it and carry on.
    while session.config_changed() && std::io::stdin().is_terminal() {
        log("The dev container definition changed during the session");
        session = session.refresh()?;
        if !session.rebuilt() {
            break;
        }
        let continued =
            if args.shell { Vec::new() } else { agent.continue_args.iter().map(|a| a.to_string()).collect() };
        code = run_in(agent, &session, &cwd, args.shell, continued)?;
    }
    Ok(code)
}

fn describe(agent: &Supported, session: &Session, cwd: &Path) {
    match session.agent() {
        None => log(&format!(
            "Using a temporary dev container; what you install outside the definition is gone when {} exits",
            agent.title
        )),
        Some(info) => {
            let name = &info.name;
            if session.is_new() && !session.rebuilt() {
                log(&format!("Creating agent dev container {} for {}", name.bold(), info.folder.display()));
            } else if !session.is_new() {
                log(&format!("Resuming agent dev container {}", name.bold()));
            }
            if !cwd.starts_with(&info.folder) {
                log(&format!("Agent {} works in {}, so it starts there", name.bold(), info.folder.display()));
            }
        }
    }
}

/// Runs `agent` (or `bash`) in `session`'s container, with the user's config for it.
fn run_in(agent: &Supported, session: &Session, cwd: &Path, shell: bool, args: Vec<String>) -> anyhow::Result<i32> {
    let sandbox = (agent.share_config)(session.sandbox(cwd)?);
    let (program, args) = if shell { ("bash", args) } else { (agent.program, (agent.add_hint)(hint(session)?, args)) };
    let argv: Vec<String> = std::iter::once(program.to_string()).chain(args).collect();
    let code = sandbox.run_interactive(&argv)?;
    let exited = format!("{program} exited with code {code}");
    let exited = if code == 0 { exited.green().to_string() } else { exited.yellow().to_string() };
    match session.agent() {
        None => log(&format!("{exited}; the temporary dev container was deleted")),
        Some(info) => log(&format!(
            "{exited}; agent dev container {} is stopped and kept for the next run",
            info.name.bold()
        )),
    }
    Ok(code)
}

/// Tells the agent about its dev container definition, so it can change its own environment.
fn hint(session: &Session) -> Result<String> {
    let config = paths::container_path(session.dev_container().config())?;
    let in_wsl = paths::wsl_path(&session.dev_container().config().to_string_lossy()).is_some();
    let mounts = if in_wsl {
        "mounts (type=bind, source = a path in this WSL distro, target = the same path; Windows folders as \
         source /mnt/<drive>/..., target the same)"
    } else {
        "mounts (type=bind, source = Windows path, target = its /mnt/<drive>/... path)"
    };
    Ok(format!(
        "You run in a dev container defined by {config} (also in ${CONFIG_ENV}), a standard devcontainer.json. \
         Packages you install directly last only until the container is recreated. To change your environment \
         for good, edit that file: features or postCreateCommand for tools, {mounts} for other host folders. \
         When you exit, the user is shown the \
         changes and asked to approve them (nothing in the file is used until they do) and to recreate the \
         container, and this conversation continues in it. Tell the user when you've changed it."
    ))
}

fn log(message: &str) {
    anstream::eprintln!("{message}");
}

//! # agent-dev-container
//!
//! Runs AI agent CLIs (the [supported] agents, e.g. Claude Code) interactively in dev
//! containers: temporary WSL containers, run through MXC, built from the workspace's
//! `devcontainer.json`.
//!
//! ```text
//! agent-dev-container <agent> [--config <file>] [--rebuild] [--shell] [arguments...]
//! agent-dev-container <agent> --attach [shell arguments...]
//! ```
//!
//! [`agents`] finds the workspace (the nearest folder with a `.devcontainer`, else the git
//! root, else the current folder), writes the supported agent's template definition if it
//! has none, builds it ([`devcontainer`], reading it with the `devcontainer-spec` crate) and
//! runs it in a fresh container, deleted when the run ends. The agent uses the user's
//! Windows config, shared live ([`HostConfig`]), and is told where its definition is; when
//! it changes during a run, the changes are reviewed after the run (after asking): approved,
//! the image is rebuilt (into the image store runs use) for the next run; declined, the
//! definition is restored. `--attach`
//! opens a shell in the container another run is running for the folder ([`attach`]).
//!
//! [`Sandbox`] runs a container through `mxc_sdk`'s WSLC backend with network access only to
//! a hard-coded allowlist (GitHub, npm, and each agent's own hosts, e.g. Anthropic's),
//! sharing only the workspace, the definition's mounts and paths in the arguments, at their
//! WSL location ([`paths::container_path`]: `C:\src\app` → `/mnt/c/src/app`). WSLC has no
//! TTY yet, so [`Sandbox::run_interactive`] starts the agent under `agent-dev-container-pty-shim`, a
//! static Linux binary embedded in this executable by `build.rs` and mounted read-only
//! into the container; it allocates a pseudo-terminal and talks to the host over MXC's
//! stdio pipes (`agent-dev-container-protocol`), while the host console is switched to raw VT mode.
//!
//! `wslcsdk.dll` (produced by the `mxc-sdk` build) must ship next to `agent-dev-container.exe`.

#[cfg(not(windows))]
compile_error!("agent-dev-container runs on Windows");

mod agents;
mod attach;
mod config;
mod console;
mod devcontainer;
mod error;
mod files;
mod git;
mod guard;
mod images;
mod interactive;
mod nfs;
mod paths;
mod progress;
mod sandbox;
mod shim;
mod supported;
#[cfg(test)]
mod tests;
mod wsl;

use agents::{AgentArgs, Agents, Change, Session};
use anyhow::Context;
use clap::{Args, CommandFactory, FromArgMatches, Parser};
use config::HostConfig;
use devcontainer::{Messages, CONFIG_ENV};
use error::{Error, Result};
use owo_colors::OwoColorize;
use sandbox::Sandbox;
use std::io::IsTerminal;
use std::path::Path;
use std::process::ExitCode;
use supported::Supported;

/// Runs AI agent CLIs in dev containers: temporary WSL containers built from the
/// workspace's devcontainer.json.
#[derive(Debug, Parser)]
#[command(
    name = "agent-dev-container",
    bin_name = "agent-dev-container",
    version,
    arg_required_else_help = true,
    subcommand_required = true,
    disable_help_subcommand = true,
    subcommand_value_name = "AGENT",
    subcommand_help_heading = "Agents"
)]
struct Cli {}

/// The options of `agent-dev-container <agent>`.
#[derive(Debug, Args)]
struct RunArgs {
    #[command(flatten)]
    container: AgentArgs,
    /// Run bash instead of the agent
    #[arg(long)]
    shell: bool,
    /// Open a shell in this folder's running dev container instead of starting one
    #[arg(long, conflicts_with_all = ["shell", "config", "rebuild"])]
    attach: bool,
    /// Arguments for the agent (or bash)
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "ARGS")]
    args: Vec<String>,
}

/// The command line: [`Cli`], with a [`RunArgs`] subcommand per supported agent.
fn command() -> clap::Command {
    supported::ALL.iter().fold(Cli::command(), |cli, agent| {
        let run = RunArgs::augment_args(clap::Command::new(agent.name))
            .about(format!("Run {} in a temporary dev container for this folder", agent.title))
            .after_help(format!("Use `agent-dev-container {} -- --help` for {}'s own help.", agent.name, agent.program))
            .mut_arg("shell", |a| a.help(format!("Run bash instead of {}", agent.program)))
            .mut_arg("attach", |a| {
                a.help(format!(
                    "Open a shell in the dev container another `agent-dev-container {}` runs for this folder",
                    agent.name
                ))
            })
            .mut_arg("args", |a| a.help(format!("Arguments for {} (or the shell)", agent.program)));
        cli.subcommand(run)
    })
}

fn main() -> ExitCode {
    let matches = command().get_matches();
    let (name, matches) = matches.subcommand().expect("a subcommand is required");
    let agent = supported::find(name).expect("the subcommands are the supported agents");
    let result = run(agent, RunArgs::from_arg_matches(matches).unwrap_or_else(|e| e.exit()));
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

/// Runs `agent` in a temporary dev container for this folder. If the definition changed
/// during the run, the change is reviewed and built for the next run (or discarded).
fn run(agent: &'static Supported, args: RunArgs) -> anyhow::Result<i32> {
    let cwd = cwd()?;
    if args.attach {
        return Ok(attach::attach(agent.name, &cwd, &args.args, log)?);
    }
    let session = agents().up(agent, &args.container, &cwd)?;
    log(&format!(
        "Using a temporary dev container; what you install outside the definition is gone when {} exits",
        agent.title
    ));
    let code = run_in(agent, &session, &cwd, args.shell, args.args)?;
    if std::io::stdin().is_terminal() && session.config_changed() {
        log("The dev container definition or a file its image is built from changed during the session");
        let config = session.dev_container().config().display().to_string();
        match session.apply_change()? {
            Change::Built => log(&format!(
                "{}",
                format!(
                    "The dev container is rebuilt with the new definition, ready for the next run of {}",
                    agent.title
                )
                .green()
            )),
            Change::Discarded => log(&format!("Discarded the change; {config} is back to the approved version")),
            Change::NotUsed => log(&format!(
                "The change isn't used. {config} is back to the approved version, but some files its image build \
                 reads aren't, as they can be your work; undo what you don't want, or you're asked again next time"
            )),
            Change::Unchanged => log("Nothing that affects the container changed"),
            Change::NotReviewed => {}
        }
    }
    Ok(code)
}

/// Runs `agent` (or `bash`) in `session`'s container, with the user's config for it.
fn run_in(agent: &Supported, session: &Session, cwd: &Path, shell: bool, args: Vec<String>) -> anyhow::Result<i32> {
    let sandbox = (agent.share_config)(session.sandbox(cwd)?).allow_hosts(agent.hosts);
    let (sandbox, program, args) = if shell {
        (sandbox, "bash", args)
    } else {
        let (sandbox, args) = (agent.add_hint)(hint(session)?, sandbox, args);
        (sandbox.setup(&agent.installed_check(session.dev_container().config())), agent.program, args)
    };
    let argv: Vec<String> = std::iter::once(program.to_string()).chain(args).collect();
    let code = sandbox.run_interactive(&argv)?;
    let exited = format!("{program} exited with code {code}");
    let exited = if code == 0 { exited.green().to_string() } else { exited.yellow().to_string() };
    log(&format!("{exited}; the temporary dev container was deleted"));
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
         Packages you install directly last only until you exit. To change your environment \
         for good, edit that file: features or postCreateCommand for tools, {mounts} for other host folders, \
         mounts with type=volume (source = a volume name, target = a container path) to keep a folder such as \
         node_modules across runs without sharing it. \
         When you exit, the user is shown the \
         changes and asked to approve them (nothing in the file is used until they do); if they approve, \
         the container image is rebuilt from it for their next run. Tell the user when you've changed it, \
         and that they need to exit and start again to use it. \
         Every .git folder and bare repository is read-only: git status, diff, log and blame work, but you can't \
         commit, stage, stash, switch branches or change git config. Leave your changes in the working tree for the user."
    ))
}

fn log(message: &str) {
    anstream::eprintln!("{message}");
}

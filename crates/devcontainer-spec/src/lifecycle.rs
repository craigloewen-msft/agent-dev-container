use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The lifecycle stages, in the order they run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LifecycleStage {
    OnCreate,
    UpdateContent,
    PostCreate,
    PostStart,
    PostAttach,
}

impl LifecycleStage {
    pub const ALL: [LifecycleStage; 5] =
        [Self::OnCreate, Self::UpdateContent, Self::PostCreate, Self::PostStart, Self::PostAttach];

    /// The property it's set with, e.g. `postCreateCommand`.
    pub fn property(self) -> &'static str {
        match self {
            Self::OnCreate => "onCreateCommand",
            Self::UpdateContent => "updateContentCommand",
            Self::PostCreate => "postCreateCommand",
            Self::PostStart => "postStartCommand",
            Self::PostAttach => "postAttachCommand",
        }
    }

    /// Whether it runs once, when the container is created (rather than on every start or
    /// attach).
    pub fn on_create(self) -> bool {
        matches!(self, Self::OnCreate | Self::UpdateContent | Self::PostCreate)
    }
}

/// A lifecycle command: a string runs in a shell, an array runs without one, and an object
/// runs each of its named commands (in parallel, per the spec).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LifecycleCommand {
    Shell(String),
    Exec(Vec<String>),
    Parallel(BTreeMap<String, LifecycleCommand>),
}

impl LifecycleCommand {
    /// The command as POSIX shell snippets, one per command to run (an object gives
    /// several; empty commands give none). A string becomes `/bin/sh -c '...'`.
    pub fn to_shell(&self) -> Vec<String> {
        match self {
            Self::Shell(s) if s.trim().is_empty() => Vec::new(),
            Self::Shell(s) => vec![format!("/bin/sh -c {}", shell_quote(s))],
            Self::Exec(argv) if argv.is_empty() => Vec::new(),
            Self::Exec(argv) => vec![argv.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ")],
            Self::Parallel(commands) => commands.values().flat_map(Self::to_shell).collect(),
        }
    }
}

/// `arg` quoted for a POSIX shell (unchanged when it needs no quoting).
pub fn shell_quote(arg: &str) -> String {
    let safe = !arg.is_empty() && arg.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./=:,+@%".contains(&b));
    if safe {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

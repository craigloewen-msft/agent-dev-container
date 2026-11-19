use std::path::PathBuf;

/// Errors returned by hannibal.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// MXC rejected the request or could not start the container.
    #[error("{}", describe_mxc(.0))]
    Mxc(#[from] mxc_sdk::v1::Error),

    /// The sandbox configuration can't be expressed as an MXC request.
    #[error("invalid sandbox configuration: {0}")]
    Config(String),

    /// A file hannibal needs is missing.
    #[error("{what} not found (looked in {})", list(.searched))]
    Missing { what: &'static str, searched: Vec<PathBuf> },

    /// The container ran past its configured timeout and was stopped.
    #[error("the container timed out and was stopped")]
    TimedOut,

    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    pub(crate) fn io(context: impl Into<String>, source: std::io::Error) -> Self {
        Error::Io { context: context.into(), source }
    }
}

fn describe_mxc(e: &mxc_sdk::v1::Error) -> String {
    match &e.remediation {
        Some(fix) => format!("{e} (fix: {fix})"),
        None => e.to_string(),
    }
}

fn list(paths: &[PathBuf]) -> String {
    paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")
}

/// Errors returned by hannibal.
///
/// Each message includes its underlying cause, so it is complete on its own; no
/// `source()` is exposed, which keeps error-chain printers (e.g. `anyhow`'s `{:#}`)
/// from repeating it.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// MXC rejected the request or could not start the container.
    #[error("{}", describe_mxc(.0))]
    Mxc(mxc_sdk::v1::Error),

    /// The sandbox configuration can't be expressed as an MXC request.
    #[error("invalid sandbox configuration: {0}")]
    Config(String),

    /// An agent operation failed (e.g. the agent doesn't exist or is already running).
    #[error("{0}")]
    Agent(String),

    /// A dev container definition is invalid, or building its image failed.
    #[error("{0}")]
    DevContainer(String),

    /// Installing or updating a [`Tool`](crate::tools::Tool) failed.
    #[error("{0}")]
    Tool(String),

    /// The container ran past its timeout and was stopped.
    #[error("the container timed out and was stopped")]
    TimedOut,

    #[error("{context}: {error}")]
    Io { context: String, error: std::io::Error },
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl From<mxc_sdk::v1::Error> for Error {
    fn from(e: mxc_sdk::v1::Error) -> Self {
        Error::Mxc(e)
    }
}

impl From<devcontainer_spec::Error> for Error {
    fn from(e: devcontainer_spec::Error) -> Self {
        Error::DevContainer(e.to_string())
    }
}

impl Error {
    pub(crate) fn io(context: impl Into<String>, error: std::io::Error) -> Self {
        Error::Io { context: context.into(), error }
    }
}

fn describe_mxc(e: &mxc_sdk::v1::Error) -> String {
    match &e.remediation {
        Some(fix) => format!("{e} (fix: {fix})"),
        None => e.to_string(),
    }
}

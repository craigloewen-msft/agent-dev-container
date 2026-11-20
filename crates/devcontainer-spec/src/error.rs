/// Errors from reading definitions and Features.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// A definition, Feature or image label is invalid.
    #[error("{0}")]
    Invalid(String),

    /// Fetching a Feature from a registry failed.
    #[error("fetching feature {reference}: {message}")]
    Fetch { reference: String, message: String },

    #[error("{context}: {error}")]
    Io { context: String, error: std::io::Error },
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    pub(crate) fn io(context: impl Into<String>, error: std::io::Error) -> Self {
        Error::Io { context: context.into(), error }
    }
}

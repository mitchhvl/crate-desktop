use std::time::Duration;

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Every failure the engine can report. `Display` is written for the person using
/// the app, not for a developer: it ends up verbatim in the UI.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(String),
    #[error("{0} not found")]
    NotFound(&'static str),
    #[error("Cancelled")]
    Cancelled,
    #[error("{0} is not installed. Open Settings → Tools to install it.")]
    ToolMissing(&'static str),
    #[error("{message}")]
    Tool { message: String, log: String },
    #[error("{0}")]
    NoMatch(String),
    #[error("{service}: {message}")]
    Auth { service: &'static str, message: String },
    /// The site does not know the user any more, whatever the dates in the cookies say.
    #[error("{0} does not accept your sign-in any more. Sign in again under Accounts → {0}.")]
    SignedOut(&'static str),
    #[error("{service} is turning Crate away because of too many requests. Try again in {}.", about(*retry_after))]
    RateLimited { service: &'static str, retry_after: Option<Duration> },
    #[error("{service}: {message}")]
    Http { service: &'static str, status: Option<u16>, message: String },
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{0}")]
    Vault(String),
    /// There is nowhere to save to, so nothing in the same job can succeed either.
    #[error("{0}")]
    Folder(String),
}

/// What a failure says about the next question to the same service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Blame {
    /// Nothing: it was about this one thing.
    One,
    /// Once does not mean much, but if it goes on like this there is no point in going on.
    Unclear,
    /// The answer would be the same.
    All,
}

/// How long something will take, in round numbers.
pub fn about(wait: Option<Duration>) -> String {
    match wait.map_or(60, |w| w.as_secs()) {
        0..45 => "a moment".into(),
        45..90 => "a minute".into(),
        seconds @ 90..5400 => format!("about {} minutes", (seconds + 30) / 60),
        seconds => format!("about {} hours", (seconds + 1800) / 3600),
    }
}

impl Error {
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }

    pub fn io(context: impl Into<String>) -> impl FnOnce(std::io::Error) -> Self {
        let context = context.into();
        move |source| Self::Io { context, source }
    }

    /// Wrap a transport error. The URL is dropped on purpose: it may carry
    /// query parameters that do not belong in a log or an error message.
    pub fn http(service: &'static str) -> impl FnOnce(reqwest::Error) -> Self {
        move |err| {
            let err = err.without_url();
            let message = if err.is_timeout() {
                "the request timed out".to_owned()
            } else if err.is_connect() {
                "could not connect (is the internet connection up?)".to_owned()
            } else if err.is_decode() {
                "sent a response Crate does not understand".to_owned()
            } else {
                err.to_string()
            };
            Self::Http { service, status: err.status().map(|s| s.as_u16()), message }
        }
    }

    /// Worth trying again without the user changing anything.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::RateLimited { .. } => true,
            Self::Http { status, .. } => status.is_none_or(|s| s >= 500 || s == 408),
            Self::Tool { message, log } => looks_transient(message) || log.lines().rev().take(6).any(looks_transient),
            _ => false,
        }
    }

    /// Is there any point in asking the same service something else?
    pub fn blame(&self) -> Blame {
        match self {
            Self::SignedOut(_)
            | Self::RateLimited { .. }
            | Self::ToolMissing(_)
            | Self::Vault(_)
            | Self::Folder(_)
            | Self::Cancelled => Blame::All,
            Self::Invalid(_)
            | Self::NotFound(_)
            | Self::NoMatch(_)
            | Self::Http { status: Some(400 | 404 | 410 | 422), .. } => Blame::One,
            Self::Auth { .. } | Self::Http { .. } | Self::Tool { .. } | Self::Io { .. } => Blame::Unclear,
        }
    }

    /// Extra diagnostics for the "show details" fold-out, if there are any.
    pub fn log(&self) -> Option<&str> {
        match self {
            Self::Tool { log, .. } if !log.is_empty() => Some(log),
            _ => None,
        }
    }
}

fn looks_transient(line: &str) -> bool {
    const HINTS: [&str; 13] = [
        // YouTube now and then refuses an address it has only just handed out. Asking
        // for a new one helps.
        "http error 403",
        "timed out",
        "timeout",
        "connection reset",
        "connection aborted",
        "connection refused",
        "temporary failure",
        "network is unreachable",
        "incomplete read",
        "stalled",
        "http error 5",
        "remote end closed",
        "unable to connect",
    ];
    let line = line.to_ascii_lowercase();
    HINTS.iter().any(|hint| line.contains(hint))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_are_told_in_round_numbers() {
        let tell = |seconds| about(Some(Duration::from_secs(seconds)));
        let told = [3, 50, 95, 599, 3600, 7300].map(tell);
        assert_eq!(
            told,
            ["a moment", "a minute", "about 2 minutes", "about 10 minutes", "about 60 minutes", "about 2 hours"]
        );
    }

    #[test]
    fn transient_errors_are_recognised() {
        let tool = |m: &str| Error::Tool { message: m.into(), log: String::new() };
        assert!(tool("ERROR: HTTP Error 503: Service Unavailable").is_transient());
        assert!(tool("ERROR: The read operation timed out").is_transient());
        assert!(tool("ERROR: unable to download video data: HTTP Error 403: Forbidden").is_transient());
        assert!(!tool("ERROR: Video unavailable").is_transient());
        assert!(!Error::Cancelled.is_transient());
        assert!(!Error::Http { service: "x", status: Some(404), message: String::new() }.is_transient());
        assert!(Error::Http { service: "x", status: Some(502), message: String::new() }.is_transient());
    }
}

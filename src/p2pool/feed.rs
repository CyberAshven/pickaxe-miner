//! Where P2Pool's release files come from: a feed that gives the bytes of a
//! URL, so the release code reads GitHub in production and a fake in tests,
//! and a rate limit reads as a wait rather than a failure.
use crate::http;
use std::time::Duration;

/// The wait for each step of a GitHub request.
const TIMEOUT: Duration = Duration::from_secs(30);
/// The shortest wait after a rate limit, and the longest.
const MIN_WAIT: Duration = Duration::from_secs(60);
const MAX_WAIT: Duration = Duration::from_secs(6 * 60 * 60);

/// Why a feed gave no bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedError {
    /// GitHub asks to wait this long before the next request.
    RateLimited(Duration),
    Failed(String),
}

impl std::fmt::Display for FeedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RateLimited(wait) => {
                write!(f, "GitHub rate limit: try again in {} s", wait.as_secs())
            }
            Self::Failed(text) => f.write_str(text),
        }
    }
}

impl From<FeedError> for String {
    fn from(error: FeedError) -> String {
        error.to_string()
    }
}

/// A source of release files.
pub trait Feed: Send + Sync {
    /// The body of `url`, at most `limit` bytes.
    fn get(&self, url: &str, accept: &str, limit: usize) -> Result<Vec<u8>, FeedError>;
}

/// GitHub itself, through Pickaxe's own HTTP client (and its proxy setting).
pub struct GitHub;

impl Feed for GitHub {
    fn get(&self, url: &str, accept: &str, limit: usize) -> Result<Vec<u8>, FeedError> {
        let response = http::get(url, accept, limit, TIMEOUT).map_err(FeedError::Failed)?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        if let Some(wait) = rate_limit_wait(
            response.status,
            response.header("retry-after"),
            response.header("x-ratelimit-remaining"),
            response.header("x-ratelimit-reset"),
            now,
        ) {
            return Err(FeedError::RateLimited(wait));
        }
        response.ok(url).map_err(FeedError::Failed)
    }
}

/// How long to wait when `status` is GitHub's rate limit (403 or 429), from
/// `Retry-After`, else from the reset time once no requests remain; at
/// least 60 s and at most 6 h. `None` for any other answer. A 429 that says
/// nothing waits the least.
pub fn rate_limit_wait(
    status: u16,
    retry_after: Option<&str>,
    remaining: Option<&str>,
    reset: Option<&str>,
    now: u64,
) -> Option<Duration> {
    if status != 403 && status != 429 {
        return None;
    }
    let number = |text: Option<&str>| text.and_then(|text| text.trim().parse::<u64>().ok());
    let mut seconds = number(retry_after);
    if seconds.is_none() && number(remaining) == Some(0) {
        seconds = number(reset).map(|reset| reset.saturating_sub(now));
    }
    if status == 403 && seconds.is_none() {
        return None;
    }
    let seconds = seconds.unwrap_or(0);
    Some(Duration::from_secs(seconds).clamp(MIN_WAIT, MAX_WAIT))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// A feed that serves what it was given and notes each request.
    pub(crate) struct FakeFeed {
        answers: HashMap<String, Result<Vec<u8>, FeedError>>,
        requests: Mutex<Vec<String>>,
    }

    impl FakeFeed {
        pub(crate) fn new() -> Self {
            Self {
                answers: HashMap::new(),
                requests: Mutex::new(Vec::new()),
            }
        }

        pub(crate) fn with(mut self, url: &str, body: impl Into<Vec<u8>>) -> Self {
            self.answers.insert(url.to_owned(), Ok(body.into()));
            self
        }

        pub(crate) fn with_error(mut self, url: &str, error: FeedError) -> Self {
            self.answers.insert(url.to_owned(), Err(error));
            self
        }

        /// The URLs asked for so far, in order.
        pub(crate) fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Feed for FakeFeed {
        fn get(&self, url: &str, _accept: &str, limit: usize) -> Result<Vec<u8>, FeedError> {
            self.requests.lock().unwrap().push(url.to_owned());
            match self.answers.get(url) {
                Some(Ok(body)) if body.len() > limit => {
                    Err(FeedError::Failed(format!("{url}: over {limit} bytes")))
                }
                Some(answer) => answer.clone(),
                None => Err(FeedError::Failed(format!("{url}: HTTP 404"))),
            }
        }
    }

    use std::time::Duration;

    #[test]
    fn rate_limit_wait_reads_retry_after_then_the_reset_time() {
        let secs = Duration::from_secs;
        assert_eq!(
            rate_limit_wait(429, Some("120"), None, None, 0),
            Some(secs(120))
        );
        assert_eq!(
            rate_limit_wait(403, None, Some("0"), Some("1000"), 400),
            Some(secs(600))
        );
        assert_eq!(
            rate_limit_wait(403, None, Some("12"), Some("1000"), 400),
            None
        );
        assert_eq!(
            rate_limit_wait(429, Some("5"), None, None, 0),
            Some(secs(60))
        );
        assert_eq!(
            rate_limit_wait(429, Some("999999"), None, None, 0),
            Some(secs(21600))
        );
        assert_eq!(rate_limit_wait(429, None, None, None, 0), Some(secs(60)));
        assert_eq!(
            rate_limit_wait(429, None, Some("0"), Some("garbled"), 400),
            Some(secs(60))
        );
        assert_eq!(
            rate_limit_wait(403, None, Some("0"), Some("garbled"), 400),
            None
        );
        assert_eq!(rate_limit_wait(200, Some("120"), None, None, 0), None);
    }
}

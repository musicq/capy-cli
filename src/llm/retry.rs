//! Asking again: which failed requests may work in a moment, how long to wait before each try, and when to give up.
//!
//! The adapters say what went wrong ([`Trouble`]). The agent waits and sends the request again (agent.rs), for a
//! thread's own requests, for sub-agents and for the summary of a compaction alike. The text about it is made here, so
//! that every client says the same.

use std::hash::{BuildHasher, RandomState};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

/// The waits before each further try, in seconds: about 13 minutes in all. A short overload is over after the first
/// ones, and most longer ones, or a network that is gone, after some of the others
const WAITS: [u64; 10] = [2, 5, 10, 20, 40, 60, 90, 120, 180, 240];
/// How much longer or shorter each wait may be, in percent, so that not everybody comes back at the same moment
const SPREAD: f64 = 20.0;
/// A server that wants a longer wait than this isn't waited for
const LONGEST: Duration = Duration::from_secs(10 * 60);
/// Every wait takes this many milliseconds. For tests that run the binary with the scripted model (docs/testing.md)
const ENV_WAIT: &str = "CAPY_TEST_LLM_RETRY_MS";

/// Why a request failed that may work in a moment
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Overloaded,
    RateLimit,
    /// With the HTTP status, if there was one
    Server(Option<u16>),
    /// It didn't answer in time
    Slow,
    CantConnect,
    /// The connection broke
    Lost,
}

/// An error that may pass. As text it is what happened, in full
#[derive(Debug)]
pub struct Trouble {
    pub kind: Kind,
    /// The provider as the user knows it
    pub who: String,
    pub message: String,
    /// The details in a few words, for the one who is told that capy gave up: "529: Overloaded"
    pub detail: Option<String>,
    /// How long the server wants to be left alone
    pub after: Option<Duration>,
    pub source: Option<reqwest::Error>,
}

impl std::fmt::Display for Trouble {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Trouble {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.as_ref().map(|e| e as _)
    }
}

impl Trouble {
    /// "Claude is overloaded"
    pub fn reason(&self) -> String {
        let who = &self.who;
        match self.kind {
            Kind::Overloaded => format!("{who} is overloaded"),
            Kind::RateLimit => format!("{who}'s rate limit is reached"),
            Kind::Server(Some(status)) => format!("{who} had a server error ({status})"),
            Kind::Server(None) => format!("{who} had a server error"),
            Kind::Slow => format!("{who} took too long to answer"),
            Kind::CantConnect => format!("Can't reach {who}"),
            Kind::Lost => format!("The connection to {who} was lost"),
        }
    }
}

/// The trouble, if the error is one that may pass
pub fn trouble(error: &anyhow::Error) -> Option<&Trouble> {
    error.downcast_ref()
}

/// The provider's name in a sentence. People say Claude, not Anthropic
pub fn display_name(provider: &str) -> &str {
    match provider {
        "anthropic" => "Claude",
        "deepseek" => "DeepSeek",
        other => other,
    }
}

/// The wait before the next try, as clients show it
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryInfo {
    /// What went wrong, the provider included: "Claude is overloaded"
    pub reason: String,
    /// From now on until the next try
    pub wait_ms: u64,
    /// Which try that is, from 1
    pub attempt: u32,
    /// So many there will be before capy gives up
    pub of: u32,
}

impl RetryInfo {
    pub fn wait(&self) -> Duration {
        Duration::from_millis(self.wait_ms)
    }
}

/// "10 s", "1 min 30 s"
pub fn in_words(time: Duration) -> String {
    let seconds = time.as_millis().div_ceil(1000);
    match (seconds / 60, seconds % 60) {
        (0, s) => format!("{s} s"),
        (m, 0) => format!("{m} min"),
        (m, s) => format!("{m} min {s} s"),
    }
}

/// capy doesn't try any more. The text is for the user
#[derive(Debug)]
pub struct GaveUp(String);

impl std::fmt::Display for GaveUp {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GaveUp {}

/// The tries of one request
#[derive(Debug, Default)]
pub struct Tries {
    made: usize,
}

impl Tries {
    /// What to wait for before the next try, or that there is none
    pub fn next(&mut self, trouble: &Trouble) -> Result<RetryInfo, GaveUp> {
        let detail = match &trouble.detail {
            Some(detail) => format!(" ({detail})"),
            None => String::new(),
        };
        let reason = trouble.reason();
        if let Some(after) = trouble.after.filter(|after| *after > LONGEST) {
            let minutes = after.as_secs().div_ceil(60);
            return Err(GaveUp(format!(
                "{reason}, and it wants no other try for {minutes} minutes{detail}"
            )));
        }
        let Some(&seconds) = WAITS.get(self.made) else {
            let tries = WAITS.len();
            return Err(GaveUp(format!(
                "{reason}, and {tries} more tries didn't help{detail}"
            )));
        };
        self.made += 1;
        let own = own_wait(seconds, random());
        // Not sooner than the server wants
        let wait = own.max(trouble.after.unwrap_or_default());
        Ok(RetryInfo {
            reason,
            wait_ms: wait.as_millis() as u64,
            attempt: self.made as u32,
            of: WAITS.len() as u32,
        })
    }
}

fn own_wait(seconds: u64, random: f64) -> Duration {
    let fixed = std::env::var(ENV_WAIT)
        .ok()
        .filter(|_| std::env::var_os(super::scripted::ENV).is_some());
    if let Some(ms) = fixed.and_then(|ms| ms.parse().ok()) {
        return Duration::from_millis(ms);
    }
    let factor = 1.0 + SPREAD / 100.0 * (2.0 * random - 1.0);
    // Capy's own tests don't wait for seconds
    let unit = if cfg!(test) { 0.001 } else { 1.0 };
    Duration::from_secs_f64(seconds as f64 * factor * unit)
}

/// From 0 to 1. The keys of std's hash maps are random, which is good enough here
fn random() -> f64 {
    RandomState::new().hash_one(0) as f64 / u64::MAX as f64
}

/// A moment in the future by two clocks. The first one stands still while a laptop sleeps: whoever opens it again
/// doesn't wait for the rest of a time that is long over
#[derive(Debug, Clone, Copy)]
pub struct Until {
    awake: Instant,
    clock: SystemTime,
}

impl Until {
    pub fn after(wait: Duration) -> Self {
        Self {
            awake: Instant::now() + wait,
            clock: SystemTime::now() + wait,
        }
    }

    pub fn left(&self) -> Duration {
        let awake = self.awake.saturating_duration_since(Instant::now());
        let clock = self.clock.duration_since(SystemTime::now());
        awake.min(clock.unwrap_or_default())
    }

    /// Sleep until then
    pub async fn reached(&self) {
        loop {
            let left = self.left();
            if left.is_zero() {
                return;
            }
            // In steps, to see that the clock went on
            tokio::time::sleep(left.min(Duration::from_secs(1))).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trouble(kind: Kind) -> Trouble {
        Trouble {
            kind,
            who: "Claude".into(),
            message: "raw".into(),
            detail: Some("529: Overloaded".into()),
            after: None,
            source: None,
        }
    }

    #[test]
    fn it_tries_ten_times_and_says_what_it_did() {
        let mut tries = Tries::default();
        let trouble = trouble(Kind::Overloaded);
        for attempt in 1..=10 {
            let retry = tries.next(&trouble).unwrap();
            assert_eq!((retry.attempt, retry.of), (attempt, 10));
            assert_eq!(retry.reason, "Claude is overloaded");
        }
        assert_eq!(
            tries.next(&trouble).unwrap_err().to_string(),
            "Claude is overloaded, and 10 more tries didn't help (529: Overloaded)"
        );
    }

    #[test]
    fn the_servers_wait_is_respected() {
        let mut trouble = trouble(Kind::RateLimit);
        trouble.after = Some(Duration::from_secs(90));
        let retry = Tries::default().next(&trouble).unwrap();
        assert_eq!(retry.wait(), Duration::from_secs(90));
        // Shorter than capy's own
        trouble.after = Some(Duration::ZERO);
        assert!(Tries::default().next(&trouble).unwrap().wait_ms > 0);
        trouble.after = Some(Duration::from_secs(3601));
        trouble.detail = None;
        assert_eq!(
            Tries::default().next(&trouble).unwrap_err().to_string(),
            "Claude's rate limit is reached, and it wants no other try for 61 minutes"
        );
    }

    #[test]
    fn waits_grow_and_are_never_quite_the_same() {
        assert!(WAITS.is_sorted());
        let unit = Duration::from_millis(1);
        assert_eq!(own_wait(10, 0.0), 8 * unit);
        assert_eq!(own_wait(10, 0.5), 10 * unit);
        assert_eq!(own_wait(10, 1.0), 12 * unit);
        let all: Vec<f64> = (0..20).map(|_| random()).collect();
        assert!(all.iter().all(|r| (0.0..=1.0).contains(r)));
        assert!(all.iter().any(|r| *r != all[0]));
    }

    #[test]
    fn times_in_words() {
        let words = |ms| in_words(Duration::from_millis(ms));
        assert_eq!(words(0), "0 s");
        assert_eq!(words(9_001), "10 s");
        assert_eq!(words(60_000), "1 min");
        assert_eq!(words(90_000), "1 min 30 s");
    }

    #[tokio::test]
    async fn a_time_that_passed_while_the_machine_slept_is_over() {
        let hour = Duration::from_secs(3600);
        let mut until = Until::after(hour);
        assert!(until.left() > hour / 2);
        until.clock = SystemTime::now() - hour;
        assert_eq!(until.left(), Duration::ZERO);
        until.reached().await;
        // Somebody set the clock back
        until = Until::after(Duration::ZERO);
        until.clock = SystemTime::now() + hour;
        until.reached().await;
    }
}

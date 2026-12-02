//! Retry policy shared by provider adapters.
//!
//! Adapters retry transient failures that happen before any output streamed: transient HTTP
//! statuses, transport errors, and transient in-stream errors that some APIs send after an HTTP
//! 200. A failure after output is terminal, so visible text and tool calls are never duplicated.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio_util::sync::CancellationToken;

use crate::event::AssistantMessageEvent;

/// First retry delay; each further attempt doubles it, up to the policy's maximum.
pub const RETRY_BASE_DELAY: Duration = Duration::from_millis(250);
/// A server's `Retry-After` is honoured up to this long; a longer wait fails instead.
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

/// How often and how long to retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Retries after the first attempt; 2 means at most three attempts.
    pub max_retries: u32,
    /// Cap for the exponential delay.
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self { max_retries: 2, max_delay: Duration::from_secs(1) }
    }
}

impl RetryPolicy {
    pub fn none() -> Self {
        Self { max_retries: 0, max_delay: Duration::ZERO }
    }

    /// Whether the failed attempt `attempt` (counting from 0) may be retried.
    pub fn allows(&self, attempt: u32) -> bool {
        attempt < self.max_retries
    }

    pub fn max_attempts(&self) -> u32 {
        self.max_retries + 1
    }

    /// Delay before retrying failed attempt `attempt`. A `Retry-After` hint wins when present.
    pub fn delay(&self, attempt: u32, retry_after: Option<Duration>) -> Duration {
        if let Some(hint) = retry_after {
            return hint.min(MAX_RETRY_AFTER);
        }
        if self.max_delay.is_zero() {
            return Duration::ZERO;
        }
        let factor = 2u32.saturating_pow(attempt.min(16));
        RETRY_BASE_DELAY.min(self.max_delay).saturating_mul(factor).min(self.max_delay)
    }

    /// The `retry` event announcing a repeat of failed attempt `attempt`.
    pub fn event(&self, attempt: u32, delay: Duration, reason: &str) -> AssistantMessageEvent {
        let next = attempt + 2;
        let max_attempts = self.max_attempts();
        let suffix = if delay.is_zero() { String::new() } else { format!(" in {}", format_seconds(delay)) };
        AssistantMessageEvent::Retry {
            attempt: next,
            max_attempts,
            delay_ms: u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
            message: format!("Retrying provider request {next}/{max_attempts} after {reason}{suffix}."),
        }
    }
}

fn format_seconds(delay: Duration) -> String {
    let seconds = delay.as_secs_f64();
    if seconds.fract() == 0.0 { format!("{seconds:.0}s") } else { format!("{seconds}s") }
}

/// HTTP statuses that are worth retrying.
pub fn is_transient_status(status: u16) -> bool {
    matches!(status, 408 | 409 | 425 | 429) || status >= 500
}

/// A 429 whose body says the quota or balance is used up: retrying cannot help.
pub fn is_quota_exhausted(body: &str) -> bool {
    const MARKERS: [&str; 8] = [
        "gousagelimiterror",
        "freeusagelimiterror",
        "monthly usage limit reached",
        "available balance",
        "insufficient_quota",
        "out of budget",
        "quota exceeded",
        "billing",
    ];
    let body = body.to_lowercase();
    MARKERS.iter().any(|marker| body.contains(marker))
}

/// Whether an HTTP failure should be retried, given the response body.
pub fn should_retry_status(status: u16, body: &str) -> bool {
    is_transient_status(status) && !(status == 429 && is_quota_exhausted(body))
}

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// The seconds since 1970 of an HTTP date in the form servers send:
/// `Sun, 06 Nov 1994 08:49:37 GMT`.
fn http_date(value: &str) -> Option<u64> {
    let fields: Vec<&str> = value.split_whitespace().collect();
    let [_, day, month, year, time, "GMT"] = fields.as_slice() else { return None };
    let day: u64 = day.parse().ok()?;
    let month = MONTHS.iter().position(|name| name == month)? as u64 + 1;
    let year: u64 = year.parse().ok()?;
    let mut clock = time.split(':').map(|part| part.parse::<u64>().ok());
    let (hour, minute, second) = (clock.next()??, clock.next()??, clock.next()??);
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let days_in_month = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if !(1..=days_in_month).contains(&day) || !(1970..=9999).contains(&year) || hour > 23 || minute > 59 || second > 60 || clock.next().is_some() {
        return None;
    }
    // Days since 1970-01-01, counting years from March so that a leap day is a year's last day.
    let (year, month) = if month <= 2 { (year - 1, month + 9) } else { (year, month - 3) };
    let (era, year_of_era) = (year / 400, year % 400);
    let day_of_year = (153 * month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = (era * 146_097 + day_of_era).checked_sub(719_468)?;
    Some(days * 86_400 + hour * 3600 + minute * 60 + second)
}

/// Parse a `Retry-After` header: a number of seconds, or a date, which means from now until
/// then. A date that has passed means no wait.
pub fn parse_retry_after(value: &str) -> Option<Duration> {
    parse_retry_after_at(value, SystemTime::now())
}

fn parse_retry_after_at(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<f64>() {
        // A number too large for an f64 parses to infinity (Rust `f64::from_str`), not an
        // error; that is still the longest wait there is, not a reason to fail, the same as
        // a merely very large finite one. NaN and a negative number are not a wait at all.
        return match seconds {
            seconds if seconds.is_nan() || seconds < 0.0 => None,
            seconds => Some(Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX)),
        };
    }
    let then = http_date(value)?;
    let now = now.duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(Duration::from_secs(then.saturating_sub(now)))
}

/// Sleep for `delay` unless cancelled first. Returns false when cancelled.
pub async fn sleep_unless_cancelled(delay: Duration, signal: &CancellationToken) -> bool {
    if signal.is_cancelled() {
        return false;
    }
    if delay.is_zero() {
        return true;
    }
    tokio::select! {
        biased;
        () = signal.cancelled() => false,
        () = tokio::time::sleep(delay) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exponential_delay_is_capped() {
        let policy = RetryPolicy { max_retries: 5, max_delay: Duration::from_secs(1) };
        let delays: Vec<_> = (0..4).map(|attempt| policy.delay(attempt, None).as_millis()).collect();
        assert_eq!(delays, [250, 500, 1000, 1000]);
        assert_eq!(RetryPolicy::none().delay(3, None), Duration::ZERO);
        assert_eq!(policy.delay(0, Some(Duration::from_secs(7))), Duration::from_secs(7));
        assert_eq!(policy.delay(0, Some(Duration::from_secs(600))), MAX_RETRY_AFTER);
    }

    #[test]
    fn retry_event_counts_attempts_from_one() {
        let policy = RetryPolicy::default();
        assert!(policy.allows(1));
        assert!(!policy.allows(2));
        let AssistantMessageEvent::Retry { attempt, max_attempts, message, .. } = policy.event(0, Duration::from_millis(250), "HTTP 503") else { panic!() };
        assert_eq!((attempt, max_attempts), (2, 3));
        assert_eq!(message, "Retrying provider request 2/3 after HTTP 503 in 0.25s.");
    }

    #[test]
    fn statuses_and_quota_bodies() {
        assert!(should_retry_status(503, ""));
        assert!(should_retry_status(429, "slow down"));
        assert!(!should_retry_status(429, "{\"error\":{\"code\":\"insufficient_quota\"}}"));
        assert!(!should_retry_status(400, ""));
        assert_eq!(parse_retry_after(" 3 "), Some(Duration::from_secs(3)));
        assert_eq!(parse_retry_after("soon"), None);
        assert_eq!(parse_retry_after("-1"), None);
        assert_eq!(parse_retry_after("nan"), None);
        assert_eq!(parse_retry_after("-inf"), None);
        // More seconds than a wait can hold, or a number so large that `f64::from_str`
        // itself rounds it to infinity (not an error there either): a wait without end,
        // which the caller cuts short, not a reason to fail the request.
        let digits = format!("2{}", "0".repeat(400));
        for huge in ["1e20", "inf", "infinity", "1e400", digits.as_str()] {
            assert_eq!(parse_retry_after(huge), Some(Duration::MAX), "{huge}");
            assert_eq!(RetryPolicy::default().delay(0, parse_retry_after(huge)), MAX_RETRY_AFTER, "{huge}");
        }
    }

    #[test]
    fn a_retry_after_given_as_a_date_is_the_time_from_now_until_then() {
        // The two dates every description of HTTP dates uses.
        assert_eq!(http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(http_date("Sun, 06 Nov 1994 08:49:37 GMT"), Some(784_111_777));
        assert_eq!(http_date("Wed, 21 Oct 2015 07:28:00 GMT"), Some(1_445_412_480));
        // A leap day, and the day after it.
        assert_eq!(http_date("Thu, 29 Feb 2024 12:00:00 GMT"), Some(1_709_208_000));
        assert_eq!(http_date("Fri, 01 Mar 2024 00:00:00 GMT").map(|at| at - 1_709_208_000), Some(12 * 3600));
        for wrong in [
            "Wed, 21 Oct 2015 07:28:00",
            "Wed, 21 Okt 2015 07:28:00 GMT",
            "21 Oct 2015 07:28:00 GMT",
            "Wed, 21 Oct 2015 07:28 GMT",
            "Wed, 21 Oct 1969 07:28:00 GMT",
            // Days that month does not have.
            "Sat, 31 Feb 2015 07:28:00 GMT",
            "Wed, 29 Feb 2023 07:28:00 GMT",
            "Mon, 29 Feb 2100 07:28:00 GMT",
            "Tue, 31 Nov 2015 07:28:00 GMT",
            "Wed, 00 Oct 2015 07:28:00 GMT",
        ] {
            assert_eq!(http_date(wrong), None, "{wrong}");
        }

        let now = UNIX_EPOCH + Duration::from_secs(1_445_412_480 - 42);
        assert_eq!(parse_retry_after_at("Wed, 21 Oct 2015 07:28:00 GMT", now), Some(Duration::from_secs(42)));
        assert_eq!(parse_retry_after_at("Wed, 21 Oct 2015 07:27:00 GMT", now), Some(Duration::ZERO), "a date that has passed");
        assert_eq!(parse_retry_after_at(" 3 ", now), Some(Duration::from_secs(3)));
    }

    #[tokio::test]
    async fn cancelled_sleep_returns_false() {
        let signal = CancellationToken::new();
        signal.cancel();
        assert!(!sleep_unless_cancelled(Duration::from_secs(5), &signal).await);
    }
}

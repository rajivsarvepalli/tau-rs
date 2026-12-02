//! Thinking levels: how much a model should reason before it answers.

use std::fmt;
use std::str::FromStr;

/// The levels a user can pick, from none to the most a model offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ThinkingLevel {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ThinkingLevel {
    pub const ALL: [ThinkingLevel; 7] = [Self::Off, Self::Minimal, Self::Low, Self::Medium, Self::High, Self::Xhigh, Self::Max];
    pub const DEFAULT: ThinkingLevel = Self::Medium;

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Off => "No reasoning",
            Self::Minimal => "Very brief reasoning",
            Self::Low => "Light reasoning",
            Self::Medium => "Moderate reasoning",
            Self::High => "Deep reasoning",
            Self::Xhigh => "Very deep reasoning",
            Self::Max => "Maximum reasoning",
        }
    }

    /// The effort word most APIs use for this level; `off` is `none`.
    pub fn effort(self) -> &'static str {
        match self {
            Self::Off => "none",
            other => other.as_str(),
        }
    }

    /// The thinking-token budget for APIs that take one. `off` has none.
    pub fn token_budget(self) -> Option<u64> {
        match self {
            Self::Off => None,
            Self::Minimal => Some(1024),
            Self::Low => Some(2048),
            Self::Medium => Some(4096),
            Self::High => Some(8192),
            Self::Xhigh => Some(16384),
            Self::Max => Some(32768),
        }
    }

    /// The next level in `available`, wrapping around. A level that is not available moves to
    /// the first one.
    pub fn next_in(self, available: &[ThinkingLevel]) -> ThinkingLevel {
        match available.iter().position(|level| *level == self) {
            Some(index) => available[(index + 1) % available.len()],
            None => available.first().copied().unwrap_or(Self::DEFAULT),
        }
    }

    /// The available level closest to this one, preferring the lower of two equally close.
    pub fn nearest_in(self, available: &[ThinkingLevel]) -> Option<ThinkingLevel> {
        let rank = |level: ThinkingLevel| Self::ALL.iter().position(|candidate| *candidate == level).unwrap_or(0) as i32;
        available.iter().copied().min_by_key(|level| ((rank(*level) - rank(self)).abs(), rank(*level)))
    }
}

impl fmt::Display for ThinkingLevel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Unknown thinking mode: {0}. Available modes: off, minimal, low, medium, high, xhigh, max")]
pub struct UnknownThinkingLevel(pub String);

impl FromStr for ThinkingLevel {
    type Err = UnknownThinkingLevel;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let normalized = value.trim().to_ascii_lowercase();
        Self::ALL
            .into_iter()
            .find(|level| level.as_str() == normalized)
            .or_else(|| (normalized == "none").then_some(Self::Off))
            .ok_or_else(|| UnknownThinkingLevel(value.to_owned()))
    }
}

/// Parse a list of level names, dropping duplicates and keeping order.
pub fn parse_levels<S: AsRef<str>>(values: &[S]) -> Result<Vec<ThinkingLevel>, UnknownThinkingLevel> {
    let mut levels = Vec::new();
    for value in values {
        let level: ThinkingLevel = value.as_ref().parse()?;
        if !levels.contains(&level) {
            levels.push(level);
        }
    }
    Ok(levels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_parse_cycle_and_snap() {
        assert_eq!(" High ".parse::<ThinkingLevel>(), Ok(ThinkingLevel::High));
        assert_eq!("none".parse::<ThinkingLevel>(), Ok(ThinkingLevel::Off));
        assert!("ultra".parse::<ThinkingLevel>().unwrap_err().to_string().starts_with("Unknown thinking mode: ultra."));
        let available = [ThinkingLevel::Off, ThinkingLevel::Low, ThinkingLevel::High];
        assert_eq!(ThinkingLevel::Low.next_in(&available), ThinkingLevel::High);
        assert_eq!(ThinkingLevel::High.next_in(&available), ThinkingLevel::Off);
        assert_eq!(ThinkingLevel::Medium.next_in(&available), ThinkingLevel::Off);
        assert_eq!(ThinkingLevel::Medium.nearest_in(&available), Some(ThinkingLevel::Low));
        assert_eq!(ThinkingLevel::Max.nearest_in(&available), Some(ThinkingLevel::High));
        assert_eq!(ThinkingLevel::Minimal.nearest_in(&[]), None);
        assert_eq!(ThinkingLevel::Off.effort(), "none");
        assert_eq!(ThinkingLevel::Xhigh.token_budget(), Some(16384));
        assert_eq!(parse_levels(&["low", "LOW", "max"]).unwrap(), [ThinkingLevel::Low, ThinkingLevel::Max]);
    }
}

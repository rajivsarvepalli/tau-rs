//! Thinking levels: how much a model should reason before it answers.

use std::fmt;
use std::str::FromStr;

use crate::suggest::closest;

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

/// A level name that was not one of the seven.
///
/// A word that resembles a level is answered with that level, and not with the list again: the
/// person who typed `medeum` has already made the mistake, and seven names to read is not the fix.
/// This is the same shape [`crate::suggest`] gives a mistyped model name, with the list kept for
/// the word that resembles nothing, where the choices are the answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{}", wording(&self.0))]
pub struct UnknownThinkingLevel(pub String);

/// The names of every level, for answering a word that is not one.
fn level_names() -> Vec<&'static str> {
    ThinkingLevel::ALL.iter().map(|level| level.as_str()).collect()
}

/// What the error says for the word `wanted`.
fn wording(wanted: &str) -> String {
    match closest(wanted, &level_names(), 1).first() {
        Some(level) => format!("Unknown thinking mode: {wanted}. Did you mean `{level}`?"),
        None => format!("Unknown thinking mode: {wanted}. Available modes: {}", level_names().join(", ")),
    }
}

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

    #[test]
    fn a_level_typed_wrong_names_the_level_and_a_far_word_names_the_choices() {
        // One substitution, and the answer is the word to type, not the seven names again.
        assert_eq!("medeum".parse::<ThinkingLevel>().unwrap_err().to_string(), "Unknown thinking mode: medeum. Did you mean `medium`?");
        assert_eq!("hight".parse::<ThinkingLevel>().unwrap_err().to_string(), "Unknown thinking mode: hight. Did you mean `high`?");
        // Case and spacing are what `from_str` already forgives; a typo of the letters is not.
        assert_eq!("XHighh".parse::<ThinkingLevel>().unwrap_err().to_string(), "Unknown thinking mode: XHighh. Did you mean `xhigh`?");
        // Two levels are equally close to nothing here, and a word like no level is answered with
        // the choices, because there is no guess worth making.
        let error = "ultra".parse::<ThinkingLevel>().unwrap_err().to_string();
        assert_eq!(error, "Unknown thinking mode: ultra. Available modes: off, minimal, low, medium, high, xhigh, max");
        // A word shorter than a level's name is left alone rather than matched into one: `hi` is a
        // greeting, not a third of `high`.
        assert!("hi".parse::<ThinkingLevel>().unwrap_err().to_string().contains("Available modes:"));
        assert!("".parse::<ThinkingLevel>().unwrap_err().to_string().starts_with("Unknown thinking mode: ."), "an empty word gets the list, not a guess");
    }

    #[test]
    fn a_level_a_model_does_not_have_names_the_nearest_one_it_does() {
        // `nearest_in` answers a level that exists but is not on this model, which is a different
        // mistake from a word that is not a level at all.
        let available = [ThinkingLevel::Off, ThinkingLevel::Low, ThinkingLevel::Medium];
        assert_eq!(ThinkingLevel::Xhigh.nearest_in(&available), Some(ThinkingLevel::Medium));
        assert_eq!(ThinkingLevel::Minimal.nearest_in(&available), Some(ThinkingLevel::Off), "the lower of two equally close");
    }
}

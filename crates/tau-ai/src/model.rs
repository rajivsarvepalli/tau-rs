//! Optional runtime discovery results: the models an account can use and their live limits.

/// Provider-reported limits for one model on the active serving surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeModelLimits {
    pub context_window: u64,
    pub max_output_tokens: Option<u64>,
    /// Share of the window the provider wants used, 1 to 100.
    pub effective_context_window_percent: u8,
    pub auto_compact_token_limit: Option<u64>,
}

impl RuntimeModelLimits {
    /// Limits with only a context window. Returns `None` for a zero window.
    pub fn new(context_window: u64) -> Option<Self> {
        (context_window > 0).then_some(Self { context_window, max_output_tokens: None, effective_context_window_percent: 100, auto_compact_token_limit: None })
    }

    /// The usable window after the provider's requested headroom.
    pub fn effective_context_window(&self) -> u64 {
        let percent = u64::from(self.effective_context_window_percent.clamp(1, 100));
        ((u128::from(self.context_window) * u128::from(percent) / 100) as u64).max(1)
    }

    /// The explicit auto-compact limit, or 90% of the window, never above the usable window.
    pub fn effective_auto_compact_token_limit(&self) -> u64 {
        let default_limit = ((u128::from(self.context_window) * 9 / 10) as u64).max(1);
        self.auto_compact_token_limit.unwrap_or(default_limit).min(self.effective_context_window())
    }
}

/// What a model accepts as input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InputModality {
    Text,
    Image,
}

/// One model advertised by an authenticated provider catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeModel {
    pub id: String,
    pub name: Option<String>,
    pub limits: Option<RuntimeModelLimits>,
    pub input_modalities: Vec<InputModality>,
    /// Thinking levels by name (`off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`).
    pub thinking_levels: Vec<String>,
    pub default_thinking_level: Option<String>,
}

impl RuntimeModel {
    pub fn new(id: impl Into<String>) -> Self {
        Self { id: id.into(), name: None, limits: None, input_modalities: vec![InputModality::Text], thinking_levels: Vec::new(), default_thinking_level: None }
    }

    pub fn supports_images(&self) -> bool {
        self.input_modalities.contains(&InputModality::Image)
    }
}

/// The complete account-specific model snapshot from a provider.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RuntimeModelCatalog {
    pub models: Vec<RuntimeModel>,
}

impl RuntimeModelCatalog {
    pub fn model(&self, model_id: &str) -> Option<&RuntimeModel> {
        self.models.iter().find(|model| model.id == model_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_compact_limit_defaults_to_ninety_percent_within_the_usable_window() {
        let mut limits = RuntimeModelLimits::new(200_000).unwrap();
        assert_eq!(limits.effective_auto_compact_token_limit(), 180_000);
        limits.effective_context_window_percent = 80;
        assert_eq!(limits.effective_context_window(), 160_000);
        assert_eq!(limits.effective_auto_compact_token_limit(), 160_000);
        limits.auto_compact_token_limit = Some(50_000);
        assert_eq!(limits.effective_auto_compact_token_limit(), 50_000);
        assert!(RuntimeModelLimits::new(0).is_none());
        let largest = RuntimeModelLimits::new(u64::MAX).unwrap();
        assert_eq!(largest.effective_context_window(), u64::MAX);
        assert_eq!(largest.effective_auto_compact_token_limit(), (u128::from(u64::MAX) * 9 / 10) as u64);
    }
}

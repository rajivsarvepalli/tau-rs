//! From a remote document to the small set of facts Tau will use. These types cannot
//! carry a URL, auth, wire protocol, headers, or any other request setting.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::catalog::Cost;

pub(super) type ModelFacts = BTreeMap<String, BTreeMap<String, Facts>>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Facts {
    pub name: Option<String>,
    pub context_window: Option<u64>,
    pub max_output: Option<u64>,
    pub images: bool,
    pub reasoning: Option<bool>,
    pub cost: Option<Cost>,
}

// Catalog keys of the public feeds for providers Tau serves with its built-in transport.
// Do not use a provider ID or endpoint advertised in the document to decide where to send a key.
const SOURCES: &[(&str, &str)] = &[
    ("anthropic", "anthropic"),
    ("cerebras", "cerebras"),
    ("deepseek", "deepseek"),
    ("github-copilot", "github-copilot"),
    ("google", "google"),
    ("groq", "groq"),
    ("huggingface", "huggingface"),
    ("kimi-code", "kimi-for-coding"),
    ("minimax", "minimax"),
    ("minimax-cn", "minimax-cn"),
    ("mistral", "mistral"),
    ("moonshotai", "moonshotai"),
    ("moonshotai-cn", "moonshotai-cn"),
    ("nvidia", "nvidia"),
    ("openai", "openai"),
    ("opencode", "opencode"),
    ("opencode-go", "opencode-go"),
    ("openrouter", "openrouter"),
    ("together", "togetherai"),
    ("xai", "xai"),
    ("xiaomi", "xiaomi"),
    ("xiaomi-token-plan-ams", "xiaomi-token-plan-ams"),
    ("xiaomi-token-plan-cn", "xiaomi-token-plan-cn"),
    ("xiaomi-token-plan-sgp", "xiaomi-token-plan-sgp"),
    ("zai", "zai"),
];

// These models may be in NIM's inventory without supporting the API Tau needs.
const NVIDIA_UNSUPPORTED: &[&str] = &[
    "abacusai/dracarys-llama-3.1-70b-instruct",
    "bytedance/seed-oss-36b-instruct",
    "deepseek-ai/deepseek-v4-flash",
    "deepseek-ai/deepseek-v4-pro",
    "google/gemma-2-2b-it",
    "google/gemma-3n-e2b-it",
    "google/gemma-3n-e4b-it",
    "google/gemma-4-31b-it",
    "meta/llama-3.2-1b-instruct",
    "meta/llama-4-maverick-17b-128e-instruct",
    "microsoft/phi-4-mini-instruct",
    "minimaxai/minimax-m2.7",
    "mistralai/mistral-nemotron",
    "nvidia/nemotron-mini-4b-instruct",
    "qwen/qwen3-next-80b-a3b-instruct",
    "qwen/qwen3.5-397b-a17b",
    "sarvamai/sarvam-m",
    "upstage/solar-10.7b-instruct",
];

pub(super) fn model_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && id.bytes().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'.' | b'_' | b'-' | b'/' | b':' | b'@' | b'+'))
        && id.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

pub(super) fn display_name(name: &str) -> bool {
    !name.trim().is_empty() && name.len() <= 320 && !name.chars().any(|ch| ch.is_control() || matches!(ch, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
}

fn limit(tokens: u64) -> bool {
    (1..=100_000_000).contains(&tokens)
}

fn money(value: f64) -> bool {
    value.is_finite() && value >= 0.0
}

fn valid_cost(cost: &Cost) -> bool {
    [cost.input, cost.output, cost.cache_read, cost.cache_write].into_iter().all(money) && cost.cache_write_1h.is_none_or(money)
}

fn nvidia_id(id: &str) -> String {
    id.to_ascii_lowercase().replace('_', ".")
}

pub(super) fn nvidia_allows(id: &str, rows: &BTreeSet<String>) -> bool {
    let id = nvidia_id(id);
    !NVIDIA_UNSUPPORTED.contains(&id.as_str()) && rows.contains(&id)
}

pub(super) fn valid(facts: &ModelFacts, nvidia: &BTreeSet<String>) -> bool {
    !facts.is_empty()
        && !nvidia.is_empty()
        && nvidia.iter().all(|id| model_id(id) && nvidia_id(id) == *id)
        && facts.iter().all(|(provider, rows)| {
            SOURCES.iter().any(|(known, _)| known == provider)
                && !rows.is_empty()
                && rows.iter().all(|(id, facts)| {
                    model_id(id)
                        && facts.name.as_deref().is_none_or(display_name)
                        && facts.context_window.is_none_or(limit)
                        && facts.max_output.is_none_or(limit)
                        && facts.cost.as_ref().is_none_or(valid_cost)
                })
        })
}

fn model(row: &Value) -> Option<Facts> {
    let modalities = row.get("modalities")?;
    let inputs = modalities.get("input")?.as_array()?;
    let outputs = modalities.get("output")?.as_array()?;
    let has = |list: &[Value], wanted: &str| list.iter().any(|value| value.as_str() == Some(wanted));
    if !row.get("tool_call")?.as_bool()? || row.get("status").and_then(Value::as_str) == Some("deprecated") || !has(inputs, "text") || !has(outputs, "text") {
        return None;
    }
    let number = |object: &Value, field: &str| object.get(field).and_then(Value::as_f64).filter(|number| money(*number));
    let cost = row.get("cost").and_then(|cost| {
        Some(Cost {
            input: number(cost, "input")?,
            output: number(cost, "output")?,
            cache_read: number(cost, "cache_read").unwrap_or(0.0),
            cache_write: number(cost, "cache_write").unwrap_or(0.0),
            cache_write_1h: number(cost, "cache_write_1h"),
        })
    });
    let limits = |field: &str| row.get("limit").and_then(|limits| limits.get(field)).and_then(Value::as_u64).filter(|tokens| limit(*tokens));
    Some(Facts {
        name: row.get("name").and_then(Value::as_str).filter(|name| display_name(name)).map(str::to_owned),
        context_window: limits("context"),
        max_output: limits("output"),
        images: has(inputs, "image"),
        reasoning: row.get("reasoning").and_then(Value::as_bool),
        cost,
    })
}

pub(super) fn models_dev(bytes: &[u8]) -> Result<ModelFacts, &'static str> {
    let data: BTreeMap<String, Value> = serde_json::from_slice(bytes).map_err(|_| "expected a JSON object of providers")?;
    let mut cleaned = BTreeMap::new();
    for &(provider, key) in SOURCES {
        let Some(entry) = data.get(key) else { continue };
        let rows = entry.get("models").and_then(Value::as_object).ok_or("a known provider did not supply a models object")?;
        let rows: BTreeMap<_, _> = rows.iter().filter(|(id, _)| model_id(id)).filter_map(|(id, row)| model(row).map(|row| (id.clone(), row))).collect();
        if !rows.is_empty() {
            cleaned.insert(provider.to_owned(), rows);
        }
    }
    if cleaned.is_empty() { Err("no eligible models for known providers") } else { Ok(cleaned) }
}

pub(super) fn nvidia(bytes: &[u8]) -> Result<BTreeSet<String>, &'static str> {
    #[derive(Deserialize)]
    struct List {
        data: Vec<Row>,
    }
    #[derive(Deserialize)]
    struct Row {
        id: String,
    }
    let list: List = serde_json::from_slice(bytes).map_err(|_| "expected a JSON list of model ids")?;
    let rows: BTreeSet<_> = list.data.iter().map(|row| row.id.as_str()).filter(|id| model_id(id)).map(nvidia_id).filter(|id| model_id(id)).collect();
    if rows.is_empty() { Err("empty NVIDIA model list") } else { Ok(rows) }
}

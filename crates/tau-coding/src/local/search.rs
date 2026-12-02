//! Public GGUF discovery. A search never starts a download or forwards a router key.

use std::collections::BTreeMap;
use std::time::Duration;

use reqwest::{Client, Url};
use serde::Serialize;
use serde_json::Value;
use tau_ai::CancellationToken;

use super::router::{client_builder, expect_ok, send};
use super::{LocalError, clean_text, repository_ref};

const HOST: &str = "https://huggingface.co";
const MAX_RESULTS: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Repository {
    pub id: String,
    pub gated: bool,
    pub variants: Vec<Variant>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Variant {
    pub quantization: String,
    pub bytes: Option<u64>,
}

/// Search public Hugging Face models, or describe one exact repository. Never uses a token.
pub async fn search_gguf(query: &str, signal: &CancellationToken) -> Result<Vec<Repository>, LocalError> {
    let client =
        client_builder().https_only(true).timeout(Duration::from_secs(10)).build().map_err(|_| LocalError::new("Could not start Hugging Face search."))?;
    let origin = Url::parse(HOST).map_err(|_| LocalError::new("Invalid Hugging Face URL."))?;
    tokio::time::timeout(Duration::from_secs(20), search(&client, &origin, query, signal))
        .await
        .map_err(|_| LocalError::new("The Hugging Face search did not finish in time."))?
}

fn url(origin: &Url, parts: &[&str]) -> Result<Url, LocalError> {
    let mut url = origin.clone();
    url.path_segments_mut().map_err(|_| LocalError::new("Invalid Hugging Face URL."))?.pop_if_empty().extend(["api", "models"]).extend(parts);
    Ok(url)
}

async fn details(client: &Client, origin: &Url, repo: &str, signal: &CancellationToken) -> Result<Repository, LocalError> {
    let (owner, name) = repo.split_once('/').ok_or_else(|| LocalError::new("Enter an exact repository ID."))?;
    let (status, payload) = send(client.get(url(origin, &[owner, name])?).query(&[("blobs", "true")]), signal).await?;
    let data = expect_ok(status, payload, "reading the Hugging Face repository")?;
    parse_details(repo, &data)
}

pub(super) async fn search(client: &Client, origin: &Url, query: &str, signal: &CancellationToken) -> Result<Vec<Repository>, LocalError> {
    let query = query.trim();
    if !clean_text(query, 256) {
        return Err(LocalError::new("Enter a short Hugging Face search or exact owner/repository ID."));
    }
    if let Ok((repo, _)) = repository_ref(query) {
        return Ok(vec![details(client, origin, repo, signal).await?]);
    }
    let request = client.get(url(origin, &[])?).query(&[("search", query), ("filter", "gguf"), ("sort", "downloads"), ("direction", "-1"), ("limit", "10")]);
    let (status, data) = send(request, signal).await?;
    let data = expect_ok(status, data, "searching Hugging Face")?;
    let rows = data.as_array().ok_or_else(|| LocalError::new("Hugging Face returned an invalid search list."))?;
    let mut seen = std::collections::BTreeSet::new();
    let ids: Vec<_> = rows
        .iter()
        .filter_map(|row| row.get("id").or_else(|| row.get("modelId"))?.as_str())
        .filter(|id| repository_ref(id).is_ok_and(|(_, quant)| quant.is_none()) && seen.insert(*id))
        .take(MAX_RESULTS)
        .collect();
    use futures_util::stream::{FuturesOrdered, TryStreamExt};
    let mut repositories = Vec::with_capacity(ids.len());
    for batch in ids.chunks(3) {
        let mut requests = FuturesOrdered::new();
        for id in batch {
            requests.push_back(details(client, origin, id, signal));
        }
        while let Some(repository) = requests.try_next().await? {
            repositories.push(repository);
        }
    }
    Ok(repositories)
}

fn parse_details(repo: &str, data: &Value) -> Result<Repository, LocalError> {
    if !data.is_object() {
        return Err(LocalError::new("Hugging Face returned invalid repository details."));
    }
    let gated = data.get("gated").is_some_and(|value| {
        value.as_bool().unwrap_or_else(|| value.as_str().is_some_and(|value| !matches!(value.to_ascii_lowercase().as_str(), "" | "false" | "none")))
    });
    let mut totals = BTreeMap::<String, Option<u64>>::new();
    for file in data.get("siblings").and_then(Value::as_array).into_iter().flatten() {
        let Some(path) = file.get("rfilename").or_else(|| file.get("path")).and_then(Value::as_str) else { continue };
        let Some(quantization) = quantization(path) else { continue };
        let size = file.get("size").or_else(|| file.get("lfs").and_then(|lfs| lfs.get("size"))).and_then(Value::as_u64);
        totals.entry(quantization).and_modify(|total| *total = total.zip(size).and_then(|(total, size)| total.checked_add(size))).or_insert(size);
    }
    Ok(Repository { id: repo.to_owned(), gated, variants: totals.into_iter().map(|(quantization, bytes)| Variant { quantization, bytes }).collect() })
}

fn quantization(path: &str) -> Option<String> {
    let name = path.rsplit('/').next()?.to_ascii_uppercase();
    let stem = name.strip_suffix(".GGUF")?;
    if stem.starts_with("MMPROJ") {
        return None;
    }
    // Dashes/dots delimit a quantization, including in a sharded file. Keep underscores
    // within the name (Q4_K_M, IQ2_XXS) and an optional Unsloth Dynamic prefix (UD-).
    let pieces: Vec<_> = stem.split(['-', '.']).collect();
    for (i, piece) in pieces.iter().enumerate() {
        let valid = matches!(*piece, "BF16" | "F16" | "F32")
            || ["IQ", "Q", "MXFP"].iter().any(|prefix| {
                piece.strip_prefix(prefix).is_some_and(|suffix| {
                    suffix.as_bytes().first().is_some_and(u8::is_ascii_digit)
                        && suffix.len() <= 24
                        && suffix.bytes().all(|ch| ch.is_ascii_alphanumeric() || ch == b'_')
                })
            });
        if valid {
            return Some(if i > 0 && pieces[i - 1] == "UD" { format!("UD-{piece}") } else { (*piece).to_owned() });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn both_shards_contribute_and_projectors_do_not() {
        let repo = parse_details(
            "team/model",
            &json!({"gated": "manual", "siblings": [
                {"rfilename": "dir/Model-UD-IQ2_XXS-00001-of-00002.gguf", "size": 200},
                {"rfilename": "dir/Model-UD-IQ2_XXS-00002-of-00002.gguf", "lfs": {"size": 300}},
                {"rfilename": "Model-Q4_K_M.gguf"}, {"rfilename": "mmproj-F16.gguf", "size": 100},
                {"rfilename": "Model.safetensors", "size": 500}
            ]}),
        )
        .unwrap();
        assert!(repo.gated);
        assert_eq!(repo.variants, [Variant { quantization: "Q4_K_M".into(), bytes: None }, Variant { quantization: "UD-IQ2_XXS".into(), bytes: Some(500) }]);
    }
}

//! Automatic model pricing sync from OpenRouter's public `/api/v1/models`
//! catalog, with a local cache in `data_dir` so prices are ready at launch
//! and kept when offline.
use super::{AccountContext, Shared};
use reqwest::blocking::Client;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{atomic::Ordering, Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

const URL: &str = "https://openrouter.ai/api/v1/models";
const FILE: &str = "openrouter-prices.json";
const VERSION: u64 = 1;
const MAX_BODY: u64 = 8 * 1024 * 1024;
const REFRESH_INTERVAL: Duration = Duration::from_secs(6 * 3600);
const RETRY_INTERVAL: Duration = Duration::from_secs(300);

pub(super) type PriceMap = HashMap<String, [i128; 4]>;
pub(super) type Store = Arc<Mutex<Arc<PriceMap>>>;

pub(super) fn empty() -> Store {
    Arc::new(Mutex::new(Arc::new(HashMap::new())))
}

pub(super) fn snapshot(store: &Store) -> Arc<PriceMap> {
    Arc::clone(&store.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Loads any cached OpenRouter prices and starts the background refresh thread.
pub(super) fn start(context: &AccountContext, shared: &Arc<Shared>, store: &Store) {
    let cached = load(&context.data_dir);
    if !cached.is_empty() {
        *store.lock().unwrap_or_else(PoisonError::into_inner) = Arc::new(cached);
    }
    let http = context.http.clone();
    let data_dir = context.data_dir.clone();
    let prices = Arc::clone(store);
    let shared = Arc::clone(shared);
    let cancelled = Arc::clone(&context.cancelled);
    let _ = std::thread::Builder::new()
        .name("agenthud-openrouter-prices".into())
        .spawn(move || run(http, data_dir, prices, shared, cancelled));
}

fn cache_path(data_dir: &Path) -> PathBuf {
    data_dir.join(FILE)
}

/// Loads the last saved OpenRouter prices from `data_dir`. Missing or invalid
/// files leave the map empty without blocking startup.
fn load(data_dir: &Path) -> PriceMap {
    let path = cache_path(data_dir);
    let Some(saved) = fs::metadata(&path)
        .ok()
        .filter(|metadata| metadata.is_file() && metadata.len() <= MAX_BODY)
        .and_then(|_| fs::read(&path).ok())
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter(|saved| saved["version"] == VERSION)
    else {
        return HashMap::new();
    };
    saved["models"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(model, rates)| {
            let rates = rates.as_array()?;
            let pico = |index: usize| {
                rates
                    .get(index)?
                    .as_i64()
                    .filter(|v| *v >= 0)
                    .map(i128::from)
            };
            Some((model.clone(), [pico(0)?, pico(1)?, pico(2)?, pico(3)?]))
        })
        .collect()
}

fn save(data_dir: &Path, prices: &PriceMap) {
    let models = prices
        .iter()
        .filter_map(|(model, rates)| {
            let values = rates
                .iter()
                .map(|rate| i64::try_from(*rate).ok())
                .collect::<Option<Vec<_>>>()?;
            Some((model.clone(), json!(values)))
        })
        .collect::<serde_json::Map<String, Value>>();
    let payload = json!({
        "version": VERSION,
        "fetchedAt": chrono::Utc::now().to_rfc3339(),
        "models": models,
    });
    let result = fs::create_dir_all(data_dir).and_then(|_| {
        crate::claude_plugin::write_private(&cache_path(data_dir), payload.to_string().as_bytes())
    });
    if let Err(error) = result {
        eprintln!("OpenRouter prices cache could not be saved: {error}");
    }
}

fn run(
    http: Client,
    data_dir: PathBuf,
    prices: Store,
    shared: Arc<Shared>,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
) {
    let mut next_at = Instant::now();
    loop {
        if cancelled.load(Ordering::Acquire) {
            return;
        }
        let now = Instant::now();
        if now < next_at {
            let state = shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if state.stopped {
                return;
            }
            let (state, _) = shared
                .wake
                .wait_timeout(state, next_at.saturating_duration_since(now))
                .unwrap_or_else(PoisonError::into_inner);
            if state.stopped {
                return;
            }
            continue;
        }
        let fetched = fetch(&http);
        if cancelled.load(Ordering::Acquire) {
            return;
        }
        match fetched {
            Some(latest) if !latest.is_empty() => {
                save(&data_dir, &latest);
                let changed = {
                    let mut current = prices.lock().unwrap_or_else(PoisonError::into_inner);
                    let changed = **current != latest;
                    if changed {
                        *current = Arc::new(latest);
                    }
                    changed
                };
                if changed {
                    let waker = shared
                        .state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .waker
                        .clone();
                    if let Some(waker) = waker {
                        waker();
                    }
                }
                next_at = Instant::now() + REFRESH_INTERVAL;
            }
            _ => {
                next_at = Instant::now() + RETRY_INTERVAL;
            }
        }
    }
}

fn fetch(http: &Client) -> Option<PriceMap> {
    let mut response = http
        .get(URL)
        .header("Accept", "application/json")
        .timeout(Duration::from_secs(20))
        .send()
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mut bytes = Vec::new();
    (&mut response)
        .take(MAX_BODY + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_BODY {
        return None;
    }
    let body = serde_json::from_slice::<Value>(&bytes).ok()?;
    Some(parse_models(&body))
}

fn parse_usd_per_token(value: &Value) -> Option<i128> {
    let per_token = value
        .as_str()
        .and_then(|text| text.trim().parse::<f64>().ok())
        .or_else(|| value.as_f64())?;
    (per_token.is_finite() && (0.0..=1.0).contains(&per_token))
        .then(|| (per_token * 1e12).round() as i128)
}

/// Parses OpenRouter's `/api/v1/models` payload into canonical model ids and
/// per-token pico-USD rates: `[input, output, cache_read, cache_write]`.
pub(super) fn parse_models(body: &Value) -> PriceMap {
    body["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let id = item["id"].as_str()?.trim();
            if id.is_empty() || id.contains(':') || id.starts_with("openrouter/") {
                return None;
            }
            let pricing = item.get("pricing")?;
            let input = parse_usd_per_token(pricing.get("prompt")?)?;
            let output = parse_usd_per_token(pricing.get("completion")?)?;
            let cache_read = pricing
                .get("input_cache_read")
                .and_then(parse_usd_per_token)
                .unwrap_or(input);
            // OpenRouter's `input_cache_write` for Gemini reflects storage
            // surcharges (< input), whereas Anthropic reports full write rates
            // (>= input). Never price cache writes below fresh input.
            let cache_write = pricing
                .get("input_cache_write")
                .and_then(parse_usd_per_token)
                .map_or(input, |write| write.max(input));
            Some((id.to_owned(), [input, output, cache_read, cache_write]))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_openrouter_models_and_skips_variants() {
        let body = json!({
            "data": [
                {
                    "id": "google/gemini-4-neon",
                    "pricing": {
                        "prompt": "0.000003",
                        "completion": "0.000015",
                        "input_cache_read": "0.00000015",
                        "input_cache_write": "0.0000000833333333333333"
                    }
                },
                {
                    "id": "google/gemini-4-neon:batch",
                    "pricing": {
                        "prompt": "0.0000015",
                        "completion": "0.0000075"
                    }
                },
                {
                    "id": "anthropic/claude-opus-4.6",
                    "pricing": {
                        "prompt": "0.000005",
                        "completion": "0.000025",
                        "input_cache_read": "0.0000005",
                        "input_cache_write": "0.00000625"
                    }
                },
                {
                    "id": "openrouter/auto",
                    "pricing": {
                        "prompt": "-1",
                        "completion": "-1"
                    }
                }
            ]
        });
        let parsed = parse_models(&body);
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed["google/gemini-4-neon"],
            [3_000_000, 15_000_000, 150_000, 3_000_000]
        );
        assert_eq!(
            parsed["anthropic/claude-opus-4.6"],
            [5_000_000, 25_000_000, 500_000, 6_250_000]
        );
    }

    #[test]
    fn saves_and_reloads_openrouter_price_cache() {
        let temp = tempfile::tempdir().unwrap();
        let data_dir = temp.path().join("data");
        let mut original = HashMap::new();
        original.insert(
            "google/gemini-4-neon".into(),
            [3_000_000, 15_000_000, 150_000, 3_000_000],
        );
        save(&data_dir, &original);
        let reloaded = load(&data_dir);
        assert_eq!(reloaded, original);
    }
}

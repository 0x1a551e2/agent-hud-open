//! Indexed OpenRouter fallback pricing lookup.
//!
//! Matches local client model ids against OpenRouter's `/api/v1/models` list,
//! tolerating vendor prefixes, dots vs dashes, stacked effort/thinking suffixes,
//! `-preview` listings, Claude family/version ordering, and versioned vs
//! unversioned codenames (`gemini-4-helium` <-> `google/gemini-helium`).
use super::normalized_model_name;
use super::overrides::loose_model_name;
use std::collections::HashMap;
use std::sync::Arc;

/// Pre-indexed OpenRouter fallback price table so hot-path lookups stay O(1)
/// instead of scanning hundreds of catalog entries per usage bucket.
#[derive(Default)]
pub(super) struct OpenRouterIndex {
    raw: Arc<HashMap<String, [i128; 4]>>,
    normalized: HashMap<String, [i128; 4]>,
    loose: HashMap<String, Option<[i128; 4]>>,
    unversioned: HashMap<String, Option<[i128; 4]>>,
}

impl OpenRouterIndex {
    pub(super) fn new(raw: Arc<HashMap<String, [i128; 4]>>) -> Self {
        let mut normalized = HashMap::with_capacity(raw.len());
        let mut loose: HashMap<String, Option<[i128; 4]>> = HashMap::with_capacity(raw.len());
        let mut unversioned: HashMap<String, Option<[i128; 4]>> = HashMap::new();
        for (listed, &rates) in raw.iter() {
            let Some(norm) = normalized_model_name(listed) else {
                continue;
            };
            let loose_key = loose_model_name(&norm);
            normalized.entry(norm).or_insert(rates);
            if let Some(codename) = unversioned_codename(&loose_key) {
                insert_unique(&mut unversioned, codename, rates);
            }
            insert_unique(&mut loose, loose_key, rates);
        }
        Self {
            raw,
            normalized,
            loose,
            unversioned,
        }
    }

    pub(super) fn same_raw(&self, prices: &Arc<HashMap<String, [i128; 4]>>) -> bool {
        Arc::ptr_eq(&self.raw, prices) || *self.raw == **prices
    }

    fn lookup_normalized(&self, norm: &str) -> Option<[i128; 4]> {
        if let Some(&rates) = self.normalized.get(norm) {
            return Some(rates);
        }
        let loose = loose_model_name(norm);
        if let Some(rates) = self.loose.get(&loose).copied().flatten() {
            return Some(rates);
        }
        let swapped = swap_claude_order(&loose)?;
        self.loose.get(&swapped).copied().flatten()
    }

    fn lookup_unversioned(&self, norm: &str) -> Option<[i128; 4]> {
        let loose = loose_model_name(norm);
        if let Some(codename) = unversioned_codename(&loose) {
            if let Some(rates) = self.lookup_normalized(&codename) {
                return Some(rates);
            }
            if let Some(rates) = self.lookup_normalized(&format!("{codename}-preview")) {
                return Some(rates);
            }
        }
        if let Some(rates) = self.unversioned.get(&loose).copied().flatten() {
            return Some(rates);
        }
        let preview = format!("{loose}-preview");
        self.unversioned.get(&preview).copied().flatten()
    }

    /// Looks up `model` in the fetched OpenRouter price list: exact/normalized/loose
    /// match first, then stripping stacked effort/tier/thinking suffixes, then an
    /// unambiguous `-preview` listing, and finally versioned/unversioned codenames.
    pub(super) fn rates(&self, model: &str) -> Option<[i128; 4]> {
        if self.raw.is_empty() {
            return None;
        }
        if let Some(&rates) = self.raw.get(model) {
            return Some(rates);
        }
        let normalized = normalized_model_name(model)?;
        let candidates = stripped_variants(&normalized);
        for candidate in &candidates {
            if let Some(rates) = self.lookup_normalized(candidate) {
                return Some(rates);
            }
        }
        for candidate in &candidates {
            if let Some(rates) = self.lookup_normalized(&format!("{candidate}-preview")) {
                return Some(rates);
            }
        }
        for candidate in &candidates {
            if let Some(rates) = self.lookup_unversioned(candidate) {
                return Some(rates);
            }
        }
        None
    }
}

fn insert_unique(table: &mut HashMap<String, Option<[i128; 4]>>, key: String, rates: [i128; 4]) {
    table
        .entry(key)
        .and_modify(|slot| {
            if *slot != Some(rates) {
                *slot = None;
            }
        })
        .or_insert(Some(rates));
}

fn stripped_variants(normalized: &str) -> Vec<&str> {
    let mut out = vec![normalized];
    let mut current = normalized;
    for _ in 0..3 {
        let Some(next) = VARIANT_SUFFIXES
            .iter()
            .find_map(|suffix| current.strip_suffix(suffix))
            .filter(|base| !base.is_empty())
        else {
            break;
        };
        out.push(next);
        current = next;
    }
    out
}

const VARIANT_SUFFIXES: [&str; 13] = [
    "-tiered-minimal",
    "-tiered-xhigh",
    "-tiered-high",
    "-tiered-medium",
    "-tiered-low",
    "-tiered-max",
    "-thinking",
    "-minimal",
    "-xhigh",
    "-high",
    "-medium",
    "-low",
    "-max",
];

const CLAUDE_FAMILIES: [&str; 5] = ["opus", "sonnet", "haiku", "fable", "mythos"];

const GEMINI_TIERS: &[&str] = &[
    "pro",
    "flash",
    "ultra",
    "nano",
    "lite",
    "exp",
    "thinking",
    "omni",
    "image",
    "live",
    "default",
    "latest",
];

const GPT_TIERS: &[&str] = &[
    "pro",
    "mini",
    "nano",
    "chat",
    "codex",
    "image",
    "turbo",
    "preview",
    "audio",
    "realtime",
    "search",
    "oss",
    "default",
    "latest",
];

fn is_digits(part: &str) -> bool {
    !part.is_empty() && part.as_bytes().iter().all(u8::is_ascii_digit)
}

fn unversioned_codename(loose: &str) -> Option<String> {
    let (prefix, rest, blocked) = if let Some(rest) = loose.strip_prefix("gemini-") {
        ("gemini-", rest, GEMINI_TIERS)
    } else if let Some(rest) = loose.strip_prefix("gpt-") {
        ("gpt-", rest, GPT_TIERS)
    } else {
        return None;
    };
    let parts: Vec<&str> = rest.split('-').collect();
    let version_len = parts.iter().position(|part| !is_digits(part))?;
    if version_len == 0 {
        return None;
    }
    let tail = &parts[version_len..];
    if blocked.contains(&tail[0]) {
        return None;
    }
    Some(format!("{prefix}{}", tail.join("-")))
}

fn swap_claude_order(loose: &str) -> Option<String> {
    let rest = loose.strip_prefix("claude-")?;
    let parts: Vec<&str> = rest.split('-').collect();
    if parts.len() < 2 {
        return None;
    }
    if CLAUDE_FAMILIES.contains(&parts[0]) && parts[1..].iter().all(|part| is_digits(part)) {
        let ver = parts[1..].join("-");
        return Some(format!("claude-{ver}-{}", parts[0]));
    }
    let last = *parts.last()?;
    if CLAUDE_FAMILIES.contains(&last) && parts[..parts.len() - 1].iter().all(|p| is_digits(p)) {
        let ver = parts[..parts.len() - 1].join("-");
        return Some(format!("claude-{last}-{ver}"));
    }
    None
}

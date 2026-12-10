//! A model's price as the Statistics window quotes it: from a relay, the
//! owner, or the catalog, and which list it came from.
use super::overrides::{listed_rates, read_overrides};
use super::*;

/// Where a call's price comes from, in the order it is looked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// The owner's own price for the model.
    Custom,
    /// A model on this computer or its network: free.
    Local,
    /// The relay's own price list.
    Relay,
    /// The vendor's list price times the owner's multiplier for the relay.
    Multiplier,
    /// The vendor's list price, through its own API or plan.
    Catalog,
}

impl Origin {
    pub fn name(self) -> &'static str {
        match self {
            Self::Custom => "custom",
            Self::Local => "local",
            Self::Relay => "relay",
            Self::Multiplier => "multiplier",
            Self::Catalog => "catalog",
        }
    }
}

/// How `consumer` (`<client>-model:<model>[#<route>]`) is priced on `region`,
/// and where the price comes from: the owner's price for the model on that
/// route, then for the model on any route; free on a local route (a named
/// model server, or a local host the owner calls a model server, or by
/// default one whose model has no list price); the relay's own list; the
/// owner's multiplier on the vendor's list; the vendor's list through its own
/// service. None when nothing prices it.
pub(super) fn quote(consumer: &str, region: Region) -> Option<(Origin, Quote)> {
    use agent_hud_agents::endpoints::{host_kind, HostKind};
    let (base, route) = consumer
        .split_once('#')
        .map_or((consumer, None), |(base, route)| (base, Some(route)));
    let model = consumer
        .split_once("-model:")
        .map_or(consumer, |(_, model)| model);
    let bare = base.split_once("-model:").map_or(base, |(_, model)| model);
    // What the overrides say, read at once. OpenRouter fallback is resolved
    // lazily below only when built-in pricing misses or a route requests it.
    let (custom, local_kind, relay, multiplier) = read_overrides(|held| {
        let user = &held.user;
        let custom = if user.custom.is_empty() {
            None
        } else {
            let lookup = |name: &str| {
                user.custom.get(name).cloned().or_else(|| {
                    let normalized = normalized_model_name(name)?;
                    let route = name.split_once('#').map(|(_, route)| route);
                    user.custom
                        .iter()
                        .find(|(listed, _)| {
                            listed.split_once('#').map(|(_, route)| route) == route
                                && normalized_model_name(listed).as_deref()
                                    == Some(normalized.as_str())
                        })
                        .map(|(_, price)| price.clone())
                })
            };
            lookup(model).or_else(|| route.and_then(|_| lookup(bare)))
        };
        let (local_kind, relay, multiplier) = match route {
            Some(route) => (
                user.local_kinds.get(route).copied(),
                held.routes.get(route).and_then(|prices| {
                    listed_rates(&prices.models, bare)
                        .map(|rates| (prices.currency.clone(), *rates))
                }),
                user.multipliers.get(route).copied(),
            ),
            None => (None, None, None),
        };
        (custom, local_kind, relay, multiplier)
    });
    if let Some((currency, rates)) = custom {
        return Some((Origin::Custom, Quote::Flat(currency, rates)));
    }
    if let Some(route) = route {
        let local = is_local_route(route)
            || (host_kind(route) == HostKind::Local
                && local_kind.unwrap_or_else(|| listed(base).is_none()));
        if local {
            return Some((
                Origin::Local,
                Quote::Flat(Region::International.currency().into(), [0; 4]),
            ));
        }
        if let Some((currency, rates)) = relay {
            return Some((Origin::Relay, Quote::Flat(currency, rates)));
        }
        if let Some(times) = multiplier {
            if let Some(found) = listing(base, region) {
                return Some((Origin::Multiplier, Quote::Listed(found, times)));
            }
            return read_overrides(|held| held.openrouter.rates(bare)).map(|rates| {
                (
                    Origin::Multiplier,
                    Quote::Flat(
                        Region::International.currency().into(),
                        rates.map(|rate| scaled(rate, times)),
                    ),
                )
            });
        }
        if matches!(route, "openrouter" | "openrouter.ai") {
            return read_overrides(|held| held.openrouter.rates(bare)).map(|rates| {
                (
                    Origin::Relay,
                    Quote::Flat(Region::International.currency().into(), rates),
                )
            });
        }
    }
    if let Some(found) = listing(consumer, region) {
        return Some((Origin::Catalog, Quote::Listed(found, 1.0)));
    }
    if route.is_none() || route.is_some_and(|r| catalog().vendor_services.contains_key(r)) {
        return read_overrides(|held| held.openrouter.rates(bare)).map(|rates| {
            (
                Origin::Catalog,
                Quote::Flat(Region::International.currency().into(), rates),
            )
        });
    }
    None
}

/// `amount` times the owner's multiplier.
pub(super) fn scaled(amount: i128, times: f64) -> i128 {
    if times == 1.0 {
        amount
    } else {
        (amount as f64 * times).round() as i128
    }
}

/// What a model costs per million tokens and where the price comes from, as
/// the price page shows it: input, output, cache read and cache write, at the
/// base rates (no prompt tier, off peak).
pub(crate) fn price_quote(consumer: &str) -> Option<(Origin, String, [f64; 4])> {
    let per_million = |pico: i128| pico as f64 / 1e6;
    let (origin, quote) = quote(consumer, Region::International)?;
    Some(match quote {
        Quote::Flat(currency, rates) => (origin, currency, rates.map(per_million)),
        Quote::Listed(listing, times) => {
            let rates = &listing.price.rates;
            let rate = |value: u64| per_million(scaled(value as i128, times));
            (
                origin,
                listing.region.currency().to_owned(),
                [
                    rate(rates.input),
                    rate(rates.output),
                    rate(rates.cache_read),
                    rate(rates.cache_write),
                ],
            )
        }
    })
}

fn listing(consumer: &str, region: Region) -> Option<Listing> {
    let model = model_for(consumer)?;
    let (price, region) = model.price(region)?;
    Some(Listing {
        model,
        price,
        region,
    })
}

//! USD per 1M tokens. Built-in table + optional additions/overrides at
//! `prices.toml` next to the config file (`[model-prefix]` tables with `input`, `output` and
//! optional `cache_read`, `cache_write_5m`, `cache_write_1h`). `[[model-prefix.periods]]` holds a
//! price that applied only between two dates.
use crate::model::Usage;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};
use std::sync::{Mutex, OnceLock, PoisonError};
use toml::value::{Date, Datetime};

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(from = "FilePrice")]
pub struct Price {
    pub input: f64,
    pub cache_read: f64,
    pub cache_write_5m: f64,
    pub cache_write_1h: f64,
    pub output: f64,
}

/// Shape accepted in prices.toml; providers without cache pricing bill those tokens as input.
#[derive(Debug, Deserialize)]
struct FilePrice {
    input: f64,
    output: f64,
    cache_read: Option<f64>,
    cache_write_5m: Option<f64>,
    cache_write_1h: Option<f64>,
}

impl From<FilePrice> for Price {
    fn from(p: FilePrice) -> Price {
        Price {
            input: p.input,
            cache_read: p.cache_read.unwrap_or(p.input),
            cache_write_5m: p.cache_write_5m.unwrap_or(p.input),
            cache_write_1h: p.cache_write_1h.unwrap_or(p.input),
            output: p.output,
        }
    }
}

#[derive(Debug, Deserialize)]
struct ModelPrice {
    #[serde(flatten)]
    list: Price,
    #[serde(default)]
    periods: Vec<Period>,
}

/// `from` and `until` are the first and last day (UTC); a missing one leaves that side open.
#[derive(Debug, Deserialize)]
struct Period {
    from: Option<Date>,
    until: Option<Date>,
    #[serde(flatten)]
    price: Price,
}

impl ModelPrice {
    /// Price on the day of the ISO timestamp `ts`; the list price when there is no timestamp.
    fn at(&self, ts: Option<&str>) -> Price {
        let day = ts
            .and_then(|t| t.get(..10)?.parse::<Datetime>().ok())
            .and_then(|d| d.date);
        let Some(day) = day else { return self.list };
        self.periods
            .iter()
            .find(|p| p.from.is_none_or(|d| d <= day) && p.until.is_none_or(|d| day <= d))
            .map_or(self.list, |p| p.price)
    }
}

const fn date(year: u16, month: u8, day: u8) -> Date {
    Date { year, month, day }
}
const fn anthropic(input: f64, output: f64, cache_read: f64) -> Price {
    Price {
        input,
        cache_read,
        cache_write_5m: input * 1.25,
        cache_write_1h: input * 2.0,
        output,
    }
}
const fn openai(input: f64, cached: f64, output: f64) -> Price {
    Price {
        input,
        cache_read: cached,
        cache_write_5m: input,
        cache_write_1h: input,
        output,
    }
}

fn builtin() -> BTreeMap<String, ModelPrice> {
    let t: &[(&str, Price)] = &[
        // Anthropic (platform.claude.com/docs/en/about-claude/pricing, 2026-11).
        ("claude-fable-5-2", anthropic(8.0, 40.0, 0.2)),
        ("claude-mythos-5-2", anthropic(8.0, 40.0, 0.2)),
        ("claude-fable-5-1", anthropic(10.0, 50.0, 0.25)),
        ("claude-mythos-5-1", anthropic(10.0, 50.0, 0.25)),
        ("claude-fable-5", anthropic(10.0, 50.0, 1.0)),
        ("claude-mythos-5", anthropic(10.0, 50.0, 1.0)),
        ("claude-opus-5-6", anthropic(4.0, 20.0, 0.2)),
        ("claude-opus-5-5", anthropic(4.0, 20.0, 0.2)),
        ("claude-opus-5", anthropic(5.0, 25.0, 0.5)),
        ("claude-opus-4-8", anthropic(5.0, 25.0, 0.5)),
        ("claude-opus-4-7", anthropic(5.0, 25.0, 0.5)),
        ("claude-opus-4-6", anthropic(5.0, 25.0, 0.5)),
        ("claude-opus-4-5", anthropic(5.0, 25.0, 0.5)),
        ("claude-opus-4-1", anthropic(15.0, 75.0, 1.5)),
        ("claude-opus-4", anthropic(15.0, 75.0, 1.5)),
        ("claude-sonnet-5-6", anthropic(2.0, 10.0, 0.1)),
        ("claude-sonnet-5-5", anthropic(2.0, 10.0, 0.1)),
        ("claude-sonnet-5", anthropic(2.0, 10.0, 0.2)),
        ("claude-sonnet-4-6", anthropic(3.0, 15.0, 0.3)),
        ("claude-sonnet-4-5", anthropic(3.0, 15.0, 0.3)),
        ("claude-sonnet-4", anthropic(3.0, 15.0, 0.3)),
        // Prompts over 100K tokens bill at 5x; usage here has no per-request prompt size.
        ("claude-haiku-5-5", anthropic(0.1, 0.5, 0.01)),
        ("claude-haiku-4-5", anthropic(1.0, 5.0, 0.1)),
        // OpenAI (developers.openai.com/api/docs/pricing, 2026-12).
        ("gpt-6.3-astra", openai(8.0, 0.40, 40.0)),
        ("gpt-6.2-astra", openai(8.0, 0.40, 40.0)),
        ("gpt-6-astra", openai(10.0, 1.0, 50.0)),
        ("gpt-6.2-sol", openai(2.0, 0.10, 10.0)),
        ("gpt-6.1-sol", openai(2.0, 0.10, 10.0)),
        ("gpt-6.1-terra", openai(1.0, 0.05, 5.0)),
        ("gpt-6-luna", openai(0.1, 0.01, 0.5)),
        ("gpt-6-sol", openai(2.0, 0.20, 10.0)),
        ("gpt-5.6-sol", openai(5.0, 0.50, 30.0)),
        ("gpt-5.6-terra", openai(2.0, 0.20, 12.0)),
        ("gpt-5.6-luna", openai(0.2, 0.02, 1.2)),
        ("gpt-5.5", openai(5.0, 0.50, 30.0)),
        ("gpt-5.4-mini", openai(0.75, 0.075, 4.5)),
        ("gpt-5.4-nano", openai(0.2, 0.02, 1.25)),
        ("gpt-5.4", openai(2.5, 0.25, 15.0)),
        ("gpt-5.3-codex", openai(1.75, 0.175, 14.0)),
        ("gpt-5.2", openai(1.75, 0.175, 14.0)),
        ("gpt-5.1", openai(1.25, 0.125, 10.0)),
        ("gpt-5-mini", openai(0.25, 0.025, 2.0)),
        ("gpt-5-nano", openai(0.05, 0.005, 0.4)),
        ("gpt-5", openai(1.25, 0.125, 10.0)),
        // Google (aistudio.google.com/docs/pricing, 2026-12). Same shape as OpenAI: implicit
        // caching only, no cache-write premium.
        ("gemini-4-carbon", openai(4.0, 0.20, 20.0)),
        ("gemini-4-argon", openai(4.0, 0.20, 20.0)),
        ("gemini-4-neon", openai(3.0, 0.15, 15.0)),
        // Not on the price page; agy logs it with the same model enum and label as gemini-4-neon.
        ("gemini-4-neon-s", openai(3.0, 0.15, 15.0)),
        ("gemini-4-hydrogen", openai(1.5, 0.075, 7.5)),
    ];
    let mut t: BTreeMap<String, ModelPrice> = t
        .iter()
        .map(|(k, v)| {
            let price = ModelPrice {
                list: *v,
                periods: vec![],
            };
            (k.to_string(), price)
        })
        .collect();

    // Promotions, and prices from before a permanent change.
    let periods = [
        // Announced as "at least through November 21"; the price page is back at the list price.
        (
            "gpt-5.6-sol",
            Some(date(2026, 8, 21)),
            date(2026, 11, 21),
            openai(4.0, 0.40, 20.0),
        ),
        (
            "gpt-5.6-terra",
            None,
            date(2026, 7, 29),
            openai(2.5, 0.25, 15.0),
        ),
        (
            "gpt-5.6-luna",
            None,
            date(2026, 7, 29),
            openai(1.0, 0.10, 6.0),
        ),
        (
            "gemini-4-carbon",
            None,
            date(2026, 11, 30),
            openai(2.0, 0.10, 10.0),
        ),
        (
            "gemini-4-argon",
            None,
            date(2026, 11, 30),
            openai(2.0, 0.10, 10.0),
        ),
    ];
    for (model, from, until, price) in periods {
        t.get_mut(model)
            .expect("every period belongs to a model in the table above")
            .periods
            .push(Period {
                from,
                until: Some(until),
                price,
            });
    }
    t
}

fn table() -> &'static BTreeMap<String, ModelPrice> {
    static T: OnceLock<BTreeMap<String, ModelPrice>> = OnceLock::new();
    T.get_or_init(|| {
        let mut t = builtin();
        if let Some(p) = dirs::config_dir().map(|d| d.join("agent-sessions/prices.toml")) {
            if let Ok(b) = std::fs::read_to_string(&p) {
                match toml::from_str::<BTreeMap<String, ModelPrice>>(&b) {
                    Ok(o) => {
                        eprintln!("loaded {} prices from {}", o.len(), p.display());
                        t.extend(o);
                    }
                    Err(e) => eprintln!("bad {}: {}", p.display(), e),
                }
            }
        }
        t
    })
}

/// Changes whenever any price does, so stored costs can be invalidated.
pub fn fingerprint() -> u32 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    format!("{:?}", table()).hash(&mut h);
    h.finish() as u32
}

/// Longest-prefix match on model id (provider prefix like "xai/" stripped). The rest of the id must
/// be a date (`-2025…`) or a region/context marker (`@…`, `[…`): a new minor version such as
/// `claude-sonnet-5-7` must not be silently billed at the `claude-sonnet-5` price. `-codex` and
/// `-codex-max` variants are billed as their base model; `-codex-mini` is deliberately unpriced.
/// `ts` is the ISO timestamp of the request.
pub fn price_for(model: &str, ts: Option<&str>) -> Option<Price> {
    let m = model.rsplit('/').next().unwrap_or(model);
    let found = table()
        .iter()
        .filter(|(k, _)| {
            m.strip_prefix(k.as_str()).is_some_and(|r| {
                let r = r
                    .strip_prefix("-codex-max")
                    .or_else(|| r.strip_prefix("-codex"))
                    .unwrap_or(r);
                r.is_empty() || ["-20", "@", "["].iter().any(|p| r.starts_with(p))
            })
        })
        .max_by_key(|(k, _)| k.len())
        .map(|(_, p)| p.at(ts));
    if found.is_none() {
        static WARNED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
        let first = WARNED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(m.to_string());
        if first {
            eprintln!("no price for model {m}; add it to prices.toml");
        }
    }
    found
}

pub fn cost(model: &str, u: &Usage, ts: Option<&str>) -> Option<f64> {
    let p = price_for(model, ts)?;
    let cw5 = u.cache_write.saturating_sub(u.cache_write_1h);
    Some(
        (u.input as f64 * p.input
            + u.cache_read as f64 * p.cache_read
            + cw5 as f64 * p.cache_write_5m
            + u.cache_write_1h as f64 * p.cache_write_1h
            + u.output as f64 * p.output)
            / 1e6,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_minor_version_is_not_priced_as_family() {
        assert!(price_for("claude-sonnet-5-7", None).is_none());
        assert!(price_for("claude-sonnet-5-7-20261001", None).is_none());
        assert_eq!(price_for("claude-sonnet-5", None).unwrap().input, 2.0);
        assert_eq!(
            price_for("claude-sonnet-5-20261001", None).unwrap().input,
            2.0
        );
        assert_eq!(price_for("claude-opus-5-5[1m]", None).unwrap().input, 4.0);
        assert_eq!(
            price_for("claude-sonnet-4-5-20250929", None).unwrap().input,
            3.0
        );
        assert_eq!(price_for("gpt-5-codex", None).unwrap().input, 1.25);
        assert_eq!(price_for("gpt-5.1-codex-max", None).unwrap().input, 1.25);
        assert_eq!(price_for("gpt-5.2-codex", None).unwrap().input, 1.75);
        assert!(price_for("gpt-5.1-codex-mini", None).is_none());
        assert_eq!(
            price_for("anthropic/claude-opus-4-1@20250805", None)
                .unwrap()
                .input,
            15.0
        );
    }

    #[test]
    fn builtin_period_applies_from_first_to_last_day() {
        let input = |ts| price_for("gpt-5.6-sol", ts).unwrap().input;
        assert_eq!(input(Some("2026-08-20T23:59:59.999Z")), 5.0);
        assert_eq!(input(Some("2026-08-21T00:00:00.000Z")), 4.0);
        assert_eq!(input(Some("2026-11-21T23:59:59.999Z")), 4.0);
        assert_eq!(input(Some("2026-11-22T00:00:00.000Z")), 5.0);
        assert_eq!(input(None), 5.0);
        assert_eq!(input(Some("garbage")), 5.0);
    }

    #[test]
    fn file_periods_may_be_open_ended() {
        let t: BTreeMap<String, ModelPrice> = toml::from_str(
            "[m]\ninput = 4\noutput = 20\n\
             [[m.periods]]\nuntil = 2026-11-30\ninput = 2\noutput = 10\ncache_read = 0.1\n\
             [[m.periods]]\nfrom = 2027-01-12\ninput = 6\noutput = 30",
        )
        .unwrap();
        let price = |ts| {
            let p = t["m"].at(Some(ts));
            (p.input, p.cache_read, p.output)
        };
        assert_eq!(price("2026-11-30T12:00:00Z"), (2.0, 0.1, 10.0));
        assert_eq!(price("2026-12-01T12:00:00Z"), (4.0, 4.0, 20.0));
        assert_eq!(price("2027-01-12T12:00:00Z"), (6.0, 6.0, 30.0));
    }

    #[test]
    fn file_price_defaults_cache_to_input() {
        let t: BTreeMap<String, ModelPrice> =
            toml::from_str("[\"gpt-5.6-sol\"]\ninput = 2.0\noutput = 8.0\ncache_read = 0.5")
                .unwrap();
        let p = t["gpt-5.6-sol"].list;
        assert_eq!(
            (p.cache_read, p.cache_write_5m, p.cache_write_1h),
            (0.5, 2.0, 2.0)
        );
    }
}

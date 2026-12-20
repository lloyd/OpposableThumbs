//! How smart and how costly each model is, by Artificial Analysis's
//! Intelligence Index (artificialanalysis.ai), for `/model` to sort by.  A
//! snapshot ships in the tree.  Once the `artificialanalysis` connector has
//! a key, the node reads their API through it at most once a day and keeps
//! what it read in `~/.thumbs/ratings.json`.  Their terms ask that the
//! numbers be credited wherever they're shown.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thumbs_proto::Rating;

pub const CONNECTOR: &str = "artificialanalysis";
/// How long what the API said stands before it's asked again.  A free key
/// gets 100 requests a day, and a read takes a few.
pub const FRESH_FOR: u64 = 24 * 3600;
/// How long to wait after a read that failed.
pub const RETRY_AFTER: u64 = 3600;

/// Read off artificialanalysis.ai/leaderboards/models on 2026-12-20
/// (Intelligence Index v5.1): the model's id, its name there, the index and
/// US dollars per index task, at the effort setting they rate highest.
const SNAPSHOT: &[(&str, &str, f64, f64)] = &[
    ("claude-fable-5-2", "Claude Fable 5.2 Max", 62.0, 32.63),
    ("claude-opus-5-5", "Claude Opus 5.5 Max", 55.0, 12.22),
    ("claude-sonnet-5-5", "Claude Sonnet 5.5 Max", 52.0, 12.25),
    ("claude-haiku-5-5", "Claude Haiku 5.5 Max", 34.0, 2.28),
    ("gpt-6.3-astra", "GPT-6.3 Astra Max", 61.0, 8.06),
    ("gpt-6.2-sol", "GPT-6.2 Sol Max", 54.0, 1.14),
    ("gpt-6.1-terra", "GPT-6.1 Terra Max", 47.0, 1.08),
    ("gpt-6-luna", "GPT-6 Luna Max", 24.0, 0.27),
    ("gemini-4-neon", "Gemini 4 Neon Xhigh", 59.0, 7.52),
    ("gemini-4-carbon", "Gemini 4 Carbon High", 55.0, 8.80),
    ("gemini-4-helium", "Gemini Helium Xhigh", 55.0, 3.80),
    ("gemini-4-hydrogen", "Gemini 4 Hydrogen Xhigh", 50.0, 3.61),
];

/// Words in a rated name that say how hard the model was run, not which
/// model it is.
const EFFORT: &[&str] = &[
    "max",
    "xhigh",
    "high",
    "medium",
    "low",
    "minimal",
    "default",
    "fallback",
    "reasoning",
    "non",
    "thinking",
    "adaptive",
];

/// A model's name or id as one key: "Claude Opus 5.5 (Max)" and
/// `claude-opus-5-5` both say `claude-opus-5-5`.
pub fn key(name: &str) -> String {
    name.to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty() && !EFFORT.contains(w))
        .collect::<Vec<_>>()
        .join("-")
}

/// What the API said, as kept between runs.
#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
pub struct Read {
    /// When, in Unix seconds.
    pub at: u64,
    pub version: Option<f64>,
    /// By `key`.
    pub models: BTreeMap<String, Rating>,
}

pub struct Ratings {
    file: PathBuf,
    snapshot: HashMap<String, Rating>,
    read: Read,
    /// When a read was last tried, so a failing one isn't tried every time.
    tried: u64,
}

impl Ratings {
    pub fn load(file: PathBuf) -> Ratings {
        let snapshot = SNAPSHOT
            .iter()
            .map(|(id, _, intelligence, cost)| {
                let r = Rating {
                    intelligence: *intelligence,
                    cost_per_task: Some(*cost),
                    ..Rating::default()
                };
                (key(id), r)
            })
            .collect();
        let read = std::fs::read_to_string(&file)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        Ratings {
            file,
            snapshot,
            read,
            tried: 0,
        }
    }

    /// A model's rating by its id: what the API said, else the snapshot.
    pub fn get(&self, id: &str) -> Option<Rating> {
        let k = key(id);
        self.read
            .models
            .get(&k)
            .or_else(|| self.snapshot.get(&k))
            .cloned()
    }

    /// Whether it's time to ask the API, and marks it asked.
    pub fn due(&mut self, now: u64) -> bool {
        let due = now >= self.read.at + FRESH_FOR && now >= self.tried + RETRY_AFTER;
        if due {
            self.tried = now;
        }
        due
    }

    /// Takes the pages the API answered with, and keeps them.
    pub fn take(&mut self, pages: &[Value], now: u64) -> std::io::Result<usize> {
        let mut read = Read {
            at: now,
            version: pages
                .first()
                .and_then(|p| p["intelligence_index_version"].as_f64()),
            models: BTreeMap::new(),
        };
        for m in pages
            .iter()
            .flat_map(|p| p["data"].as_array().into_iter().flatten())
        {
            let Some((k, r)) = rating(m) else { continue };
            // A model rated at several efforts keeps its best.
            let keep = read
                .models
                .get(&k)
                .is_none_or(|old| r.intelligence > old.intelligence);
            if keep {
                read.models.insert(k, r);
            }
        }
        let n = read.models.len();
        let text = serde_json::to_string_pretty(&read)?;
        let tmp = self.file.with_extension("tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &self.file)?;
        self.read = read;
        Ok(n)
    }
}

/// One model of the API's list, by its key.
fn rating(m: &Value) -> Option<(String, Rating)> {
    let name = m["name"].as_str()?;
    let intelligence = m["evaluations"]["artificial_analysis_intelligence_index"].as_f64()?;
    let price = |k: &str| m["pricing"][k].as_f64();
    let r = Rating {
        intelligence,
        cost_per_task:
            m["artificial_analysis_intelligence_index_cost"]["cost_per_task"]["total_cost"].as_f64(),
        input: price("price_1m_input_tokens"),
        output: price("price_1m_output_tokens"),
    };
    Some((key(name), r))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_rated_name_and_an_id_meet_at_one_key() {
        assert_eq!(
            key("Claude Opus 5.5 Max, Default Fallback"),
            "claude-opus-5-5"
        );
        assert_eq!(key("claude-opus-5-5"), "claude-opus-5-5");
        assert_eq!(key("GPT-6.2 Sol (Max)"), key("gpt-6.2-sol"));
        assert_ne!(key("GPT-6 Luna"), key("gpt-6.2-luna"));
    }

    #[test]
    fn the_api_wins_over_the_snapshot_and_keeps_a_models_best_effort() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ratings.json");
        let mut r = Ratings::load(file.clone());
        assert_eq!(r.get("gpt-6.2-sol").unwrap().intelligence, 54.0);
        assert!(r.get("no-such-model").is_none());
        let m = |name: &str, index: f64| {
            json!({"name": name, "evaluations": {"artificial_analysis_intelligence_index": index},
                   "pricing": {"price_1m_input_tokens": 1.25, "price_1m_output_tokens": 10.0},
                   "artificial_analysis_intelligence_index_cost": {"cost_per_task": {"total_cost": 0.9}}})
        };
        let page = json!({"intelligence_index_version": 5.2, "data": [
            m("GPT-6.2 Sol (Medium)", 50.0), m("GPT-6.2 Sol (Max)", 56.0),
            {"name": "Unrated", "evaluations": {"artificial_analysis_intelligence_index": null}},
        ]});
        assert!(r.due(1_000_000) && !r.due(1_000_001));
        assert_eq!(r.take(&[page], 1_000_000).unwrap(), 1);
        let got = r.get("gpt-6.2-sol").unwrap();
        assert_eq!(
            (got.intelligence, got.input, got.cost_per_task),
            (56.0, Some(1.25), Some(0.9))
        );
        // The snapshot still answers for what the API didn't rate.
        assert_eq!(r.get("claude-opus-5-5").unwrap().intelligence, 55.0);
        // The next run starts from what was read, and waits a day.
        let mut next = Ratings::load(file);
        assert_eq!(next.get("gpt-6.2-sol").unwrap().intelligence, 56.0);
        assert!(!next.due(1_000_000 + 3600) && next.due(1_000_000 + FRESH_FOR));
    }
}

use super::models::DeinflectionCandidate;
use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

pub const RULE_V1: u32 = 1 << 0;
pub const RULE_V5: u32 = 1 << 1;
pub const RULE_VS: u32 = 1 << 2;
pub const RULE_VK: u32 = 1 << 3;
pub const RULE_VZ: u32 = 1 << 4;
pub const RULE_ADJ_I: u32 = 1 << 5;
pub const RULE_IRU: u32 = 1 << 6;
pub const RULE_V5K_S: u32 = 1 << 7;

/// Parses a space-separated rule string (from Yomitan term_bank) into a bitmask.
pub fn parse_rule_flags(rules_str: &str) -> u32 {
    let mut flags = 0;
    for rule in rules_str.split_whitespace() {
        match rule {
            "v1" => flags |= RULE_V1,
            "v5" => flags |= RULE_V5,
            "v5k-s" => flags |= RULE_V5 | RULE_V5K_S,
            "vs" => flags |= RULE_VS,
            "vk" => flags |= RULE_VK,
            "vz" => flags |= RULE_VZ,
            "adj-i" => flags |= RULE_ADJ_I,
            "iru" => flags |= RULE_IRU,
            _ => {
                // Match Yomitan/JMdict subtype rule tags (e.g. v5k, v1-s, vs-i, vs-s, vs-c, vz)
                if rule.starts_with("v5") {
                    flags |= RULE_V5;
                } else if rule.starts_with("v1") {
                    flags |= RULE_V1;
                } else if rule.starts_with("vs") {
                    flags |= RULE_VS;
                } else if rule.starts_with("vz") {
                    flags |= RULE_VZ;
                }
            }
        }
    }
    flags
}

#[derive(Debug, Deserialize)]
struct RawRule {
    #[serde(rename = "kanaIn")]
    kana_in: String,
    #[serde(rename = "kanaOut")]
    kana_out: String,
    #[serde(rename = "rulesIn")]
    rules_in: Vec<String>,
    #[serde(rename = "rulesOut")]
    rules_out: Vec<String>,
}

#[derive(Clone, Debug)]
struct VariantRule {
    kana_in: String,
    kana_out: String,
    rules_in: u32,
    rules_out: u32,
}

#[derive(Clone, Debug)]
struct ReasonGroup {
    reason: String,
    variants: Vec<VariantRule>,
}

pub struct Deinflector {
    reasons: Vec<ReasonGroup>,
}

impl Default for Deinflector {
    fn default() -> Self {
        Self::new()
    }
}

fn combine_rule_flags(tags: &[String]) -> u32 {
    tags.iter().fold(0, |acc, tag| acc | parse_rule_flags(tag))
}

fn apply_variant(current: &DeinflectionCandidate, variant: &VariantRule) -> Option<String> {
    if current.rules != 0 && (current.rules & variant.rules_in) == 0 {
        return None;
    }
    let prefix = current.term.strip_suffix(&variant.kana_in)?;
    if prefix.is_empty() && variant.kana_out.is_empty() {
        return None;
    }
    let mut new_term = String::with_capacity(prefix.len() + variant.kana_out.len());
    new_term.push_str(prefix);
    new_term.push_str(&variant.kana_out);
    Some(new_term)
}

impl Deinflector {
    pub fn new() -> Self {
        let raw_json = include_str!("deinflect_data.json");
        Self::from_json(raw_json).unwrap_or_else(|e| {
            tracing::error!("Failed to parse embedded deinflect data: {e}");
            Self {
                reasons: Vec::new(),
            }
        })
    }

    pub fn from_json(json_str: &str) -> Result<Self, serde_json::Error> {
        let parsed: BTreeMap<String, Vec<RawRule>> = serde_json::from_str(json_str)?;
        let reasons = parsed
            .into_iter()
            .map(|(reason, raw_variants)| {
                let variants = raw_variants
                    .into_iter()
                    .map(|r| VariantRule {
                        kana_in: r.kana_in,
                        kana_out: r.kana_out,
                        rules_in: combine_rule_flags(&r.rules_in),
                        rules_out: combine_rule_flags(&r.rules_out),
                    })
                    .collect();
                ReasonGroup { reason, variants }
            })
            .collect();

        Ok(Self { reasons })
    }

    fn expand_candidate(
        &self,
        current: &DeinflectionCandidate,
        visited: &mut HashSet<(String, u32)>,
        results: &mut Vec<DeinflectionCandidate>,
    ) {
        for group in &self.reasons {
            let clean_reason = group.reason.trim_start_matches('-');
            for variant in &group.variants {
                let Some(new_term) = apply_variant(current, variant) else {
                    continue;
                };
                if visited.insert((new_term.clone(), variant.rules_out)) {
                    let mut reasons = current.reasons.clone();
                    reasons.push(clean_reason.to_string());
                    results.push(DeinflectionCandidate {
                        term: new_term,
                        rules: variant.rules_out,
                        reasons,
                    });
                }
            }
        }
    }

    /// Deconjugates a Japanese word or expression into candidate base forms
    /// along with their required rule flags and inflection reason chains.
    pub fn deinflect(&self, source: &str) -> Vec<DeinflectionCandidate> {
        let mut results = vec![DeinflectionCandidate {
            term: source.to_string(),
            rules: 0,
            reasons: Vec::new(),
        }];
        let mut visited = HashSet::from([(source.to_string(), 0)]);

        let mut i = 0;
        while i < results.len() {
            let current = results[i].clone();
            i += 1;

            // A bare masu stem only resolves directly to its dictionary base verb
            // and should not chain into further deinflection steps (e.g. potential or -iru).
            if current.reasons.last().map(String::as_str) == Some("masu stem") {
                continue;
            }
            self.expand_candidate(&current, &mut visited, &mut results);
        }

        results
    }
}

pub fn global_deinflector() -> &'static Deinflector {
    static DEINFLECTOR: OnceLock<Deinflector> = OnceLock::new();
    DEINFLECTOR.get_or_init(Deinflector::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_deinflect_verbs() {
        let deinflector = global_deinflector();

        // 食べた -> 食べる (past)
        let candidates = deinflector.deinflect("食べた");
        let taberu = candidates
            .iter()
            .find(|c| c.term == "食べる" && (c.rules & RULE_V1) != 0);
        assert!(taberu.is_some(), "Expected 食べる in {:?}", candidates);
        assert!(
            taberu.unwrap().reasons.contains(&"ta".to_string())
                || taberu.unwrap().reasons.contains(&"past".to_string())
        );

        // 書かない -> 書く (negative)
        let candidates = deinflector.deinflect("書かない");
        let kaku = candidates
            .iter()
            .find(|c| c.term == "書く" && (c.rules & RULE_V5) != 0);
        assert!(kaku.is_some(), "Expected 書く in {:?}", candidates);

        // 話しました -> 話す (polite past)
        let candidates = deinflector.deinflect("話しました");
        let hanasu = candidates
            .iter()
            .find(|c| c.term == "話す" && (c.rules & RULE_V5) != 0);
        assert!(hanasu.is_some(), "Expected 話す in {:?}", candidates);

        // 行かなかった -> 行く (negative past)
        let candidates = deinflector.deinflect("行かなかった");
        let iku = candidates
            .iter()
            .find(|c| c.term == "行く" && (c.rules & RULE_V5) != 0);
        assert!(iku.is_some(), "Expected 行く in {:?}", candidates);

        // 泳げない -> 泳ぐ (potential negative)
        let candidates = deinflector.deinflect("泳げない");
        let oyogu = candidates
            .iter()
            .find(|c| c.term == "泳ぐ" && (c.rules & RULE_V5) != 0);
        assert!(oyogu.is_some(), "Expected 泳ぐ in {:?}", candidates);

        // 買っちゃう -> 買う (and NOT 書く/買く)
        let candidates = deinflector.deinflect("買っちゃう");
        assert!(candidates
            .iter()
            .any(|c| c.term == "買う" && (c.rules & RULE_V5) != 0));
        assert!(!candidates.iter().any(|c| c.term == "買く"));

        // 行っちゃう -> 行く
        let candidates = deinflector.deinflect("行っちゃう");
        assert!(candidates
            .iter()
            .any(|c| c.term == "行く" && (c.rules & RULE_V5) != 0));

        // 読め -> 読む via imperative (not masu stem -> potential)
        let candidates = deinflector.deinflect("読め");
        let yomu = candidates
            .iter()
            .find(|c| c.term == "読む" && (c.rules & RULE_V5) != 0)
            .expect("Expected 読む");
        assert_eq!(yomu.reasons, vec!["imperative".to_string()]);
    }

    #[test]
    fn test_deinflect_adjectives() {
        let deinflector = global_deinflector();

        // 高ければ -> 高い
        let candidates = deinflector.deinflect("高ければ");
        let takai = candidates
            .iter()
            .find(|c| c.term == "高い" && (c.rules & RULE_ADJ_I) != 0);
        assert!(takai.is_some(), "Expected 高い in {:?}", candidates);

        // 高くなかった -> 高い
        let candidates = deinflector.deinflect("高くなかった");
        let takai = candidates
            .iter()
            .find(|c| c.term == "高い" && (c.rules & RULE_ADJ_I) != 0);
        assert!(takai.is_some(), "Expected 高い in {:?}", candidates);
    }

    #[test]
    fn test_parse_rule_flags_subtypes() {
        assert_eq!(parse_rule_flags("vs-i"), RULE_VS);
        assert_eq!(parse_rule_flags("vs-s"), RULE_VS);
        assert_eq!(parse_rule_flags("vs-c"), RULE_VS);
        assert_eq!(parse_rule_flags("vz"), RULE_VZ);
        assert_eq!(parse_rule_flags("v5k-s"), RULE_V5 | RULE_V5K_S);
    }
}

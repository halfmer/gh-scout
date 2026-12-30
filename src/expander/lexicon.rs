use std::collections::HashSet;

use aho_corasick::AhoCorasick;

use super::push_unique;
use crate::{Dictionary, TermRule};

#[derive(Debug)]
pub(super) struct Lexicon {
    rules: Vec<TermRule>,
    index: AhoCorasick,
    owners: Vec<usize>,
}

fn extended_rules() -> Vec<TermRule> {
    let mut rules = Vec::new();
    let mut domain = "";
    for line in [
        include_str!("technical_terms.txt"),
        include_str!("additional_terms.txt"),
    ]
    .into_iter()
    .flat_map(str::lines)
    .map(str::trim)
    {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(label) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            domain = label;
            continue;
        }
        let fields: Vec<_> = line.split('|').collect();
        let [names, term, aliases, topic] = fields[..] else {
            panic!("技术词典行格式错误 {line}");
        };
        let mut triggers = names.split(',').map(str::to_owned).collect();
        push_unique(&mut triggers, term);
        rules.push(TermRule {
            triggers,
            english: vec![term.to_owned()],
            aliases: aliases
                .split(',')
                .filter(|s| !s.eq_ignore_ascii_case(term))
                .map(str::to_owned)
                .collect(),
            topics: vec![topic.to_owned()],
            domain: Some(domain.to_owned()),
            feature: Some(term.to_owned()),
            ..TermRule::default()
        });
    }
    rules
}

// 先折叠全角 ASCII，再做等长替换，匹配区间可安全地用于原文切片。
pub(super) fn fold_width(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0).unwrap_or(c),
            '\u{3000}' => ' ',
            _ => c,
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn normalize(text: &str) -> String {
    text.to_ascii_lowercase().replace(['-', '_'], " ")
}

impl Lexicon {
    pub fn new(mut custom: Dictionary) -> Self {
        let builtin: Dictionary = serde_json::from_str(include_str!("default_dictionary.json"))
            .expect("内置词典必须是合法 JSON");
        let custom_count = custom.terms.len();
        custom.terms.extend(builtin.terms);
        custom.terms.extend(extended_rules());
        let rules = custom.terms;
        let mut patterns = Vec::new();
        let mut owners = Vec::new();
        let mut seen = HashSet::new();
        let mut register = |id, term: &str| {
            let canonical = normalize(&fold_width(term));
            // 允许 PDF阅读器、PDF 阅读器和 PDF-阅读器使用同一条规则。
            let mut spaced = String::new();
            let mut previous = ' ';
            for c in canonical.chars() {
                if c.is_alphanumeric()
                    && previous.is_alphanumeric()
                    && c.is_ascii() != previous.is_ascii()
                {
                    spaced.push(' ');
                }
                spaced.push(c);
                previous = c;
            }
            for key in [canonical, spaced] {
                if !key.trim().is_empty() && seen.insert(key.clone()) {
                    patterns.push(key);
                    owners.push(id);
                }
            }
        };
        // 用户规则优先，其次是显式触发词和主词，最后才考虑内置规则的英文扩写。
        for (id, rule) in rules.iter().enumerate() {
            let limit = if id < custom_count { usize::MAX } else { 1 };
            for term in rule.triggers.iter().chain(rule.english.iter().take(limit)) {
                register(id, term);
            }
        }
        for (id, rule) in rules.iter().enumerate().skip(custom_count) {
            for term in rule.english.iter().skip(1) {
                register(id, term);
            }
        }
        let index = AhoCorasick::new(patterns).expect("无法构建术语索引");
        Self {
            rules,
            index,
            owners,
        }
    }

    pub fn extract(&self, query: &str) -> (Vec<&TermRule>, String) {
        let mut residual = fold_width(query);
        let normalized = normalize(&residual);
        let bytes = normalized.as_bytes();
        // 先校验词边界再选最长命中，避免短缩写切开英文单词或芯片型号。
        let mut hits = self
            .index
            .find_overlapping_iter(&normalized)
            .filter(|m| {
                let (a, b) = (m.start(), m.end());
                (a == 0
                    || !bytes[a].is_ascii_alphanumeric()
                    || !bytes[a - 1].is_ascii_alphanumeric())
                    && (b == bytes.len()
                        || !bytes[b - 1].is_ascii_alphanumeric()
                        || !bytes[b].is_ascii_alphanumeric())
            })
            .collect::<Vec<_>>();
        hits.sort_by_key(|m| (m.start(), std::cmp::Reverse(m.len())));
        let mut cursor = 0;
        let mut used = HashSet::new();
        let mut selected = Vec::new();
        let mut ranges = Vec::new();
        for hit in hits {
            if hit.start() < cursor {
                continue;
            }
            let id = self.owners[hit.pattern().as_usize()];
            if used.insert(id) {
                selected.push(&self.rules[id]);
            }
            cursor = hit.end();
            ranges.push(hit.range());
        }
        for range in ranges.into_iter().rev() {
            residual.replace_range(range, " ");
        }
        (selected, residual)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_is_bilingual_and_obeys_boundaries_and_longest_match() {
        let dictionary = Lexicon::new(Dictionary::default());
        assert!(dictionary.rules.len() >= 900);
        for rule in extended_rules() {
            assert!(rule.topics[0]
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'));
            assert!(!rule.english[0].is_empty());
        }
        let (matches, rest) =
            dictionary.extract("远程向量数据库 ＦＰＧＡ image_processing STM32F407 crossfire");
        assert_eq!(
            matches
                .iter()
                .map(|m| m.english[0].as_str())
                .collect::<Vec<_>>(),
            ["vector database", "FPGA", "image processing"]
        );
        assert!(rest.contains("STM32F407 crossfire"));
        assert!(dictionary
            .extract("github memory maintained robotically")
            .0
            .is_empty());
    }

    #[test]
    fn extended_terms_are_reachable() {
        let dictionary = Lexicon::new(Dictionary::default());
        assert!(dictionary.owners.len() >= 2800);
        let mut conflicts = Vec::new();
        for rule in extended_rules() {
            for trigger in &rule.triggers {
                let (hits, _) = dictionary.extract(trigger);
                if hits.len() != 1 || hits[0].english[0] != rule.english[0] {
                    conflicts.push((
                        trigger.clone(),
                        rule.english[0].clone(),
                        hits.first().map(|r| &r.english[0]),
                    ));
                }
            }
        }
        assert!(conflicts.is_empty(), "{conflicts:?}");
    }
}

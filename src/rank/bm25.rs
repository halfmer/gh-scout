//! 对当前候选池做按字段归一化的 BM25F。中英文同义词共享一个文档频率。
use super::Candidate;
use crate::SearchConcept;

#[derive(Default)]
pub(super) struct Evidence {
    pub score: f64,
    pub hits: Vec<String>,
    pub fields: [Vec<String>; 3],
    pub phrases: Vec<String>,
}

fn normalize(s: &str) -> String {
    s.to_ascii_lowercase().replace(['-', '_'], " ")
}

fn frequency(field: &str, word: &str) -> usize {
    if word.is_empty() {
        return 0;
    }
    let bytes = field.as_bytes();
    field
        .match_indices(word)
        .filter(|(pos, _)| {
            let end = pos + word.len();
            (*pos == 0
                || !bytes[*pos].is_ascii_alphanumeric()
                || !bytes[pos - 1].is_ascii_alphanumeric())
                && (end == bytes.len()
                    || !bytes[end - 1].is_ascii_alphanumeric()
                    || !bytes[end].is_ascii_alphanumeric())
        })
        .count()
}

pub(super) fn score(concepts: &[SearchConcept], candidates: &[Candidate]) -> Vec<Evidence> {
    let mut results: Vec<_> = candidates.iter().map(|_| Evidence::default()).collect();
    if concepts.is_empty() || candidates.is_empty() {
        return results;
    }
    let fields: Vec<_> = candidates
        .iter()
        .map(|c| {
            let repo = &c.repository;
            [
                normalize(repo.full_name.rsplit('/').next().unwrap_or_default()),
                normalize(repo.description.as_deref().unwrap_or_default()),
                normalize(&repo.topics.join("\n")),
            ]
        })
        .collect();
    let n = fields.len() as f64;
    // 使用字符长度，让没有空格的中文描述也参与长度归一化。
    let lengths: Vec<_> = fields
        .iter()
        .map(|doc| doc.each_ref().map(|s| s.chars().count() as f64))
        .collect();
    let averages: [f64; 3] =
        std::array::from_fn(|j| (lengths.iter().map(|v| v[j]).sum::<f64>() / n).max(1.0));
    let mut normalizer = 0.0;
    const K1: f64 = 1.2;
    const B: f64 = 0.75;
    for concept in concepts {
        let terms: Vec<_> = std::iter::once(&concept.term)
            .chain(&concept.variants)
            .map(|s| (s, normalize(s)))
            .collect();
        let mut docs = Vec::new();
        for (i, doc) in fields.iter().enumerate() {
            let mut tf = 0.0;
            let mut evidence = None;
            let mut phrase = None;
            for (j, field) in doc.iter().enumerate() {
                let mut best = 0;
                let mut matched = None;
                for (original, term) in &terms {
                    let count = frequency(field, term);
                    if count > 0 && term.len() >= 5 && term.contains(' ') {
                        phrase.get_or_insert(*original);
                    }
                    if count > best {
                        best = count;
                        matched = Some(*original);
                    }
                }
                if let Some(hit) = matched {
                    results[i].fields[j].push(hit.clone());
                    evidence.get_or_insert(hit);
                }
                let field_weight = [2.0, 1.0, 1.5][j];
                tf += field_weight * best as f64 / (1.0 - B + B * lengths[i][j] / averages[j]);
            }
            if let Some(hit) = evidence {
                docs.push((i, tf, hit));
            }
            if let Some(hit) = phrase {
                results[i].phrases.push(hit.clone());
            }
        }
        let df = docs.len() as f64;
        if df == 0.0 {
            continue;
        }
        let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
        let weight = idf * if concept.modifier { 0.75 } else { 1.0 };
        normalizer += weight;
        for (i, tf, hit) in docs {
            results[i].score += weight * tf / (K1 + tf);
            results[i].hits.push(hit.clone());
        }
    }
    // 以理论上限归一化，同时鼓励覆盖整个需求，避免罕见的单个词垄断排名。
    if normalizer > 0.0 {
        for r in &mut results {
            let coverage = r.hits.len() as f64 / concepts.len() as f64;
            r.score = r.score / normalizer * coverage.sqrt();
        }
    }
    results
}

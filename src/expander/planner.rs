use crate::{QueryIntent, SearchConcept, TargetKind, TermRule};
use std::collections::{BTreeMap, BTreeSet};

use super::{
    lexicon::fold_width,
    offline::{quote_term, sanitize_topic},
    push_unique, QueryDraft,
};

pub(super) fn is_modifier(rule: &TermRule) -> bool {
    rule.domain.as_deref() == Some("deployment")
        || !rule.platforms.is_empty()
        || matches!(
            rule.feature.as_deref(),
            Some(
                "high performance"
                    | "lightweight"
                    | "real-time processing"
                    | "local deployment"
                    | "cross-platform support"
                    | "Android"
                    | "iOS"
            )
        )
}

fn ambiguous(term: &str) -> bool {
    matches!(
        term.to_ascii_lowercase().as_str(),
        "ip" | "ic" | "eda" | "rtl" | "cv" | "rl" | "dl" | "qa" | "ai" | "can"
    )
}

fn residual_terms<'a>(raw: &'a str, intent: &'a QueryIntent) -> impl Iterator<Item = &'a str> {
    raw.split_whitespace()
        .map(|w| w.trim_matches(['.', '-', '_', '&', '|']))
        .filter(|w| {
            w.chars().count() >= 2
                && w.chars().any(char::is_alphanumeric)
                && !intent.languages.iter().any(|l| l.eq_ignore_ascii_case(w))
                && !matches!(
                    w.to_ascii_lowercase().as_str(),
                    "for"
                        | "and"
                        | "or"
                        | "with"
                        | "using"
                        | "tool"
                        | "tools"
                        | "please"
                        | "based"
                        | "supports"
                        | "support"
                        | "which"
                        | "running"
                        | "from"
                        | "built"
                        | "written"
                        | "by"
                        | "need"
                        | "like"
                        | "some"
                        | "any"
                        | "as"
                        | "python3"
                        | "golang"
                        | "cpp"
                        | "csharp"
                        | "js"
                        | "ts"
                        | "find"
                        | "want"
                        | "looking"
                        | "open"
                        | "source"
                        | "project"
                        | "projects"
                        | "the"
                        | "that"
                        | "on"
                        | "in"
                        | "to"
                        | "can"
                        | "me"
                        | "an"
                        | "of"
                        | "is"
                        | "支持"
                        | "同时"
                        | "以及"
                        | "实现"
                        | "相关"
                        | "最好"
                        | "可以"
                        | "用于"
                        | "还有"
                        | "开发"
                        | "代码"
                        | "资料"
                        | "软件"
                        | "应用"
                        | "系统"
                        | "下能"
                        | "能在"
                        | "我要"
                        | "想要"
                        | "兼容"
                        | "运行"
                        | "功能"
                        | "源码"
                        | "写成"
                        | "编程"
                )
        })
}

pub(super) fn collect_concepts(intent: &mut QueryIntent, rules: &[&TermRule], raw: Option<&str>) {
    let mut concepts = Vec::new();
    for rule in rules {
        let Some(term) = rule.english.first().filter(|t| !t.trim().is_empty()) else {
            continue;
        };
        if concepts
            .iter()
            .any(|c: &SearchConcept| c.term.eq_ignore_ascii_case(term))
        {
            continue;
        }
        let mut variants = Vec::new();
        for value in rule
            .aliases
            .iter()
            .chain(rule.english.iter().skip(1))
            .chain(&rule.triggers)
        {
            if !value.eq_ignore_ascii_case(term) && !ambiguous(value) {
                push_unique(&mut variants, value);
            }
        }
        concepts.push(SearchConcept {
            term: term.clone(),
            variants,
            topic: rule
                .topics
                .first()
                .map(|t| sanitize_topic(t))
                .filter(|s| !s.is_empty()),
            modifier: is_modifier(rule),
        });
    }

    // 未收录的产品名和料号也是检索条件。不要用领域同义词挤掉这些词。
    for word in residual_terms(raw.unwrap_or_default(), intent).take(5) {
        if intent.target_kind == TargetKind::Board && !word.is_ascii() {
            continue;
        }
        if concepts.iter().any(|c| {
            c.term.eq_ignore_ascii_case(word)
                || c.variants.iter().any(|v| v.eq_ignore_ascii_case(word))
        }) {
            continue;
        }
        let modifier = !concepts.is_empty()
            && (ambiguous(word)
                || (!word.is_ascii()
                    && concepts
                        .iter()
                        .any(|c| !c.modifier && !c.variants.is_empty())));
        concepts.push(SearchConcept {
            term: word.to_owned(),
            modifier,
            ..Default::default()
        });
    }
    if concepts.is_empty() {
        let raw = raw.unwrap_or(&intent.original_query);
        concepts.push(SearchConcept {
            term: raw.chars().take(80).collect(),
            ..Default::default()
        });
    }
    // 型号、专有名词优先于泛化条件。原词没有词典翻译时也必须有机会参与召回。
    concepts.sort_by_key(|c| (c.modifier, !is_model(&c.term)));
    concepts.truncate(10);
    for c in &concepts {
        if c.term.is_ascii() {
            push_unique(&mut intent.english_terms, &c.term);
        }
    }
    intent.concepts = concepts;
}

fn is_model(term: &str) -> bool {
    term.is_ascii()
        && !term.contains(' ')
        && term.bytes().any(|b| b.is_ascii_digit())
        && term.bytes().any(|b| b.is_ascii_alphabetic())
}

fn draft(terms: &[&str], scope: &str, strategy: &str) -> QueryDraft {
    let words = terms
        .iter()
        .map(|s| quote_term(s))
        .collect::<Vec<_>>()
        .join(" ");
    QueryDraft::new(
        format!("{words} in:{scope}"),
        strategy,
        terms.iter().map(|s| s.to_string()).collect(),
    )
}

// 借用 MMR 选择互补查询。相似度同时考虑相同的检索词与策略。
// 只对几十条草案做选择，不改变首条精准查询或每个后续概念首次出现的位置。
fn diversify(mut selected: Vec<QueryDraft>, mut pool: Vec<(QueryDraft, f64)>) -> Vec<QueryDraft> {
    fn similarity(a: &QueryDraft, b: &QueryDraft) -> f64 {
        let common = a.terms.iter().filter(|t| b.terms.contains(t)).count();
        let union = (a.terms.len() + b.terms.len() - common).max(1);
        let same_strategy = a.strategy == b.strategy;
        0.6 * common as f64 / union as f64 + if same_strategy { 0.4 } else { 0.0 }
    }

    // λ=0.75。相同分值按草案生成顺序选择，保持离线输出可复现。
    while !pool.is_empty() && selected.len() < 12 {
        let mut best = 0;
        let mut highest = f64::NEG_INFINITY;
        for (i, (candidate, relevance)) in pool.iter().enumerate() {
            let redundancy = selected
                .iter()
                .map(|q| similarity(q, candidate))
                .fold(0.0, f64::max);
            let value = 0.75 * relevance - 0.25 * redundancy;
            if value > highest {
                highest = value;
                best = i;
            }
        }
        let (next, _) = pool.remove(best);
        if !selected
            .iter()
            .any(|q| q.query.eq_ignore_ascii_case(&next.query))
        {
            selected.push(next);
        }
    }
    selected
}

pub(super) fn drafts(intent: &QueryIntent, allow_topics: bool) -> Vec<QueryDraft> {
    const BROAD: &str = "name,description,readme";
    const NARROW: &str = "name,description";
    let concepts = &intent.concepts;
    let terms = concepts.iter().map(|c| c.term.as_str()).collect::<Vec<_>>();
    let focus = &terms[..terms.len().min(4)];
    let primary = terms[0];
    let multi = focus.len() > 1;
    let mut selected = vec![draft(
        focus,
        if focus.len() == 2 { NARROW } else { BROAD },
        if multi {
            "核心概念交集精准召回"
        } else {
            "核心术语广域召回"
        },
    )];
    for tail in terms[focus.len()..].chunks(3) {
        let mut subset = vec![primary];
        subset.extend_from_slice(tail);
        selected.push(draft(&subset, BROAD, "保留后续条件"));
    }

    let mut pool = Vec::new();
    let pair = &terms[..terms.len().min(2)];
    if multi {
        pool.push((draft(pair, BROAD, "核心组合扩展到 README"), 1.0));
        if concepts[1].modifier {
            pool.push((draft(&[primary], BROAD, "放宽平台或部署条件"), 0.99));
        }
        for &term in terms.iter().skip(2) {
            pool.push((draft(&[primary, term], BROAD, "主需求搭配其他条件"), 0.97));
        }
        if focus.len() >= 3 && !concepts[2].modifier && !is_model(primary) {
            pool.push((draft(&focus[1..3], BROAD, "交叉验证关联功能"), 0.85));
        }
    }
    // 优先复用用户真正输入的别名（例如 K8s、LLM、语音转文字）。
    let original = fold_width(&intent.original_query).to_ascii_lowercase();
    let literal: Vec<_> = concepts
        .iter()
        .take(4)
        .map(|c| {
            c.variants
                .iter()
                .chain(std::iter::once(&c.term))
                .filter(|v| super::offline::trigger_matches(&original, v))
                .max_by_key(|v| v.len())
                .unwrap_or(&c.term)
                .as_str()
        })
        .collect();
    if literal != focus {
        pool.push((draft(&literal, BROAD, "保留原始术语与缩写"), 0.94));
    }
    if pair.iter().any(|t| t.contains(' ')) {
        let mut loose = draft(pair, BROAD, "放宽英文短语词序");
        loose.query = loose.query.replace('"', "");
        pool.push((loose, if multi { 1.06 } else { 0.95 }));
    }

    for (i, c) in concepts.iter().take(2).enumerate() {
        if c.modifier && multi {
            continue;
        }
        let mut alternatives: Vec<_> = c
            .variants
            .iter()
            .filter(|v| v.is_ascii() && !ambiguous(v) && !v.eq_ignore_ascii_case(&c.term))
            .collect();
        // 保留短且常用的英文缩写。型号只尝试大小写或分隔符有区别的形式。
        if is_model(&c.term) {
            let compact = |s: &str| s.to_ascii_lowercase().replace([' ', '-', '_'], "");
            alternatives.retain(|v| compact(v) == compact(&c.term));
        }
        alternatives.sort_by_key(|v| {
            !v.bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        });
        for (j, alt) in alternatives.iter().take(3).enumerate() {
            let mut words = pair.to_vec();
            words[i] = alt;
            pool.push((draft(&words, BROAD, "替换英文别名"), 0.90 - j as f64 * 0.04));
        }
        if allow_topics && !is_model(&c.term) {
            if let Some(topic) = &c.topic {
                let mut topic_query = if multi {
                    draft(&[terms[1 - i]], BROAD, "GitHub Topic 与核心条件")
                } else {
                    QueryDraft::new("", "GitHub Topic 领域召回", vec![])
                };
                topic_query.query.push_str(&format!(" topic:{topic}"));
                topic_query.terms.push(format!("topic:{topic}"));
                pool.push((topic_query, 0.89));
            }
        }
    }
    if !ambiguous(primary) || !multi {
        pool.push((
            draft(&[primary], "name", "仓库名称高精度召回"),
            if multi { 0.70 } else { 0.94 },
        ));
    }
    pool.push((draft(focus, "readme", "README 功能证据召回"), 0.69));
    pool.push((draft(pair, "description", "描述补充召回"), 0.6));
    diversify(selected, pool)
}

/// 有限伪相关反馈。只读取 GitHub 的结构化标签，保留原始核心条件，不递归扩写。
pub(super) fn follow_up(
    request: &crate::SearchRequest,
    expansion: &crate::Expansion,
    top: &[&crate::Repository],
) -> Option<crate::ExpandedQuery> {
    let intent = &expansion.intent;
    if intent.target_kind == TargetKind::Board || request.topic.is_some() {
        return None;
    }
    let core: Vec<_> = intent.concepts.iter().filter(|c| !c.modifier).collect();
    let anchor = &core.first()?.term;
    if ambiguous(anchor) {
        return None;
    }
    if top.is_empty() && core.len() >= 2 {
        let loose = draft(
            &[anchor],
            "name,description,readme",
            "前几组前十名无合格候选，放宽至主需求",
        );
        return super::finalize_queries(request, intent, vec![loose]).pop();
    }
    let mut votes: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for repo in top {
        let Some((owner, name)) = repo.full_name.split_once('/') else {
            continue;
        };
        let text = format!(
            "{name}\n{}\n{}",
            repo.description.as_deref().unwrap_or_default(),
            repo.topics.join("\n")
        );
        if !core.iter().take(2).all(|c| {
            std::iter::once(&c.term)
                .chain(&c.variants)
                .any(|t| crate::rank::text_matches_term(&text, t))
        }) {
            continue;
        }
        for topic in &repo.topics {
            if !(3..=50).contains(&topic.len())
                || topic.starts_with('-')
                || !topic
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                || matches!(
                    topic.as_str(),
                    "awesome"
                        | "open-source"
                        | "opensource"
                        | "tools"
                        | "tool"
                        | "example"
                        | "tutorial"
                        | "library"
                        | "project"
                )
                || repo
                    .language
                    .as_deref()
                    .is_some_and(|l| l.eq_ignore_ascii_case(topic))
                || intent.concepts.iter().any(|c| {
                    c.topic.as_ref() == Some(topic)
                        || std::iter::once(&c.term).chain(&c.variants).any(|v| {
                            let key = v.to_ascii_lowercase().replace([' ', '_'], "-");
                            key == *topic || key.split('-').any(|part| part == topic)
                        })
                })
            {
                continue;
            }
            votes
                .entry(topic)
                .or_default()
                .insert(owner.to_ascii_lowercase());
        }
    }
    let (topic, owners) = votes
        .into_iter()
        .filter(|(_, owners)| owners.len() >= 2)
        .max_by_key(|(_, owners)| owners.len())?;
    let mut terms = vec![anchor.as_str()];
    if core.len() > 1 {
        terms.push(core.last()?.term.as_str());
    }
    let mut proposal = draft(&terms, "name,description,readme", "关联主题");
    proposal.strategy = format!(
        "首页反馈，{} 个不同所有者的仓库共同使用该 Topic",
        owners.len()
    );
    proposal.query.push_str(&format!(" topic:{topic}"));
    proposal.terms.push(format!("topic:{topic}"));
    super::finalize_queries(request, intent, vec![proposal]).pop()
}

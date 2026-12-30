use chrono::{DateTime, Utc};

use crate::{
    config::RankingWeights, ExpandedQuery, QueryIntent, Repository, RepositoryResult,
    ScoreBreakdown, SearchRequest, TargetKind,
};

#[derive(Debug, Clone)]
pub(crate) struct Candidate {
    pub repository: Repository,
    pub queries: Vec<ExpandedQuery>,
}

impl Candidate {
    pub fn new(repository: Repository) -> Self {
        Self {
            repository,
            queries: Vec::new(),
        }
    }

    pub fn add_query(&mut self, query: &ExpandedQuery) {
        if !self.queries.iter().any(|hit| hit.id == query.id) {
            self.queries.push(query.clone());
        }
    }
}

pub(crate) fn rank_candidates(
    mut candidates: Vec<Candidate>,
    total_queries: usize,
    request: &SearchRequest,
    intent: &QueryIntent,
    weights: &RankingWeights,
    now: DateTime<Utc>,
) -> Vec<RepositoryResult> {
    for candidate in &mut candidates {
        candidate
            .queries
            .sort_by(|left, right| left.id.cmp(&right.id));
    }
    let semantic_scores = compute_semantic_similarity(intent, &candidates);
    let ctx = RankContext {
        total_queries,
        request,
        intent,
        weights,
        now,
    };
    let mut results = candidates
        .into_iter()
        .enumerate()
        .map(|(index, candidate)| {
            let (cosine, shared) = semantic_scores
                .get(index)
                .cloned()
                .unwrap_or((0.0, Vec::new()));
            rank_candidate(candidate, &ctx, cosine, &shared)
        })
        .collect::<Vec<_>>();
    results.sort_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| right.repository.stars.cmp(&left.repository.stars))
            .then_with(|| left.repository.full_name.cmp(&right.repository.full_name))
    });
    results
}

struct RankContext<'a> {
    total_queries: usize,
    request: &'a SearchRequest,
    intent: &'a QueryIntent,
    weights: &'a RankingWeights,
    now: DateTime<Utc>,
}

fn rank_candidate(
    candidate: Candidate,
    ctx: &RankContext<'_>,
    semantic_cosine: f64,
    semantic_shared: &[String],
) -> RepositoryResult {
    let RankContext {
        total_queries,
        request,
        intent,
        weights,
        now,
    } = *ctx;
    let repository = candidate.repository;
    let all_terms = scoring_terms(intent);
    // 短于 4 字符的单 token 缩写（如 HDL、RTL）在同领域仓库里极普遍，噪声大；
    // 当存在更具区分度的短语/长词时，用高区分度词参与字段文本比例计算，避免泛缩写独拿满分。
    let specific_terms: Vec<String> = all_terms
        .iter()
        .filter(|term| term.chars().count() >= 4 || term.contains(char::is_whitespace))
        .cloned()
        .collect();
    let terms: Vec<String> = if specific_terms.len() >= 2 {
        specific_terms
    } else {
        all_terms.clone()
    };
    let denominator = terms.len().clamp(1, 10) as f64;

    let name_norm = repository.full_name.to_lowercase().replace(['-', '_'], " ");
    let description = repository
        .description
        .as_deref()
        .unwrap_or("")
        .to_lowercase();
    let topics = repository
        .topics
        .iter()
        .map(|topic| topic.to_lowercase().replace(['-', '_'], " "))
        .collect::<Vec<_>>();
    let topics_joined = topics.join(" ");

    let name_hits = matching_terms(&terms, &name_norm);
    let description_hits = matching_terms(&terms, &description);
    let topic_hits = matching_terms(&terms, &topics_joined);

    let phrase_terms: Vec<&String> = all_terms
        .iter()
        .filter(|term| term.chars().count() >= 5 && term.contains(char::is_whitespace))
        .take(6)
        .collect();
    let combined_text = format!("{name_norm} {description} {topics_joined}");
    let phrase_hits: Vec<String> = phrase_terms
        .into_iter()
        .filter(|term| text_matches_term(&combined_text, term))
        .cloned()
        .collect();

    let readme_evidence = candidate.queries.iter().any(|query| {
        query
            .query
            .split_whitespace()
            .any(|part| part == "in:readme")
    });

    let mut reasons = Vec::new();
    let mut score = ScoreBreakdown::default();
    if !name_hits.is_empty() {
        let ratio = (name_hits.len() as f64 / denominator).sqrt().min(1.0);
        score.text_relevance += weights.name_match * ratio;
        reasons.push(format!("名称命中关键词：{}", preview(&name_hits)));
    }
    if !description_hits.is_empty() {
        let ratio = (description_hits.len() as f64 / denominator)
            .sqrt()
            .min(1.0);
        score.text_relevance += weights.description_match * ratio;
        reasons.push(format!("描述命中关键词：{}", preview(&description_hits)));
    }
    if !topic_hits.is_empty() {
        let ratio = (topic_hits.len() as f64 / denominator).sqrt().min(1.0);
        score.text_relevance += weights.topic_match * ratio;
        reasons.push(format!("Topics 命中关键词：{}", preview(&topic_hits)));
    }
    if !phrase_hits.is_empty() {
        score.text_relevance += weights.specific_phrase_bonus * (phrase_hits.len().min(3) as f64);
        reasons.push(format!("命中具体功能短语：{}", preview(&phrase_hits)));
    }
    if readme_evidence {
        score.text_relevance += weights.readme_match;
    }

    let coverage = if total_queries == 0 || candidate.queries.is_empty() {
        0.0
    } else {
        let raw_coverage = candidate.queries.len() as f64 / total_queries as f64;
        // 名称或主题精准查询的权重高于纯 README 泛命中，提升精准定位能力。
        let avg_scope_quality = candidate.queries.iter().map(scope_quality).sum::<f64>()
            / candidate.queries.len() as f64;
        raw_coverage * avg_scope_quality
    };
    score.query_coverage = weights.query_coverage * coverage;
    if candidate
        .queries
        .iter()
        .any(|query| query.strategy.contains("交集精准"))
    {
        score.query_coverage += weights.precision_combo_match;
        reasons.push("命中核心概念交集精准查询".to_owned());
    }
    if candidate.queries.len() > 1 {
        reasons.push(format!("命中 {} 个不同扩展查询", candidate.queries.len()));
    }
    if candidate
        .queries
        .iter()
        .any(|query| is_precise_scope(&query.query))
    {
        reasons.push("命中名称/主题精准范围查询".to_owned());
    }

    score.community = weights.stars * ((repository.stars as f64 + 1.0).ln() / 10.0).min(1.0)
        + weights.forks * ((repository.forks as f64 + 1.0).ln() / 8.0).min(1.0);
    if repository.stars >= 1000 || repository.forks >= 100 {
        reasons.push(format!(
            "社区指标：{} Stars、{} Forks",
            repository.stars, repository.forks
        ));
    }

    let pushed_factor = repository.pushed_at.map(|date| recency_factor(date, now));
    let updated_factor = recency_factor(repository.updated_at, now);
    score.maintenance = weights.pushed_recent * pushed_factor.unwrap_or(0.0)
        + weights.updated_recent * updated_factor;
    if let Some(date) = repository.pushed_at {
        let days = (now - date).num_days();
        if (0..=30).contains(&days) {
            reasons.push(format!("近 30 天仍有提交（{}）", date.format("%Y-%m-%d")));
        } else if (31..=180).contains(&days) {
            reasons.push(format!("近 180 天有提交（{}）", date.format("%Y-%m-%d")));
        }
    }

    if repository.license.is_some() {
        score.metadata += weights.license;
        reasons.push(format!(
            "包含 License：{}",
            repository.license.as_deref().unwrap_or("未知")
        ));
    }
    if !repository.topics.is_empty() {
        score.metadata += weights.topics_present;
        if topic_hits.is_empty() {
            reasons.push(format!("包含 Topics：{}", preview(&repository.topics)));
        }
    }
    if readme_evidence {
        score.metadata += weights.readme_evidence;
        reasons.push("命中 README 内容查询".to_owned());
    }

    let desired_languages = desired_languages(request, intent);
    if let Some(language) = &repository.language {
        if desired_languages
            .iter()
            .any(|desired| desired.eq_ignore_ascii_case(language))
        {
            score.language = weights.language_match;
            reasons.push(format!("主要语言匹配：{language}"));
        }
    }

    if repository.archived {
        score.penalties -= weights.archived_penalty;
        reasons.push("仓库已归档（评分降权）".to_owned());
    }
    if repository.fork {
        score.penalties -= weights.fork_penalty;
        reasons.push("仓库为 Fork（评分降权）".to_owned());
    }

    apply_target_type_score(&repository, intent, weights, &mut score, &mut reasons);
    apply_domain_coherence(
        &repository,
        &request_query_hint(intent),
        weights,
        &mut score,
        &mut reasons,
    );
    if reasons.is_empty() {
        if let Some(query) = candidate.queries.first() {
            reasons.push(format!("由扩展查询 {} 召回", query.id));
        }
    }

    // 本地 TF-IDF 加权余弦相似度（纯离线数学计算，非外部模型推断）。
    if semantic_cosine > 0.0 {
        score.semantic = round(weights.semantic_similarity * semantic_cosine);
        if semantic_cosine >= 0.08 && !semantic_shared.is_empty() {
            reasons.push(format!(
                "词袋语义相似度 {:.2}（共享高权重术语：{}）",
                semantic_cosine,
                semantic_shared.join("、")
            ));
        }
    }

    score.text_relevance = round(score.text_relevance);
    score.query_coverage = round(score.query_coverage);
    score.community = round(score.community);
    score.maintenance = round(score.maintenance);
    score.metadata = round(score.metadata);
    score.language = round(score.language);
    score.target_type = round(score.target_type);
    score.penalties = round(score.penalties);
    score.total = round(
        score.text_relevance
            + score.query_coverage
            + score.community
            + score.maintenance
            + score.metadata
            + score.language
            + score.target_type
            + score.semantic
            + score.penalties,
    );
    let total = score.total;
    RepositoryResult {
        repository,
        board_pairs: vec![],
        score: total,
        score_breakdown: score,
        matched_queries: candidate
            .queries
            .into_iter()
            .map(|query| query.query)
            .collect(),
        readme_evidence,
        match_reasons: reasons,
    }
}

fn scope_quality(query: &ExpandedQuery) -> f64 {
    let q = query.query.to_ascii_lowercase();
    if q.split_whitespace().any(|part| part == "in:name") {
        1.0
    } else if q
        .split_whitespace()
        .any(|part| part.starts_with("in:") && !part.contains("readme"))
    {
        0.95
    } else if q.split_whitespace().any(|part| part.starts_with("topic:")) {
        0.9
    } else if q.contains("in:readme") {
        0.6
    } else {
        0.85
    }
}

fn is_precise_scope(query: &str) -> bool {
    let q = query.to_ascii_lowercase();
    q.split_whitespace()
        .any(|part| part == "in:name" || (part.starts_with("in:") && !part.contains("readme")))
        || q.split_whitespace().any(|part| part.starts_with("topic:"))
}

fn signal_matches(text: &str, signals: &[&str]) -> Vec<String> {
    signals
        .iter()
        .filter(|signal| {
            text.split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
                .any(|token| token.eq_ignore_ascii_case(signal))
                || text
                    .replace('-', " ")
                    .split_whitespace()
                    .any(|token| token.eq_ignore_ascii_case(signal))
        })
        .take(3)
        .map(|signal| (*signal).to_owned())
        .collect()
}

fn request_query_hint(intent: &QueryIntent) -> String {
    format!(
        "{} {}",
        intent.original_query.to_lowercase(),
        intent.english_terms.join(" ").to_lowercase()
    )
}

/// 领域一致性保护：防止多义缩写在其它语境下的同名项目混入（例如网页 RTL 排版 vs FPGA RTL）。
fn apply_domain_coherence(
    repository: &Repository,
    query_hint: &str,
    weights: &RankingWeights,
    score: &mut ScoreBreakdown,
    reasons: &mut Vec<String>,
) {
    if !query_hint.contains("fpga") {
        return;
    }
    let haystack = format!(
        "{} {} {}",
        repository.full_name.to_lowercase(),
        repository
            .description
            .as_deref()
            .unwrap_or("")
            .to_lowercase(),
        repository.topics.join(" ").to_lowercase()
    );
    let hardware_signals = [
        "fpga",
        "verilog",
        "vhdl",
        "hdl",
        "asic",
        "synthesis",
        "vivado",
        "quartus",
        "xilinx",
        "门阵列",
    ];
    let has_hardware_context = hardware_signals.iter().any(|sig| haystack.contains(sig));
    if has_hardware_context {
        return;
    }
    let web_rtl_signals = [
        "rtlcss",
        "right-to-left",
        "right to left",
        "bootstrap-rtl",
        "arabic",
        "hebrew",
        "css rtl",
        "rtl css",
    ];
    let matched_conflict: Vec<&str> = web_rtl_signals
        .iter()
        .copied()
        .filter(|sig| haystack.contains(sig))
        .take(2)
        .collect();
    if !matched_conflict.is_empty() {
        score.penalties -= weights.domain_conflict_penalty;
        reasons.push(format!(
            "上下文偏向网页 RTL 排版（{}）而非 FPGA 硬件领域，已做领域一致性降权",
            matched_conflict.join("、")
        ));
    }
}

fn apply_target_type_score(
    repository: &Repository,
    intent: &QueryIntent,
    weights: &RankingWeights,
    score: &mut ScoreBreakdown,
    reasons: &mut Vec<String>,
) {
    let target_kind = intent.target_kind;
    if target_kind == TargetKind::General {
        return;
    }
    let haystack = format!(
        "{} {} {}",
        repository.full_name.to_lowercase(),
        repository
            .description
            .as_deref()
            .unwrap_or("")
            .to_lowercase(),
        repository.topics.join(" ").to_lowercase()
    );
    let tool_signals = signal_matches(
        &haystack,
        &[
            "cli", "tui", "gui", "terminal", "monitor", "tool", "desktop", "app",
        ],
    );
    let driver_signals = signal_matches(
        &haystack,
        &[
            "driver",
            "no_std",
            "no-std",
            "embedded-hal",
            "firmware-driver",
        ],
    );
    let library_signals = signal_matches(&haystack, &["library", "crate", "sdk", "bindings"]);

    match target_kind {
        TargetKind::Board => {
            let identity = format!(
                "{} {}",
                repository
                    .full_name
                    .split('/')
                    .next_back()
                    .unwrap_or_default(),
                repository.description.as_deref().unwrap_or_default(),
            )
            .to_lowercase();
            let text = format!(
                "{identity} {} {}",
                repository.topics.join(" "),
                repository.language.as_deref().unwrap_or_default(),
            )
            .to_lowercase();
            let matches = |terms: &[&str]| terms.iter().any(|t| text_matches_term(&text, t));
            let schematic = matches(&["schematic", "schematics", "原理图", "电路图", "schdoc"]);
            let layout = matches(&["pcb", "layout", "pcbdoc", "布板", "布线", "电路板"]);
            let eda = matches(&["kicad", "altium", "easyeda", "eagle", "立创eda"]);
            let board = matches(&[
                "board",
                "devboard",
                "card",
                "开发板",
                "板卡",
                "加速卡",
                "加速板",
            ]);
            let card = ["accelerator", "acceleration card", "加速卡", "加速板"]
                .iter()
                .any(|t| text_matches_term(&identity, t));
            let pcie = matches(&["pcie", "pci e", "pci express", "m.2"]);
            let fpga = matches(&[
                "fpga",
                "artix",
                "kintex",
                "zynq",
                "ecp5",
                "spartan",
                "cyclone",
                "ice40",
                "gowin",
                "现场可编程门阵列",
            ]);
            let mut signals = Vec::new();
            if schematic {
                signals.push("原理图");
            }
            if layout {
                signals.push("PCB/布局");
            }
            if eda {
                signals.push("EDA 格式");
            }
            if board {
                signals.push("板卡");
            }
            if !signals.is_empty() {
                score.target_type += weights.target_type_match * (signals.len().min(2) as f64);
                reasons.push(format!("板卡元数据线索（{}）", signals.join("、")));
            }
            if intent.features.iter().any(|s| s == "accelerator card") {
                if card {
                    score.target_type += weights.target_type_match * 2.0;
                    reasons.push("名称或描述含加速器相关关键词".into());
                }
                if pcie {
                    score.target_type += weights.target_type_match;
                    reasons.push("含 PCIe 或 M.2 接口线索".into());
                }
                if !card && !pcie {
                    score.penalties -= weights.target_type_mismatch_penalty;
                    reasons.push("缺少加速卡或 PCIe 接口线索，已降权".into());
                }
                if matches(&["adapter", "adaptor", "breakout", "转接板", "转接卡"]) && !card {
                    score.penalties -= weights.target_type_mismatch_penalty;
                    reasons.push("偏接口转接板，已降权".into());
                }
            }
            if intent.english_terms.iter().any(|t| t == "FPGA") && !fpga {
                score.penalties -= weights.domain_conflict_penalty;
                reasons.push("元数据缺少 FPGA 器件线索，已降权".into());
            }
            if matches(&["awesome", "roadmap", "tutorial", "资料汇总", "教程"])
                || (!(schematic || layout || eda)
                    && matches(&["driver", "sdk", "firmware", "rtl", "驱动", "固件"]))
            {
                score.penalties -= weights.domain_conflict_penalty;
                reasons.push("偏清单、教程或逻辑与软件实现，已降权".into());
            }
        }
        TargetKind::Tool => {
            if !tool_signals.is_empty() {
                score.target_type += weights.target_type_match;
                reasons.push(format!("符合工具定位（信号：{}）", preview(&tool_signals)));
            } else if !driver_signals.is_empty() {
                score.penalties -= weights.target_type_mismatch_penalty;
                reasons.push(format!(
                    "偏驱动属性（信号：{}），与工具型需求存在偏差",
                    preview(&driver_signals)
                ));
            }
        }
        TargetKind::Library => {
            if !library_signals.is_empty() {
                score.target_type += weights.target_type_match;
                reasons.push(format!(
                    "符合库/组件定位（信号：{}）",
                    preview(&library_signals)
                ));
            }
        }
        TargetKind::Driver => {
            if !driver_signals.is_empty() {
                score.target_type += weights.target_type_match;
                reasons.push(format!(
                    "符合驱动定位（信号：{}）",
                    preview(&driver_signals)
                ));
            }
        }
        TargetKind::General => {}
    }
}

fn scoring_terms(intent: &QueryIntent) -> Vec<String> {
    let mut terms = intent.english_terms.clone();
    for value in intent.domains.iter().chain(&intent.features) {
        if !terms.iter().any(|term| term.eq_ignore_ascii_case(value)) {
            terms.push(value.clone());
        }
    }
    terms.retain(|term| {
        let trimmed = term.trim();
        trimmed.chars().count() >= 2
            && !matches!(
                trimmed.to_lowercase().as_str(),
                "open source" | "tool" | "project"
            )
    });
    terms.truncate(40);
    terms
}

fn matching_terms(terms: &[String], text: &str) -> Vec<String> {
    terms
        .iter()
        .filter(|term| text_matches_term(text, term))
        .cloned()
        .collect()
}

/// 对纯英文技术词使用非字母数字边界匹配，避免短词（如 ai、ip）误命中 main、script 等单词内部。
pub(crate) fn text_matches_term(text: &str, term: &str) -> bool {
    let needle = term.trim().to_lowercase().replace(['-', '_'], " ");
    if needle.is_empty() {
        return false;
    }
    let ascii_phrase = needle
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '+' | '#' | '.'));
    if !ascii_phrase {
        return text.contains(&needle);
    }
    let text_norm = text.to_lowercase().replace(['-', '_'], " ");
    let mut search_from = 0;
    while let Some(pos) = text_norm[search_from..].find(&needle) {
        let start = search_from + pos;
        let end = start + needle.len();
        let before_ok = text_norm[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        let after_ok = text_norm[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        if before_ok && after_ok {
            return true;
        }
        search_from = start + needle.chars().next().map(char::len_utf8).unwrap_or(1);
        if search_from >= text_norm.len() {
            break;
        }
    }
    false
}

fn desired_languages(request: &SearchRequest, intent: &QueryIntent) -> Vec<String> {
    request
        .language
        .clone()
        .map(|language| vec![language])
        .unwrap_or_else(|| intent.languages.clone())
}

fn recency_factor(date: DateTime<Utc>, now: DateTime<Utc>) -> f64 {
    let days = (now - date).num_days();
    match days {
        i64::MIN..=-1 => 1.0,
        0..=30 => 1.0,
        31..=180 => 0.75,
        181..=365 => 0.5,
        366..=730 => 0.25,
        _ => 0.0,
    }
}

fn preview(values: &[String]) -> String {
    values
        .iter()
        .take(3)
        .cloned()
        .collect::<Vec<_>>()
        .join("、")
}

use std::collections::HashMap;

const COSINE_STOPWORDS: &[&str] = &[
    "the",
    "and",
    "for",
    "with",
    "from",
    "that",
    "this",
    "into",
    "are",
    "was",
    "has",
    "have",
    "you",
    "your",
    "can",
    "not",
    "all",
    "any",
    "out",
    "via",
    "use",
    "used",
    "using",
    "based",
    "open",
    "source",
    "project",
    "projects",
    "tool",
    "tools",
    "software",
    "library",
    "libraries",
    "framework",
    "frameworks",
    "app",
    "application",
    "applications",
    "support",
    "supporting",
    "provide",
    "provides",
    "solution",
];

fn extract_weighted_tokens(text: &str, weight: f64, out: &mut HashMap<String, f64>) {
    let normalized = text.to_lowercase().replace(['-', '_', '.'], " ");
    let tokens: Vec<&str> = normalized
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| t.len() >= 2 && !COSINE_STOPWORDS.contains(t))
        .collect();
    for token in &tokens {
        *out.entry(format!("w:{token}")).or_default() += weight;
    }
    for pair in tokens.windows(2) {
        *out.entry(format!("p:{} {}", pair[0], pair[1])).or_default() += weight * 1.4;
    }
}

fn query_vector(intent: &QueryIntent) -> HashMap<String, f64> {
    let mut map: HashMap<String, f64> = HashMap::new();
    for term in &intent.english_terms {
        let clean = term.to_lowercase().replace(['-', '_'], " ");
        let toks: Vec<&str> = clean
            .split_whitespace()
            .filter(|t| t.len() >= 2 && !COSINE_STOPWORDS.contains(t))
            .collect();
        for t in &toks {
            *map.entry(format!("w:{t}")).or_default() += 1.6;
        }
        if toks.len() == 2 {
            *map.entry(format!("p:{} {}", toks[0], toks[1])).or_default() += 2.8;
        } else if toks.len() > 2 {
            for pair in toks.windows(2) {
                *map.entry(format!("p:{} {}", pair[0], pair[1])).or_default() += 1.8;
            }
        }
    }
    for domain in &intent.domains {
        if domain.is_ascii() {
            extract_weighted_tokens(domain, 1.5, &mut map);
        }
    }
    map
}

fn document_vector(repo: &Repository) -> HashMap<String, f64> {
    let mut map: HashMap<String, f64> = HashMap::new();
    extract_weighted_tokens(&repo.full_name.replace('/', " "), 1.5, &mut map);
    if let Some(desc) = &repo.description {
        extract_weighted_tokens(desc, 1.0, &mut map);
    }
    if !repo.topics.is_empty() {
        extract_weighted_tokens(&repo.topics.join(" "), 1.5, &mut map);
    }
    map
}

fn idf_value(feature: &str, df: &HashMap<String, usize>, n_docs: usize) -> f64 {
    let df = df.get(feature).copied().unwrap_or(0);
    (((n_docs + 1) as f64) / ((df + 1) as f64)).ln() + 1.0
}

fn feature_label(feature: &str) -> String {
    feature
        .strip_prefix("w:")
        .or_else(|| feature.strip_prefix("p:"))
        .unwrap_or(feature)
        .to_owned()
}

/// 对候选池计算查询与仓库文本的 TF-IDF 余弦相似度（0～1），并返回贡献最大的共享术语用于解释。
fn compute_semantic_similarity(
    intent: &QueryIntent,
    candidates: &[Candidate],
) -> Vec<(f64, Vec<String>)> {
    if candidates.is_empty() || intent.english_terms.is_empty() {
        return vec![(0.0, Vec::new()); candidates.len()];
    }
    let q_vec = query_vector(intent);
    if q_vec.is_empty() {
        return vec![(0.0, Vec::new()); candidates.len()];
    }
    let d_vecs: Vec<HashMap<String, f64>> = candidates
        .iter()
        .map(|c| document_vector(&c.repository))
        .collect();

    let n_docs = d_vecs.len();
    let mut df: HashMap<String, usize> = HashMap::new();
    for doc in &d_vecs {
        for key in doc.keys() {
            *df.entry(key.clone()).or_default() += 1;
        }
    }

    let mut doc_norms = Vec::with_capacity(n_docs);
    for doc in &d_vecs {
        let mut norm_sq = 0.0;
        for (k, w) in doc {
            let weight = w * idf_value(k, &df, n_docs);
            norm_sq += weight * weight;
        }
        doc_norms.push(norm_sq.sqrt());
    }
    let mut q_norm_sq = 0.0;
    for (k, w) in &q_vec {
        let weight = w * idf_value(k, &df, n_docs);
        q_norm_sq += weight * weight;
    }
    let q_norm = q_norm_sq.sqrt();
    if q_norm == 0.0 {
        return vec![(0.0, Vec::new()); candidates.len()];
    }

    d_vecs
        .iter()
        .zip(doc_norms.iter())
        .map(|(doc, doc_norm)| {
            if *doc_norm == 0.0 {
                return (0.0, Vec::new());
            }
            let mut dot = 0.0;
            let mut contribs: Vec<(f64, &str)> = Vec::new();
            for (k, qw) in &q_vec {
                if let Some(dw) = doc.get(k) {
                    let idf = idf_value(k, &df, n_docs);
                    let part = qw * dw * idf * idf;
                    if part > 0.0 {
                        dot += part;
                        contribs.push((part, k.as_str()));
                    }
                }
            }
            let cosine = (dot / (q_norm * doc_norm)).clamp(0.0, 1.0);
            contribs.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
            let mut labels: Vec<String> = Vec::new();
            for (_, feature) in contribs {
                let label = feature_label(feature);
                if !labels.contains(&label) {
                    labels.push(label);
                }
                if labels.len() >= 3 {
                    break;
                }
            }
            (cosine, labels)
        })
        .collect()
}

fn round(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

#[cfg(test)]
mod tests {
    use chrono::Duration;

    use super::*;

    fn repository(id: u64, name: &str, description: &str, stars: u64) -> Repository {
        let now = Utc::now();
        Repository {
            id,
            full_name: name.to_owned(),
            html_url: format!("https://github.com/{name}"),
            description: Some(description.to_owned()),
            stars,
            forks: stars / 10,
            language: Some("Rust".to_owned()),
            updated_at: now,
            pushed_at: Some(now),
            archived: false,
            fork: false,
            license: Some("MIT".to_owned()),
            topics: vec!["serial".to_owned()],
        }
    }

    fn query(id: &str) -> ExpandedQuery {
        ExpandedQuery {
            id: id.to_owned(),
            query: "serial in:name,description,readme".to_owned(),
            strategy: "test".to_owned(),
            terms: vec!["serial".to_owned()],
        }
    }

    #[test]
    fn relevance_and_maintenance_outweigh_raw_stars() {
        let now = Utc::now();
        let mut relevant = repository(1, "acme/serial-studio", "Rust serial port monitor", 200);
        relevant.pushed_at = Some(now - Duration::days(3));
        let mut popular = repository(2, "acme/unrelated-database", "database engine", 100_000);
        popular.description = Some("database engine".to_owned());
        popular.topics = vec!["database".to_owned()];
        popular.language = Some("C++".to_owned());
        popular.pushed_at = Some(now - Duration::days(1200));
        popular.updated_at = now - Duration::days(1200);
        let mut request = SearchRequest::new("Rust 串口调试");
        request.language = Some("Rust".to_owned());
        let intent = QueryIntent {
            original_query: request.query.clone(),
            languages: vec!["Rust".to_owned()],
            english_terms: vec!["serial".to_owned(), "serial port monitor".to_owned()],
            ..QueryIntent::default()
        };
        let results = rank_candidates(
            vec![
                Candidate {
                    repository: popular,
                    queries: vec![query("q1")],
                },
                Candidate {
                    repository: relevant,
                    queries: vec![query("q1"), query("q2")],
                },
            ],
            2,
            &request,
            &intent,
            &RankingWeights::default(),
            now,
        );
        assert_eq!(results[0].repository.id, 1);
        assert!(results[0]
            .match_reasons
            .iter()
            .any(|reason| reason.contains("2 个不同扩展查询")));
    }

    #[test]
    fn tool_intent_penalizes_driver_only_repos_without_tool_signals() {
        let now = Utc::now();
        let mut driver_repo = repository(
            1,
            "acme/uart-driver",
            "A no_std UART driver for MCU",
            50_000,
        );
        driver_repo.topics = vec!["no-std".to_owned(), "driver".to_owned()];
        driver_repo.pushed_at = Some(now);
        let tool_repo = repository(2, "acme/serial-studio", "Serial terminal monitor app", 100);
        let mut request = SearchRequest::new("串口调试工具");
        request.language = None;
        let intent = QueryIntent {
            original_query: request.query.clone(),
            english_terms: vec!["serial port".to_owned()],
            target_kind: crate::TargetKind::Tool,
            ..QueryIntent::default()
        };
        let results = rank_candidates(
            vec![
                Candidate {
                    repository: driver_repo,
                    queries: vec![query("q1")],
                },
                Candidate {
                    repository: tool_repo,
                    queries: vec![query("q1")],
                },
            ],
            2,
            &request,
            &intent,
            &RankingWeights::default(),
            now,
        );
        assert_eq!(results[0].repository.id, 2);
        assert!(results[1]
            .match_reasons
            .iter()
            .any(|reason| reason.contains("偏驱动属性")));
    }

    #[test]
    fn fpga_query_penalizes_web_rtl_layout_repos() {
        let now = Utc::now();
        let mut rtlcss_repo = repository(
            1,
            "acme/rtlcss",
            "RTL CSS framework for right-to-left languages",
            50_000,
        );
        rtlcss_repo.topics = vec!["css".to_owned(), "rtl".to_owned()];
        rtlcss_repo.language = Some("JavaScript".to_owned());
        let mut fpga_repo = repository(
            2,
            "acme/fpga-vision",
            "FPGA RTL image processing pipeline",
            120,
        );
        fpga_repo.topics = vec!["fpga".to_owned(), "rtl".to_owned()];
        fpga_repo.language = Some("Verilog".to_owned());
        let intent = QueryIntent {
            original_query: "FPGA 图像处理 RTL".to_owned(),
            english_terms: vec![
                "FPGA".to_owned(),
                "RTL".to_owned(),
                "image processing".to_owned(),
            ],
            target_kind: crate::TargetKind::General,
            ..QueryIntent::default()
        };
        let results = rank_candidates(
            vec![
                Candidate {
                    repository: rtlcss_repo,
                    queries: vec![query("q1")],
                },
                Candidate {
                    repository: fpga_repo,
                    queries: vec![query("q1")],
                },
            ],
            1,
            &SearchRequest::new("FPGA 图像处理"),
            &intent,
            &RankingWeights::default(),
            now,
        );
        assert_eq!(
            results[0].repository.id, 2,
            "网页 RTL 排版仓库不应排在 FPGA RTL 项目之前"
        );
        assert!(results[1]
            .match_reasons
            .iter()
            .any(|reason| reason.contains("领域一致性降权")));
    }

    #[test]
    fn multi_concept_intersection_beats_generic_hdl_repo() {
        let now = Utc::now();
        let mut generic_hdl = repository(
            1,
            "analogdevicesinc/hdl",
            "Analog Devices HDL libraries and IP cores",
            2087,
        );
        generic_hdl.topics = vec!["fpga".to_owned(), "hdl".to_owned()];
        generic_hdl.language = Some("Verilog".to_owned());

        let mut vision = repository(
            2,
            "dtysky/FPGA-Imaging-Library",
            "FPGA image processing library in Verilog",
            639,
        );
        vision.topics = vec!["fpga".to_owned(), "image-processing".to_owned()];
        vision.language = Some("Verilog".to_owned());

        let generic_query = ExpandedQuery {
            id: "q5".to_owned(),
            query: "topic:fpga archived:false".to_owned(),
            strategy: "GitHub Topic 领域召回".to_owned(),
            terms: vec!["fpga".to_owned()],
        };
        let combo_query = ExpandedQuery {
            id: "q1".to_owned(),
            query: "FPGA \"image processing\" in:name,description".to_owned(),
            strategy: "核心概念交集精准召回".to_owned(),
            terms: vec!["FPGA".to_owned(), "image processing".to_owned()],
        };
        let intent = QueryIntent {
            original_query: "FPGA 图像处理开源方案".to_owned(),
            english_terms: vec![
                "FPGA".to_owned(),
                "HDL".to_owned(),
                "RTL".to_owned(),
                "image processing".to_owned(),
            ],
            domains: vec!["digital hardware".to_owned(), "image processing".to_owned()],
            ..QueryIntent::default()
        };
        let results = rank_candidates(
            vec![
                Candidate {
                    repository: generic_hdl,
                    queries: vec![generic_query],
                },
                Candidate {
                    repository: vision,
                    queries: vec![combo_query],
                },
            ],
            6,
            &SearchRequest::new("FPGA 图像处理开源方案"),
            &intent,
            &RankingWeights::default(),
            now,
        );
        assert_eq!(results[0].repository.id, 2);
        assert!(results[0]
            .match_reasons
            .iter()
            .any(|reason| reason.contains("核心概念交集精准查询")));
        assert!(
            results[1].score_breakdown.text_relevance < results[0].score_breakdown.text_relevance
        );
    }

    #[test]
    fn word_boundary_matching_avoids_substring_false_positives() {
        assert!(text_matches_term("ai tools", "ai"));
        assert!(!text_matches_term("available for scripting", "ai"));
        assert!(text_matches_term("analogdevicesinc/hdl", "hdl"));
        assert!(text_matches_term("FPGA-Imaging-Library", "fpga"));
    }

    #[test]
    fn tfidf_cosine_prefers_semantic_overlap_and_gives_real_shared_terms() {
        let request = SearchRequest::new("FPGA 图像处理开源方案");
        let intent = QueryIntent {
            original_query: request.query.clone(),
            domains: vec!["FPGA".to_owned(), "图像处理".to_owned()],
            english_terms: vec![
                "FPGA".to_owned(),
                "image processing".to_owned(),
                "Verilog".to_owned(),
            ],
            ..QueryIntent::default()
        };
        let focused = Candidate::new(repository(
            1,
            "acme/fpga-vision-pipeline",
            "FPGA image processing pipeline written in Verilog",
            50,
        ));
        let unrelated = Candidate::new(repository(
            2,
            "acme/uart-timer-bsp",
            "Microcontroller GPIO timer and watchdog peripheral package",
            50,
        ));
        let results = rank_candidates(
            vec![unrelated, focused],
            6,
            &request,
            &intent,
            &RankingWeights::default(),
            Utc::now(),
        );
        assert_eq!(results[0].repository.full_name, "acme/fpga-vision-pipeline");
        assert!(results[0].score_breakdown.semantic > results[1].score_breakdown.semantic);
        assert!(results[0].score_breakdown.semantic > 0.0);
        assert!(results[0]
            .match_reasons
            .iter()
            .any(|m| m.contains("词袋语义相似度") && m.contains("fpga")));
    }
}

use std::{collections::HashSet, sync::OnceLock};

use async_trait::async_trait;
use regex::Regex;

use super::{finalize_queries, push_unique, QueryDraft, QueryExpander};
use crate::{Dictionary, Expansion, QueryIntent, SearchError, SearchRequest, TargetKind, TermRule};

static DEFAULT_DICTIONARY: OnceLock<Dictionary> = OnceLock::new();

/// 基于内置及用户词典的确定性扩展器，不需要网络。
#[derive(Debug, Clone)]
pub struct OfflineExpander {
    custom_dictionary: Dictionary,
}

impl Default for OfflineExpander {
    fn default() -> Self {
        Self::new(Dictionary::default())
    }
}

impl OfflineExpander {
    pub fn new(custom_dictionary: Dictionary) -> Self {
        Self { custom_dictionary }
    }

    fn dictionary(&self) -> &'static Dictionary {
        DEFAULT_DICTIONARY.get_or_init(|| {
            serde_json::from_str(include_str!("default_dictionary.json"))
                .expect("内置词典必须是合法 JSON")
        })
    }

    fn matched_rules(&self, query_text: &str) -> Vec<&TermRule> {
        self.custom_dictionary
            .terms
            .iter()
            .chain(self.dictionary().terms.iter())
            .filter(|rule| triggers(rule).any(|trigger| trigger_matches(query_text, trigger)))
            .collect()
    }

    fn extract_intent(
        &self,
        request: &SearchRequest,
        rules: &[&TermRule],
    ) -> (QueryIntent, Vec<String>) {
        let mut intent = QueryIntent {
            original_query: request.query.clone(),
            ..QueryIntent::default()
        };
        let mut topics = Vec::new();
        for rule in rules {
            for value in rule.english.iter().chain(&rule.aliases) {
                push_unique(&mut intent.english_terms, value);
            }
            for value in &rule.languages {
                push_unique(&mut intent.languages, value);
            }
            for value in &rule.platforms {
                push_unique(&mut intent.platforms, value);
            }
            for value in &rule.topics {
                push_unique(&mut topics, value);
            }
            if let Some(domain) = &rule.domain {
                push_unique(&mut intent.domains, domain);
            }
            if let Some(feature) = &rule.feature {
                push_unique(&mut intent.features, feature);
            }
        }
        for language in detect_languages(&request.query) {
            push_unique(&mut intent.languages, language);
        }
        intent.target_kind = detect_target_kind(&request.query);
        let has = |term: &str| intent.english_terms.iter().any(|v| v == term);
        let card = has("accelerator card");
        let pcb = has("PCB") || has("schematic") || has("PCB layout");
        let fpga = has("FPGA");
        let layout = trigger_matches(&request.query, "layout");
        let accelerator = trigger_matches(&request.query, "accelerator");
        if request.board_pairs
            || (intent.target_kind == TargetKind::General
                && (card
                    || pcb
                    || (fpga
                        && (accelerator
                            || layout
                            || has("KiCad")
                            || has("Altium")
                            || has("EasyEDA")))))
        {
            intent.target_kind = TargetKind::Board;
            if !card && accelerator {
                push_unique(&mut intent.features, "accelerator card");
                push_unique(&mut intent.english_terms, "accelerator");
            }
            if layout || request.board_pairs {
                push_unique(&mut intent.features, "PCB layout");
                push_unique(&mut intent.english_terms, "PCB layout");
            }
            if request.board_pairs {
                push_unique(&mut intent.features, "schematic");
                push_unique(&mut intent.english_terms, "schematic");
                push_unique(&mut intent.constraints, "board_pairs");
            }
        }
        if let Some(language) = &request.language {
            push_unique(&mut intent.languages, language);
            push_unique(&mut intent.constraints, format!("language:{language}"));
        }
        if let Some(min_stars) = request.min_stars {
            push_unique(&mut intent.constraints, format!("stars>={min_stars}"));
        }
        if let Some(date) = &request.pushed_after {
            push_unique(&mut intent.constraints, format!("pushed>={date}"));
        }
        if let Some(topic) = &request.topic {
            push_unique(&mut intent.constraints, format!("topic:{topic}"));
            push_unique(&mut topics, topic);
        }
        (intent, topics)
    }

    fn drafts(
        &self,
        request: &SearchRequest,
        intent: &QueryIntent,
        rules: &[&TermRule],
        topics: &[String],
    ) -> (Vec<QueryDraft>, Option<String>) {
        let mut raw_fallback = residual_query(&request.query, rules);
        if intent.target_kind == TargetKind::Board {
            return (board_queries(intent, rules, raw_fallback.as_deref()), None);
        }
        if !intent.english_terms.is_empty()
            && raw_fallback.as_deref().is_some_and(|raw| {
                intent
                    .languages
                    .iter()
                    .any(|language| language.eq_ignore_ascii_case(raw))
            })
        {
            raw_fallback = None;
        }
        let normalized_lower = request.query.to_lowercase();
        let primary_terms =
            primary_concepts(&normalized_lower, rules, intent, raw_fallback.as_deref());
        let modifier_terms = modifier_concepts(rules);
        let core_rules = ordered_core_rules(&normalized_lower, rules);
        let mut drafts = Vec::new();

        // 只把“不同领域锚点”（domain 非空且互不相同，例如数字硬件 FPGA 与图像处理）视为正交概念，
        // 避免把“调试工具”等泛化特征词与“串口调试”交叉 AND 在一起造成检索过窄。
        let mut domain_concepts: Vec<String> = Vec::new();
        let mut seen_domains: Vec<&str> = Vec::new();
        for rule in &core_rules {
            if let (Some(domain), Some(term)) = (rule.domain.as_deref(), rule.english.first()) {
                if !seen_domains.contains(&domain) {
                    seen_domains.push(domain);
                    push_unique(&mut domain_concepts, term);
                }
            }
        }
        let anchor_primary = domain_concepts.first().or_else(|| primary_terms.first());

        // 多正交概念（如“FPGA”+“图像处理”）：首条给交集精准查询，随后给各概念独立召回保证广度；
        // 跨查询命中的仓库会在排序阶段自然排到前列。
        if domain_concepts.len() >= 2 {
            let pair = [domain_concepts[0].clone(), domain_concepts[1].clone()];
            self.push_draft(
                &mut drafts,
                &pair,
                "in:name,description",
                "核心概念交集精准召回",
                true,
            );
        }

        if let Some(first) = anchor_primary {
            self.push_draft(
                &mut drafts,
                std::slice::from_ref(first),
                "in:name,description,readme",
                "核心术语广域召回",
                true,
            );
        }

        let mut alias_pushed = false;
        if domain_concepts.len() < 2 {
            if let Some(alias) = alias_from_rules(&core_rules) {
                push_alias_draft(
                    self,
                    &mut drafts,
                    &alias,
                    anchor_primary,
                    "in:name,description,readme",
                    "英文别名与近义术语",
                );
                alias_pushed = true;
            }
        }

        // 第二领域概念独立召回（修复此前被 english[1] 遮蔽导致“图像处理”完全未检索的问题）。
        if let Some(second) = domain_concepts.get(1) {
            self.push_draft(
                &mut drafts,
                std::slice::from_ref(second),
                "in:name,description",
                "核心子需求独立召回",
                true,
            );
        }

        // 场景/约束修饰词（本地运行、跨平台等）单独成查询，避免混进主领域词组导致过窄。
        if let Some(modifier) = modifier_terms.first() {
            self.push_draft(
                &mut drafts,
                std::slice::from_ref(modifier),
                "in:name,description,readme",
                "场景与约束修饰召回",
                true,
            );
        }

        if !alias_pushed {
            if let Some(alias) = alias_from_rules(&core_rules) {
                push_alias_draft(
                    self,
                    &mut drafts,
                    &alias,
                    anchor_primary,
                    "in:name,description,readme",
                    "英文别名与近义术语",
                );
            }
        }

        // 按各核心规则分散取 Topic，避免所有 topic 都来自第一条规则（如同时覆盖 fpga 与 image-processing）。
        for topic in prioritized_topics(&core_rules, topics) {
            let strategy = if drafts
                .iter()
                .any(|d| d.strategy.starts_with("GitHub Topic"))
            {
                "GitHub Topic 补充召回"
            } else {
                "GitHub Topic 领域召回"
            };
            drafts.push(QueryDraft::new(
                format!("topic:{topic}"),
                format!("{strategy}（{topic}）"),
                vec![topic.clone()],
            ));
            if drafts
                .iter()
                .filter(|d| d.strategy.starts_with("GitHub Topic"))
                .count()
                >= 2
            {
                break;
            }
        }

        if let Some(first) = anchor_primary {
            self.push_draft(
                &mut drafts,
                std::slice::from_ref(first),
                "in:name",
                "仓库名称高精度召回",
                false,
            );
        }

        if let Some(term) = secondary_from_rules(&core_rules) {
            push_alias_draft(
                self,
                &mut drafts,
                &term,
                anchor_primary,
                "in:name,description",
                "替代英文译法与次概念",
            );
        }

        if let Some(first) = anchor_primary {
            self.push_draft(
                &mut drafts,
                std::slice::from_ref(first),
                "in:readme",
                "README 功能证据召回",
                false,
            );
        }

        if let Some(raw) = &raw_fallback {
            if !primary_terms
                .iter()
                .any(|term| term.eq_ignore_ascii_case(raw))
            {
                let raw_terms = vec![raw.clone()];
                self.push_draft(
                    &mut drafts,
                    &raw_terms,
                    "in:name,description,readme",
                    "保留未翻译的原始核心词",
                    true,
                );
            }
        }

        if drafts.len() < 3 {
            if let Some(first) = primary_terms.first() {
                self.push_draft(
                    &mut drafts,
                    std::slice::from_ref(first),
                    "in:description",
                    "仓库描述补充召回",
                    false,
                );
            }
        }
        (drafts, raw_fallback)
    }

    fn push_draft(
        &self,
        drafts: &mut Vec<QueryDraft>,
        terms: &[String],
        scope: &str,
        strategy: &str,
        exact_phrase: bool,
    ) {
        if terms.is_empty() {
            return;
        }
        let query_terms = terms
            .iter()
            .take(3)
            .map(|term| {
                if exact_phrase {
                    quote_term(term)
                } else {
                    term.replace('"', "")
                }
            })
            .collect::<Vec<_>>();
        drafts.push(QueryDraft::new(
            format!("{} {scope}", query_terms.join(" ")),
            strategy,
            terms.to_vec(),
        ));
    }
}

/// 英文规范短语也可触发同一规则，避免在中英混排时只识别 FPGA 等缩写。
/// 不自动反向匹配别名或短词，例如 RTL、IP 和 CAN。
fn triggers(rule: &TermRule) -> impl Iterator<Item = &String> {
    rule.triggers
        .iter()
        .chain(rule.english.iter().filter(|term| term.contains(' ')))
}

/// 将板卡、原理图、布板作为同一个设计需求规划。每条都保留硬件锚点，
/// 同时覆盖中文 README 和只提到工具名称的英文工程。
fn board_queries(
    intent: &QueryIntent,
    rules: &[&TermRule],
    residual: Option<&str>,
) -> Vec<QueryDraft> {
    let has = |term: &str| {
        intent
            .english_terms
            .iter()
            .chain(&intent.features)
            .any(|s| s == term)
    };
    let card = has("accelerator card");
    let design = has("schematic") || has("PCB layout") || has("PCB");
    let mut anchors = Vec::new();
    if has("FPGA") {
        push_unique(&mut anchors, "FPGA");
    }
    if has("PCIe") {
        push_unique(&mut anchors, "PCIe");
    }
    // 保留器件名称和料号。M.2 中的点会在 residual_query 中被当作标点。
    if trigger_matches(&intent.original_query, "M.2") {
        push_unique(&mut anchors, "M.2");
    }
    if let Some(raw) = residual {
        for word in raw.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))) {
            if (word.chars().any(|c| c.is_ascii_digit())
                && word.chars().any(|c| c.is_ascii_alphabetic()))
                || matches!(
                    word.to_ascii_lowercase().as_str(),
                    "zynq"
                        | "kintex"
                        | "artix"
                        | "spartan"
                        | "cyclone"
                        | "gowin"
                        | "xilinx"
                        | "altera"
                        | "lattice"
                        | "arduino"
                        | "ultrascale"
                        | "versal"
                )
            {
                push_unique(&mut anchors, word.trim_matches(['-', '_']));
            }
        }
    }
    for rule in rules {
        if rule.domain.is_some() && !is_modifier_rule(rule) {
            if let Some(term) = rule.english.first() {
                if !matches!(term.as_str(), "PCB" | "PCI Express" | "EDA") {
                    push_unique(&mut anchors, term);
                }
            }
        }
    }
    anchors.truncate(3);
    let mut tools = ["KiCad", "Altium", "EasyEDA", "EAGLE"]
        .into_iter()
        .filter(|s| has(s));
    let eda = match (tools.next(), tools.next()) {
        (Some(tool), None) => Some(tool),
        _ => None,
    };
    if let Some(tool) = eda {
        push_unique(&mut anchors, tool);
    }
    let mut drafts = Vec::new();
    let mut add = |words: &[&str], scope: &str, strategy: &str| {
        let mut terms = anchors.clone();
        for word in words {
            push_unique(&mut terms, *word);
        }
        let query = terms
            .iter()
            .map(|s| quote_term(s))
            .collect::<Vec<_>>()
            .join(" ");
        drafts.push(QueryDraft::new(
            format!("{query} in:{scope}"),
            strategy,
            terms,
        ));
    };
    let broad = "name,description,readme";
    let narrow = "name,description";
    if card && !design {
        add(&["accelerator card"], broad, "加速卡交集精准召回");
        add(&["PCIe", "board"], narrow, "PCIe 板卡参考");
        add(&["加速卡"], broad, "中文加速卡资料");
        add(&["accelerator", "PCB"], broad, "加速卡电路设计");
        add(&["accelerator board"], broad, "加速板英文别名");
        add(&["PCIe", eda.unwrap_or("KiCad")], broad, "PCIe 开源硬件");
        add(&["acceleration card"], broad, "加速卡英文别名");
        add(&["PCIe", "原理图"], broad, "中文板卡原理图");
        return drafts;
    }
    let mut first = vec!["schematic", "PCB"];
    if card {
        first.insert(0, "accelerator");
    }
    add(&first, broad, "板卡原理图与 PCB 交集精准召回");
    let mut source = vec![];
    if card {
        source.push("PCIe");
    } else if anchors.is_empty() {
        source.push("PCB");
    }
    if eda.is_none() {
        source.push("KiCad");
    } else {
        source.push("PCB");
    }
    add(&source, if card { broad } else { narrow }, "板卡设计源文件");
    add(&["原理图", "PCB"], broad, "中文原理图与布板资料");
    if card {
        add(&["PCIe", "board"], narrow, "PCIe 板卡参考");
        add(&["加速卡", "原理图"], broad, "中文加速卡原理图");
        add(&["PCIe", eda.unwrap_or("Altium")], broad, "PCIe 板卡工程");
        add(
            &["accelerator card", "PCB layout"],
            broad,
            "加速卡 PCB 布局",
        );
        add(&["PCIe", "schematic", "PCB"], broad, "PCIe 原理图与布板");
    } else {
        add(&["schematic", "layout"], broad, "原理图与布局布线");
        add(&[eda.unwrap_or("Altium"), "PCB"], broad, "PCB 设计工程");
        add(&["PCB", "board"], narrow, "板卡硬件设计");
        add(&["schematics", "PCB"], broad, "多页原理图与 PCB");
        add(&["硬件", "PCB"], broad, "中文开源硬件");
    }
    drafts
}

#[async_trait]
impl QueryExpander for OfflineExpander {
    async fn expand(&self, request: &SearchRequest) -> Result<Expansion, SearchError> {
        let rules = self.matched_rules(&request.query);
        let (intent, topics) = self.extract_intent(request, &rules);
        let (drafts, residual) = self.drafts(request, &intent, &rules, &topics);
        let queries = finalize_queries(request, &intent, drafts);
        let mut warnings = Vec::new();
        if residual.as_deref().is_some_and(|value| {
            value
                .chars()
                .any(|character| ('\u{4e00}'..='\u{9fff}').contains(&character))
        }) {
            warnings.push(
                "部分中文术语未命中离线词典，已保留原始核心词；可通过自定义词典或 AI 扩展补充译法"
                    .to_owned(),
            );
        }
        Ok(Expansion {
            intent,
            queries,
            warnings,
        })
    }
}

/// 区分修饰约束（跨平台、本地运行、高性能等）与核心领域概念，避免修饰词喧宾夺主。
fn alias_from_rules(core_rules: &[&TermRule]) -> Option<String> {
    core_rules
        .iter()
        .find_map(|rule| rule.aliases.first().cloned())
        .or_else(|| {
            core_rules
                .first()
                .and_then(|rule| rule.english.get(1).cloned())
        })
}

fn secondary_from_rules(core_rules: &[&TermRule]) -> Option<String> {
    core_rules
        .first()
        .and_then(|rule| rule.english.get(1).cloned())
}

/// GitHub 上容易跨领域误召回的短缩写/多义词（如 RTL 同时指硬件寄存器传输级与网页右到左排版，
/// EDA 同时指电子设计自动化与探索性数据分析，IP 同时指知识产权核与网络 IP 地址）。
fn is_ambiguous_alias(alias: &str) -> bool {
    matches!(
        alias.trim().to_lowercase().as_str(),
        "rtl" | "eda" | "ip" | "ic" | "cv" | "rl" | "dl" | "qa"
    )
}

fn push_alias_draft(
    expander: &OfflineExpander,
    drafts: &mut Vec<QueryDraft>,
    alias: &str,
    anchor: Option<&String>,
    broad_scope: &str,
    strategy: &str,
) {
    if alias.trim().is_empty() {
        return;
    }
    if is_ambiguous_alias(alias) {
        if let Some(anchor) = anchor.filter(|value| !value.eq_ignore_ascii_case(alias)) {
            let pair = vec![anchor.clone(), alias.to_owned()];
            expander.push_draft(
                drafts,
                &pair,
                "in:name,description",
                "锚点消歧别名组合召回",
                true,
            );
            return;
        }
        let single = vec![alias.to_owned()];
        expander.push_draft(drafts, &single, "in:name", strategy, false);
        return;
    }
    let single = vec![alias.to_owned()];
    expander.push_draft(drafts, &single, broad_scope, strategy, true);
}

fn prioritized_topics(core_rules: &[&TermRule], topics: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for rule in core_rules {
        if let Some(first) = rule.topics.first() {
            let clean = sanitize_topic(first);
            if !clean.is_empty() {
                push_unique(&mut out, clean);
            }
        }
    }
    for topic in topics {
        let clean = sanitize_topic(topic);
        if !clean.is_empty() {
            push_unique(&mut out, clean);
        }
    }
    out
}

fn is_modifier_rule(rule: &TermRule) -> bool {
    rule.domain.is_none()
        && rule.languages.is_empty()
        && (!rule.platforms.is_empty()
            || matches!(
                rule.feature.as_deref(),
                Some(
                    "high performance"
                        | "lightweight"
                        | "real-time processing"
                        | "local deployment"
                        | "cross-platform support"
                )
            ))
}

fn longest_matched_trigger(rule: &TermRule, normalized_query: &str) -> String {
    triggers(rule)
        .map(|trigger| trigger.trim().to_lowercase())
        .filter(|trigger| trigger_matches(normalized_query, trigger))
        .max_by_key(|trigger| trigger.chars().count())
        .unwrap_or_default()
}

/// 按触发词具体程度排序核心规则，并剔除被更长词组包含的子串规则（如已有“串口调试”则不再单列“串口”）。
fn ordered_core_rules<'a>(normalized_query: &str, rules: &[&'a TermRule]) -> Vec<&'a TermRule> {
    let mut candidates: Vec<(&TermRule, String)> = rules
        .iter()
        .filter(|rule| !is_modifier_rule(rule) && !rule.english.is_empty())
        .map(|rule| (*rule, longest_matched_trigger(rule, normalized_query)))
        .collect();
    // sort_by 为稳定排序，触发词等长时保持词典中的先后顺序。
    candidates.sort_by(|left, right| {
        let left_domain = usize::from(left.0.domain.is_some());
        let right_domain = usize::from(right.0.domain.is_some());
        right_domain
            .cmp(&left_domain)
            .then_with(|| right.1.chars().count().cmp(&left.1.chars().count()))
    });

    let mut selected: Vec<&TermRule> = Vec::new();
    let mut chosen_triggers: Vec<String> = Vec::new();
    for (rule, trigger) in candidates {
        let redundant = !trigger.is_empty()
            && chosen_triggers
                .iter()
                .any(|existing| existing.contains(&trigger));
        if redundant {
            continue;
        }
        push_unique(&mut chosen_triggers, trigger);
        selected.push(rule);
        if selected.len() >= 6 {
            break;
        }
    }
    selected
}

fn primary_concepts(
    normalized_query: &str,
    rules: &[&TermRule],
    intent: &QueryIntent,
    raw_fallback: Option<&str>,
) -> Vec<String> {
    let mut terms = Vec::new();
    for rule in ordered_core_rules(normalized_query, rules) {
        if let Some(term) = rule.english.first() {
            push_unique(&mut terms, term);
        }
    }
    if terms.is_empty() {
        for term in intent.english_terms.iter().take(3) {
            push_unique(&mut terms, term);
        }
    }
    if terms.is_empty() {
        if let Some(raw) = raw_fallback {
            push_unique(&mut terms, raw);
        }
    }
    terms.truncate(3);
    terms
}

fn modifier_concepts(rules: &[&TermRule]) -> Vec<String> {
    let mut terms = Vec::new();
    for rule in rules.iter().filter(|rule| is_modifier_rule(rule)) {
        if let Some(term) = rule.english.first() {
            push_unique(&mut terms, term);
        }
    }
    terms
}

fn detect_target_kind(query: &str) -> TargetKind {
    let lower = query.to_lowercase();
    if (lower.contains("驱动") && !lower.contains("驱动工具"))
        || contains_ascii_word(&lower, "driver")
    {
        return TargetKind::Driver;
    }
    if lower.contains("组件库")
        || lower.contains("函数库")
        || lower.contains("sdk")
        || contains_ascii_word(&lower, "crate")
        || contains_ascii_word(&lower, "library")
        || contains_ascii_word(&lower, "lib")
    {
        return TargetKind::Library;
    }
    if lower.contains("工具")
        || lower.contains("软件")
        || lower.contains("助手")
        || lower.contains("终端")
        || lower.contains("客户端")
        || lower.contains("桌面应用")
        || contains_ascii_word(&lower, "cli")
        || contains_ascii_word(&lower, "gui")
        || contains_ascii_word(&lower, "tool")
        || contains_ascii_word(&lower, "app")
        || contains_ascii_word(&lower, "terminal")
        || contains_ascii_word(&lower, "monitor")
    {
        return TargetKind::Tool;
    }
    TargetKind::General
}

fn contains_ascii_word(text: &str, needle: &str) -> bool {
    text.split(|character: char| !character.is_ascii_alphanumeric())
        .any(|token| token == needle)
}

fn residual_query(query: &str, rules: &[&TermRule]) -> Option<String> {
    let mut residual = query.to_owned();
    for rule in rules {
        for trigger in triggers(rule) {
            residual = replace_case_insensitive(&residual, trigger);
        }
    }
    for filler in [
        "请帮我",
        "帮我找",
        "找一个",
        "找一款",
        "寻找",
        "搜索",
        "推荐一下",
        "推荐",
        "有没有",
        "我想要",
        "需要",
        "开源方案",
        "开源项目",
        "编写的",
        "编写",
        "基于",
        "使用",
        "工具",
        "方案",
        "项目",
        "一下",
        "一个",
        "一款",
        "请",
        "的",
    ] {
        residual = residual.replace(filler, " ");
    }
    let residual = residual
        .chars()
        .map(|character| {
            if "，。！？；、,.!?;:：()（）[]【】".contains(character) {
                ' '
            } else {
                character
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let residual = residual.trim();
    if residual.chars().count() >= 2 {
        Some(residual.chars().take(80).collect())
    } else {
        None
    }
}

fn replace_case_insensitive(input: &str, needle: &str) -> String {
    let trimmed = needle.trim();
    if trimmed.is_empty() {
        return input.to_owned();
    }
    if !trimmed.is_ascii() {
        let lower_input = input.to_ascii_lowercase();
        let lower_needle = trimmed.to_ascii_lowercase();
        let mut offset = 0;
        let mut rebuilt = String::new();
        while let Some(rel) = lower_input[offset..].find(&lower_needle) {
            let start = offset + rel;
            let end = start + lower_needle.len();
            if !input.is_char_boundary(start) || !input.is_char_boundary(end) {
                break;
            }
            rebuilt.push_str(&input[offset..start]);
            rebuilt.push(' ');
            offset = end;
        }
        rebuilt.push_str(&input[offset..]);
        return rebuilt;
    }
    // 纯 ASCII 触发词仅移除满足词边界的整词，避免把 "cross" 里的 "ros" 抠掉。
    let haystack = input.to_ascii_lowercase().replace('_', "-");
    let target = trimmed.to_lowercase().replace('_', "-");
    let mut rebuilt = String::new();
    let mut cursor = 0usize;
    while cursor < haystack.len() {
        let Some(abs) = find_bounded(haystack.as_bytes(), target.as_bytes(), cursor) else {
            break;
        };
        let end = abs + target.len();
        rebuilt.push_str(&input[cursor..abs]);
        rebuilt.push(' ');
        cursor = end;
    }
    rebuilt.push_str(&input[cursor..]);
    rebuilt
}

/// 词边界匹配查找：中文等非 ASCII 走普通子串；纯 ASCII 要求边缘满足字母数字词边界（支持 C++/C#/RISC-V）。
fn trigger_matches(text: &str, trigger: &str) -> bool {
    let t = trigger.trim();
    if t.is_empty() {
        return false;
    }
    if !t.is_ascii() {
        return text.to_lowercase().contains(&t.to_lowercase());
    }
    let haystack = text.to_lowercase().replace('_', "-");
    let needle = t.to_lowercase().replace('_', "-");
    find_bounded(haystack.as_bytes(), needle.as_bytes(), 0).is_some()
}

fn find_bounded(haystack: &[u8], needle: &[u8], mut start: usize) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    while start + needle.len() <= haystack.len() {
        if &haystack[start..start + needle.len()] == needle {
            let end = start + needle.len();
            let left_ok = start == 0 || !haystack[start - 1].is_ascii_alphanumeric();
            let right_ok = end == haystack.len() || !haystack[end].is_ascii_alphanumeric();
            if left_ok && right_ok {
                return Some(start);
            }
        }
        start += 1;
    }
    None
}

fn detect_languages(query: &str) -> Vec<String> {
    let Ok(token_regex) = Regex::new(r"[A-Za-z][A-Za-z0-9_+#.-]*") else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut languages = Vec::new();
    for token in token_regex.find_iter(query).map(|capture| capture.as_str()) {
        let language = match token.to_ascii_lowercase().as_str() {
            "rust" => Some("Rust"),
            "python" | "python3" => Some("Python"),
            "go" | "golang" => Some("Go"),
            "c++" | "cpp" => Some("C++"),
            "c#" | "csharp" => Some("C#"),
            "c" => Some("C"),
            "java" => Some("Java"),
            "javascript" | "js" => Some("JavaScript"),
            "typescript" | "ts" => Some("TypeScript"),
            "kotlin" => Some("Kotlin"),
            "swift" => Some("Swift"),
            "zig" => Some("Zig"),
            "verilog" => Some("Verilog"),
            "vhdl" => Some("VHDL"),
            _ => None,
        };
        if let Some(language) = language {
            if seen.insert(language) {
                languages.push(language.to_owned());
            }
        }
    }
    if query.contains("C语言") && seen.insert("C") {
        languages.push("C".to_owned());
    }
    languages
}

fn quote_term(term: &str) -> String {
    let escaped = term.replace('"', "");
    if escaped.split_whitespace().count() > 1 {
        format!("\"{escaped}\"")
    } else {
        escaped
    }
}

fn sanitize_topic(topic: &str) -> String {
    topic
        .chars()
        .filter(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
        .collect::<String>()
        .to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_triggers_respect_word_boundaries_against_substring_false_hits() {
        // "ROS" 不应命中 "cross-platform" 的 c-ros-s；residual 也不应把 cross 抠成 c-ss。
        assert!(!trigger_matches("cross-platform serial tool", "ROS"));
        assert!(trigger_matches("ROS navigation node", "ROS"));
        // "RISC-V" 支持连字符与下划线等价。
        assert!(!trigger_matches("riscv", "RISC-V"));
        assert!(trigger_matches("RISC-V core", "RISC-V"));
        assert!(trigger_matches("risc_v soc", "RISC-V"));
        // "AI" 不应命中 "main"，"C++" 不应命中纯 "C"。
        assert!(!trigger_matches("main function", "AI"));
        assert!(trigger_matches("Edge AI board", "AI"));
        assert!(trigger_matches("C++ serial monitor", "C++"));
        assert!(!trigger_matches("C serial monitor", "C++"));
        assert_eq!(
            replace_case_insensitive("cross-platform FPGA", "ROS"),
            "cross-platform FPGA"
        );
        // 移除命中词时以单个空格占位防止左右相邻词粘连，原空格保留，因此前缀是两个空格（下游 split_whitespace 规范化）。
        assert_eq!(
            replace_case_insensitive("FPGA image processing", "FPGA"),
            "  image processing"
        );
    }

    #[tokio::test]
    async fn board_queries_keep_chinese_and_english_intersections_even_with_small_budget() {
        let expander = OfflineExpander::default();
        let mut previous = None;
        for text in [
            "我想艘fpga加速卡，我还想搜pcb原理图和画板，两个一起都要",
            "FPGA accelerator card schematics and PCB layout",
            "FPGA 加速卡 schematic + PCB布线",
            "现场可编程门阵列加速板 电路图和布板",
        ] {
            let mut req = SearchRequest::new(text);
            req.max_queries = 3;
            req.min_stars = Some(2);
            req.topic = Some("hardware".into());
            let expansion = expander.expand(&req).await.unwrap();
            assert_eq!(expansion.intent.target_kind, TargetKind::Board);
            assert_eq!(expansion.intent.original_query, text);
            assert!(expansion.intent.languages.is_empty());
            let queries = expansion.queries;
            assert_eq!(queries.len(), 3);
            assert!(queries[0].query.contains("FPGA accelerator schematic PCB"));
            assert!(queries[1].query.contains("FPGA PCIe KiCad"));
            assert!(queries[2].query.contains("FPGA 原理图 PCB"));
            assert!(queries.iter().all(|q| q
                .query
                .ends_with("stars:>=2 topic:hardware archived:false fork:false")));
            if let Some(last) = previous {
                assert_eq!(queries, last);
            }
            previous = Some(queries);
        }
    }

    #[tokio::test]
    async fn distinguish_boards_drivers_and_generic_pcb_design() {
        let expander = OfflineExpander::default();
        for text in ["fpga加速卡", "FPGA accelerator-card"] {
            let result = expander.expand(&SearchRequest::new(text)).await.unwrap();
            assert!(result.queries[0]
                .query
                .contains("FPGA \"accelerator card\""));
            assert!(result.queries.iter().any(|q| q.query.contains("加速卡")));
        }
        let pcb = expander
            .expand(&SearchRequest::new("STM32 PCB原理图和画板 Altium"))
            .await
            .unwrap();
        assert!(pcb.queries.iter().all(|q| q.query.contains("STM32")
            && q.query.contains("Altium")
            && !q.query.contains("FPGA")));
        let driver = expander
            .expand(&SearchRequest::new("FPGA 加速卡驱动"))
            .await
            .unwrap();
        assert_eq!(driver.intent.target_kind, TargetKind::Driver);
        let image = expander
            .expand(&SearchRequest::new("FPGA image processing"))
            .await
            .unwrap();
        assert!(image.queries[0].query.contains("image processing"));
        assert!(image.queries[0].query.contains("FPGA"));
    }

    #[tokio::test]
    async fn expands_chinese_serial_query_into_distinct_english_queries() {
        let expander = OfflineExpander::default();
        let request = SearchRequest::new("找一个 Rust 编写的串口调试工具");
        let expansion = expander.expand(&request).await.expect("expansion");
        assert_eq!(expansion.intent.original_query, request.query);
        assert!(expansion.intent.languages.contains(&"Rust".to_owned()));
        assert!(expansion
            .intent
            .english_terms
            .iter()
            .any(|term| term.contains("serial")));
        assert!((3..=8).contains(&expansion.queries.len()));
        assert!(expansion
            .queries
            .iter()
            .all(|query| query.query.contains("language:Rust")
                && query.query.contains("archived:false")
                && query.query.contains("fork:false")));
        let unique = expansion
            .queries
            .iter()
            .map(|query| query.query.to_lowercase())
            .collect::<HashSet<_>>();
        assert_eq!(unique.len(), expansion.queries.len());
    }

    #[tokio::test]
    async fn serial_queries_cover_complementary_facets_without_over_narrowing() {
        let expander = OfflineExpander::default();
        let expansion = expander
            .expand(&SearchRequest::new("找一个 Rust 编写的串口调试工具"))
            .await
            .expect("expansion");
        assert!((3..=8).contains(&expansion.queries.len()));
        for query in &expansion.queries {
            let topic_count = query.query.matches("topic:").count();
            assert!(
                topic_count <= 1,
                "单条查询不应叠加多个 topic：{}",
                query.query
            );
        }
        // 不应出现把两个长核心短语 AND 在一起的过窄组合。
        assert!(expansion.queries.iter().all(|query| {
            !(query.query.contains("\"serial port monitor\"")
                && query.query.contains("\"debugging tool\""))
        }));
        assert!(expansion.queries.iter().any(|query| {
            query.query.contains("topic:serial") || query.query.contains("serial terminal")
        }));
    }

    #[tokio::test]
    async fn unknown_chinese_is_preserved_not_fake_translated() {
        let expander = OfflineExpander::default();
        let expansion = expander
            .expand(&SearchRequest::new("量子纠缠可视化沙盒"))
            .await
            .expect("expansion");
        assert!((3..=8).contains(&expansion.queries.len()));
        assert!(expansion
            .queries
            .iter()
            .any(|query| query.query.contains("量子")));
        assert_eq!(expansion.warnings.len(), 1);
    }

    #[test]
    fn detects_mixed_language_constraints() {
        assert_eq!(
            detect_languages("Rust编写，兼容 C++ 和 Python"),
            vec!["Rust", "C++", "Python"]
        );
    }

    #[tokio::test]
    async fn fpga_image_query_covers_both_concepts_and_disambiguates_rtl() {
        let expander = OfflineExpander::default();
        let expansion = expander
            .expand(&SearchRequest::new("FPGA 图像处理开源方案"))
            .await
            .expect("expansion");
        let queries: Vec<&str> = expansion.queries.iter().map(|q| q.query.as_str()).collect();
        assert!((3..=8).contains(&queries.len()));
        // “图像处理”必须真正出现在检索式中，不能被 FPGA 的 english[1] 遮蔽。
        assert!(
            queries.iter().any(|q| q.contains("image processing")),
            "缺少 image processing 查询：{queries:?}"
        );
        // 至少有一组交集精准查询同时包含 FPGA 与 image processing。
        assert!(
            queries
                .iter()
                .any(|q| q.contains("FPGA") && q.contains("image processing")),
            "缺少组合精准查询：{queries:?}"
        );
        // 易歧义缩写 RTL 不得脱离 FPGA 锚点裸搜（防止召回 rtlcss 等 Web 排版项目）。
        for q in &queries {
            if q.to_uppercase().contains("RTL") {
                assert!(
                    q.to_uppercase().contains("FPGA"),
                    "歧义缩写 RTL 必须与核心锚点组合出现：{q}"
                );
            }
        }
    }
}

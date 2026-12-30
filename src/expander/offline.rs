use std::{
    collections::HashSet,
    sync::{Arc, OnceLock},
};

use async_trait::async_trait;
use regex::Regex;

use super::{
    finalize_queries,
    lexicon::{fold_width, Lexicon},
    planner, push_unique, QueryDraft, QueryExpander,
};
use crate::{Dictionary, Expansion, QueryIntent, SearchError, SearchRequest, TargetKind, TermRule};

static DEFAULT_DICTIONARY: OnceLock<Arc<Lexicon>> = OnceLock::new();

/// 基于内置及用户词典的确定性扩展器，不需要网络。
#[derive(Debug, Clone)]
pub struct OfflineExpander {
    lexicon: Arc<Lexicon>,
}

impl Default for OfflineExpander {
    fn default() -> Self {
        Self::new(Dictionary::default())
    }
}

impl OfflineExpander {
    pub fn new(custom_dictionary: Dictionary) -> Self {
        let lexicon = if custom_dictionary.terms.is_empty() {
            DEFAULT_DICTIONARY
                .get_or_init(|| Arc::new(Lexicon::new(Dictionary::default())))
                .clone()
        } else {
            Arc::new(Lexicon::new(custom_dictionary))
        };
        Self { lexicon }
    }

    fn extract_intent(&self, request: &SearchRequest, rules: &[&TermRule]) -> QueryIntent {
        let mut intent = QueryIntent {
            original_query: request.query.clone(),
            ..QueryIntent::default()
        };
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
            if let Some(domain) = &rule.domain {
                push_unique(&mut intent.domains, domain);
            }
            if let Some(platform @ ("Windows" | "Linux" | "macOS" | "Android" | "iOS")) =
                rule.english.first().map(String::as_str)
            {
                push_unique(&mut intent.platforms, platform);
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
        let pcb = has("PCB")
            || has("schematic")
            || has("PCB layout")
            || has("carrier board")
            || has("development board")
            || has("system on module");
        let fpga = has("FPGA");
        let layout = trigger_matches(&request.query, "layout");
        let accelerator = trigger_matches(&request.query, "accelerator");
        if request.board_pairs
            || (intent.target_kind == TargetKind::General
                && (card
                    || pcb
                    || (fpga
                        && (accelerator
                            || trigger_matches(&request.query, "board")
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
        }
        intent
    }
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
        if rule.domain.is_some() && !planner::is_modifier(rule) {
            if let Some(term) = rule.english.first() {
                if !matches!(
                    term.as_str(),
                    "PCB" | "PCI Express" | "EDA" | "open hardware" | "reference design"
                ) {
                    push_unique(&mut anchors, term);
                }
            }
        }
    }
    // 保留型号，长需求轮换其他接口与系列名，避免第四个硬件条件起被永久丢弃。
    let extra = anchors.split_off(anchors.len().min(3));
    let mut tools = ["KiCad", "Altium", "EasyEDA", "EAGLE"]
        .into_iter()
        .filter(|s| has(s));
    let eda = match (tools.next(), tools.next()) {
        (Some(tool), None) => Some(tool),
        _ => None,
    };
    let mut drafts = Vec::new();
    let mut add = |words: &[&str], scope: &str, strategy: &str| {
        let mut terms = anchors.clone();
        if !extra.is_empty() && drafts.len() % 2 == 1 {
            let offset = (drafts.len() - 1) % extra.len();
            terms.retain(|s| s.chars().any(|c| c.is_ascii_digit()));
            if terms.is_empty() {
                terms.push(anchors[0].clone());
            }
            for term in extra.iter().cycle().skip(offset).take(extra.len().min(2)) {
                push_unique(&mut terms, term);
            }
        }
        if let Some(tool) = eda {
            push_unique(&mut terms, tool);
        }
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
        let (rules, rest) = self.lexicon.extract(&request.query);
        let mut intent = self.extract_intent(request, &rules);
        let residual = residual_query(rest);
        planner::collect_concepts(&mut intent, &rules, residual.as_deref());
        let drafts = if intent.target_kind == TargetKind::Board {
            board_queries(&intent, &rules, residual.as_deref())
        } else {
            planner::drafts(&intent, request.topic.is_none())
        };
        let queries = finalize_queries(request, &intent, drafts);
        let mut warnings = Vec::new();
        if intent
            .concepts
            .iter()
            .any(|c| !c.term.is_ascii() && c.variants.is_empty())
        {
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

    fn follow_up(
        &self,
        request: &SearchRequest,
        expansion: &Expansion,
        top: &[&crate::Repository],
    ) -> Option<crate::ExpandedQuery> {
        planner::follow_up(request, expansion, top)
    }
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

fn residual_query(mut residual: String) -> Option<String> {
    for filler in [
        "请帮我",
        "我想找",
        "想找",
        "帮忙找",
        "适用于",
        "适合",
        "能不能",
        "希望",
        "用来",
        "支持",
        "可以",
        "实现",
        "最好",
        "以及",
        "同时",
        "我还想搜",
        "我想搜",
        "我想艘",
        "两个一起都要",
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
        "开源",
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
    let mut separated = String::new();
    let mut previous = ' ';
    for c in residual.chars() {
        // 未登录的料号常与中文连写，保留内部的点号、加号、连字符。
        if c.is_ascii() != previous.is_ascii() {
            separated.push(' ');
        }
        if c.is_alphanumeric() || matches!(c, '.' | '+' | '#' | '-' | '_') {
            separated.push(c);
        } else {
            separated.push(' ');
        }
        previous = c;
    }
    let residual = separated.split_whitespace().collect::<Vec<_>>().join(" ");
    let residual = residual.trim();
    if residual.chars().count() >= 2 {
        Some(residual.chars().take(80).collect())
    } else {
        None
    }
}

#[cfg(test)]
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
pub(super) fn trigger_matches(text: &str, trigger: &str) -> bool {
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
    static TOKEN: OnceLock<Regex> = OnceLock::new();
    let token_regex = TOKEN.get_or_init(|| Regex::new(r"[A-Za-z][A-Za-z0-9_+#.-]*").unwrap());
    let query = fold_width(query);
    let mut seen = HashSet::new();
    let mut languages = Vec::new();
    let mut prev = "";
    for capture in token_regex.find_iter(&query) {
        let token = capture.as_str().trim_end_matches('.');
        let previous = prev;
        prev = token;
        let language = match token.to_ascii_lowercase().as_str() {
            "rust" => Some("Rust"),
            "python" | "python3" => Some("Python"),
            "go" | "golang" => Some("Go"),
            "c++" | "cpp" => Some("C++"),
            "c#" | "csharp" => Some("C#"),
            "c" if !matches!(
                previous.to_ascii_lowercase().as_str(),
                "usb" | "type" | "objective"
            ) =>
            {
                Some("C")
            }
            "java" => Some("Java"),
            "javascript" | "js" => Some("JavaScript"),
            "typescript" | "ts" => Some("TypeScript"),
            "kotlin" => Some("Kotlin"),
            "swift" => Some("Swift"),
            "zig" => Some("Zig"),
            "dart" => Some("Dart"),
            "scala" => Some("Scala"),
            "ruby" => Some("Ruby"),
            "php" => Some("PHP"),
            "lua" => Some("Lua"),
            "elixir" => Some("Elixir"),
            "julia" => Some("Julia"),
            "haskell" => Some("Haskell"),
            "matlab" => Some("MATLAB"),
            "powershell" => Some("PowerShell"),
            "systemverilog" | "system-verilog" => Some("SystemVerilog"),
            "verilog" if previous.eq_ignore_ascii_case("system") => Some("SystemVerilog"),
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

pub(super) fn quote_term(term: &str) -> String {
    let escaped = term.replace('"', "");
    if escaped.split_whitespace().count() > 1 {
        format!("\"{escaped}\"")
    } else {
        escaped
    }
}

pub(super) fn sanitize_topic(topic: &str) -> String {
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
    async fn natural_language_and_product_identifiers_survive_small_budgets() {
        let expander = OfflineExpander::default();
        for (text, terms) in [
            (
                "我需要一个可以自托管的照片管理和人脸聚类工具",
                &["photo management", "face clustering", "self hosted"][..],
            ),
            (
                "想找适用于ESP32-S3的电子墨水屏天气站",
                &["ESP32-S3", "e-paper", "weather station"],
            ),
            (
                "K8s 日志分析 可观测性",
                &["Kubernetes", "log analysis", "observability"],
            ),
            (
                "本地部署大模型知识库问答 PDF OCR",
                &[
                    "large language model",
                    "RAG",
                    "PDF",
                    "OCR",
                    "local deployment",
                ],
            ),
            (
                "语音转文字 自动字幕 离线",
                &["speech recognition", "automatic subtitles", "offline"],
            ),
            (
                "Windows 下能批量重命名和文件去重的工具",
                &["batch rename", "duplicate files", "Windows"],
            ),
            (
                "STM32F407 USB Type C PCB 原理图",
                &["STM32F407", "USB-C", "PCB", "schematic"],
            ),
            (
                "RAG 多路召回 语义检索 重排序",
                &[
                    "RAG",
                    "multi query retrieval",
                    "semantic search",
                    "reranking",
                ],
            ),
            (
                "Ｒｕｓｔ 写的跨平台剪贴板历史管理器",
                &["clipboard manager", "cross-platform"],
            ),
            (
                "跨平台 支持 WebDAV 的双向同步笔记",
                &[
                    "WebDAV",
                    "bidirectional sync",
                    "note taking",
                    "cross-platform",
                ],
            ),
            ("请推荐 PDF 阅读器", &["PDF viewer"]),
        ] {
            let mut req = SearchRequest::new(text);
            req.max_queries = 3;
            let out = expander.expand(&req).await.unwrap();
            assert_eq!(
                out.intent
                    .concepts
                    .iter()
                    .map(|c| c.term.as_str())
                    .collect::<Vec<_>>(),
                terms,
                "{text}"
            );
            assert_eq!(out.queries.len(), 3);
            assert!(out.warnings.is_empty(), "{text}");
            for term in terms {
                assert!(
                    out.queries.iter().any(|q| q.query.contains(term)),
                    "{text}: {term}"
                );
            }
            if text.contains("Ｒｕｓｔ") {
                assert!(out
                    .queries
                    .iter()
                    .all(|q| q.query.contains("language:Rust")));
            } else {
                assert!(out.intent.languages.is_empty(), "{text}");
            }
        }
    }

    #[tokio::test]
    async fn mixed_board_query_rotates_interfaces_without_losing_part_or_tool() {
        let result = OfflineExpander::default()
            .expand(&SearchRequest::new(
                "基于FPGA的 DDR3 PCIe Artix-7 XC7A100T KiCad 电路图和 PCB",
            ))
            .await
            .unwrap();
        assert!(result
            .queries
            .iter()
            .all(|q| q.query.contains("XC7A100T") && q.query.contains("KiCad")));
        for term in ["FPGA", "DDR3", "Artix-7", "PCIe"] {
            assert!(result.queries.iter().any(|q| q.query.contains(term)));
        }
    }

    #[tokio::test]
    async fn custom_terms_win_and_explicit_topic_cannot_erase_the_core() {
        let expander = OfflineExpander::new(Dictionary {
            terms: vec![TermRule {
                triggers: vec!["照片管理".into()],
                english: vec!["private albums".into()],
                topics: vec!["other".into()],
                ..TermRule::default()
            }],
        });
        let mut req = SearchRequest::new("照片管理");
        req.topic = Some("gallery".into());
        req.include_forks = true;
        let out = expander.expand(&req).await.unwrap();
        assert_eq!(out.intent.concepts[0].term, "private albums");
        assert!(out
            .queries
            .iter()
            .all(|q| q.query.matches("topic:").count() == 1
                && q.query.contains("topic:gallery")
                && q.query.contains("fork:true")));
        assert!(out
            .queries
            .iter()
            .any(|q| q.query.starts_with("private albums in:")));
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

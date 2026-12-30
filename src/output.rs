use comfy_table::{presets::UTF8_FULL, ContentArrangement, Table};
use serde::Serialize;
use terminal_size::{terminal_size, Width};

use crate::{SearchError, SearchResponse};

pub fn to_json<T: Serialize>(value: &T) -> Result<String, SearchError> {
    serde_json::to_string_pretty(value)
        .map_err(|error| SearchError::Serialization(error.to_string()))
}

/// 生成适合人类阅读的表格；JSON 模式不会调用此函数。
pub fn render_table(response: &SearchResponse) -> String {
    if response.repositories.is_empty() {
        return format!(
            "未找到符合全部条件的仓库（成功执行了 {} 组扩展查询）。",
            response.generated_queries.len()
        );
    }
    let terminal_width = terminal_size()
        .map(|(Width(width), _)| width.clamp(120, 200))
        .unwrap_or(160);
    let mut table = Table::new();
    table
        .load_preset(UTF8_FULL)
        .set_content_arrangement(ContentArrangement::Dynamic)
        .set_width(terminal_width);
    table.set_header(vec![
        "仓库",
        "GitHub 地址",
        "描述",
        "Stars",
        "语言",
        "最近更新",
        "License",
        "匹配理由",
    ]);
    for result in &response.repositories {
        let repository = &result.repository;
        let last_update = repository
            .pushed_at
            .as_ref()
            .unwrap_or(&repository.updated_at)
            .format("%Y-%m-%d")
            .to_string();
        table.add_row(vec![
            repository.full_name.clone(),
            repository.html_url.clone(),
            compact(repository.description.as_deref().unwrap_or("—"), 100),
            repository.stars.to_string(),
            repository
                .language
                .clone()
                .unwrap_or_else(|| "—".to_owned()),
            last_update,
            repository.license.clone().unwrap_or_else(|| "—".to_owned()),
            compact(&result.match_reasons.join("；"), 140),
        ]);
    }
    let mut output = format!(
        "返回 {} 个仓库；去重并过滤后共有 {} 个候选。\n{}",
        response.returned_count, response.total_candidates, table
    );
    for result in &response.repositories {
        for pair in &result.board_pairs {
            output.push_str(&format!(
                "\n{} · {}\n原理图  {}\nPCB     {}\n",
                result.repository.full_name, pair.format, pair.schematic_url, pair.pcb_url
            ));
        }
    }
    output
}

fn compact(value: &str, maximum: usize) -> String {
    let single_line = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.chars().count() <= maximum {
        single_line
    } else {
        format!(
            "{}…",
            single_line
                .chars()
                .take(maximum.saturating_sub(1))
                .collect::<String>()
        )
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use crate::{QueryIntent, Repository, RepositoryResult, ScoreBreakdown, SCHEMA_VERSION};

    use super::*;

    #[test]
    fn json_has_stable_schema_and_repository_fields() {
        let now = Utc::now();
        let response = SearchResponse {
            schema_version: SCHEMA_VERSION.to_owned(),
            original_query: "串口工具".to_owned(),
            intent: QueryIntent {
                original_query: "串口工具".to_owned(),
                ..QueryIntent::default()
            },
            generated_queries: vec![],
            repositories: vec![RepositoryResult {
                repository: Repository {
                    id: 42,
                    full_name: "acme/serial".to_owned(),
                    html_url: "https://github.com/acme/serial".to_owned(),
                    description: Some("serial monitor".to_owned()),
                    stars: 10,
                    forks: 2,
                    language: Some("Rust".to_owned()),
                    updated_at: now,
                    pushed_at: Some(now),
                    archived: false,
                    fork: false,
                    license: Some("MIT".to_owned()),
                    topics: vec!["serial".to_owned()],
                },
                score: 12.5,
                score_breakdown: ScoreBreakdown {
                    total: 12.5,
                    ..ScoreBreakdown::default()
                },
                matched_queries: vec!["serial in:name".to_owned()],
                readme_evidence: false,
                board_pairs: vec![],
                match_reasons: vec!["名称命中关键词：serial".to_owned()],
            }],
            returned_count: 1,
            total_candidates: 1,
            partial: false,
            warnings: vec![],
            failures: vec![],
        };
        let value: serde_json::Value =
            serde_json::from_str(&to_json(&response).expect("JSON")).expect("valid JSON");
        assert_eq!(value["schema_version"], SCHEMA_VERSION);
        assert_eq!(value["repositories"][0]["full_name"], "acme/serial");
        assert_eq!(value["repositories"][0]["stars"], 10);
        assert!(value["repositories"][0]["score_breakdown"].is_object());
    }
}

use std::{
    env,
    sync::Mutex,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};

use super::{finalize_queries, push_unique, AiPayload, OfflineExpander, QueryDraft, QueryExpander};
use crate::{AiConfig, Expansion, QueryIntent, SearchError, SearchRequest};

/// 可选的 OpenAI 兼容扩展器。任何配置或调用失败都会回退到离线结果。
pub struct AiExpander {
    offline: OfflineExpander,
    config: AiConfig,
    client: Client,
    last_failure: Mutex<Option<Instant>>,
    cooldown_seconds: u64,
}

impl AiExpander {
    pub fn new(offline: OfflineExpander, config: AiConfig) -> Result<Self, SearchError> {
        Self::with_cooldown(offline, config, 300)
    }

    pub fn with_cooldown(
        offline: OfflineExpander,
        config: AiConfig,
        cooldown_seconds: u64,
    ) -> Result<Self, SearchError> {
        let client = Client::builder()
            .timeout(Duration::from_secs(config.timeout_seconds))
            .user_agent(concat!("gh-scout/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| SearchError::Config(format!("无法创建 AI HTTP 客户端：{error}")))?;
        Ok(Self {
            offline,
            config,
            client,
            last_failure: Mutex::new(None),
            cooldown_seconds,
        })
    }

    fn chat_completions_url(&self) -> String {
        let base = self.config.base_url.trim_end_matches('/');
        if base.ends_with("/chat/completions") {
            base.to_owned()
        } else {
            format!("{base}/chat/completions")
        }
    }

    async fn fetch_ai_payload(
        &self,
        original_query: &str,
        intent: &QueryIntent,
        api_key: &str,
    ) -> Result<AiPayload, String> {
        let system_prompt = r#"你是 GitHub 技术搜索查询规划器。保留用户核心意图，把中文或混合需求翻译为准确的英文技术术语。
只返回一个 JSON 对象，不要 Markdown：{"translations":["..."],"domains":["..."],"features":["..."],"queries":["..."]}。
queries 给出 3 到 6 个有策略差异的 GitHub 仓库搜索语句，可使用 in:name,description,readme 和 topic:。
板卡需求应保留器件和接口，组合检索 schematic、PCB layout、KiCad 等设计资料及中文原理图，避免只搜驱动或 HDL。
不要生成 language:、stars:、pushed:、archived: 或 fork: 条件，调用方会统一添加；不要虚构版本、仓库名或过滤约束。"#;
        let user_prompt = serde_json::json!({
            "original_query": original_query,
            "offline_intent": {
                "domains": intent.domains,
                "features": intent.features,
                "languages": intent.languages,
                "platforms": intent.platforms,
                "english_terms": intent.english_terms,
            }
        });
        let request = ChatRequest {
            model: &self.config.model,
            messages: vec![
                ChatMessage {
                    role: "system",
                    content: system_prompt.to_owned(),
                },
                ChatMessage {
                    role: "user",
                    content: user_prompt.to_string(),
                },
            ],
            temperature: 0.2,
        };
        let response = self
            .client
            .post(self.chat_completions_url())
            .bearer_auth(api_key)
            .json(&request)
            .send()
            .await
            .map_err(|error| network_reason(&error).to_owned())?;
        if !response.status().is_success() {
            return Err(format!("AI 服务返回 HTTP {}", response.status().as_u16()));
        }
        let response = response
            .json::<ChatResponse>()
            .await
            .map_err(|_| "AI 服务响应不是有效的接口 JSON".to_owned())?;
        let content = response
            .choices
            .into_iter()
            .next()
            .map(|choice| choice.message.content)
            .ok_or_else(|| "AI 服务未返回候选内容".to_owned())?;
        parse_payload(&content).ok_or_else(|| "AI 返回内容不是约定的查询扩展 JSON".to_owned())
    }
}

#[async_trait]
impl QueryExpander for AiExpander {
    fn follow_up(
        &self,
        request: &SearchRequest,
        expansion: &Expansion,
        top: &[&crate::Repository],
    ) -> Option<crate::ExpandedQuery> {
        self.offline.follow_up(request, expansion, top)
    }

    async fn expand(&self, request: &SearchRequest) -> Result<Expansion, SearchError> {
        let mut expansion = self.offline.expand(request).await?;
        if !self.config.enabled {
            return Ok(expansion);
        }
        let api_key = match env::var(&self.config.api_key_env) {
            Ok(value) if !value.trim().is_empty() => value,
            _ => {
                expansion.warnings.push(format!(
                    "未配置 {}，AI 扩展已自动回退到离线模式",
                    self.config.api_key_env
                ));
                return Ok(expansion);
            }
        };

        if self.cooldown_seconds > 0 {
            if let Ok(last_failure) = self.last_failure.lock() {
                if let Some(at) = *last_failure {
                    if at.elapsed().as_secs() < self.cooldown_seconds {
                        expansion.warnings.push(format!(
                            "AI 服务此前请求失败，处于 {} 秒冷却期内，本次直接使用离线扩展以避免反复超时",
                            self.cooldown_seconds
                        ));
                        return Ok(expansion);
                    }
                }
            }
        }

        match self
            .fetch_ai_payload(&request.query, &expansion.intent, api_key.trim())
            .await
        {
            Ok(payload) => {
                if let Ok(mut last_failure) = self.last_failure.lock() {
                    *last_failure = None;
                }
                for term in payload.translations {
                    push_unique(&mut expansion.intent.english_terms, term);
                }
                for domain in payload.domains {
                    push_unique(&mut expansion.intent.domains, domain);
                }
                for feature in payload.features {
                    push_unique(&mut expansion.intent.features, feature);
                }
                let ai_drafts = payload
                    .queries
                    .into_iter()
                    .filter(|query| {
                        !query.trim().is_empty()
                            && !query.contains(['\n', '\r'])
                            && query.chars().count() <= 220
                    })
                    .map(|query| {
                        QueryDraft::new(
                            query,
                            "AI 语义扩展",
                            expansion.intent.english_terms.clone(),
                        )
                    })
                    .collect::<Vec<_>>();
                let mut offline = expansion.queries.iter().map(|query| {
                    QueryDraft::new(
                        query.query.clone(),
                        query.strategy.clone(),
                        query.terms.clone(),
                    )
                });
                // 先保留精确交集，再交替插入 AI 和离线查询，避免一种来源独占预算。
                let mut drafts = Vec::new();
                let reserved = if expansion.intent.target_kind == crate::TargetKind::Board {
                    3
                } else {
                    1
                };
                drafts.extend(offline.by_ref().take(reserved));
                for draft in ai_drafts {
                    drafts.push(draft);
                    drafts.extend(offline.next());
                }
                drafts.extend(offline);
                expansion.queries = finalize_queries(request, &expansion.intent, drafts);
                expansion
                    .warnings
                    .push("已使用 AI 扩展，并保留离线查询作为补充".to_owned());
            }
            Err(reason) => {
                if let Ok(mut last_failure) = self.last_failure.lock() {
                    *last_failure = Some(Instant::now());
                }
                expansion.warnings.push(format!(
                    "{reason}，AI 扩展已自动回退到离线模式（{} 秒内不再重试 AI）",
                    self.cooldown_seconds
                ));
            }
        }
        Ok(expansion)
    }
}

fn parse_payload(content: &str) -> Option<AiPayload> {
    if let Ok(payload) = serde_json::from_str::<AiPayload>(content.trim()) {
        return Some(payload);
    }
    let stripped = content
        .trim()
        .strip_prefix("```json")
        .or_else(|| content.trim().strip_prefix("```"))?
        .strip_suffix("```")?
        .trim();
    serde_json::from_str(stripped).ok()
}

fn network_reason(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        "AI 服务请求超时"
    } else if error.is_connect() {
        "无法连接 AI 服务"
    } else {
        "AI 服务网络请求失败"
    }
}

#[derive(Debug, Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: Vec<ChatMessage<'a>>,
    temperature: f32,
}

#[derive(Debug, Serialize)]
struct ChatMessage<'a> {
    role: &'a str,
    content: String,
}

#[derive(Debug, Deserialize)]
struct ChatResponse {
    choices: Vec<ChatChoice>,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
    message: ChatResponseMessage,
}

#[derive(Debug, Deserialize)]
struct ChatResponseMessage {
    content: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Dictionary;

    #[test]
    fn parses_plain_and_fenced_ai_json() {
        let plain =
            r#"{"translations":["logic analyzer"],"queries":["\"logic analyzer\" in:name"]}"#;
        assert_eq!(parse_payload(plain).expect("plain").translations.len(), 1);
        let fenced = format!("```json\n{plain}\n```");
        assert_eq!(parse_payload(&fenced).expect("fenced").queries.len(), 1);
    }

    #[tokio::test]
    async fn missing_ai_key_falls_back_without_network() {
        let config = AiConfig {
            enabled: true,
            api_key_env: "GH_SCOUT_TEST_KEY_THAT_DOES_NOT_EXIST_9F31".to_owned(),
            ..AiConfig::default()
        };
        let expander = AiExpander::new(OfflineExpander::new(Dictionary::default()), config)
            .expect("AI expander");
        let expansion = expander
            .expand(&SearchRequest::new("Rust 串口调试工具"))
            .await
            .expect("offline fallback");
        assert!(!expansion.queries.is_empty());
        assert!(expansion
            .warnings
            .iter()
            .any(|warning| warning.contains("回退到离线模式")));
    }
}

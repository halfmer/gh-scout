use std::{path::PathBuf, process::ExitCode};

use clap::{error::ErrorKind, Parser};
use gh_scout::{
    gui, mcp, output, AppConfig, ErrorResponse, GhScoutService, SearchError, ServiceSearchInput,
};

const DEFAULT_GUI_PORT: u16 = 3789;

#[derive(Debug, Parser)]
#[command(
    name = "gh-scout",
    version,
    about = "用自然语言寻找高质量、真正相关的 GitHub 开源方案（支持 GUI、周榜、MCP stdio）",
    long_about = "gh-scout 将中文、英文或混合需求扩展为多组互补 GitHub 查询，合并去重后按相关性、跨查询命中、社区指标、维护状态与目标类型精准排序。\n除命令行外，还支持 --gui 本地可视化界面与 --mcp-stdio AI 工具接入，三者共享防限流护栏。",
    after_long_help = "退出码：0 成功；1 输出/序列化错误；2 参数或配置错误；3 网络错误（含超时）；4 GitHub 限流；5 认证错误；6 GitHub API/Provider 错误。\nJSON 模式：stdout 仅输出 JSON，提示、警告和诊断写入 stderr。\nMCP stdio 模式：stdout 仅输出 JSON-RPC 2.0 协议帧，所有诊断写入 stderr。"
)]
struct Cli {
    /// 中文、英文或中英混合的自然语言需求（使用 --gui 或 --mcp-stdio 时可省略）
    #[arg(value_name = "需求")]
    query: Option<String>,

    /// 最多返回的仓库数量（1-100）
    #[arg(long, default_value = "10", value_parser = parse_limit)]
    limit: usize,

    /// 限定 GitHub 主要编程语言，例如 rust、python、C++
    #[arg(long, value_name = "语言")]
    language: Option<String>,

    /// 最低 Star 数
    #[arg(long, value_name = "数量")]
    min_stars: Option<u64>,

    /// 仅保留此日期之后仍有提交的仓库（YYYY-MM-DD）
    #[arg(long, value_name = "日期")]
    pushed_after: Option<String>,

    /// 要求仓库包含指定 Topic
    #[arg(long, value_name = "主题")]
    topic: Option<String>,

    /// 包含 Fork 仓库（默认排除）
    #[arg(long)]
    include_forks: bool,

    /// 包含已归档仓库（默认排除）
    #[arg(long)]
    include_archived: bool,

    /// stdout 输出稳定 JSON，诊断信息写入 stderr
    #[arg(long)]
    json: bool,

    /// 在 stderr 显示扩展模式和完整查询语句
    #[arg(long)]
    verbose: bool,

    /// YAML、TOML 或 JSON 配置文件
    #[arg(long, value_name = "配置文件")]
    config: Option<PathBuf>,

    /// 禁用 AI 扩展，强制使用离线词典
    #[arg(long)]
    no_ai: bool,

    /// 强制按自然语言中推断的编程语言硬过滤（显式 --language 始终硬过滤）
    #[arg(long, conflicts_with = "no_strict_language")]
    strict_language: bool,

    /// 自然语言中推断的编程语言只参与排序加权，不做硬过滤（可用于跨语言实现参考）
    #[arg(long)]
    no_strict_language: bool,

    /// 扩展查询组数（3-8，默认读取配置 6；防限流建议 3-4）
    #[arg(long, value_name = "组数", value_parser = parse_max_queries)]
    max_queries: Option<usize>,

    /// 开启 README 正文精排：对初排前几个候选读取真实 README 做核心术语证据加分（走 GitHub Core 配额，不占 Search 配额；默认关闭）
    #[arg(long)]
    deep_readme: bool,

    /// 逐个核对 GitHub 文件树，只返回同目录有原理图和 PCB 源文件的仓库（消耗 Core 配额）
    #[arg(long)]
    board_pairs: bool,

    /// README 精排考察的初排候选数（1-8，默认 3；单独指定本参数也会自动开启 README 精排）
    #[arg(long, value_name = "数量", value_parser = clap::builder::RangedI64ValueParser::<usize>::new().range(1..=8))]
    readme_top: Option<usize>,

    /// 启动本地可视化 Web 界面（仅绑定 127.0.0.1）并打开浏览器
    #[arg(long, conflicts_with = "mcp_stdio")]
    gui: bool,

    /// GUI 监听端口（默认 3789；传 0 自动分配空闲端口）
    #[arg(long, value_name = "端口", requires = "gui")]
    gui_port: Option<u16>,

    /// 启动 GUI 时不自动打开系统浏览器
    #[arg(long, requires = "gui")]
    no_open: bool,

    /// 以 MCP stdio 服务运行（stdout 严格只输出 JSON-RPC 协议消息）
    #[arg(long)]
    mcp_stdio: bool,
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let json_requested = args.iter().any(|argument| argument == "--json");
    let mcp_requested = args.iter().any(|argument| argument == "--mcp-stdio");

    let cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(error) => {
            if matches!(
                error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) {
                let _ = error.print();
                return ExitCode::SUCCESS;
            }
            // MCP stdio 下 stdout 是协议通道，参数错误也不能往 stdout 写非协议内容。
            if json_requested && !mcp_requested {
                let search_error = SearchError::InvalidInput(error.to_string());
                if let Ok(json) = output::to_json(&ErrorResponse::from_error(&search_error)) {
                    println!("{json}");
                }
            }
            let _ = error.print();
            return ExitCode::from(2);
        }
    };

    if cli.mcp_stdio {
        return match run_mcp(cli).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                // 诊断只写 stderr，绝不污染 stdout 的 JSON-RPC 流。
                eprintln!("MCP stdio 服务错误：{error}");
                ExitCode::from(error.exit_code())
            }
        };
    }

    if cli.gui {
        let json = cli.json;
        return match run_gui(cli).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => report_error(error, json),
        };
    }

    let json = cli.json;
    match run_search(cli).await {
        Ok((response, warnings, verbose_lines)) => {
            for line in verbose_lines {
                eprintln!("{line}");
            }
            for warning in warnings {
                eprintln!("提示：{warning}");
            }
            if json {
                match output::to_json(&response) {
                    Ok(json) => println!("{json}"),
                    Err(error) => return report_error(error, true),
                }
            } else {
                println!("{}", output::render_table(&response));
            }
            ExitCode::SUCCESS
        }
        Err(error) => report_error(error, json),
    }
}

async fn run_mcp(cli: Cli) -> Result<(), SearchError> {
    let mut config = AppConfig::load(cli.config.as_deref())?;
    if cli.no_ai {
        config.ai.enabled = false;
    }
    let service = GhScoutService::from_config(config, cli.no_ai)?;
    eprintln!("gh-scout MCP stdio 已就绪（stdout 仅输出协议消息，日志走 stderr）");
    mcp::run_stdio(service).await
}

async fn run_gui(cli: Cli) -> Result<(), SearchError> {
    let mut config = AppConfig::load(cli.config.as_deref())?;
    if cli.no_ai {
        config.ai.enabled = false;
    }
    let service = GhScoutService::from_config(config, cli.no_ai)?;
    let port = cli.gui_port.unwrap_or(DEFAULT_GUI_PORT);
    let listener = gui::bind_loopback(port).await?;
    let actual_port = listener
        .local_addr()
        .map_err(|error| SearchError::Network(format!("获取本地监听端口失败：{error}")))?
        .port();
    let url = format!("http://127.0.0.1:{actual_port}/");
    eprintln!("gh-scout 可视化界面已启动：{url}");
    eprintln!("提示：仅本机可访问；关闭方式：点击页面右上角“退出服务”或在终端按 Ctrl+C。");
    if !cli.no_open {
        gui::open_in_browser(&url);
    }

    gui::serve(listener, service).await
}

async fn run_search(
    cli: Cli,
) -> Result<(gh_scout::SearchResponse, Vec<String>, Vec<String>), SearchError> {
    let query = cli
        .query
        .filter(|q| !q.trim().is_empty())
        .ok_or_else(|| {
            SearchError::InvalidInput(
                "请提供非空搜索需求（如 gh-scout \"Rust 串口调试工具\"），或使用 --gui / --mcp-stdio 模式"
                    .to_owned(),
            )
        })?;

    let mut config = AppConfig::load(cli.config.as_deref())?;
    if cli.no_ai {
        config.ai.enabled = false;
    }
    let default_max_queries = config.search.max_queries;
    let service = GhScoutService::from_config(config.clone(), cli.no_ai)?;

    let input = ServiceSearchInput {
        query,
        limit: cli.limit,
        language: cli.language,
        min_stars: cli.min_stars,
        pushed_after: cli.pushed_after,
        topic: cli.topic,
        include_forks: cli.include_forks,
        include_archived: cli.include_archived,
        max_queries: Some(cli.max_queries.unwrap_or(default_max_queries)),
        per_query_limit: config.search.per_query_limit,
        strict_language: if cli.no_strict_language {
            Some(false)
        } else if cli.strict_language {
            Some(true)
        } else {
            None
        },
        request_budget: Some(config.guard.max_requests_per_search),
        deep_readme: cli.deep_readme || cli.readme_top.is_some(),
        readme_top_n: cli.readme_top,
        board_pairs: cli.board_pairs,
    };

    let response = service.search(input).await?;
    let mut verbose_lines = Vec::new();
    if cli.verbose {
        verbose_lines.push(format!(
            "查询扩展模式：{}",
            if config.ai.enabled {
                "AI（失败自动回退离线）"
            } else {
                "离线词典"
            }
        ));
        for query in &response.generated_queries {
            verbose_lines.push(format!("{} [{}] {}", query.id, query.strategy, query.query));
        }
    }
    let warnings = response.warnings.clone();
    Ok((response, warnings, verbose_lines))
}

fn report_error(error: SearchError, json: bool) -> ExitCode {
    let exit_code = error.exit_code();
    eprintln!("错误：{error}");
    if json {
        match output::to_json(&ErrorResponse::from_error(&error)) {
            Ok(output) => println!("{output}"),
            Err(serialization_error) => eprintln!("错误：{serialization_error}"),
        }
    }
    ExitCode::from(exit_code)
}

fn parse_limit(value: &str) -> Result<usize, String> {
    let limit = value
        .parse::<usize>()
        .map_err(|_| "limit 必须是整数".to_owned())?;
    if (1..=100).contains(&limit) {
        Ok(limit)
    } else {
        Err("limit 必须在 1 到 100 之间".to_owned())
    }
}

fn parse_max_queries(value: &str) -> Result<usize, String> {
    let count = value
        .parse::<usize>()
        .map_err(|_| "max-queries 必须是整数".to_owned())?;
    if (3..=8).contains(&count) {
        Ok(count)
    } else {
        Err("max-queries 必须在 3 到 8 之间".to_owned())
    }
}

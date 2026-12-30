"use strict";

const $ = (id) => document.getElementById(id);

const VIEW_META = {
  search: ["智能搜索", "识别技术概念 → 中英文组合检索 → 融合排名与匹配证据"],
  weekly: ["每周开源精选", "统计卡片 · 语言/Star/Topic 分布图表 · Markdown 周报导出"],
  manual: ["使用手册与防限流", "快速上手、工作原理、限流机制、手动调参建议与 FAQ"],
  mcp: ["MCP 与 AI 限制", "把搜索能力安全交给 AI：配额护栏、stdout 纯净、防注入与 Token 安全"],
  settings: ["参数与运行状态", "实时调整防限流阈值、查看熔断与缓存统计、手动解除冷却"],
};

const GUARD_DEFAULTS = {
  min_interval_ms: 1200,
  cache_ttl_seconds: 600,
  max_requests_per_search: 12,
  rate_limit_cooldown_seconds: 120,
  ai_cooldown_seconds: 300,
  mcp_max_limit: 20,
  mcp_max_queries: 4,
  mcp_min_interval_ms: 4000,
  disk_cache_max_entries: 200,
};

const state = {
  status: null,
  formDirty: false,
  lastSearch: null,
  layout: "cards",
  weekly: { mode: "new_this_week", category: "all", report: null, loaded: false },
  shuttingDown: false,
};

function esc(value) {
  return String(value == null ? "" : value)
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

function safeRepoUrl(url) {
  const u = String(url || "");
  return u.startsWith("https://github.com/") ? u : "#";
}

function formatNum(n) {
  const num = Number(n || 0);
  if (num >= 1000000) return (num / 1000000).toFixed(1) + "M";
  if (num >= 10000) return (num / 1000).toFixed(1) + "k";
  return num.toLocaleString("en-US");
}

function formatDate(iso) {
  if (!iso) return "-";
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return String(iso).slice(0, 10);
  return d.toISOString().slice(0, 10);
}

async function api(path, method = "GET", body = undefined) {
  const headers = {};
  if (method !== "GET") {
    headers["x-gh-scout"] = "1";
    headers["Content-Type"] = "application/json";
  }
  let resp;
  try {
    resp = await fetch(path, {
      method,
      headers,
      body: body === undefined ? undefined : JSON.stringify(body),
      cache: "no-store",
    });
  } catch (_e) {
    // fetch 自身抛出 TypeError（浏览器显示 Failed to fetch）说明请求根本没到达本地服务：
    // 常见原因是 gh-scout --gui 的命令行窗口被关闭、进程被结束或服务正在重启。
    throw {
      code: "local_service_unreachable",
      message:
        "无法连接本地 gh-scout 服务：服务可能已关闭或重启。请确认 gh-scout 的命令行窗口仍在运行；若已关闭，请重新双击 start-gui.cmd 启动服务，然后刷新本页面重试。",
    };
  }
  let data = null;
  try {
    data = await resp.json();
  } catch (_e) {
    throw { code: "bad_response", message: "服务端返回的不是合法 JSON（HTTP " + resp.status + "）" };
  }
  if (!resp.ok) {
    const err = (data && data.error) || {};
    throw {
      code: err.code || "http_" + resp.status,
      message: err.message || ("HTTP " + resp.status),
      reset_at: err.rate_limit_reset,
      httpStatus: resp.status,
    };
  }
  return data;
}

function toast(message, kind = "ok") {
  const el = document.createElement("div");
  el.className = "toast " + kind;
  el.textContent = message;
  $("toastContainer").appendChild(el);
  setTimeout(() => el.remove(), 3800);
}

async function copyText(text, okMsg = "已复制到剪贴板") {
  try {
    await navigator.clipboard.writeText(text);
    toast(okMsg, "ok");
  } catch (_e) {
    const ta = document.createElement("textarea");
    ta.value = text;
    document.body.appendChild(ta);
    ta.select();
    try {
      document.execCommand("copy");
      toast(okMsg, "ok");
    } catch (err) {
      toast("复制失败，请手动选中复制", "error");
    }
    ta.remove();
  }
}

function downloadFile(filename, content, mime) {
  const blob = new Blob([content], { type: mime });
  const url = URL.createObjectURL(blob);
  const a = document.createElement("a");
  a.href = url;
  a.download = filename;
  document.body.appendChild(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 1500);
}

/* ---------------- 视图切换与主题 ---------------- */
function switchView(name) {
  document.querySelectorAll(".nav-item").forEach((btn) => {
    btn.classList.toggle("active", btn.dataset.view === name);
  });
  document.querySelectorAll(".view").forEach((v) => {
    v.classList.toggle("active", v.id === "view-" + name);
  });
  const meta = VIEW_META[name] || VIEW_META.search;
  $("pageTitle").textContent = meta[0];
  $("pageSubtitle").textContent = meta[1];
  $("sidebar").classList.remove("open");
  if (name === "weekly" && !state.weekly.loaded) {
    loadWeekly(false);
  }
}

function initTheme() {
  const saved = localStorage.getItem("gh_scout_theme");
  const theme = saved === "light" ? "light" : "dark";
  document.documentElement.setAttribute("data-theme", theme);
  $("themeToggle").textContent = theme === "dark" ? "🌙" : "☀";
}

function toggleTheme() {
  const cur = document.documentElement.getAttribute("data-theme");
  const next = cur === "dark" ? "light" : "dark";
  document.documentElement.setAttribute("data-theme", next);
  localStorage.setItem("gh_scout_theme", next);
  $("themeToggle").textContent = next === "dark" ? "🌙" : "☀";
}

/* ---------------- 状态与护栏表单 ---------------- */
function formatBytes(bytes) {
  const n = Number(bytes || 0);
  if (n >= 1024 * 1024 * 1024) return (n / 1024 / 1024 / 1024).toFixed(2) + " GB";
  if (n >= 1024 * 1024) return (n / 1024 / 1024).toFixed(2) + " MB";
  if (n >= 1024) return (n / 1024).toFixed(1) + " KB";
  return n + " B";
}

function fillGuardForm(guard, strictDefault) {
  Object.keys(GUARD_DEFAULTS).forEach((key) => {
    const el = $("g_" + key);
    if (el) el.value = guard[key] != null ? guard[key] : GUARD_DEFAULTS[key];
  });
  if ($("g_disk_cache_enabled")) {
    $("g_disk_cache_enabled").value = (guard.disk_cache_enabled !== false) ? "true" : "false";
  }
  if ($("g_disk_cache_dir")) {
    $("g_disk_cache_dir").value = guard.disk_cache_dir || "";
  }
  $("g_strict_language_default").value = strictDefault ? "true" : "false";
  state.formDirty = false;
}

function renderStatusUI(status) {
  state.status = status;
  $("brandVersion").textContent = "v" + status.version;
  const hasToken = status.token_configured;
  $("sideTokenBadge").textContent = hasToken ? "已配置 Token" : "匿名模式";
  $("sideTokenBadge").className = "badge " + (hasToken ? "ok" : "warn");
  $("settingsTokenText").textContent = hasToken ? "已设置（来自环境变量）" : "未设置（当前匿名访问，约 10 次/分钟）";

  const st = status.stats;
  const circuitOpen = st.circuit_open;
  $("sideCircuitBadge").textContent = circuitOpen ? "熔断冷却中 (" + st.cooldown_remaining_seconds + "s)" : "正常";
  $("sideCircuitBadge").className = "badge " + (circuitOpen ? "danger" : "ok");
  $("topCircuitPill").textContent = circuitOpen ? "熔断中 " + st.cooldown_remaining_seconds + "s" : "护栏正常";
  $("topCircuitPill").className = "status-pill " + (circuitOpen ? "danger" : "ok");
  $("topHttpStat").textContent = "HTTP " + st.http_requests + " · 缓存命中 " + st.cache_hits;

  const total = st.http_requests + st.cache_hits;
  const hitRate = total > 0 ? Math.round((st.cache_hits / total) * 100) + "%" : "-";
  $("guardStatsGrid").innerHTML = [
    kpiCard("真实外发 HTTP 请求", st.http_requests, "命中内存或磁盘缓存不计入"),
    kpiCard("缓存命中次数", st.cache_hits, "其中跨进程磁盘缓存命中 " + (st.disk_cache_hits || 0) + " 次 · 综合命中率 " + hitRate),
    kpiCard("磁盘缓存当前占用", formatBytes(st.disk_cache_bytes || 0), (st.disk_cache_entries || 0) + " 个文件 · 上限 " + (status.guard.disk_cache_max_entries || 200) + " 条"),
    kpiCard("限流熔断触发次数", st.circuit_breaks, circuitOpen ? "当前处于冷却拦截态（剩 " + st.cooldown_remaining_seconds + "s）" : "熔断器闭合，允许外发"),
    kpiCard("搜索模式", status.ai_enabled ? "离线 + AI" : "纯离线词典", "Token: " + (hasToken ? "已配置" : "未配置")),
  ].join("");

  if ($("diskStorageInfo")) {
    const rawDir = status.guard.disk_cache_dir
      ? status.guard.disk_cache_dir
      : (st.disk_cache_dir || "系统默认缓存目录（Windows 为 %LOCALAPPDATA%\\gh-scout）");
    const dirText = String(rawDir).replace(/[\\/]search-cache$/i, "");
    $("diskStorageInfo").innerHTML =
      "<strong>当前存储根目录：</strong><code>" + esc(dirText) + "</code><br>" +
      "• 搜索缓存子目录 <code>search-cache\\</code>：当前 " + (st.disk_cache_entries || 0) + " 个文件，占用 <strong>" + esc(formatBytes(st.disk_cache_bytes || 0)) + "</strong>，上限 " + (status.guard.disk_cache_max_entries || 200) + " 个条目（跨 CLI / GUI / MCP 进程共享）。<br>" +
      "• Star 快照子目录 <code>weekly-snapshots\\</code>：单文件保存本地基准与最新 Star（最多 2000 个仓库，约几百 KB）。<br>" +
      "• 跨进程熔断记录 <code>circuit-cooldown.json</code>：限流时写入的冷却时间戳小文件（仅几十字节，不含密钥），手动解除熔断时自动删除。<br>" +
      "• 磁盘空间紧张时，可将下方“磁盘缓存目录”改为 D 盘路径（如 <code>D:\\gh-scout-cache</code>），或关闭磁盘缓存。";
  }

  if (!state.formDirty) {
    fillGuardForm(status.guard, status.strict_language_default);
  }

  $("mcpConfigPreview").textContent = JSON.stringify(status.mcp_config, null, 2);
}

function kpiCard(label, value, sub) {
  return (
    '<div class="card kpi-card"><div class="kpi-label">' + esc(label) + '</div>' +
    '<div class="kpi-value">' + esc(value) + '</div>' +
    '<div class="kpi-sub">' + esc(sub || "") + "</div></div>"
  );
}

async function refreshStatus(silent = true) {
  if (state.shuttingDown) return;
  try {
    const status = await api("/api/status");
    renderStatusUI(status);
  } catch (err) {
    if (!silent) toast("状态刷新失败：" + err.message, "error");
  }
}

async function saveGuard() {
  const guard = {};
  for (const key of Object.keys(GUARD_DEFAULTS)) {
    const raw = $("g_" + key).value;
    const num = Number(raw);
    if (!Number.isInteger(num) || num < 0) {
      toast("参数 " + key + " 必须是非负整数", "error");
      return;
    }
    guard[key] = num;
  }
  const strict = $("g_strict_language_default").value === "true";
  guard.disk_cache_enabled = $("g_disk_cache_enabled") ? $("g_disk_cache_enabled").value === "true" : true;
  const diskDirRaw = $("g_disk_cache_dir") ? $("g_disk_cache_dir").value.trim() : "";
  guard.disk_cache_dir = diskDirRaw === "" ? null : diskDirRaw;
  try {
    const status = await api("/api/config", "POST", { guard, strict_language_default: strict });
    state.formDirty = false;
    renderStatusUI(status);
    toast("防限流与存储设置已保存并立即生效", "ok");
  } catch (err) {
    toast("保存失败：" + err.message, "error");
  }
}

async function restoreDefaults() {
  fillGuardForm(Object.assign({}, GUARD_DEFAULTS, { disk_cache_enabled: true, disk_cache_dir: null }), true);
  await saveGuard();
}

function exportToml() {
  const s = state.status ? state.status.guard : GUARD_DEFAULTS;
  const toml = [
    "# gh-scout 配置文件示例 —— 通过 --config 传入，MCP args 也可添加 [\"--config\", \"绝对路径\"]",
    "",
    "[guard]",
  ];
  Object.keys(GUARD_DEFAULTS).forEach((k) => {
    toml.push(k + " = " + Number(s[k]));
  });
  toml.push("disk_cache_enabled = " + (s.disk_cache_enabled !== false ? "true" : "false"));
  if (s.disk_cache_dir) {
    const escaped = String(s.disk_cache_dir).replace(/\\/g, "\\\\").replace(/"/g, '\\"');
    toml.push('disk_cache_dir = "' + escaped + '"');
  } else {
    toml.push('# 自定义跨进程磁盘缓存目录（例如放到 D 盘减轻系统盘压力）：');
    toml.push('# disk_cache_dir = "D:/gh-scout-cache"');
  }
  toml.push("");
  toml.push("[search]");
  toml.push("max_queries = 6");
  toml.push('timeout_seconds = 20');
  toml.push('max_retries = 2');
  toml.push("");
  toml.push("[ai]");
  toml.push("enabled = false");
  toml.push('base_url = "https://api.openai.com/v1"');
  toml.push('model = "gpt-4o-mini"');
  toml.push('api_key_env = "OPENAI_API_KEY"');
  toml.push("");
  downloadFile("gh-scout-config.toml", toml.join("\n"), "text/plain;charset=utf-8");
  toast("已导出 TOML 配置片段（含默认 strict_language 说明）", "ok");
}

/* ---------------- 智能搜索 ---------------- */
function resetFilters() {
  $("limitInput").value = "15";
  $("languageInput").value = "";
  $("minStarsInput").value = "";
  $("pushedAfterInput").value = "";
  $("topicInput").value = "";
  $("maxQueriesInput").value = "6";
  $("maxQueriesHint").textContent = "6 组";
  $("includeForks").checked = false;
  $("includeArchived").checked = false;
  $("strictLanguageInput").checked = true;
  $("boardPairsInput").checked = false;
  if ($("deepReadmeInput")) $("deepReadmeInput").checked = false;
  if ($("readmeTopInput")) $("readmeTopInput").value = "3";
}

async function runSearch() {
  const query = $("queryInput").value.trim();
  if (!query) {
    toast("请输入搜索需求", "error");
    $("queryInput").focus();
    return;
  }
  const limit = Math.max(1, Math.min(100, Number($("limitInput").value) || 15));
  const minStarsRaw = $("minStarsInput").value.trim();
  const deepReadme = $("deepReadmeInput") ? $("deepReadmeInput").checked : false;
  const payload = {
    query,
    limit,
    language: $("languageInput").value || null,
    min_stars: minStarsRaw === "" ? null : Number(minStarsRaw),
    pushed_after: $("pushedAfterInput").value || null,
    topic: $("topicInput").value.trim() || null,
    include_forks: $("includeForks").checked,
    include_archived: $("includeArchived").checked,
    board_pairs: $("boardPairsInput").checked,
    strict_language: $("strictLanguageInput").checked,
    max_queries: Number($("maxQueriesInput").value) || 6,
    deep_readme: deepReadme,
    readme_top_n: deepReadme ? (Number($("readmeTopInput").value) || 3) : null,
  };

  $("runSearchBtn").disabled = true;
  $("searchLoading").classList.remove("hidden");
  $("searchEmptyState").classList.add("hidden");
  $("searchResultContainer").classList.add("hidden");
  const startAt = performance.now();

  try {
    const data = await api("/api/search", "POST", payload);
    const elapsed = ((performance.now() - startAt) / 1000).toFixed(1);
    state.lastSearch = { data, elapsed };
    renderSearchResult(data, elapsed);
  } catch (err) {
    state.lastSearch = null;
    $("searchResultContainer").classList.remove("hidden");
    $("intentChips").innerHTML = "";
    $("queryList").innerHTML = "";
    $("resultsSummary").textContent = "";
    $("searchResults").innerHTML = "";
    $("searchWarnings").innerHTML = renderErrorBanner(err);
    toast("搜索未完成：" + err.message, "error");
  } finally {
    $("runSearchBtn").disabled = false;
    $("searchLoading").classList.add("hidden");
  }
}

function renderErrorBanner(err) {
  let extra = "";
  if (err.reset_at) {
    extra = "<br>GitHub 配额预计重置时间：<strong>" + esc(err.reset_at) + "</strong>（UTC 时间可换算本地时间）";
  }
  let advice = "";
  if (err.code === "rate_limited") {
    advice = "<br><strong>建议操作</strong>：切勿立即连续重试。请先在“参数与运行状态”查看熔断冷却剩余时间；若你未配置 Token，请尽快配置 GITHUB_TOKEN 或将“最小请求间隔”调大到 3000ms 以上。";
  } else if (err.code === "authentication_error") {
    advice = "<br><strong>建议操作</strong>：检查 GITHUB_TOKEN 是否已过期、拼写错误或已被撤销。";
  }
  return (
    '<div class="error-banner"><strong>搜索失败（' + esc(err.code) + '）</strong>：' + esc(err.message) +
    extra + advice + "</div>"
  );
}

function renderSearchResult(data, elapsed) {
  $("searchResultContainer").classList.remove("hidden");
  const intent = data.intent || {};
  const targetMap = { tool: "工具/应用", library: "库/SDK", driver: "驱动/固件", board: "板卡设计", general: "通用方案" };
  const chips = [];
  const usedAi = (data.warnings || []).some((w) => w.includes("已使用 AI 扩展"));
  $("expanderModeBadge").textContent = usedAi ? "AI + 离线扩展" : "离线词典扩展";
  $("expanderModeBadge").className = "badge " + (usedAi ? "primary" : "subtle");

  chips.push('<span class="badge primary">目标类型：' + esc(targetMap[intent.target_kind] || intent.target_kind || "通用") + "</span>");
  (intent.domains || []).forEach((d) => chips.push('<span class="badge subtle">领域：' + esc(d) + "</span>"));
  (intent.languages || []).forEach((l) => chips.push('<span class="badge subtle">语言线索：' + esc(l) + "</span>"));
  (intent.platforms || []).forEach((p) => chips.push('<span class="badge subtle">平台：' + esc(p) + "</span>"));
  if (intent.concepts?.length) {
    intent.concepts.forEach((c) => {
      const names = [c.term, ...(c.variants || [])].join(" / ");
      chips.push('<span class="badge" title="' + esc(names) + '">' +
        (c.modifier ? "补充条件 · " : "核心词 · ") + esc(c.term) + "</span>");
    });
  } else {
    (intent.english_terms || []).slice(0, 12).forEach((t) => chips.push('<span class="badge">' + esc(t) + "</span>"));
  }
  $("intentChips").innerHTML = chips.join("");

  const ql = data.generated_queries || [];
  $("queryList").innerHTML = ql
    .map(
      (q, idx) =>
        '<li class="query-item"><div><span class="strategy-tag">[' + esc(q.strategy || "查询") + ']</span><code>' +
        esc(q.query) + '</code></div><button class="ghost-btn small copy-query-btn" data-qidx="' + idx + '">复制</button></li>'
    )
    .join("");

  let warnHtml = "";
  if (data.partial) {
    warnHtml += '<div class="warn-banner">⚠ 本次结果为 <strong>partial=true（部分结果）</strong>：部分查询失败、预算耗尽、触发熔断或 GitHub 标记了 incomplete_results，请勿视为全量结果。</div>';
  }
  (data.warnings || []).forEach((w) => {
    warnHtml += '<div class="warn-banner">提示：' + esc(w) + "</div>";
  });
  if (Array.isArray(data.failures) && data.failures.length > 0) {
    warnHtml +=
      '<div class="warn-banner" style="margin-bottom:8px">失败的查询（' + data.failures.length + "）：<ul>" +
      data.failures.map((f) => "<li><code>" + esc(f.query) + "</code> — " + esc(f.message) + "</li>").join("") +
      "</ul></div>";
  }
  $("searchWarnings").innerHTML = warnHtml;
  $("resultsSummary").innerHTML =
    "返回 <strong>" + esc(data.returned_count) + "</strong> 条 / 候选池 <strong>" + esc(data.total_candidates) +
    "</strong> 个仓库 · 生成查询 <strong>" + ql.length + "</strong> 组 · 耗时 <strong>" + esc(elapsed) + "s</strong>";
  renderRepoList();
}

function reasonClass(reason) {
  return /降权|偏驱动|扣分|较少|滞后/.test(reason) ? "reason-item penalty" : "reason-item";
}

function boardLinks(repo) {
  return (repo.board_pairs || []).map((pair, i) => {
    const link = (url, label) => '<a class="ghost-btn small" target="_blank" rel="noopener noreferrer" href="' +
      esc(safeRepoUrl(url)) + '">' + label + '</a>';
    const path = decodeURIComponent(pair.pcb_url.split("/blob/HEAD/").pop());
    const segments = Number.isInteger(pair.segments) ? " · " + pair.segments + " 个走线段" : "";
    return '<div class="board-pair"><code>' + esc(path) + '</code><div class="repo-card-actions"><span>' +
      esc(pair.format) + ' #' + (i + 1) + segments + '</span>' +
      link(pair.schematic_url, "原理图") + link(pair.pcb_url, "PCB 布板") + '</div></div>';
  }).join("");
}

async function loadBoardCatalog() {
  if (!$("boardCatalog").open || state.catalog) return;
  try {
    const catalog = await api("/api/board-catalog");
    state.catalog = catalog;
    $("catalogNote").textContent = catalog.date + " · " + catalog.scope;
    for (const group of new Set(catalog.repositories.map(r => r.group))) {
      $("catalogGroup").add(new Option(group, group));
    }
    renderBoardCatalog();
  } catch (err) {
    $("catalogNote").textContent = err.message;
  }
}

function renderBoardCatalog() {
  if (!state.catalog) return;
  const group = $("catalogGroup").value;
  const format = $("catalogFormat").value;
  const words = $("catalogFilter").value.trim().toLowerCase().split(/\s+/);
  const rows = [];
  let count = 0;
  for (const repo of state.catalog.repositories) {
    if (group && repo.group !== group) continue;
    const pairs = repo.board_pairs.filter(pair => {
      if (format && pair.format !== format) return false;
      const text = [repo.group, repo.review, repo.description, repo.full_name, repo.license, pair.format,
        decodeURIComponent(pair.pcb_url), decodeURIComponent(pair.schematic_url)].join(" ").toLowerCase();
      return words.every(word => text.includes(word));
    });
    if (pairs.length) {
      rows.push({ ...repo, board_pairs: pairs });
      count += pairs.length;
    }
  }
  $("catalogCount").textContent = rows.length + " 个仓库 · " + count + " 组文件";
  $("catalogExport").disabled = !count;
  $("catalogExport").onclick = () => downloadFile("board-references.json",
    JSON.stringify({ ...state.catalog, repositories: rows }, null, 2), "application/json;charset=utf-8");
  $("catalogTable").innerHTML = '<table class="data-table"><thead><tr><th>仓库 / 许可</th><th>分类与简介</th><th>同目录文件</th></tr></thead><tbody>' +
    rows.map(r => '<tr><td><a target="_blank" rel="noopener noreferrer" href="' + esc(safeRepoUrl(r.html_url)) + '">' +
      esc(r.full_name) + '</a><br>' + esc(r.license || "许可待查") + '</td><td>' + esc(r.group) + '<br>' +
      esc(r.review || r.description) + '</td><td>' + boardLinks(r) + '</td></tr>').join("") + '</tbody></table>';
}

function renderRepoList() {
  if (!state.lastSearch) return;
  const list = state.lastSearch.data.repositories || [];
  document.querySelectorAll("[data-layout]").forEach((btn) => {
    btn.classList.toggle("active", btn.dataset.layout === state.layout);
  });

  if (list.length === 0) {
    $("searchResults").innerHTML =
      '<div class="empty-state card"><h3>没有符合过滤条件的结果</h3><p>请尝试放宽最低 Star、语言或 Topic 过滤，或减少扩展查询中的硬性限定。</p></div>';
    return;
  }

  if (state.layout === "table") {
    const rows = list
      .map((item, i) => {
        const r = item;
        const reasons = (r.match_reasons || []).slice(0, 4).join("；");
        const pushed = r.pushed_at || r.updated_at;
        return (
          "<tr><td>" + (i + 1) + "</td>" +
          '<td class="mono"><a href="' + esc(safeRepoUrl(r.html_url)) + '" target="_blank" rel="noopener noreferrer">' + esc(r.full_name) + "</a></td>" +
          '<td class="col-desc">' + esc(r.description || "-") + boardLinks(r) + "</td>" +
          "<td><strong>" + esc(formatNum(r.stars)) + "</strong></td>" +
          "<td>" + esc(r.language || "-") + "</td>" +
          "<td>" + esc(formatDate(pushed)) + "</td>" +
          "<td>" + esc(r.license || "-") + "</td>" +
          '<td style="min-width:240px">' + esc(reasons) + "</td></tr>"
        );
      })
      .join("");
    $("searchResults").innerHTML =
      '<div class="card"><div class="table-wrap"><table class="data-table"><thead><tr>' +
      "<th>#</th><th>仓库全名</th><th class='col-desc'>描述</th><th>Star</th><th>语言</th><th>最近推送</th><th>License</th><th>匹配理由</th>" +
      "</tr></thead><tbody>" + rows + "</tbody></table></div></div>";
    return;
  }

  $("searchResults").innerHTML =
    '<div class="repo-grid">' +
    list
      .map((item, i) => {
        const r = item;
        const score = Number(r.score || 0).toFixed(1);
        const reasons = (r.match_reasons || [])
          .map((m) => '<div class="' + reasonClass(m) + '">' + esc(m) + "</div>")
          .join("");
        const topics = (r.topics || [])
          .slice(0, 5)
          .map((t) => '<span class="badge subtle">' + esc(t) + "</span>")
          .join("");
        const pushed = r.pushed_at || r.updated_at;
        return (
          '<div class="card repo-card">' +
          '<div class="repo-card-top"><div><a class="repo-name" href="' + esc(safeRepoUrl(r.html_url)) + '" target="_blank" rel="noopener noreferrer">' +
          esc(r.full_name) + '</a><span class="rank-chip">#' + (i + 1) + "</span></div>" +
          '<div class="score-pill">综合 ' + score + "</div></div>" +
          '<p class="repo-desc">' + esc(r.description || "（该仓库未填写描述）") + "</p>" +
          '<div class="repo-meta"><span>⭐ ' + esc(formatNum(r.stars)) + "</span><span>Fork " + esc(formatNum(r.forks)) + "</span><span>语言 " + esc(r.language || "未知") + "</span><span>推送 " + esc(formatDate(pushed)) + "</span><span>License " + esc(r.license || "无") + "</span></div>" +
          (topics ? '<div class="repo-topics">' + topics + "</div>" : "") +
          boardLinks(r) +
          '<div class="reason-list">' + reasons + "</div>" +
          '<div class="repo-card-actions"><a class="ghost-btn small" style="text-decoration:none" href="' + esc(safeRepoUrl(r.html_url)) + '" target="_blank" rel="noopener noreferrer">在 GitHub 查看 ↗</a></div>' +
          "</div>"
        );
      })
      .join("") +
    "</div>";
}

function exportSearchJson() {
  if (!state.lastSearch) return;
  downloadFile("gh-scout-result.json", JSON.stringify(state.lastSearch.data, null, 2), "application/json;charset=utf-8");
  toast("JSON 结果已导出", "ok");
}

function copySearchMarkdown() {
  if (!state.lastSearch) return;
  const data = state.lastSearch.data;
  const lines = [
    "# gh-scout 搜索精选：" + data.original_query,
    "",
    "- 候选池：" + data.total_candidates + "；返回：" + data.returned_count,
    "- 说明：Star 高不代表适合需求，使用前请人工核对代码、License 与维护状态。",
    "",
    "| # | 仓库 | 简介 | Star | 语言 | License | 匹配理由 |",
    "| --- | --- | --- | --- | --- | --- | --- |",
  ];
  (data.repositories || []).forEach((item, idx) => {
    const r = item;
    const desc = String(r.description || "-").replace(/\|/g, "/").replace(/\n/g, " ").slice(0, 70);
    const reasons = (r.match_reasons || []).slice(0, 3).join("；").replace(/\|/g, "/");
    lines.push(
      "| " + (idx + 1) + " | [" + r.full_name + "](" + r.html_url + ") | " + desc + " | " + r.stars + " | " +
      (r.language || "-") + " | " + (r.license || "-") + " | " + reasons + " |"
    );
  });
  for (const repo of data.repositories || []) {
    if (!repo.board_pairs?.length) continue;
    lines.push("", "### " + repo.full_name);
    repo.board_pairs.forEach((pair, i) => {
      lines.push("- " + pair.format + " #" + (i + 1) + " [原理图](<" + safeRepoUrl(pair.schematic_url) + ">) · [PCB](<" + safeRepoUrl(pair.pcb_url) + ">)");
    });
  }
  copyText(lines.join("\n"), "已复制 Markdown 搜索清单");
}

/* ---------------- 周榜 ---------------- */
async function loadWeekly(forceRefresh) {
  $("weeklyErrorBox").innerHTML = "";
  $("weeklyLoading").classList.remove("hidden");
  $("weeklyContent").classList.add("hidden");
  $("weeklyRefreshBtn").disabled = true;
  $("weeklyForceBtn").disabled = true;

  const langRaw = $("weeklyLanguage").value.trim();
  const minStarsRaw = $("weeklyMinStars").value.trim();
  const payload = {
    mode: state.weekly.mode,
    category: state.weekly.category,
    language: langRaw || null,
    min_stars: minStarsRaw === "" ? null : Number(minStarsRaw),
    limit: Number($("weeklyLimit").value) || 25,
    force_refresh: Boolean(forceRefresh),
  };

  try {
    const report = await api("/api/weekly", "POST", payload);
    state.weekly.report = report;
    state.weekly.loaded = true;
    renderWeekly(report);
    refreshStatus(true);
  } catch (err) {
    const unreachable = err && err.code === "local_service_unreachable";
    $("weeklyErrorBox").innerHTML = '<div class="error-banner" style="margin-bottom:16px"><strong>' +
      (unreachable ? "周榜加载失败：本地服务未运行或已重启" : "周榜加载失败（" + esc(err.code) + "）") + "</strong>：" +
      esc(err && err.message ? err.message : String(err)) +
      (unreachable ? "<br>周榜数据全部来自 GitHub 实时接口，必须保持本机 gh-scout 服务运行；重启服务后点击上方“刷新榜单”即可重新加载，已成功获取过的同分类周榜在缓存有效期内不会重复消耗配额。" : "") +
      (err.code === "rate_limited" ? "<br>建议：稍后等限流窗口重置后再试，或在设置里增大请求间隔；重复刷新同一分类在缓存有效期内不会消耗配额。" : "") + "</div>";
  } finally {
    $("weeklyLoading").classList.add("hidden");
    $("weeklyRefreshBtn").disabled = false;
    $("weeklyForceBtn").disabled = false;
  }
}

function renderWeekly(report) {
  $("weeklyContent").classList.remove("hidden");
  const s = report.stats;
  const items = report.items || [];
  const hasDelta = items.some((i) => i.period_star_delta !== null && i.period_star_delta !== undefined);
  if ($("weeklyDeltaTh")) $("weeklyDeltaTh").classList.toggle("hidden", !hasDelta);
  $("weeklyScopeBox").innerHTML =
    "<strong>当前数据口径（" + esc(report.mode_label) + " · " + esc(report.category_label) + "）：</strong>" + esc(report.data_scope) +
    "<br><strong>边界提醒</strong>：前两种榜单按 API 真实返回的累计 Star 排序；“快照期间净增榜”按本地真实快照差值排序，未满窗口期绝不估算。实际查询：<code>" + esc((report.query_basis || [])[0] || "") + "</code>" +
    (report.star_snapshot_note ? "<br><strong>本地快照状态</strong>：" + esc(report.star_snapshot_note) : "");

  if ($("weeklyDeltaBox")) {
    let html = "";
    if (report.star_delta) {
      const d = report.star_delta;
      html += '<div class="card" style="margin-bottom:16px;padding:14px 18px">' +
        '<div class="card-header" style="margin-bottom:8px"><h3>📈 本地快照期间净增 Top 10（真实差值）</h3><span class="badge ok">窗口 ' + esc(d.window_days) + ' 天</span></div>' +
        '<p class="muted">基准时间 <code>' + esc(d.baseline_at) + '</code> · 前后可比仓库 <strong>' + esc(d.tracked_count) + '</strong> 个 · 净增为正 <strong>' + esc(d.positive_count) + '</strong> 个 · 基准后新入库未计差值 ' + esc(d.new_untracked_count) + ' 个</p>';
      if ((d.top_gainers || []).length) {
        html += '<div class="table-wrap"><table class="data-table compact"><thead><tr><th>#</th><th>仓库</th><th>基准 Star</th><th>最新 Star</th><th>期间净增</th></tr></thead><tbody>' +
          d.top_gainers.map((g, idx) =>
            "<tr><td>" + (idx + 1) + '</td><td class="mono"><a href="' + esc(safeRepoUrl(g.html_url)) + '" target="_blank" rel="noopener noreferrer">' + esc(g.full_name) + "</a></td><td>" + esc(formatNum(g.start_stars)) + "</td><td>" + esc(formatNum(g.end_stars)) + '</td><td><strong style="color:#16a34a">+' + esc(g.delta_stars) + "</strong></td></tr>"
          ).join("") + "</tbody></table></div>";
      } else {
        html += '<p class="muted">该窗口内可比仓库暂无净增 Star。</p>';
      }
      html += "</div>";
    } else if (report.star_snapshot_note) {
      html = '<div class="tip-box info" style="margin-bottom:14px"><strong>📸 本地 Star 快照说明</strong>：' + esc(report.star_snapshot_note) + "</div>";
    }
    $("weeklyDeltaBox").innerHTML = html;
  }

  $("weeklyKpis").innerHTML = [
    kpiCard("收录项目数", s.repo_count, report.mode_label),
    kpiCard("累计 Star 总和", formatNum(s.total_stars), "真实总 Star 汇总"),
    kpiCard("平均 Star", formatNum(s.avg_stars), "总 Star ÷ 收录数"),
    kpiCard("中位数 Star", formatNum(s.median_stars), "更能抵抗头部极值干扰"),
    kpiCard("License 完备率", Math.round(s.license_ratio * 100) + "%", "声明了许可证的仓库占比"),
    kpiCard("近 7 天有提交占比", Math.round(s.active_7d_ratio * 100) + "%", "按 pushed_at 真实计算"),
  ].join("");

  // 语言横向条形图
  const maxLang = Math.max(1, ...(s.languages || []).map((x) => Number(x.value)));
  $("langChart").innerHTML = (s.languages || []).length
    ? s.languages
        .map(
          (l) =>
            '<div class="hbar-row"><div class="hbar-label" title="' + esc(l.label) + '">' + esc(l.label) +
            '</div><div class="hbar-track"><div class="hbar-fill" style="width:' +
            Math.max(4, Math.round((Number(l.value) / maxLang) * 100)) + '%"></div></div><div class="hbar-value">' +
            esc(l.value) + "</div></div>"
        )
        .join("")
    : '<p class="muted">暂无数据</p>';

  // Star 区间柱状图（纯 CSS）
  const maxBucket = Math.max(1, ...(s.star_buckets || []).map((x) => Number(x.value)));
  $("starBucketChart").innerHTML =
    '<div class="vbars">' +
    (s.star_buckets || [])
      .map((b) => {
        const h = Math.max(4, Math.round((Number(b.value) / maxBucket) * 115));
        return (
          '<div class="vbar-col"><div class="vbar-val">' + esc(b.value) + '</div>' +
          '<div class="vbar-bar" style="height:' + h + 'px"></div>' +
          '<div class="vbar-label">' + esc(b.label) + "</div></div>"
        );
      })
      .join("") +
    "</div>";

  // Topic 词频云
  const maxTopic = Math.max(1, ...(s.top_topics || []).map((x) => Number(x.value)));
  $("topicCloud").innerHTML = (s.top_topics || []).length
    ? s.top_topics
        .map((t) => {
          const size = (12 + (Number(t.value) / maxTopic) * 8).toFixed(1);
          return (
            '<span class="cloud-tag" style="font-size:' + size + 'px" title="出现 ' + esc(t.value) + ' 次">#' +
            esc(t.label) + " <span>×" + esc(t.value) + "</span></span>"
          );
        })
        .join("")
    : '<p class="muted">该分类仓库暂未标注 Topics</p>';

  $("weeklyTableTitle").textContent = report.category_label + " · " + report.mode_label + " 明细榜";
  $("weeklyCacheBadge").textContent = report.cached
    ? "来自内存缓存（未消耗 API）"
    : "刚刚从 GitHub 实时拉取";
  $("weeklyCacheBadge").className = "badge " + (report.cached ? "ok" : "primary");

  $("weeklyErrorBox").innerHTML = (report.warnings || [])
    .map((w) => '<div class="warn-banner" style="margin:6px 4px 10px">' + esc(w) + "</div>")
    .join("");

  $("weeklyTableBody").innerHTML = (report.items || [])
    .map((item) => {
      const cls = item.rank === 1 ? "rank-gold" : item.rank === 2 ? "rank-silver" : item.rank === 3 ? "rank-bronze" : "";
      const medal = item.rank === 1 ? "🥇" : item.rank === 2 ? "🥈" : item.rank === 3 ? "🥉" : String(item.rank);
      const hl = (item.highlights || []).map((h) => '<span class="badge primary">' + esc(h) + "</span>").join(" ");
      const deltaCell = hasDelta
        ? "<td>" + (item.period_star_delta == null
          ? '<span class="muted" title="该仓库在基准快照时尚未收录，或本次未采集到">-</span>'
          : '<strong style="color:' + (item.period_star_delta >= 0 ? "#16a34a" : "#dc2626") + '">' + (item.period_star_delta >= 0 ? "+" : "") + esc(item.period_star_delta) + "</strong>") + "</td>"
        : "";
      return (
        "<tr><td class='" + cls + "'>" + medal + "</td>" +
        '<td class="mono"><a href="' + esc(safeRepoUrl(item.html_url)) + '" target="_blank" rel="noopener noreferrer">' + esc(item.full_name) + "</a></td>" +
        '<td class="col-desc">' + esc(item.description || "-") + "</td>" +
        "<td><strong>" + esc(formatNum(item.stars)) + "</strong></td>" +
        deltaCell +
        "<td>" + esc(formatNum(item.forks)) + "</td>" +
        "<td>" + esc(item.language || "-") + "</td>" +
        "<td>" + esc(item.license || "-") + "</td>" +
        "<td>" + hl + "</td>" +
        '<td><a href="' + esc(safeRepoUrl(item.html_url)) + '" target="_blank" rel="noopener noreferrer">打开 ↗</a></td></tr>'
      );
    })
    .join("");
  $("weeklyMdPreview").textContent = report.markdown || "";
}

/* ---------------- 事件绑定 ---------------- */
function bindEvents() {
  document.querySelectorAll(".nav-item").forEach((btn) => {
    btn.addEventListener("click", () => switchView(btn.dataset.view));
  });
  document.querySelectorAll("[data-goto-view]").forEach((btn) => {
    btn.addEventListener("click", () => switchView(btn.dataset.gotoView));
  });

  $("themeToggle").addEventListener("click", toggleTheme);
  $("menuToggle").addEventListener("click", () => $("sidebar").classList.toggle("open"));

  $("shutdownBtn").addEventListener("click", async () => {
    if (!confirm("确定关闭本机 gh-scout GUI 服务吗？关闭后此页面将不再可用。")) return;
    state.shuttingDown = true;
    try {
      await api("/api/shutdown", "POST", {});
    } catch (_e) {
      // 服务可能已先关闭
    }
    document.body.innerHTML =
      '<div style="padding:80px 20px;text-align:center;font-family:system-ui,sans-serif;color:#334155">' +
      "<h2>gh-scout 本地服务已安全退出</h2><p>你可以直接关闭这个浏览器标签页。下次使用请再次运行 gh-scout --gui。</p></div>";
  });

  // 搜索相关
  $("runSearchBtn").addEventListener("click", runSearch);
  $("queryInput").addEventListener("keydown", (e) => {
    if (e.key === "Enter" && !e.shiftKey) {
      e.preventDefault();
      runSearch();
    }
  });
  $("resetFiltersBtn").addEventListener("click", resetFilters);
  $("boardCatalog").addEventListener("toggle", loadBoardCatalog);
  for (const id of ["catalogFilter", "catalogGroup", "catalogFormat"]) {
    $(id).addEventListener("input", renderBoardCatalog);
  }
  $("maxQueriesInput").addEventListener("input", (e) => {
    $("maxQueriesHint").textContent = e.target.value + " 组";
  });
  $("presetRow").addEventListener("click", (e) => {
    const btn = e.target.closest("[data-preset]");
    if (!btn) return;
    let text = btn.dataset.preset;
    $("boardPairsInput").checked = btn.dataset.pairs === "true";
    if ($("boardPairsInput").checked) $("languageInput").value = "";
    if (text.includes("--language rust")) {
      text = text.replace("--language rust", "").trim();
      $("languageInput").value = "Rust";
    }
    $("queryInput").value = text;
    runSearch();
  });

  document.querySelectorAll("[data-layout]").forEach((btn) => {
    btn.addEventListener("click", () => {
      state.layout = btn.dataset.layout;
      renderRepoList();
    });
  });
  $("queryList").addEventListener("click", (e) => {
    const btn = e.target.closest(".copy-query-btn");
    if (!btn || !state.lastSearch) return;
    const q = state.lastSearch.data.generated_queries[Number(btn.dataset.qidx)];
    if (q) copyText(q.query, "已复制查询语句");
  });
  $("exportJsonBtn").addEventListener("click", exportSearchJson);
  $("copyMarkdownBtn").addEventListener("click", copySearchMarkdown);

  // 周榜相关
  $("weeklyModeGroup").addEventListener("click", (e) => {
    const btn = e.target.closest("[data-mode]");
    if (!btn) return;
    state.weekly.mode = btn.dataset.mode;
    document.querySelectorAll("#weeklyModeGroup [data-mode]").forEach((b) => {
      b.classList.toggle("active", b === btn);
    });
    loadWeekly(false);
  });
  $("weeklyCategoryPills").addEventListener("click", (e) => {
    const btn = e.target.closest("[data-cat]");
    if (!btn) return;
    state.weekly.category = btn.dataset.cat;
    document.querySelectorAll("#weeklyCategoryPills [data-cat]").forEach((b) => {
      b.classList.toggle("active", b === btn);
    });
    loadWeekly(false);
  });
  $("weeklyRefreshBtn").addEventListener("click", () => loadWeekly(false));
  $("weeklyForceBtn").addEventListener("click", () => {
    if (confirm("强制刷新会绕过内存缓存、真实消耗 1～2 次 GitHub Search API 配额。确定刷新吗？")) {
      loadWeekly(true);
    }
  });
  $("weeklyLimit").addEventListener("change", () => loadWeekly(false));
  $("weeklyCopyMdBtn").addEventListener("click", () => {
    if (!state.weekly.report) return toast("请先加载周榜数据", "error");
    copyText(state.weekly.report.markdown, "已复制 Markdown 周报，可直接粘贴到 Issue/群聊");
  });
  $("weeklyDownloadMdBtn").addEventListener("click", () => {
    if (!state.weekly.report) return toast("请先加载周榜数据", "error");
    const name = "gh-scout-weekly-" + state.weekly.report.category + "-" + state.weekly.report.mode + ".md";
    downloadFile(name, state.weekly.report.markdown, "text/markdown;charset=utf-8");
  });

  // MCP 相关
  $("copyMcpConfigBtn").addEventListener("click", () => {
    copyText($("mcpConfigPreview").textContent, "已复制 MCP 配置 JSON（请填入真实 Token 后使用）");
  });
  $("copyPromptBtn").addEventListener("click", () => {
    copyText($("mcpPromptPreview").textContent, "已复制 AI 约束提示词模板");
  });

  // 设置相关
  $("guardForm").addEventListener("input", () => {
    state.formDirty = true;
  });
  $("guardForm").addEventListener("change", () => {
    state.formDirty = true;
  });
  $("saveGuardBtn").addEventListener("click", saveGuard);
  $("restoreDefaultsBtn").addEventListener("click", restoreDefaults);
  $("quickRestoreDefaultsBtn").addEventListener("click", async () => {
    switchView("settings");
    await restoreDefaults();
  });
  $("reloadStatusBtn").addEventListener("click", async () => {
    state.formDirty = false;
    await refreshStatus(false);
    toast("已刷新运行状态", "ok");
  });
  $("clearCacheBtn").addEventListener("click", async () => {
    try {
      const res = await api("/api/cache/clear", "POST", {});
      if (res.status) renderStatusUI(res.status);
      toast("内存与磁盘搜索缓存已清空（不影响 Star 快照和熔断状态）", "ok");
    } catch (err) {
      toast("清空失败：" + err.message, "error");
    }
  });
  $("resetCircuitBtn").addEventListener("click", async () => {
    try {
      const res = await api("/api/circuit/reset", "POST", {});
      if (res.status) renderStatusUI(res.status);
      toast("已手动解除熔断冷却。请确保 GitHub 配额已恢复，避免立刻再次触发。", "ok");
    } catch (err) {
      toast("操作失败：" + err.message, "error");
    }
  });
  $("exportTomlBtn").addEventListener("click", exportToml);

  // 目录锚点平滑滚动支持（页内跳转）
  document.querySelectorAll(".doc-toc a").forEach((link) => {
    link.addEventListener("click", (e) => {
      e.preventDefault();
      const target = document.querySelector(link.getAttribute("href"));
      if (target) target.scrollIntoView({ behavior: "smooth", block: "start" });
    });
  });
}

initTheme();
bindEvents();
refreshStatus(true);
setInterval(() => refreshStatus(true), 5000);

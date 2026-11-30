use super::*;
#[allow(unused_imports)]
use clap::{Args, Parser, Subcommand};

/// `atb scrape`：批量抓取。
///
/// 全部在 CLI 侧编排，复用已有 daemon 端点（/open /exec /close），不改 daemon：
/// 1. 读 URL 列表（文件或逗号分隔，去重保序）；
/// 2. 分批后台打开（`--batch` 个一批，daemon 内部并发）；
/// 3. 每批对每个标签页执行 JS（`--concurrency` 个线程并发）；
/// 4. 收集结果逐行写 out.jsonl（一行一个 URL）；
/// 5. 批次结束关闭本批标签页；
/// 6. 失败 URL 进入下一轮，退避 3s/5s/7s，最多 `--retry` 轮；
/// 7. 结束打印摘要。
///
/// JS 缺省时用内置脚本取 `{title, url, text(正文前 9000 字)}`，
/// 9000 字的上限是为了单行结果不撑爆 Agent 上下文。
/// CMD-10：`String.prototype.slice` 按 UTF-16 code unit 截断，9000 处正好落在代理对
/// 中间时会切出半个 emoji（JSON 里变成替换字符）。用扩展运算符按 code point 切。
const DEFAULT_SCRAPE_SCRIPT: &str =
    "return {title:document.title,url:location.href,text:[...document.body.innerText].slice(0,9000).join('')}";

/// 失败重试的退避序列（秒）：第 1/2/3 轮前分别等 3s/5s/7s，超出后沿用 7s。
const RETRY_BACKOFF_SECS: [u64; 3] = [3, 5, 7];

/// 登录页正文的字符上限（P2-2）。
///
/// URL 命中 `/login` 这类片段就认定登录页太激进：文档站也会有
/// `example.com/docs/login-guide` 这种路径。真实登录页正文很短，用一个宽松
/// 上限把「介绍登录功能的正文页」排除掉；执行失败时没有正文（0 字），
/// URL 信号单独成立（`page_protected` + 302 到登录页正是这个形状）。
const LOGIN_PAGE_MAX_TEXT_CHARS: usize = 3_000;

/// 标题像登录页时的正文上限：`<title>登录</title>` 但正文很长，多半是帮助文档。
const LOGIN_TITLE_MAX_TEXT_CHARS: usize = 200;

/// URL 是否像登录 / 认证入口（host 前缀或 path 片段，大小写不敏感）。
fn url_looks_like_login(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    let Ok(parsed) = url::Url::parse(&lower) else {
        return lower.contains("/login")
            || lower.contains("passport")
            || lower.contains("/signin")
            || lower.contains("/sign-in");
    };
    let host = parsed.host_str().unwrap_or_default();
    if ["login.", "passport.", "signin.", "sso."]
        .iter()
        .any(|prefix| host.starts_with(prefix))
    {
        return true;
    }
    let path = parsed.path().to_ascii_lowercase();
    // 路径片段而不是裸子串：`/login` 命中 `/login`、`/login/`、`/member/login`，
    // 但不会把 `login-guide` 之外的内容误伤成登录页（正文长度还有第二道闸）。
    ["/login", "/signin", "/sign-in", "/sign_in", "/passport", "/sso"]
        .iter()
        .any(|marker| path.contains(marker))
        // 302 登录常见于 `/redirect?to=/login` 这类查询串。必须用
        // `query_pairs`（会解码 `%2Flogin%2F`），原始 `query()` 里是百分号编码。
        || parsed.query_pairs().any(|(key, value)| {
            let hay = format!(
                "{} {}",
                key.to_ascii_lowercase(),
                value.to_ascii_lowercase()
            );
            hay.contains("/login") || hay.contains("/signin") || hay.contains("passport")
        })
}

/// 登录墙判定（P2-2 修 8）：命中时返回给人看的原因，否则 `None`。
///
/// 典型形状：抓取请求 302 到 `mms.pinduoduo.com/login?...`，页面脚本因为
/// `page_protected` 之类的调试器问题执行失败，旧实现把整行记成普通失败并
/// 反复重试同一个 URL——重试永远不会成功，正确动作是换有登录态的 profile。
pub(crate) fn login_wall_reason(url: &str, title: &str, text_chars: usize) -> Option<String> {
    if url_looks_like_login(url) && text_chars <= LOGIN_PAGE_MAX_TEXT_CHARS {
        return Some(format!("跳转到登录页（{url}）"));
    }
    let title_lower = title.trim().to_lowercase();
    let title_looks_login = title_lower.contains("登录")
        || title_lower.contains("login")
        || title_lower.contains("sign in")
        || title_lower.contains("signin");
    if title_looks_login && text_chars <= LOGIN_TITLE_MAX_TEXT_CHARS {
        return Some(format!("页面标题像登录页（{title:?}）"));
    }
    None
}

/// 从 `/exec` 回包里取 URL / 标题 / 正文长度做登录墙判定。
///
/// 优先级：脚本返回值（`data.url` / `data.title`）→ `resolved_target`
/// （`/exec` 属于富化白名单，执行失败时也有当前 URL）。自定义 `--js-file`
/// 可能不返回 `url`，此时仍然能靠 `resolved_target` 判定。
fn login_wall_from_exec(value: &Value, data: &Value) -> Option<String> {
    let url = data
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
        .or_else(|| {
            value
                .pointer("/resolved_target/url")
                .and_then(Value::as_str)
        })
        .unwrap_or("");
    let title = data
        .get("title")
        .and_then(Value::as_str)
        .or_else(|| {
            value
                .pointer("/resolved_target/title")
                .and_then(Value::as_str)
        })
        .unwrap_or("");
    let text_chars = data
        .get("text")
        .and_then(Value::as_str)
        .map(|text| text.chars().count())
        .unwrap_or(0);
    login_wall_reason(url, title, text_chars)
}

/// `--batch` / `--concurrency` 的合法上限。
///
/// 0 会让 `chunks(0)` panic；过大的值等于让 daemon 一次性开出几百个标签页（浏览器
/// 直接卡死）。两者都是调用方写错了参数，必须在本地以退出码 2 拒绝（P1-14）。
pub(crate) const MAX_PARALLEL: usize = 32;

/// 读 URL 列表：`--urls` 是存在的文件就按行读（行内支持逗号分隔），
/// 否则按逗号分隔的列表解析；统一去重保序，空项丢弃。
///
/// CMD-15：不存在的文件路径以前会被静默当成「逗号分隔的 URL 列表」，于是一个
/// 拼错的 `urls.txt` 只会得到「没有解析到任何 URL」或更糟——把路径字符串当成
/// 一个 URL 去打开。现在只要输入像路径（有扩展名或路径分隔符、且不含 scheme），
/// `!is_file()` 就直接报 `file_not_found`（exit 2）。
fn read_url_list(raw: &str) -> Result<Vec<String>> {
    let trimmed = raw.trim();
    let path = Path::new(trimmed);
    let has_scheme = trimmed.contains("://")
        || trimmed.to_ascii_lowercase().starts_with("data:")
        || trimmed.to_ascii_lowercase().starts_with("blob:")
        || trimmed.to_ascii_lowercase().starts_with("file:");
    let looks_like_path = !has_scheme
        && (trimmed.contains('/') || trimmed.contains('\\') || path.extension().is_some());
    if !path.is_file() && looks_like_path {
        return Err(usage_failure(
            "file_not_found",
            format!("--urls 指向的文件不存在: {trimmed}"),
            "确认路径存在（相对路径按当前工作目录解析）；也可以直接传逗号分隔的 URL 列表，例如 --urls 'https://a.com,https://b.com'",
        ));
    }
    let text = if path.is_file() {
        fs::read_to_string(path)
            .with_context(|| format!("读取 URL 文件失败: {}", path.display()))?
    } else {
        raw.to_string()
    };
    let mut urls: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for line in text.lines() {
        for item in line.split(',') {
            let url = item.trim().to_string();
            if url.is_empty() {
                continue;
            }
            // 去重按原样字符串比较：同一 URL 两种写法（带不带尾斜杠）算两条，
            // 避免自作聪明归一化后把用户有意分开的目标合并。
            if seen.insert(url.clone()) {
                urls.push(url);
            }
        }
    }
    Ok(urls)
}

/// 结果是否「未知」：请求已发出但没拿到结果（可能已经执行）。
///
/// 三种来源都要认：结构化 `outcome_unknown:true`、`error_code:"outcome_unknown"`、
/// daemon 侧以 `outcome_unknown:` 开头的错误文案（见 `server/action.rs`）。
/// 未知结果**绝不能重试**：重放可能造成二次点击/输入（P1-14）。
fn is_outcome_unknown(value: &Value) -> bool {
    if value
        .get("outcome_unknown")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return true;
    }
    if value.get("error_code").and_then(Value::as_str) == Some("outcome_unknown") {
        return true;
    }
    value
        .get("error")
        .and_then(Value::as_str)
        .map(|text| text.trim_start().starts_with("outcome_unknown"))
        .unwrap_or(false)
}

/// 本批已打开的标签页：任何退出路径（`?` 提前返回、panic 之外的早退）都要关掉，
/// 否则 scrape 会给用户留一堆后台页（P1-14）。
struct OpenTabGuard {
    tabs: Vec<String>,
    timeout: f64,
}

impl OpenTabGuard {
    fn new(timeout: f64) -> Self {
        Self {
            tabs: Vec::new(),
            timeout,
        }
    }

    fn track(&mut self, tab_id: &str) {
        if !tab_id.is_empty() {
            self.tabs.push(tab_id.to_string());
        }
    }

    /// 关闭当前记录的所有标签页，返回失败数（已清空列表，不会重复关）。
    ///
    /// CMD-12：用 `mem::take` 把 id 列表整体取走再逐条关——这样无论主流程显式调用
    /// 还是 panic 时 `Drop` 兜底调用，都不会对同一批 id 二次 `/close`。
    fn close_all(&mut self) -> usize {
        let tabs = std::mem::take(&mut self.tabs);
        let mut failed = 0usize;
        for tab in tabs {
            let ok = request(
                "POST",
                "/close",
                Some(json!({ "tab_id": tab })),
                self.timeout.max(5.0),
            )
            .map(|value| value.get("ok").and_then(Value::as_bool).unwrap_or(false))
            .unwrap_or(false);
            if !ok {
                failed += 1;
            }
        }
        failed
    }
}

impl Drop for OpenTabGuard {
    fn drop(&mut self) {
        if !self.tabs.is_empty() {
            let _ = self.close_all();
        }
    }
}

/// 单个 URL 的最终结果：默认只在全部轮次结束后写一条，`--record-attempts` 才逐次写。
#[derive(Clone)]
struct UrlResult {
    tab_id: Value,
    ok: bool,
    data: Value,
    error: Value,
    elapsed_ms: u64,
    attempts: usize,
    outcome_unknown: bool,
    /// P2-2：命中登录墙时记 `login_required`。`error` 里仍保留原始失败文案
    /// （`page_protected` 之类），调用方既能看到根因，也能按稳定码分支。
    login_required: bool,
}

impl UrlResult {
    fn new() -> Self {
        Self {
            tab_id: Value::Null,
            ok: false,
            data: Value::Null,
            error: Value::Null,
            elapsed_ms: 0,
            attempts: 0,
            outcome_unknown: false,
            login_required: false,
        }
    }

    fn to_json(&self, url: &str) -> Value {
        let mut value = json!({
            "url": url,
            "tab_id": self.tab_id.clone(),
            "ok": self.ok,
            "data": self.data.clone(),
            "error": self.error.clone(),
            "elapsed_ms": self.elapsed_ms,
            "attempts": self.attempts,
            // DIF-05：结果未知在每一行里都是显式字段，而不是只靠顶层汇总。
            "outcome_unknown": self.outcome_unknown,
        });
        if self.outcome_unknown {
            // 与 daemon / http 层同一形状：error_code 让下游 `is_outcome_unknown`
            // 与退出码映射都能命中（CMD-17 / DIF-05）。
            value["error_code"] = json!("outcome_unknown");
        } else if self.login_required {
            // P2-2：`page_protected` 是真调试器问题，登录墙不是。后者换个有登录态
            // 的 profile 就能解决，重试同一条命令永远不会成功。
            value["error_code"] = json!("login_required");
            value["hint"] = json!(LOGIN_REQUIRED_HINT);
        }
        value
    }
}

/// `login_required` 的统一 hint：说清为什么重试没用、下一步怎么做。
const LOGIN_REQUIRED_HINT: &str =
    "目标站点跳到了登录页：重试同一条命令不会成功；换一个有登录态的浏览器 profile（--browser/--profile），\
     或先手动登录后在同一 profile 里重跑 scrape";

/// 对单个标签页执行脚本：返回 (/exec 原始响应, 本条耗时毫秒)。
/// 耗时在线程内实测，并发时各条互不干扰；放在独立函数里是为了
/// 配合 `--concurrency` 的线程并发（request/Client 都是线程安全的）。
fn exec_on_tab(tab_id: &str, script: &str, timeout: f64) -> Result<(Value, u64)> {
    let payload = json!({
        "script": script,
        "switch_tab_id": tab_id,
        "no_monitor": true,
        "timeout": timeout,
    });
    let started = Instant::now();
    // 客户端超时比服务端多留 10s 余量：让 daemon 的结构化超时错误先回来，
    // 而不是拿到 reqwest 的裸 "operation timed out"（与 cmd_exec 的口径一致）。
    let value = request("POST", "/exec", Some(payload), timeout + 10.0)?;
    // serde_json 默认不收 u128，统一转 u64 毫秒。
    Ok((value, started.elapsed().as_millis() as u64))
}

/// 一批标签页的并发执行：按 `--concurrency` 分块，块内线程并发，块间串行。
/// 返回 (url, tab_id, exec 响应, 耗时毫秒) 列表，顺序与输入一致。
fn exec_batch(
    tabs: &[(String, String)],
    script: &str,
    concurrency: usize,
    timeout: f64,
) -> Vec<(String, String, Value, u64)> {
    let mut results = Vec::with_capacity(tabs.len());
    for chunk in tabs.chunks(concurrency.max(1)) {
        // std::thread::scope：借用安全，不需要 'static，也就不用 Arc 克隆脚本字符串。
        let chunk_results: Vec<(String, String, Value, u64)> = std::thread::scope(|scope| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|(url, tab_id)| {
                    scope.spawn(move || {
                        let (value, elapsed_ms) = exec_on_tab(tab_id, script, timeout)
                            .unwrap_or_else(|err| {
                                // CMD-17：`/exec` 的传输层 Err 以前标成 unexpected_error，
                                // 绕过了 outcome_unknown 通道 → 上层按「可重试」再跑一次脚本，
                                // 可能造成二次点击/提交。这里统一成结果未知形状。
                                (
                                    json!({
                                        "ok": false,
                                        "outcome_unknown": true,
                                        "outcome": "unknown",
                                        "error_code": "outcome_unknown",
                                        "error": format!(
                                            "exec 请求失败，但脚本可能已执行（结果未知）: {err}"
                                        ),
                                        "hint": "不要自动重试动作类脚本；先用 tabs 复查页面状态",
                                    }),
                                    0,
                                )
                            });
                        (url.clone(), tab_id.clone(), value, elapsed_ms)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle.join().unwrap_or_else(|_| {
                        (
                            String::new(),
                            String::new(),
                            json!({
                                "ok": false,
                                "outcome_unknown": true,
                                "outcome": "unknown",
                                "error_code": "outcome_unknown",
                                "error": "执行线程异常退出（脚本可能已执行，结果未知）",
                            }),
                            0,
                        )
                    })
                })
                .collect()
        });
        results.extend(chunk_results);
    }
    results
}

/// 从 `/open` 响应里取 (请求 URL, tab_id) 与非重试原因。
///
// 打开目标在成功/失败两侧共用的形状；单独起别名，避免 clippy 的 type_complexity
// （三层嵌套元组写在签名里确实难读）。
type OpenedTab = (String, String);

/// 把 `/open` 回包里的一个条目映射回**请求 URL**（CMD-03 / DIF-04）。
///
/// 回包里的 `url` 是**实际页面 URL**（重定向后），与 `--urls` 的请求串不同。
/// 以前优先拿它当匹配键，`https://example.com` 被重定向到 `https://example.com/`
/// 后就会被判成「没打开」而反复重试。现在严格按 `target`/`input`（请求串）取键；
/// 其次按 `index` 对齐请求顺序；`url` 只作最后兜底。
fn requested_url_for(item: &Value, actual: &str, requested: &[String]) -> Option<String> {
    for key in ["target", "input"] {
        if let Some(value) = item
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Some(value.to_string());
        }
    }
    // 多目标回包带 index，直接对齐输入顺序（最可靠）。
    if let Some(index) = item.get("index").and_then(Value::as_u64) {
        if let Some(url) = requested.get(index as usize) {
            return Some(url.clone());
        }
    }
    // 单目标：请求只有一个 URL，回包条目天然对应它。
    if requested.len() == 1 {
        return Some(requested[0].clone());
    }
    if !actual.is_empty() {
        // 重定向后的地址也可能与某个请求串前缀匹配，按容错匹配兜底。
        if let Some(url) = requested
            .iter()
            .find(|url| url.as_str() == actual || url_matches(actual, url))
        {
            return Some(url.to_string());
        }
        // 实在对不上时保留实际 URL 作展示，不丢结果。
        return Some(actual.to_string());
    }
    None
}

/// 解析一批 `/open` 回包。返回（CMD-16：只列真实存在的 3 个返回值；整批未知由
/// 调用处用 `is_outcome_unknown(response)` 判定，不属于本函数）：
/// - `opened`：打开成功、可以执行脚本的标签页（键是**请求 URL**）；
/// - `failed`：打开失败但**可重试**的请求 URL → 错误文案；
/// - `unknown`：结果未知的请求 URL（请求可能已到达 daemon，重放会重复开页）→ 不重试。
fn opened_tabs(
    response: &Value,
    requested: &[String],
) -> (Vec<OpenedTab>, Vec<OpenedTab>, Vec<String>) {
    let mut opened: Vec<(String, String)> = Vec::new();
    let mut failed: Vec<(String, String)> = Vec::new();
    let mut unknown: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    // `tabs[]` 是 daemon 逐目标的结果，带 `target`（请求串）与 `index`；`targets[]`
    // 只有实际 `url`（重定向后），只能兜底。两条都读，但优先能对齐请求串的那份。
    let items = response
        .get("tabs")
        .and_then(Value::as_array)
        .or_else(|| response.get("targets").and_then(Value::as_array))
        .or_else(|| response.get("results").and_then(Value::as_array));
    for tab in items.into_iter().flatten() {
        let actual = tab
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let Some(url) = requested_url_for(tab, &actual, requested) else {
            continue;
        };
        if !seen.insert(url.clone()) {
            continue;
        }
        let ok = tab.get("ok").and_then(Value::as_bool).unwrap_or(false);
        let tab_id = tab
            .get("tab_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if ok && !tab_id.is_empty() {
            opened.push((url, tab_id.to_string()));
        } else if is_outcome_unknown(tab) {
            unknown.push(url);
        } else {
            let error = tab
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("open 失败")
                .to_string();
            failed.push((url, error));
        }
    }
    (opened, failed, unknown)
}

/// 打开 scrape 输出文件，按 `ATB_IO_OVERWRITE` 策略处理已存在文件（CMD-04）。
///
/// 旧实现 `File::create` 无条件截断：`--urls` 写错一次就把上次的抓取结果清空，
/// 且没有任何确认/备份。现在：
/// - `backup`（默认）：旧文件先改名 `<name>.<ts>.bak`，再新建；
/// - `force`：直接截断覆盖（旧行为，脚本化场景）；
/// - `ask`：存在即报 `output_exists`（exit 2），要用户显式处理；
/// - `append`：追加写。
fn open_scrape_output(path: &Path) -> Result<fs::File> {
    let mode = crate::settings::io_overwrite();
    let exists = path.exists();
    if exists && mode == "ask" {
        return Err(usage_failure(
            "output_exists",
            format!("输出文件已存在: {}", path.display()),
            "换一个 --out 路径，或设 ATB_IO_OVERWRITE=backup / force 后重试",
        ));
    }
    if exists && mode == "backup" {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis())
            .unwrap_or(0);
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("out.jsonl");
        let backup = path.with_file_name(format!("{name}.{stamp}.bak"));
        fs::rename(path, &backup).with_context(|| {
            format!(
                "备份旧输出文件失败: {} -> {}",
                path.display(),
                backup.display()
            )
        })?;
    }
    let mut options = fs::OpenOptions::new();
    options.create(true).write(true);
    if mode == "append" {
        options.append(true);
    } else {
        options.truncate(true);
    }
    options
        .open(path)
        .with_context(|| format!("创建输出文件失败: {}", path.display()))
}

pub(crate) fn cmd_scrape(args: ScrapeArgs, is_async: bool) -> Result<()> {
    reject_async_if_set("scrape", is_async)?;
    // 参数护栏：0 会让 chunks(0) panic、重试死循环；>32 会把浏览器开爆（P1-14）。
    if args.batch == 0 || args.concurrency == 0 {
        return Err(usage_err!("--batch 和 --concurrency 必须至少为 1"));
    }
    if args.batch > MAX_PARALLEL || args.concurrency > MAX_PARALLEL {
        return Err(usage_err!(
            "--batch 和 --concurrency 必须在 1~{MAX_PARALLEL} 之间（收到 batch={} concurrency={}）",
            args.batch,
            args.concurrency
        ));
    }
    if !args.timeout.is_finite() || args.timeout <= 0.0 || args.timeout > 3600.0 {
        return Err(usage_err!("--timeout 必须在 0~3600 秒之间"));
    }
    let urls = read_url_list(&args.urls)?;
    if urls.is_empty() {
        return Err(usage_err!(
            "没有解析到任何 URL：--urls 请给文件路径（每行一个）或逗号分隔的 URL 列表"
        ));
    }
    let script = match &args.js_file {
        Some(file) => fs::read_to_string(file)
            .with_context(|| format!("读取 JS 文件失败: {}", file.display()))?,
        None => DEFAULT_SCRAPE_SCRIPT.to_string(),
    };
    let out_path = absolutize_path(&args.out.display().to_string());
    // `scrape --dry-run` 以前会创建输出文件、拉起 daemon、真开页（P1-03）。
    // 现在只解析 URL 列表与参数：不建文件、不连 daemon、不开页。
    if DRY_RUN.load(Ordering::Relaxed) {
        print_json(json!({
            "ok": true,
            "result": {
                "dry_run": true,
                "command": "scrape",
                "total": urls.len(),
                "would_open": urls.len(),
                "would_exec": urls.len(),
                "batch": args.batch,
                "concurrency": args.concurrency,
                "retry": args.retry,
                "timeout": args.timeout,
                "out": out_path,
                "note": "去掉 --dry-run 才会创建输出文件、打开标签页并执行脚本",
            },
        }));
        return Ok(());
    }
    // scrape 是页面操作类命令：daemon 不在就自动拉起（与 open/exec 一致）。
    ensure_server()?;
    let mut writer = open_scrape_output(Path::new(&out_path))?;

    let total = urls.len();
    let mut pending: Vec<String> = urls.clone();
    // 每个 URL 的最终结果（默认仅在结束时写一条；--record-attempts 才逐次写）。
    let mut results: std::collections::HashMap<String, UrlResult> =
        std::collections::HashMap::new();
    // retried 统计的是「参加重试的 URL 次数」：一条 URL 重试 2 轮计 2 次。
    let mut retried = 0usize;
    let mut close_failed = 0usize;
    // 已经落盘的 URL（默认模式只写最终记录；成功的当场写，保住 Ctrl+C 前的成果）。
    let mut written: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut guard = OpenTabGuard::new(args.timeout);
    // 轮次：第 0 轮是首次执行，1..=retry 是重试轮。
    for round in 0..=args.retry {
        if round > 0 {
            if pending.is_empty() {
                break;
            }
            // 退避：3s/5s/7s，超出序列后沿用最后一档。
            let backoff = RETRY_BACKOFF_SECS[(round - 1).min(RETRY_BACKOFF_SECS.len() - 1)];
            sleep(Duration::from_secs(backoff));
            retried += pending.len();
        }
        let mut next_round: Vec<String> = Vec::new();
        for batch in pending.chunks(args.batch) {
            let targets: Vec<String> = batch.to_vec();
            // 后台打开：不打扰用户当前标签页；keep_alive 让标签页就绪后再返回。
            let mut payload = json!({
                "targets": targets,
                "active": false,
                "keep_alive": true,
                // NET-01 严格化后字段名必须与 OpenRequest 对齐：以前写 `timeout`，
                // daemon 静默忽略（页面就绪预算一直用默认值）；现在未知字段会被
                // 422 拒绝，必须用 `readiness_timeout`。
                "readiness_timeout": args.timeout,
            });
            if let Some(group) = &args.group_title {
                payload["group_title"] = json!(group);
            }
            let response = request(
                "POST",
                "/open",
                Some(payload),
                http_budget(args.timeout + 10.0),
            )
            .unwrap_or_else(|err| {
                // CMD-17：传输层 Err 以前标成 unexpected_error（可重试），会让整批
                // URL 进下一轮——首次可能已经打开了标签页，重试就是重复开页 + 泄漏。
                // 统一成 outcome_unknown，交给 `batch_unknown` 分支逐条记录、不重试。
                json!({
                    "ok": false,
                    "outcome_unknown": true,
                    "outcome": "unknown",
                    "error_code": "outcome_unknown",
                    "error": format!("open 请求失败，但标签页可能已打开（结果未知）: {err}"),
                    "hint": "不要自动重试；先用 atb tabs 复查是否已打开",
                    "tabs": []
                })
            });
            let batch_unknown = is_outcome_unknown(&response);
            let (opened, failed, unknown) = opened_tabs(&response, batch);
            // 整个 /open 结果未知：不知道哪些页已经打开，一律不重试，逐条记一条未知记录。
            if batch_unknown {
                for url in batch {
                    let mut entry = UrlResult::new();
                    entry.attempts = results.get(url).map(|old| old.attempts).unwrap_or(0) + 1;
                    entry.outcome_unknown = true;
                    entry.error = json!(
                        "open 结果未知（请求可能已到达 daemon），未自动重试；请用 tabs 复查是否已打开"
                    );
                    results.insert(url.clone(), entry);
                }
                // 仍把明确打开的标签页记进 guard，避免遗留后台页。
                for (_, tab_id) in &opened {
                    guard.track(tab_id);
                }
                close_failed += guard.close_all();
                continue;
            }
            for (_, tab_id) in &opened {
                guard.track(tab_id);
            }
            // 打开失败的目标：可重试的进下一轮；结果未知的不重试。
            let opened_urls: std::collections::HashSet<&str> =
                opened.iter().map(|(url, _)| url.as_str()).collect();
            let unknown_set: std::collections::HashSet<&str> =
                unknown.iter().map(String::as_str).collect();
            let failed_map: std::collections::HashMap<&str, &str> = failed
                .iter()
                .map(|(url, error)| (url.as_str(), error.as_str()))
                .collect();
            for url in batch {
                if opened_urls.contains(url.as_str()) {
                    continue;
                }
                if unknown_set.contains(url.as_str()) {
                    // 不重试：写一条未知记录即可。
                    let mut entry = results.get(url).cloned().unwrap_or_else(UrlResult::new);
                    entry.attempts += 1;
                    entry.outcome_unknown = true;
                    entry.error = json!(
                        "open 结果未知（请求可能已到达 daemon），未自动重试；请用 tabs 复查是否已打开"
                    );
                    results.insert(url.clone(), entry);
                    continue;
                }
                next_round.push(url.clone());
                // 记住最后一次打开失败的原因：最终仍失败时要有可读的记录。
                let mut entry = results.get(url).cloned().unwrap_or_else(UrlResult::new);
                entry.attempts += 1;
                if !entry.ok {
                    entry.error = json!(failed_map
                        .get(url.as_str())
                        .copied()
                        .unwrap_or("open 未返回该目标（可能被 daemon 拒绝）"));
                }
                results.insert(url.clone(), entry);
            }
            if opened.is_empty() {
                continue;
            }
            for (url, tab_id, value, elapsed_ms) in
                exec_batch(&opened, &script, args.concurrency, args.timeout)
            {
                let ok = value.get("ok").and_then(Value::as_bool).unwrap_or(false);
                let unknown = is_outcome_unknown(&value);
                // daemon 的 `/exec` 把脚本返回值放在 `result.js_return`；旧版本
                // 用 `result.value`。只读后者会让每个成功行都是 `data: null`
                // （实测 scrape 全绿但抓不到任何内容）。
                let data = value
                    .pointer("/result/js_return")
                    .or_else(|| value.pointer("/result/value"))
                    .or_else(|| value.pointer("/result/result"))
                    .cloned()
                    .unwrap_or(Value::Null);
                let error = if ok {
                    Value::Null
                } else {
                    value
                        .get("error")
                        .cloned()
                        .unwrap_or_else(|| json!("exec 失败"))
                };
                let mut entry = results.get(&url).cloned().unwrap_or_else(UrlResult::new);
                entry.attempts += 1;
                entry.tab_id = json!(tab_id);
                entry.elapsed_ms = elapsed_ms;
                // P2-2：登录墙。两种形状都要认：
                // - `/exec` 失败（302 到登录页后调试器注入被拒，常显示成
                //   `page_protected`）——重试同一个 URL 永远不会成功；
                // - `/exec` 成功但落在登录页（脚本在登录页上跑完，抓到的是
                //   「请登录」几个字）——数据是无用的，不能记成 ok:true。
                // 判定只看页面事实（URL / 标题 / 正文长度）；`page_protected`
                // 的真实形态仍然是调试器问题，不会被吞掉（error 里保留原文）。
                // 必须在把 `data` 移进 entry 之前判定。
                let login_reason = (!unknown)
                    .then(|| login_wall_from_exec(&value, &data))
                    .flatten();
                if ok && login_reason.is_none() {
                    entry.ok = true;
                    entry.data = data;
                    entry.error = Value::Null;
                } else if ok {
                    // 抓到的只是登录页：保留原始数据便于核对，但结论是失败。
                    entry.ok = false;
                    entry.data = data;
                    entry.error = json!("exec 成功但页面是登录页");
                } else if !entry.ok {
                    entry.error = error;
                }
                if unknown {
                    entry.outcome_unknown = true;
                    if !ok {
                        entry.error = json!(
                            "exec 结果未知（请求可能已执行），未自动重试；重复执行可能产生二次操作"
                        );
                    }
                }
                if let Some(reason) = login_reason {
                    entry.login_required = true;
                    entry.error = json!(format!("登录墙：{reason}"));
                }
                // `--record-attempts`：逐次落盘，便于诊断「第几次才成功」。
                if args.record_attempts {
                    writeln!(writer, "{}", entry.to_json(&url))
                        .with_context(|| format!("写出结果失败: {}", out_path))?;
                    writer.flush().ok();
                    written.insert(url.clone());
                }
                let unknown_now = unknown && !ok;
                // 成功的 URL 已经是最终结果（不会再重试）：立刻落盘，进程被中断时
                // 也不丢已抓到的数据。
                if ok && !args.record_attempts {
                    writeln!(writer, "{}", entry.to_json(&url))
                        .with_context(|| format!("写出结果失败: {}", out_path))?;
                    writer.flush().ok();
                    written.insert(url.clone());
                }
                // P2-2：登录墙不重试——同一个 profile 的登录态不会因为等 3/5/7 秒
                // 而出现，反复重试只会把同一行失败多写几次。
                let login_now = entry.login_required;
                results.insert(url.clone(), entry);
                // 结果未知不重试；登录墙不重试；其余失败进下一轮。
                if !ok && !unknown_now && !login_now {
                    next_round.push(url);
                }
            }
            // 批处理完关闭本批标签页：scrape 不给用户留一堆后台页。
            close_failed += guard.close_all();
        }
        pending = next_round;
    }
    // CMD-12：主流程显式清理（正常路径每批已关，这里兜底收尾）。`close_all` 用
    // `mem::take` 取走 id 列表，Drop 里的 panic 兜底不会二次关闭同一批标签页。
    close_failed += guard.close_all();
    // 默认模式：每个 URL 只写一条最终记录（失败也只一条）。
    let mut success = 0usize;
    let mut failed = 0usize;
    let mut unknown_count = 0usize;
    // P2-2：登录墙单独计数（它仍然算 failed，但重试没有意义，摘要里要一眼看到）。
    let mut login_required_count = 0usize;
    if !args.record_attempts {
        for url in &urls {
            let entry = results.get(url).cloned().unwrap_or_else(|| {
                let mut missing = UrlResult::new();
                missing.error = json!("未执行（参数或调度异常）");
                missing
            });
            if entry.ok {
                success += 1;
            } else {
                failed += 1;
                if entry.outcome_unknown {
                    unknown_count += 1;
                }
                if entry.login_required {
                    login_required_count += 1;
                }
            }
            // 成功记录已在执行时落盘，这里只补最终失败/未知记录。
            if written.contains(url) {
                continue;
            }
            writeln!(writer, "{}", entry.to_json(url))
                .with_context(|| format!("写出结果失败: {}", out_path))?;
            writer.flush().ok();
        }
    } else {
        for url in &urls {
            let entry = results.get(url).cloned();
            match entry.as_ref() {
                Some(item) if item.ok => success += 1,
                Some(item) => {
                    failed += 1;
                    if item.outcome_unknown {
                        unknown_count += 1;
                    }
                    if item.login_required {
                        login_required_count += 1;
                    }
                }
                None => failed += 1,
            }
            // DIF-05：`--record-attempts` 以前只写执行过 /exec 的 URL，打开阶段就
            // 失败的 URL 一行都没有，调用方甚至不知道它被尝试过。收尾时对没有
            // 任何输出行的 URL 补一条最终记录。
            if written.contains(url) {
                continue;
            }
            let row = entry.unwrap_or_else(|| {
                let mut missing = UrlResult::new();
                missing.error = json!("未执行（参数或调度异常）");
                missing
            });
            writeln!(writer, "{}", row.to_json(url))
                .with_context(|| format!("写出结果失败: {}", out_path))?;
            writer.flush().ok();
            written.insert(url.clone());
        }
    }
    // DIF-11：标签关闭失败不该让整批抓取报失败——`ok` 只看抓取结果，
    // `close_failed` 单独作为警告字段（warnings + hint），调用方自行决定是否清理。
    let ok = failed == 0;
    let mut warnings: Vec<String> = Vec::new();
    if close_failed > 0 {
        warnings.push(format!("close_failed:{close_failed}"));
    }
    let mut summary = json!({
        "ok": ok,
        "total": total,
        "success": success,
        "failed": failed,
        "retried": retried,
        "close_failed": close_failed,
        "warnings": warnings,
        "outcome_unknown": unknown_count,
        "login_required": login_required_count,
        "out": out_path,
        "hint": if failed > 0 {
            if unknown_count > 0 {
                json!("有 URL 的结果未知（请求可能已执行），已停止对它们的重试；先 atb tabs 复查或人工核对输出，再决定是否重跑")
            } else if login_required_count > 0 {
                json!(format!(
                    "{} 个 URL 跳到登录页（login_required）：重试同一条命令不会成功；换有登录态的浏览器 profile（--browser/--profile），或先手动登录后重跑",
                    login_required_count
                ))
            } else {
                json!("失败的 URL 没有可用数据行（打开失败的没有行，执行失败的行 ok:false）；失败原因见 atb logs，可单独重跑这批 URL")
            }
        } else if close_failed > 0 {
            json!("抓取结果全部成功，但有标签页关闭失败，可能残留后台页；用 atb tabs 查看后用 close 清理")
        } else {
            Value::Null
        },
    });
    if unknown_count > 0 {
        // print_json 按 error_code 映射退出码：outcome_unknown → 4（结果未知）。
        summary["error_code"] = json!("outcome_unknown");
    }
    print_json(summary);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P2-2：真实拼多多 302 登录页形状（URL 命中 + 正文极短）必须判成登录墙。
    #[test]
    fn login_wall_detects_pdd_login_redirect() {
        let reason = login_wall_reason(
            "https://mms.pinduoduo.com/login/?redirectUrl=https%3A%2F%2Fmms.pinduoduo.com%2Fgoods%2Flist",
            "登录 - 拼多多商家后台",
            0,
        )
        .expect("应判定为登录墙");
        assert!(reason.contains("登录"));

        // passport 风格（淘宝 / 阿里系）。
        assert!(login_wall_reason(
            "https://login.taobao.com/member/login.jhtml?redirectURL=x",
            "",
            120
        )
        .is_some());
        // 子域前缀 login.*。
        assert!(login_wall_reason("https://login.example.com/?next=/a", "", 0).is_some());
        // 查询串里的 redirect 目标（302 常见）。
        assert!(
            login_wall_reason("https://mms.pinduoduo.com/redirect?to=%2Flogin%2F", "", 500)
                .is_some()
        );
        // signin 路径。
        assert!(login_wall_reason("https://example.com/account/signin", "", 0).is_some());
    }

    /// 正常内容页不能被误判：URL 带 login 子串但正文很长、或标题像登录但正文长。
    #[test]
    fn login_wall_does_not_flag_normal_content() {
        assert!(login_wall_reason(
            "https://example.com/docs/login-guide",
            "Login 接入指南",
            8_000
        )
        .is_none());
        assert!(login_wall_reason("https://example.com/products/1", "商品详情", 6_000).is_none());
        // 标题像登录但正文很长：帮助文档，不是登录墙。
        assert!(login_wall_reason("https://example.com/help", "如何登录", 600).is_none());
        // 空 URL（旧扩展没有 resolved_target）：不做猜测。
        assert!(login_wall_reason("", "", 0).is_none());
    }

    /// `login_wall_from_exec`：失败回包没有 `data` 时从 `resolved_target` 取 URL。
    #[test]
    fn login_wall_from_exec_uses_resolved_target() {
        let value = json!({
            "ok": false,
            "error": "page_protected: ...",
            "resolved_target": {
                "tab_id": "11",
                "url": "https://mms.pinduoduo.com/login/?redirectUrl=x",
                "title": "登录"
            }
        });
        assert!(login_wall_from_exec(&value, &Value::Null).is_some());
    }

    /// jsonl 行：登录墙带 `error_code:"login_required"` + 可执行 hint；
    /// `page_protected` 的普通失败保持原样（不带 login_required）。
    #[test]
    fn login_required_row_shape() {
        let mut entry = UrlResult::new();
        entry.login_required = true;
        entry.error = json!("登录墙：跳转到登录页");
        let row = entry.to_json("https://a.example.com");
        assert_eq!(row["error_code"], json!("login_required"));
        assert_eq!(row["hint"], json!(LOGIN_REQUIRED_HINT));
        assert!(!row["ok"].as_bool().unwrap());

        let plain = UrlResult::new();
        let row = plain.to_json("https://a.example.com");
        assert!(row.get("error_code").is_none());

        // outcome_unknown 优先：同一行不能同时是两种结论。
        let mut unknown = UrlResult::new();
        unknown.outcome_unknown = true;
        unknown.login_required = true;
        let row = unknown.to_json("https://a.example.com");
        assert_eq!(row["error_code"], json!("outcome_unknown"));
    }
}

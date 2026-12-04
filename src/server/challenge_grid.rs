//! reCAPTCHA v2 图像点选：把「看面板 → 点格子 → 提交」这条链路收成两条命令。
//!
//! 为什么单独成文件：挑战识别（`challenge.rs`）解决的是「页面上有没有挑战、能不能
//! 自动放行」，图像点选解决的是「面板里有哪几格、点下去落在哪」。后者要按格子做
//! 几何换算（bframe 局部坐标 → 页面视口坐标）、要落盘截图给调用方看、还要跨轮
//! 维持轮次计数，塞回 `challenge.rs` 会把那条已经 1700 行的等待状态机搅成浆糊。
//!
//! 设计上的两个硬约束（都是实测出来的）：
//!
//! 1. **面板有效期极短**。实测 `atb open` 后人工判读约 4 分钟，面板就变成
//!    `Verification challenge expired`。所以一次调用必须把「坐标 + 提示语 + 截图」
//!    全部给齐，调用方不需要再补一次往返；`pick` 默认顺手回读新面板（`with_grid`）。
//! 2. **面板过期后 DOM 还在**。bframe 只是被摘成零尺寸，`document.querySelectorAll`
//!    照样能读到 9 个 tile、提示语也照样返回。判「能不能用」必须看**可见性**
//!    （`#rc-imageselect` 的 rect 宽高 + iframe 盒模型尺寸），不能只看 DOM 存不存在。
//!    历史上挑战等待状态机就因为「只认 DOM」把已放行的页面永久当成挑战页。

use super::*;

/// bframe 的 URL 特征：reCAPTCHA v2 的图片面板固定落在这两个路径上。
/// 只匹配 iframe 的 `contentDocument.documentURL`，不看 `src` 属性（面板重载时属性常为空）。
const GRID_BFRAME_HINTS: [&str; 2] = ["recaptcha/api2/bframe", "recaptcha/enterprise/bframe"];

/// anchor（勾选框）的 URL 特征，`--restart` 时用它找「该点哪个组件」。
const GRID_ANCHOR_HINTS: [&str; 2] = ["recaptcha/api2/anchor", "recaptcha/enterprise/anchor"];

/// 相邻两次格子点击之间的间隔。
///
/// 不能贴太近：reCAPTCHA 会把「同一帧内连发 9 次 click」当成脚本（实测这样点完
/// 面板会直接换一整套图并要求重来）；也不能太慢 —— 面板整场只有两分钟左右。
/// 90ms 是「9 格 0.8s 点完」与「节奏像人」的折中。
const GRID_CLICK_GAP: Duration = Duration::from_millis(90);

/// 单次按下到抬起的保持时间。低于 8ms 时部分站点会把这次点击当成
/// `pointerdown` 而丢掉 `click`。
const GRID_PRESS_HOLD: Duration = Duration::from_millis(12);

/// `--restart` 里点完勾选框后，等面板渲染的默认窗口。
const GRID_RESTART_WAIT: Duration = Duration::from_millis(900);

/// 轮次计数的键数量上限。超过就整表清空 —— 这张表只用来给截图命名与排障，
/// 丢掉历史没有副作用，反而能防止长期运行时无界增长。
const GRID_ROUND_TABLE_CAP: usize = 256;

/// 落盘截图文件名前缀；清理旧文件时只认这个前缀，绝不动用户目录里的其它东西。
const GRID_SHOT_PREFIX: &str = "grid_";

/// 一张面板截图的全部入参。
///
/// 打包成结构体不是为了好看：`capture_panel` 原本 9 个位置参数，其中三个是
/// `f64/u32/Option<&str>`，调用处读起来完全分不清哪个是 scale、哪个是 round。
pub(crate) struct ShotSpec<'a> {
    pub(crate) tab_id: &'a str,
    pub(crate) scale: f64,
    pub(crate) round: u32,
    pub(crate) dir: Option<&'a str>,
}

pub(crate) struct GridOptions {
    pub(crate) frame_id: Option<i64>,
    pub(crate) shot: bool,
    pub(crate) shot_dir: Option<String>,
    pub(crate) shot_scale: f64,
    pub(crate) restart: bool,
    pub(crate) timeout: Duration,
}

pub(crate) struct PickOptions {
    pub(crate) tiles: Vec<u32>,
    pub(crate) verify: bool,
    pub(crate) confirm_ms: f64,
    /// 点完 VERIFY 之后等结论的窗口（毫秒）。reCAPTCHA 要 1–2 秒才换图/下发 token，
    /// 固定等一小段再查一次会把「已通过」读成「没通过」。
    pub(crate) settle_ms: f64,
    pub(crate) with_grid: bool,
    pub(crate) shot: bool,
    pub(crate) shot_dir: Option<String>,
    pub(crate) shot_scale: f64,
    pub(crate) timeout: Duration,
}

/// 一轮 grid 读数的内部结果：页面脚本原样回包 + 几何换算后的刻度。
///
/// 单独抽出来是因为 `pick` 需要「点击前的刻度」算坐标、「点击后的刻度」给调用方，
/// 两次之间 iframe 可能重载（nodeId / quad 都会变），不能复用同一份。
pub(crate) struct GridReading {
    pub(crate) frame: ChallengeFrame,
    pub(crate) frame_id: i64,
    pub(crate) payload: Value,
}

fn grid_round_table() -> &'static std::sync::Mutex<HashMap<String, u32>> {
    static TABLE: OnceLock<std::sync::Mutex<HashMap<String, u32>>> = OnceLock::new();
    TABLE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// 同一 `session_key + url` 的轮次自增。
///
/// 只在**成功读到面板**时调用：判断失败的请求不该占用一个轮次号，否则截图目录里
/// 会出现一串空洞编号，排障时误以为丢了一轮。
fn next_grid_round(key: &str) -> u32 {
    let mut table = match grid_round_table().lock() {
        Ok(table) => table,
        // 持锁线程 panic 过：拿回内部数据继续用。计数错了不影响正确性。
        Err(poisoned) => poisoned.into_inner(),
    };
    if table.len() > GRID_ROUND_TABLE_CAP {
        table.clear();
    }
    let entry = table.entry(key.to_string()).or_insert(0);
    *entry += 1;
    *entry
}

fn grid_shot_dir(requested: Option<&str>) -> PathBuf {
    if let Some(dir) = requested.map(str::trim).filter(|dir| !dir.is_empty()) {
        return PathBuf::from(dir);
    }
    let configured = crate::settings::challenge_grid_shot_dir();
    if !configured.trim().is_empty() {
        return PathBuf::from(configured.trim());
    }
    match config::user_config_dir() {
        Ok(dir) => dir.join("grid"),
        // 配置目录都拿不到时退到系统临时目录：截图是**锦上添花**，
        // 不能因为它拿不到目录就让整条点选链路失败。
        Err(_) => std::env::temp_dir().join("atb-grid"),
    }
}

/// 清掉同目录下超过保留期的旧截图。
///
/// 只认 `grid_` 前缀 + `.png` 后缀，且只删**常规文件**：目录里可能有用户自己放的
/// 东西（`--shot-dir` 允许指向任意目录），越界的删除等于替用户做决定。
fn sweep_old_shots(dir: &Path, keep_days: u32) {
    if keep_days == 0 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let cutoff = Duration::from_secs(u64::from(keep_days) * 24 * 60 * 60);
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(GRID_SHOT_PREFIX) || !name.ends_with(".png") {
            continue;
        }
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        let Ok(age) = now.duration_since(modified) else {
            continue;
        };
        if age > cutoff {
            let _ = fs::remove_file(&path);
        }
    }
}

fn is_grid_bframe(url: &str) -> bool {
    GRID_BFRAME_HINTS.iter().any(|hint| url.contains(hint))
}

fn is_anchor_frame(url: &str) -> bool {
    GRID_ANCHOR_HINTS.iter().any(|hint| url.contains(hint))
}

/// 取页面视口尺寸（CSS px）。取不到返回 `None`，调用方就只做「明显越界」判断。
///
/// 为什么要它：reCAPTCHA 面板过期后不会把 iframe 删掉，而是**挪到 y=-9999 并设成
/// `visibility:hidden`**。这种情况下 `DOM.getBoxModel` 照样能给出一个 400×611 的
/// 盒子，`document.querySelectorAll('.rc-imageselect-tile')` 照样读得到 9 格 ——
/// 只看 DOM 与盒模型会得到一份「完整、正确、但完全不可点」的面板读数。
/// 实测代价：坐标被夹到视口顶边后点击全部落到页面表单上，截图截到的是页面本体。
async fn viewport_size(
    state: &AppState,
    session_key: &str,
    deadline: Instant,
) -> Option<(f64, f64)> {
    let left = deadline_left(deadline)?;
    let result = cdp_call(state, session_key, "Page.getLayoutMetrics", json!({}), left)
        .await
        .ok()?;
    let data = result.data?;
    let width = data
        .pointer("/cssLayoutViewport/clientWidth")
        .and_then(Value::as_f64)?;
    let height = data
        .pointer("/cssLayoutViewport/clientHeight")
        .and_then(Value::as_f64)?;
    Some((width, height))
}

/// 读 iframe 元素自身的计算样式，判断它是不是「被藏起来了」。
///
/// 只看位置不够：站点完全可以让面板停在正常坐标但 `visibility:hidden`
/// （A/B 测试、动画结束态都会这样）。这里用 `DOM.resolveNode` 拿到元素的
/// 远端对象，再在页面上下文里读 `getComputedStyle` —— 比解析盒模型可靠，
/// 且对跨源 OOPIF 同样成立（读的是宿主元素，不碰子文档）。
async fn frame_hidden_reason(
    state: &AppState,
    session_key: &str,
    node_id: i64,
    deadline: Instant,
) -> Option<String> {
    let left = deadline_left(deadline)?;
    let resolved = cdp_call(
        state,
        session_key,
        "DOM.resolveNode",
        json!({ "nodeId": node_id }),
        left,
    )
    .await
    .ok()?;
    let object_id = resolved
        .data?
        .pointer("/object/objectId")
        .and_then(Value::as_str)?
        .to_string();
    let some_left = deadline_left(deadline)?;
    let styled = cdp_call(
        state,
        session_key,
        "Runtime.callFunctionOn",
        json!({
            "objectId": object_id,
            "functionDeclaration": "function(){var s=getComputedStyle(this);return [s.visibility,s.display,s.opacity,s.contentVisibility].join('|');}",
            "returnByValue": true,
        }),
        some_left,
    )
    .await
    .ok()?;
    let value = styled
        .data?
        .pointer("/result/value")
        .and_then(Value::as_str)?
        .to_string();
    let parts: Vec<&str> = value.split('|').collect();
    let visibility = parts.first().copied().unwrap_or("");
    let display = parts.get(1).copied().unwrap_or("");
    let opacity = parts
        .get(2)
        .and_then(|value| value.parse::<f64>().ok())
        .unwrap_or(1.0);
    if display == "none" {
        return Some("display_none".to_string());
    }
    if visibility == "hidden" || visibility == "collapse" {
        return Some("visibility_hidden".to_string());
    }
    if opacity <= 0.01 {
        return Some("opacity_zero".to_string());
    }
    None
}

/// 从扩展的 `frames` 列表里取某个 frame_id 对应的 URL。
///
/// 为什么要这一步：`ChallengeFrame` 只带 DOM nodeId（用于组件签名），拿不到
/// `chrome.scripting` 需要的整数 frameId；而整数 frameId 只有 `webNavigation`
/// 这条通道给得出。两边都靠 URL 对齐。
async fn frame_url_map(
    state: &AppState,
    session_key: &str,
    deadline: Instant,
) -> (HashMap<i64, String>, Option<String>) {
    let Some(left) = deadline_left(deadline) else {
        return (HashMap::new(), Some("frames 查询预算耗尽".to_string()));
    };
    match extension_control(state, session_key, "frames", json!({}), left).await {
        Ok(value) => {
            let data = value.get("data").cloned().unwrap_or(value);
            let mut map = HashMap::new();
            if let Some(list) = data.get("frames").and_then(Value::as_array) {
                for frame in list {
                    let id = frame.get("frame_id").and_then(Value::as_i64);
                    let url = frame.get("url").and_then(Value::as_str).unwrap_or_default();
                    if let Some(id) = id {
                        map.insert(id, url.to_string());
                    }
                }
            }
            (map, None)
        }
        Err(err) => (HashMap::new(), Some(err.to_string())),
    }
}

/// 定位当前可见的图像面板：先拿几何（`challenge_frames`），再对齐整数 frameId。
///
/// 匹配顺序：
/// 1. 调用方显式给了 `--frame`：只认那个 frameId 的 URL；
/// 2. 否则在所有 `*/bframe` 里挑**面积最大**的一个 —— 页面上同时挂多个 reCAPTCHA
///    组件时（表单里两个验证码），用户正在看的那个一定比隐藏的那个大。
async fn locate_grid_frame(
    state: &AppState,
    session_key: &str,
    wanted: Option<i64>,
    deadline: Instant,
    diag: &mut Vec<Value>,
) -> Result<GridReading> {
    let (urls, frames_error) = frame_url_map(state, session_key, deadline).await;
    if let Some(reason) = frames_error {
        diag.push(json!({ "step": "frames", "reason": "frames_query_failed", "error": reason }));
    }
    let (frames, mut probe_diag, query_failed) =
        challenge_frames(state, session_key, deadline).await;
    diag.append(&mut probe_diag);

    let mut best: Option<(ChallengeFrame, i64)> = None;
    // 是否见过 bframe 元素（哪怕它被藏起来）。区分用：
    // 「见过但不可用」= 面板过期/未弹出 → 可 restart；
    // 「没见过」= 这页压根没有 reCAPTCHA 面板 → 重开也没意义。
    let mut saw_candidate = false;
    let viewport = viewport_size(state, session_key, deadline).await;
    for frame in frames {
        if !is_grid_bframe(&frame.url) {
            continue;
        }
        saw_candidate = true;
        // 过期面板的 iframe 会被摘成零尺寸，这里必须挡掉：DOM 还在、几何没了。
        if frame.width < 8.0 || frame.height < 8.0 {
            diag.push(json!({
                "step": "grid-frame",
                "reason": "zero_size_frame",
                "url": frame.url.chars().take(80).collect::<String>(),
                "w": frame.width.round(),
                "h": frame.height.round(),
            }));
            continue;
        }
        // 位置判定：reCAPTCHA 过期时把面板停在 y=-9999，盒模型依然「正常」。
        // 只判尺寸会让这种面板通过，随后所有坐标都被夹到视口顶边 —— 点在全错的位置上。
        if let Some((vw, vh)) = viewport {
            let x = frame.quad[0];
            let y = frame.quad[1];
            if y + frame.height <= 1.0 || y >= vh - 1.0 || x + frame.width <= 1.0 || x >= vw - 1.0 {
                diag.push(json!({
                    "step": "grid-frame",
                    "reason": "offscreen_frame",
                    "url": frame.url.chars().take(80).collect::<String>(),
                    "rect": {
                        "x": round1(x),
                        "y": round1(y),
                        "w": round1(frame.width),
                        "h": round1(frame.height),
                    },
                    "viewport": { "w": vw, "h": vh },
                }));
                continue;
            }
        }
        let Some(frame_id) = urls
            .iter()
            .find(|(_id, url)| url.as_str() == frame.url.as_str())
            .map(|(id, _url)| *id)
        else {
            diag.push(json!({
                "step": "grid-frame",
                "reason": "frame_id_unresolved",
                "url": frame.url.chars().take(80).collect::<String>(),
            }));
            continue;
        };
        if let Some(wanted) = wanted {
            if wanted != frame_id {
                continue;
            }
        }
        // 计算样式判定：位置正常但 `visibility:hidden` / `display:none` 的面板
        // 同样点不动，且不看它就会把「已过期」读成「面板在、9 格都在」。
        if let Some(reason) = frame_hidden_reason(state, session_key, frame.node_id, deadline).await
        {
            diag.push(json!({
                "step": "grid-frame",
                "reason": reason,
                "url": frame.url.chars().take(80).collect::<String>(),
                "node": frame.node_id,
            }));
            continue;
        }
        let area = frame.width * frame.height;
        let better = best
            .as_ref()
            .map(|(current, _)| area > current.width * current.height)
            .unwrap_or(true);
        if better {
            best = Some((frame, frame_id));
        }
    }

    let Some((frame, frame_id)) = best else {
        let code = if query_failed {
            "challenge_grid_unavailable"
        } else if saw_candidate {
            "challenge_no_panel"
        } else {
            "challenge_frame_not_found"
        };
        return Err(anyhow!(GridFailure {
            code,
            message: if query_failed {
                "定位图像面板失败：几何探测通道不可用（CDP 附不上？）".to_string()
            } else {
                "页面上没有可见的 reCAPTCHA 图像面板".to_string()
            },
            hint: "先 `atb challenge status` 确认组件在哪；面板没弹出来时 `atb challenge auto` 或 `atb challenge grid --restart` 重新勾选".to_string(),
        }));
    };

    let mut payload = read_grid_payload(state, session_key, frame_id, deadline).await?;
    // 等图加载：面板刚弹出时 9 个格子只有外框，图片是后到的。此时截图与判读都是白纸
    // （实测踩过一次：整张面板 9 格全空白）。这里按 120ms 重读，最多 8 轮 ≈ 1 秒，
    // 一旦 `images_ready == tiles.len()` 立刻收手 —— 已加载好的面板零额外延迟。
    for _ in 0..8 {
        if grid_images_ready(&payload) {
            break;
        }
        if deadline_left(deadline).is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
        match read_grid_payload(state, session_key, frame_id, deadline).await {
            Ok(next) => payload = next,
            Err(_) => break,
        }
    }
    Ok(GridReading {
        frame,
        frame_id,
        payload,
    })
}

/// 面板里的格子图是否都加载完了。
///
/// 老页面脚本不返回 `images_ready`（版本错配）时按「已就绪」处理：
/// 宁可截一张可能空白的图，也不要为了等一个永远不来的字段把预算耗光。
fn grid_images_ready(payload: &Value) -> bool {
    let total = payload
        .get("tiles")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let Some(ready) = payload.get("images_ready").and_then(Value::as_u64) else {
        return true;
    };
    total == 0 || ready as usize >= total
}

/// 在 bframe 里跑一次页面脚本的 `action=grid`。
async fn read_grid_payload(
    state: &AppState,
    session_key: &str,
    frame_id: i64,
    deadline: Instant,
) -> Result<Value> {
    let Some(left) = deadline_left(deadline) else {
        return Err(anyhow!(GridFailure {
            code: "challenge_grid_unavailable",
            message: "读取图像面板超时（预算耗尽）".to_string(),
            hint: "把 --timeout 调大后重试".to_string(),
        }));
    };
    match challenge_page_call(
        state,
        session_key,
        json!({ "action": "grid" }),
        Some(frame_id),
        left,
    )
    .await
    {
        Ok(payload) => Ok(payload),
        Err(err) => Err(anyhow!(GridFailure {
            code: "challenge_grid_unavailable",
            message: format!("在 bframe(frame_id={frame_id}) 内读取图像面板失败：{err}"),
            hint: "面板可能刚刷新或被关闭，重试一次；持续失败时看 `atb frames` 是否还有 bframe"
                .to_string(),
        })),
    }
}

/// 结构化的 grid 失败：让调用方拿到稳定 `error_code`，而不是一句人话。
#[derive(Debug)]
pub(crate) struct GridFailure {
    pub(crate) code: &'static str,
    pub(crate) message: String,
    pub(crate) hint: String,
}

impl std::fmt::Display for GridFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for GridFailure {}

/// 把 `GridFailure` 摊平成 daemon 统一的 `ok:false` 回包。
///
/// 走 `Ok(value)` 而不是 `Err`：`Err` 分支在 `json_result_with_inner_ok` 里会被压成
/// `{ok:false,error}`，**丢掉 error_code / hint** —— 而这两个字段正是调用方
/// 决定「重试 / 重新勾选 / 放弃」的唯一依据。
fn grid_failure_value(action: &str, failure: &GridFailure, diag: &[Value]) -> Value {
    let mut out = json!({
        "action": action,
        "ok": false,
        "error": failure.message,
        "error_code": failure.code,
        "hint": failure.hint,
        "retryable": matches!(failure.code, "challenge_grid_unavailable" | "challenge_no_panel"),
    });
    if !diag.is_empty() {
        out["diag"] = json!(diag);
    }
    out
}

fn failure_of(err: &anyhow::Error) -> Option<&GridFailure> {
    err.downcast_ref::<GridFailure>()
}

/// 局部坐标 → 页面视口坐标，顺手收集「被夹紧」的告警。
fn to_page(frame: &ChallengeFrame, local_x: f64, local_y: f64, warnings: &mut Vec<Value>) -> Value {
    let ((sx, sy), clamped) = frame.to_screen_clamped(local_x, local_y);
    if clamped {
        warnings.push(json!("clamped_to_viewport"));
    }
    json!({ "x": round1(sx), "y": round1(sy) })
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

/// 页面脚本回包里的一格 → 对外的一格（局部 + 页面两套坐标）。
fn build_tiles(payload: &Value, frame: &ChallengeFrame, warnings: &mut Vec<Value>) -> Vec<Value> {
    let mut tiles = Vec::new();
    let Some(list) = payload.get("tiles").and_then(Value::as_array) else {
        return tiles;
    };
    for tile in list {
        let index = tile.get("index").and_then(Value::as_u64).unwrap_or(0);
        let lx = tile.get("x").and_then(Value::as_f64).unwrap_or(0.0);
        let ly = tile.get("y").and_then(Value::as_f64).unwrap_or(0.0);
        let w = tile.get("w").and_then(Value::as_f64).unwrap_or(0.0);
        let h = tile.get("h").and_then(Value::as_f64).unwrap_or(0.0);
        let selected = tile
            .get("selected")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let page = to_page(frame, lx, ly, warnings);
        tiles.push(json!({
            "index": index,
            "row": tile.get("row").cloned().unwrap_or(Value::Null),
            "col": tile.get("col").cloned().unwrap_or(Value::Null),
            "selected": selected,
            "local": { "x": round1(lx), "y": round1(ly), "w": round1(w), "h": round1(h) },
            "page": { "x": page["x"], "y": page["y"], "w": round1(w), "h": round1(h) },
        }));
    }
    tiles
}

/// 页面脚本里的一个 `{x,y,w,h}` 锚点 → 局部 + 页面双坐标。
fn build_anchor(
    anchor: Option<&Value>,
    frame: &ChallengeFrame,
    warnings: &mut Vec<Value>,
) -> Value {
    let Some(anchor) = anchor else {
        return Value::Null;
    };
    let lx = anchor.get("x").and_then(Value::as_f64).unwrap_or(0.0);
    let ly = anchor.get("y").and_then(Value::as_f64).unwrap_or(0.0);
    let w = anchor.get("w").and_then(Value::as_f64).unwrap_or(0.0);
    let h = anchor.get("h").and_then(Value::as_f64).unwrap_or(0.0);
    if w <= 0.0 || h <= 0.0 {
        return Value::Null;
    }
    let page = to_page(frame, lx, ly, warnings);
    json!({
        "local": { "x": round1(lx), "y": round1(ly), "w": round1(w), "h": round1(h) },
        "page": { "x": page["x"], "y": page["y"] },
    })
}

/// 面板截图：整块 bframe 按 `scale` 放大截一张，调用方拿去看图判读。
///
/// 只截 bframe 而不是整页：一张 400×580 的面板按 2 倍出图就是 800×1160，
/// 视觉判读够清楚，同时把图片从 1080×541 的整页截图里解放出来。
/// 截图失败**不致命** —— 坐标已经算好了，调用方仍可以用 `tiles[].page` 点。
async fn capture_panel(
    state: &AppState,
    session_key: &str,
    frame: &ChallengeFrame,
    spec: &ShotSpec<'_>,
    deadline: Instant,
    warnings: &mut Vec<Value>,
) -> Option<Value> {
    let scale = spec.scale;
    let round = spec.round;
    let requested_dir = spec.dir;
    let tab_id = spec.tab_id;
    let Some(left) = deadline_left(deadline) else {
        warnings.push(json!("shot_skipped:deadline"));
        return None;
    };
    let want_scale = scale.clamp(1.0, 4.0);
    // 放大走 `Emulation.setDeviceMetricsOverride`，**不走** `clip.scale`。
    //
    // `clip.scale > 1` 在含跨源 OOPIF 的区域上会触发浏览器重新合成：实测 2 倍时
    // 截出来的图是「上面一段面板 + 中间一段网格 + 又从面板头开始一遍」的拼接，
    // 判读时根本分不清第几行第几列。reCAPTCHA 的 bframe 正好是 OOPIF。
    // 改 dpr 后按 scale=1 截，同一块区域出图干净且分辨率翻倍。
    //
    // 面板本身在视口内，**不要**开 `captureBeyondViewport`：那会把渲染表面撑到
    // clip 之外，OOPIF 按新尺寸重排，同样出重复内容。
    let mut used_scale = 1.0_f64;
    let mut dpr_overridden = false;
    if want_scale > 1.001 {
        let params = json!({
            "width": 0,
            "height": 0,
            "deviceScaleFactor": want_scale,
            "mobile": false,
        });
        match cdp_call(
            state,
            session_key,
            "Emulation.setDeviceMetricsOverride",
            params,
            left,
        )
        .await
        {
            Ok(result) if result.ok => dpr_overridden = true,
            _ => {
                // dpr 覆盖不被接受时退回 clip.scale：分辨率够用，只是可能有拼接，
                // 比「截不出图」好。
                warnings.push(json!("shot_scale_fallback:clip"));
                used_scale = want_scale;
            }
        }
    }
    let clip = json!({
        "x": frame.quad[0].max(0.0),
        "y": frame.quad[1].max(0.0),
        "width": frame.width.max(1.0),
        "height": frame.height.max(1.0),
        "scale": used_scale,
    });
    let params = json!({
        "format": "png",
        "clip": clip,
    });
    let captured = match cdp_call(state, session_key, "Page.captureScreenshot", params, left).await
    {
        Ok(result) => match result.into_ok("Page.captureScreenshot") {
            Ok(data) => data,
            Err(err) => {
                warnings.push(json!(format!("shot_failed:{err}")));
                return None;
            }
        },
        Err(err) => {
            warnings.push(json!(format!("shot_failed:{err}")));
            return None;
        }
    };
    // dpr 覆盖必须清掉：留着会让后续所有 CDP 截图/坐标换算按 2 倍走，
    // 表现为「下一个命令的截图尺寸翻倍、点击落点全偏」。
    if dpr_overridden {
        let left = deadline_left(deadline).unwrap_or(Duration::from_millis(400));
        if let Err(err) = cdp_call(
            state,
            session_key,
            "Emulation.clearDeviceMetricsOverride",
            json!({}),
            left,
        )
        .await
        {
            warnings.push(json!(format!("dpr_override_leaked:{err}")));
        }
    }
    let Some(encoded) = captured.get("data").and_then(Value::as_str) else {
        warnings.push(json!("shot_failed:missing_data"));
        return None;
    };
    let bytes = match decode_base64(encoded) {
        Ok(bytes) => bytes,
        Err(err) => {
            warnings.push(json!(format!("shot_failed:{}", err)));
            return None;
        }
    };
    let dir = grid_shot_dir(requested_dir);
    if let Err(err) = fs::create_dir_all(&dir) {
        warnings.push(json!(format!("shot_failed:mkdir:{err}")));
        return None;
    }
    sweep_old_shots(&dir, crate::settings::challenge_grid_cleanup_days());
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or_default();
    let path = dir.join(format!("{GRID_SHOT_PREFIX}{tab_id}_r{round}_{stamp}.png"));
    if let Err(err) = fs::write(&path, &bytes) {
        warnings.push(json!(format!("shot_failed:write:{err}")));
        return None;
    }
    Some(json!({
        "path": path.to_string_lossy().to_string(),
        "scale": if dpr_overridden { want_scale } else { used_scale },
        "width": (frame.width * if dpr_overridden { want_scale } else { used_scale }).round(),
        "height": (frame.height * if dpr_overridden { want_scale } else { used_scale }).round(),
        "bytes": bytes.len(),
        "clip": clip,
    }))
}

/// 一次「读面板 + 换算 + 截图」的完整读数。
async fn read_grid(
    state: &AppState,
    session_key: &str,
    opts: &GridOptions,
    deadline: Instant,
    diag: &mut Vec<Value>,
) -> Result<Value, anyhow::Error> {
    let reading = locate_grid_frame(state, session_key, opts.frame_id, deadline, diag).await?;
    assemble_grid(state, session_key, reading, opts, deadline, diag).await
}

/// 把一次 `GridReading` 拼成对外回包。
///
/// 拆出来是为了让 `pick` 在点击后**复用同一份拼装逻辑**（含轮次自增与截图），
/// 保证 `grid` 与 `pick.grid` 两个入口的字段完全同构 —— 调用方不必写两套解析。
async fn assemble_grid(
    state: &AppState,
    session_key: &str,
    reading: GridReading,
    opts: &GridOptions,
    deadline: Instant,
    diag: &mut Vec<Value>,
) -> Result<Value, anyhow::Error> {
    let GridReading {
        frame,
        frame_id,
        payload,
    } = reading;
    let visible = payload
        .get("visible")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let expired = payload
        .get("expired")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("none")
        .to_string();

    if expired {
        return Err(anyhow!(GridFailure {
            code: "challenge_no_panel",
            message: "图像面板已过期（Verification challenge expired）".to_string(),
            hint: "面板有效期约两分钟：立刻用 `atb challenge grid --restart` 重新勾选并继续，或 `atb challenge auto`".to_string(),
        }));
    }
    if !visible || kind != "image-grid" {
        return Err(anyhow!(GridFailure {
            code: "challenge_no_panel",
            message: format!(
                "bframe 里没有可见的图像面板（kind={kind}, visible={visible}）"
            ),
            hint: "面板没弹出来时 `atb challenge grid --restart` 会先点一次勾选框再读；也可以 `atb challenge auto`".to_string(),
        }));
    }

    let mut warnings: Vec<Value> = Vec::new();
    let tiles = build_tiles(&payload, &frame, &mut warnings);
    if tiles.is_empty() {
        return Err(anyhow!(GridFailure {
            code: "challenge_grid_unavailable",
            message: "面板可见但一格都没读到（#rc-imageselect 里没有 .rc-imageselect-tile）"
                .to_string(),
            hint: "面板可能正在换图，重试一次；持续失败请附 `atb challenge grid --no-shot` 的完整回包反馈"
                .to_string(),
        }));
    }
    let verify = build_anchor(payload.get("verify"), &frame, &mut warnings);
    let reload = build_anchor(payload.get("reload"), &frame, &mut warnings);

    let tab_id = session_key.rsplit(':').next().unwrap_or("tab").to_string();
    let round = next_grid_round(&format!("{session_key}|{}", frame.url));
    let shot = if opts.shot {
        capture_panel(
            state,
            session_key,
            &frame,
            &ShotSpec {
                tab_id: &tab_id,
                scale: opts.shot_scale,
                round,
                dir: opts.shot_dir.as_deref(),
            },
            deadline,
            &mut warnings,
        )
        .await
    } else {
        None
    };

    Ok(json!({
        "action": "grid",
        "ok": true,
        "vendor": payload.get("vendor").cloned().unwrap_or(json!("recaptcha")),
        "kind": kind,
        "prompt": payload.get("prompt").cloned().unwrap_or(Value::Null),
        "prompt_lines": payload.get("prompt_lines").cloned().unwrap_or(json!([])),
        "keyword": payload.get("keyword").cloned().unwrap_or(Value::Null),
        "rows": payload.get("rows").cloned().unwrap_or(Value::Null),
        "cols": payload.get("cols").cloned().unwrap_or(Value::Null),
        "tiles": tiles,
        "images_ready": payload.get("images_ready").cloned().unwrap_or(Value::Null),
        "selected": payload.get("selected").cloned().unwrap_or(json!([])),
        "verify": verify,
        "verify_text": payload.get("verify_text").cloned().unwrap_or(Value::Null),
        "verify_disabled": payload.get("verify_disabled").cloned().unwrap_or(Value::Null),
        "reload": reload,
        "error_bar": payload.get("error_bar").cloned().unwrap_or(Value::Null),
        "error_kind": payload.get("error_kind").cloned().unwrap_or(Value::Null),
        "expired": false,
        "round": round,
        "frame": {
            "frame_id": frame_id,
            "node_id": frame.node_id,
            "url": frame.url.chars().take(200).collect::<String>(),
            "quad": frame.quad,
            "rect": {
                "x": round1(frame.quad[0]),
                "y": round1(frame.quad[1]),
                "w": round1(frame.width),
                "h": round1(frame.height),
            },
        },
        "shot": shot,
        "warnings": warnings,
        "diag": if diag.is_empty() { json!([]) } else { json!(diag) },
    }))
}

/// `--restart`：面板没弹出来时先点一次勾选框，把面板重新拉起来。
///
/// 只做「点一次 + 等 900ms」，不做完整的 `challenge_auto_solve`：后者会带着
/// 十几秒的预算去重试点击、还会顺带写一堆诊断，在这里既慢又会污染 grid 的 diag。
async fn restart_panel(
    state: &AppState,
    session_key: &str,
    deadline: Instant,
    diag: &mut Vec<Value>,
) -> bool {
    if deadline_left(deadline).is_none() {
        return false;
    }
    let (frames, mut probe_diag, _) = challenge_frames(state, session_key, deadline).await;
    diag.append(&mut probe_diag);
    let anchor = frames.iter().find(|frame| is_anchor_frame(&frame.url));
    let Some(anchor) = anchor else {
        diag.push(json!({ "step": "restart", "reason": "no_anchor_frame" }));
        return false;
    };
    let (lx, ly) = challenge_click_point(anchor);
    // 单次点击的超时取「剩余预算」和 600ms 的较小值：勾选框点不动就立刻放弃，
    // 别把整个 restart 拖到面板已经过期。
    let click_timeout = deadline_left(deadline)
        .map(|left| left.min(Duration::from_millis(600)))
        .unwrap_or_else(|| Duration::from_millis(600));
    if let Err(err) =
        challenge_click_widget(state, session_key, anchor, lx, ly, click_timeout, diag).await
    {
        diag.push(json!({
            "step": "restart",
            "reason": "checkbox_click_failed",
            "error": err.to_string(),
        }));
        return false;
    }
    let wait = GRID_RESTART_WAIT.min(deadline.saturating_duration_since(Instant::now()));
    tokio::time::sleep(wait).await;
    true
}

pub(crate) async fn challenge_grid_value(
    state: &AppState,
    session_key: &str,
    opts: GridOptions,
) -> Value {
    let started = Instant::now();
    let deadline = started + opts.timeout;
    let mut diag: Vec<Value> = Vec::new();
    match read_grid(state, session_key, &opts, deadline, &mut diag).await {
        Ok(mut value) => {
            value["elapsed_ms"] = json!(started.elapsed().as_millis() as u64);
            value
        }
        Err(err) => {
            if let Some(failure) = failure_of(&err) {
                let restartable = matches!(
                    failure.code,
                    "challenge_no_panel" | "challenge_frame_not_found"
                );
                if restartable
                    && opts.restart
                    && restart_panel(state, session_key, deadline, &mut diag).await
                {
                    {
                        match read_grid(state, session_key, &opts, deadline, &mut diag).await {
                            Ok(mut value) => {
                                value["restarted"] = json!(true);
                                value["elapsed_ms"] = json!(started.elapsed().as_millis() as u64);
                                return value;
                            }
                            Err(retry) => {
                                let failure = failure_of(&retry);
                                let mut value = match failure {
                                    Some(failure) => grid_failure_value("grid", failure, &diag),
                                    None => grid_failure_value(
                                        "grid",
                                        &GridFailure {
                                            code: "challenge_grid_unavailable",
                                            message: retry.to_string(),
                                            hint: "重试一次；持续失败请附完整回包反馈".to_string(),
                                        },
                                        &diag,
                                    ),
                                };
                                value["restarted"] = json!(true);
                                value["elapsed_ms"] = json!(started.elapsed().as_millis() as u64);
                                return value;
                            }
                        }
                    }
                }
                let mut value = grid_failure_value("grid", failure, &diag);
                value["elapsed_ms"] = json!(started.elapsed().as_millis() as u64);
                return value;
            }
            let failure = GridFailure {
                code: "challenge_grid_unavailable",
                message: err.to_string(),
                hint: "重试一次；持续失败请附 `atb challenge grid --no-shot` 的完整回包反馈"
                    .to_string(),
            };
            let mut value = grid_failure_value("grid", &failure, &diag);
            value["elapsed_ms"] = json!(started.elapsed().as_millis() as u64);
            value
        }
    }
}

/// 在 bframe 的局部坐标上发一次「可信点击」。
///
/// 轨迹只有两跳（微移 → 落点），比 `challenge_click_widget` 那套「从组件外滑入」
/// 短得多：那套是给 Turnstile 勾选框用的，靠 mouseenter 把组件从静态渲染切成可交互；
/// 图像格子是普通 `<td>`，收到一次完整的 mousedown/mouseup 就够，多余的轨迹只会
/// 把「9 格 0.8 秒」拖成「9 格 3 秒」，而面板总共只有两分钟。
async fn click_local(
    state: &AppState,
    session_key: &str,
    frame: &ChallengeFrame,
    lx: f64,
    ly: f64,
    deadline: Instant,
) -> Result<u64> {
    const MOUSE: &str = "Input.dispatchMouseEvent";
    let started = Instant::now();
    let ((sx, sy), _) = frame.to_screen_clamped(lx, ly);
    let ((ax, ay), _) = frame.to_screen_clamped(lx - 10.0, ly - 6.0);
    let step = |left: Duration| left.min(Duration::from_millis(600));
    let Some(left) = deadline_left(deadline) else {
        return Err(anyhow!("点击预算耗尽"));
    };
    cdp_call(
        state,
        session_key,
        MOUSE,
        json!({ "type": "mouseMoved", "x": ax, "y": ay, "button": "none", "buttons": 0, "pointerType": "mouse" }),
        step(left),
    )
    .await?
    .into_ok(MOUSE)?;
    cdp_call(
        state,
        session_key,
        MOUSE,
        json!({ "type": "mouseMoved", "x": sx, "y": sy, "button": "none", "buttons": 0, "pointerType": "mouse" }),
        step(left),
    )
    .await?
    .into_ok(MOUSE)?;
    cdp_call(
        state,
        session_key,
        MOUSE,
        json!({ "type": "mousePressed", "x": sx, "y": sy, "button": "left", "buttons": 1, "clickCount": 1, "pointerType": "mouse" }),
        step(left),
    )
    .await?
    .into_ok(MOUSE)?;
    tokio::time::sleep(GRID_PRESS_HOLD).await;
    cdp_call(
        state,
        session_key,
        MOUSE,
        json!({ "type": "mouseReleased", "x": sx, "y": sy, "button": "left", "buttons": 0, "clickCount": 1, "pointerType": "mouse" }),
        step(left),
    )
    .await?
    .into_ok(MOUSE)?;
    Ok(started.elapsed().as_millis() as u64)
}

/// 校验并归一化调用方给的格号。
///
/// 三种坏输入分开报：0 / 越界 / 重复。合成一条「参数错误」会让调用方分不清
/// 「是不是格子已经换了一批（总数变少）」，而这一步恰好最需要区分。
fn validate_tiles(tiles: &[u32], total: u32) -> Result<(), GridFailure> {
    if tiles.len() > 16 {
        return Err(GridFailure {
            code: "challenge_pick_out_of_range",
            message: format!("一次最多点 16 格，传入 {} 个", tiles.len()),
            hint: "分两次 pick 即可".to_string(),
        });
    }
    for tile in tiles {
        if *tile == 0 {
            return Err(GridFailure {
                code: "challenge_pick_out_of_range",
                message: "格号从 1 开始，不接受 0".to_string(),
                hint: "用 `atb challenge grid` 回包里的 tiles[].index".to_string(),
            });
        }
        if *tile > total {
            return Err(GridFailure {
                code: "challenge_pick_out_of_range",
                message: format!("格号 {tile} 超出当前面板范围（共 {total} 格）"),
                hint: "面板可能刚换过一批图，重新 `atb challenge grid` 拿最新格号".to_string(),
            });
        }
    }
    let mut seen = HashSet::new();
    for tile in tiles {
        if !seen.insert(*tile) {
            return Err(GridFailure {
                code: "challenge_pick_out_of_range",
                message: format!("格号 {tile} 重复"),
                hint: "每个格子只点一次，重复点会把它取消选中".to_string(),
            });
        }
    }
    Ok(())
}

/// `pick` 的实际执行体。
pub(crate) async fn challenge_pick_value(
    state: &AppState,
    session_key: &str,
    opts: PickOptions,
) -> Value {
    let started = Instant::now();
    let deadline = started + opts.timeout;
    let mut diag: Vec<Value> = Vec::new();
    let grid_opts = GridOptions {
        frame_id: None,
        // pick 只在自己要回读时才截图，别为了算坐标白截一张。
        shot: opts.shot,
        shot_dir: opts.shot_dir.clone(),
        shot_scale: opts.shot_scale,
        restart: false,
        timeout: opts.timeout,
    };

    // 1. 先读一次面板：既拿坐标，也顺手校验格号是否还对得上。
    let before = match locate_grid_frame(state, session_key, None, deadline, &mut diag).await {
        Ok(reading) => reading,
        Err(err) => {
            let failure = failure_of(&err).cloned_failure().unwrap_or(GridFailure {
                code: "challenge_grid_unavailable",
                message: err.to_string(),
                hint: "先 `atb challenge grid` 确认面板还在".to_string(),
            });
            let mut value = grid_failure_value("pick", &failure, &diag);
            value["elapsed_ms"] = json!(started.elapsed().as_millis() as u64);
            return value;
        }
    };

    let total = before
        .payload
        .get("tiles")
        .and_then(Value::as_array)
        .map(|list| list.len() as u32)
        .unwrap_or(0);
    if let Err(failure) = validate_tiles(&opts.tiles, total) {
        let mut value = grid_failure_value("pick", &failure, &diag);
        value["elapsed_ms"] = json!(started.elapsed().as_millis() as u64);
        return value;
    }

    // 2. 逐格点击。任何一次失败都立刻停：后续格子会点在错位的元素上，
    //    比「少点一格」更糟（可能误取消已选中的格子）。
    let mut clicked: Vec<Value> = Vec::new();
    let mut click_error: Option<String> = None;
    if !opts.tiles.is_empty() {
        let Some(local) = before.payload.get("tiles").and_then(Value::as_array) else {
            let failure = GridFailure {
                code: "challenge_grid_unavailable",
                message: "面板回包缺少 tiles 数组".to_string(),
                hint: "重试一次 `atb challenge grid`".to_string(),
            };
            let mut value = grid_failure_value("pick", &failure, &diag);
            value["elapsed_ms"] = json!(started.elapsed().as_millis() as u64);
            return value;
        };
        for (position, index) in opts.tiles.iter().enumerate() {
            let Some(tile) = local
                .iter()
                .find(|tile| tile.get("index").and_then(Value::as_u64) == Some(u64::from(*index)))
            else {
                click_error = Some(format!("第 {index} 格在最新面板里找不到"));
                break;
            };
            let lx = tile.get("x").and_then(Value::as_f64).unwrap_or(0.0);
            let ly = tile.get("y").and_then(Value::as_f64).unwrap_or(0.0);
            match click_local(state, session_key, &before.frame, lx, ly, deadline).await {
                Ok(ms) => {
                    let page = to_page(&before.frame, lx, ly, &mut Vec::new());
                    clicked.push(json!({
                        "index": index,
                        "page": { "x": page["x"], "y": page["y"] },
                        "trusted": true,
                        "ms": ms,
                    }));
                }
                Err(err) => {
                    click_error = Some(format!("第 {index} 格点击失败：{err}"));
                    break;
                }
            }
            if position + 1 < opts.tiles.len() {
                let wait = GRID_CLICK_GAP.min(deadline.saturating_duration_since(Instant::now()));
                if wait.is_zero() {
                    click_error = Some("点击预算耗尽，剩余格子未点".to_string());
                    break;
                }
                tokio::time::sleep(wait).await;
            }
        }
    }

    // 3. 要不要立刻提交。`confirm` 比「点完立刻 verify」多等一点：
    //    reCAPTCHA 在最后一次点击后还会异步换图/更新计数，提交太早会被判「没选完」。
    let mut verify_clicked = false;
    if opts.verify && click_error.is_none() {
        if let Some(verify) = before.payload.get("verify") {
            let lx = verify.get("x").and_then(Value::as_f64).unwrap_or(0.0);
            let ly = verify.get("y").and_then(Value::as_f64).unwrap_or(0.0);
            if lx > 0.0 && ly > 0.0 {
                match click_local(state, session_key, &before.frame, lx, ly, deadline).await {
                    Ok(_) => verify_clicked = true,
                    Err(err) => click_error = Some(format!("点击 VERIFY 失败：{err}")),
                }
            } else {
                click_error = Some("面板回包没有可用的 VERIFY 坐标".to_string());
            }
        } else {
            click_error = Some("面板里找不到 VERIFY 按钮".to_string());
        }
        // 这里**不**盲等：结论由下面 4. 的 settle 轮询来定。
        // 旧实现固定等 120ms 再查一次，实测把「已通过」读成 outcome:"failed"
        // （token 在 ~2s 后才下发），调用方于是白重试一轮。
    } else if !opts.tiles.is_empty() {
        // 只点格子不提交时也要给页面一点反应时间，否则回读到的还是点击前的图。
        let wait =
            secs(opts.confirm_ms / 1000.0).min(deadline.saturating_duration_since(Instant::now()));
        tokio::time::sleep(wait).await;
    }

    // 4. 提交了才去问「过没过」：status 要往主框架注入一次脚本，不提交时纯属浪费。
    let mut status = Value::Null;
    let mut passed = false;
    if verify_clicked {
        // 提交后轮询结论：拿到 token（或已离开挑战页）立刻返回，最多等 settle 窗口。
        // 间隔 250ms 是实测的折中 —— 面板换图约 300ms、下发 token 约 1–2s。
        let settle_deadline = (Instant::now() + secs(opts.settle_ms / 1000.0)).min(deadline);
        while let Some(left) = deadline_left(settle_deadline) {
            match challenge_page_call(
                state,
                session_key,
                json!({ "action": "status" }),
                None,
                left.min(Duration::from_millis(900)),
            )
            .await
            {
                Ok(payload) => {
                    let ready = payload
                        .get("token_ready")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let detected = payload
                        .get("detected")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    status = json!({
                        "token_ready": ready,
                        "detected": detected,
                        "need_human": payload.get("need_human").cloned().unwrap_or(Value::Null),
                    });
                    if ready || !detected {
                        passed = true;
                        break;
                    }
                }
                Err(err) => {
                    diag.push(json!({ "step": "status", "error": err.to_string() }));
                    break;
                }
            }
            let remaining = settle_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            tokio::time::sleep(remaining.min(Duration::from_millis(250))).await;
        }
    }

    // 5. 回读新面板。默认开启：调用方一轮只需要一次调用，这正是「快」的关键。
    let mut grid = Value::Null;
    let mut outcome = "grid";
    if opts.with_grid {
        match locate_grid_frame(state, session_key, None, deadline, &mut diag).await {
            Ok(reading) => {
                match assemble_grid(state, session_key, reading, &grid_opts, deadline, &mut diag)
                    .await
                {
                    Ok(value) => {
                        let error_bar = value
                            .get("error_bar")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        if passed {
                            outcome = "passed";
                        } else if verify_clicked && error_bar.is_some() {
                            outcome = "failed";
                        } else if verify_clicked {
                            outcome = "pending";
                        } else {
                            outcome = "grid";
                        }
                        grid = value;
                    }
                    Err(err) => {
                        let code = failure_of(&err)
                            .map(|failure| failure.code)
                            .unwrap_or("challenge_grid_unavailable");
                        // 先看 passed：**通过之后 bframe 会自己消失**，
                        // 这里读不到面板恰恰是成功的正常表现。旧顺序会把
                        // 「过了」误报成 expired，调用方于是白跑一轮。
                        if passed {
                            outcome = "passed";
                        } else if matches!(code, "challenge_no_panel" | "challenge_frame_not_found")
                        {
                            // 面板整个消失（bframe 都没了）与「面板过期但 DOM 还在」
                            // 对调用方是同一件事：这一轮的点选作废，需要重开一次。
                            outcome = "expired";
                        }
                        diag.push(json!({ "step": "grid-after-pick", "error": err.to_string() }));
                    }
                }
            }
            Err(err) => {
                if passed {
                    outcome = "passed";
                } else if matches!(
                    failure_of(&err).map(|failure| failure.code),
                    Some("challenge_no_panel" | "challenge_frame_not_found")
                ) {
                    outcome = "expired";
                }
                diag.push(json!({ "step": "grid-after-pick", "error": err.to_string() }));
            }
        }
    } else if passed {
        outcome = "passed";
    } else if verify_clicked {
        outcome = "pending";
    }

    let ok = click_error.is_none();
    let mut value = json!({
        "action": "pick",
        "ok": ok,
        "clicked": clicked,
        "verify_clicked": verify_clicked,
        "outcome": outcome,
        "status": status,
        "grid": grid,
        "elapsed_ms": started.elapsed().as_millis() as u64,
    });
    if let Some(error) = click_error {
        value["error"] = json!(error);
        value["error_code"] = json!("challenge_pick_click_failed");
        value["hint"] = json!("面板可能刚换过一批图：重新 `atb challenge grid` 后按最新格号再点");
    }
    if !diag.is_empty() {
        value["diag"] = json!(diag);
    }
    value
}

/// 把 `&GridFailure` 从 `anyhow::Error` 里复制出来。
///
/// `anyhow::Error` 只能借用内部值，而下面几个分支要在 `Err` 被消费之后继续用
/// failure 的字段（`code` / `message` / `hint` 都是 `&'static str` 或 `String`，
/// 复制成本可以忽略）。
trait CloneFailure {
    fn cloned_failure(self) -> Option<GridFailure>;
}

impl CloneFailure for Option<&GridFailure> {
    fn cloned_failure(self) -> Option<GridFailure> {
        self.map(|failure| GridFailure {
            code: failure.code,
            message: failure.message.clone(),
            hint: failure.hint.clone(),
        })
    }
}

/// `challenge grid` / `challenge pick` 的入口分派。
///
/// 放在这里而不是 `challenge.rs`：那条文件已经背着 1700 行等待状态机，
/// 参数映射再塞进去就彻底读不动了。两边共享同一个 `ChallengeRequest`（契约在
/// `challenge.rs` 顶部），因此这里只做「字段 → 选项」的纯映射，不做任何决策。
pub(crate) async fn challenge_grid_dispatch(
    state: &AppState,
    session_key: &str,
    req: &ChallengeRequest,
    action: &str,
) -> Value {
    let shot_scale = req
        .shot_scale
        .unwrap_or_else(crate::settings::challenge_grid_shot_scale)
        .clamp(1.0, 4.0);
    let shot = req
        .shot
        .unwrap_or_else(crate::settings::challenge_grid_shot);
    let timeout_sec = req
        .timeout
        .unwrap_or_else(crate::settings::challenge_grid_timeout_sec)
        .clamp(1.0, 60.0);
    let timeout = secs(timeout_sec);
    let shot_dir = req
        .shot_dir
        .clone()
        .map(|dir| dir.trim().to_string())
        .filter(|dir| !dir.is_empty());

    if action == "pick" {
        let tiles = req.tiles.clone().unwrap_or_default();
        let verify = req.verify.unwrap_or(false);
        if tiles.is_empty() && !verify {
            // CLI 侧已经拦过一次，这里再拦一次是防线而不是重复：
            // 任何直接打 HTTP 的调用方（脚本、别的 agent）都可能漏掉这一步，
            // 而「什么都不点的 pick」会白白消耗一次面板有效期。
            return json!({
                "action": "pick",
                "ok": false,
                "error": "pick 至少需要 tiles 或 verify 之一",
                "error_code": "challenge_pick_nothing",
                "hint": "点格子：`--tiles 1,6`；只提交：`--verify`",
                "retryable": false,
            });
        }
        let opts = PickOptions {
            tiles,
            verify,
            confirm_ms: req
                .confirm_ms
                .unwrap_or_else(crate::settings::challenge_pick_confirm_ms),
            settle_ms: crate::settings::challenge_pick_settle_ms(),
            with_grid: req.with_grid.unwrap_or(true),
            shot,
            shot_dir,
            shot_scale,
            timeout,
        };
        return challenge_pick_value(state, session_key, opts).await;
    }

    let opts = GridOptions {
        frame_id: req.frame_id,
        shot,
        shot_dir,
        shot_scale,
        restart: req.restart.unwrap_or(false),
        timeout,
    };
    challenge_grid_value(state, session_key, opts).await
}

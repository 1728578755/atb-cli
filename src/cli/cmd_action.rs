use super::*;
#[allow(unused_imports)]
use clap::{Args, Parser, Subcommand};

pub(crate) fn run_action_command(op: &str, args: ActionArgs, is_async: bool) -> Result<()> {
    if args.target.is_none() && op != "scroll" {
        // 文案必须和预检一致：`text=` 是 Playwright 语法，preflight 必然拒绝，
        // 旧文案却写着「支持 text=可见文本」，用户照着写只会拿到 invalid_selector。
        return Err(usage_err!(
            "{op}: 需要 target（CSS 选择器；按可见文本定位请先 find --text '<文本>' 再用其结果）"
        ));
    }
    let mut params = json!({});
    if let Some(index) = args.index {
        params["index"] = json!(index);
    }
    if let Some(value) = args.value {
        params["value"] = json!(value);
    }
    if let Some(label) = args.label {
        params["label"] = json!(label);
    }
    if let Some(dy) = args.dy {
        params["dy"] = json!(dy);
    }
    if let Some(to) = args.to {
        params["to"] = json!(to);
    }
    let payload = json!({
        "op": op,
        "target": args.target,
        "params": params,
        "frame_id": args.frame,
        "switch_tab_id": args.tab,
        "browser": args.browser,
        "profile": args.profile,
        "timeout": args.timeout,
    });
    // P0-01 / P1-1：dry-run + async 必须在 ensure_server()/HTTP 之前短路。
    if async_dry_run_plan(op, &payload, is_async)? {
        return Ok(());
    }
    ensure_server()?;
    if is_async {
        print_json(submit_job(op, payload)?);
    } else {
        dispatch_page(
            op,
            "/action",
            payload,
            args.tab.as_deref(),
            args.browser.as_deref(),
            args.profile.as_deref(),
            http_budget(args.timeout),
        )?;
    }
    Ok(())
}

/// 解析 `challenge click --at x,y` 的坐标。
///
/// 只接受非负数字：页面视口坐标不可能是负的，负值基本是把窗口坐标/屏幕坐标混进来了。
pub(crate) fn parse_point(raw: &str) -> Result<[f64; 2]> {
    let parts: Vec<&str> = raw.split(',').map(str::trim).collect();
    // `--at 1,2,3` 以前静默忽略第三段；`inf`/`nan` 能通过 `>= 0.0` 校验，
    // 随后被 `json!` 序列化成 null 下发（P2-34）。
    if parts.len() != 2 {
        return Err(usage_err!(
            "--at 需要正好两个数字（x,y），当前给了 {} 段：{raw}",
            parts.len()
        ));
    }
    let parse = |value: &str| {
        value
            .parse::<f64>()
            .ok()
            .filter(|number| number.is_finite() && *number >= 0.0)
    };
    match (parse(parts[0]), parse(parts[1])) {
        (Some(x), Some(y)) => Ok([x, y]),
        _ => Err(usage_err!(
            "--at 需要 `x,y` 两个非负有限数字（页面视口坐标），例如 --at 63,313；坐标可用 `atb challenge widget` 获取"
        )),
    }
}

/// 解析 `challenge pick --tiles`：容错 `1,6` / `1 6` / `[1,6]` / `1，6`（中文逗号）。
///
/// 只做本地能立刻判死的检查：非数字、0、重复、超过 16 个。格号是否越界取决于
/// 面板是 3×3 还是 4×4，交给 daemon 回 `challenge_pick_out_of_range`。
pub(crate) fn parse_tiles(raw: &str) -> Result<Vec<u32>> {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(trimmed);
    let normalized = inner.replace('，', ",");
    let mut tiles: Vec<u32> = Vec::new();
    for token in normalized.split(|ch: char| ch == ',' || ch.is_whitespace()) {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        let index = token.parse::<u32>().map_err(|_| {
            usage_failure(
                "challenge_pick_bad_tiles",
                format!("challenge pick --tiles: 无法解析格号 `{raw}`（格号从 1 开始）"),
                "--tiles 用逗号或空格分隔，例如 `--tiles 1,6`、`--tiles \"1 6\"` 或 `--tiles \"[1,6]\"`",
            )
        })?;
        if index == 0 {
            return Err(usage_failure(
                "challenge_pick_bad_tiles",
                format!("challenge pick --tiles: 格号从 1 开始，收到 0（原始输入 `{raw}`）"),
                "3×3 面板用 1–9，4×4 用 1–16；先 `atb challenge grid` 拿到每个格号",
            ));
        }
        tiles.push(index);
    }
    if tiles.len() > 16 {
        return Err(usage_failure(
            "challenge_pick_bad_tiles",
            format!(
                "challenge pick --tiles: 最多 16 个格号，收到 {} 个（原始输入 `{raw}`）",
                tiles.len()
            ),
            "只列这一轮要点的格号；一次点不完可以分多次 pick",
        ));
    }
    let mut duplicate = None;
    for (position, index) in tiles.iter().enumerate() {
        if tiles[..position].contains(index) {
            duplicate = Some(*index);
            break;
        }
    }
    if let Some(index) = duplicate {
        return Err(usage_failure(
            "challenge_pick_bad_tiles",
            format!("challenge pick --tiles: 格号 {index} 重复（原始输入 `{raw}`）"),
            "每个格号只写一次；重复点同一格会让面板状态不可预期",
        ));
    }
    Ok(tiles)
}

pub(crate) fn cmd_mouse_click(args: MouseClickCommandArgs, is_async: bool) -> Result<()> {
    let point = args.at.as_deref().map(parse_point).transpose()?;
    let target = match (&args.target, point) {
        (Some(target), None) => {
            let target = target.trim();
            if target.is_empty() {
                return Err(usage_err!(
                    "mouse-click: <target> 不能为空（或改用 --at x,y 按坐标点击）"
                ));
            }
            target.to_string()
        }
        (None, Some(_)) => String::new(),
        (Some(_), Some(_)) => {
            return Err(usage_failure(
                "unsupported_combination",
                "mouse-click 的 <target> 与 --at 不能同时使用：一个是元素目标，一个是页面坐标",
                "只留一个：元素用 `<target>`（CSS / @e），坐标用 `--at x,y`",
            ))
        }
        (None, None) => {
            return Err(usage_failure(
                "invalid_argument",
                "mouse-click: 需要 <target>（CSS / @e）或 --at x,y",
                "按坐标点击：atb mouse-click --at 1220,576；坐标可用 `atb challenge widget` 或测量元素 rect 得到",
            ))
        }
    };
    // 坐标点击直接派发 Input.* 到页面视口，没有 frame 级实现（与 daemon 侧同一口径，
    // 但在这里就拦住，避免先起 daemon 再报错）。
    if let (Some([x, y]), Some(_)) = (point, args.frame) {
        return Err(usage_failure(
            "unsupported_combination",
            format!(
                "mouse-click --at {x},{y} 不支持 --frame：真实鼠标事件只能打在主框架的当前视口"
            ),
            "去掉 --frame；子 frame 内的坐标需要用主框架视口坐标（或先用 frames 确认偏移）",
        ));
    }
    let mut payload = json!({
        "target": target,
        "switch_tab_id": args.tab,
        "browser": args.browser,
        "profile": args.profile,
        "monitor": args.monitor,
        "wait_js": args.wait_js,
        "wait_timeout": args.wait_timeout,
        "wait_interval": args.wait_interval,
        "timeout": args.timeout,
        "frame_id": args.frame,
    });
    if let Some([x, y]) = point {
        // 坐标走独立的 `point` 字段：`target` 留空，daemon 见到 point 就跳过元素解析。
        payload["point"] = json!([x, y]);
    }
    if async_dry_run_plan("mouse-click", &payload, is_async)? {
        return Ok(());
    }
    ensure_server()?;
    if is_async {
        print_json(submit_job("mouse-click", payload)?);
    } else {
        dispatch_page(
            "mouse-click",
            "/mouse-click",
            payload,
            args.tab.as_deref(),
            args.browser.as_deref(),
            args.profile.as_deref(),
            http_budget(args.timeout + args.wait_timeout),
        )?;
    }
    Ok(())
}

/// 把 `wait --until '<kind>:<value>'` 折进既有的 selector / text / js 三选一。
///
/// 不做新协议：`--until` 只是「条件等待」的合并写法，daemon / 页面脚本一行不改，
/// 因此 `--until` 与对应的专用开关是**完全等价**的。返回 `Ok(None)` 表示没给。
pub(crate) fn parse_until(raw: &str) -> Result<Option<(&'static str, String)>> {
    let text = raw.trim();
    if text.is_empty() {
        return Err(usage_failure(
            "invalid_argument",
            "wait --until 不能为空",
            "写法：--until 'js:<表达式>' / --until 'selector:<CSS>' / --until 'text:<文本>'",
        ));
    }
    // 只有明确前缀才拆分；否则整串按 JS 表达式处理（`!document.querySelector(...)` 这类
    // 裸表达式最常见，加前缀反而多余）。
    for (prefix, kind) in [("selector:", "selector"), ("text:", "text"), ("js:", "js")] {
        if let Some(value) = text.strip_prefix(prefix) {
            let value = value.trim();
            if value.is_empty() {
                return Err(usage_failure(
                    "invalid_argument",
                    format!("wait --until {prefix}<...> 的取值不能为空"),
                    "例如 --until 'selector:.result' / --until 'js:!!window.done'",
                ));
            }
            return Ok(Some((kind, value.to_string())));
        }
    }
    Ok(Some(("js", text.to_string())))
}

/// `wait` 合并后的条件：selector / text / js 三选一 + 生效轮询间隔（秒）。
///
/// 单独命名而不是写四元组：四个 `Option` 排在一起时调用方极易把 text 和 js 顺序
/// 传反，而且 clippy 会判 `type_complexity`。
#[derive(Debug, Default)]
pub(crate) struct WaitCondition {
    pub(crate) selector: Option<String>,
    pub(crate) text: Option<String>,
    pub(crate) js: Option<String>,
    pub(crate) interval: Option<f64>,
}

/// `--until` 与 `--selector/--text/--js` 同时给出时的冲突判定。
///
/// 两者最终都会落到同一个条件上；静默让其中一个赢，调用方会以为另一个也生效了。
/// 因此只要两边都给了就判用法错误，并给出「只留一个」的下一步。
fn merge_wait_condition(args: &WaitArgs) -> Result<WaitCondition> {
    // `parse_until` 自带 `Option`（空串/缺省都返回 None），这里再包一层会变成
    // `Option<Option<_>>`；直接按「有 --until 就解析」展开。
    let until = match args.until.as_deref() {
        Some(raw) => parse_until(raw)?,
        None => None,
    };
    // `--poll` 是 --interval 的毫秒写法；同时给两个值时不能猜谁优先。
    let interval = match (args.poll, args.interval) {
        (Some(ms), secs) if secs != 0.1 => {
            return Err(usage_failure(
                "unsupported_combination",
                format!(
                    "wait 的 --poll（{ms}ms）与 --interval（{secs}s）不能同时使用：二者是同一个参数"
                ),
                "--poll 是毫秒写法（250 = 0.25s）；只留一个，或二选一后重试",
            ));
        }
        (Some(ms), _) => {
            if !ms.is_finite() || ms < 0.0 {
                return Err(usage_failure(
                    "invalid_number",
                    format!("wait --poll 必须是 ≥0 的毫秒数（收到 {ms}）"),
                    "例如 --poll 250；它会换算成 --interval 0.25",
                ));
            }
            Some(ms / 1000.0)
        }
        (None, secs) => Some(secs),
    };
    let Some((kind, value)) = until else {
        return Ok(WaitCondition {
            selector: args.selector.clone(),
            text: args.text.clone(),
            js: args.js.clone(),
            interval,
        });
    };
    let conflict = match kind {
        "selector" => args.selector.is_some(),
        "text" => args.text.is_some(),
        _ => args.js.is_some(),
    };
    if conflict || args.selector.is_some() || args.text.is_some() || args.js.is_some() {
        return Err(usage_failure(
            "unsupported_combination",
            "--until 与 --selector / --text / --js 是同一组条件，不能同时使用",
            "只留一种写法：例如把 `--js X` 换成 `--until 'js:X'`，不要两个都给",
        ));
    }
    let mut merged = WaitCondition {
        interval,
        ..Default::default()
    };
    match kind {
        "selector" => merged.selector = Some(value),
        "text" => merged.text = Some(value),
        _ => merged.js = Some(value),
    }
    Ok(merged)
}

pub(crate) fn cmd_wait(args: WaitArgs, is_async: bool) -> Result<()> {
    let WaitCondition {
        selector,
        text,
        js,
        interval,
    } = merge_wait_condition(&args)?;
    let payload = json!({
        "selector": selector,
        "text": text,
        "js": js,
        "visible": args.visible,
        "timeout": args.timeout,
        "interval": interval,
        "frame_id": args.frame,
        "switch_tab_id": args.tab,
        "browser": args.browser,
        "profile": args.profile,
        // A10：0 = 用户写了不带值的 --dom-stable / --network-idle，由 daemon
        // 按 ATB_WAIT_DOM_STABLE_MS / ATB_SCREENSHOT_NETWORK_IDLE_MS 取默认值。
        "dom_stable": args.dom_stable,
        "network_idle": args.network_idle,
    });
    // P0-01 / P1-1：dry-run + async 必须在 ensure_server()/HTTP 之前短路。
    if async_dry_run_plan("wait", &payload, is_async)? {
        return Ok(());
    }
    // 同步 dry-run：wait 的条件与预算全在本地可判定，没有必须问 daemon 的东西
    // （目标解析最多决定「打在哪个标签」，计划里如实写成未解析即可）。
    // 以前走 `dispatch_page` 的 /multi 分支，会先 ensure_server() 把 daemon 拉起来 ——
    // 一个只读计划不该有冷启动副作用。
    if DRY_RUN.load(Ordering::Relaxed) {
        print_json(wait_plan(&payload));
        return Ok(());
    }
    ensure_server()?;
    if is_async {
        print_json(submit_job("wait", payload)?);
    } else {
        dispatch_page(
            "wait",
            "/wait",
            payload,
            args.tab.as_deref(),
            args.browser.as_deref(),
            args.profile.as_deref(),
            http_budget(args.timeout),
        )?;
    }
    Ok(())
}

/// `wait --dry-run` 的本地计划：条件、预算、优先级全在 payload 里，不需要 daemon。
///
/// 字段与真实回包同形（`condition` / `mode_used` / `timeout` / `interval`），
/// Agent 用 dry-run 校准字段后直接执行不会解析失败（P2-30）。`resolved:false`
/// 如实说明「目标标签页没有解析」——那一步本来就需要 daemon 往返。
fn wait_plan(payload: &Value) -> Value {
    // 与 daemon 侧 `wait_value` 同一优先级，只用于计划展示。
    let (mode_used, condition) = if payload.get("js").is_some_and(|v| !v.is_null()) {
        ("js", payload.get("js").cloned().unwrap_or(Value::Null))
    } else if payload.get("selector").is_some_and(|v| !v.is_null()) {
        (
            "selector",
            payload.get("selector").cloned().unwrap_or(Value::Null),
        )
    } else if payload.get("text").is_some_and(|v| !v.is_null()) {
        ("text", payload.get("text").cloned().unwrap_or(Value::Null))
    } else if payload.get("dom_stable").is_some_and(|v| !v.is_null()) {
        (
            "dom-stable",
            payload.get("dom_stable").cloned().unwrap_or(Value::Null),
        )
    } else {
        (
            "network-idle",
            payload.get("network_idle").cloned().unwrap_or(Value::Null),
        )
    };
    json!({
        "ok": true,
        "result": {
            "dry_run": true,
            "op": "wait",
            "mode_used": mode_used,
            "condition": condition,
            "timeout": payload.get("timeout").cloned().unwrap_or(Value::Null),
            "interval": payload.get("interval").cloned().unwrap_or(Value::Null),
            "visible": payload.get("visible").cloned().unwrap_or(json!(false)),
            "target": {
                "tab": payload.get("switch_tab_id").cloned().unwrap_or(Value::Null),
                "browser": payload.get("browser").cloned().unwrap_or(Value::Null),
                "profile": payload.get("profile").cloned().unwrap_or(Value::Null),
                "frame": payload.get("frame_id").cloned().unwrap_or(Value::Null),
                "resolved": false,
            },
            "would": format!(
                "轮询 {mode_used} 条件直到成立或超过 {}s（页面内观察器，daemon 只注入一次）",
                payload.get("timeout").and_then(Value::as_f64).unwrap_or(10.0)
            ),
        },
        "note": "dry-run 不解析目标标签页（需要 daemon 往返）；去掉 --dry-run 才会真正等待",
    })
}

/// dry-run 时的「将要做什么」：不解析目标（需要 daemon 往返），但把动作语义写清楚。
fn challenge_plan(
    action: &str,
    args: &ChallengeArgs,
    point: Option<[f64; 2]>,
    tiles: &[u32],
) -> Vec<String> {
    let grid_read = if args.no_shot {
        "读取 reCAPTCHA 图像面板：逐格坐标 + 已选态（不落盘截图）".to_string()
    } else {
        // 整数值补一位小数（2 → 2.0），和契约/schema 的默认值写法保持一致。
        let scale = if args.shot_scale.fract() == 0.0 {
            format!("{:.1}", args.shot_scale)
        } else {
            args.shot_scale.to_string()
        };
        format!("读取 reCAPTCHA 图像面板：逐格坐标 + 已选态，并落盘面板截图（scale {scale}）")
    };
    let mut would = vec![match action {
        "status" | "detect" => {
            "识别当前页是否处于挑战页（POST /challenge action=status，不等待）".to_string()
        }
        "wait" => format!(
            "等待挑战页自动放行：每 {}s 检查一次，最多 {}s{}",
            args.interval,
            args.timeout.unwrap_or(30.0),
            if args.reload_after > 0.0 {
                format!("，被拦满 {}s 后 reload 一次", args.reload_after)
            } else {
                String::new()
            }
        ),
        "solve" => format!(
            "主动求解挑战并等结果：最多 {}s",
            args.timeout.unwrap_or(120.0)
        ),
        "auto" => "主动求解一次（不等结果）".to_string(),
        "click" => match point {
            Some([x, y]) => format!("在页面坐标 ({x}, {y}) 点一次"),
            None => "点一次（缺 --at X,Y，真跑会直接报错）".to_string(),
        },
        "widget" => "返回挑战组件的可点区域与建议坐标".to_string(),
        "focus" => "把目标标签页带到前台（不操作页面内容）".to_string(),
        "grid" => {
            if args.restart {
                format!("{grid_read}；面板不在时先点 anchor 复选框重开")
            } else {
                grid_read
            }
        }
        "pick" => {
            let listed = tiles
                .iter()
                .map(|index| index.to_string())
                .collect::<Vec<_>>()
                .join(",");
            let clicking = match (tiles.is_empty(), args.verify) {
                (false, true) => format!("按格号点选 {listed} 并提交验证"),
                (false, false) => format!("按格号点选 {listed}（暂不提交验证）"),
                (true, true) => "不点格，直接提交 VERIFY".to_string(),
                (true, false) => "什么都不点（缺 --tiles/--verify，真跑会直接报错）".to_string(),
            };
            if args.no_grid {
                format!("{clicking}；点完不回读新面板")
            } else {
                format!("{clicking}；点完立刻回读新面板")
            }
        }
        _ => format!("challenge {action}"),
    }];
    if matches!(action, "grid" | "pick") && !args.no_shot {
        would.push(format!(
            "面板截图会落盘到 {}",
            args.shot_dir.as_deref().unwrap_or("<config>/grid")
        ));
    }
    if let Some(confirm_ms) = args.confirm_ms {
        would.push(format!("点击后等待页面确认 {confirm_ms}ms"));
    }
    would.push(
        "dry-run 不解析目标标签页（需要 daemon 往返）；真跑时按 --tab/--browser/--profile 选中目标"
            .to_string(),
    );
    would
}

pub(crate) fn cmd_challenge(args: ChallengeArgs, is_async: bool) -> Result<()> {
    reject_async_if_set("challenge", is_async)?;
    let action = args.action.to_lowercase();
    // action 是字符串枚举：拼错以前会一路发到 daemon，回来一个页面级错误（L1-14）。
    // `detect` 是 daemon 侧 `status` 的历史别名，保留兼容。
    if !matches!(
        action.as_str(),
        "status"
            | "detect"
            | "wait"
            | "solve"
            | "auto"
            | "click"
            | "widget"
            | "focus"
            | "grid"
            | "pick"
    ) {
        return Err(usage_failure(
            "invalid_action",
            format!("challenge: 未知 action {action}"),
            "可选 status（识别，detect 同义）| wait（等放行）| solve（求解并等结果）| auto（求解一次）| click（按坐标点）| widget（取组件坐标）| focus（带到前台）| grid（读图像面板）| pick（按格号点选）",
        ));
    }
    // 坐标是纯本地解析（不碰 daemon），dry-run 也要照常校验。
    //
    // v11 P1-05：`--at` 以前对所有 action 生效，`challenge status --at 1,2`
    // 会在识别阶段意外点一次鼠标（坐标点击是不可撤销的副作用）。只有 click
    // 需要坐标；其它 action 带了就直接判用法错误，而不是静默忽略。
    if args.at.is_some() && action != "click" {
        return Err(usage_failure(
            "unsupported_combination",
            format!("challenge {action} 不接受 --at（只有 click 按坐标点击）"),
            "去掉 --at；需要按坐标点击时用 `challenge click --at x,y --tab <id>`",
        ));
    }
    let point = args.at.as_deref().map(parse_point).transpose()?;
    let is_grid_pick = matches!(action.as_str(), "grid" | "pick");
    // grid/pick 专属开关：其它 action 带上直接判用法错误，而不是静默忽略
    // （语义同上面的 --at：任何「看起来生效、实际被丢掉」的参数都是陷阱）。
    let mut stray = Vec::new();
    if args.tiles.is_some() {
        stray.push("--tiles");
    }
    if args.verify {
        stray.push("--verify");
    }
    if args.no_grid {
        stray.push("--no-grid");
    }
    if args.restart {
        stray.push("--restart");
    }
    if args.no_shot {
        stray.push("--no-shot");
    }
    if args.shot_dir.is_some() {
        stray.push("--shot-dir");
    }
    if (args.shot_scale - 2.0).abs() > f64::EPSILON {
        stray.push("--shot-scale");
    }
    if !is_grid_pick && !stray.is_empty() {
        return Err(usage_failure(
            "unsupported_combination",
            format!(
                "challenge {action} 不接受 {}（只对 grid/pick 有效）",
                stray.join("、")
            ),
            "去掉这些参数；图像点选用 `challenge grid` / `challenge pick --tiles 1,6`",
        ));
    }
    // 再细分：--restart 只对 grid 有效，--tiles/--verify/--no-grid 只在 pick 上有语义。
    if args.restart && action == "pick" {
        return Err(usage_failure(
            "unsupported_combination",
            "challenge pick 不接受 --restart（只有 grid 需要重新打开面板）",
            "先跑 `challenge grid --restart` 重开面板，再用 `challenge pick --tiles ...` 点选",
        ));
    }
    if action == "grid" && (args.tiles.is_some() || args.verify || args.no_grid) {
        return Err(usage_failure(
            "unsupported_combination",
            "challenge grid 不接受 --tiles/--verify/--no-grid（这些只在 pick 上生效）",
            "grid 只读面板；点选请接着用 `challenge pick --tiles 1,6`",
        ));
    }
    // --shot-scale 越界：服务端会夹紧，但 CLI 静默改值会让调用方以为「按 8 倍截了」。
    // 沿用本文件对 --timeout/--at 的既有风格：越界直接 exit 2，不偷偷夹紧。
    if !(1.0..=4.0).contains(&args.shot_scale) || !args.shot_scale.is_finite() {
        return Err(usage_failure(
            "invalid_argument",
            format!(
                "challenge --shot-scale 必须在 1.0–4.0 之间，当前为 {}",
                args.shot_scale
            ),
            "截图缩放越大越清晰也越慢；默认 2.0，通常 1.5–2 已经够用",
        ));
    }
    let tiles = match args.tiles.as_deref() {
        Some(raw) => parse_tiles(raw)?,
        None => Vec::new(),
    };
    if action == "pick" && tiles.is_empty() && !args.verify {
        return Err(usage_failure(
            "challenge_pick_nothing",
            "challenge pick: 既没有 --tiles 也没有 --verify，这一轮不会点任何东西",
            "两种用法：`challenge pick --tiles 1,6`（只点格并回读新面板）或 `challenge pick --verify`（只提交验证）；两者可同时给",
        ));
    }
    if DRY_RUN.load(Ordering::Relaxed) {
        // dry-run 的承诺是「什么动作都不做」：目标标签页解析需要 daemon 往返，
        // 这里跳过，并把「实际会怎么选目标」写进 plan（L1-01）。
        let would = challenge_plan(&action, &args, point, &tiles);
        print_json(json!({
            "ok": true,
            "result": {
                "dry_run": true,
                "op": "challenge",
                "action": action,
                "target": {
                    "tab": args.tab,
                    "browser": args.browser,
                    "profile": args.profile,
                    "frame": args.frame,
                    "resolved": false,
                },
                "would": would,
            },
        }));
        return Ok(());
    }
    let mut payload = json!({
        "action": action,
        "interval": args.interval,
        "focus_after": args.focus_after,
        "focus": !args.no_focus,
        "point": point,
        "frame_id": args.frame,
        "switch_tab_id": args.tab,
        "browser": args.browser,
        "profile": args.profile,
    });
    // 不传就不下发：让服务端按 action 取默认（wait 30s / solve 120s）。
    // 否则 CLI 的 30s 默认值会把服务端的 120s 默认值永久压掉（N-04）。
    if let Some(timeout) = args.timeout {
        payload["timeout"] = json!(timeout);
    }
    if let Some(confirm_ms) = args.confirm_ms {
        payload["confirm_ms"] = json!(confirm_ms);
    }
    // reload_after 的默认值 0 就是「不 reload」，不下发也能得到同样行为；
    // 显式写过才带上，避免 0 撞上预检区间。
    if args.reload_after > 0.0 {
        payload["reload_after"] = json!(args.reload_after);
    }
    // grid/pick 的字段只在「非默认值」时下发：服务端默认 shot=true、with_grid=true、
    // shot_scale=2.0、verify=false，重复下发只会让 payload 变胖。
    if is_grid_pick {
        if action == "grid" && args.restart {
            payload["restart"] = json!(true);
        }
        if action == "pick" {
            if !tiles.is_empty() {
                payload["tiles"] = json!(tiles);
            }
            if args.verify {
                payload["verify"] = json!(true);
            }
            if args.no_grid {
                payload["with_grid"] = json!(false);
            }
        }
        if args.no_shot {
            payload["shot"] = json!(false);
        }
        if let Some(dir) = args.shot_dir.as_deref() {
            payload["shot_dir"] = json!(dir);
        }
        if (args.shot_scale - 2.0).abs() > f64::EPSILON {
            payload["shot_scale"] = json!(args.shot_scale);
        }
    }
    // 数值预检（L1-02）：`--timeout nan` 会被 `json!` 序列化成 null 静默丢掉，
    // 服务端于是按默认值执行——调用方以为限了 5s，实际等了 30s。
    if let Err(problem) = preflight::preflight_payload("challenge", &payload) {
        return usage_error(&problem);
    }
    // 预检通过再起 daemon：参数写错时不该留下一个后台进程。
    ensure_server()?;
    // 等服务端的时间要比 wait 的总超时更长，否则 CLI 先断、命令还在跑。
    let effective_timeout = args
        .timeout
        .unwrap_or(if action == "solve" { 120.0 } else { 30.0 });
    // auto / click 是一次性主动求解，预算就是 --timeout，不能再按 30s 掐断。
    let long_running = matches!(action.as_str(), "wait" | "solve" | "auto" | "click");
    let http_timeout = if long_running {
        // CMD-06：统一「业务超时 + slack」，不再各命令各写一个魔法余量。
        http_budget(effective_timeout + 5.0)
    } else {
        http_budget(30.0)
    };
    let mut value = request("POST", "/challenge", Some(payload), http_timeout)?;
    // 超时 / 未通过不是成功：把顶层 ok 改成 false，统一由 print_json 的
    // 「ok:false → 退出码 1」处理，避免这类命令只能靠 cleared/passed 字段判断（N-09）。
    if long_running && value.get("ok").and_then(Value::as_bool) == Some(true) {
        // `passed` 是 wait/solve 的主判据，`cleared` 是兜底：wait 的目标就是
        // 「离开挑战页」，而 daemon 曾经只在 solve 分支写 `passed`，于是成功清除
        // 被判成 challenge_timeout（B-25）。
        //
        // v11 P1-05：click 是「派发一次点击」，它不是等待类动作 —— daemon 的 click
        // 分支只回 `clicked` + `cleared`，没有 `passed`。旧实现用 passed/cleared
        // 判 click，点击成功后 `cleared` 仍为 false（页面不可能一次点击就通过），
        // 于是把成功改写成 challenge_timeout。现在 click 只看 `clicked`，
        // `cleared` 仅作为独立诊断字段透传。
        let achieved = if action == "click" {
            // 两种 click 回包形状都要接受：
            // - `click --at x,y`：坐标分支回 `clicked`（点了就算达成，页面不会瞬间通过）；
            // - `click`（无 --at）：走一次性 auto_solve 分支，回 `passed`/`cleared`。
            // 只看 `clicked` 会把后者的成功也改写成 challenge_timeout。
            value
                .pointer("/result/clicked")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || value
                    .pointer("/result/passed")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                || value
                    .pointer("/result/cleared")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
        } else {
            value
                .pointer("/result/passed")
                .or_else(|| value.pointer("/result/cleared"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };
        if !achieved {
            value["ok"] = json!(false);
            value["error_code"] = json!("challenge_timeout");
            value["error"] = json!(format!(
                "challenge {action}: {}",
                if action == "click" {
                    "点击未能派发（坐标越界 / CDP 不可用，见 result.diag）"
                } else {
                    "超时未达成目标（页面仍被挑战页拦截），可用 --timeout 延长等待"
                }
            ));
        }
    }
    print_json(value);
    Ok(())
}

pub(crate) fn cmd_stealth(args: StealthArgs, is_async: bool) -> Result<()> {
    reject_async_if_set("stealth", is_async)?;
    let action = args.action.to_lowercase();
    if !matches!(action.as_str(), "audit" | "status" | "scrub" | "clean") {
        return usage_error(
            &preflight::Problem::new(
                "unknown_stealth_action",
                format!("stealth: 未知 action {action}"),
                "可选 audit（审计当前页）或 scrub（清除本工具痕迹）",
            )
            .with_example("atb stealth audit"),
        );
    }
    if !args.timeout.is_finite() || args.timeout <= 0.0 {
        return usage_error(&preflight::Problem::new(
            "invalid_timeout",
            "stealth --timeout 必须是大于 0 的有限秒数",
            "默认 15 秒；页面很大或扩展刚唤醒时可以调到 30",
        ));
    }
    if DRY_RUN.load(Ordering::Relaxed) {
        // 目标解析需要 daemon 往返，dry-run 跳过，只把将要执行的动作说清楚（L1-01）。
        let would = match action.as_str() {
            "audit" => "审计当前页可被站点读到的自动化信号（POST /stealth action=audit）",
            "status" => "查询本工具在目标页上的痕迹状态（POST /stealth action=status）",
            _ => "清除本工具在目标页留下的痕迹（POST /stealth action=scrub）",
        };
        print_json(json!({
            "ok": true,
            "result": {
                "dry_run": true,
                "op": "stealth",
                "action": action,
                "target": {
                    "tab": args.tab,
                    "browser": args.browser,
                    "profile": args.profile,
                    "frame": args.frame,
                    "resolved": false,
                },
                "would": [
                    would,
                    "dry-run 不解析目标标签页（需要 daemon 往返）；真跑时按 --tab/--browser/--profile 选中目标",
                ],
            },
        }));
        return Ok(());
    }
    let payload = json!({
        "action": action,
        "timeout": args.timeout,
        "frame_id": args.frame,
        "switch_tab_id": args.tab,
        "browser": args.browser,
        "profile": args.profile,
    });
    ensure_server()?;
    let value = request("POST", "/stealth", Some(payload), http_budget(args.timeout))?;
    print_json(value);
    Ok(())
}

/// `mouse-click --at` / `wait --until` / `wait --poll` 的解析（2026-12-01）。
///
/// 这几个都是反馈里「按文档写却直接报 unexpected argument」或「只能手写轮询」的
/// 入口。两者都是纯本地解析，不需要 daemon：解析错就 exit 2，解析对才可能触达页面。
#[cfg(test)]
mod action_arg_tests {
    use super::*;
    use clap::Parser;

    fn parse_wait(extra: &[&str]) -> Result<WaitArgs> {
        let mut argv: Vec<String> = vec!["atb".into(), "wait".into()];
        argv.extend(extra.iter().map(|item| item.to_string()));
        match Cli::try_parse_from(argv) {
            Ok(Cli {
                command: CommandKind::Wait(args),
                ..
            }) => Ok(args),
            Ok(_) => panic!("解析结果不是 wait"),
            Err(err) => Err(anyhow!("{}", err)),
        }
    }

    fn parse_mouse_click(extra: &[&str]) -> Result<MouseClickCommandArgs> {
        let mut argv: Vec<String> = vec!["atb".into(), "mouse-click".into()];
        argv.extend(extra.iter().map(|item| item.to_string()));
        match Cli::try_parse_from(argv) {
            Ok(Cli {
                command: CommandKind::MouseClick(args),
                ..
            }) => Ok(args),
            Ok(_) => panic!("解析结果不是 mouse-click"),
            Err(err) => Err(anyhow!("{}", err)),
        }
    }

    /// `mouse-click --at x,y` 以前是 `unexpected argument`；现在必须被接受，
    /// 且不能同时要求位置参数。
    #[test]
    fn mouse_click_accepts_at_without_target() {
        let args = parse_mouse_click(&["--at", "1220,576"]).expect("--at 必须被接受");
        assert_eq!(args.at.as_deref(), Some("1220,576"));
        assert!(args.target.is_none());
    }

    /// 元素目标的老写法完全不变。
    #[test]
    fn mouse_click_still_accepts_element_target() {
        let args = parse_mouse_click(&["#row-3", "--tab", "111"]).expect("元素目标");
        assert_eq!(args.target.as_deref(), Some("#row-3"));
        assert!(args.at.is_none());
        assert_eq!(args.tab.as_deref(), Some("111"));
    }

    /// 坐标解析与 `challenge click --at` 共用：非负有限 + 正好两段。
    #[test]
    fn parse_point_rejects_bad_coordinates() {
        assert_eq!(parse_point("12,34").unwrap(), [12.0, 34.0]);
        assert!(parse_point("1,2,3").is_err(), "三段必须拒绝");
        assert!(parse_point("-1,2").is_err(), "负坐标必须拒绝");
        assert!(parse_point("inf,2").is_err(), "inf 必须拒绝");
        assert!(parse_point("nan,2").is_err(), "nan 必须拒绝");
        assert!(parse_point("a,b").is_err());
    }

    /// `--until` 的三种前缀 + 裸表达式（默认按 JS）。
    #[test]
    fn parse_until_kinds() {
        assert_eq!(
            parse_until("js:!!window.done").unwrap(),
            Some(("js", "!!window.done".to_string()))
        );
        assert_eq!(
            parse_until("selector:.result").unwrap(),
            Some(("selector", ".result".to_string()))
        );
        assert_eq!(
            parse_until("text:加载完成").unwrap(),
            Some(("text", "加载完成".to_string()))
        );
        // 裸表达式按 JS 处理：`!document.querySelector(...)` 是最常见的写法。
        assert_eq!(
            parse_until(" !document.querySelector('input') ").unwrap(),
            Some(("js", "!document.querySelector('input')".to_string()))
        );
        assert!(parse_until("   ").is_err(), "空条件必须拒绝");
        assert!(parse_until("selector:").is_err(), "空前缀必须拒绝");
    }

    /// `--until` 与专用开关同时给：判参数冲突（exit 2），不静默让一个赢。
    #[test]
    fn until_conflicts_with_dedicated_flags() {
        let args = parse_wait(&["--until", "js:true", "--js", "true"]).expect("clap 接受");
        assert!(merge_wait_condition(&args).is_err());
        let args = parse_wait(&["--until", "selector:.a", "--text", "x"]).expect("clap 接受");
        assert!(merge_wait_condition(&args).is_err());
    }

    /// `--poll` 是 `--interval` 的毫秒写法：250 → 0.25s，回包 interval 用它。
    #[test]
    fn poll_is_milliseconds_of_interval() {
        let args = parse_wait(&["--until", "selector:.x", "--poll", "250"]).expect("clap 接受");
        let merged = merge_wait_condition(&args).expect("合并");
        assert_eq!(merged.selector.as_deref(), Some(".x"));
        assert_eq!(merged.interval, Some(0.25));
    }

    /// 同时给 --poll 与显式 --interval：冲突，不猜谁优先。
    #[test]
    fn poll_and_interval_conflict() {
        let args =
            parse_wait(&["--js", "true", "--poll", "250", "--interval", "0.5"]).expect("clap 接受");
        assert!(merge_wait_condition(&args).is_err());
    }

    /// 默认 --interval（0.1）与 --poll 同时出现时以 --poll 为准（用户显式写的就是它）。
    #[test]
    fn poll_wins_over_default_interval() {
        let args = parse_wait(&["--js", "true", "--poll", "500"]).expect("clap 接受");
        let merged = merge_wait_condition(&args).expect("合并");
        assert_eq!(merged.interval, Some(0.5));
    }

    /// `wait --dry-run` 的计划是本地生成的：字段与真实回包同形，且明确
    /// `resolved:false`（目标解析需要 daemon 往返）。
    #[test]
    fn wait_plan_shape_is_local_and_stable() {
        let payload = json!({
            "selector": ".result",
            "text": null,
            "js": null,
            "visible": false,
            "timeout": 8.0,
            "interval": 0.25,
            "switch_tab_id": "@1",
            "browser": null,
            "profile": null,
            "frame_id": null,
            "dom_stable": null,
            "network_idle": null,
        });
        let plan = wait_plan(&payload);
        assert_eq!(plan["ok"], json!(true));
        assert_eq!(plan["result"]["dry_run"], json!(true));
        assert_eq!(plan["result"]["mode_used"], json!("selector"));
        assert_eq!(plan["result"]["condition"], json!(".result"));
        assert_eq!(plan["result"]["timeout"], json!(8.0));
        assert_eq!(plan["result"]["target"]["resolved"], json!(false));
    }

    /// js 优先级最高（与 daemon 的 mode_used 口径一致）。
    #[test]
    fn wait_plan_prefers_js_then_selector() {
        let payload = json!({ "js": "true", "selector": ".x", "timeout": 1.0 });
        assert_eq!(wait_plan(&payload)["result"]["mode_used"], json!("js"));
        let payload = json!({ "selector": ".x", "dom_stable": 500, "timeout": 1.0 });
        assert_eq!(
            wait_plan(&payload)["result"]["mode_used"],
            json!("selector")
        );
        let payload = json!({ "network_idle": 300, "timeout": 1.0 });
        assert_eq!(
            wait_plan(&payload)["result"]["mode_used"],
            json!("network-idle")
        );
    }
}

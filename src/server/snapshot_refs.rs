//! 快照引用（`@eN`）的跨 daemon 重启持久化（P0-2）。
//!
//! ## 为什么要有这个模块
//!
//! 快照缓存 `DriverState::snapshots` 只活在 daemon 内存里。daemon 空闲 300 秒
//! 没有请求就退出（Windows 上 CLI 从调用方 Job Object 脱离失败时更是每条命令一个
//! daemon），重启后内存快照全丢，`click @e4` 直接 `unknown_ref`。文档首推的标准循环
//! `snapshot → click @eN` 在这种环境下完全不可用：用户被迫改用「exec 打临时 id」或
//! 纯 CSS 选择器。
//!
//! 这里把**引用元数据**落盘，daemon 启动后第一次用到某个标签时按需恢复成一份
//! 「重启前快照」的缓存。关键约束是**绝不因为编号碰巧相同就点错目标**：
//!
//! - 恢复出来的缓存 `generation == 0`（正常快照从 1 起），这是唯一标记；
//! - `resolve_ref_lookup` 对这类缓存永远不信任 `backend_dom_node_id` / 旧 selector，
//!   而是走已有的 `relocate_ref_selector`（role+name 语义匹配，唯一命中才返回；
//!   多命中 `ref_ambiguous`，无命中 `ref_not_found`），与导航后的重定位是同一套逻辑；
//! - 恢复条件严格：同一 `browser_id:profile_id`、同一 URL、TTL 内、且内存里没有
//!   更新的快照覆盖。任何一条不满足就当作没有恢复（保持原来的 `unknown_ref` 提示）。
//!
//! 这就是「安全」的全部含义：`@e4` 只被当作「重启前那个 role/name 的元素」的线索，
//! 当前页面找不到唯一同名元素时**失败**，而不是按 fresh snapshot 的 `@e4` 去点。
//!
//! ## 存了什么 / 没存什么
//!
//! 只存：`session_key`（含 browser/profile/tab id）、快照 URL 的 **SHA-256 摘要**、
//! 拍摄时刻，以及每个 `@eN` 的 `role` / `name` / `index`。`name` **不截断**（截断会
//! 让两个不同元素互为误匹配）；红名单命中的 name（疑似凭证 / 邮箱 / 卡号…）与空 name
//! 直接**跳过该引用**——它只能靠新鲜 snapshot 重新拿到。
//! **不存**：URL 原文、输入框 `value`、整页 HTML、正文、`backend_dom_node_id`、
//! 页面其它数据、Cookie / 凭证。文件权限 0600（Unix）/ ACL 收紧（Windows），走
//! `config.rs` 的原子私有落盘。恢复时用**活会话 URL** 的摘要比对，不需要 URL 原文。
//!
//! ## 并发语义
//!
//! 落盘是「尽力而为、失败只记日志」：`snapshot` 成功后只在进程内表里更新，真正的
//! 写盘由独立 `spawn_blocking` 任务完成，调用方不等它。进程内用一把标准互斥锁
//! 串行化「内存表 → 落盘 JSON」，锁内只做序列化，不做 I/O。

use super::*;

/// 持久化表的结构版本。读取时版本不符直接忽略（宁可当没有恢复，也不猜旧格式）。
pub(crate) const SNAPSHOT_REF_STORE_VERSION: u32 = 1;
/// 最多保留多少条「重启前快照」。超出按 `saved_at` 淘汰最旧。
pub(crate) const SNAPSHOT_REF_STORE_MAX_ENTRIES: usize = 32;
/// 每个条目最多保留多少个引用（防止单个超大页面把文件撑大）。
pub(crate) const SNAPSHOT_REF_STORE_MAX_REFS: usize = 2000;
/// `name` 的可持久化长度上限。**超过就不存**（而不是截断）：截断后的名字会与
/// 另一个更长名字的前缀相同，`relocate_ref_selector` 按 name 全等匹配时会把两个
/// 不同元素混为一谈。宁可不给恢复能力，也不能给一个会误匹配的名字。
const SNAPSHOT_REF_NAME_LIMIT: usize = 160;

/// name 红名单：命中任一即**不持久化这条引用**（只在新 snapshot 里重新出现）。
///
/// 依据：`name` 来自 AX 可访问名，可能携带账号、邮箱、卡号、地址等敏感或强标识
/// 信息。恢复通道只需要「能唯一找回同一个控件」的名字，凡是像凭证 / 个人数据的
/// 一律不落盘。宁可少恢复，也不把凭证写到 `~/.atb/snapshot-refs.json`。
const SENSITIVE_NAME_NEEDLES: [&str; 9] = [
    "password", "密码", "passwd", "email", "邮箱", "@", "card", "卡号", "otp",
];

/// name 是否允许落盘：非空、不超长、不命中敏感红名单。
pub(crate) fn persistable_ref_name(name: &str) -> Option<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.chars().count() > SNAPSHOT_REF_NAME_LIMIT {
        return None;
    }
    let lower = trimmed.to_lowercase();
    if SENSITIVE_NAME_NEEDLES
        .iter()
        .any(|needle| lower.contains(needle))
    {
        return None;
    }
    Some(trimmed.to_string())
}

/// URL 的持久化形式：只存 SHA-256 摘要（live URL 用于恢复时比对，不需要原文）。
pub(crate) fn url_digest(url: &str) -> String {
    crate::hmac::hex_lower(&crate::hmac::sha256(url.as_bytes()))
}

/// 恢复缓存的 generation 固定值（`SnapshotCache.generation` 平时从 1 起）。
///
/// 调用方（`resolve_ref_lookup`）据此区分「本进程新拍的快照」与「重启前恢复的」：
/// 后者不能直接使用 selector / backendNodeId。
pub(crate) const RESTORED_SNAPSHOT_GENERATION: u64 = 0;

/// 每条持久化条目允许被恢复的时长（秒）。
///
/// 引用元数据是页面结构信息，保存太久等同「历史浏览记录」。默认 30 分钟
/// （`ATB_SNAPSHOT_REF_TTL_SEC`，值域 30..=86400）：够覆盖「daemon 被空闲回收 →
/// 下一条命令」，又远短于用户离开再回来的尺度。
pub(crate) fn snapshot_ref_ttl_sec() -> u64 {
    crate::settings::snapshot_ref_ttl_sec()
}

/// 是否启用持久化。关闭时既不写盘也不恢复。
pub(crate) fn snapshot_ref_persist_enabled() -> bool {
    crate::settings::snapshot_ref_persist()
}

/// 进程内持久化表。
#[derive(Default)]
pub(crate) struct SnapshotRestoreState {
    /// 最近一次 snapshot 的引用元数据摘要，按 `session_key`。
    entries: HashMap<String, PersistedSnapshot>,
    /// 盘上内容是否已经加载过（只加载一次，之后以内存为准）。
    loaded: bool,
    /// 最近一次成功写盘的序列号（测试与诊断用；不参与判定）。
    pub(crate) last_flush_seq: u64,
}

/// 一条「重启前快照」的持久化记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PersistedSnapshot {
    /// `browser_id:profile_id:tab_id`（确定性拼接，扩展重连后不变）。
    pub(crate) session_key: String,
    /// 拍摄时实时 URL（`snapshot` 优先用 `location.href`）的 SHA-256。
    ///
    /// 只落摘要：URL 常带查询串里的 token / 会话 id，原文不该出现在磁盘上。
    /// 恢复时用活会话 URL 现算摘要比对。
    pub(crate) url_digest: String,
    /// 拍摄时刻（unix 秒）。
    pub(crate) saved_at: f64,
    /// 当时的引用表。只保留 role/name/index（value 一律不落盘）。
    pub(crate) refs: Vec<PersistedRef>,
}

/// 一条被持久化的引用。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PersistedRef {
    /// 原引用名（`@eN`）。
    pub(crate) ref_id: String,
    pub(crate) index: usize,
    pub(crate) role: String,
    pub(crate) name: String,
}

impl PersistedSnapshot {
    /// 从内存快照构造持久化记录。
    ///
    /// `name` 不可持久化（空 / 超长 / 命中敏感红名单）的引用被跳过：恢复只能靠
    /// role+name 语义匹配，没有可存的名字就没有安全的恢复方式。
    fn from_cache(session_key: &str, cache: &SnapshotCache) -> Self {
        let mut refs: Vec<PersistedRef> = cache
            .refs
            .values()
            .filter_map(|entry| {
                let name = persistable_ref_name(&entry.name)?;
                Some(PersistedRef {
                    ref_id: entry.ref_id.clone(),
                    index: entry.index,
                    role: entry.role.clone(),
                    name,
                })
            })
            .collect();
        // 顺序稳定（按 index），文件 diff 才不会每次都变。
        refs.sort_by(|a, b| a.index.cmp(&b.index).then(a.ref_id.cmp(&b.ref_id)));
        if refs.len() > SNAPSHOT_REF_STORE_MAX_REFS {
            refs.truncate(SNAPSHOT_REF_STORE_MAX_REFS);
        }
        Self {
            session_key: session_key.to_string(),
            url_digest: url_digest(&cache.url),
            saved_at: now_unix_secs(),
            refs,
        }
    }
}

fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0)
}

/// `session_key` → `(browser_id, profile_id)`。
///
/// `make_session_key` 的格式是 `browser:profile:tab`，生成侧已把 browser / profile
/// 里的冒号替换掉；这里按「从右切两个」还原最稳妥（tab id 一定在最右）。
pub(crate) fn identity_of_session_key(session_key: &str) -> Option<(String, String)> {
    let mut parts = session_key.rsplitn(3, ':');
    let _tab = parts.next()?;
    let profile = parts.next()?;
    let browser = parts.next()?;
    if browser.is_empty() || profile.is_empty() {
        return None;
    }
    Some((browser.to_string(), profile.to_string()))
}

/// 读取盘上的持久化表。任何异常都退化成空表（恢复是加速路径，不该阻塞启动）。
/// 读取持久化表（`None` = `~/.atb/snapshot-refs.json`）。
///
/// 测试用显式临时路径，避免依赖进程级 `ATB_HOME`。
pub(crate) fn load_persisted_store_from(
    path: Option<&std::path::Path>,
) -> HashMap<String, PersistedSnapshot> {
    if !snapshot_ref_persist_enabled() {
        return HashMap::new();
    }
    let loaded = match path {
        Some(path) => config::load_snapshot_refs_from(path),
        None => config::load_snapshot_refs(),
    };
    match loaded {
        Some(value) => parse_persisted_store(&value),
        None => HashMap::new(),
    }
}

/// 解析持久化表（纯函数，方便单测；不接受任何来自页面的数据）。
pub(crate) fn parse_persisted_store(value: &Value) -> HashMap<String, PersistedSnapshot> {
    let version = value.get("version").and_then(Value::as_u64).unwrap_or(0);
    if version != u64::from(SNAPSHOT_REF_STORE_VERSION) {
        return HashMap::new();
    }
    let Some(entries) = value.get("entries").and_then(Value::as_array) else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    for item in entries {
        let Ok(entry) = serde_json::from_value::<PersistedSnapshot>(item.clone()) else {
            // 单条损坏只丢这一条：整表作废会让一次手滑编辑清空所有恢复能力。
            continue;
        };
        if entry.session_key.is_empty() || entry.refs.is_empty() {
            continue;
        }
        out.insert(entry.session_key.clone(), entry);
    }
    out
}

/// 把持久化表序列化成盘上形状（按 `saved_at` 淘汰最旧，保证上限）。
pub(crate) fn encode_persisted_store(entries: &HashMap<String, PersistedSnapshot>) -> Value {
    let mut list: Vec<&PersistedSnapshot> = entries.values().collect();
    list.sort_by(|a, b| {
        b.saved_at
            .partial_cmp(&a.saved_at)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    list.truncate(SNAPSHOT_REF_STORE_MAX_ENTRIES);
    json!({
        "version": SNAPSHOT_REF_STORE_VERSION,
        "entries": list,
    })
}

/// 用**当前内存快照**更新持久化表（只改内存）。
///
/// 只吸收「CDP / JS 刚拍出来的快照」（`generation > 0`）：恢复出来的缓存
/// （`generation == 0`）不代表用户又拍了一次，不能把它当成新的拍摄时刻续期。
pub(crate) fn remember_snapshot(
    restore: &mut SnapshotRestoreState,
    session_key: &str,
    cache: &SnapshotCache,
) {
    if !snapshot_ref_persist_enabled() || cache.generation == 0 || cache.refs.is_empty() {
        return;
    }
    let persisted = PersistedSnapshot::from_cache(session_key, cache);
    if persisted.refs.is_empty() {
        // 全部引用都不可持久化（敏感 / 空 name）：不要留下一份「看似有快照、
        // 实际一个 ref 也恢复不了」的空条目。
        restore.entries.remove(session_key);
        return;
    }
    restore.entries.insert(session_key.to_string(), persisted);
    // 内存里也保留上限，避免长时间运行的 daemon 无限增长：按拍摄时刻淘汰最旧。
    while restore.entries.len() > SNAPSHOT_REF_STORE_MAX_ENTRIES {
        let Some(oldest) = restore
            .entries
            .iter()
            .min_by(|a, b| a.1.saved_at.total_cmp(&b.1.saved_at))
            .map(|(key, _)| key.clone())
        else {
            break;
        };
        restore.entries.remove(&oldest);
    }
}

/// `snapshot` 成功后调用：更新进程内表，然后**等到写盘完成**再返回。
///
/// 为什么必须等：daemon 会被调用方 Job Object 整体回收（Windows breakaway 被拒），
/// 异步 `spawn` 出去的写盘任务常来不及跑完，表现为「快照明明成功了，重启后仍
/// `unknown_ref`」。写盘是一次 `save_snapshot_refs`（临时文件 + 跨进程锁 + rename），
/// 毫秒级，放在 `spawn_blocking` 里不阻塞 async 线程。
pub(crate) async fn persist_snapshot(state: &AppState, session_key: &str, cache: &SnapshotCache) {
    if !snapshot_ref_persist_enabled() {
        return;
    }
    persist_snapshot_to(state, session_key, cache, None).await;
}

/// [`persist_snapshot`] 的显式路径版本（`None` = `~/.atb/snapshot-refs.json`）。
///
/// 测试直接传临时文件路径，不触碰进程级 `ATB_HOME`（整套并行 `cargo test` 下
/// 那个环境变量会被其它用例改掉，曾让恢复用例偶发失败）。
pub(crate) async fn persist_snapshot_to(
    state: &AppState,
    session_key: &str,
    cache: &SnapshotCache,
    path: Option<&std::path::Path>,
) {
    if !snapshot_ref_persist_enabled() {
        return;
    }
    {
        let mut restore = state.restore_state.lock().await;
        // 进程内表可能还没加载过盘上内容；先合并旧条目，避免一次 snapshot
        // 就把别的标签的恢复能力冲掉。
        if !restore.loaded {
            restore.loaded = true;
            for (key, value) in load_persisted_store_from(path) {
                restore.entries.entry(key).or_insert(value);
            }
        }
        remember_snapshot(&mut restore, session_key, cache);
    }
    flush_snapshot_persist_to(state, path).await;
}

/// 写盘并**等待完成**（尽力而为；失败只记日志，下次 snapshot 会再写一次）。
///
/// 先 `blocking_lock` 不在这里用：必须把「读内存表 → 序列化 → 落盘」放进
/// `spawn_blocking`，而 `blocking_lock` 不能从 async 上下文直接调用——所以这里先
/// 用 `lock().await` 拿到「该写哪个版本」的快照 JSON，再在 blocking 任务里落盘。
/// 两段之间只隔一次 JSON 序列化，版本少写一次不影响正确性（下次 snapshot 重写）。
/// 写盘并**等待完成**（`None` = 默认配置路径；失败只记日志）。
pub(crate) async fn flush_snapshot_persist_to(state: &AppState, path: Option<&std::path::Path>) {
    if !snapshot_ref_persist_enabled() {
        return;
    }
    let encoded = {
        let mut restore = state.restore_state.lock().await;
        restore.last_flush_seq = restore.last_flush_seq.wrapping_add(1);
        encode_persisted_store(&restore.entries)
    };
    let owned = path.map(std::path::Path::to_path_buf);
    let result = tokio::task::spawn_blocking(move || match owned.as_deref() {
        Some(path) => config::save_snapshot_refs_to(path, &encoded),
        None => config::save_snapshot_refs(&encoded),
    })
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(err)) => eprintln!("snapshot-refs: 落盘失败（下次重试）: {err}"),
        Err(err) => eprintln!("snapshot-refs: 落盘任务异常（下次重试）: {err}"),
    }
}

/// 在 `select_tab` 解析出 `session_key` 之后调用：内存里没有该标签的快照时，
/// 尝试用持久化记录恢复一份 `generation == 0` 的缓存。
///
/// 恢复条件（全部满足才恢复；任何一条不满足都等同「没有持久化快照」）：
/// 1. 该 `session_key` 当前没有快照（有就以内存里的为准，绝不覆盖新快照）；
/// 2. 记录未过期（`ATB_SNAPSHOT_REF_TTL_SEC`）；
/// 3. 记录的 `browser_id:profile_id` 与会话一致（同一浏览器 profile 的同一标签）；
/// 4. 记录 URL 与会话当前 URL 相同（同一页面；URL 变了就交给重定位/重新 snapshot）。
///
/// 返回值只用于诊断（是否真的恢复了），不参与命令成败。
pub(crate) async fn ensure_restored_snapshot(state: &AppState, session_key: &str) -> bool {
    ensure_restored_snapshot_from(state, session_key, None).await
}

/// [`ensure_restored_snapshot`] 的显式路径版本（`None` = 默认配置路径）。
pub(crate) async fn ensure_restored_snapshot_from(
    state: &AppState,
    session_key: &str,
    path: Option<&std::path::Path>,
) -> bool {
    if !snapshot_ref_persist_enabled() {
        return false;
    }
    let current_url = {
        let driver = state.driver.read().await;
        if driver.snapshots.contains_key(session_key) {
            return false;
        }
        match driver.sessions.get(session_key) {
            Some(session) if session.is_active() => session.info.url.clone(),
            _ => return false,
        }
    };
    let Some((browser_id, profile_id)) = identity_of_session_key(session_key) else {
        return false;
    };
    let persisted = lookup_persisted(state, session_key, path).await;
    let Some(persisted) = persisted else {
        return false;
    };
    let Some((saved_browser, saved_profile)) = identity_of_session_key(&persisted.session_key)
    else {
        return false;
    };
    if saved_browser != browser_id || saved_profile != profile_id {
        return false;
    }
    let age = now_unix_secs() - persisted.saved_at;
    if !(0.0..=snapshot_ref_ttl_sec() as f64).contains(&age) {
        // 过期（含时钟回拨造成的「未来时间戳」）：当作没有。
        return false;
    }
    // URL 必须一致（用摘要比对活会话 URL）：页面已经导航时，旧引用只可能靠
    // `relocate_ref_selector` 找回来，而那条路本来就是「页面换了」的语义，
    // 不需要恢复缓存。活 URL 为空时无法比对，保守地不恢复。
    if current_url.is_empty() || persisted.url_digest != url_digest(&current_url) {
        return false;
    }
    let refs = restored_ref_map(&persisted);
    if refs.is_empty() {
        return false;
    }
    let mut driver = state.driver.write().await;
    // 复查：读盘期间可能有人已经拍了新快照，别覆盖。
    if driver.snapshots.contains_key(session_key) {
        return false;
    }
    driver.snapshots.insert(
        session_key.to_string(),
        SnapshotCache {
            generation: RESTORED_SNAPSHOT_GENERATION,
            // 缓存 URL 用**活会话 URL**（摘要一致），恢复后的快照 URL 仍是真实值。
            url: current_url,
            refs,
        },
    );
    true
}

/// 先在内存表里找；进程内表还没加载过盘上内容时读一次盘并缓存。
async fn lookup_persisted(
    state: &AppState,
    session_key: &str,
    path: Option<&std::path::Path>,
) -> Option<PersistedSnapshot> {
    {
        let restore = state.restore_state.lock().await;
        if let Some(entry) = restore.entries.get(session_key) {
            return Some(entry.clone());
        }
        if restore.loaded {
            return None;
        }
    }
    // 读盘放 blocking 线程：这是 daemon 重启后第一条相关命令的路径，不能卡 runtime。
    let owned = path.map(std::path::Path::to_path_buf);
    let loaded = tokio::task::spawn_blocking(move || load_persisted_store_from(owned.as_deref()))
        .await
        .unwrap_or_default();
    let mut restore = state.restore_state.lock().await;
    for (key, value) in loaded {
        restore.entries.entry(key).or_insert(value);
    }
    restore.loaded = true;
    restore.entries.get(session_key).cloned()
}

/// 把持久化引用还原成 `ElementRef`。不恢复 `backend_dom_node_id` / selector：
/// 那两项跨进程必然失效，留着只会诱使调用方直接使用错误的节点。
pub(crate) fn restored_ref_map(persisted: &PersistedSnapshot) -> HashMap<String, ElementRef> {
    let mut refs = HashMap::new();
    for item in &persisted.refs {
        if item.ref_id.is_empty() {
            continue;
        }
        refs.entry(item.ref_id.clone()).or_insert(ElementRef {
            ref_id: item.ref_id.clone(),
            backend_dom_node_id: 0,
            selector: None,
            index: item.index,
            role: item.role.clone(),
            name: item.name.clone(),
            value: None,
            description: None,
            dom: None,
        });
    }
    refs
}

/// 仅测试使用：只含内存表、不触发盘上加载的 [`SnapshotRestoreState`]。
#[cfg(test)]
pub(crate) fn restored_state_for_tests(
    entries: HashMap<String, PersistedSnapshot>,
) -> SnapshotRestoreState {
    SnapshotRestoreState {
        entries,
        loaded: true,
        last_flush_seq: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache_with(url: &str, refs: &[(&str, usize, &str, &str)]) -> SnapshotCache {
        let mut map = HashMap::new();
        for (ref_id, index, role, name) in refs {
            map.insert(
                (*ref_id).to_string(),
                ElementRef {
                    ref_id: (*ref_id).to_string(),
                    backend_dom_node_id: 42,
                    selector: Some("#stale".to_string()),
                    index: *index,
                    role: (*role).to_string(),
                    name: (*name).to_string(),
                    value: None,
                    description: None,
                    dom: None,
                },
            );
        }
        SnapshotCache {
            generation: 3,
            url: url.to_string(),
            refs: map,
        }
    }

    /// 持久化只保留 role/name/index：不落 backendNodeId / 旧 selector / URL 原文 /
    /// 输入框 value。
    #[test]
    fn persisted_refs_drop_volatile_fields() {
        let mut cache = cache_with(
            "https://example.test/a?token=secret-value",
            &[("@e1", 0, "button", "下一步")],
        );
        // 给引用塞一个 value：它绝不能出现在盘上。
        if let Some(entry) = cache.refs.get_mut("@e1") {
            entry.value = Some("4399 0000 0000 0000".to_string());
        }
        let persisted = PersistedSnapshot::from_cache("browser-a:profile-1:9", &cache);
        assert_eq!(
            persisted.url_digest,
            url_digest("https://example.test/a?token=secret-value")
        );
        assert_eq!(persisted.refs.len(), 1);
        assert_eq!(persisted.refs[0].role, "button");
        assert_eq!(persisted.refs[0].name, "下一步");
        // 通过 JSON 形状确认敏感/易失效字段确实没有写出去。
        let encoded = serde_json::to_string(&persisted).unwrap();
        assert!(
            !encoded.contains("backend"),
            "不应落 backendNodeId: {encoded}"
        );
        assert!(!encoded.contains("#stale"), "不应落旧 selector: {encoded}");
        assert!(
            !encoded.contains("example.test"),
            "URL 原文不应落盘: {encoded}"
        );
        assert!(
            !encoded.contains("secret-value"),
            "URL 查询串不应落盘: {encoded}"
        );
        assert!(
            !encoded.contains("4399"),
            "输入框 value 不应落盘: {encoded}"
        );
        assert!(
            !encoded.contains("\"value\""),
            "PersistedRef 不应有 value 字段: {encoded}"
        );
    }

    /// 恢复出来的引用不能带 selector / backendNodeId —— 否则会被直接拿去点错节点。
    #[test]
    fn restored_refs_have_no_volatile_locator() {
        let cache = cache_with("https://example.test/a", &[("@e2", 1, "button", "提交")]);
        let persisted = PersistedSnapshot::from_cache("browser-a:profile-1:9", &cache);
        let restored = restored_ref_map(&persisted);
        let entry = restored.get("@e2").expect("ref restored");
        assert!(entry.selector.is_none());
        assert_eq!(entry.backend_dom_node_id, 0);
        assert_eq!(entry.role, "button");
        assert_eq!(entry.name, "提交");
    }

    /// name 红名单 / 空名 / 超长：整条引用被跳过，而不是截断后留一个会误匹配的名字。
    #[test]
    fn sensitive_or_unusable_names_are_not_persisted() {
        assert!(persistable_ref_name("下一步").is_some());
        assert!(persistable_ref_name("   ").is_none());
        assert!(persistable_ref_name("email@example.com").is_none());
        assert!(persistable_ref_name("密码").is_none());
        assert!(persistable_ref_name("Password").is_none());
        assert!(persistable_ref_name("Card number").is_none());
        assert!(persistable_ref_name(&"a".repeat(SNAPSHOT_REF_NAME_LIMIT + 1)).is_none());
        // 长但合规（<= 上限）的名字原样保留，绝不截断成前缀。
        let name = "a".repeat(SNAPSHOT_REF_NAME_LIMIT);
        assert_eq!(persistable_ref_name(&name).as_deref(), Some(name.as_str()));

        let cache = cache_with(
            "https://example.test/a",
            &[
                ("@e1", 0, "button", "提交"),
                ("@e2", 1, "textbox", "password"),
                ("@e3", 2, "textbox", ""),
            ],
        );
        let persisted = PersistedSnapshot::from_cache("k", &cache);
        assert_eq!(persisted.refs.len(), 1);
        assert_eq!(persisted.refs[0].ref_id, "@e1");
    }

    /// 注释：全部引用都不可持久化时不留下空条目。
    #[test]
    fn entry_with_no_persistable_refs_is_dropped() {
        let mut restore = SnapshotRestoreState::default();
        let cache = cache_with(
            "https://example.test/a",
            &[("@e1", 0, "textbox", "password")],
        );
        remember_snapshot(&mut restore, "k", &cache);
        assert!(restore.entries.is_empty());
    }

    #[test]
    fn store_roundtrip_and_version_guard() {
        let cache = cache_with("https://example.test/a", &[("@e1", 0, "link", "首页")]);
        let mut entries = HashMap::new();
        entries.insert(
            "browser-a:profile-1:9".to_string(),
            PersistedSnapshot::from_cache("browser-a:profile-1:9", &cache),
        );
        let encoded = encode_persisted_store(&entries);
        let good_entry = encoded["entries"][0].clone();
        let parsed = parse_persisted_store(&encoded);
        assert_eq!(parsed.len(), 1);
        assert!(parsed.contains_key("browser-a:profile-1:9"));

        // 版本不符：整表忽略，不猜旧格式。
        let mut wrong = encoded.clone();
        wrong["version"] = json!(SNAPSHOT_REF_STORE_VERSION + 1);
        assert!(parse_persisted_store(&wrong).is_empty());
        // 单条损坏：只丢这条。
        let partly = json!({
            "version": SNAPSHOT_REF_STORE_VERSION,
            "entries": [{ "session_key": "x" }, good_entry]
        });
        assert_eq!(parse_persisted_store(&partly).len(), 1);
    }

    /// 恢复的安全前提：会话 key 能拆出同一浏览器 / profile 身份。
    #[test]
    fn identity_is_parsed_from_session_key() {
        assert_eq!(
            identity_of_session_key("browser-a:profile-1:9"),
            Some(("browser-a".to_string(), "profile-1".to_string()))
        );
        assert!(identity_of_session_key("no-colon").is_none());
    }

    /// `remember_snapshot` 不接收恢复出来的缓存（generation == 0），避免无限续期。
    #[test]
    fn restored_cache_is_not_re_persisted() {
        let mut restore = SnapshotRestoreState::default();
        let base = cache_with("https://example.test/a", &[("@e1", 0, "button", "x")]);
        let restored = SnapshotCache {
            generation: RESTORED_SNAPSHOT_GENERATION,
            ..base
        };
        remember_snapshot(&mut restore, "browser-a:profile-1:9", &restored);
        assert!(restore.entries.is_empty());
    }

    /// 端到端（daemon 内）：快照落盘 → 模拟重启后内存为空 → `resolve_ref_lookup`
    /// (`@e1`) 不得直接返回旧 selector，而必须走 role/name 重定位，解析到**当前页面**
    /// 上唯一同名元素；否则报错，绝不按编号点。
    ///
    /// 注：当前工作树里 `src/cli/cmd_action.rs`（非本组文件，另一并行会话在改）有
    /// 编译错误，`cargo test` 会先在该文件失败、跑不到这里；等主控合并后这条用例
    /// 会随 `cargo test` 自动执行。纯函数层的等价断言在 `cdp::regression_tests`
    /// 与下方 `restored_ref_*` 用例里，不受该文件阻塞。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn standard_loop_survives_daemon_restart() {
        use crate::server::tests::test_state_with_session;
        let (mut state, mut frames, _shutdown) =
            test_state_with_session("browser-a", "profile-1", "601607944").await;
        let session_key = crate::protocol::make_session_key("browser-a", "profile-1", "601607944");

        // ① 模拟「重启前」：一份带旧 selector / backendNodeId 的快照被持久化。
        let mut refs = HashMap::new();
        refs.insert(
            "@e1".to_string(),
            ElementRef {
                ref_id: "@e1".to_string(),
                backend_dom_node_id: 12345,
                selector: Some("#stale-button".to_string()),
                index: 0,
                role: "button".to_string(),
                name: "Go".to_string(),
                value: None,
                description: None,
                dom: None,
            },
        );
        let before = SnapshotCache {
            generation: 4,
            url: "https://example.com".to_string(),
            refs,
        };
        {
            let mut driver = state.driver.write().await;
            driver.snapshots.insert(session_key.clone(), before.clone());
        }
        // ② 模拟 daemon 重启：内存全丢，只剩盘上的引用元数据。
        let persisted = PersistedSnapshot::from_cache(&session_key, &before);
        {
            let mut driver = state.driver.write().await;
            driver.snapshots.clear();
        }
        state.restore_state = Arc::new(Mutex::new(restored_state_for_tests(HashMap::from([(
            session_key.clone(),
            persisted,
        )]))));

        // ③ 重启后第一次用到该标签：恢复成 generation == 0 的缓存。
        assert!(ensure_restored_snapshot(&state, &session_key).await);
        let restored = {
            let driver = state.driver.read().await;
            driver
                .snapshots
                .get(&session_key)
                .cloned()
                .expect("restored")
        };
        assert_eq!(restored.generation, RESTORED_SNAPSHOT_GENERATION);
        assert!(restored.refs["@e1"].selector.is_none());
        assert_eq!(restored.refs["@e1"].backend_dom_node_id, 0);

        // ④ 标准循环 `click @e1`：不返回旧 selector，而是按 role+name 在当前页面定位。
        // 重定位要走一次页面内快照注入（`relocate_ref_selector`），测试里由本函数
        // 扮演扩展：读到下发的 exec 帧后按 mock 的 `__abcSnapshot` 形状回包。
        // 重定位要走一次页面内快照注入：测试里扮演扩展，读到下发的 exec 帧后
        // 直接通过 exec 登记表回包（等价于 background.js 回 `type:"result"`）。
        let state_for_reply = state.clone();
        let responder = tokio::spawn(async move {
            let frame = frames.recv().await.expect("relocate 应下发一次 exec");
            let payload: Value = serde_json::from_str(&frame).expect("exec 帧是 JSON");
            assert!(
                payload["code"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("__abcSnapshot"),
                "重定位只能走页面内快照：{frame}"
            );
            let exec_id = payload["id"].as_str().expect("exec id").to_string();
            let pending = state_for_reply.execs.lock().await.take(&exec_id);
            let pending = pending.expect("等待中的 exec 应仍在登记表里");
            let _ = pending.tx.send(Ok(crate::protocol::ExecResult {
                data: Some(json!({
                    "ok": true,
                    "url": "https://example.com",
                    "title": "test",
                    "items": [
                        { "ref": "@e1", "role": "button", "name": "Go", "selector": "#go" }
                    ],
                })),
                result: None,
                closed: None,
                new_tabs: None,
            }));
        });
        let lookup = resolve_ref_lookup(
            &state,
            &session_key,
            "@e1",
            std::time::Duration::from_secs(2),
        )
        .await
        .expect("标准循环 snapshot→click 跨重启可用")
        .expect("@e1 是 ref 目标");
        responder.await.expect("responder 正常结束");
        assert!(lookup.relocated, "重启恢复的引用必须走语义重定位");
        assert_ne!(lookup.selector.as_deref(), Some("#stale-button"));
        // 当前页面上唯一同名元素：mock 侧给 `button[name=Go]`（selector `#go`）。
        assert_eq!(lookup.selector.as_deref(), Some("#go"));
        assert_eq!(lookup.backend_dom_node_id, 0);
    }

    /// 磁盘形态：写出的 JSON 只含摘要与 role/name/index；写到**显式临时文件**后
    /// 再读回，确认落盘/读盘接线与恢复判定。
    ///
    /// 刻意不碰进程级 `ATB_HOME`：整套并行 `cargo test` 时它会被其它用例改掉，
    /// 这个用例曾因此在全量运行下偶发失败。这里直接给 `*_to` 系列传临时路径。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn flush_writes_only_digests_and_reloads_by_live_url() {
        use crate::server::tests::test_state_with_session;
        let dir = std::env::temp_dir().join(format!(
            "atb-snapshot-refs-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        // 守卫在作用域结束（含 panic）时清理临时目录。
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(dir.clone());
        let store_path = dir.join("snapshot-refs.json");

        let (mut state, _frames, _shutdown) =
            test_state_with_session("browser-a", "profile-1", "601607944").await;
        let session_key = crate::protocol::make_session_key("browser-a", "profile-1", "601607944");
        let mut refs = HashMap::new();
        refs.insert(
            "@e1".to_string(),
            ElementRef {
                ref_id: "@e1".to_string(),
                backend_dom_node_id: 77,
                selector: Some("#stale".to_string()),
                index: 0,
                role: "button".to_string(),
                name: "Go".to_string(),
                value: Some("sensitive-input-value".to_string()),
                description: None,
                dom: None,
            },
        );
        let cache = SnapshotCache {
            generation: 2,
            url: "https://example.com/checkout?token=secret".to_string(),
            refs,
        };
        persist_snapshot_to(&state, &session_key, &cache, Some(&store_path)).await;

        // 盘上内容：能读到、不含 URL 原文 / 查询串 / 输入值 / 旧 selector。
        let raw = std::fs::read_to_string(&store_path).expect("落盘文件应存在");
        assert!(!raw.contains("checkout"), "URL 原文不应落盘: {raw}");
        assert!(!raw.contains("secret"), "URL 查询串不应落盘: {raw}");
        assert!(
            !raw.contains("sensitive-input-value"),
            "value 不应落盘: {raw}"
        );
        assert!(!raw.contains("#stale"), "旧 selector 不应落盘: {raw}");
        assert!(raw.contains("Go"), "role+name 必须保留用于恢复: {raw}");
        assert!(
            raw.contains(&url_digest("https://example.com/checkout?token=secret")),
            "应落 URL 摘要: {raw}"
        );

        // 模拟重启：内存表清空，等恢复时懒读盘（读的是同一个显式路径）。
        state.restore_state = Arc::new(Mutex::new(SnapshotRestoreState::default()));
        {
            // 活会话 URL 与拍摄时一致（恢复比对的就是它）。
            let mut driver = state.driver.write().await;
            driver.snapshots.clear();
            if let Some(session) = driver.sessions.get_mut(&session_key) {
                session.info.url = "https://example.com/checkout?token=secret".to_string();
            }
        }
        assert!(
            ensure_restored_snapshot_from(&state, &session_key, Some(&store_path)).await,
            "同会话 / 同 URL（摘要一致）/ TTL 内应恢复"
        );
        let restored = {
            let driver = state.driver.read().await;
            driver
                .snapshots
                .get(&session_key)
                .cloned()
                .expect("restored")
        };
        assert_eq!(restored.generation, RESTORED_SNAPSHOT_GENERATION);
        assert_eq!(restored.url, "https://example.com/checkout?token=secret");
        assert!(restored.refs["@e1"].selector.is_none());
        assert_eq!(restored.refs["@e1"].backend_dom_node_id, 0);
        assert_eq!(restored.refs["@e1"].name, "Go");
        assert!(restored.refs["@e1"].value.is_none(), "value 不恢复");

        // URL 摘要不同（页面已导航）时不恢复。
        state.restore_state = Arc::new(Mutex::new(SnapshotRestoreState::default()));
        {
            let mut driver = state.driver.write().await;
            driver.snapshots.clear();
            if let Some(session) = driver.sessions.get_mut(&session_key) {
                session.info.url = "https://example.com/other".to_string();
            }
        }
        assert!(
            !ensure_restored_snapshot_from(&state, &session_key, Some(&store_path)).await,
            "URL 变了不能拿旧引用恢复"
        );
    }

    /// 编号相同但 role/name 不同时，恢复出的引用必须按语义定位（不信任编号本身）。
    /// 这里在纯函数层验证「恢复出的 @e1 携带的是重启前的 role/name」，而匹配由
    /// `relocate_ref_selector` 保证唯一性。
    #[test]
    fn restored_ref_keeps_semantic_identity() {
        let cache = cache_with("https://example.test/a", &[("@e1", 0, "button", "删除")]);
        let persisted = PersistedSnapshot::from_cache("k", &cache);
        let restored = restored_ref_map(&persisted);
        assert_eq!(restored["@e1"].role, "button");
        assert_eq!(restored["@e1"].name, "删除");
    }
}

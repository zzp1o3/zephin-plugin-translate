//! 翻译历史记录与上次翻译内容持久化。
//!
//! - 历史文件：`<data_dir>/translate/history.json`（最新在前）；
//! - 每条记录按「服务提供方 + 源语言 + 目标语言 + 原文」匹配复用；
//! - 单条记录最多复用 [`MAX_REUSE`] 次，超过后重新调用翻译服务并刷新该记录；
//! - 上次翻译内容：`<data_dir>/translate/last.json`，供快捷键直接呼出翻译面板时显示。

use std::path::PathBuf;

use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::config::{language_label, resolve_languages, Config, LanguagePlan};

/// 单条历史记录最多可被复用的次数。
pub const MAX_REUSE: u32 = 2;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HistoryEntry {
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub translated: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub source_lang: String,
    #[serde(default)]
    pub target_lang: String,
    #[serde(default)]
    pub reuse_count: u32,
    #[serde(default)]
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProviderResult {
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub error: Option<String>,
    /// 本次译文是否来自历史记录复用
    #[serde(default)]
    pub reused: bool,
    #[serde(default)]
    pub reuse_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LastTranslation {
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub direction: String,
    #[serde(default)]
    pub source_lang: String,
    #[serde(default)]
    pub target_lang: String,
    #[serde(default)]
    pub primary: Option<ProviderResult>,
    #[serde(default)]
    pub secondary: Option<ProviderResult>,
    #[serde(default)]
    pub compare_enabled: bool,
}

fn translate_dir(data_dir: &str) -> PathBuf {
    PathBuf::from(data_dir).join("translate")
}

pub fn history_path(data_dir: &str) -> PathBuf {
    translate_dir(data_dir).join("history.json")
}

pub fn last_path(data_dir: &str) -> PathBuf {
    translate_dir(data_dir).join("last.json")
}

/// 损坏文件备份为 `<原文件名>.corrupt`，原文件移走以便下次重新生成空/新文件。
fn backup_corrupt(path: &PathBuf) {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| "history.json".into());
    name.push(".corrupt");
    let backup = path.with_file_name(name);
    let _ = std::fs::remove_file(&backup);
    if std::fs::rename(path, &backup).is_err() {
        // rename 失败（如目标被占用）时退回复制 + 删除原文件
        let _ = std::fs::copy(path, &backup);
        let _ = std::fs::remove_file(path);
    }
}

fn read_json<T: DeserializeOwned>(path: &PathBuf) -> Option<T> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => {
            eprintln!("读取 {} 失败：{err}", path.display());
            return None;
        }
    };
    match serde_json::from_slice(&bytes) {
        Ok(value) => Some(value),
        Err(err) => {
            eprintln!(
                "解析 {} 失败（已备份为 .corrupt）：{err}",
                path.display()
            );
            backup_corrupt(path);
            None
        }
    }
}

/// 同目录临时文件 + flush/sync + 原子 rename，避免多进程同时写时读到半截 JSON。
fn write_json_atomic(path: &PathBuf, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().ok_or_else(|| "无效的目标路径".to_string())?;
    std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
    let tmp = crate::ipc_lock::unique_temp_path_for(path, "tmp");
    let result = (|| -> Result<(), String> {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| format!("创建临时文件失败：{e}"))?;
        file.write_all(bytes)
            .map_err(|e| format!("写入临时文件失败：{e}"))?;
        file.flush().map_err(|e| format!("刷新临时文件失败：{e}"))?;
        file.sync_all().map_err(|e| format!("同步临时文件失败：{e}"))?;
        drop(file);
        crate::ipc_lock::rename_replace(&tmp, path).map_err(|e| format!("替换目标文件失败：{e}"))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn write_json<T: Serialize>(path: &PathBuf, value: &T) {
    match serde_json::to_vec_pretty(value) {
        Ok(bytes) => {
            if let Err(err) = write_json_atomic(path, &bytes) {
                eprintln!("写入 {} 失败：{err}", path.display());
            }
        }
        Err(err) => eprintln!("序列化 {} 失败：{err}", path.display()),
    }
}

/// 历史文件跨进程读改写锁（主进程裁剪历史、弹窗进程复用/记录历史都会用到）。
const HISTORY_LOCK_NAME: &str = "Local\\ZephinTranslateHistoryLock";

fn with_history_lock<T>(f: impl FnOnce() -> T) -> T {
    let _guard = crate::ipc_lock::NamedMutex::acquire(HISTORY_LOCK_NAME, 10_000);
    if _guard.is_none() {
        eprintln!("获取历史文件锁超时，继续执行（原子写仍可保证文件不损坏）");
    }
    f()
}

pub fn now_string() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M").to_string()
}

pub fn load_history(data_dir: &str) -> Vec<HistoryEntry> {
    read_json::<Vec<HistoryEntry>>(&history_path(data_dir)).unwrap_or_default()
}

pub fn save_history(data_dir: &str, entries: &[HistoryEntry]) {
    write_json(&history_path(data_dir), &entries);
}

/// 按历史上限裁剪已有历史（跨进程加锁，读改写一次完成）。
pub fn trim_history(data_dir: &str, limit: u32) {
    with_history_lock(|| {
        let mut entries = load_history(data_dir);
        let before = entries.len();
        prune_history(&mut entries, limit);
        if entries.len() != before {
            save_history(data_dir, &entries);
        }
    });
}

pub fn prune_history(entries: &mut Vec<HistoryEntry>, limit: u32) {
    let limit = limit.max(1) as usize;
    if entries.len() > limit {
        entries.truncate(limit);
    }
}

#[allow(dead_code)]
pub fn clear_history(data_dir: &str) {
    save_history(data_dir, &[]);
}

fn entry_matches(
    entry: &HistoryEntry,
    provider: &str,
    source_lang: &str,
    target_lang: &str,
    source: &str,
) -> bool {
    entry.provider == provider
        && entry.source_lang == source_lang
        && entry.target_lang == target_lang
        && entry.source.trim() == source.trim()
}

/// 查找可复用的历史记录；命中且未超过复用上限时把复用次数 +1 并返回记录。
pub fn lookup_reuse(
    data_dir: &str,
    provider: &str,
    source_lang: &str,
    target_lang: &str,
    source: &str,
) -> Option<HistoryEntry> {
    with_history_lock(|| {
        let mut entries = load_history(data_dir);
        let pos = entries.iter().position(|e| {
            entry_matches(e, provider, source_lang, target_lang, source)
        })?;
        if entries[pos].reuse_count >= MAX_REUSE {
            return None;
        }
        entries[pos].reuse_count += 1;
        let out = entries[pos].clone();
        save_history(data_dir, &entries);
        Some(out)
    })
}

/// 写入/刷新一条历史记录（同一匹配键的旧记录会被原地刷新并重置复用计数）。
pub fn record_translation(
    data_dir: &str,
    limit: u32,
    provider: &str,
    source_lang: &str,
    target_lang: &str,
    source: &str,
    translated: &str,
    note: &str,
) {
    with_history_lock(|| {
        let mut entries = load_history(data_dir);
        if let Some(pos) = entries.iter().position(|e| {
            entry_matches(e, provider, source_lang, target_lang, source)
        }) {
            let mut entry = entries.remove(pos);
            entry.source = source.trim().to_string();
            entry.translated = translated.to_string();
            entry.note = note.to_string();
            entry.reuse_count = 0;
            entry.created_at = now_string();
            entries.insert(0, entry);
        } else {
            entries.insert(
                0,
                HistoryEntry {
                    source: source.trim().to_string(),
                    translated: translated.to_string(),
                    note: note.to_string(),
                    provider: provider.to_string(),
                    source_lang: source_lang.to_string(),
                    target_lang: target_lang.to_string(),
                    reuse_count: 0,
                    created_at: now_string(),
                },
            );
        }
        prune_history(&mut entries, limit.max(1));
        save_history(data_dir, &entries);
    });
}

pub fn load_last(data_dir: &str) -> Option<LastTranslation> {
    read_json::<LastTranslation>(&last_path(data_dir))
}

pub fn save_last(data_dir: &str, last: &LastTranslation) {
    write_json(&last_path(data_dir), last);
}

/// 弹窗翻译使用：按语言计划翻译一段文本，优先复用未超次数的历史记录，
/// 否则调用翻译服务并在成功后写入历史。错误保存在 `ProviderResult::error` 中。
pub fn translate_cached(
    cfg: &Config,
    data_dir: &str,
    text: &str,
    provider_id: &str,
    plan: &LanguagePlan,
    force_refresh: bool,
) -> ProviderResult {
    if plan.skip {
        return ProviderResult {
            provider: provider_id.to_string(),
            note: format!("原文已是{}，未翻译", language_label(plan.target)),
            ..Default::default()
        };
    }
    if !force_refresh {
        if let Some(entry) = lookup_reuse(data_dir, provider_id, plan.source, plan.target, text) {
            let reuse_note = format!(
                "已复用历史记录（{}/{}）",
                entry.reuse_count, MAX_REUSE
            );
            let note = if entry.note.trim().is_empty() {
                reuse_note
            } else {
                format!("{} · {}", entry.note, reuse_note)
            };
            return ProviderResult {
                provider: provider_id.to_string(),
                text: entry.translated,
                note,
                reused: true,
                reuse_count: entry.reuse_count,
                ..Default::default()
            };
        }
    }
    let mut provider_cfg = cfg.clone();
    provider_cfg.provider_preset = provider_id.to_string();
    match crate::providers::translate_with_fallback(&provider_cfg, text, plan.source, plan.target) {
        Ok(attempt) => {
            // 兜底成功时按实际提供方入库，保证结果标题与历史记录和真实服务一致
            record_translation(
                data_dir,
                cfg.history_limit,
                &attempt.provider,
                plan.source,
                plan.target,
                text,
                &attempt.text,
                &attempt.note,
            );
            ProviderResult {
                provider: attempt.provider,
                text: attempt.text,
                note: attempt.note,
                error: None,
                reused: false,
                reuse_count: 0,
            }
        }
        Err(err) => ProviderResult {
            provider: provider_id.to_string(),
            error: Some(err),
            ..Default::default()
        },
    }
}

/// 计算某段文本的翻译语言计划（供调用方保存方向并传给 [`translate_cached`]）。
pub fn plan_for(cfg: &Config, text: &str) -> LanguagePlan {
    resolve_languages(cfg, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> String {
        let dir = std::env::temp_dir().join(format!(
            "zephin-translate-history-test-{}-{}-{}",
            std::process::id(),
            tag,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        dir.display().to_string()
    }

    #[test]
    fn reuse_is_limited_to_two_times() {
        let dir = temp_dir("reuse");
        record_translation(&dir, 10, "microsoft", "en", "zh-Hans", "Hello", "你好", "");
        for expected in 1..=2 {
            let hit = lookup_reuse(&dir, "microsoft", "en", "zh-Hans", "Hello").unwrap();
            assert_eq!(hit.translated, "你好");
            assert_eq!(hit.reuse_count, expected);
        }
        assert!(lookup_reuse(&dir, "microsoft", "en", "zh-Hans", "Hello").is_none());
        // 其他提供方/语言不共享记录
        assert!(lookup_reuse(&dir, "google", "en", "zh-Hans", "Hello").is_none());
        record_translation(&dir, 10, "microsoft", "en", "zh-Hans", "Hello", "你好呀", "");
        let hit = lookup_reuse(&dir, "microsoft", "en", "zh-Hans", "Hello").unwrap();
        assert_eq!(hit.translated, "你好呀");
        assert_eq!(hit.reuse_count, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn history_prunes_to_limit() {
        let dir = temp_dir("limit");
        for i in 0..5 {
            record_translation(
                &dir,
                3,
                "microsoft",
                "en",
                "zh-Hans",
                &format!("text {i}"),
                "译文",
                "",
            );
        }
        let entries = load_history(&dir);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].source, "text 4");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn atomic_write_leaves_valid_json_and_no_temp_files() {
        let dir = temp_dir("atomic");
        record_translation(&dir, 10, "microsoft", "en", "zh-Hans", "Hello", "你好", "");
        let path = history_path(&dir);
        let raw = std::fs::read(&path).unwrap();
        let parsed: Vec<HistoryEntry> = serde_json::from_slice(&raw).unwrap();
        assert_eq!(parsed.len(), 1);
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn corrupt_history_is_backed_up_then_reset() {
        let dir = temp_dir("corrupt");
        let path = history_path(&dir);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"{not valid json").unwrap();
        let entries = load_history(&dir);
        assert!(entries.is_empty());
        let backup = path.with_file_name("history.json.corrupt");
        assert!(backup.is_file());
        assert!(!path.exists());
        // 再写入新记录能正常生成新文件
        record_translation(&dir, 10, "microsoft", "en", "zh-Hans", "Hi", "嗨", "");
        assert_eq!(load_history(&dir).len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn concurrent_record_write_keeps_file_valid() {
        let dir = temp_dir("concurrent");
        let mut handles = Vec::new();
        for t in 0..4 {
            let dir = dir.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..5 {
                    record_translation(
                        &dir,
                        100,
                        "microsoft",
                        "en",
                        "zh-Hans",
                        &format!("text {t}-{i}"),
                        "译文",
                        "",
                    );
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let entries = load_history(&dir);
        assert_eq!(entries.len(), 20);
        let _ = std::fs::remove_dir_all(dir);
    }
}

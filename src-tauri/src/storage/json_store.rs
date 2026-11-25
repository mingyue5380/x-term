//! 应用数据目录管理及 JSON 文件的原子读写。
//!
//! 应用数据目录在 Windows 下为 `%APPDATA%/x-term`，在 macOS 下为
//! `~/Library/Application Support/x-term`，在 Linux 下为 `~/.local/share/x-term`
//! （由 [`dirs::data_dir`] 给出平台基目录）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::error::{AppError, AppResult};

/// 应用在用户数据目录下使用的子目录名。
const APP_DIR_NAME: &str = "x-term";

/// 全局写锁：序列化所有 JSON 写入（文件小、低频），避免并发写同一文件时
/// load-modify-save 互相覆盖或两个进程内写入共用 tmp 文件名互相踩踏。
static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// tmp 文件序号：保证每次写入使用唯一临时文件名，防止并发写时同路径
/// `<path>.tmp` 互相覆盖（一个写一半另一个 rename，产生损坏文件）。
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 返回应用数据目录，并确保它存在。
///
/// - Windows: `%APPDATA%/x-term`
/// - macOS:   `~/Library/Application Support/x-term`
/// - Linux:   `~/.local/share/x-term`
pub fn app_data_dir() -> AppResult<PathBuf> {
    let base =
        dirs::data_dir().ok_or_else(|| AppError::Config("无法确定系统应用数据目录".to_string()))?;
    let dir = base.join(APP_DIR_NAME);
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// 从 JSON 文件读取并反序列化。
///
/// 文件不存在时返回 [`AppError::InvalidInput`]，调用方可以据此判断并使用默认值或
/// 创建新文件；如需更便利的版本，请使用 [`read_json_or_default`]。
pub fn read_json<T: DeserializeOwned>(path: &Path) -> AppResult<T> {
    if !path.exists() {
        return Err(AppError::InvalidInput(format!(
            "文件不存在: {}",
            path.display()
        )));
    }
    let content = std::fs::read_to_string(path)?;
    let value = serde_json::from_str(&content)?;
    Ok(value)
}

/// 从 JSON 文件读取；文件不存在或解析失败时返回 `T::default()`。
///
/// 文件**存在但解析失败**（损坏）时，先把损坏文件改名为
/// `<path>.corrupt-<pid>-<seq>` 留证并记录日志，再返回默认值——绝不静默吞掉：
/// 若直接返回默认值，下次保存会把损坏文件覆盖，原配置永久丢失且无备份。
/// 改名留证后，用户可以事后从 .corrupt 文件恢复，或至少定位损坏原因。
pub fn read_json_or_default<T>(path: &Path) -> AppResult<T>
where
    T: Default + DeserializeOwned,
{
    if !path.exists() {
        return Ok(T::default());
    }
    let content = std::fs::read_to_string(path)?;
    match serde_json::from_str::<T>(&content) {
        Ok(v) => Ok(v),
        Err(e) => {
            // 损坏：改名留证而非静默丢弃。
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let backup = path.with_extension(format!("corrupt-{}-{}", std::process::id(), seq));
            if std::fs::rename(path, &backup).is_ok() {
                log::warn!(
                    "配置文件 `{}` 解析失败（{}），已改名为 `{}` 留证，本次使用默认配置",
                    path.display(),
                    e,
                    backup.display()
                );
            } else {
                log::warn!(
                    "配置文件 `{}` 解析失败（{}），且改名留证失败，本次使用默认配置（原文件将保留在磁盘上）",
                    path.display(),
                    e
                );
            }
            Ok(T::default())
        }
    }
}

/// 三方合并（多开实例同时修改同一份 JSON 时的冲突消解）。
///
/// `base` 是本进程**上次加载**到的快照（前端内存副本的基线），`mine` 是本次
/// 提交的完整副本，`disk` 是磁盘上的最新副本（可能已被另一实例修改）。
///
/// 规则：
/// - `mine == base`（本实例没动这个字段）→ 取 `disk`：保留其它实例的修改；
/// - `disk == base`（其它实例没动）或两边结果一致 → 取 `mine`；
/// - 两边都改了同一个值 → 取 `mine`（用户刚做的修改不能被静默丢弃）；
/// - 两边都是对象时**递归按字段**处理；数组按整体比较（字段级粒度已足够：
///   用户改的是某个开关，而不是数组里的半个元素）。
///
/// 关键点：`base` 必须保持"前端加载时的值"，不能每次保存后改成合并结果——
/// 否则前端内存里没有的（别的实例刚加进来的）字段，下一次保存会被判成
/// "本实例改过"而覆盖掉。
pub fn merge_three_way(base: &serde_json::Value, mine: &serde_json::Value, disk: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value;

    if mine == base {
        return disk.clone();
    }
    if disk == base || mine == disk {
        return mine.clone();
    }
    if let (Value::Object(b), Value::Object(m), Value::Object(d)) = (base, mine, disk) {
        // 三边键的并集（BTreeSet 保证输出顺序稳定，便于肉眼比对文件）。
        let keys: std::collections::BTreeSet<&String> =
            b.keys().chain(m.keys()).chain(d.keys()).collect();
        let mut out = serde_json::Map::new();
        for k in keys {
            let bv = b.get(k);
            let mv = m.get(k);
            let dv = d.get(k);
            let merged = match (bv, mv, dv) {
                (_, Some(mv), Some(dv)) => {
                    let bv = bv.cloned().unwrap_or(Value::Null);
                    merge_three_way(&bv, mv, dv)
                }
                // 本实例删了该字段：别人没动 → 保持删除；别人改了 → 保留别人的。
                (Some(bv), None, Some(dv)) => {
                    if dv == bv {
                        continue;
                    }
                    dv.clone()
                }
                (None, None, Some(dv)) => dv.clone(),
                // 别人删了：本实例没动 → 跟随删除；本实例改过 → 保留。
                (Some(bv), Some(mv), None) => {
                    if mv == bv {
                        continue;
                    }
                    mv.clone()
                }
                (None, Some(mv), None) => mv.clone(),
                // 三方都已删除 → 保持删除。
                (Some(_), None, None) | (None, None, None) => continue,
            };
            out.insert(k.clone(), merged);
        }
        return Value::Object(out);
    }
    // 类型不同或都不是对象：冲突取本实例。
    mine.clone()
}

/// 把值序列化为 JSON 并原子化写入。
///
/// 写入流程：先写到唯一临时文件（`"<path>.tmp-<pid>-<seq>"`），再两阶段替换：
/// 1. 若目标已存在，先把它 rename 成唯一备份名 `"<path>.bak-<pid>-<seq>"`
///    （rename 不删除任何数据，这一步失败则目标文件原样保留、直接报错）；
/// 2. 把临时文件 rename 到目标路径（rename 在同一文件系统上是原子的）；
/// 3. 成功后删除 .bak 备份。
///
/// 相比"先删除目标再 rename"（Windows 上 rename 不能覆盖已存在文件，旧实现
/// 先删目标），两阶段方案在任意一步之间崩溃都不会出现"目标文件消失"的窗口：
/// 目标路径要么是旧内容、要么是完整新内容，最多残留 .bak/.tmp 文件。
/// 所有写入经全局 [`WRITE_LOCK`] 串行化，且 tmp/bak 文件名每次唯一，
/// 避免并发写同一路径时互相覆盖。
pub fn write_json<T: Serialize>(path: &Path, v: &T) -> AppResult<()> {
    // 全局串行化写（内容小、调用低频，全局锁足够）。
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    // 确保父目录存在。
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_extension(format!("tmp-{}-{}", std::process::id(), seq));
    {
        let content = serde_json::to_string_pretty(v)?;
        std::fs::write(&tmp_path, content)?;
    }

    // 阶段 1：目标已存在时先挪到 .bak（唯一名，不会覆盖任何已有文件）。
    let bak_path = path.with_extension(format!("bak-{}-{}", std::process::id(), seq));
    if path.exists() {
        std::fs::rename(path, &bak_path)?;
    }

    // 阶段 2：临时文件 rename 到目标路径。
    if let Err(e) = std::fs::rename(&tmp_path, path) {
        // 失败：把旧文件从 .bak 挪回原位（best-effort），并清理临时文件，
        // 保证目标路径不因本次失败而丢失数据。
        if bak_path.exists() {
            let _ = std::fs::rename(&bak_path, path);
        }
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e.into());
    }

    // 阶段 3：新文件已就位，删除备份。
    if bak_path.exists() {
        if let Err(e) = std::fs::remove_file(&bak_path) {
            // 删不掉只留一份 .bak 残件（内容为旧数据），不影响正确性。
            log::warn!("删除旧文件备份 `{}` 失败: {}", bak_path.display(), e);
        }
    }
    Ok(())
}

/// 一组文件的「预备—提交」式替换，给「多处要么都换、要么都不换」的提交点用
/// （备份导入 / 配置同步：`settings.json`、`mcp.json` 与数据库事务一起生效）。
///
/// - [`Self::stage`]：把新内容写成临时文件，目标不变。所有可能失败的写盘都在
///   这一步做完，失败时磁盘上什么都没变。
/// - [`Self::install_and`]：提交点。先把各文件两阶段替换到位（同 [`write_json`]），
///   再执行调用方的最后一步（通常是提交数据库事务）。中间任何一步失败，已替换
///   的文件全部回退成替换之前的样子，错误原样返回。
///
/// 整段持有 [`WRITE_LOCK`]，期间不会有别的 [`write_json`] 插进来。
#[derive(Default)]
pub struct StagedWrites {
    /// `(目标路径, 已写好的临时文件)`。
    items: Vec<(PathBuf, PathBuf)>,
}

/// 已经替换到位的一组文件：要么保留新文件，要么回退。
struct Installed {
    /// `(目标路径, 替换前旧文件的留底；原本不存在则为 None)`。
    items: Vec<(PathBuf, Option<PathBuf>)>,
}

impl Installed {
    /// 保留新文件，删除旧文件的留底。
    fn keep(self) {
        for (_, bak) in self.items {
            if let Some(bak) = bak {
                if let Err(e) = std::fs::remove_file(&bak) {
                    // 删不掉只留一份 .bak 残件（内容为旧数据），不影响正确性。
                    log::warn!("删除旧文件备份 `{}` 失败: {}", bak.display(), e);
                }
            }
        }
    }

    /// 把文件恢复成替换之前的样子（尽力而为，失败只记日志）。
    fn restore(&self) {
        for (target, bak) in self.items.iter().rev() {
            // Windows 上 rename 不能覆盖已存在的文件：先移走新文件，再把旧文件挪回。
            if target.exists() {
                if let Err(e) = std::fs::remove_file(target) {
                    log::error!("回退 `{}` 时删除新文件失败: {}", target.display(), e);
                }
            }
            if let Some(bak) = bak {
                if let Err(e) = std::fs::rename(bak, target) {
                    log::error!(
                        "回退 `{}` 时恢复旧文件失败（旧内容留在 `{}`）: {}",
                        target.display(),
                        bak.display(),
                        e
                    );
                }
            }
        }
    }
}

impl StagedWrites {
    /// 预备一个文件：新内容写到 `<path>.tmp-<pid>-<seq>`，目标不变。
    pub fn stage<T: Serialize>(&mut self, path: &Path, v: &T) -> AppResult<()> {
        let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = path.with_extension(format!("tmp-{}-{}", std::process::id(), seq));
        std::fs::write(&tmp_path, serde_json::to_string_pretty(v)?)?;
        self.items.push((path.to_path_buf(), tmp_path));
        Ok(())
    }

    /// 只替换文件、没有后续步骤的提交点（任一步失败全部回退）。
    pub fn install(self) -> AppResult<()> {
        self.install_and(|| Ok::<(), AppError>(()))
    }

    /// 提交点：文件替换到位后执行 `final_step`。它成功则保留新文件；失败则把
    /// 文件回退成替换之前的样子，错误原样返回。文件替换本身失败时同样全部回退。
    pub fn install_and<T>(self, final_step: impl FnOnce() -> AppResult<T>) -> AppResult<T> {
        let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let mut installed = Installed {
            items: Vec::with_capacity(self.items.len()),
        };
        for (target, tmp_path) in self.items {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let bak_path = target.with_extension(format!("bak-{}-{}", std::process::id(), seq));
            let had_old = target.exists();
            let replaced = (|| -> std::io::Result<()> {
                if had_old {
                    std::fs::rename(&target, &bak_path)?;
                }
                std::fs::rename(&tmp_path, &target)?;
                Ok(())
            })();
            match replaced {
                Ok(()) => installed.items.push((target, had_old.then_some(bak_path))),
                Err(e) => {
                    // 这个文件：旧文件挪回原位、临时文件清掉；之前已替换的全部回退。
                    if had_old && bak_path.exists() {
                        let _ = std::fs::rename(&bak_path, &target);
                    }
                    let _ = std::fs::remove_file(&tmp_path);
                    installed.restore();
                    return Err(e.into());
                }
            }
        }

        match final_step() {
            Ok(value) => {
                installed.keep();
                Ok(value)
            }
            Err(e) => {
                installed.restore();
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{AppError, StagedWrites, merge_three_way};
    use serde_json::json;

    /// 独立的临时目录，测试结束尽力删除。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default();
            let dir = std::env::temp_dir().join(format!(
                "xterm-json-store-{tag}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
        /// 目录里的文件名（排序后），用来断言没有残留的 tmp / bak。
        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(&self.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    /// 两个文件一起换：都变成新内容，不留 tmp / bak 残件。
    #[test]
    fn staged_replaces_every_file_on_success() {
        let dir = TempDir::new("ok");
        let (a, b) = (dir.path("a.json"), dir.path("b.json"));
        std::fs::write(&a, r#"{"v":"old-a"}"#).unwrap();
        std::fs::write(&b, r#"{"v":"old-b"}"#).unwrap();

        let mut staged = StagedWrites::default();
        staged.stage(&a, &json!({"v": "new-a"})).unwrap();
        staged.stage(&b, &json!({"v": "new-b"})).unwrap();
        staged.install().unwrap();

        assert!(read(&a).contains("new-a"));
        assert!(read(&b).contains("new-b"));
        assert_eq!(dir.names(), ["a.json", "b.json"]);
    }

    /// #35：最后一步（数据库事务提交）失败时，文件必须回到替换之前。
    #[test]
    fn staged_rolls_back_when_final_step_fails() {
        let dir = TempDir::new("final-fails");
        let (a, b) = (dir.path("a.json"), dir.path("b.json"));
        std::fs::write(&a, "old-a").unwrap();
        std::fs::write(&b, "old-b").unwrap();

        let mut staged = StagedWrites::default();
        staged.stage(&a, &json!("new-a")).unwrap();
        staged.stage(&b, &json!("new-b")).unwrap();
        let err = staged
            .install_and(|| Err::<(), AppError>(AppError::InvalidInput("commit failed".into())))
            .unwrap_err();

        assert!(err.to_string().contains("commit failed"));
        assert_eq!(read(&a), "old-a");
        assert_eq!(read(&b), "old-b");
        assert_eq!(dir.names(), ["a.json", "b.json"]);
    }

    /// #35：替换到一半失败（这里让第二个文件的临时文件消失），第一个文件也要回退。
    #[test]
    fn staged_rolls_back_when_a_replace_fails_midway() {
        let dir = TempDir::new("midway");
        let (a, b) = (dir.path("a.json"), dir.path("b.json"));
        std::fs::write(&a, "old-a").unwrap();
        std::fs::write(&b, "old-b").unwrap();

        let mut staged = StagedWrites::default();
        staged.stage(&a, &json!("new-a")).unwrap();
        staged.stage(&b, &json!("new-b")).unwrap();
        // 同模块内可以碰私有字段：抽掉第二个文件的临时文件，制造改名失败。
        std::fs::remove_file(&staged.items[1].1).unwrap();
        assert!(staged.install().is_err());

        assert_eq!(read(&a), "old-a");
        assert_eq!(read(&b), "old-b");
        assert_eq!(dir.names(), ["a.json", "b.json"]);
    }

    /// #35：替换前不存在的文件，回退后应当重新不存在，而不是留下新文件。
    #[test]
    fn staged_rollback_removes_file_that_did_not_exist() {
        let dir = TempDir::new("fresh");
        let c = dir.path("c.json");
        assert!(!c.exists());

        let mut staged = StagedWrites::default();
        staged.stage(&c, &json!("new")).unwrap();
        staged
            .install_and(|| Err::<(), AppError>(AppError::InvalidInput("boom".into())))
            .unwrap_err();

        assert!(
            !c.exists(),
            "a file that did not exist before must be gone again"
        );
        assert!(dir.names().is_empty(), "{:?}", dir.names());
    }

    /// 多开：两个实例各改各的字段，合并后两边的修改都保留（2026-11-25 审查 A5）。
    #[test]
    fn three_way_keeps_both_edits() {
        let base = json!({"a": 1, "b": 2, "c": {"x": 1, "y": 2}});
        let mine = json!({"a": 10, "b": 2, "c": {"x": 1, "y": 2}}); // 本实例改 a
        let disk = json!({"a": 1, "b": 20, "c": {"x": 1, "y": 9}}); // 另一实例改 b、c.y
        assert_eq!(
            merge_three_way(&base, &mine, &disk),
            json!({"a": 10, "b": 20, "c": {"x": 1, "y": 9}})
        );
    }

    /// 同一个值两边都改了：取本实例（用户刚做的修改不能被静默丢弃）。
    #[test]
    fn three_way_conflict_prefers_local() {
        assert_eq!(
            merge_three_way(&json!({"a": 1}), &json!({"a": 2}), &json!({"a": 3})),
            json!({"a": 2})
        );
    }

    /// 另一实例删除的字段本实例没动 → 跟随删除；另一实例新增的 → 保留。
    #[test]
    fn three_way_follows_remote_delete_and_keeps_remote_add() {
        let base = json!({"keep": 1, "gone": 2});
        let mine = json!({"keep": 1, "gone": 2});
        let disk = json!({"keep": 1, "added": 3});
        assert_eq!(
            merge_three_way(&base, &mine, &disk),
            json!({"keep": 1, "added": 3})
        );
    }

    /// 本实例删除的字段另一实例没动 → 保持删除（不会被"复活"）。
    #[test]
    fn three_way_local_delete_wins() {
        let base = json!({"keep": 1, "gone": 2});
        let mine = json!({"keep": 1});
        let disk = json!({"keep": 1, "gone": 2});
        assert_eq!(merge_three_way(&base, &mine, &disk), json!({"keep": 1}));
    }

    /// 数组按整体比较：本实例没动 → 用磁盘（另一实例新增的元素不丢）。
    #[test]
    fn three_way_array_untouched_takes_disk() {
        let base = json!({"list": [1]});
        let mine = json!({"list": [1]});
        let disk = json!({"list": [1, 2]});
        assert_eq!(
            merge_three_way(&base, &mine, &disk),
            json!({"list": [1, 2]})
        );
    }

    /// 改回原值必须生效：基线随每次保存推进后，"改回"是一次本地修改而不是
    /// "没动过"——否则会被磁盘上的中间值覆盖（自检发现的缺陷，A5 修复的一部分）。
    #[test]
    fn three_way_revert_after_save_takes_effect() {
        let base0 = json!({"x": "off"});
        let disk0 = json!({"x": "off"});
        // 第一次保存：打开。
        let merged1 = merge_three_way(&base0, &json!({"x": "on"}), &disk0);
        assert_eq!(merged1, json!({"x": "on"}));
        // 基线推进到落盘值后，第二次保存改回关闭 → 必须写入关闭。
        let merged2 = merge_three_way(&merged1, &json!({"x": "off"}), &merged1);
        assert_eq!(merged2, json!({"x": "off"}));
    }
}

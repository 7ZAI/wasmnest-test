//! 双端审批哈希一致性锁
//!
//! 钉住三件事：
//! 1. 目录内容哈希只认能力仓 `wasmnest_wasm_core::security::approval::compute_dir_hash`
//!    的算法（相对路径排序 + 文件计数 + u64 长度前缀帧）；
//! 2. 根级 `plugin.db` / `plugin.db-*` 不参与哈希（审批后写私有库不失效），
//!    嵌套同名文件仍参与（不放大豁免面）；
//! 3. 移动宿主不再自持第二份 store / 哈希 / 生效权限实现，旧算法只允许以
//!    `compute_dir_hash_legacy` 的只读迁移工具存在。

use std::fs;
use std::path::{Path, PathBuf};

use wasmnest_wasm_core::security::approval::compute_dir_hash;

#[path = "common/repo_paths.rs"]
mod repo_paths;

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("{} 不可读: {e}", path.display()))
}

fn write_plugin_dir(dir: &Path, files: &[(&str, &str)]) {
    fs::create_dir_all(dir).unwrap();
    for (name, content) in files {
        let path = dir.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }
}

/// 根级私有库与 SQLite 边车文件不参与哈希；代码面仍参与。
#[test]
fn root_level_plugin_db_does_not_participate_in_content_hash() {
    let tmp = tempfile::TempDir::new().unwrap();
    let dir: PathBuf = tmp.path().join("plugin");
    write_plugin_dir(
        &dir,
        &[("plugin.json", r#"{"id":"com.test.p"}"#), ("dist/main.js", "code-v1")],
    );

    let before = compute_dir_hash(&dir).unwrap();
    assert_eq!(before, compute_dir_hash(&dir).unwrap(), "同内容哈希必须稳定");

    fs::write(dir.join("plugin.db"), "sqlite-v1").unwrap();
    assert_eq!(
        before,
        compute_dir_hash(&dir).unwrap(),
        "根级 plugin.db 写入不得让审批失效"
    );
    fs::write(dir.join("plugin.db-wal"), "wal").unwrap();
    assert_eq!(before, compute_dir_hash(&dir).unwrap(), "根级边车文件同样豁免");

    fs::write(dir.join("dist/main.js"), "code-v2").unwrap();
    assert_ne!(
        before,
        compute_dir_hash(&dir).unwrap(),
        "代码面替换必须改变哈希（在位攻击可见）"
    );
}

/// 豁免只限根级：嵌套同名文件仍参与哈希。
#[test]
fn nested_plugin_db_still_participates_in_content_hash() {
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("plugin");
    write_plugin_dir(&dir, &[("plugin.json", "{}"), ("assets/plugin.db", "v1")]);

    let before = compute_dir_hash(&dir).unwrap();
    fs::write(dir.join("assets/plugin.db"), "v2").unwrap();
    assert_ne!(before, compute_dir_hash(&dir).unwrap(), "嵌套 plugin.db 必须参与哈希");
}

/// 移动宿主消费单一实现；旧算法只作为迁移识别工具保留。
#[test]
fn mobile_host_consumes_the_single_core_implementation() {
    let mobile = read(&repo_paths::mobile_root().join("src-tauri/src/plugin/approval.rs"));
    assert!(
        mobile.contains("pub use wasmnest_wasm_core::security::approval"),
        "移动 approval 必须 re-export 能力仓实现"
    );
    assert!(
        !mobile.contains("pub fn compute_dir_hash("),
        "移动不得自持 compute_dir_hash 实现"
    );
    assert!(
        !mobile.contains("pub fn effective_permissions("),
        "移动不得自持 effective_permissions 实现"
    );
    assert!(
        !mobile.contains("pub struct PluginApprovalStore"),
        "移动不得自持审批存储实现"
    );
    assert!(
        mobile.contains("pub fn compute_dir_hash_legacy("),
        "旧算法只允许作为一次性迁移识别工具存在"
    );
    assert!(mobile.contains("不得用于新审批"), "旧算法必须显式标注迁移专用");
}

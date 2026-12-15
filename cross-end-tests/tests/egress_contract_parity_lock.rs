//! 双端 egress 契约一致性锁（D04a + 批量授权 + 主库账本）
//!
//! 钉住：
//! - 能力仓 `network_auth` 的 reason 词表与弹窗事件名是**公开共享词汇**
//!   （移动 / 桌面按同一套字符串解释，不再各写各的）；
//! - 移动 `may_prompt=false`（后台 / 任务路径）不得弹窗：NeedConsent 直接拒绝；
//! - 移动 HTTP 端口把 `may_prompt` 原样传到 egress 判定；
//! - 移动批量授权入口与桌面同事件名 / 同来源词汇，且不再显性 unsupported；
//! - 移动 grants / 策略持久化经宿主主库授权账本（AuthLedger），不回退 JSON 落盘。

use std::fs;
use std::path::Path;

#[path = "common/repo_paths.rs"]
mod repo_paths;

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("{} 不可读: {e}", path.display()))
}

/// 共享理由码与事件名必须公开在能力仓（`pub`，不是 `pub(crate)`）。
#[test]
fn core_network_auth_exposes_shared_vocabulary() {
    let source = read(&repo_paths::lib_root().join("wasmnest-wasm-core/src/security/network_auth.rs"));
    for item in [
        "pub const NETWORK_AUTH_REQUEST_EVENT",
        "pub const NETWORK_AUTH_BATCH_REQUEST_EVENT",
        "pub const REASON_DENY_RECORD",
        "pub const REASON_USER_DENIED",
        "pub const REASON_USER_DENIED_ALWAYS",
        "pub const REASON_NO_RECORD",
    ] {
        assert!(source.contains(item), "能力仓 network_auth 缺共享词汇 {item}");
    }
}

/// 移动端口必须把 `may_prompt` 传到判定，并在后台路径显性拒绝。
#[test]
fn mobile_egress_honours_may_prompt() {
    let ports = read(&repo_paths::mobile_root().join("src-tauri/src/plugin/host_ports.rs"));
    assert!(ports.contains("may_prompt: bool"), "egress_check 必须接收 may_prompt");
    assert!(
        ports.contains("background path cannot prompt"),
        "may_prompt=false 的 NeedConsent 必须显性拒绝，不得静默弹窗"
    );

    let http = read(&repo_paths::mobile_root().join("src-tauri/src/plugin/host_domains/http.rs"));
    assert!(
        http.contains("authorize_outbound(&self, plugin_id: &str, url: &str, may_prompt: bool)"),
        "移动 HTTP 端口必须保留 may_prompt 形参（不得吞掉）"
    );
    assert!(
        http.contains("egress_check(&url_owned, &source, may_prompt)"),
        "移动 HTTP 端口必须把 may_prompt 传给 egress 判定"
    );
}
/// 移动批量授权已接入：同一事件名、同一来源词汇、不再显性 unsupported。
#[test]
fn mobile_batch_egress_matches_desktop_contract() {
    let core = read(&repo_paths::lib_root().join("wasmnest-wasm-core/src/security/network_auth.rs"));
    assert!(
        core.contains(r#"pub const NETWORK_AUTH_BATCH_REQUEST_EVENT: &str = "plugin:network-auth-batch-request";"#),
        "能力仓批量事件名是双端共享词汇"
    );

    let policy = read(&repo_paths::mobile_root().join("src-tauri/src/egress/policy.rs"));
    assert!(
        policy.contains(r#"pub const BATCH_CONSENT_EVENT: &str = "plugin:network-auth-batch-request";"#),
        "移动批量弹窗事件名必须与桌面逐字一致"
    );
    assert!(
        policy.contains("pub async fn authorize_batch") && policy.contains("resolve_batch_consent"),
        "移动必须实现批量询问与回执"
    );
    for source in [
        r#""record""#,
        r#""always-allow""#,
        r#""user""#,
        r#""deny-record""#,
        r#""user-denied""#,
        r#""user-denied-always""#,
    ] {
        assert!(policy.contains(source), "移动批量来源词汇缺 {source}");
    }

    let http = read(&repo_paths::mobile_root().join("src-tauri/src/plugin/host_domains/http.rs"));
    assert!(
        http.contains("fn authorize_outbound_batch(&self, plugin_id: &str, urls: &[String]) -> BatchOutboundAuth"),
        "移动 HTTP 端口必须实现能力域的批量入口"
    );
    assert!(
        http.contains(".authorize_batch(&app_handle, &urls, &source)"),
        "移动批量入口必须复用 egress 引擎（不得伪造逐项结果）"
    );
    assert!(
        !http.contains("BatchOutboundAuth::Unsupported"),
        "移动不得再把批量入口显性标记为 unsupported"
    );
}

/// 移动授权记录 / 策略持久化必须经宿主主库授权账本，不保留 JSON 写回路径。
#[test]
fn mobile_egress_uses_host_auth_ledger() {
    let store = read(&repo_paths::mobile_root().join("src-tauri/src/egress/store.rs"));
    for item in [
        "SqliteAuthLedger",
        "plugin_auth_records",
        "migrate_legacy",
        "LEGACY_MIGRATION_MARKER",
    ] {
        assert!(store.contains(item), "移动 egress 主库账本缺 {item}");
    }

    let policy = read(&repo_paths::mobile_root().join("src-tauri/src/egress/policy.rs"));
    assert!(
        !policy.contains("fn save_persistent_grants"),
        "移动不得保留 JSON 授权落盘函数（账本真源是主库）"
    );
    assert!(
        !policy.contains("fn save_plugin_strategies"),
        "移动不得保留 JSON 策略落盘函数（账本真源是主库）"
    );
    assert!(
        policy.contains("store.record(") && policy.contains("store.records("),
        "移动判定 / 落账必须经 EgressStore 端口"
    );
}

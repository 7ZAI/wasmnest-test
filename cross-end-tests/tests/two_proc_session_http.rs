//! 场景（两进程版，2026-11-29）：会话控制 HTTP 面——移动**真实代理面** ↔ 桌面真实
//! 插件 REST（真 PTY）经真实 TCP 互连。
//!
//! ## 驱动面口径（与单进程版 `session_http_flow.rs` 的差异，承接其全部业务契约）
//!
//! 单进程版想驱动的是移动 wasm 插件的 `bedcode.start-session` 命令（经 host-http），
//! 但移动 host-http 的 egress 闸门对无头上下文**有意 fail-closed**（app_handle 是
//! 弹窗事务的载体，`wasmnest-mobile/src-tauri/src/plugin/host_domains/http.rs` 的
//! fail-closed 锁测试钉着；两进程形态解决的是域实现竞争、**不解决弹窗**）——这是
//! 结构性边界 + spec §5.1 待裁决项，不得单方面放行。移动端前端的真实 HTTP 出路是
//! **代理面**（`apps/bedcode/mobile/src/terminal/api.ts` 的 `httpRequest` → 宿主
//! `execute_proxy`，resize/input/list 都走它）：本场景用代理面驱动桌面真 REST，
//! 业务信封语义（`{code, message, data}`）逐条承接单进程版契约表。
//!
//! 运行：`cargo build -p wasmnest-crossend-desktop-harness`（先建 harness）→
//! `cargo test -p cross-end-tests --no-default-features --features two-proc \
//!   --test two_proc_session_http -- --nocapture`。
//!
//! ## 行为契约（承接单进程版 C-001..C-007，编号顺延为 SH-*）
//!
//! | 契约 | 行为 | 场景 |
//! |---|---|---|
//! | SH-001 | 未知 configId → 信封 1002 + message、无 data | 反例 |
//! | SH-002 | `start {configId,cols,rows}` → `code=0` 且 `data.sessionId` 非空 | 正例 |
//! | SH-003 | `/api/sessions`（scope=session）**不含** HTTP 建的会话（ADR 0003 容器归属
//!           → project_id 非空，2026-11-07 scope 裁决排除）；该会话出现在 `GET /api/runs`
//!           （移动端「目录补齐」的补齐面）且 `status=running` | 正例 + 裁决钉 |
//! | SH-004 | input 带 `specialKey` 被桌面接受（`code=0`） | 正例 |
//! | SH-005 | 不存在的会话：input/stop 严格 `1002`；remove **幂等** `code=0` 且无副作用 | 反例 + 不对称 |
//! | SH-006 | `stop` → 轮询到终态 `stopped`（pty:exit 收尾） | 正例 |
//! | SH-007 | `remove` → 列表不再含该会话 | 正例 |

mod two_proc_common;

use wasmnest_mobile_lib::auth::http::{AuthHttpClient, DeviceAuthContext};
use wasmnest_mobile_lib::commands::host_gate::CallerIdentity;
use wasmnest_mobile_lib::commands::http_proxy::{execute_proxy, HttpProxyRequest};

use two_proc_common::desktop::DesktopHarness;
use two_proc_common::mobile_ctx;

/// 造一条 `kind="desktop"` 的代理请求（与 http_proxy_flow 同形）
fn desktop_request(id: &str, method: &str, url: &str, body: Option<String>) -> HttpProxyRequest {
    HttpProxyRequest {
        request_id: id.to_string(),
        method: method.to_string(),
        url: url.to_string(),
        headers: Default::default(),
        body,
        timeout_ms: Some(15_000),
        kind: Some("desktop".to_string()),
    }
}

/// 解析桌面端业务信封（`{code,message,data}`）
fn envelope(body_text: &str, what: &str) -> serde_json::Value {
    serde_json::from_str(body_text)
        .unwrap_or_else(|e| panic!("{what}：响应体应可解析为 JSON 信封，got {body_text:?}（{e}）"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_http_surface_matches_real_desktop_via_proxy() {
    if tracing_subscriber::fmt()
        .with_test_writer()
        .with_max_level(tracing::Level::DEBUG)
        .try_init()
        .is_err()
    {
        tracing::debug!("tracing subscriber already initialized");
    }

    // ==================== 桌面进程 + 认证 + 代理面声明 ====================
    let mut desktop = DesktopHarness::spawn_and_ready().await;
    let port = desktop.port;
    mobile_ctx::set_target(port).await;
    let base = mobile_ctx::base_url(port);

    let auth = AuthHttpClient::new();
    let ctx = DeviceAuthContext {
        device_id: "crossend-session-device",
        device_name: "CrossEnd Sessions",
        fingerprint: "crossend-session-fp",
        uid_hash: None,
    };
    let address = format!("127.0.0.1:{port}");
    let pairing = auth
        .request_pairing(&base, ctx.device_id, ctx.device_name, ctx.fingerprint)
        .await
        .expect("配对码签发");
    let token = auth
        .verify_pairing_code(&base, ctx, &pairing.pairing_code, &address)
        .await
        .expect("配对码换 token")
        .token;
    mobile_ctx::remember_token(&token);
    // 生产入口 = 前端 setApiBaseUrl 时 invoke；rig 直调声明动作（与 http_proxy_flow 同口径）
    wasmnest_mobile_lib::egress::policy().add_desktop_target("127.0.0.1", port);

    let config_id = desktop.seed_shell_config("cross-end-sessions").await;

    // ==================== SH-001 未知 configId → 1002（先跑反例，避免污染后续） ====================
    let bad = execute_proxy(
        desktop_request(
            "sh001",
            "POST",
            &format!("{base}/api/sessions/start"),
            Some(serde_json::json!({ "configId": "config-does-not-exist" }).to_string()),
        ),
        None,
        &CallerIdentity::Host,
    )
    .await
    .expect("SH-001 启动命令本身可调用（业务拒绝走信封 code）");
    let bad_env = envelope(&bad.body_text, "SH-001");
    assert_eq!(bad_env["code"], 1002, "SH-001 未知 configId 应以 1002 拒绝：{bad_env}");
    assert!(
        bad_env["message"].as_str().is_some_and(|m| !m.is_empty()),
        "SH-001 业务拒绝必须带 message（禁静默空数据）：{bad_env}"
    );
    assert!(
        bad_env.get("data").is_none() || bad_env["data"].is_null(),
        "SH-001 拒绝不得带 data：{bad_env}"
    );

    // ==================== SH-002 建会话 ====================
    let started = execute_proxy(
        desktop_request(
            "sh002",
            "POST",
            &format!("{base}/api/sessions/start"),
            Some(serde_json::json!({ "configId": config_id, "cols": 100, "rows": 30 }).to_string()),
        ),
        None,
        &CallerIdentity::Host,
    )
    .await
    .expect("SH-002 启动命令可调用");
    let start_env = envelope(&started.body_text, "SH-002");
    assert_eq!(start_env["code"], 0, "SH-002 启动应成功：{start_env}");
    let session_id = start_env["data"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("SH-002 响应缺 sessionId：{start_env}"))
        .to_string();
    assert!(!session_id.is_empty(), "SH-002 sessionId 不得为空");

    // ==================== SH-003 列表投影：scope 裁决 + runs 补齐面 ====================
    // HTTP 建的会话经 ADR 0003 容器归属拿到 project_id → /api/sessions（scope=session）
    // 不投影它（2026-11-07 裁决）；移动端会话目录靠 /api/runs 补齐——两个面都钉住
    let session_list = execute_proxy(
        desktop_request("sh003-sessions", "GET", &format!("{base}/api/sessions"), None),
        None,
        &CallerIdentity::Host,
    )
    .await
    .expect("SH-003 会话列表可调用");
    let session_list_env = envelope(&session_list.body_text, "SH-003 sessions");
    assert_eq!(session_list_env["code"], 0, "SH-003 会话列表应成功：{session_list_env}");
    assert!(
        !session_list_env["data"]["sessions"]
            .as_array()
            .is_some_and(|a| a.iter().any(|s| s["id"] == session_id)),
        "SH-003 项目归属会话不得出现在 scope=session 列表（2026-11-07 裁决）：{session_list_env}"
    );
    let runs = execute_proxy(
        desktop_request("sh003-runs", "GET", &format!("{base}/api/runs"), None),
        None,
        &CallerIdentity::Host,
    )
    .await
    .expect("SH-003 runs 列表可调用");
    let runs_env = envelope(&runs.body_text, "SH-003 runs");
    assert_eq!(runs_env["code"], 0, "SH-003 runs 列表应成功：{runs_env}");
    let entry = runs_env["data"]["runs"]
        .as_array()
        .expect("SH-003 data.runs 应为数组")
        .iter()
        .find(|r| r["id"] == session_id)
        .unwrap_or_else(|| panic!("SH-003 会话应出现在 runs 补齐面，runs={runs_env}"));
    assert_eq!(entry["status"], "running", "SH-003 新建会话应为 running");

    // ==================== SH-004 特殊键写入被桌面接受 ====================
    let key_input = execute_proxy(
        desktop_request(
            "sh004",
            "POST",
            &format!("{base}/api/sessions/{session_id}/input"),
            Some(serde_json::json!({ "data": "", "specialKey": "ctrl+c" }).to_string()),
        ),
        None,
        &CallerIdentity::Host,
    )
    .await
    .expect("SH-004 带 specialKey 的输入命令可调用");
    let key_env = envelope(&key_input.body_text, "SH-004");
    assert_eq!(key_env["code"], 0, "SH-004 特殊键写入应被桌面接受：{key_env}");

    // ==================== SH-005 不存在的会话：stop/input 严格、remove 幂等 ====================
    // 这条**不对称**契约两端必须一致（移动端重试逻辑按它写）
    let ghost = "00000000-0000-0000-0000-0000000000ff";
    // 副作用对账走 runs 面（归属会话不进 scope=session 列表，见 SH-003）
    let before = execute_proxy(
        desktop_request("sh005-base", "GET", &format!("{base}/api/runs"), None),
        None,
        &CallerIdentity::Host,
    )
    .await
    .expect("SH-005 取基线列表");
    let before_env = envelope(&before.body_text, "SH-005 基线");
    for (id, method, url, body) in [
        (
            "sh005-input",
            "POST",
            format!("{base}/api/sessions/{ghost}/input"),
            Some(serde_json::json!({ "data": "x" }).to_string()),
        ),
        ("sh005-stop", "POST", format!("{base}/api/sessions/{ghost}/stop"), None),
    ] {
        let denied = execute_proxy(desktop_request(id, method, &url, body), None, &CallerIdentity::Host)
            .await
            .expect("SH-005 命令可调用");
        let denied_env = envelope(&denied.body_text, &format!("SH-005 {id}"));
        assert_eq!(
            denied_env["code"], 1002,
            "SH-005 {id} 对不存在会话必须严格拒绝：{denied_env}"
        );
    }
    let removed = execute_proxy(
        desktop_request(
            "sh005-remove",
            "DELETE",
            &format!("{base}/api/sessions/{ghost}/remove"),
            None,
        ),
        None,
        &CallerIdentity::Host,
    )
    .await
    .expect("SH-005 remove 命令可调用");
    let removed_env = envelope(&removed.body_text, "SH-005 remove");
    assert_eq!(
        removed_env["code"], 0,
        "SH-005 移除不存在的会话必须幂等成功：{removed_env}"
    );
    let after_ghost = execute_proxy(
        desktop_request("sh005-after", "GET", &format!("{base}/api/runs"), None),
        None,
        &CallerIdentity::Host,
    )
    .await
    .expect("SH-005 幂等移除后读列表");
    let after_ghost_env = envelope(&after_ghost.body_text, "SH-005 后置");
    let before_count = before_env["data"]["runs"].as_array().map(Vec::len);
    let after_count = after_ghost_env["data"]["runs"].as_array().map(Vec::len);
    assert_eq!(
        before_count, after_count,
        "SH-005 幂等移除不得增删会话（before={before_env} after={after_ghost_env}）"
    );

    // ==================== SH-006 停止 → 终态 ====================
    let stopped = execute_proxy(
        desktop_request("sh006", "POST", &format!("{base}/api/sessions/{session_id}/stop"), None),
        None,
        &CallerIdentity::Host,
    )
    .await
    .expect("SH-006 停止命令可调用");
    let stopped_env = envelope(&stopped.body_text, "SH-006");
    assert_eq!(stopped_env["code"], 0, "SH-006 停止应被接受：{stopped_env}");
    // 终态由 pty:exit 异步收尾：轮询列表直到 stopped/error（不能只看「不再 running」：
    // stopping 是过渡态，命中它会在 PTY 收尾前断言）
    let mut terminal_status = None;
    for _ in 0..120 {
        let list = execute_proxy(
            desktop_request("sh006-poll", "GET", &format!("{base}/api/runs"), None),
            None,
            &CallerIdentity::Host,
        )
        .await
        .expect("SH-006 终态轮询读列表");
        let list_env = envelope(&list.body_text, "SH-006 轮询");
        if let Some(entry) = list_env["data"]["runs"]
            .as_array()
            .and_then(|a| a.iter().find(|r| r["id"] == session_id))
        {
            let status = entry["status"].as_str().unwrap_or("").to_string();
            if status == "stopped" || status == "error" {
                terminal_status = Some(status);
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(
        terminal_status.as_deref(),
        Some("stopped"),
        "SH-006 停止后会话终态必须是 stopped（pty:exit 收尾）"
    );

    // ==================== SH-007 移除 → 列表不再含 ====================
    let removed = execute_proxy(
        desktop_request(
            "sh007",
            "DELETE",
            &format!("{base}/api/sessions/{session_id}/remove"),
            None,
        ),
        None,
        &CallerIdentity::Host,
    )
    .await
    .expect("SH-007 移除命令可调用");
    let removed_env = envelope(&removed.body_text, "SH-007");
    assert_eq!(removed_env["code"], 0, "SH-007 移除应成功：{removed_env}");
    let after = execute_proxy(
        desktop_request("sh007-after", "GET", &format!("{base}/api/runs"), None),
        None,
        &CallerIdentity::Host,
    )
    .await
    .expect("SH-007 移除后读列表");
    let after_env = envelope(&after.body_text, "SH-007 后置");
    assert!(
        !after_env["data"]["runs"]
            .as_array()
            .is_some_and(|a| a.iter().any(|r| r["id"] == session_id)),
        "SH-007 移除后会话不得仍在 runs 列表：{after_env}"
    );

    // ==================== 收尾 ====================
    mobile_ctx::clear_identity();
    desktop.shutdown().await;
}

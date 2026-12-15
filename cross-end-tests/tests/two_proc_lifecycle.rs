//! 场景（两进程版，2026-11-29）：插件停用 / 激活联动（跨端生命周期）。
//!
//! 桌面侧拆成独立进程：停用/激活经 harness rpc 驱动（`deactivate`/`activate`，
//! 与桌面 UI 的启停同一插件生命周期入口），移动真插件的宿主域实现无竞争安装，
//! WS 链路走**移动生产实现**——「停用 = WS 资源回收 + 端点注销 → 移动端显性回落」
//! 的跨端观测面由此承接单进程版 `lifecycle_flow.rs`（其头注：单进程 rig 装不下
//! 两端宿主域实现 + 移动 host-http 无头 fail-closed，均不再复述）。
//!
//! HTTP 面的驱动走**移动真实代理面** `execute_proxy`（前端唯一 HTTP 出路，口径同
//! `two_proc_session_http.rs` 头注）。停用后 `/api/sessions*` 别名随插件注销 →
//! 网关认证仍过（auth-center 未动）→ 路由解析失败 = **404 显性失败**，不是
//! 「200 + 空列表」的静默降级（fail-visible ①）。
//!
//! 运行：`cargo build -p wasmnest-crossend-desktop-harness`（先建 harness）→
//! `cargo test -p cross-end-tests --no-default-features --features two-proc \
//!   --test two_proc_lifecycle -- --nocapture`。
//!
//! ## 行为契约（承接单进程版 L-001..L-004）
//!
//! | 契约 | 行为 | 场景 |
//! |---|---|---|
//! | LC-001 | 代理面建真会话（真 PTY）+ 终端链路 live（`get-state.subscribed=true`） | 正例（前置） |
//! | LC-002 | 桌面停用插件 → WS 回收 → 移动链路回落（`subscribed=false`） | 正例 |
//! | LC-003 | 端点/路由注销 → 会话 HTTP 面**显性失败**（404，不是空列表） | 反例（fail-visible ①） |
//! | LC-004 | 重新激活 → 同一 token 仍有效；停用前的会话**记录**以终态 `stopped` 留存
//!           （登记真源跨停用持久，PTY 随实例回收），可建新会话并重新 live | 正例 |

mod two_proc_common;

use std::sync::Arc;

use wasmnest_mobile_lib::auth::http::{AuthHttpClient, DeviceAuthContext};
use wasmnest_mobile_lib::commands::host_gate::CallerIdentity;
use wasmnest_mobile_lib::commands::http_proxy::{execute_proxy, HttpProxyRequest};

use two_proc_common::desktop::{DesktopHarness, SESSION_PLUGIN_ID};
use two_proc_common::mobile_ctx;
use two_proc_common::mobile_plugin::MobilePluginWorld;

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
async fn plugin_deactivation_is_visible_to_the_mobile_side() {
    if tracing_subscriber::fmt()
        .with_test_writer()
        .with_max_level(tracing::Level::DEBUG)
        .try_init()
        .is_err()
    {
        tracing::debug!("tracing subscriber already initialized");
    }

    let mut desktop = DesktopHarness::spawn_and_ready().await;
    let port = desktop.port;
    mobile_ctx::set_target(port).await;
    let base = mobile_ctx::base_url(port);
    wasmnest_mobile_lib::egress::policy().add_desktop_target("127.0.0.1", port);

    // ==================== 认证（真实配对 → 真实 token） ====================
    let auth = AuthHttpClient::new();
    let ctx = DeviceAuthContext {
        device_id: "crossend-lifecycle-device",
        device_name: "CrossEnd Lifecycle",
        fingerprint: "crossend-lifecycle-fp",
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

    let world = MobilePluginWorld::load_terminal_plugin(port, &token).await;
    let outputs = Arc::new(mobile_ctx::OutputRecorder::default());

    // ==================== LC-001 前置：真会话 + live 链路 ====================
    let config_id = desktop.seed_shell_config("cross-end-lifecycle").await;
    let started = execute_proxy(
        desktop_request(
            "lc001-start",
            "POST",
            &format!("{base}/api/sessions/start"),
            Some(serde_json::json!({ "configId": config_id, "cols": 90, "rows": 25 }).to_string()),
        ),
        None,
        &CallerIdentity::Host,
    )
    .await
    .expect("LC-001 启动命令可调用");
    let start_env = envelope(&started.body_text, "LC-001");
    assert_eq!(start_env["code"], 0, "LC-001 启动会话应成功：{start_env}");
    let session_id = start_env["data"]["sessionId"]
        .as_str()
        .expect("LC-001 sessionId")
        .to_string();

    world.page_subscribe(&session_id, mobile_ctx::output_channel(outputs.clone()));
    world
        .invoke("bedcode.subscribe", serde_json::json!({ "sessionId": session_id }))
        .await
        .expect("LC-001 subscribe 可调用");
    world.wait_live(&session_id).await;

    // ==================== LC-002 桌面停用插件 → 移动链路回落 ====================
    desktop.deactivate(SESSION_PLUGIN_ID).await;
    // WS 资源被回收：插件实例停用即断开该端点全部连接 → 移动端 `ws:close` → 链路不再 live
    world
        .wait_state(
            &session_id,
            "LC-002 停用后链路必须回落（不再 subscribed）",
            |s| s["subscribed"] == false,
        )
        .await;

    // ==================== LC-003 路由注销：显性失败而非空数据 ====================
    let denied = execute_proxy(
        desktop_request("lc003", "GET", &format!("{base}/api/sessions"), None),
        None,
        &CallerIdentity::Host,
    )
    .await
    .expect("LC-003 请求应走完传输（失败发生在路由层，不是连接失败）");
    assert_eq!(
        denied.status, 404,
        "LC-003 停用后 /api/sessions 别名已注销，必须显性 404 \
         （fail-visible ①：禁「200 + 空列表」静默降级）：status={} body={}",
        denied.status, denied.body_text
    );

    // ==================== LC-004 重新激活：身份不丢、链路可重建 ====================
    desktop.activate(SESSION_PLUGIN_ID).await;
    // 同一 token 仍被中心认（认证记录与密钥环都不在停用清理范围内）
    let reauthed = auth
        .reauth(&base, ctx.device_id, ctx.fingerprint, ctx.uid_hash, &token)
        .await
        .expect("LC-004 重新激活后同一 token 必须仍可验签（停用不得丢已配对身份）");
    assert!(!reauthed.token.is_empty(), "LC-004 换发 token 不得为空");

    // 端点恢复可达；停用前的会话**记录**以终态留存（登记真源在插件私有库、跨停用
    // 持久），PTY 已随实例回收 → status 必须是 stopped 而不是 running；
    // 归属会话的对账面 = /api/runs（scope=session 列表不投影，见 two_proc_session_http SH-003）
    let list = execute_proxy(
        desktop_request("lc004-list", "GET", &format!("{base}/api/runs"), None),
        None,
        &CallerIdentity::Host,
    )
    .await
    .expect("LC-004 重新激活后端点必须恢复可达");
    let list_env = envelope(&list.body_text, "LC-004");
    assert_eq!(list_env["code"], 0, "LC-004 端点应恢复：{list_env}");
    let old_entry = list_env["data"]["runs"]
        .as_array()
        .expect("LC-004 data.runs 应为数组")
        .iter()
        .find(|r| r["id"] == session_id)
        .unwrap_or_else(|| panic!("LC-004 停用前的会话记录应留存（真源跨停用持久）：{list_env}"));
    assert_eq!(
        old_entry["status"], "stopped",
        "LC-004 停用必须把 PTY 收进终态（不得仍是 running）：{old_entry}"
    );

    // 恢复后能建新会话并重新进入 live（链路重建能力）
    let started2 = execute_proxy(
        desktop_request(
            "lc004-start",
            "POST",
            &format!("{base}/api/sessions/start"),
            Some(serde_json::json!({ "configId": config_id, "cols": 90, "rows": 25 }).to_string()),
        ),
        None,
        &CallerIdentity::Host,
    )
    .await
    .expect("LC-004 重新激活后启动命令可调用");
    let start2_env = envelope(&started2.body_text, "LC-004");
    assert_eq!(start2_env["code"], 0, "LC-004 重新激活后建会话应成功：{start2_env}");
    let session2 = start2_env["data"]["sessionId"]
        .as_str()
        .expect("LC-004 新会话 id")
        .to_string();
    world.page_subscribe(&session2, mobile_ctx::output_channel(outputs.clone()));
    world
        .invoke("bedcode.subscribe", serde_json::json!({ "sessionId": session2 }))
        .await
        .expect("LC-004 重新订阅可调用");
    world.wait_live(&session2).await;

    // ==================== 收尾 ====================
    let removed = execute_proxy(
        desktop_request(
            "lc-teardown",
            "DELETE",
            &format!("{base}/api/sessions/{session2}/remove"),
            None,
        ),
        None,
        &CallerIdentity::Host,
    )
    .await
    .expect("收尾移除会话");
    let removed_env = envelope(&removed.body_text, "收尾移除");
    assert_eq!(removed_env["code"], 0, "收尾移除应成功：{removed_env}");
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    mobile_ctx::clear_identity();
    desktop.shutdown().await;
}

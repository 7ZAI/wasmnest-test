//! 场景 12：配对撤销闭环（撤销 → reauth / HTTP 网关同闸 → 幂等）
//!
//! 覆盖的盲区：**撤销的业务闭环**。撤销动作 = 认证中心 `trust-revoke`（软删
//! `auth_pairings` 活跃记录 + 按 `peer_node_id` 级联撤销传输层信任）；撤销后的
//! 拒绝语义在 reauth 与 HTTP 网关共享同一判据（中心 policy 查信任记录，
//! `is_active=false` → "device revoked from trust list"）。这条「撤销后这台设备
//! 真的连不上」此前只有 auth-center 单测覆盖，没有任何测试从**移动端真实客户端**
//! 一侧证明；`pairing_auth_flow` 只钉了配对/认证正向与凭证非法，撤销域零覆盖。
//!
//! WS 面的撤销契约（真插件链路永不 live）住 `two_proc_fail_closed.rs` F-006——
//! 单进程 rig 装不下两端 WS 宿主域实现，见其头注。
//!
//! ## 行为契约（unit-test-discipline G1：每条有来源）
//!
//! | 契约 | 来源 | 行为 | 场景 |
//! |---|---|---|---|
//! | R-001 | `trust-list` 统一视图（`trust/ops.rs::list`） | 真实配对后信任列表出现 `kind=pairing` 且指纹匹配的条目 | 正例（前置） |
//! | R-002 | 插件 `handle_reauth` | 撤销前 token 可换发（基线对照） | 正例（前置） |
//! | R-003 | `trust-revoke` 三态预判（`trust/ops.rs::revoke`） | 撤销活跃 pairing → `{removed:true, kind:pairing}` | 正例 |
//! | R-004 | reauth 撤销检查（`auth_http/mod.rs`） | 撤销后同 token 回炉 → `AppError::Auth` 点名 "device revoked from trust list" | 反例（核心） |
//! | R-005 | 网关 `enforce_connection_policy` → 中心 policy | 撤销后仍有效的 token 打 JWT 档端点 → 401 + 撤销原因（经移动真实代理面） | 反例 |
//! | R-006 | `trust-revoke` 幂等分支（`Some(inactive)`） | 重复撤销 → `{removed:false}`，不再报错也不误伤 | 反例 + 幂等 |

mod common;

use wasmnest_mobile_lib::auth::http::{AuthHttpClient, DeviceAuthContext};
use wasmnest_mobile_lib::commands::host_gate::CallerIdentity;
use wasmnest_mobile_lib::commands::http_proxy::{execute_proxy, HttpProxyRequest};
use wasmnest_mobile_lib::system::error::AppError;

use common::desktop_ctx;
use common::mobile_ctx;

/// 造一条 `kind="desktop"` 的代理请求（与 http_proxy_flow 同形）
fn desktop_request(id: &str, method: &str, url: &str) -> HttpProxyRequest {
    HttpProxyRequest {
        request_id: id.to_string(),
        method: method.to_string(),
        url: url.to_string(),
        headers: Default::default(),
        body: None,
        timeout_ms: Some(15_000),
        kind: Some("desktop".to_string()),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revoked_pairing_is_denied_across_reauth_and_gateway() {
    if tracing_subscriber::fmt()
        .with_test_writer()
        .with_max_level(tracing::Level::DEBUG)
        .try_init()
        .is_err()
    {
        tracing::debug!("tracing subscriber already initialized");
    }

    desktop_ctx::init_app_context().await;
    let (port, handle, server_task) = desktop_ctx::start_server().await;
    mobile_ctx::set_target(port).await;

    let auth = AuthHttpClient::new();
    let base = mobile_ctx::base_url(port);
    let ctx = DeviceAuthContext {
        device_id: "crossend-revoke-device",
        device_name: "CrossEnd Revoke",
        fingerprint: "crossend-revoke-fp",
        uid_hash: None,
    };
    let address = format!("127.0.0.1:{port}");

    // ==================== 前置：真实配对 → token ====================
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

    // ==================== R-001 信任列表出现配对条目 ====================
    // 撤销寻址走统一视图（与桌面 UI 设备管理同一真源），id 由它给出——测试不猜 id
    let trust = desktop_ctx::plugin_api_call("com.wasmnest.auth-center.trust-list", serde_json::json!(null)).await;
    let record = trust["devices"]
        .as_array()
        .expect("R-001 trust-list 应返回 devices 数组")
        .iter()
        .find(|d| d["kind"] == "pairing" && d["fingerprint"] == ctx.fingerprint)
        .unwrap_or_else(|| panic!("R-001 撤销前信任列表必须含本设备（kind=pairing）：{trust}"));
    let pairing_id = record["id"].as_str().expect("R-001 配对记录 id").to_string();
    assert!(!pairing_id.is_empty(), "R-001 配对记录 id 不得为空");

    // ==================== R-002 撤销前 token 可换发（基线） ====================
    auth.reauth(&base, ctx.device_id, ctx.fingerprint, ctx.uid_hash, &token)
        .await
        .expect("R-002 撤销前 token 必须可换发（排除「本来就连不上」的假红）");

    // ==================== R-003 撤销活跃 pairing ====================
    let revoked =
        desktop_ctx::plugin_api_call("com.wasmnest.auth-center.trust-revoke", serde_json::json!(pairing_id)).await;
    assert_eq!(
        revoked["kind"], "pairing",
        "R-003 撤销目标应判定为 pairing（三态预判）：{revoked}"
    );
    assert_eq!(
        revoked["removed"], true,
        "R-003 活跃 pairing 撤销必须真实落库（软删）：{revoked}"
    );

    // ==================== R-004 撤销后 reauth 显性拒绝 ====================
    let denied = auth
        .reauth(&base, ctx.device_id, ctx.fingerprint, ctx.uid_hash, &token)
        .await
        .expect_err("R-004 撤销后同 token 不得再换发（fail-closed，无降级）");
    match &denied {
        AppError::Auth(msg) => assert!(
            msg.contains("revoked"),
            "R-004 拒绝必须点名撤销语义（不得伪装成普通凭证失效）：{msg}"
        ),
        other => panic!("R-004 应映射为 AppError::Auth，got {other:?}"),
    }

    // ==================== R-005 网关同闸：仍有效的 token 也进不来 ====================
    // 撤销软删的是信任记录，token 本身签名仍有效——网关必须靠中心 policy 拒它。
    // 驱动走移动端真实代理面（前端 http 的唯一出路），全局 token 即注入源。
    egress_declare(port);
    let blocked = execute_proxy(
        desktop_request("r005", "GET", &format!("{base}/api/sessions")),
        None,
        &CallerIdentity::Host,
    )
    .await
    .expect("R-005 撤销设备的请求应走完传输（拒绝发生在网关层，不是连接失败）");
    assert_eq!(
        blocked.status, 401,
        "R-005 撤销设备的请求必须被网关 401：status={} body={}",
        blocked.status, blocked.body_text
    );
    let envelope: serde_json::Value = serde_json::from_str(&blocked.body_text)
        .unwrap_or_else(|e| panic!("R-005 401 应带业务信封（禁空体拒绝）：{e}；body={}", blocked.body_text));
    assert_ne!(envelope["code"], 0, "R-005 拒绝信封 code 必须非 0：{envelope}");

    // ==================== R-006 重复撤销幂等 ====================
    let again =
        desktop_ctx::plugin_api_call("com.wasmnest.auth-center.trust-revoke", serde_json::json!(pairing_id)).await;
    assert_eq!(
        again["removed"], false,
        "R-006 已撤销的 pairing 幂等成功（removed=false）：{again}"
    );
    assert_eq!(
        again["kind"], "pairing",
        "R-006 幂等路径不得误判成 peer 目标（三态预判防 id 撞车）：{again}"
    );

    // ==================== 收尾 ====================
    mobile_ctx::clear_identity();
    desktop_ctx::stop_server(handle, server_task).await;
    desktop_ctx::cleanup_temp_dirs();
}

/// 声明桌面代理目标（生产入口 = 前端 setApiBaseUrl 时 invoke；rig 直调声明动作，
/// 与 http_proxy_flow 同口径）
fn egress_declare(port: u16) {
    wasmnest_mobile_lib::egress::policy().add_desktop_target("127.0.0.1", port);
}

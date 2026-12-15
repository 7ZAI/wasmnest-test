//! 场景（两进程版，2026-11-29）：fail-closed 失败路径——无中心在册 / 非法凭证 /
//! **已撤销凭证**（ADR 0031：无中心 / 不可用 / 拒绝 → 一律拒绝，无降级）。
//!
//! ## 与单进程版 `fail_closed_flow.rs` 的差异
//!
//! 桌面侧拆成独立进程（`desktop-harness`）——移动真插件的宿主域实现无竞争安装，
//! WS 链路走**移动生产实现**；HTTP 面的驱动从「移动插件 bedcode.* 命令」改为
//! **移动真实代理面** `execute_proxy`（移动前端的唯一 HTTP 出路；移动插件 host-http
//! 的 egress 闸门对无头上下文 fail-closed，是结构性边界 + spec §5.1 待裁决项，见
//! `two_proc_session_http.rs` 头注）。单进程版另有一处过时：它写于认证归属迁到
//! auth-center 之前，「无中心在册」态如今要在**认证中心插件停用**后才成立
//! （auth-center 由角色驱动层自动激活；停用即 `auth-center-unregister` 注销中心
//! 注册表条目）——本版经 harness rpc `deactivate`/`activate` 真实驱动该态。
//!
//! 拒绝的 wire 形状（三组反例共用，`server-http/src/middleware/auth_gateway.rs`）：
//! 网关 401 + 固定信封 `{code:1007, message:"Authentication required"}`——拒绝
//! **原因分类**（no_center / policy）是宿主日志的结构化字段、不出 wire（防泄露部署
//! 信息）；可读的原因文本只在 reauth 业务信封可观测（`pairing_revocation_flow`
//! R-004 钉）。
//!
//! 运行：`cargo build -p wasmnest-crossend-desktop-harness`（先建 harness）→
//! `cargo test -p cross-end-tests --no-default-features --features two-proc \
//!   --test two_proc_fail_closed -- --nocapture`。
//!
//! ## 行为契约
//!
//! | 契约 | 行为 | 场景 |
//! |---|---|---|
//! | F-001 | 无中心在册：带 Bearer 访问 JWT 档端点 → 401 + `code=1007`，无数据 | 反例 |
//! | F-002 | 无中心在册时认证链端点同样 401（不存在无认证的自助配对入口） | 反例 |
//! | F-003 | 中心在册 + 真凭证 → 放行且数据形状正确 | 正例（对照） |
//! | F-004 | 中心在册 + 伪造凭证 → 仍 401 | 反例 |
//! | F-005 | WS 面同闸门：伪造凭证下链路重连但**永不 live**、页面通道零字节 | 反例 |
//! | F-006 | **真实撤销**的凭证（签名合法但信任记录已软删）：WS 同样永不 live、网关 401 | 反例（policy 档） |

mod two_proc_common;

use std::sync::Arc;
use std::time::Duration;

use wasmnest_mobile_lib::auth::http::{AuthHttpClient, DeviceAuthContext};
use wasmnest_mobile_lib::commands::host_gate::CallerIdentity;
use wasmnest_mobile_lib::commands::http_proxy::{execute_proxy, HttpProxyRequest};
use wasmnest_mobile_lib::system::error::AppError;

use two_proc_common::desktop::{DesktopHarness, AUTH_CENTER_PLUGIN_ID};
use two_proc_common::mobile_ctx;
use two_proc_common::mobile_plugin::MobilePluginWorld;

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

/// 断言失败落在「传输 / 基础设施」档（HTTP 401）而非「桌面业务拒绝」档
fn assert_transport_denial(err: AppError, status: u16, what: &str) {
    match err {
        AppError::Internal(msg) => assert!(
            msg.contains(&status.to_string()),
            "{what}：应报 HTTP {status}（显性拒绝），got: {msg}"
        ),
        other => panic!(
            "{what}：跨端契约要求显性传输级拒绝，实际变体 {other:?}（若是 AppError::Auth \
             说明请求根本没被拦在网关层，认证边界被绕过）"
        ),
    }
}

/// 网关 401 的固定信封形状：code=1007（`auth_gateway.rs` 的 Unauthorized json）
fn assert_gateway_denial(resp_status: u16, body_text: &str, what: &str) {
    assert_eq!(
        resp_status, 401,
        "{what}：必须 401，got {resp_status}；body={body_text}"
    );
    let envelope: serde_json::Value = serde_json::from_str(body_text)
        .unwrap_or_else(|e| panic!("{what}：401 应带业务信封（禁空体拒绝）：{e}；body={body_text}"));
    assert_eq!(envelope["code"], 1007, "{what}：网关拒绝信封固定 code=1007：{envelope}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_center_bad_and_revoked_credentials_are_denied_fail_closed() {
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

    let auth = AuthHttpClient::new();
    let ctx = DeviceAuthContext {
        device_id: "crossend-failclosed-device",
        device_name: "CrossEnd FailClosed",
        fingerprint: "crossend-failclosed-fp",
        uid_hash: None,
    };

    // ==================== 阶段一：认证中心【已停用 = 无中心在册】 ====================
    // auth-center 由角色驱动层自动激活；停用即注销中心注册表条目（fail-visible）
    desktop.deactivate(AUTH_CENTER_PLUGIN_ID).await;

    // F-001 保护端点：即便带了形似凭证的 Bearer，无中心在册一律 401
    mobile_ctx::remember_token("not-a-real-token");
    let denied = execute_proxy(
        desktop_request("f001", "GET", &format!("{base}/api/sessions")),
        None,
        &CallerIdentity::Host,
    )
    .await
    .expect("F-001 请求应走完传输（拒绝发生在网关层，不是连接失败）");
    assert_gateway_denial(denied.status, &denied.body_text, "F-001 无中心在册");

    // F-002 认证链自身端点也被封死：不存在「无中心即可自助配对」的引导入口
    // （auth-center 停用 → 其公开档位随路由注销；网关中间件先于路由解析拒 → 401）
    let no_bootstrap = auth
        .request_pairing(&base, ctx.device_id, ctx.device_name, ctx.fingerprint)
        .await
        .expect_err("F-002 无中心在册时认证链端点不得开放（否则等于给出无认证的自助配对入口）");
    assert_transport_denial(no_bootstrap, 401, "F-002 无中心时认证链端点");

    // ==================== 阶段二：重激活中心 → F-004 伪造凭证 ====================
    desktop.activate(AUTH_CENTER_PLUGIN_ID).await;

    // F-004 中心在册但凭证无效：仍是一律拒绝（无「验签失败就放行」分支）
    mobile_ctx::remember_token("forged.jwt.token");
    let forged = execute_proxy(
        desktop_request("f004", "GET", &format!("{base}/api/sessions")),
        None,
        &CallerIdentity::Host,
    )
    .await
    .expect("F-004 伪造凭证的请求应走完传输（拒绝发生在认证中心）");
    assert_gateway_denial(forged.status, &forged.body_text, "F-004 伪造凭证");

    // ==================== F-003 正例对照：真凭证 → 放行 ====================
    // （放在反例后跑：唯一的放行路径，用来证明前面的 401 不是「总是拒绝」）
    let address = format!("127.0.0.1:{port}");
    let pairing = auth
        .request_pairing(&base, ctx.device_id, ctx.device_name, ctx.fingerprint)
        .await
        .expect("F-003 中心重激活后配对端点必须可达");
    let token = auth
        .verify_pairing_code(&base, ctx, &pairing.pairing_code, &address)
        .await
        .expect("F-003 配对换 token")
        .token;
    mobile_ctx::remember_token(&token);
    let allowed = execute_proxy(
        desktop_request("f003", "GET", &format!("{base}/api/sessions")),
        None,
        &CallerIdentity::Host,
    )
    .await
    .expect("F-003 真凭证下请求可走完");
    assert_eq!(allowed.status, 200, "F-003 真凭证必须放行：{}", allowed.body_text);
    let allowed_env: serde_json::Value = serde_json::from_str(&allowed.body_text)
        .unwrap_or_else(|e| panic!("F-003 响应应为业务信封：{e}；body={}", allowed.body_text));
    assert_eq!(allowed_env["code"], 0, "F-003 真凭证信封 code 应为 0：{allowed_env}");
    assert!(
        allowed_env["data"]["sessions"].as_array().is_some(),
        "F-003 data.sessions 应为数组（空数组 = 放行了但无数据）：{allowed_env}"
    );

    // ==================== F-005 WS 面同一闸门（伪造凭证） ====================
    // 伪造凭证：链路会带退避反复重连（证明它确实在尝试），但**永不 live**、零字节
    let outputs = Arc::new(mobile_ctx::OutputRecorder::default());
    let ghost = "crossend-failclosed-ghost-session";
    let world_forged = MobilePluginWorld::load_terminal_plugin(port, "forged.jwt.token").await;
    world_forged.page_subscribe(ghost, mobile_ctx::output_channel(outputs.clone()));
    world_forged
        .invoke("bedcode.subscribe", serde_json::json!({ "sessionId": ghost }))
        .await
        .expect("F-005 subscribe 命令可调用（拒绝发生在 WS 认证闸门）");
    // 给足多轮重连的时间窗：任一轮都不许通过认证闸门
    tokio::time::sleep(Duration::from_secs(4)).await;
    let state = world_forged
        .invoke("bedcode.get-state", serde_json::json!({ "sessionId": ghost }))
        .await
        .expect("F-005 get-state 可调用");
    assert_ne!(
        state["phase"], "live",
        "F-005 无效凭证下链路绝不能进入 live（宿主 close 4001 必须真的挡住）：{state}"
    );
    assert_ne!(state["subscribed"], true, "F-005 无效凭证下不得订阅成功：{state}");
    assert!(
        outputs.bytes().is_empty(),
        "F-005 无效凭证下不得有任何终端输出字节到达移动端页面通道，got {} 字节",
        outputs.bytes().len()
    );

    // ==================== F-006 真实撤销的凭证：policy 档拒绝 ====================
    // 签名合法（中心真签）但信任记录已软删——与 F-005 的「验签失败」区分开：
    // 拒绝来自中心 policy 的撤销检查，不是密码学失败。WS 面同闸：永不 live。
    let trust = desktop
        .plugin_api_call("com.wasmnest.auth-center.trust-list", serde_json::json!(null))
        .await;
    let record = trust["devices"]
        .as_array()
        .expect("F-006 trust-list 应返回 devices 数组")
        .iter()
        .find(|d| d["kind"] == "pairing" && d["fingerprint"] == ctx.fingerprint)
        .unwrap_or_else(|| panic!("F-006 撤销前信任列表必须含本设备：{trust}"));
    let pairing_id = record["id"].as_str().expect("F-006 配对记录 id").to_string();
    let revoked = desktop
        .plugin_api_call("com.wasmnest.auth-center.trust-revoke", serde_json::json!(pairing_id))
        .await;
    assert_eq!(revoked["removed"], true, "F-006 撤销必须真实落库：{revoked}");

    // 移动真插件持**被撤销但仍签名有效**的 token 建链：永不 live、零字节
    mobile_ctx::remember_token(&token);
    let outputs_revoked = Arc::new(mobile_ctx::OutputRecorder::default());
    let ghost_revoked = "crossend-failclosed-ghost-revoked";
    let world_revoked = MobilePluginWorld::load_terminal_plugin(port, &token).await;
    world_revoked.page_subscribe(ghost_revoked, mobile_ctx::output_channel(outputs_revoked.clone()));
    world_revoked
        .invoke("bedcode.subscribe", serde_json::json!({ "sessionId": ghost_revoked }))
        .await
        .expect("F-006 subscribe 命令可调用（拒绝发生在 WS 认证闸门）");
    tokio::time::sleep(Duration::from_secs(4)).await;
    let state_revoked = world_revoked
        .invoke("bedcode.get-state", serde_json::json!({ "sessionId": ghost_revoked }))
        .await
        .expect("F-006 get-state 可调用");
    assert_ne!(
        state_revoked["phase"], "live",
        "F-006 撤销凭证下链路绝不能进入 live（policy 档拒绝与验签失败同闸）：{state_revoked}"
    );
    assert_ne!(
        state_revoked["subscribed"], true,
        "F-006 撤销凭证下不得订阅成功：{state_revoked}"
    );
    assert!(
        outputs_revoked.bytes().is_empty(),
        "F-006 撤销凭证下不得有任何终端输出字节，got {} 字节",
        outputs_revoked.bytes().len()
    );

    // 网关同闸：撤销后 token 在 HTTP 面同样 401（原因文本不出 wire，见头注）
    let blocked = execute_proxy(
        desktop_request("f006-gateway", "GET", &format!("{base}/api/sessions")),
        None,
        &CallerIdentity::Host,
    )
    .await
    .expect("F-006 撤销设备的请求应走完传输（拒绝发生在网关层）");
    assert_gateway_denial(blocked.status, &blocked.body_text, "F-006 撤销凭证网关");

    // ==================== 收尾 ====================
    mobile_ctx::clear_identity();
    desktop.shutdown().await;
}

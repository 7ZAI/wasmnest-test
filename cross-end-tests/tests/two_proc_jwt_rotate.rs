//! 场景（两进程版，2026-11-29）：入场密钥轮换后的宽限期（ADR 0033 密钥环）。
//!
//! 桌面侧拆成独立进程；轮换触发面 = 认证中心插件互调 `auth-grant`
//! （`method="jwt"` + `action=rotate-key` → `rotate_signing_key`，**kid 写在
//! claims 里**、验签按密钥环逐代尝试——`pairing/jwt.rs`）。单进程版
//! `jwt_rotate_reconnect.rs` 的轮换 api 还指向 bedcode（认证归属迁移前的写法），
//! 现真源 = `com.wasmnest.auth-center.auth-grant`。S-005 的跨端核心不变：
//! 客户端持「轮换前」的 token 过 WS 端点认证（移动真插件 + 真链路），桌面必须放行。
//!
//! 运行：`cargo build -p wasmnest-crossend-desktop-harness`（先建 harness）→
//! `cargo test -p cross-end-tests --no-default-features --features two-proc \
//!   --test two_proc_jwt_rotate -- --nocapture`。
//!
//! ## 行为契约（承接单进程版 S-001..S-005）
//!
//! | 契约 | 来源 | 行为 | 场景 |
//! |---|---|---|---|
//! | S-001 | 配对签发 + `handle_reauth` | 轮换前 token 可换发（前置状态） | 正例 |
//! | S-002 | `auth-grant jwt/rotate-key` → `rotate_signing_key` | 轮换返回 `{rotated:true, kid, previousKid}`，kid 推进 | 正例 |
//! | S-003 | 密钥环逐代尝试 + 宽限期 | **轮换前的旧 token 仍可换发**（不撤销） | 正例（核心） |
//! | S-004 | `issue_device_token` 带 active kid | 轮换后新签发的 token 带新 `kid`（claims） | 正例 |
//! | S-005 | WS 端点同一闸门 | 轮换前拿到的 token 仍能过 WS 端点认证（链路进 live + 真输出可达） | 正例（跨端时序） |
//!
//! 会话生命周期走桌面命令面 `session.ws.control`（口径同 `two_proc_terminal_ws.rs`
//! 头注：移动插件 host-http 无头 fail-closed，待裁决项不放行）；终端输入走 WS 面
//! `bedcode.send-input`（HTTP 输入面同受 egress 闸门限制）。

mod two_proc_common;

use std::sync::Arc;

use wasmnest_mobile_lib::auth::http::{AuthHttpClient, DeviceAuthContext};

use two_proc_common::desktop::{DesktopHarness, SESSION_PLUGIN_ID};
use two_proc_common::mobile_ctx;
use two_proc_common::mobile_plugin::MobilePluginWorld;

/// 中心侧 `auth-grant` 互调（`method` = 注册的认证方式，`params` = 该方式入参）
///
/// api 声明为双参 `(method, params)` → SDK 宏按元组反序列化，故 params 传**数组**。
/// 轮换动作的真源在 auth-center（认证归属迁移后 bedcode 不再自持签发密钥）。
async fn auth_grant(desktop: &mut DesktopHarness, method: &str, params: serde_json::Value) -> serde_json::Value {
    desktop
        .plugin_api_call(
            "com.wasmnest.auth-center.auth-grant",
            serde_json::json!([method, params]),
        )
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn key_rotation_keeps_previous_token_usable_from_mobile() {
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
    let address = format!("127.0.0.1:{port}");

    // ==================== S-001 轮换前：配对 + 换发 ====================
    let auth = AuthHttpClient::new();
    let ctx = DeviceAuthContext {
        device_id: "crossend-rotate-device",
        device_name: "CrossEnd Rotate",
        fingerprint: "crossend-rotate-fp",
        uid_hash: None,
    };
    let pairing = auth
        .request_pairing(&base, ctx.device_id, ctx.device_name, ctx.fingerprint)
        .await
        .expect("配对码签发");
    let pre_rotation = auth
        .verify_pairing_code(&base, ctx, &pairing.pairing_code, &address)
        .await
        .expect("配对码换 token")
        .token;
    mobile_ctx::remember_token(&pre_rotation);
    auth.reauth(&base, ctx.device_id, ctx.fingerprint, ctx.uid_hash, &pre_rotation)
        .await
        .expect("S-001 轮换前 token 必须可换发");
    let pre_kid = auth_grant(
        &mut desktop,
        "jwt",
        serde_json::json!({ "action": "verify", "token": pre_rotation }),
    )
    .await["kid"]
        .as_str()
        .expect("S-001 轮换前 token 应带 kid（claims）")
        .to_string();

    // ==================== S-002 轮换入场签发密钥 ====================
    let rotated = auth_grant(&mut desktop, "jwt", serde_json::json!({ "action": "rotate-key" })).await;
    assert_eq!(rotated["rotated"], true, "S-002 轮换应显式报告成功：{rotated}");
    let new_kid = rotated["kid"].as_str().expect("S-002 轮换结果应带新 kid").to_string();
    assert_ne!(new_kid, pre_kid, "S-002 轮换后 kid 必须推进");
    assert_eq!(
        rotated["previousKid"].as_str(),
        Some(pre_kid.as_str()),
        "S-002 轮换结果应点名上一代 kid（密钥环两代的证据）：{rotated}"
    );

    // ==================== S-003 旧 token 仍在宽限期内（不撤销） ====================
    let reauthed = auth
        .reauth(&base, ctx.device_id, ctx.fingerprint, ctx.uid_hash, &pre_rotation)
        .await
        .unwrap_or_else(|e| panic!("S-003 轮换前 token 必须仍在宽限期内可验签，got {e}"));
    assert!(!reauthed.token.is_empty(), "S-003 换发 token 不得为空");
    // 换发产物应带**新** kid（签发侧已切到新一代密钥）
    let reauthed_kid = auth_grant(
        &mut desktop,
        "jwt",
        serde_json::json!({ "action": "verify", "token": reauthed.token }),
    )
    .await["kid"]
        .as_str()
        .expect("S-003 换发 token 应带 kid")
        .to_string();
    assert_eq!(
        reauthed_kid, new_kid,
        "S-003 轮换后换发的 token 必须用新一代密钥签发（签发侧已切换）"
    );

    // ==================== S-005 轮换前的 token 仍能过 WS 端点认证 ====================
    // 这是本场景的跨端核心：客户端持有的是「轮换前」那张 token，桌面端必须放它进。
    // 移动端插件世界用**轮换前**那张 token 建连（模拟「设备没重新认证就重连」）
    let world = MobilePluginWorld::load_terminal_plugin(port, &pre_rotation).await;
    let config_id = desktop.seed_shell_config("cross-end-rotate").await;
    let start = desktop
        .plugin_command(
            SESSION_PLUGIN_ID,
            "session.ws.control",
            serde_json::json!({ "action": { "type": "start_session", "config_id": config_id } }),
        )
        .await;
    let session_id = start["session_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| panic!("S-005 桌面命令面 start_session 响应缺 session_id：{start}"))
        .to_string();

    // 故意把全局 token 换回**轮换前**那张（宿主代注用的就是它）
    mobile_ctx::remember_token(&pre_rotation);
    let outputs = Arc::new(mobile_ctx::OutputRecorder::default());
    world.page_subscribe(&session_id, mobile_ctx::output_channel(outputs.clone()));
    world
        .invoke("bedcode.subscribe", serde_json::json!({ "sessionId": session_id }))
        .await
        .expect("S-005 subscribe 可调用");
    world.wait_live(&session_id).await;
    // 端点认证放行 = 真数据可流：让真实 PTY 产出一段输出（WS 输入面）
    world
        .invoke(
            "bedcode.send-input",
            serde_json::json!({
                "sessionId": session_id,
                "data": "echo ROTATE_GRACE_OK",
                "specialKey": "enter",
            }),
        )
        .await
        .expect("S-005 写入输入");
    mobile_ctx::wait_output(&outputs, "ROTATE_GRACE_OK").await;

    // ==================== 收尾 ====================
    desktop
        .plugin_command(
            SESSION_PLUGIN_ID,
            "session.ws.control",
            serde_json::json!({ "action": { "type": "stop_session", "session_id": session_id } }),
        )
        .await;
    world
        .invoke("bedcode.remove", serde_json::json!({ "sessionId": session_id }))
        .await
        .expect("收尾移除链路命令可调用");
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    mobile_ctx::clear_identity();
    desktop.shutdown().await;
}

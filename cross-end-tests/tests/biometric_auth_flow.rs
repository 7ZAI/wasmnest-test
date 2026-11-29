//! 场景 13：生物认证正向链路（bind → challenge → verify → JWT）
//!
//! 覆盖的盲区：**绑定的凭证真的能用来认证**。`pairing_auth_flow` C-008 只钉了
//! 「未绑定 → 显性拒绝」；`/api/auth/biometric-bind|challenge|verify` 三端点的
//! 正向闭环此前零跨端覆盖。桌面侧验签真源 = auth-center WASM 内 p256
//! （`auth_http/biometric.rs::verify_biometric_signature`：SPKI DER base64 公钥 +
//! r||s base64 签名，**签名消息 = nonce 原文**）；密钥材料测侧自控——真实设备的
//! 私钥住 Android Keystore（无头进程之外，README 边界已注明），移动端请求字节
//! 仍由**真实客户端**生成（`AuthHttpClient::biometric_*`）。
//!
//! 挑战一次性语义（消费即作废，验签失败同样作废）由契约顺序钉住：B-003 消费
//! B-002 的挑战，B-004 必须先取**新**挑战——若挑战被复用，桌面侧
//! `Biometric challenge already consumed` 会以别的错误形态红。
//!
//! ## 行为契约（unit-test-discipline G1：每条有来源）
//!
//! | 契约 | 来源 | 行为 | 场景 |
//! |---|---|---|---|
//! | B-001 | `handle_biometric_bind` | 已配对 + token 指纹归属一致 → `{bound:true}` | 正例 |
//! | B-002 | `issue_challenge` | 绑定后挑战签发 → 非空 nonce + expiresIn | 正例 |
//! | B-003 | `verify_signature`（consume + 配对判定 + p256 验签） | nonce 原文 ECDSA 签名 → 签发 JWT；且回炉 reauth 可验（中心真签，非透传入参） | 正例（核心） |
//! | B-004 | `verify_biometric_signature` → `Ok(false)` | 对错误消息的合法签名 → 业务码 1009（验签失败 ≠ 挑战失效） | 反例 |
//! | B-005 | `handle_biometric_bind` token 校验 | 伪造 token bind → 业务码 1001 | 反例 |
//! | B-006 | 解绑（空公钥）→ `issue_challenge` | 解绑后挑战 → 业务码 1008（未绑定；状态迁移回 C-008 形态） | 反例 + 状态迁移 |

mod common;

use base64::Engine as _;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::SigningKey;
use p256::elliptic_curve::generic_array::GenericArray;
use p256::pkcs8::EncodePublicKey as _;
use wasmnest_mobile_lib::auth::http::{AuthHttpClient, DeviceAuthContext};
use wasmnest_mobile_lib::system::error::AppError;

use common::desktop_ctx;
use common::mobile_ctx;

/// 固定测试密钥标量（p256 私钥；只用于本测试的签名侧，不是任何真实凭证材料。
/// 固定值使失败可复现：密钥生成失败 = 测试 bug 而非环境问题）
const TEST_SIGNING_KEY_SEED: [u8; 32] = [
    0x4b, 0x1e, 0x0c, 0xa7, 0x33, 0x5d, 0x91, 0xf2, 0x88, 0x06, 0x14, 0x2b, 0x77, 0xa9, 0x50, 0xe3, 0x21, 0xcd, 0x84,
    0x6f, 0x09, 0xb8, 0xd2, 0x5a, 0xef, 0x30, 0x61, 0x97, 0xc4, 0x78, 0xab, 0x13,
];

/// 测试侧签名密钥（模拟设备端私钥持有者；桌面侧只见过 SPKI 公钥）
fn test_signing_key() -> SigningKey {
    SigningKey::from_bytes(GenericArray::from_slice(&TEST_SIGNING_KEY_SEED))
        .expect("固定测试密钥标量必须合法（非零且小于曲线阶）")
}

/// SPKI DER base64 公钥（bind 上报给桌面的 wire 形状，与生产设备一致）
fn test_public_key_spki_b64() -> String {
    let spki = test_signing_key()
        .verifying_key()
        .to_public_key_der()
        .expect("p256 公钥 SPKI DER 编码");
    base64::engine::general_purpose::STANDARD.encode(spki.as_bytes())
}

/// 对 `message` 原文做 ECDSA 签名并编码为 r||s base64（verify 端点的 wire 形状）
fn sign_message_b64(message: &str) -> String {
    let signature: p256::ecdsa::Signature = test_signing_key().sign(message.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(signature.to_bytes())
}

/// 断言业务码出现在错误消息里（移动端把桌面业务码透传进 `AppError::Auth`）
fn assert_business_code(err: &AppError, code: u32, what: &str) {
    match err {
        AppError::Auth(msg) => assert!(
            msg.contains(&code.to_string()),
            "{what}：错误消息应携带桌面业务码 {code}，got: {msg}"
        ),
        other => panic!("{what}：应映射为 AppError::Auth（桌面业务拒绝），got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn biometric_bind_challenge_verify_issues_real_token() {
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
        device_id: "crossend-biometric-device",
        device_name: "CrossEnd Biometric",
        fingerprint: "crossend-biometric-fp",
        uid_hash: None,
    };
    let address = format!("127.0.0.1:{port}");

    // ==================== 前置：真实配对 → token（bind 的凭证门） ====================
    let pairing = auth
        .request_pairing(&base, ctx.device_id, ctx.device_name, ctx.fingerprint)
        .await
        .expect("配对码签发");
    let token = auth
        .verify_pairing_code(&base, ctx, &pairing.pairing_code, &address)
        .await
        .expect("配对码换 token")
        .token;

    // ==================== B-001 绑定公钥 ====================
    let bound = auth
        .biometric_bind(
            &base,
            ctx.device_id,
            ctx.fingerprint,
            &test_public_key_spki_b64(),
            &token,
        )
        .await
        .expect("B-001 已配对设备的绑定必须成功");
    assert!(bound.bound, "B-001 绑定应回执 bound=true：{bound:?}");

    // ==================== B-002 挑战签发 ====================
    let challenge = auth
        .biometric_challenge(&base, ctx.device_id, ctx.fingerprint)
        .await
        .expect("B-002 已绑定设备必须能拿到挑战值");
    assert!(!challenge.challenge_nonce.is_empty(), "B-002 挑战 nonce 不得为空");
    assert!(challenge.expires_in > 0, "B-002 挑战有效期须为正");

    // ==================== B-003 正确签名 → 签发 JWT（核心正例） ====================
    let verified = auth
        .biometric_verify(
            &base,
            ctx.device_id,
            ctx.fingerprint,
            &challenge.challenge_nonce,
            &sign_message_b64(&challenge.challenge_nonce),
        )
        .await
        .expect("B-003 对挑战原文的正确签名必须换到 token");
    assert!(!verified.token.is_empty(), "B-003 签发 token 不得为空");
    assert!(verified.expires_in > 0, "B-003 token 有效期须为正");
    // 回炉 reauth：证明这是认证中心**真签**的 token（密钥环可验签、信任记录在册），
    // 杀掉「verify 只是把入参原样吐回」的变异
    auth.reauth(&base, ctx.device_id, ctx.fingerprint, ctx.uid_hash, &verified.token)
        .await
        .unwrap_or_else(|e| panic!("B-003 生物认证签发的 token 必须可复验，got {e}"));

    // ==================== B-004 错误消息的合法签名 → 1009 ====================
    // 挑战一次性：B-003 已消费 B-002 的挑战，验签失败同样作废——这里必须取新挑战
    let challenge2 = auth
        .biometric_challenge(&base, ctx.device_id, ctx.fingerprint)
        .await
        .expect("B-004 二次挑战签发");
    let wrong_signature = sign_message_b64(&format!("{}tampered", challenge2.challenge_nonce));
    let rejected = auth
        .biometric_verify(
            &base,
            ctx.device_id,
            ctx.fingerprint,
            &challenge2.challenge_nonce,
            &wrong_signature,
        )
        .await
        .expect_err("B-004 对错误消息的签名必须被拒（不得降级放行）");
    assert_business_code(&rejected, 1009, "B-004 验签失败");

    // ==================== B-005 伪造 token 的绑定 → 1001 ====================
    let forged_bind = auth
        .biometric_bind(
            &base,
            ctx.device_id,
            ctx.fingerprint,
            &test_public_key_spki_b64(),
            "forged.jwt.token",
        )
        .await
        .expect_err("B-005 伪造 token 不得绑定成功");
    assert_business_code(&forged_bind, 1001, "B-005 伪造 token 绑定");

    // ==================== B-006 解绑 → 挑战回到「未绑定」形态 ====================
    let unbound = auth
        .biometric_bind(&base, ctx.device_id, ctx.fingerprint, "", &token)
        .await
        .expect("B-006 空公钥解绑必须成功");
    assert!(!unbound.bound, "B-006 解绑应回执 bound=false：{unbound:?}");
    let challenge_after_unbind = auth
        .biometric_challenge(&base, ctx.device_id, ctx.fingerprint)
        .await
        .expect_err("B-006 解绑后不得再拿到挑战值");
    assert_business_code(&challenge_after_unbind, 1008, "B-006 解绑后挑战");

    // ==================== 收尾 ====================
    mobile_ctx::clear_identity();
    desktop_ctx::stop_server(handle, server_task).await;
    desktop_ctx::cleanup_temp_dirs();
}

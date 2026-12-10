//! 双端 WS 端口发现锁
//!
//! 桌面双端口形态（HTTP 面 `port` / WS 面 `wsPort`）下，局域网直连的移动端
//! 必须拿到运行态 WS 端口；隧道 `kind=http` 的单入口仍按入口端口回退。
//! 本锁钉住协议暴露面、探测缓存、消费点与 fail-visible 口径：
//!
//! - 桌面 `/api/health` JSON 含 `wsPort`（能力仓 `server-http`）；
//! - 桌面 mDNS TXT 含 `wsPort`（键名与 health 一致）；
//! - 移动 health 探测解析并缓存 `wsPort`；
//! - 移动事件 WS 优先用探测端口；直连缺字段点名报错；仅环回目标回退入口端口。

use std::fs;
use std::path::Path;

#[path = "common/repo_paths.rs"]
mod repo_paths;

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("{} 不可读: {e}", path.display()))
}

#[test]
fn desktop_health_exposes_runtime_ws_port() {
    let routes = read(&repo_paths::lib_root().join("wasmnest-server-http/src/routes.rs"));
    assert!(routes.contains("\"wsPort\""), "health JSON 必须含 wsPort");
    assert!(
        routes.contains("status_info.ws_port"),
        "wsPort 必须取宿主 supervisor 的运行态状态，不得用默认值兜底"
    );
}

#[test]
fn desktop_mdns_advertises_ws_port() {
    let constants = read(&repo_paths::lib_root().join("wasmnest-base/src/constants.rs"));
    assert!(
        constants.contains("TXT_KEY_WS_PORT: &str = \"wsPort\""),
        "TXT 键名必须与 health 的 wsPort 一致"
    );
    let supervisor = read(&repo_paths::desktop_root().join("src-tauri/src/server/supervisor.rs"));
    assert!(
        supervisor.contains("start_mdns_advertisement(http_port, ws_port)"),
        "mDNS 广播必须收到运行态 WS 端口"
    );
    assert!(supervisor.contains("TXT_KEY_WS_PORT"), "mDNS TXT 必须写入 WS 端口");
}

#[test]
fn mobile_discovers_and_uses_ws_port_with_fail_visible_fallback() {
    let proxy = read(&repo_paths::mobile_root().join("src-tauri/src/commands/http_proxy.rs"));
    assert!(proxy.contains("\"wsPort\""), "移动 health 探测必须解析 wsPort");
    assert!(
        proxy.contains("set_desktop_ws_port"),
        "探测结果必须按 (host, http_port) 缓存（probe 早于 ws_connect）"
    );

    let manager = read(&repo_paths::mobile_root().join("src-tauri/src/connection/manager.rs"));
    assert!(
        manager.contains("pub ws_port: Option<u16>"),
        "目标结构必须记录探测到的 WS 端口"
    );
    assert!(
        manager.contains("desktop_ws_port("),
        "事件 WS 必须按缓存查询运行态 WS 端口"
    );
    assert!(
        manager.contains("is_loopback_address("),
        "隧道单入口回退必须按环回地址判定"
    );
    assert!(
        manager.contains("缺 wsPort"),
        "直连缺字段必须点名报错，不得静默复用 HTTP 端口"
    );

    let state = read(&repo_paths::mobile_root().join("src-tauri/src/state.rs"));
    assert!(
        state.contains("pub fn set_desktop_ws_port") && state.contains("pub fn desktop_ws_port"),
        "WS 端口缓存必须有存取两端的显式函数"
    );
}

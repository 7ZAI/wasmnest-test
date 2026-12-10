//! SDK host 能力面一致性锁
//!
//! 双端 SDK 的 host trait 必须与「该端真实可用」的 WIT 面一致；有意端差异
//! （移动无 audio / browser，worker 仅桌面）显式登记在下方白名单，不靠注释。
//!
//! 钉住：
//! - 移动 `HostPeer` 含 `peer_node_info` / `peer_configure_relay`（WIT 已有，
//!   SDK 曾落后）；
//! - 桌面 `HostAudio` 八原语齐全并出现在 `wasm_host` 的实现里；
//! - 白名单外不得出现「一端有 trait 文件、另一端无对应 WIT」的静默缺口。

use std::fs;
use std::path::{Path, PathBuf};

#[path = "common/repo_paths.rs"]
mod repo_paths;

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("{} 不可读: {e}", path.display()))
}

fn sdk_src(root: PathBuf) -> PathBuf {
    root.join("packages").join("plugin-sdk-mobile/rust/src")
}

fn desktop_sdk_src() -> PathBuf {
    repo_paths::desktop_root().join("packages/plugin-sdk-desktop/rust/src")
}

/// 移动 peer：WIT 已有两个原语，SDK trait 与 WasmHost 实现都必须跟上。
#[test]
fn mobile_peer_sdk_covers_node_info_and_configure_relay() {
    let peer = read(&sdk_src(repo_paths::mobile_root()).join("host/peer.rs"));
    for method in ["fn peer_node_info", "fn peer_configure_relay"] {
        assert!(peer.contains(method), "移动 HostPeer 缺 {method}");
    }
    let wasm_host = read(&sdk_src(repo_paths::mobile_root()).join("wasm_host.rs"));
    for method in ["fn peer_node_info", "fn peer_configure_relay"] {
        assert!(
            wasm_host.contains(method),
            "移动 WasmHost 未转发 {method}（trait 缺实现会编译失败）"
        );
    }
}

/// 桌面 audio：八个 WIT 原语逐一出现在 trait 与 WasmHost 实现里。
#[test]
fn desktop_audio_sdk_covers_all_wit_primitives() {
    let audio_path = desktop_sdk_src().join("host/audio.rs");
    assert!(
        audio_path.is_file(),
        "桌面 SDK 缺 host/audio.rs（WIT host-audio 已存在）"
    );
    let audio = read(&audio_path);
    for method in [
        "fn audio_list_devices",
        "fn audio_status",
        "fn audio_open",
        "fn audio_start",
        "fn audio_stop",
        "fn audio_close",
        "fn audio_ring_fetch",
        "fn audio_level",
    ] {
        assert!(audio.contains(method), "桌面 HostAudio 缺 {method}");
    }
    let wasm_host = read(&desktop_sdk_src().join("wasm_host.rs"));
    assert!(
        wasm_host.contains("impl HostAudio for WasmHost"),
        "桌面 WasmHost 未实现 HostAudio"
    );
    let host_mod = read(&desktop_sdk_src().join("host/mod.rs"));
    assert!(
        host_mod.contains("pub use audio::{") && host_mod.contains("HostAudio"),
        "host/mod.rs 未导出 HostAudio"
    );
}

/// 端差异白名单：移动 SDK 不应出现桌面独有 capability 的 trait 文件。
#[test]
fn mobile_sdk_has_no_desktop_only_capability_files() {
    let mobile_host = sdk_src(repo_paths::mobile_root()).join("host");
    for desktop_only in ["audio.rs", "browser.rs", "worker.rs"] {
        assert!(
            !mobile_host.join(desktop_only).is_file(),
            "移动 SDK 出现桌面独有能力文件 host/{desktop_only}（应登记为端差异而非补实现）"
        );
    }
}

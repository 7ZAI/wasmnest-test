//! 场景 11：mDNS 发现/广播 + `/api/health` 探测（用户「发现并连上桌面」的入口）
//!
//! 覆盖的盲区：**连接建立之前的整条链路**。既有场景全部靠 `set_target` 直连绕过：
//! 用户真实路径是「扫到局域网里的桌面 → 看一眼 health → 连上去」，这三步此前
//! 从未被两端同时跑过。断了的症状非常安静：移动端「扫不到设备」列表空着，
//! 桌面端一切正常，没有任何错误可查。
//!
//! ## 为什么这个场景必须走 supervisor 启动（而不是 `start_server`）
//!
//! 服务器生命周期的**实现**是 `wasmnest_desktop_lib::server::supervisor::ServerSupervisor`：
//! 它把端口写进自己的状态（`/api/health` 的 `port` 取自这里）、登记 mDNS 广播
//! （`start_mdns_advertisement`）、重置指标。生产 GUI 不再在 boot 自启服务器——
//! 应用注册端点时经服务租约 acquire `net.transport`，由 `TransportService`
//! 调用同一对 `supervisor.start/stop`；本 rig 直接调用这条底层动作，等价于
//! 「某个应用持有了传输面」，广播时序与生产一致。
//! 而 rig 常用的 `composition::start_http_server` → `app::serve` **绕过 supervisor**：
//! 既不广播（票面观察到的现象），`/api/health` 还会报默认端口 8765 而不是真实端口。
//! 本文件因此走 supervisor 同款启动，断言的是生产真实发生的那三件事。
//!
//! ## 同机多实例：广播实例名已带进程唯一后缀
//!
//! 本场景用 mDNS 做「发现」。广播实例名 = `WasmNest-<device_name>-<instance_id>`，
//! `device_name` 取系统信息端口（宿主壳代理 = 机器名），`instance_id` 是
//! `wasmnest_desktop_lib::server::supervisor::mdns_instance_id()` 给出的进程唯一后缀。
//!
//! 历史问题：旧版实例名只有 `WasmNest-<device_name>`，同机跑着真桌面端时与 rig
//! 逐字相同 → 两个应答者抢同一实例名，RFC 6762 把后到者改名；移动端发现缓存
//! 按 `instance_name` 建 `HashMap`，同名记录互相覆盖，TXT 又完全一致，导致
//! 「有时候扫不到对方」（实测同机复跑一次红一次绿）。
//!
//! 根治：实例名追加进程唯一后缀后，同机多实例各自广播不同实例名，不再触发
//! 冲突改名与缓存覆盖；TXT 的 `device_name` 仍是稳定机器名，用户看到的名字不变。
//! 本测试按**精确实例名**（而非 TXT）选取 rig 自己的记录——若只按 TXT 选，
//! 同机两条同名记录仍会让端口断言退化为随机挑选。
//!
//! ⚠ **不得**为了「在共享主机上稳定绿」而把记录选择判据改成 rig 端口——
//! 那会让端口断言退化为选择条件、失去钉住力。选择判据必须是实例名里的进程
//! 唯一后缀（真实身份），端口断言才保持独立有效。

//! ## 行为契约（unit-test-discipline G1：每条有来源）
//!
//! | 契约 | 来源（代码证据） | 行为 | 场景 |
//! |---|---|---|---|
//! | M-001 | 桌面 `supervisor::start_mdns_advertisement`（经 `net.transport` 服务启动）→ `MdnsAdvertiser::start`；移动端 `MdnsDiscovery::start_headless` / `get_services` | 桌面广播 → 移动端真实浏览 `_wasmnest._tcp.local.` → 解析出该服务：`port` 与真实服务器端口逐字一致、`platform == "desktop"`、`device_name` = 实例名、`version` TXT 逐字、`address` 非空且可达、`host_name` 以 `.local.` 结尾 | 正例 |
//! | M-002 | 移动端 `httpProbe`（`useHttpApi.ts:620`）照抄其请求构造：`egress_declare_desktop_target` → `kind="desktop"` 的 `GET /api/health` | 探测真实往返 → 断言 `{status:"ok", port:<真实端口>, uptime_secs:≥0}`（与前端解析的三个字段逐字对齐） | 正例 |
//! | M-003 | 移动端 `MdnsDiscovery::stop` | 停止后移动端发现列表清空（发现链路不留陈旧条目，用户不会连到已下线的机器） | 正例 |

mod common;

use std::time::Duration;

use futures_util::FutureExt;
use wasmnest_mobile_lib::mdns::discovery::MdnsDiscovery;

use common::desktop_ctx;
use common::mobile_ctx;

/// panic 路径也要清临时目录
struct TempDirGuard;

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        desktop_ctx::cleanup_temp_dirs();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mobile_discovers_desktop_over_mdns_and_probes_health() {
    if tracing_subscriber::fmt()
        .with_test_writer()
        .with_max_level(tracing::Level::DEBUG)
        .try_init()
        .is_err()
    {
        tracing::debug!("tracing subscriber already initialized");
    }

    desktop_ctx::init_app_context().await;
    let _temp_dirs = TempDirGuard;
    let port = desktop_ctx::pick_free_port();
    // 生产同款启动（supervisor 顺带起 mDNS 广播 + 把真实端口写进 /api/health）
    desktop_ctx::start_server_via_supervisor(port).await;
    // 发现器由外层持有：失败路径也要能**正常 stop**（直接 drop 一个运行中的
    // `mdns_sd::ServiceDaemon` 会 join 它的收包线程，失败一轮要等 ~2 分钟）
    let discovery = MdnsDiscovery::new();
    let outcome = std::panic::AssertUnwindSafe(scenario(port, &discovery))
        .catch_unwind()
        .await;
    let _ = discovery.stop().await;
    desktop_ctx::stop_server_via_supervisor().await;
    mobile_ctx::clear_identity();
    if let Err(payload) = outcome {
        std::panic::resume_unwind(payload);
    }
}

/// 场景主体（独立成函数：让收尾能在断言失败时也执行，见外层 `catch_unwind`）
async fn scenario(port: u16, discovery: &MdnsDiscovery) {
    mobile_ctx::set_target(port).await;

    // 广播里的实例名 / 版本按 supervisor 的同一份规则算出
    // （`WasmNest-<device>-<instance_id>`，显示名 TXT 仍是 `WasmNest-<device>`）
    let info = desktop_ctx::system_info();
    let display_name = format!("WasmNest-{}", info.device_name);
    let expected_instance = format!(
        "{}-{}.{}",
        display_name,
        wasmnest_desktop_lib::server::supervisor::mdns_instance_id(),
        wasmnest_discovery_engine::types::SERVICE_TYPE
    );
    let expected_version = desktop_ctx::advertised_app_version();

    // ==================== M-001 移动端浏览 ====================
    discovery.start_headless().await.expect("移动端开始浏览 mDNS");
    assert!(discovery.is_scanning().await, "M-001 浏览应处于扫描中");

    // mDNS 是异步解析 + 组播：轮询等待，不定值 sleep（预算同 mobile_ctx::WAIT_TIMEOUT）
    let deadline = std::time::Instant::now() + mobile_ctx::WAIT_TIMEOUT;
    let found = loop {
        let services = discovery.get_services().await;
        // 等同机其它桌面实例的记录先到：只认自己那个实例名，避免提前跳出后选不到
        if services.iter().any(|s| s.instance_name == expected_instance) {
            break services;
        }
        if std::time::Instant::now() >= deadline {
            panic!(
                "M-001 桌面已广播 {expected_instance}，移动端 15s 内未发现（若本机/容器无组播则此环境\
                 无法验证，见交付说明）；发现列表={services:#?}"
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    // 按精确实例名选取 rig 自己的广播：同机若有第二个桌面实例，其显示名 TXT 相同，
    // 只有进程唯一后缀能区分；仍按端口选会让端口断言失去钉住力。
    let desktop = found
        .iter()
        .find(|s| s.instance_name == expected_instance)
        .unwrap_or_else(|| panic!("M-001 发现列表应含桌面服务 {expected_instance}，实际={found:#?}"));

    assert_eq!(
        desktop.port, port,
        "M-001 发现到的端口必须与 rig 服务器真实端口逐字一致（用户按这条连）"
    );
    assert_eq!(
        desktop.platform, "desktop",
        "M-001 platform TXT 应为 desktop（移动端据此区分桌面/移动端广播）"
    );
    assert_eq!(
        desktop.device_name, display_name,
        "M-001 device_name TXT 应是稳定的机器名（列表展示名，不带进程后缀）"
    );
    assert!(
        !desktop.address.is_empty(),
        "M-001 解析出的 address 不得为空（空 = 用户无从连接）"
    );
    assert_eq!(
        desktop.txt_records.get("version").map(String::as_str),
        Some(expected_version.as_str()),
        "M-001 version TXT 应逐字透传桌面**应用**版本（真源 = SystemInfoPort::app_version，\
         不是 SystemInfo::collect().app_version —— 后者是 server-base 包的版本）"
    );
    assert!(
        desktop.host_name.ends_with(".local."),
        "M-001 主机名应为 <实例名>.local.（advertiser 按此注册），got {}",
        desktop.host_name
    );

    // ==================== M-002 /api/health 探测（照抄前端 httpProbe 的请求构造） ====================
    // 前端先声明目标（probe 发生在 ws_connect 之前，ConnectionManager 尚未设目标）。
    // 命令面 `egress_declare_desktop_target` 只是凭证门 + 声明动作，rig 无宿主凭证，
    // 按移动端宿主自身测试的口径直调声明动作（门与动作的拆分见其实现注释）
    wasmnest_mobile_lib::egress::policy().add_desktop_target(&desktop.address, desktop.port);

    let probe = wasmnest_mobile_lib::commands::http_proxy::execute_proxy(
        wasmnest_mobile_lib::commands::http_proxy::HttpProxyRequest {
            request_id: "m002-probe".to_string(),
            method: "GET".to_string(),
            url: format!("http://{}:{}/api/health", desktop.address, desktop.port),
            headers: Default::default(),
            body: None,
            timeout_ms: Some(3_000), // 前端同值
            kind: Some("desktop".to_string()),
        },
        None,
        &wasmnest_mobile_lib::commands::host_gate::CallerIdentity::Host,
    )
    .await
    .expect("M-002 /api/health 探测必须往返成功");
    assert_eq!(probe.status, 200, "M-002 探测应 200（body={}）", probe.body_text);
    let health: serde_json::Value = serde_json::from_str(&probe.body_text)
        .unwrap_or_else(|e| panic!("M-002 health 响应应为 JSON，got {:?}（{e}）", probe.body_text));
    assert_eq!(health["status"], "ok", "M-002 status 应为 ok");
    assert_eq!(
        health["port"], desktop.port,
        "M-002 health.port 必须与发现到的端口一致（两端对「连哪个口」达成同一结论）"
    );
    assert!(
        health["uptime_secs"].is_u64(),
        "M-002 uptime_secs 应为无符号整数（前端直接展示），got {}",
        health["uptime_secs"]
    );

    // ==================== M-003 停止后不留陈旧条目 ====================
    // （真正的 stop 在外层收尾里做——失败路径也要停；这里只验「停止后不留陈旧条目」）
    discovery.stop().await.expect("M-003 停止浏览");
    assert!(
        discovery.get_services().await.is_empty(),
        "M-003 停止浏览后不应残留已发现服务（用户会连到已下线的机器）"
    );
}

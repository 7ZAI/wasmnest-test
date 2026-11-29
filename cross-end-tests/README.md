# 跨端真实互连测试工程（cross-end-tests）

让「桌面端真实 Actix 服务器 + 真实 wasm 认证中心产物」与「移动端真实客户端代码 / 随包真
wasm 插件产物」在测试里真实互连：**零 mock、不开 adb、不起 WebView**。与 `perf-tests/`
（性能测量）平级、独立 Cargo workspace，无真机 / 无 GUI 的机器上必须可跑。

**范围原则：本仓只做跨端（移动端 ↔ 桌面端）相关的业务 / 功能测试。** 单端行为与能力域
内部语义由各自工程的集成测试覆盖，本仓不重复——分工见下节。

## 为什么存在

两端既有测试各自用协议级 mock 对端：桌面测试拿通用 reqwest / 裸 WS 当移动端，移动端
测试拿假桌面服务器当对端。两套 mock 各自自洽——**文档与任一端实现偏离时，两端测试
全绿，真实互连必坏**。本工程把两端真实实现放进同一测试进程（或相邻两进程）里对撞，
每个场景附带逐条标明来源的行为契约表（测试头注释）。

## 工程布局

```text
cross-end-tests（Cargo workspace，主包兼作 workspace 根）
├─ tests/             场景二进制：单进程 rig（desktop feature）+ 两进程 rig（two-proc feature）
│                     跨端契约锁（wire / 权限 / 命令 / 身份 / 接线 / mDNS 单例）
│                     peer 传输 / 共享目录集成（真实 libp2p 回环直连）
│   └─ common/       共享装配：desktop_ctx（无头桌面服务器）/ mobile_ctx / mobile_plugin（真插件产物）
├─ desktop-harness/   两进程 rig 的桌面进程：无头装配 + stdin/stdout JSON-RPC 控制面
└─ relay-transport/   穿透传输面：真实 wasmnest-relay 服务端 ↔ wasmnest-p2p-engine 客户端
```

每个场景 = 一个独立测试二进制：桌面端 `AppContext` 与端口注册表是进程级 `OnceLock`
单例，场景间靠进程隔离，场景子步骤串行。

## 测试分工（谁测什么）

- **各工程自持测试**：单端行为与单域语义留在各自工程——平台仓桌面 `pty_session_chain`、
  移动 `terminal_plugin_pipe_e2e` 等集成测试，能力仓各 crate 的单测与自洽用例。本仓不
  重复造这些覆盖。
- **本仓主线（跨端业务 / 功能测试）**：两端真实实现的**相遇面**——配对认证、会话 HTTP、
  终端流、事件通道、HTTP 代理、mDNS 发现、生命周期联动、fail-closed 语义，加上跨端
  契约锁（词汇 / 身份 / 接线防漂移）。
- **本仓随迁面（主题归属能力域）**：peer 传输行为与穿透传输相遇面物理住在本仓，主题
  归属能力域 crate——peer-net-dissolve 票把 `wasmnest-server-peer-net` 的自持集成测试
  迁入本仓；`wasmnest-p2p-engine` 边界锁禁止 dev-dependencies 出现内部 crate，引擎 ↔
  真实 `wasmnest-relay` 的相遇只能落在本测试工程。域内语义仍由能力仓自持测试钉住。

## 前置条件

| 依赖 | 说明 |
| --- | --- |
| 四仓 sibling 布局 | 平台仓 `wasmnest`、能力仓 `wasmnest-lib` 与本仓同级；Cargo path 依赖与 `tests/common/repo_paths.rs` 都指到同一物理路径（能力 crate 在依赖图里只有一份，类型同一性成立）。resolver fail-visible，`WASMNEST_PLATFORM_ROOT` / `WASMNEST_LIB_ROOT` / `WASMNEST_APPS_ROOT` 可覆盖 |
| Rust stable | 依赖图含 tauri + wasmtime + actix，编译重；容器根 `.cargo/config.toml` 已限 `jobs` 防 OOM |
| 无真机 / 无 GUI | 默认 `cargo test` 不依赖设备；桌面脚本点击 + USB 真机的双端 UI E2E 住应用仓 `wasmnest-apps/e2e/dual/`，是 nightly / 发布前的另一层回归 |

## 运行

```bash
cd cross-end-tests

# 单进程 rig（default = desktop feature）：可跑场景 + 全部源码锁 + peer 传输集成
cargo test

# 两进程 rig：先在 default 模式建桌面 harness bin，再切 two-proc 跑测试侧
cargo build -p wasmnest-crossend-desktop-harness
cargo test -p cross-end-tests --no-default-features --features two-proc

# 穿透传输面（只编传输栈，不拖 tauri / wasmtime）
cargo test -p relay-transport

# 已部署公网中继用例（显式运行；缺环境变量直接 panic，不静默跳过）
WASMNEST_RELAY_E2E_ADDRS=<multiaddr,...> cargo test -p relay-transport -- --ignored
```

> [!WARNING]
> `desktop` 与 `two-proc` 两个 feature cargo 无法强制互斥：混用会把桌面宿主模块重新
> 编进测试进程，复现单进程 rig 的依赖图污染——`two_proc_selfcheck` 的 inventory
> 装配守卫运行时直接红（fail-visible，不静默）。

## 测试矩阵

### 单进程 rig（`desktop` feature）

同一进程内装配桌面无头服务器（真实插件 + 真实 PTY）与移动端客户端。可跑场景的移动侧
驱动走 Rust 真客户端（或声明的同版本 reqwest 触发面）；判据必须落在移动 wasm 插件
**宿主域实现**上的场景受单进程结构性限制（见「边界」），已 `#[ignore]`。

| 测试目标 | 覆盖 | 状态 |
| --- | --- | --- |
| `harness_selfcheck` | 台子自检：地址真源回读 / 端口装配面 / 真插件应答 / 停机后端口归属失效 / WS 端点登记 | 运行 |
| `pairing_auth_flow` | 配对/认证闭环 C-001..C-008：配对码、verify 错码不清码、JWT 签发/回炉/篡改拒绝、QR 一次性、生物凭证端点显性 | 运行 |
| `event_channel_flow` | 事件通道 `session-control` 真实往返：桌面插件广播 → WS 端点 → 移动 WS 客户端 → 事件路由；就绪判据取注册表认证态，不靠 sleep | 运行 |
| `http_proxy_flow` | HTTP 代理面（Egress 门禁 + JWT 注入 + 链路加密信封）：以桌面加密计数器 + 白名单对照证明「加密真的发生」，防「明文 200」恒真 | 运行 |
| `mdns_health_flow` | mDNS 发现 + `/api/health` 探测：走 supervisor 同款启动（广播时序与生产一致）；广播实例名带进程唯一后缀 | 运行 |
| `pairing_revocation_flow` | 配对撤销闭环 R-001..R-006：trust-list 寻址、撤销落库、撤销后 reauth 与 HTTP 网关同闸显性拒绝、重复撤销幂等 | 运行 |
| `biometric_auth_flow` | 生物认证正向链路 B-001..B-006：bind（SPKI p256 公钥）→ challenge → verify 签发真 token（可回炉复验）、错误签名 1009 / 伪造 token 1001 / 解绑后 1008 | 运行 |
| `jwt_rotate_reconnect` | 入场密钥轮换宽限期：轮换不撤销旧 token，旧 token 换发 / WS 端点仍可认证 | `#[ignore]`（两进程版承接） |
| `session_http_flow` | 会话控制 HTTP 面（移动真插件产物 ↔ 桌面真插件）：start/list/input/stop/remove、业务码非 0 无 data | `#[ignore]`（业务契约两进程版承接） |
| `terminal_ws_flow` | 终端流跨端闭环 C-001..C-009：预热零字节、订阅重放、输入独占行、输出字节严格递增、重订阅整段重放、背压逃生阀 | `#[ignore]`（两进程版承接） |
| `fail_closed_flow` | fail-closed 失败路径：无中心在册 / 非法凭证一律显性拒绝；WS 链路重连但永不 live、零输出 | `#[ignore]`（两进程版承接） |
| `lifecycle_flow` | 插件停用/激活联动：停用 → WS 回收 → 移动显性回落；重新激活后身份不丢、链路可重建 | `#[ignore]`（两进程版承接） |

### 两进程 rig（`two-proc` feature）

桌面侧拆成独立进程 `desktop-harness`（装配守卫 → 无头 `AppContext` → 自选端口起真
服务器 → stdout 首行 `READY <port>` → JSON-RPC 控制面），测试进程只链移动侧——移动
插件的宿主域实现无竞争安装，走**移动生产实现**，经真实 TCP 互连。

| 测试目标 | 覆盖 |
| --- | --- |
| `two_proc_selfcheck` | 台子自检：inventory 装配守卫（测试进程只含移动宿主模块）+ spawn → READY → RPC 往返 → 优雅关停 |
| `two_proc_terminal_ws` | 终端流跨端闭环 C-001..C-009（判据函数与单进程版逐字一致）；会话生命周期走桌面命令面 `session.ws.control`（host-http 对无头上下文结构性 fail-closed） |
| `two_proc_session_http` | 会话控制 HTTP 面 SH-001..SH-007（承接单进程版业务契约）：驱动走移动真实代理面 `execute_proxy`（前端唯一 HTTP 出路）↔ 桌面真 REST；未知 configId 1002 / ghost 会话不对称 / pty:exit 终态轮询 |
| `two_proc_fail_closed` | fail-closed F-001..F-006：无中心在册（rpc 停用 auth-center 真实复现）/ 伪造凭证 → 网关 401 + `code=1007`；WS 面伪造凭证与**真实撤销凭证**（policy 档）都永不 live、零输出 |
| `two_proc_lifecycle` | 生命周期 LC-001..LC-004：rpc 停用 → WS 回收 → 移动显性回落；路由注销 → 会话 HTTP 面 404（非空列表）；重激活 → 同 token 仍有效、链路可重建 |
| `two_proc_jwt_rotate` | 密钥轮换宽限期 S-001..S-005：轮换 api 真源 = `com.wasmnest.auth-center.auth-grant`；轮换前旧 token 可换发 + 可过 WS 端点认证（真链路 + 真 PTY 输出） |

### 跨端契约锁（源码锁，两种模式都编译）

跨端契约的静态防漂移锁。扫描面横跨能力仓与双端宿主（经 `repo_paths.rs` 解析，fail-visible）：
锁读不到文件就退化成「扫不到即无命中」的假绿灯，所以路径解析失败必须 panic。

| 测试目标 | 锁什么 |
| --- | --- |
| `wire_drift_locks` | wire 契约词汇漂移：机制 crate 自持的 wire 副本与平台 SDK 真源**逐字比对**，任一侧改字段 / 类型 / 注释即红，双侧必须同步改 |
| `permission_vocabulary_lock` | 权限词汇真源（wasm-core `PERMISSION_VOCABULARY`）钉到打包生成物 / manifest / 门禁落点等五处事实，杜绝「无人执行」的死权限位与漏跑的生成器 |
| `command_vocabulary_lock` | 双端生命周期命令臂**同名**（只钉命名；语义归两端编排层测试，行为链路归 `lifecycle_flow`） |
| `bedcode_app_identity_lock` | BedCode 应用身份 V3：显示名 / rust lib 名 / 目录 slug 三件豁免与「id 家族已改」互为反向约束，漏改或过度改都红 |
| `file_transfer_wiring_lock` | file-transfer 单产物接线防漂移（六条判据）：核内判据零回流 / 台账纯转出 / 双端适配器在场 / 端口面登记在册等 |
| `mdns_browse_singleton_lock` | mDNS 浏览单例：全进程对同一服务类型只有类型中枢可 `daemon.browse` / `stop_browse`（双端 file-transfer 互相发现失败的根因） |

### peer 传输 / 共享目录集成（随迁面，主题归属 `wasmnest-server-peer-net`）

自持集成测试随 peer-net-dissolve 票迁入本仓：真实 libp2p 回环直连的行为票验证缝。域内
语义由能力仓自持测试钉住，本仓不重复。

| 测试目标 | 覆盖 |
| --- | --- |
| `peer_harness` | 双节点 harness：进程内多实例、回环互指、recording 闸门 + EchoHandler（闸门策略矩阵在此覆盖） |
| `peer_transfer_session` | 单文件推送 A→B 全生命周期：终态事件、落盘内容与 `.part` 去留、进度事件序列（issue 05） |
| `peer_shared_dirs` | 共享目录浏览/拉取 AC：真实 Fs 目录 / SAF 缝 / 未信任节点结构不可达 / 只读约束（issue 07） |
| `peer_pause_symmetry` | 双端暂停/恢复/取消对称性：不掐连接、不丢断点，恢复后按落盘偏移续流、内容逐字节一致 |
| `peer_discovery_injection` | 发现注入缝：手工构造的 `DiscoveredPeerRecord` 经与 mDNS 回调同一入口喂入 → 直接拨号成功（issue 03） |

### relay-transport（随迁面，主题归属 `wasmnest-relay` / `wasmnest-p2p-engine`）

穿透传输的**相遇面**：场景只依赖能力仓 `wasmnest-relay` + `wasmnest-p2p-engine`——
单独成 workspace 成员，避免任何 test target 把宿主 lib（tauri + wasmtime）拖进编译。
落在本测试工程而非引擎 crate，是因为 `wasmnest-p2p-engine` 边界锁禁止 dev-dependencies
出现内部 crate（详见 `relay_probe.rs` 头注释）；中继自身配置 / 准入 / 指标的语义由
`wasmnest-relay` 自持单测钉住。

| 测试目标 | 覆盖 |
| --- | --- |
| `relay_probe` | 引擎探测 ↔ 真实中继**只读**连通性：地址 / PeerId / 指纹逐字相等、身份不匹配显性拒绝（不当作不可达）、不可达逐候选点名 |
| `relay_reservation_flow` | 真实中继端到端：预留 → `/p2p-circuit` 拨号 → 具名流 64 KiB 往返逐字一致 + 中继指标佐证（进程内中继 CI 可跑；已部署公网中继 `#[ignore]` + `WASMNEST_RELAY_E2E_ADDRS`） |

## 设计不变量

1. **零 mock**：桌面侧跑真实插件 + 真实 PTY + 真实服务器；移动侧跑真实 HTTP / WS
   客户端与随包真插件产物。替身只**记录**已发生的事实（事件名 / 输出字节），不伪造
   任何协议应答。
2. **进程隔离**：场景 = 独立测试二进制；`AppContext` / 端口注册表 / inventory 注册都
   是进程级事实，场景间无法重装。
3. **能力 crate 单一份**：依赖经 sibling `../wasmnest-lib/<crate>`，与平台仓宿主指到
   同一物理路径；resolver 解析失败即 panic，绝不返回可能无效的路径。
4. **装配顺序与 GUI bootstrap 一致**：端口注册表先装、activate 最后（早一步会装上
   占位空总线）。`tests/common/desktop_ctx.rs` 与 `desktop-harness/src/lib.rs` 同源
   同构，改装配顺序必须同步三处（含平台仓 GUI bootstrap）。

## 边界（本仓不测什么）

- **无头环境的结构性限制**：headless 拿不到 `tauri::AppHandle`（弹窗授权载体），桌面
  网络授权一律 fail-closed。单进程 rig 还有第二个限制：`inventory` 是进程级注册，
  双端对 host-http / websocket 等域各有一份实现，同进程必然冲突——判据必须落在移动
  插件宿主域实现上的场景因此 `#[ignore]`（`#[ignore]` 注释写明根因）。两进程形态解决
  域实现竞争，但不解决弹窗：需要 `AppHandle` 的正向路径仍不可测。
- **QR 正向确认与生物识别的设备侧**：桌面扫码确认、移动端 Android Keystore 私钥都在
  无头进程外；本仓锁端点存在与失败显性（`pairing_auth_flow` C-006..C-008），生物认证
  桌面侧闭环（bind → challenge → verify → 签发）由 `biometric_auth_flow` 以测侧自控
  密钥钉住——签名验证真源（WASM 内 p256）是真实实现。
- **`/api/sessions/{id}/history` 端点**：在册但当前无消费方（移动前端只调
  resize/input/list，桌面前端走命令面），暂不补测；有消费方接入时同批补契约。
- **双端 UI E2E**：桌面脚本点击 + USB 真机（adb 反向端口 + WebView CDP 触摸/断言）
  的端到端套件住应用仓 `wasmnest-apps/e2e/dual/`，不在本仓加设备依赖。
- **Android SAF 真机冒烟**：持久化 URI 权限重启后仍可读由系统承载；注册表条目落盘
  已由 registry 单测覆盖。
- **机制细节的第一真源是各测试头注释**：契约表逐条标明来源（插件 handler / ADR /
  issue）；锁纪律（不得删锁 / 缩 glob / 恒真断言）见容器根 [AGENTS.md](../AGENTS.md)。

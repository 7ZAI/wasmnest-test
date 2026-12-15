# 2026-11-28 宿主容量测试报告（真实 GUI 阶梯 · 前端 + 后端整体口径）

> 无头容量报告（[2026-11-28-host-capacity-report.md](2026-11-28-host-capacity-report.md)）
> 的续篇：那篇测宿主 wasm 实例容量（合成夹具、无前端渲染）；本篇在**真实桌面
> 环境**里装 N 个真实应用副本（真实 wasm + 真实前端整包），打开真实 GUI，回答
> 「**前端 + 后端整体，多少个应用会卡顿**」。驱动链与判据语义承接
> [ADR 0004](../docs/adr/0004-smoothness-and-async-probes.md)。

## 摘要

- **执行范围**：`node scripts/e2e-scale.mjs`（应用仓）——7 个 tier {1, 4, 8, 16, 32, 64, 128}，
  每 tier 一次完整宿主生命周期（boot → 副本真激活常驻 → 真实 GUI 测量 → JSON 证据），全部绿
- **容量结论**：**128 个副本常驻仍未触拐点**——主屏 fps 恒 56–59（vsync 限）、帧间隔
  p95 恒 17 ms、>100ms 长帧占比 ≤ 0.36%（门限 5%）、最差帧 ≤ 108 ms
- **边际成本（回归）**：wasm 内存 = **1.0611 MiB/副本 + 2.22 MiB 基座**（7 点拟合
  R²=1.00000）；网格 DOM 节点 = **6.00 节点/副本 + 14**（R²=1.00000）；monitor 冷开
  缓涨 ≈ **2.2–2.5 ms/副本**（拟合 R²≈0.77，低档噪声主导，非严格单调）
- **判据校准**：预案的「交互 p95 > 250ms」判据无区分度（冷开耗时从 tier1 起就 > 250ms，
  被激活 + 挂载 + 首轮 IPC 主导，不是卡顿信号）——校准为「相对基线的拟合增量」
- **限制**：副本空闲无调用负载（测常驻成本，不测业务负载叠加）；单显示器 1248×864；
  debug 宿主；结论不外推为「任意第三方插件 + 任意满载组合」

## 环境与执行

| 项 | 值 |
| --- | --- |
| 机器 | AMD Ryzen 7 5800H ×16 / 13 GiB RAM（与无头报告同机） |
| 系统 | Linux Deepin 25，6.18.56-amd64-desktop-rolling |
| 宿主 | `wasmnest-desktop` debug 二进制 332MB（11-28 15:00）+ 平台 vite dev server（1420） |
| WebView | wry 0.57（WebKitGTK 605.1.15），窗口 1248×864 @ dpr 1.25 |
| 仓库 | `wasmnest@58d4ec7f` / `wasmnest-apps@c3006c86`（e2e-scale 套件为本次新增，未提交） |
| 命令 | `node scripts/e2e-scale.mjs`（应用仓根；默认阶梯） |
| 证据 | `wasmnest-apps/e2e/artifacts/scale/tier-{1,4,8,16,32,64,128}.json` |

## 方法

- **副本形态**：原型 = 平台随包 `com.wasmnest.monitor` 产物（真实 wasm 606KB + 前端整包
  259KB + icon）。每副本只改写 `plugin.json`：`id=com.wasmnest.scale.<NN>`、`name=Scale <NN>`，
  删 `contributes`（commands 全局唯一，不改名会被注册表 fail-closed 拒，ADR 0003）、删
  `permissions`（副本不被调用，免授权弹窗）、删 `type`（缺省 L3 → 进**应用网格**，卡列表
  成本所在）、删 `update`；wasm / index.js / icon / wasmHash 原样（同一 wasm → hash 天然匹配）。
- **激活口径**：spec 经裸 IPC 通道（`window.__TAURI_INTERNALS__.invoke`，壳层 npm 包同底层）
  走宿主真实命令面 `plugin_preauthorize` → `plugin_activate` 逐副本**真激活**（与卡片点击
  同一命令面；不逐卡点击 = 不把 N 个前端面挂进保活，测的是「应用常驻」不是「全部打开过」）。
  副本 source = Wasm（随包信任域）免审批门。激活完 reload 页面（loader 会话一次性签发的
  再武装，见「机制记录」），壳层重启后走全量投影。
- **有效性锚点**（每 tier 断言，破一条即 fail-visible）：N 个副本卡全部出现在主屏应用网格
  （按 `Scale NN` 逐一点名）；探针 monitor 打开后 `data-state=running`；内存合计有文案。
- **测量面**：主屏 `requestAnimationFrame` 采样 10s（fps / 帧间隔 p95 / >100ms 长帧占比 /
  最差帧）；主屏应用卡数 + 网格 DOM 节点数；真实点击打开 monitor（服务管理页 → 服务卡 →
  `/monitor`）→ 面板就绪耗时 + KPI / 全插件内存合计读数（真实 IPC 链）。
- **每 tier 一次 wdio**（宿主单实例）；tier 串行；证据按 `tier-<N>.json` 落盘。

## 阶梯结果

| N（副本） | fps | 帧 p95 (ms) | 长帧占比 | 最差帧 (ms) | 主屏卡数¹ | 网格 DOM 节点 | monitor 冷开 (ms) | wasm 内存合计² | 平台配额² |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 56.1 | 17 | 0.18% | 101 | 3 | 20 | 866 | 3.25 MiB | 256 MiB |
| 4 | 55.9 | 17 | 0 | 88 | 6 | 38 | 772 | 6.44 MiB | 448 MiB |
| 8 | 56.8 | 17 | 0 | 96 | 10 | 62 | 792 | 10.7 MiB | 704 MiB |
| 16 | 57.1 | 17 | 0.18% | 101 | 18 | 110 | 978 | 19.2 MiB | 1.19 GiB |
| 32 | 56.3 | 17 | 0.36% | 108 | 34 | 206 | 923 | 36.2 MiB | 2.19 GiB |
| 64 | 56.8 | 17 | 0 | 90 | 66 | 398 | 1035 | 70.2 MiB | 4.19 GiB |
| 128 | 59.4 | 17 | 0 | 89 | 130 | 782 | 1128 | 138 MiB | 8.19 GiB |

¹ 应用网格 = N 副本 + 2 个随包内置业务应用（BedCode / File Transfer，宿主 resources 与
`WASMNEST_PLUGINS_DIR` 是**叠加**关系，loader.rs：内置插件来自 resources 目录，与本扫描
路径无关）；探针 monitor 是 internal-business，不进应用网格。
² 取自探针 monitor 面板 DOM（真实 IPC 链；文本为 `wasm 内存合计<X><X> / <配额><占比>` 拼接形态，此处摘数值）。
KPI 插件行（tier128 原文）：`131wasm129 / 131 运行中`。

## 结论与判据校准

1. **阶梯内无卡顿拐点**。预案判据（长帧占比 > 5% 或交互 p95 > 250ms）下，长帧判据全档
   通过（最差 0.36% = 单次 1/550 帧，抖动量级）；交互 p95 判据**无区分度**：monitor 冷开
   耗时从 tier1（866ms）起就 > 250ms——它被「激活 + 壳路由 + 前端面挂载 + 首轮指标 IPC」
   的固定成本主导，不是随规模劣化的卡顿信号。校准后的规模敏感信号是**拟合增量**：
   openMs 对 N 回归 ≈ +2.2–2.5 ms/副本（R²≈0.77，866→772 先降说明低档噪声与固定成本
   主导，非严格单调）；fps / 帧 p95 / 最差帧全档持平，128 副本下主屏渲染管线没有可测
   劣化。
2. **后端边际成本线性且小**：wasm 内存 = 1.0611 MiB/副本 + 2.22 MiB 基座（7 点拟合
   R²=1.00000；空闲实例，不含宿主 Rust 侧管理结构与前端 DOM）。配额随装机数自适应放大
   （256 MiB → 8.19 GiB），始终 ≥ 60× 实际用量。
3. **前端卡列表成本线性且小**：网格 DOM 节点 = 6.00 节点/副本 + 14（R²=1.00000），
   128 卡 = 782 节点，远低于渲染压力区；无虚拟化的 `v-for` 在该量级不构成瓶颈。
4. **与无头报告互证**：无头口径（合成夹具）256 常驻未触底、并发 p95 3.3ms；本口径
   （真实应用 + 真实 UI）128 常驻未触拐点。两口径一致指向：本机宿主的卡顿拐点在
   常驻实例数维度的位置 ≥ 128，进一步上探可用 `--tiers 256,512`（本篇未跑，见下）。

## 机制记录（本次踩坑，均已在套件内修正并注释）

| 坑 | 事实 | 修正 |
| --- | --- | --- |
| `browser.tauri.execute` 不可用 | 宿主 `withGlobalTauri: false`，tauri-service 的注入拿不到核心通道 | 走 `window.__TAURI_INTERNALS__.invoke`（Tauri v2 恒注入，壳层 npm 包同底层） |
| 壳层凭证链全断 | `plugin_frontend_loader_session` **每页加载一次性签发**（wasm-core `frontend_channel.rs#issue_loader_session` 重复取用即拒）；裸激活消费后壳层 `ensureHostCredential` 恒失败 → 点卡不路由 + `host.internal` toast | 凭证整页只取一次传给各激活分块；激活完 `location.reload()`（`on_page_load` 钩子重置会话，宿主侧激活状态不随页面卸载） |
| 卡数锚点假红 | `WASMNEST_PLUGINS_DIR` 对内置应用是**叠加**不是替换，应用网格 = N 副本 + 内置业务应用 | 锚点改「N 副本逐一点名在场」，总数照实入证据 |
| 服务入口不在主屏 | 壳层 2026-11-20 收敛：服务入口住「服务管理」系统页（`/sys/services`），主屏系统宫格只剩 4 张系统页卡 | monitor / auth-center / net-config 三 spec 迁到 `openServiceApp`（路由直达 + 真实点击 `sys-services-card-<pluginId>`）；monitor 12/12、auth-center 6/6、net-config 7/7 全绿复验 |

坑 1–3 已写入应用仓 `docs/E2E.md` §4（规模阶梯）/ §5（服务入口语义）/ §8（排障表）。

## 证据文件

- 每 tier：`wasmnest-apps/e2e/artifacts/scale/tier-<N>.json`（activation / raf / cards /
  monitor / env / error 七段，`error: null` = 全段采完）
- 阶梯日志：`/tmp/scale-full-ladder.log`（本机临时，关键数字已抄入上表）
- 套件源码：应用仓 `scripts/e2e-scale.mjs`（runner）+ `e2e/specs/scale.spec.ts`（探针）
  + `e2e/harness/shell.ts#openServiceApp`（服务页导航）

## 没跑项 / 边界

- **更高阶梯（256 / 512）**：无头口径已证 256 实例可活，GUI 口径上探是纯加时长的事，
  未跑；需要时 `node scripts/e2e-scale.mjs --tiers 256,512` 即可。
- **副本调用负载**：副本空闲常驻（不挂前端面、不被调用）。「N 个应用同时满载 + UI」的
  叠加口径需要应用侧真实工作负载，不在本次范围；无头侧的 S5 持续负载（14.8 万 cmd/s）
  已单独覆盖后端吞吐维度。
- **Keepalive 全开口径**：若逐卡打开（N 个前端面全部挂进保活），前端成本会显著高于本
  口径——那是另一个问题（「全部打开过」而非「装着」），未测。
- 单机单显示器；窗口尺寸 / dpr 已入证据 JSON 的 `env` 段。

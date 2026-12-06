# 性能基准工程（perf-tests）

对 WasmNest 平台桥接、宿主规模边界与随包真实应用做**可重复的 release 性能测量**。与
`cross-end-tests/` 平级、独立 Cargo workspace：正确性测试与性能测量分开构建，
避免 debug 构建、测试夹具或不同 profile 污染数字。

```text
perf-harness
├─ bridge 模块   宿主 ↔ wasm 插件的桥接原语（迁移自平台仓 wasm_bridge_bench）
├─ boundary 模块 宿主规模（N 个应用同时常驻、加压到容量边界、持续负载流畅度）与宿主 → 前端注册表投影边界
├─ apps 模块     四个随包业务应用的真实命令链路（ai-chatbox / agent-hub / BedCode / file-transfer）
├─ wasm_async 模块 wasmtime 异步机制探针（调用形态 / 并发语义 / 抢占，见 docs/wasmtime-async.md）
└─ worker 模块   worker 调度器数据面与吞吐（submit 受理、输入/输出尺寸扫描、单/双插件并发、持续负载）
```

## 前置条件

| 依赖 | 说明 |
| --- | --- |
| 四仓 sibling 布局 | 平台仓、能力仓、应用仓与本仓同级；路径 resolver fail-visible，可用 `WASMNEST_PLATFORM_ROOT` / `WASMNEST_LIB_ROOT` / `WASMNEST_APPS_ROOT` 覆盖 |
| 应用产物 | 先构建平台仓桌面端随包应用（`wasmnest-desktop` 的 `pnpm run plugins:build`），产物在 `resources/plugins/desktop/<plugin-id>/` |
| Rust stable | apps 模块会把 `HOME` 指到临时沙箱；bridge / boundary 的夹具编译显式使用原始 `HOME`（`nightly-2026-09-16` 工具链由夹具构建脚本固定） |
| Linux（推荐） | 常驻/峰值 RSS 经 `/proc/self/status` 读取；其他平台峰值退回当前值 |

## 运行

```bash
cd perf-tests

# 冒烟（秒级）：A1 / D2 / S1 / F1 / H1 / I1 / J1 / K1 / L1 / R1
cargo run --release --bin perf-harness

# 全量矩阵
cargo run --release --bin perf-harness -- --full

# 只看某个模块 / 分组 / 场景
cargo run --release --bin perf-harness -- --module apps --full
cargo run --release --bin perf-harness -- --module boundary --full
cargo run --release --bin perf-harness -- --module bridge --group E
cargo run --release --bin perf-harness -- --module worker --full
cargo run --release --bin perf-harness -- --module worker --group W2
cargo run --release --bin perf-harness -- --group K --iters 10
cargo run --release --bin perf-harness -- --module async --full

# 只量「最多同时跑多少个」（加压到边界，可调上限 / RSS 门限）
cargo run --release --bin perf-harness -- --group S4 --max-apps 512 --rss-ceiling-mib 2048

# 列出稳定场景 id
cargo run --release --bin perf-harness -- --list

# JSON 报告（默认 target/perf/results/perf-<unix>.json）与跨次对比
cargo run --release --bin perf-harness -- --full --json baseline.json
cargo run --release --bin perf-harness -- --full --compare baseline.json
```

参数：

| 参数 | 含义 |
| --- | --- |
| `--module bridge\|boundary\|apps\|async\|worker\|all` | 模块选择（默认 all；services / crossend 为第二批） |
| `--full` | 全量场景；默认只跑冒烟子集 |
| `--group <G>` | 单字母分组或 id 子串过滤；**精确点名**（如 `--group S4`）时冒烟模式也会跑该非冒烟场景 |
| `--max-apps <N>` | S4 加压探针的上限（默认 256；达到即记「未触底」） |
| `--rss-ceiling-mib <M>` | S4 判定「这一档不可用」的整进程 RSS 上限（默认 4096） |
| `--iters <N>` | 每测点重复次数（默认 full=5、冒烟=1，取中位数） |
| `--json [path]` | 报告落盘路径（无路径时用默认路径） |
| `--compare <path>` | 与历史 JSON 按测点 id 对比（只观察，不参与门禁） |
| `--list` | 打印场景 id / 分组 / 标题后退出 |
| `--allow-debug` | 允许 debug 构建（只用于开发 harness 本身） |

debug 构建默认被拒绝：性能数字只对 release 有意义。

## 场景

### bridge（迁移自平台仓 `wasm_bridge_bench`）

| 组 | 覆盖 |
| --- | --- |
| A | 命令通道空载 / 载荷尺寸扫描 / guest CPU 下界 |
| B | host-log、storage、crypto、config、fs 等原语往返 |
| C | 总线事件发布 / 订阅投递 |
| D | 插件互调（同实例 / 跨实例、同步与异步） |
| E | 大载荷流式（分块读写） |
| F | 异步形态（process.run / 定时器） |
| G | 并发与调度（实例锁、慢调用阻塞） |
| M | wasm-core 调用矩阵：载荷尺寸 × 并发、属主队列饱和、异步进程并发、mutex vs event-loop |

### M · wasm-core 调用矩阵（full）

| 场景 | 覆盖 | 判定 |
| --- | --- | --- |
| M1 | 单 Store 串行载荷矩阵：`echo` 0 / 1 KiB / 64 KiB / 1 MiB × 1 / 8 / 64 并发；`storage` 1 KiB / 64 KiB / 1 MiB × 1 / 8 并发 | 回显/读回全对；1 MiB × 64 echo 单次 < 20 ms；1 MiB × 8 KV 单次 < 100 ms |
| M2 | event-loop 属主队列饱和：慢调用占住属主后投递 `64 + 16` 条 nop | 前 64 条入队，后 16 条 `queue is full`；只允许队列满错误 |
| M3 | 异步进程并发：1 / 4 / 8 路 `process.run` 提交，轮询到全部 `processDone` | 提交 0 失败；提交中位数 < 50 ms；全部完成 < 10 s |
| M4 | mutex vs event-loop 同负载：2 / 4 路 1 MiB KV | 两种模型均完成；event-loop / mutex < 10×（记录实际比值） |

M 组只在 `--full` 下运行。M2 的容量 64 来自 `owner.rs::OWNER_QUEUE_CAP`（经测试转发面读取），
不是拍脑袋常量；M4 的两种模型通过“停用 → 重新加载实例 → 按模型装表 → 激活”切换，
保证调用模型仍是实例级快照。

### boundary（宿主规模 / 前端注册表投影）

| 组 | 场景 | 覆盖 |
| --- | --- | --- |
| S | S1 | 同一 wasm 组件摆成 N 个属主，逐个真激活（4 / 8 / 16 / 32）：每档激活总耗时、平均单应用耗时、常驻 RSS、逐实例命令；32 是容量探针，16 是交付门禁支撑数 |
| S | S2 | N 个已激活实例并发命令扇出（N 条同时下发，看总耗时 / 单命令长尾 / 失败数） |
| S | S3 | N 个实例顺序停用：总耗时、停用后 RSS、回收量、是否仍有 activated 实例 |
| S | S4 | **加压探针**：4 起翻倍加压到某一档不可用（装配 / 激活失败、RSS 超上限、单命令延迟超响应上限、并发回执 p95 超流畅上限），再二分收敛到相邻整数；输出最大可用数、首个不可用档与边界归因 |
| S | S5 | **持续负载流畅度**：16 个应用常驻、连续 2 s 波次连发命令（`--iters` = 窗口数）：吞吐、单命令长尾、最差波次（卡顿红线）、负载期间 RSS 漂移 |
| F | F1 | `plugin_list_loaded` 的同源清单（`list_plugins`）在 4 / 16 / 64 / 256 个插件下的取数耗时与 JSON 体积（Tauri IPC 前的数据面） |

S1/S2/S3/S4/S5 的 N 个实例使用 bench 夹具（同一组件多属主），F1 使用 frontend 形态清单
（无 wasm 实例）；两者都走生产同形装配，把「运行时实例」与「清单体积」两个
变量隔开。真实前端渲染 / 多任务预览不在无头进程里测，见「边界」。

S1 是固定档曲线（4/8/16/32，回答「支撑数够不够」）；S4 回答「最多能到多少」：
每档在**独立子进程**（`--capacity-probe <N>`）里从零装配 N 个实例、全量激活、
逐实例 `bench.ping`、再全量并发 ping 一轮，然后把 RSS / 激活耗时 / 回执写成标记行
回给父进程。子进程不是洁癖：`init_message_bus` 把 `Arc<PluginHost>` 装进
message bus 的 dispatcher，host ↔ bus 成环，进程内停用后的实例不会释放，连续
装配多档会让 RSS 逐档叠加、容量判定偏小（见 `docs/adr/0003-capacity-probe-to-the-boundary.md`）。
判定顺序为 装配 → 激活 → 回执 → RSS → 单命令中位数 → 并发回执 p95，首个不可用档
的实测原因就是边界归因（`assemble-failed` / `activation-failed` / `ping-failed` /
`rss-ceiling` / `latency` / `fanout-latency` / `probe-crashed`）；到上限仍全绿则记
`probe-limit`。并发回执 p95 是「流畅」的判定面：空载串行 ping 只证明命令面活着，
N 路同时下发时的长尾才是卡顿的用户语义。二分依赖「档位越大越差」（RSS 与激活
成本单调），每档实测都进报告，不只留结论。S5 与 S4 互补：S4 的并发回执是瞬时
口径，S5 把负载连续压住看时间维度（吞吐塌陷 / 长尾 / 最差波次 / RSS 漂移）。

### apps（真实随包应用）

| 组 | 场景 | 覆盖 |
| --- | --- | --- |
| H | H1 | 四应用冷激活（含组件实例化） |
| I | I1–I6 | ai-chatbox：JSONL 消息读改写（1 KiB / 64 KiB）、消息读取、会话索引、会话更新与删除 |
| J | J1–J4 | agent-hub：供应商预设更新、状态读取、技能读取、用量统计 |
| K | K1–K6 | BedCode：会话配置 upsert/list、预设任务创建/删除、任务历史列表与统计、agent 能力清单 |
| L | L1–L5 | file-transfer：设置、设备快照写读（64 / 512 条）、任务与历史列表 |
| R | R1 | 四应用常驻后的当前 RSS / 峰值 RSS（最后执行，必须最后）；逐应用激活增量 `R1.rss-delta.<app>` 与按可用内存估算的真实应用容量 `R1.real-app-estimate`（估算，非实测上限） |

冒烟子集：`A1 D2 S1 F1 H1 I1 J1 K1 L1 R1 W1 W4`（S2/S3/S4/S5、M、X 与 W2/W3/W5/W6/W7 只在 `--full` 下跑；
S4 / S5 / X / W 场景也可用 `--group S4` 式精确点名单跑）。

### worker（worker 调度器）

被测物是 wasm-core 的真实 worker 调度链路：主插件夹具调 `host-worker.submit(worker, input)`，
worker 在独立线程 + 独立 Store 中执行，终态经 `events-worker.on-worker-event` 回到主插件。
夹具复用 wasm-core 自持的 `worker-main` / `worker-guest`（wasm32-wasip2），只改清单 id 摆成
两个插件属主（单插件并发上限 4、全局上限 8，双属主才能压满全局位）。与 `wasm_async`
（绕过 PluginHost 的引擎原语）互补：W 组量的是生产 worker 链路的调度、拷贝与投递成本。

| 场景 | 覆盖 | 判定 |
| --- | --- | --- |
| W1 | `worker.submit` 受理往返（连续提交，返回 jobId 即受理） | 中位数 < 5 ms |
| W2 | **输入数据面**尺寸扫描 0 / 1 KiB / 16 KiB / 64 KiB / 256 KiB / ~1 MiB：端到端、`run` 本体、ns/B、调度+投递开销 | 空载 < 100 ms；1 MiB < 500 ms |
| W3 | **输出数据面**尺寸扫描（`big-output`）：端到端、`run` 本体、ns/B、调度+投递开销 | 1 MiB < 500 ms |
| W4 | 空载 job 端到端 / `run` 本体 / 提交受理（冒烟主链） | 端到端 < 100 ms |
| W5 | 单插件 1 / 2 / 4 并发批吞吐（每档 32 job） | 4 并发 > 20 jobs/s |
| W6 | 双插件各 4 并发（全局 8）：饱和吞吐与 `snapshot.running` 峰值 | 峰值 ≥ 8；吞吐 > 20 jobs/s |
| W7 | 单插件 4 并发持续 2 s 波次（`--iters` = 窗口数）：吞吐 / 最差波次 | 失败 = 0；吞吐 > 20 jobs/s |

口径：`e2e` = submit → 主插件收到终态事件（含排队、实例化、执行、投递与事件轮询粒度）；
`run` = 调度器 `duration_us_total` 增量（仅 `run` 本体，不含编译 / 实例化 / 投递）。

### wasm_async（wasmtime 异步机制探针，full）

绕过 `PluginHost`，直接在 wasmtime 48 引擎原语上实证异步语义；机制解读见
[`docs/wasmtime-async.md`](docs/wasmtime-async.md)。WAT 内联夹具，无编译产物。

| 场景 | 覆盖 | 判定 |
| --- | --- | --- |
| X1 | 同一 core 模块 `call`（sync）vs `call_async` 往返对照 | async / sync 开销比 < 10× |
| X2 | N 个 Store 各自 tokio 任务并发 `call_async`（CPU spin），1/2/4/8 扩展曲线 | 8 Store 加速比 ≥ 2×（真并行） |
| X3 | 16 个 Store 并发调用 async 宿主导入（sleep 150 ms） | 等效并发度 ≥ 4×（挂起生效则 ≈ 16） |
| X4 | 纯 CPU guest 无让出点：epoch 协作时间片（4 任务交错）+ fuel 硬顶快速 trap | 完成时间差 < 单次耗时；trap < 100 ms |
| X5 | 组件并发 API：同实例 8 个 async-lifted guest 任务经 `call_concurrent` + `run_concurrent` 事件循环交错（各 sleep 100 ms） | 总耗时 < 理论串行一半 |

X 组与 M 组互补：M 组量「生产命令面」的调用模型开销，X 组量「异步机制本身」
的语义与成本（挂起 / 并发 / 抢占）。X5 是「同实例能否异步同时调用」的直接
回答：`call` / `call_async` 因独占 `&mut Store` 天然串行，CM Async ABI 的
guest 任务事件循环才是同实例并发的路径。

## 数量级门禁

门禁只挡「慢了/胖了一个数量级」，不是精确回归线：机器差异不该让基准变红，
但链路退化必须立刻可见。当前门限：

| 测点 | 门限 |
| --- | --- |
| S1 同时常驻（full 的 16 档） | 16 个全部 activated；总激活 < 60 s；RSS < 4 GiB；单命令中位数 < 10 ms |
| S1 同时常驻（32 档） | 只记录容量探针，不设门禁（能跑到多少记多少） |
| S2 并发扇出 | 总耗时 < 1 s；单命令中位数 < 50 ms；失败数 = 0 |
| S3 停用回收 | 停用总耗时 < 60 s；停用后 activated 实例 = 0 |
| S4 最大同时常驻（full） | 最大可用数 ≥ 16；RSS / 空载延迟 / 并发回执 p95 上限默认 4 GiB / 10 ms / 50 ms（`--rss-ceiling-mib` 可调）；上限本身不设门禁 |
| S5 持续负载 | 失败 = 0；吞吐 > 50 cmd/s；单命令 p95 < 50 ms；最差波次 < 1 s；RSS 漂移 < 512 MiB |
| F1 注册表投影（256 档） | 取数 < 100 ms；JSON < 4 MiB |
| X1 call_async / sync 开销比 | < 10× |
| X2 跨 Store 并行加速比 | ≥ 2×（真并行） |
| X3 异步导入挂起等效并发度 | ≥ 4×（16 路 sleep 不串行） |
| X4 epoch 交错完成时间差 / fuel trap | < 单次 spin 耗时 / < 100 ms |
| X5 同实例并发总耗时 | < 理论串行一半 |
| M1 1 MiB echo × 64 并发 | 单次中位数 < 20 ms |
| M1 1 MiB KV × 8 并发 | 单次中位数 < 100 ms |
| M2 队列饱和 | 入队 ≤ 64；拒绝 ≥ 16；非队列满错误 = 0 |
| M3 异步进程 1/4/8 路 | 提交失败 = 0；提交中位数 < 50 ms；全部完成 < 10 s |
| M4 调用模型对照 | 2/4 路总耗时 < 1 s；event-loop / mutex < 10× |
| H1 单应用激活 | < 30 s |
| I1 save-message 1 KiB | < 50 ms |
| I2 save-message 64 KiB | < 200 ms |
| I3 get-messages（64 KiB 行） | < 200 ms |
| I4 list-conversations / I5 save-conversation | < 100 ms / < 50 ms |
| I6 delete-conversation | < 100 ms |
| J1 save-preset / J3 read-skill | < 100 ms |
| J2 get-providers-state / J4 get-usage-stats | < 1 s / < 5 s |
| K1 config upsert / K6 supported-agents | < 100 ms |
| K2 config list / K4 history-list / K5 history-stats | < 500 ms |
| K3 preset-create / preset-delete | < 200 ms |
| L1 get-settings / L3 get-device-snapshot / L4 list-tasks / L5 list-history | < 100 ms |
| L2 save-device-snapshot 64 条 / L2b 512 条 | < 100 ms / < 500 ms |
| W1 worker.submit 受理 | < 5 ms |
| W2 输入数据面（0 B / 1 MiB） | < 100 ms / < 500 ms |
| W3 输出数据面（1 MiB） | < 500 ms |
| W4 空载 job 端到端 | < 100 ms |
| W5 单插件 4 并发吞吐 | > 20 jobs/s |
| W6 双插件全局并发 | 并行峰值 ≥ 8；吞吐 > 20 jobs/s |
| W7 持续吞吐 | 失败 = 0；吞吐 > 20 jobs/s |
| R1 四应用常驻 RSS | < 4 GiB |

bridge 各组的门限沿用迁移前口径，见 `src/modules/bridge.rs` 各场景的
`rep.budget(...)` 调用。

## 环境隔离与无头语义

- 每次运行在临时目录建内核库、插件私有库、用户插件目录；应用产物复制后再扫描，
  平台仓 `resources/` 只读。boundary 的 N 个夹具属主 / N 个 frontend 形态清单同样
  落临时目录，退出清理；S4 的每档在子进程里自建 / 自清自己的临时目录。
- apps 模块把进程 `HOME` 指向临时沙箱（应用数据根 = `$HOME/.wasmnest/<app>`），
  退出恢复；bridge 的夹具编译子进程显式使用原始 `HOME`。
- R1 读的是**整进程** RSS：`--module all` 会把 bridge / boundary 模块的运行时
  驻留算进来（boundary 退出会清理环境，但分配器未必立刻归还；S4 加压档位更高，
  残留更明显）；单看四应用口径请跑 `--module apps`。
- 无 `AppHandle`：弹窗授权不可用。需要文件目录的应用按生产同款的
  `fs_granted_paths` 预授权，第一方免弹窗目录清单按生产装配注入；依赖弹窗或
  对端推送（如 file-transfer `set-settings`）的命令不在测量范围。
- 激活失败不中断整份报告：失败进 `failures`，退出码非零；依赖该应用的场景记为失败。

## 新增场景

1. 在对应模块的 `all()` 里登记 id / 分组 / 标题 / 是否冒烟；
2. 写一个 `async fn`，用 `call_timed` 采样、`rep.record` 落测点、`rep.budget` 加门禁；
3. 断言回执的关键字段（`success` / `saved` / 数组长度等），不做「有返回即通过」的表面测试；
4. 需要前置数据的场景先做一次不计时的 setup，测点只覆盖目标路径；
5. 破坏性场景每轮自行复位，避免污染后续测点。

## 报告

- 表格：按组输出中位数、p95、min/max；门禁单独打印 PASS/FAIL；
- JSON：含环境快照（机器、rustc、wasmtime 锁定版本、四仓 HEAD 与脏标记）、
  全部样本、门禁与失败项；
- `--compare`：按测点 id 对齐打印变化百分比，跨机器不可比，同机前后对比才有意义；
- 归档报告：落 `reports/`，文件名日期前缀（如
  [`reports/2026-10-21-full-performance-report.md`](reports/2026-10-21-full-performance-report.md)，
  已包含 M 调用矩阵与桌面应用性能评价；
  [`reports/2026-11-28-host-capacity-report.md`](reports/2026-11-28-host-capacity-report.md)
  专答「最多同时常驻多少个且流畅」（S4/S5 + X 组机制佐证）；
  [`reports/2026-11-28-host-capacity-gui-report.md`](reports/2026-11-28-host-capacity-gui-report.md)
  是真实 GUI 阶梯口径（N 副本常驻 + 真实前端，runner 住应用仓 `scripts/e2e-scale.mjs`）；
  [`reports/2026-11-28-frontend-loop-latency-report.md`](reports/2026-11-28-frontend-loop-latency-report.md)
  专答「前端点击 → wasm 命令 → 返回 → 渲染完成」全环时延 × 参数体积
  （仪器 = 应用仓 `apps/latency-bench`，GUI E2E 驱动）；
  [`reports/2026-12-06-worker-performance-report.md`](reports/2026-12-06-worker-performance-report.md)
  专答 worker 数据面（输入/输出 0 B~1 MiB）与宿主吞吐（单插件 4 / 全局 8 并发、持续负载）。

## 边界

- **应用数没有硬编码上限**：宿主编排层不设 `max_apps` 常量；S1 的 16 是交付
  支撑下限（当前随包 4 个应用的 4 倍余量），32 是固定档探针。真实上限由
  RSS / 调度决定，由 S4 加压到边界给出（默认到 256，`--max-apps` 可调高）；
  S4 的数字是本机本次实测值，跨机器不可直接比较，上限本身不设门禁——只有
  「低于 16」才是回归。
- **S1/S4 是合成夹具，不是真实应用内存**：同一 bench 组件多属主只保留桥接
  原语，单实例增量远小于真实业务应用（S4 的 `S4.rss-per-app` 是该夹具的边际
  内存）。真实应用口径看 `R1`：`R1.rss-delta.<app>` 是顺序激活的整进程增量，
  `R1.real-app-estimate` = 可用内存 / 单应用增量中位数，是**估算**（首个应用
  含 wasmtime 首次初始化，会高估）。要让真实应用也跑到容量边界，需要给复制
  属主做命令 / api / 数据目录的命名空间隔离（当前清单里 `contributes.commands`
  与 `api` 全局唯一，直接复制会被注册表 fail-closed 拒绝），属后续扩展，不用
  合成数字冒充。
- **前端显示边界在平台仓**：`perf-tests` 无 WebView，`plugin_list_loaded` 的
  数据面由 F1 覆盖；多任务面板同时挂 N 张应用卡 / N 份 `mountPreview`、3 s
  超时回退与全量卸载，由平台仓 vitest
  `src/__tests__/shell/appPreviewScale.test.ts`（32 个预览）与
  `useShellApps.test.ts`（256 条清单投影）锁定。真实 WebView 的帧率 / 内存
  仍需 GUI e2e，不在本仓的无头 release 数字里。
- **worker 是宿主侧机制**：W 组不经过前端；「app ↔ worker」的数据面指**主插件 ↔
  宿主 ↔ worker**（WIT string JSON，输入 / 输出各 1 MiB 上限）。真实前端拿到
  worker 结果还要再走主插件的总线 / 事件通道，那一段由 bridge C/D 组覆盖。
  双属主是压满全局并发位的必要条件，不能用一个属主冒充全局吞吐。
- 第二批：`services`（宿主服务面）与 `crossend`（跨端互连性能）。
- 移动端应用产物、file-transfer 原生核（rust/core）单测性能暂未纳入。
- 平台仓的夹具、打包脚本（`bench:zip`）与 e2e 用例仍在平台仓；本工程只接管宿主侧驱动。

# worker 性能测试报告

- 日期：2026-12-06
- 工程：`perf-tests`（release 构建）
- 模块：`worker`（W 组）
- 被测系统：wasm-core worker 调度器（`WorkerScheduler`）

## 0. 执行摘要

本报告回答两个问题：

1. **worker 与 app（主插件）之间的数据传输性能如何**——分别测输入方向（app → worker）
   与输出方向（worker → app），扫描 0 B ~ 1 MiB；
2. **宿主运行 worker 的吞吐量如何**——测提交受理、单插件 1/2/4 并发、双插件全局 8 并发、
   4 并发持续负载。

主要结论（本机 release 实测）：

| 结论 | 数据 |
| --- | --- |
| 每次 job 的固定成本约 **1.2 ms**，其中 worker `run` 本体仅 **30–50 µs** | 空载 e2e 1.20 ms / run 32 µs |
| 1 MiB 输入端到端 **14.40 ms**（约 69 MiB/s，13.7 ns/B） | 输入三跳（命令面 JSON → submit WIT → worker 线性内存） |
| 1 MiB 输出端到端 **10.96 ms**（约 91 MiB/s，10.5 ns/B） | 输出经终态事件回传，比输入侧便宜 |
| 单插件 4 并发吞吐 **7 671 jobs/s**，相对 1 并发 **2.04×** | 1 / 2 / 4 并发 = 3 766 / 5 873 / 7 671 jobs/s |
| 双插件全局 8 并发位可压满（`running` 峰值 **8/8**） | spin 10 ms 饱和吞吐 653 jobs/s（理论上限 800 的 81.6%） |
| 4 并发持续负载稳定，10 s 完成 **66 060 job**，0 失败 | 6 431 jobs/s（窗口 6 289–6 981），最差波次 33.8 ms |
| 10 项数量级门禁全部 **PASS** | 见 §7 |

**一句话**：worker 数据面在大载荷下接近内存拷贝量级，但每个 job 有约 1.2 ms 的
「新建 Store + 实例化 + 终态投递」固定成本；宿主吞吐的主要限制是这些串行段，
而不是 worker 内的计算本身。

## 1. 测试目标与范围

### 1.1 目标

- 量化 worker 与主插件之间 JSON 数据面的端到端耗时、每字节成本与吞吐；
- 量化宿主调度层（提交、排队、并发、终态投递）的固定开销；
- 验证单插件并发上限 4、宿主全局并发上限 8 的实际可用性；
- 给出一组可回归的数量级门禁，供后续机制改动做同机对比。

### 1.2 范围内

- 生产同形 `PluginHost` → `host-worker.submit` → `WorkerScheduler` → job 线程 →
  worker Store → `events-worker.on-worker-event` 回主插件的完整链路；
- 输入 / 输出 0 B、1 KiB、16 KiB、64 KiB、256 KiB、约 1 MiB 六档；
- 1 / 2 / 4 单插件并发、双插件全局 8 并发、4 并发持续 2 s 窗口。

### 1.3 范围外

- 前端（WebView / TS）链路：worker 结果回主插件后再经总线 / 事件到前端的成本由
  bridge C/D 组覆盖；
- 真实业务 worker（如 BedCode `outline`）的计算量：本组用能力仓自持的合成夹具，
  只测机制，不代表具体业务 CPU 画像；
- 冷启动：本组每档先预热，测热路径；首次组件编译不在样本内；
- 跨机器对比：本报告只对同机同构建有意义。

## 2. 被测机制

worker 是插件的私属子资源，生命周期与调用路径如下（能力仓 `wasmnest-wasm-core`）：

1. 插件 manifest `workers` 声明 worker 名与 wasm 文件，宿主在插件激活时
   `WorkerScheduler::declare`；
2. 主插件经 WIT `host-worker.submit(worker, input)` 提交；`input` 与输出都是 JSON
   字符串，各限 1 MiB；
3. 调度器同步受理（权限门 → 声明查找 → 输入上限 → 入队 → 尝试起线程），返回 jobId；
4. 每个 job **一条独立 OS 线程、一个独立 Store**，用完即弃；单插件并发 4、
   全局并发 8、在途队列 64；
5. worker 执行 `run(input) -> output`；结束后终态经专用投递线程回调主插件的
   `events-worker.on-worker-event`；
6. 终态事件形状：`{ "jobId", "state": "succeeded|failed|canceled", "output"?, "error"? }`。

关键代码位置：

| 机制 | 位置 |
| --- | --- |
| 调度器 / 队列 / 并发位 | `wasmnest-lib/wasmnest-wasm-core/src/manager/worker.rs` |
| WIT 契约（submit / events-worker） | `wasmnest-wasm-core/wit/core.wit` |
| worker world（`run`） | `wasmnest-wasm-core/wit/worker.wit` |
| 调度常量 | `wasmnest-server-base/src/constants.rs`（队列 64、单插件 4、全局 8、1 MiB） |
| 测试夹具 | `wasmnest-wasm-core/fixtures/worker-main`、`fixtures/worker-guest` |
| 本报告 harness | `perf-tests/src/modules/worker.rs`、`perf-tests/src/support/worker_env.rs` |

**为什么用两个插件属主**：worker 私属于声明插件，不能跨插件 submit；单插件并发上限
是 4。只摆一个属主永远压不满宿主全局 8 位，因此 W6 用两个插件目录（同一份 worker
产物的两个副本）各压 4 路，才能回答「宿主整体能同时跑多少 worker」。

## 3. 测试环境

| 项 | 值 |
| --- | --- |
| OS / 内核 | Linux (Deepin 25) 6.18.63-amd64-desktop-rolling |
| CPU / 内存 | AMD Ryzen 7 5800H with Radeon Graphics ×16 / 13.5 GiB |
| rustc | 1.98.1 (48a229cea 2026-09-01) |
| wasmtime | 48.0.7 |
| 构建 | release，`opt-level="s" / lto="thin" / strip=true` |
| worker 夹具 | `worker-main` + `worker-guest`，wasm32-wasip2，手写 wit-bindgen（非 SDK 产物） |
| 宿主装配 | 生产同形 `PluginHost`（临时内核库 / 无头上下文 / 双属主），ABI 形态检查 `UNCONSTRAINED` |
| 调度常量 | 队列 64、单插件并发 4、全局并发 8、输入/输出各 1 MiB、单 worker 内存默认 64 MiB |

## 4. 测试方法

### 4.1 驱动链路

- 全部命令经 `PluginHost::invoke_rust_command` 下发（与生产 `plugin_invoke` 同形）；
- 提交：`worker.submit { worker: "echo-worker", input: <JSON 字符串> }`；
- 收终态：主插件夹具把事件攒在进程内，harness 轮询 `worker.events` 取走；
- 调度器指标：`host.wasm_runtime().workers().snapshot()`（本地原子计数，不占命令面）。

### 4.2 测量口径

| 口径 | 定义 | 用途 |
| --- | --- | --- |
| **e2e** | submit 命令开始 → 主插件收到该 job 终态事件（可读） | 用户感知的 job 生命周期 |
| **run** | 调度器 `duration_us_total` 增量 | worker `run` 本体（不含编译 / 实例化 / 投递） |
| **调度+投递** | e2e − run | 排队、Store 实例化、终态投递、事件轮询的综合成本 |
| **ns/B** | e2e 中位数 ÷ 载荷字节 | 数据面每字节成本（含固定成本摊销） |
| **jobs/s** | 完成 job 数 ÷ 墙钟 | 宿主吞吐 |

说明：

- e2e 的事件等待采用「前 32 轮 `yield`、之后 500 µs 睡眠」轮询；小载荷绝对值含约
  0.2–1 ms 的观测粒度，大载荷（≥64 KiB）为主要结论。
- 每档先跑一次预热（不计入样本），把 worker 组件首次编译与 wasmtime 首次进入挡在
  样本外。
- 每测点 5 次样本，报中位数与 p95；吞吐场景取每轮（批）吞吐后取中位数。

### 4.3 夹具与断言

- 主插件夹具命令面：`worker.submit` / `worker.cancel` / `worker.events` / `ping`；
- worker 夹具 op：`echo`（回显）、`big-output`（回传 N 字节）、`spin`（忙等固定 ms）；
- 每次测量都断言：
  - 终态 `state == "succeeded"`；
  - W2 校验 `{"echo": ...}` 的文本长度等于输入字节数；
  - W3 校验 `{"text": ...}` 的文本长度等于目标输出字节数；
  - W1 校验终态事件数等于提交数；
  - W7 单独统计失败数（门禁要求 0）。

## 5. 测试用例矩阵

| ID | 场景 | 负载 | 并发 / 批量 | 采样 |
| --- | --- | --- | --- | --- |
| W1 | 提交受理 | `echo` 小载荷 | 连续提交 | 8 个样本（`--iters` 不足 8 时补到 8） |
| W2 | 输入数据面 | `echo`，输入 0 / 1 KiB / 16 KiB / 64 KiB / 256 KiB / 1 048 000 B | 串行 | 每档预热 1 + 5 次 |
| W3 | 输出数据面 | `big-output`，输出同六档 | 串行 | 每档预热 1 + 5 次 |
| W4 | 空载端到端 | `echo` 1 B | 串行 | 预热 1 + 3 次 |
| W5 | 单插件并发吞吐 | `echo` 小载荷 | 1 / 2 / 4 并发；每档 5 轮 × 32 job | 5 个吞吐样本/档 |
| W6 | 全局并发吞吐 | `spin` 10 ms | 双插件各 4 并发（全局 8）；5 轮 × 32 job（每插件 16） | 5 个吞吐样本 |
| W7 | 持续负载 | `echo` 小载荷 | 4 并发；5 窗口 × 2 s | 每窗口一个吞吐样本 |

W2/W3 的 1 048 000 B 是「约 1 MiB」：输入 JSON 外壳约 23 B、输出 JSON 外壳约 11 B，
均落在 1 MiB 契约上限内。

## 6. 测试结果

### 6.1 提交与空载

| 测点 | 中位数 | p95 | 说明 |
| --- | ---: | ---: | --- |
| W1 `worker.submit` 受理 | **92.9 µs** | 213.2 µs | 返回 jobId 即受理，不含执行 |
| W4 空载 e2e | **1.195 ms** | 2.191 ms | submit → 终态事件可读 |
| W4 空载 `run` 本体 | **32 µs** | 33 µs | 调度器 run 计时 |
| W4 空载提交 | **67.2 µs** | 100.9 µs | 仅 submit 往返 |

空载 e2e 与 `run` 的差值约 **1.16 ms**，就是「起线程 + 新建 Store + 实例化 WASI
组件 + 终态投递」的固定成本。

### 6.2 输入数据面（app → worker）

| 输入字节 | e2e 中位 | e2e p95 | run 本体 | 调度+投递 | ns/B |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 0 B | 1.192 ms | 2.238 ms | 30 µs | 1.161 ms | — |
| 1 KiB | 1.221 ms | 2.211 ms | 37 µs | 1.183 ms | 1 166 |
| 16 KiB | 1.276 ms | 2.253 ms | 109 µs | 1.167 ms | 77.7 |
| 64 KiB | 1.420 ms | 2.447 ms | 409 µs | 1.044 ms | 21.7 |
| 256 KiB | 3.546 ms | 3.911 ms | 1.667 ms | 1.935 ms | 13.5 |
| ~1 MiB | **14.397 ms** | 14.785 ms | 5.792 ms | 8.620 ms | **13.7** |

读法：

- 小于 16 KiB 时固定成本主导，e2e 基本不随载荷变化；
- 从 64 KiB 起 `run` 本体随输入线性增长（guest JSON 解析 + 回显 + 序列化）；
- 1 MiB 端到端约 **69.5 MiB/s**；扣除约 1.2 ms 固定成本后的边际成本约 **12.6 ns/B**。

### 6.3 输出数据面（worker → app）

| 输出字节 | e2e 中位 | e2e p95 | run 本体 | 调度+投递 | ns/B |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 0 B | 1.202 ms | 2.195 ms | 34 µs | 1.163 ms | — |
| 1 KiB | 1.183 ms | 2.193 ms | 52 µs | 1.137 ms | 1 156 |
| 16 KiB | 1.257 ms | 2.289 ms | 119 µs | 1.112 ms | 76.7 |
| 64 KiB | 1.434 ms | 1.436 ms | 448 µs | 984 µs | 21.9 |
| 256 KiB | 3.062 ms | 3.366 ms | 1.162 ms | 1.879 ms | 11.7 |
| ~1 MiB | **10.961 ms** | 12.180 ms | 3.851 ms | 7.116 ms | **10.5** |

读法：

- 1 MiB 输出约 **91.2 MiB/s**，比输入侧快约 31%；扣除固定成本后的边际成本约
  **9.3 ns/B**；
- 输出侧 `run` 本体也更低（3.85 ms vs 输入 5.79 ms）：`big-output` 只做一次重复字符串
  构造与序列化，不需要解析大输入 JSON；
- 输出侧 64 KiB 起的 p95 与中位数接近，长尾主要出现在小载荷（首轮/调度抖动）。

### 6.4 单插件并发吞吐（W5）

| 并发 | 吞吐中位 | 吞吐 p95 | 32 job 批耗时 | 相对 1 并发 |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 3 766 jobs/s | 3 867 | 8.50 ms | 1.00× |
| 2 | 5 873 jobs/s | 6 021 | 5.45 ms | 1.56× |
| 4 | **7 671 jobs/s** | 7 853 | 4.17 ms | **2.04×** |

4 并发是单插件硬上限（`PLUGIN_WORKER_MAX_CONCURRENT_PER_PLUGIN = 4`）。
扩展不到 4× 的原因：每个 job 都要新建 Store、实例化组件、走终态投递；这些串行段
（约 1.2 ms/ job）在低并发时已占大头，4 路并行只能把可并行的 `run` 部分叠起来。

### 6.5 全局并发吞吐（W6）

| 测点 | 结果 |
| --- | --- |
| 双插件各 4 并发（全局 8） | `snapshot.running` 峰值 **8/8**（5 轮均达 8） |
| 饱和吞吐 | **652.7 jobs/s**（p95 678.5；每 job 固定 `spin` 10 ms） |
| 理论上限 | 8 / 10 ms = 800 jobs/s，实测为 **81.6%** |

说明：W6 用 10 ms 固定工作量把 8 个并发位「钉住」，才能稳定观测 `running` 峰值；
它的吞吐是 spin 负载口径，不能与 W5 的 echo 吞吐直接横比。该场景证明的是
**宿主全局 8 位真实可用**，不是最大业务吞吐。

### 6.6 持续负载（W7）

| 测点 | 结果 |
| --- | --- |
| 配置 | 单插件 4 并发，连续 5 个 2 s 窗口 |
| 完成 job | **66 060 个 / 10 s** |
| 吞吐 | 中位 **6 431 jobs/s**；各窗口 6 289 / 6 355 / 6 431 / 6 969 / 6 981 |
| 最差波次（4 job 全完成） | **33.8 ms** |
| 失败 | **0** |

持续吞吐与 W5 的 4 并发固定批（7 671 jobs/s）同量级，差异来自窗口边界与轮询开销；
最差波次 33.8 ms 是一次偶发调度遮挡，未造成失败或吞吐塌陷。

## 7. 门禁结果

| # | 门禁 | 实测 | 门限 | 结果 |
| ---: | --- | ---: | ---: | --- |
| 1 | W1 提交受理 | 92.9 µs | < 5 ms | PASS |
| 2 | W2 空输入端到端 | 1.192 ms | < 100 ms | PASS |
| 3 | W2 1 MiB 输入端到端 | 14.397 ms | < 500 ms | PASS |
| 4 | W3 1 MiB 输出端到端 | 10.961 ms | < 500 ms | PASS |
| 5 | W4 空载端到端 | 1.195 ms | < 100 ms | PASS |
| 6 | W5 4 并发吞吐 | 7 671 jobs/s | > 20 jobs/s | PASS |
| 7 | W6 running 峰值 | 8 个 | ≥ 8 | PASS |
| 8 | W6 全局吞吐 | 652.7 jobs/s | > 20 jobs/s | PASS |
| 9 | W7 失败数 | 0 | < 1 | PASS |
| 10 | W7 持续吞吐 | 6 288.6 jobs/s（窗口最小值） | > 20 jobs/s | PASS |

门禁是**数量级**红线，不是精确回归线：机器差异不应触发，链路慢一个数量级必须触发。

## 8. 结论与建议

### 8.1 结论

1. **数据面**：worker 与主插件之间是 WIT string 的 JSON 拷贝。大载荷端到端约
   10–14 ms / MiB（输入 69.5 MiB/s、输出 91.2 MiB/s），边际成本 9–13 ns/B；
   小载荷由约 1.2 ms/job 的固定成本主导。
2. **固定成本**：worker `run` 本体只有 30–50 µs（空载），其余约 1.1 ms 花在
   起线程、新建 Store、实例化与终态投递——这是「一 job 一线程一 Store」模型的
   固有代价，也是小 job 高频场景的主要瓶颈。
3. **吞吐**：单插件 1→4 并发为 3.77k→7.67k jobs/s（2.04×）；双插件可压满全局
   8 位；4 并发持续 10 s 完成 6.6 万 job，0 失败，吞吐稳定。
4. **方向不对称**：输入侧比输出侧贵（1 MiB：14.4 ms vs 11.0 ms），因为输入要经过
   「命令面 JSON → submit WIT string → worker 线性内存」三跳，输出只走终态事件一跳。

### 8.2 优化建议

| 场景 | 建议 |
| --- | --- |
| 大量小 job（<16 KiB） | 优先批量化：一次 submit 处理多个业务项，摊薄约 1.2 ms/job 的固定成本；或合并终态事件，减少投递次数 |
| 大输入（>256 KiB） | 减少嵌套：直接把业务字段放在 submit 的 input JSON 顶层，避免「JSON 里再套 JSON」的多一跳；当前契约不支持二进制通道，若要进一步提速需机制演进（共享内存 / bytes） |
| 需要更高吞吐 | 单插件 4 的是硬上限：按业务域拆多个 worker 声明（同一 manifest 最多 8 条）或多插件（全局 8）；不要盲目加大队列 |
| 可观测性 | 直接采集 `snapshot()` 的 `duration_us_total` / `fuel_consumed_total` / `memory_peak_bytes_max` / `rejected_queue_full`，作为 worker 运行指标 |
| 回归 | 用本组 W1–W7 与 10 项门禁作为基线；同机 `--compare` 观察机制改动前后的变化 |

## 9. worker 使用指导与适用场景

### 9.1 先判断：这个任务该不该进 worker

worker 是「插件私属、一次性、纯计算」的子资源：零宿主 import（只有 WASI）、每次运行
一个全新 Store、input/output 各限 1 MiB。判断标准不是「任务重不重」，而是下面四条是否
同时成立：

1. **纯计算**：不需要直接调用宿主能力（fs / http / bus / storage / pty / 前端）；
2. **一次性完成**：不需要跨调用保留内存状态，不需要流式输入输出；
3. **值得固定成本**：单次工作量至少毫秒级（本机固定成本约 1.2 ms/job）；
4. **允许异步终态**：调用方接受「submit → 事件回调」而不是同步返回。

四条都成立 → worker 合适；缺一条 → 优先主插件内联、task 引擎或主插件能力域。

### 9.2 适用场景

| 场景 | 为什么适合 worker | 建议 |
| --- | --- | --- |
| **代码大纲 / 符号提取**（BedCode `outline` 的真实形态） | 解析单文件是纯 CPU、结果一次性返回；主插件要保持命令面响应 | 输入 `{filePath, source}`，输出 `Outline` JSON；缓存命中不提交；终态回主插件落索引并 emit 前端事件 |
| **文档 / 代码转换、格式化** | 输入输出都是文本，无宿主 IO；单次 job 可控制在 1 MiB 内 | 大文件按 256–512 KiB 分块，多次 submit，块内带 offset / 序号 |
| **批量文本分析**（分词、关键词、相似度、摘要） | 每条记录独立、可并行；失败隔离 | 每 job 一条或一小批；单插件 4 并发；小记录批量化摊薄固定成本 |
| **静态检查 / 规则校验** | 不可信输入可能死循环 / 超内存，需要燃料与 Store 隔离 | 依赖 worker fuel 看门狗；单 job 输出诊断列表，注意 1 MiB 上限 |
| **一次性大内存解析**（语法树、压缩包索引等纯计算） | 每 job 独立 Store，结束后线性内存释放；默认 64 MiB/worker | 大峰值用 `resourceOverrides.maxMemoryBytes` 调高；输入仍受 1 MiB 限制，需分块 |
| **批量 ETL 的单条转换** | 与主插件解耦，失败不拖垮主实例 | 单条计算若 < 1 ms，改为「一个 job 处理一批」，否则固定成本占比过高 |
| **二进制元数据解析**（图片 / 音频头等纯 wasm 库） | 库可直接编译进 worker，零宿主 import | 二进制经 base64 进 JSON，膨胀 4/3：原始数据建议 ≤ 约 768 KiB / job，或主插件分块 |

### 9.3 不适用场景（反例）

| 场景 | 原因 |
| --- | --- |
| 高频微任务（单次计算 < 1 ms） | 每次约 1.2 ms 固定成本；吞吐上限被调度/实例化吃掉，内联或批量化更划算 |
| 需要文件 / 网络 / 数据库 / 总线 / PTY | worker linker **零宿主 import**，只有 WASI；数据必须由主插件取好再传入 |
| 需要跨 job 保留状态或缓存 | 每 job 新 Store，内存与全局变量不保留；状态放主插件，随 input 传入、output 回传 |
| 流式输入输出（PTY、WS、下载流） | worker 是「一次 run 一个结果」，不是常驻服务；流式走主插件机制（bridge E 组） |
| 单次载荷 > 1 MiB | input/output 硬上限；必须分块（每块独立 job）或改契约 |
| 运行中需要硬中断 | `cancel` 只置标志：排队 job 立即 canceled；运行中 job 要等燃料自然终结后才落 canceled，不是抢占式中断 |
| 需要进程级安全隔离 | worker 与主插件同进程、共用 Engine；它提供资源隔离（Store / 内存 / fuel），不是安全沙箱 |
| 需要前端直接调用 | 前端不直连 worker：前端 → 主插件命令 → `submit` → 终态回主插件 → 主插件 emit 事件 |

### 9.4 最小接入清单

**1）manifest**（片段只列与 worker 相关的字段；完整 manifest 还需 `id` / `name` /
`version` / `platform` 等必填项。worker 私属于声明插件，`worker:run` 必须单独声明）：

```json
{
  "pluginType": "full",
  "permissions": ["worker:run"],
  "workers": [
    { "name": "outline", "file": "outline.wasm" }
  ]
}
```

- wasm 放插件包 `worker/<file>`；`file` 只写文件名（不许路径分隔符）；
- `wasmHash` 可选：zip 安装入口声明即校验；目录扫描只校验文件存在，缺省不校验；
- `resourceOverrides` 可选：逐 worker 覆盖 fuel / 内存 / table 等六项；
- 单清单最多 8 条 worker 声明；worker 名是 `submit` 的寻址键，必须唯一。

**2）worker 组件**：wasm32-wasip2 组件，使用能力仓 `wit/worker.wit` 的
`world worker-guest`，导出 `run(input: string) -> string`；**零宿主 import**（只有
WASI 内建）。带宿主 import 的产物会在实例化期失败。

**3）主插件**（示意，摘自 BedCode outline 的真实用法；实际实现是
`WasmPlugin::on_worker_event`，`pending` 需用 `Mutex` / `OnceLock` 持有）：

```text
use wasmnest_plugin_api::host::HostWorker;
use wasmnest_plugin_api::wasm_host::WasmHost;

// 命令只做「取数据 → 判定 → submit」，立即返回 { pending: true, jobId }
let input = serde_json::json!({ "filePath": path, "source": source }).to_string();
let job_id = WasmHost.submit("outline", &input)?;   // 同步受理，失败立即 Err
pending.insert(job_id, ownership);                    // 先 submit 后登记：命令返回前不会有回调

// 可选导出 events-worker → SDK 的 on_worker_event 转发到这里
fn on_worker_event(event_json: &str) -> anyhow::Result<()> {
    let event: WorkerEvent = serde_json::from_str(event_json)?; // {jobId,state,output?,error?}
    let Some(entry) = pending.remove(&event.job_id) else { return Ok(()) }; // 迟到回调放行
    match event.state.as_str() {
        "succeeded" => { /* 解析 output → 落索引 → emit 前端事件 */ }
        "failed" | "canceled" => { /* 清理归属 → 通知前端 */ }
        _ => {}
    }
    Ok(())
}
```

**4）前端**：不直接调 worker。前端命令 → 主插件 `submit` → 主插件收到终态后再
`emit_event`（BedCode 的事件名是 `plugin:bedcode:outline`）。

**5）错误处理**：

| 时机 | 信号 | 处理 |
| --- | --- | --- |
| submit 同步 | 未声明 worker / 输入 > 1 MiB / 队列满 / 权限拒绝 | 原样上抛 `Err`，不要静默回落到进程内解析；错误码区分权限与超限 |
| 运行期 | `state == "failed"`（trap / 燃料耗尽 / 内存超限 / 输出 > 1 MiB） | 清理 pending 归属，给前端错误态 |
| 取消 | `state == "canceled"`（排队立即；运行中等燃料终结） | 清理归属；不要把它当硬中断 |
| 迟到 / 未知 jobId | 插件停用又激活后的旧回调 | 查不到归属直接放行，不报错 |

### 9.5 配置与性能预算

| 项 | 默认 / 上限 | 使用建议 |
| --- | --- | --- |
| 单 job 固定成本 | 约 1.2 ms | 单次计算 < 1 ms 的任务批量化；推荐每 job 至少几 ms 有效计算 |
| 输入 / 输出 | 各 1 MiB（硬上限） | 建议单块 ≤ 256–512 KiB：延迟接近固定成本，且给 JSON 外壳留余量 |
| 单插件并发 | 4 | 应用侧在途计数 ≤ 4；不要靠队列堆压 |
| 全局并发 | 8 / 宿主运行时（桌面单宿主即进程级） | 需要更高吞吐：同清单多声明（≤ 8 条）或多插件；不要突破配额 |
| 在途队列 | 64 | 满即 `submit` 同步 Err；必须做背压 / 重试 |
| 单 worker 内存 | 默认 64 MiB | 大解析用 `resourceOverrides.maxMemoryBytes`；注意输入 1 MiB + 解析峰值 |
| fuel | 默认 32G 指令（debug ×32） | 长任务 / 不可信输入依赖 fuel trap；可按 worker 覆盖 |
| 取消 | 非抢占 | 超时硬切不能只靠 `cancel`；应用侧要等 `canceled` 终态并清理 |
| 吞吐参考 | echo 级 4 并发 7.7k jobs/s | 计算型按「4 ÷ 单 job 耗时」估单插件上限；全局 8 位需双属主 ×4 |

### 9.6 真实场景映射

| 场景 | 形态 | 并发 / 分块 |
| --- | --- | --- |
| BedCode `outline`（仓库内真实实现） | 单文件源码 → `Outline` JSON；命令返回 `{pending:true, jobId}`，终态落索引并 emit `plugin:bedcode:outline` | 单插件 4；缓存命中 / 不支持语言 / 超限不提交 |
| 文档转换（通用模式） | Markdown / 代码 → HTML / 格式化文本 | 2–4 并发；大文件 256–512 KiB/块 |
| 批量文本分析（通用模式） | 每 job 一条或一小批记录 → 统计 / 关键词 JSON | 4 并发；小记录合并成批 |
| 静态检查（通用模式） | 源码 → 诊断列表 | 4 并发；不可信输入依赖 fuel |
| 二进制元数据（通用模式） | base64 文本 → 元数据 JSON | 原始 ≤ 约 768 KiB/块；否则主插件分块 |

### 9.7 反模式

- **在命令里同步等终态**：主插件单实例串行，终态投递与命令共用实例锁；等待即
  自死锁（BedCode worker 注释与 SDK `on_worker_event` 文档都把这条列为红线）。
- **submit 后不登记 jobId**：终态回来无法归属；登记表与事件必须成对。
- **无界提交**：在途队列 64 满后 `submit` 同步拒绝；要按并发位做背压。
- **把 worker 当安全沙箱**：同进程同 Engine，只做资源隔离；不可信代码的进程级
  隔离不在本机制范围。
- **把大 JSON 再套 JSON**：input 本身是字符串，内层再序列化会多一跳；业务字段尽量
  放在顶层，减少无谓的转义与拷贝。
- **忽略 failed / canceled**：前端会悬挂，pending 归属会泄漏。
- **在回调里做重活 / 递归 submit**：投递线程串行消费，回调重活会拖慢所有 job 的
  终态；回调内再 submit 允许但受配额限制，避免回调风暴。
- **用 worker 做文件 / 网络 IO**：零宿主 import，做不到；数据由主插件取好传入。
- **每个微任务都起 job**：约 1.2 ms 固定成本，吞吐上限被调度与实例化吃掉。

### 9.8 观测与回归

- **应用侧**：统计 submit 受理数、终态 `state` 分布、submit → 事件端到端、在途数；
- **宿主侧**：`WorkerScheduler::snapshot()` 的 `duration_us_total` /
  `fuel_consumed_total` / `memory_peak_bytes_max` / `rejected_queue_full` 可直接作为
  worker 运行指标；
- **回归**：用本报告 W1–W7 与 10 项门禁做同机基线；真实业务 worker 需按业务样本另测，
  不要用合成 echo 数字代替业务画像。

## 10. 限制与后续

- **合成夹具**：W2/W3 测的是传输与调度机制，`echo`/`big-output` 的 guest 计算量很轻；
  真实业务 worker（如 BedCode outline）的 CPU / 内存画像需用业务样本另测。
- **不含前端**：worker 结果到前端的最后一跳不在本组。
- **单机单次**：同机重复运行受系统缓存 / CPU 频率影响（本报告是同日两次 full 运行中
  较热的一次）；跨机器不可直接比较。
- **每次新 Store**：所有 e2e 都含实例化成本；若未来 worker 改为池化复用，本报告数字
  需要重新标定。
- **未压到投递背压**：W7 的负载远低于队列 64 / 投递线程饱和点，投递背压下的行为
  未在本组覆盖；可作为后续边界场景。
- **冷启动**：本组预热后测热路径；首次 worker 组件编译耗时需单独场景补测。

## 11. 复现

```bash
cd perf-tests

# 全量 W 组（约 11 s 场景时间；首次运行会先编译 wasip2 夹具）
cargo run --release --bin perf-harness -- --module worker --full

# 冒烟（W1 + W4）
cargo run --release --bin perf-harness -- --module worker

# 精确点名单个场景
cargo run --release --bin perf-harness -- --module worker --group W2

# JSON 报告（默认 target/perf/results/perf-<unix>.json；本报告使用固定路径）
cargo run --release --bin perf-harness -- --module worker --full \
  --json target/perf/results/worker-full.json

# 与历史基线对比（只观察，不参与门禁）
cargo run --release --bin perf-harness -- --module worker --full \
  --compare target/perf/results/worker-full.json
```

测点 id 前缀：`W1.submit`、`W2.e2e-<字节>` / `W2.run-<字节>` / `W2.ns-per-byte-<字节>` /
`W2.overhead-<字节>`、`W3.*`、`W4.e2e|run|submit`、`W5.throughput-c<N>` /
`W5.batch-ms-c<N>`、`W6.throughput` / `W6.running-peak`、`W7.jobs|throughput|wave-max`。
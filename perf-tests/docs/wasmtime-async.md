# wasmtime 异步机制与 WasmNest 宿主

回答三个问题：**wasm 内能否实现异步？worker 机制能否异步同时调用？wasmtime
异步如何进行？** 本文是机制真源 + 实证入口；数字来自 perf-tests 的 X 组探针
（`--module async`，WAT 内联夹具直用引擎原语），机制引用落到具体代码位置。
被测版本 wasmtime 48.0.7（`Cargo.lock` 锁定，双端同源）。

## 0. 结论速览

1. **wasm 语言本身没有 async**——core wasm 没有异步指令，guest 代码视角永远
   是同步栈执行。异步来自三条**宿主侧**路径：
   - **异步宿主导入**：guest 调 import 时，宿主实现是 async future；wasmtime
     把整条 wasm 调用栈挂起（heap 上的独立原生栈），线程让还给执行器，宿主
     future 完成后原位恢复。对 guest 完全透明（它以为自己同步阻塞了）。
   - **组件模型 Async ABI**（CM Async）：组件导出可以 async-lifted、导入可以
     async-lowered（返回 waitable 句柄 + waitable-set 事件循环），另有原生
     `stream` / `future` 类型。WASI 0.3（wasip3）的导入就是 async 形态。
   - **抢占**：纯 CPU 的 wasm 循环没有任何让出点，只能由引擎打断——epoch
     （墙钟时间片）或 fuel（指令计数）。
2. **「同时调用」分三层回答**：
   - **跨 Store / 跨实例**：天然可并发且真并行——每实例一个独立 Store
     （`Store<T>: Send`），搬进各自线程 / tokio 任务即可；这是 WasmNest
     「N 个应用同时常驻」的并发基础（S2/S5 实测）。
   - **同 Store / 同实例（`call` / `call_async`）**：API 层即串行——调用要求
     独占的 `&mut Store` 借用，Rust 借用规则直接排除并发，与运行时无关。
     生产面 mutex / event-loop 两种调用模型殊途同归：**同实例串行是设计**。
   - **同实例并发 guest 任务（CM 并发 API）**：wasmtime 48 提供了第三条路——
     `Config::concurrency_support`（随 `component-model-async` feature 默认
     开启）+ `Store::run_concurrent` 事件循环 + `TypedFunc::call_concurrent`：
     每次调用登记为 store 内的 guest task，在异步导入 await 点交错。X5 实测
     同实例 8 个任务各 sleep 100 ms 总耗时 ≈ 单次 sleep（完全交错）。
3. **wasmtime 异步如何进行**：一句话——**stackful coroutine**。async future
   运行在独立分配的原生栈上；`call_async` 驱动的调用在 async 导入边界把
   wasm 栈挂进 fiber，poll 返回 Pending，线程回到执行器；恢复时原栈续跑。
   引擎级开关（wasmtime 46+）：`Config::async_support()` 已废弃为 no-op，
   异步能力常驻引擎。
4. **本机能同时跑多少个应用且流畅**（2026-11-28 实测，合成夹具口径）：加压
   到 **256 个同时常驻**仍未触底（256 路并发命令 p95 = 3.3 ms，RSS 562 MiB，
   单应用边际 ≈ 2 MiB）；16 个常驻的持续负载吞吐 ≈ 14.8 万 cmd/s、最差波次
   3.8 ms、零失败——「卡顿上限」在这台机器上高于 256，宿主没有硬编码上限。
   真实业务应用口径见 apps 模块 R1 的内存画像（估算）。

## 1. 事实源与阅读路径

| 层 | 位置 |
| --- | --- |
| 引擎构建（CM_ASYNC / fuel / 资源限制） | `wasmnest-lib/wasmnest-wasm-core/src/manager/runtime/engine.rs` |
| guest 调用（call_async + block_on_async 驱动） | 同目录 `component.rs`（`dispatch_to_wasm`） |
| 同步 ↔ 异步桥（block_in_place / ambient 兜底 / 重入） | `wasmnest-lib/wasmnest-wasm-core/src/runtime_util.rs` |
| 调用模型（Mutex / EventLoop）与属主队列 | `src/config.rs`（`CallModel`）、`src/manager/host.rs`、`src/manager/host/owner.rs` |
| wasmtime 异步原语本体 | `~/.cargo/registry/src/*/wasmtime-48.0.7/src/runtime/store/async_.rs`、`component/concurrent.rs` |
| 实证场景 | 本工程 `src/modules/wasm_async.rs`（X1–X5） |

## 2. wasmtime 异步机制本体

### 2.1 引擎级异步

- `async` cargo feature **默认启用**（wasmtime 48 crate features；提供
  `call_async`、async 宿主函数、fiber 运行时）。
- `Config::async_support(_enable)` 自 wasmtime 48 起 `#[deprecated(note =
  "no longer has any effect")]`（`src/config.rs:429`）——异步不再是 opt-in
  配置，而是引擎常驻能力。`Config::async_stack_size` / `async_stack_zeroing`
  等栈面配置仍有效。
- **双路径兼容**：async-required 的 Store 上调 sync API 才报错（"If
  synchronous APIs are used instead they will return an error"）；纯同步
  core 组件在 sync / async 两条路径下都可调用（wasm-core 引擎注释引用
  `/tmp/wasip3-probe` 场景 4 实证）。哪些操作会把 Store 变成 async-required：
  async-lifted 组件导出的调用、`epoch_deadline_async_yield_and_update`
  （`store/async_.rs:171` 显式 `set_async_required(Yes)`）等。

### 2.2 一次 `call_async` 的生命周期

1. `TypedFunc::call_async(&mut store, params)` 返回 future；future 被 poll 时
   才真正进入 wasm 执行——**wasm 跑在 poll 它的那个线程上**（tokio worker /
   block_on 线程）。
2. guest 调到一个 **async 宿主导入**（`Linker::func_wrap_async` 定义，返回
   boxed future）：wasmtime 把当前 wasm 调用栈整体挂起（heap 上独立分配的
   原生栈，见 crate 文档 "all async Wasmtime futures will execute on a
   separately allocated native stack"），poll 返回 Pending，线程回到执行器。
3. 宿主 future 完成后 waker 唤醒，wasm 栈原位恢复，guest 继续执行——guest
   对挂起全程无感知。
4. 若全程没有 async 导入（纯 CPU），future 在一次 poll 内跑完整个调用，
   中途不会让出。

### 2.3 wasm 内部视角

- **core wasm**：没有 async/await；唯一的挂起点是调用导入的瞬间（且仅当该
  导入被 async 定义）。guest 里手写「协作让出」不存在——想被调度，要么调
  async 导入，要么被 epoch/fuel 打断。
- **组件模型 Async ABI**（feature `component-model-async`）：
  - **async-lifted 导出**：guest core 函数按异步协议实现——结果经
    `[task-return]` 内建函数交付；需要等待时返回 WAIT 码挂起，事件由
    callback 续（stackless 形态）；另有 stackful 形态（`Config::
    wasm_component_model_async_stackful`，上游标注 support very incomplete）。
  - **async-lowered 导入**：`(canon lower (func $f) async)`——调用立即返回
    打包句柄（低 4 位状态、高位 waitable id），guest 用 waitable-set.new /
    join / wait 等待完成。stackful 形态下则表现为阻塞式调用（fiber 挂起）。
  - **`stream` / `future`**：组件级类型，配 `StreamReader` / `FutureReader`
    的 host 端 producer/consumer——数据面异步的原生形态（WASI 0.3 的 I/O
    流即此）。
  - X5 的 WAT 夹具就是 stackless 全套惯用法（取自上游
    `tests/all/component_model/async.rs`）。

### 2.4 并发语义（「同时调用」的精确边界）

| 路径 | 并发粒度 | 机制 |
| --- | --- | --- |
| `Func::call` / `TypedFunc::call_async` | 同 Store **独占** | `&mut Store` 借用——文档原话 "require exclusive access to the store until the completion of the call"；同 Store 内无论多少实例都无法并发 |
| 多 Store × 多任务 | 进程级并行 | `Store<T>: Send`（条件实现）；每 Store 搬进独立线程 / tokio 任务；共享 `Engine` 无冲突 |
| `Store::run_concurrent` + `TypedFunc::call_concurrent` | **同实例**多 guest 任务 | store 内事件循环（每 Store 至多一个在跑）；调用经 `Accessor` 登记，宿主 await 期间任务交错；store 数据访问用 `Accessor::with`（await 点之间，不跨 await 持借用）；并发宿主函数用 `func_wrap_concurrent` |
| 同实例（无 CM 并发 API） | 串行 | 一条 wasm 执行栈；CM 并发 API 之外没有第二条路 |

补三点：

- `concurrency_support` 默认值 = `cfg!(feature = "component-model-async")`
  （`config.rs:2658`）——**随 wasmtime-wasi 的 p3 feature 传递开启**，即
  WasmNest 图里默认已开。
- 跨 Store 并行受 CPU 核数上限（CPU 密集负载）；I/O 密集负载（宿主 future
  await）则不占执行线程，并发度只受内存 / 调度限制（X3 实测）。
- **同实例并发任务不能用实例级 global 存每任务状态**：所有任务共享同一份
  global，互写互踩（X5 夹具第一版 callback 用 global 对句柄，8 任务并发
  直接 unreachable trap——这本身就是同实例并发语义的一部分）；每任务状态
  必须走栈上局部量或 callback 事件自带的 waitable 参数。

### 2.5 抢占与看门狗：epoch 与 fuel

| 机制 | 接线 | 行为 | 适合 |
| --- | --- | --- | --- |
| epoch | `Config::epoch_interruption(true)` + 外部周期 `Engine::increment_epoch()` + 每 Store `set_epoch_deadline(ticks)` | 越限三选一：`epoch_deadline_trap`（硬杀）/ 自定义 callback / `epoch_deadline_async_yield_and_update(delta)`（让出并自动续约） | 多个 CPU 密集 guest 的公平时间片（官方文档明示用途）；墙钟死循环拦截 |
| fuel | `Config::consume_fuel(true)` + 每 Store `set_fuel(budget)` | 计数耗尽即 trap（可 `get_fuel` 记账）；`fuel_async_yield_interval(Some(n))` 可改为「每耗 n 让出一次」的协作模式 | 确定性的资源硬顶；按调用计费 |

epoch 的 yield-and-update 会把 Store 置为 async-required（`store/async_.rs:
171`）——开了它就必须走 `call_async` 路径。

## 3. WasmNest 内核现状（wasm-core 真源映射）

### 3.1 引擎面已经是异步引擎

- `build_engine_config` 调 `config.wasm_component_model_async(true)`（A 面
  tuning 默认 true、validate 硬拒 false；`engine.rs:300-307`）——wasip3
  组件导入 async 的 wasi 0.3 函数，**实例化必须走 async 入口**
  （`instantiate_async`，`component.rs:280-283`）。
- feature 链：`wasm-core` 依赖 `wasmtime-wasi`（`features = ["p3"]`）→ p3
  传递启用 wasmtime `component-model-async`（含 `async`）；wasmtime `async`
  本身是默认 feature。
- **看门狗是 fuel**，不是 epoch：`consume_fuel(true)` + 每次导出调用前
  `inject_call_fuel` / 完成后续费记账（`engine.rs:154-212`；默认
  `fuel_per_call = 32e9`）。epoch 配置面（`tuning.epoch_interruption`）
  存在但**故意不接线**——内核从不调 `set_epoch_deadline`，开了也只是
  warn（`warn_incoherent_tuning`，`engine.rs:439-445`）。
- 资源面：每实例独立 Store；`memory_reservation` 64 MiB 一次性虚拟预留、
  永不搬移；`max_wasm_stack` 上限防打穿线程栈；AOT `.cwasm` 缓存。

### 3.2 调用链：从命令到 wasm 栈

```
invoke_rust_command
  └─ CallModel（实例级快照，建实例时读一次）
       ├─ Mutex（默认）: call_mutex_blocking = spawn_blocking
       │     + 抢 Arc<Mutex<LoadedWasmPlugin>>（锁持有到 guest 返回）
       │     + dispatch（host.rs:320-345）
       └─ EventLoop: per-instance 属主任务唯一持 &mut Store；
             mpsc 队列容量 64，满即 fail-visible「queue is full」
             （owner.rs:59 / 692-698）；oneshot 结算
            └─ dispatch_to_wasm: block_on_async(async { func.call_async(&mut store) })
                  （component.rs:571-593）——每次 guest 调用 = 一个被同步驱动的
                  async future；多线程 rt 上 block_in_place 让出 worker 线程
```

`block_on_async`（`runtime_util.rs:136-188`）是同步上下文驱动 async 调用的
桥：多线程运行时走 `block_in_place + block_on`；current_thread / 无运行时
线程走「新线程 + ambient runtime」，带全链路重入检测（R-04，防 actix /
nested bridge 自锁——历史 panic 实证见其注释）。

### 3.3 三问的内核侧回答

1. **wasm 内异步**：wasip3 插件的导入面本来就是 async（wasi 0.3）；guest
   调宿主原语（http / db / proc / log…）的每一处都是潜在挂起点——**宿主
   future 在 await 的时段，这条 wasm 调用栈不占任何线程**。guest 代码不需要
   任何改造。当前生产链路里唯一的「业务异步」是 `process.run` 提交即返回
   run-id（M3 实测的宿主侧异步），不是 wasm 内协程。
2. **同时调用**：跨实例 = tokio 多线程运行时 + 每实例独立 Store，天然并发
   （S2 扇出 / S5 持续负载实测）；同实例 = 两种调用模型都串行（mutex 锁 /
   属主队列），队列满 fail-visible 是**有界失败**而非无限排队（M2 实测）。
   同实例内并发 guest 任务需要接 CM 并发 API（X5 实证 wasmtime 48 支持），
   属主模型如何与之融合是后续架构题，不在本文展开。
3. **异步如何进行**：见 §2.2；内核的取巧点是 `block_on_async`——异步引擎 +
   同步业务上下文，两者经 fiber / block_in_place 焊在一起。

## 4. X 组实证数字

> 本机实测（2026-11-28，AMD Ryzen 7 5800H ×16 / 13.5 GiB / Deepin 25；环境快照
> 见同批次 JSON 报告的 `environment` 字段；跨机器不可比，只看口径与量级）。
> X 组：`--module async --full`；S 组：`--module boundary --full`。

### 4.1 引擎原语口径（X1–X5）

| 测点 | 口径 | 实测 | 解读 |
| --- | --- | --- | --- |
| X1.sync-nop | sync `call` nop 往返中位数 | 0.07 µs | core wasm 同步路径基线 |
| X1.async-nop | `call_async` nop 往返中位数 | 0.22 µs | 引擎级异步下 async 包装的固定成本 |
| X1.async-overhead | async / sync 比 | **3.1×**（门禁 < 10×） | 每次异步调用的固定税 ≈ 0.15 µs |
| X2.speedup | 8 Store 并行 / 串行基线（CPU spin 各 ≈5 ms） | **3.29×**（门禁 ≥ 2×） | 真并行；8 Store 12.6 ms vs 串行 41.3 ms，受核数上限 |
| X3.concurrency | 16 路 sleep(150 ms) 等效并发度 | **15.4×**（门禁 ≥ 4×） | 总耗时 155 ms ≈ 单次 sleep——挂起不占线程，完全并发 |
| X4.epoch-spread | 4 个 CPU 任务（各 ≈5 ms）epoch 交错完成时间差 | **0.19 ms**（< 单次 5 ms） | 1 ms 时间片切完 4 个任务，末任务仅比首任务晚 0.19 ms——公平交错 |
| X4.fuel-trap | 100k fuel 预算下 spin(i32::MAX) 到 `Trap::OutOfFuel` | **0.026 ms**（门禁 < 100 ms） | 看门狗硬顶即时生效 |
| X5.wall-vs-serial | 同实例 8 个 guest 任务（各 sleep 100 ms）总耗时 / 理论串行 | **0.126×** ≈ 1/8（门禁 < 0.5×） | 100.5 ms vs 理论串行 800 ms——**同实例并发任务完全交错** |

### 4.2 宿主命令面口径（S1–S5，生产同形装配 + bench 夹具）

| 测点 | 口径 | 实测 | 解读 |
| --- | --- | --- | --- |
| S4.max-apps | 加压探针最大可用数（RSS ≤ 4 GiB / 空载 ping ≤ 10 ms / 并发回执 p95 ≤ 50 ms） | **256 = 加压上限，未触底**（`probe-limit`，可 `--max-apps` 调高） | 归因链无一是本机边界 |
| S4.step-256.fanout | 256 应用常驻、256 路并发 ping 的单命令 p95 | **3.3 ms**（p95 上限 50 ms） | 并发长尾随档位单调上走：16 档 0.81 ms → 64 档 1.7 ms → 128 档 2.3 ms → 256 档 3.3 ms |
| S4.rss-per-app | 单应用边际常驻内存（合成夹具） | ≈ 2.0 MiB | 真实应用口径看 R1 |
| S5.throughput | 16 常驻 × 2 s 波次连发（5 窗口） | **≈ 14.8 万 cmd/s** | 148 万条命令零失败 |
| S5.call-latency | 持续负载单命令延迟 | 中位 56 µs / p95 81 µs / max 2.5 ms | 负载下命令面无退化 |
| S5.wave-max | 最差波次（16 条并发等全部返回） | **3.8 ms**（卡顿红线 1 s） | 无可感知冻结 |
| S5.rss-drift | 负载期间 RSS 漂移 | 11.4 MiB | 无可见泄漏 |
| S2.fanout-call | 32 实例并发扇出单命令 p95 | 0.53 ms | 跨实例调度 + 单实例锁竞争 |

## 5. 方向与含义（标注推断）

- **同实例并发**（推断）：属主模型（mutex/event-loop）与 CM 事件循环是两种
  并发秩序；若未来单插件内部需要并行任务（如 worker 类插件），接
  `run_concurrent` 是路径，但属主队列的确定性 / 有界失败语义要重设计。
- **CPU 密集应用公平调度**（推断）：fuel 只能硬杀；要协作时间片需把 epoch
  yield-and-update 接线（配置面已预留），代价是全 Store async-required——
  生产调用链已是 `call_async` + `block_on_async`，主要改动在 Store 建立期。
- **worker 类插件**（内核预留 WASI 面全开，`WasiConfig` 默认 p2/p3 全开）：
  p3 的 `stream` / `future` 是这类插件的原生异步数据面，宿主侧
  `StreamReader::new / pipe` 已可用。
- **标准跟踪**（事实）：浏览器侧的 wasm 协程走 JSPI / 栈切换提案（JS 引擎
  实现）；wasmtime 宿主侧的等价能力由 fiber 提供，不依赖该提案。同 Store
  多实例并发调用的运行时放宽由上游 issue #11226 跟踪。

## 6. 参考

- wasmtime 48.0.7 本地源码：
  `src/config.rs`（async_support deprecated / concurrency_support /
  `wasm_component_model_async` 系列）、`src/runtime/store/async_.rs`
  （epoch yield-and-update / async-required）、
  `src/runtime/component/concurrent.rs`（run_concurrent / 事件循环 / Accessor）、
  `src/runtime/component/concurrent/func.rs`（call_concurrent / 独占借用文档）。
- docs.rs（wasmtime 48.0.7）：crate 首页 async feature 说明（"Enabled by
  default" / 独立原生栈）、`Store`（条件 Send/Sync）、`Linker`
  （`func_wrap_async` / `func_new_async`）。
- 上游测试（WAT 惯用法真源）：
  `tests/all/component_model/async.rs`（async-lower / waitable-set /
  task.return / callback）、`tests/all/component_model/async_dynamic.rs`
  （stream + stackful callback）、
  `crates/misc/component-async-tests/tests/scenario/round_trip_direct.rs`
  （`run_concurrent` + bindgen 并发 API）。
- wasmtime issue #11226（同 Store 多实例并发任务的运行时放宽跟踪）。

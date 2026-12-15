//! wasmtime 异步机制探针（headless，直用 wasmtime 原语）。
//!
//! 本模块**绕过 `PluginHost`**，直接在 wasmtime 48 上验证与测量异步原语本身，
//! 回答三个问题（机制文档见 `docs/wasmtime-async.md`，此处是实证面）：
//!
//! - **wasm 内能否实现异步**：guest 语言本身没有 async；挂起点只存在于
//!   异步宿主导入边界（宿主 future await 时整条 wasm 调用栈挂起让出线程），
//!   以及组件模型 async 导出（CM Async ABI，wasmtime 48 引擎级支持）。
//!   X3（async 导入挂起）与 X5（同实例并发 guest 任务）分别实证这两条路。
//! - **能否异步同时调用**：`call` / `call_async` 的独占 `&mut Store` 借用
//!   决定同 Store 内无法并发；跨 Store 多任务并发（X2）与组件并发 API
//!   （`call_concurrent` + `run_concurrent` 事件循环，X5）是两条并行路线。
//! - **CPU 密集 guest 怎么办**：wasm 纯计算没有让出点，只能靠 epoch /
//!   fuel 抢占（X4）。本内核生产面用 fuel 看门狗（见 wasm-core `engine.rs`）。
//!
//! 直用 wasmtime 的理由：`PluginHost` 把调用模型（mutex / event-loop 属主队列）
//! 混进被测面，量不出「异步机制本身」的开销与并发语义；X 组的数字是引擎原语
//! 口径，与 M 组（经生产命令面）互补。wasmtime 依赖与 wasm-core 同版本同图
//! （feature 并集生效，`async` / `component-model-async` 均为默认/传递启用）。
//!
//! 探针全部非冒烟：`--full` 或 `--group X*` 精确点名时运行。

use std::time::{Duration, Instant};

use anyhow::Result as AnyhowResult;
use futures_util::future::join_all;
use wasmtime::component::{Component, Linker};
use wasmtime::{Config, Engine, Module, Store};

use crate::report::{micros, Cmp, Report};

/// X 组报告标签
const GROUP: &str = "X 异步探针";

/// nop 夹具：最小往返，量调用形态本身的固定开销
const WAT_NOP: &str = r#"
(module
  (func (export "nop") (result i32) i32.const 7)
)
"#;

/// CPU 循环夹具：写线性内存防止被优化掉；无导入（无让出点，代表
/// 「纯计算型 guest」——只能靠 epoch/fuel 抢占）。
/// 累加器混入循环计数 $i：`acc = acc*3 ^ i` 没有吸收态（acc 归零后下一步 =
/// i ≠ 0），宿主侧可用等价 Rust 模拟做精确回执断言（见 `spin_reference`）。
const WAT_SPIN: &str = r#"
(module
  (memory (export "mem") 1)
  (func (export "spin") (param $n i32) (result i32)
    (local $i i32) (local $acc i32)
    (local.set $acc (local.get $n))
    (block $done
      (loop $l
        (local.set $acc (i32.xor (i32.mul (local.get $acc) (i32.const 3)) (local.get $i)))
        (i32.store (i32.and (local.get $acc) (i32.const 255)) (local.get $acc))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br_if $l (i32.lt_u (local.get $i) (local.get $n)))
      )
    )
    (local.get $acc)
  )
)
"#;

/// `WAT_SPIN` 的宿主侧等价模拟（i32 环绕语义一致）：回执断言用
fn spin_reference(n: i32) -> i32 {
    let mut acc = n;
    for i in 0..n {
        acc = acc.wrapping_mul(3) ^ i;
    }
    acc
}

/// 异步宿主导入夹具（core wasm）：guest 同步调 import，宿主函数是 async
/// future——挂起点在导入边界，guest 代码无需感知
const WAT_SLEEPER: &str = r#"
(module
  (import "env" "sleep" (func $sleep (param i32)))
  (func (export "run") (param $ms i32) (call $sleep (local.get $ms)))
)
"#;

/// 组件模型并发夹具（CM Async ABI，stackless 形态）：
/// async-lifted 导出 `work`，内部调 async-lowered 宿主导入 `sleep`（立即返回
/// waitable 句柄），经 waitable-set 等待完成后 `task.return` 退出。
/// 同实例 N 个 guest 任务可在宿主 sleep 期间交错（X5 的被测物）。
/// 形状取自 wasmtime 上游 `tests/all/component_model/async.rs` 的
/// waitable-set 惯用法；**任务状态全部走栈上局部量**——同实例并发下实例级
/// global 会被多任务互写（首个版本 callback 用 global 对句柄、8 任务互踩
/// 直接 unreachable trap，这正是同实例并发语义的一部分）。
const WAT_CM_WORK: &str = r#"
(component
  (import "sleep" (func $sleep async))
  (core module $m
    (import "env" "sleep" (func $sleep (result i32)))
    (import "" "drop" (func $drop (param i32)))
    (import "" "new" (func $new (result i32)))
    (import "" "join" (func $join (param i32 i32)))
    (import "" "task.return" (func $task.return))
    ;; async-lowered 导入回包：低 4 位状态（1 = started），高位是 waitable 句柄
    (func $start (param $status i32) (result i32)
      (if (i32.ne (i32.and (local.get $status) (i32.const 15)) (i32.const 1))
        (then unreachable))
      (i32.shr_u (local.get $status) (i32.const 4)))
    (func (export "work") (result i32)
      (local $handle i32) (local $set i32)
      (local.set $handle (call $start (call $sleep)))
      (local.set $set (call $new))
      (call $join (local.get $handle) (local.get $set))
      ;; WAIT 码（2）：任务挂起，事件由 callback 续
      (i32.or (i32.const 2) (i32.shl (local.get $set) (i32.const 4))))
    (func (export "callback") (param $event i32) (param $waitable i32)
      (param $code i32) (result i32)
      ;; event 1 = 子任务完成；code 2 = completed；句柄取事件自带的
      ;; $waitable 参数（每任务自己的 subtask，不能依赖实例级 global）
      (if (i32.ne (local.get $event) (i32.const 1)) (then unreachable))
      (if (i32.ne (local.get $code) (i32.const 2)) (then unreachable))
      (call $drop (local.get $waitable))
      (call $task.return)
      (i32.const 0))
  )
  (core func $sleep (canon lower (func $sleep) async))
  (core func $drop (canon subtask.drop))
  (core func $new (canon waitable-set.new))
  (core func $join (canon waitable.join))
  (core func $task.return (canon task.return))
  (core instance $i (instantiate $m
    (with "env" (instance (export "sleep" (func $sleep))))
    (with "" (instance
      (export "drop" (func $drop))
      (export "new" (func $new))
      (export "join" (func $join))
      (export "task.return" (func $task.return))))))
  (func (export "work") async
    (canon lift (core func $i "work") async (callback (core func $i "callback"))))
)
"#;

struct Scenario {
    id: &'static str,
    group: &'static str,
    title: &'static str,
    smoke: bool,
}

fn all() -> Vec<Scenario> {
    vec![
        Scenario {
            id: "X1",
            group: "X",
            title: "调用形态基线（sync vs call_async）",
            smoke: false,
        },
        Scenario {
            id: "X2",
            group: "X",
            title: "跨 Store 并行扩展（worker 同时调用）",
            smoke: false,
        },
        Scenario {
            id: "X3",
            group: "X",
            title: "异步宿主导入挂起（并发不占线程）",
            smoke: false,
        },
        Scenario {
            id: "X4",
            group: "X",
            title: "CPU 密集 guest 的 epoch/fuel 抢占",
            smoke: false,
        },
        Scenario {
            id: "X5",
            group: "X",
            title: "同实例并发 guest 任务（CM concurrency）",
            smoke: false,
        },
    ]
}

/// `--list`：稳定 id / 分组 / 标题
pub fn list() -> Vec<(&'static str, &'static str, &'static str)> {
    all()
        .into_iter()
        .map(|s| (s.id, s.group, s.title))
        .collect()
}

pub async fn run(
    full: bool,
    iters: usize,
    group_filter: Option<&str>,
    rep: &mut Report,
) -> anyhow::Result<()> {
    let selected = |id: &str, group: &str| match group_filter {
        None => true,
        Some(g) => group.eq_ignore_ascii_case(g) || id.contains(g),
    };
    // X 组不进冒烟子集；`--group X2` 式精确点名允许单跑（与 boundary::run 同款）
    let named = |id: &str| group_filter.is_some_and(|g| id.eq_ignore_ascii_case(g));
    let enabled = |id: &str| full || named(id) || all().iter().any(|s| s.id == id && s.smoke);

    if enabled("X1") && selected("X1", "X") {
        x1_call_shape(iters.max(1), rep).await?;
    }
    if enabled("X2") && selected("X2", "X") {
        x2_cross_store_parallel(rep).await?;
    }
    if enabled("X3") && selected("X3", "X") {
        x3_async_import_suspend(rep).await?;
    }
    if enabled("X4") && selected("X4", "X") {
        x4_preemption(rep).await?;
    }
    if enabled("X5") && selected("X5", "X") {
        x5_same_instance_concurrency(rep).await?;
    }
    Ok(())
}

// ==================== X1 · 调用形态基线 ====================

/// X1：同一 core 模块的 sync `call` 与 `call_async` 往返对照。
///
/// 引擎级异步（wasmtime 46+）下 async 与 sync 双路径都可用（wasm-core
/// `engine.rs` 的 CM_ASYNC 注释）；本场景量 async 包装在 nop 往返上的固定开销。
async fn x1_call_shape(iters: usize, rep: &mut Report) -> anyhow::Result<()> {
    let engine = Engine::new(&Config::new())?;
    let mut store = Store::new(&engine, ());
    let module = Module::new(&engine, WAT_NOP)?;
    let instance = wasmtime::Linker::new(&engine).instantiate(&mut store, &module)?;
    let nop = instance.get_typed_func::<(), i32>(&mut store, "nop")?;

    // 预热：首次进入会做惰性初始化，不进样本
    nop.call(&mut store, ())?;
    nop.call_async(&mut store, ()).await?;

    let mut sync_us = Vec::with_capacity(iters);
    let mut async_us = Vec::with_capacity(iters);
    for _ in 0..iters {
        let started = Instant::now();
        let value = nop.call(&mut store, ())?;
        sync_us.push(micros(started.elapsed()));
        anyhow::ensure!(value == 7, "X1 sync nop 回执异常: {value}");

        let started = Instant::now();
        let value = nop.call_async(&mut store, ()).await?;
        async_us.push(micros(started.elapsed()));
        anyhow::ensure!(value == 7, "X1 async nop 回执异常: {value}");
    }

    let sync_median = median(&sync_us);
    let async_median = median(&async_us);
    let ratio = async_median / sync_median.max(1e-9);

    rep.record(
        "X1.sync-nop",
        GROUP,
        "sync call nop 往返",
        "µs",
        sync_us,
        "core wasm 同步路径",
    );
    rep.record(
        "X1.async-nop",
        GROUP,
        "call_async nop 往返",
        "µs",
        async_us,
        "core wasm 异步路径（引擎级异步）",
    );
    rep.record(
        "X1.async-overhead",
        GROUP,
        "async / sync 开销比",
        "×",
        vec![ratio],
        "引擎级异步下 async 包装的固定成本",
    );
    rep.budget(
        "X1.async-overhead",
        "call_async 固定开销不得数量级高于 sync",
        ratio,
        10.0,
        "×",
        Cmp::Less,
    );
    Ok(())
}

// ==================== X2 · 跨 Store 并行扩展 ====================

/// X2 的 CPU 负载迭代数（spin ~数 ms，见 `calibrate_spin_iters`）
const SPIN_TARGET_MS: f64 = 5.0;
/// X2 并行扇出的 Store 数
const X2_STORES: [usize; 4] = [1, 2, 4, 8];

/// 标定 spin 迭代数，使单次 spin ≈ SPIN_TARGET_MS（避免对机器主频硬编码）
fn calibrate_spin_iters(engine: &Engine) -> anyhow::Result<(i32, f64)> {
    let mut store = Store::new(engine, ());
    let module = Module::new(engine, WAT_SPIN)?;
    let instance = wasmtime::Linker::new(engine).instantiate(&mut store, &module)?;
    let spin = instance.get_typed_func::<i32, i32>(&mut store, "spin")?;
    spin.call(&mut store, 100_000)?;
    let probe_iters = 1_000_000i32;
    let started = Instant::now();
    spin.call(&mut store, probe_iters)?;
    let per_iter_ms = started.elapsed().as_secs_f64() * 1000.0 / probe_iters as f64;
    let iters = ((SPIN_TARGET_MS / per_iter_ms.max(1e-12)) as i32).max(100_000);
    Ok((iters, per_iter_ms))
}

/// X2：N 个 Store 各自 tokio 任务并发 `call_async`，量「跨实例真并行」。
///
/// 同一 Store 的调用被 `&mut Store` 独占借用串行化（Rust API 层事实，无需
/// 运行时验证）；跨 Store 无此限制——每个 Store 搬进独立任务，wasm 在各自
/// poll 的 worker 线程上执行。加速比直接回答「worker 线程池能否同时跑
/// 多个 wasm」。
async fn x2_cross_store_parallel(rep: &mut Report) -> anyhow::Result<()> {
    let engine = Engine::new(&Config::new())?;
    let (iters, per_iter_ms) = calibrate_spin_iters(&engine)?;
    let note_spin = format!("spin {iters} iters（标定 ≈ {per_iter_ms:.6} ms/iter）");

    // 串行基线：1 个 Store 顺序跑 8 次（8 × SPIN_TARGET_MS 量级）
    let serial_wall = {
        let mut store = Store::new(&engine, ());
        let module = Module::new(&engine, WAT_SPIN)?;
        let instance = wasmtime::Linker::new(&engine).instantiate(&mut store, &module)?;
        let spin = instance.get_typed_func::<i32, i32>(&mut store, "spin")?;
        let started = Instant::now();
        for _ in 0..8 {
            spin.call(&mut store, iters)?;
        }
        started.elapsed().as_secs_f64() * 1000.0
    };

    for stores in X2_STORES {
        let rounds = 8 / stores;
        let mut handles = Vec::with_capacity(stores);
        let started = Instant::now();
        for _ in 0..stores {
            let engine = engine.clone();
            handles.push(tokio::spawn(async move {
                let mut store = Store::new(&engine, ());
                let module = Module::new(&engine, WAT_SPIN)?;
                let instance = wasmtime::Linker::new(&engine).instantiate(&mut store, &module)?;
                let spin = instance.get_typed_func::<i32, i32>(&mut store, "spin")?;
                for _ in 0..rounds {
                    let value = spin.call_async(&mut store, iters).await?;
                    anyhow::ensure!(
                        value == spin_reference(iters),
                        "X2 spin 回执不符: {value} != {}",
                        spin_reference(iters)
                    );
                }
                anyhow::Ok(())
            }));
        }
        for handle in handles {
            handle
                .await
                .map_err(|e| anyhow::anyhow!("X2 任务 panic: {e}"))??;
        }
        let wall = started.elapsed().as_secs_f64() * 1000.0;

        rep.record(
            &format!("X2.parallel-{stores}"),
            GROUP,
            &format!("{stores} Store 并行（{rounds} 轮/Store 总耗时）"),
            "ms",
            vec![wall],
            &note_spin,
        );

        if stores == 8 {
            let speedup = serial_wall / wall.max(1e-9);
            rep.record(
                "X2.speedup",
                GROUP,
                "8 Store 并行 / 串行基线 加速比",
                "×",
                vec![speedup],
                &format!("串行 {serial_wall:.1} ms；受 CPU 核数上限约束"),
            );
            rep.budget(
                "X2.speedup",
                "跨 Store 并行必须真并行（加速比 ≥ 2×）",
                speedup,
                2.0,
                "×",
                Cmp::Greater,
            );
        }
    }
    Ok(())
}

// ==================== X3 · 异步宿主导入挂起 ====================

/// X3 每路 guest 的宿主 sleep 时长
const X3_SLEEP_MS: u64 = 150;
/// X3 并发路数
const X3_TASKS: usize = 16;

/// X3：16 个 Store 并发调用「guest → async 宿主导入（sleep）」。
///
/// 若挂起生效，16 路同时浮在各自的宿主 sleep future 上，**不占任何执行
/// 线程**，总耗时 ≈ 单次 sleep；若实现退化为阻塞，则 ≈ N × sleep。
/// 这是「wasm 内实现异步」的核心实证：挂起点在异步导入边界，guest 代码
/// 是同步写法。
async fn x3_async_import_suspend(rep: &mut Report) -> anyhow::Result<()> {
    let engine = Engine::new(&Config::new())?;

    let mut handles = Vec::with_capacity(X3_TASKS);
    let started = Instant::now();
    for _ in 0..X3_TASKS {
        let engine = engine.clone();
        handles.push(tokio::spawn(async move {
            let module = Module::new(&engine, WAT_SLEEPER)?;
            let mut linker = wasmtime::Linker::new(&engine);
            // func_wrap_async 签名：Fn(Caller<T>, Params: WasmTyList) -> Box<dyn Future + Send>
            // ——单参数要写成元组，返回裸 Box（dyn Future 已 Unpin，无需 Pin）
            linker.func_wrap_async(
                "env",
                "sleep",
                |_: wasmtime::Caller<'_, ()>, (ms,): (i32,)| {
                    Box::new(async move {
                        tokio::time::sleep(Duration::from_millis(ms.max(0) as u64)).await;
                        Ok(())
                    })
                        as Box<dyn std::future::Future<Output = wasmtime::Result<()>> + Send>
                },
            )?;
            let mut store = Store::new(&engine, ());
            let instance = linker.instantiate_async(&mut store, &module).await?;
            let run = instance.get_typed_func::<i32, ()>(&mut store, "run")?;
            run.call_async(&mut store, X3_SLEEP_MS as i32).await?;
            anyhow::Ok(())
        }));
    }
    for handle in handles {
        handle
            .await
            .map_err(|e| anyhow::anyhow!("X3 任务 panic: {e}"))??;
    }
    let wall_ms = started.elapsed().as_secs_f64() * 1000.0;

    let theoretical_serial = (X3_TASKS as u64 * X3_SLEEP_MS) as f64;
    let concurrency = theoretical_serial / wall_ms.max(1e-9);

    rep.record(
        "X3.wall",
        GROUP,
        &format!("{X3_TASKS} 路并发 sleep 总耗时"),
        "ms",
        vec![wall_ms],
        &format!("理论串行 {theoretical_serial:.0} ms；挂起生效 ≈ 单次 {X3_SLEEP_MS} ms"),
    );
    rep.record(
        "X3.concurrency",
        GROUP,
        "等效并发度（串行 / 实测）",
        "×",
        vec![concurrency],
        "≈ 任务数说明完全并发；≈ 1 说明退化成阻塞",
    );
    rep.budget(
        "X3.concurrency",
        "异步宿主导入必须挂起并发（并发度 ≥ 4×）",
        concurrency,
        4.0,
        "×",
        Cmp::Greater,
    );
    Ok(())
}

// ==================== X4 · CPU 密集 guest 的抢占 ====================

/// X4 并发任务数
const X4_TASKS: usize = 4;
/// X4 epoch 时钟节拍
const X4_EPOCH_TICK_MS: u64 = 1;
/// X4 fuel trap 的预算（指令数；spin 一次调用远超此值）
const X4_TRAP_FUEL: u64 = 100_000;

/// X4：纯 CPU guest 无让出点，必须引擎抢占——两条实测路径：
///
/// - **epoch 协作让出**：`epoch_interruption`、`epoch_deadline_async_yield_and_update`
///   与后台 `Engine::increment_epoch` 组合，4 个 spin 任务交错完成（完成时间应
///   几乎同时，而不是首任务独占后逐个错峰）；
/// - **fuel 硬顶**：小预算 + spin → 快速 trap（本内核生产面看门狗的形态）。
async fn x4_preemption(rep: &mut Report) -> anyhow::Result<()> {
    // 标定用普通引擎：epoch 引擎上新建 Store 的 deadline 初始为 0（立即过期、
    // 默认行为 trap），未设 deadline 的 store 跑不了任何 wasm
    let plain_engine = Engine::new(&Config::new())?;
    let (iters, per_iter_ms) = calibrate_spin_iters(&plain_engine)?;
    let single_ms = per_iter_ms * iters as f64;
    let note_spin = format!("spin {iters} iters ≈ {single_ms:.2} ms/次");

    let mut config = Config::new();
    config.epoch_interruption(true);
    let engine = Engine::new(&config)?;

    // epoch 时钟：后台任务周期性推进引擎 epoch
    let epoch_engine = engine.clone();
    let ticker = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(X4_EPOCH_TICK_MS));
        loop {
            interval.tick().await;
            epoch_engine.increment_epoch();
        }
    });

    let module = Module::new(&engine, WAT_SPIN)?;
    let mut handles = Vec::with_capacity(X4_TASKS);
    let started = Instant::now();
    for _ in 0..X4_TASKS {
        let engine = engine.clone();
        let module = module.clone();
        handles.push(tokio::spawn(async move {
            let mut store = Store::new(&engine, ());
            // 每次 epoch 越限让出 1 tick 后自动续约：CPU 任务被切成 ~1 ms 片
            store.epoch_deadline_async_yield_and_update(X4_EPOCH_TICK_MS);
            // 让出钩子只配行为不配初值：显式设首个 deadline（当前 epoch + 1 tick）
            store.set_epoch_deadline(X4_EPOCH_TICK_MS);
            let instance = wasmtime::Linker::new(&engine)
                .instantiate_async(&mut store, &module)
                .await?;
            let spin = instance.get_typed_func::<i32, i32>(&mut store, "spin")?;
            let value = spin.call_async(&mut store, iters).await?;
            anyhow::ensure!(
                value == spin_reference(iters),
                "X4 spin 回执不符: {value} != {}",
                spin_reference(iters)
            );
            anyhow::Ok(())
        }));
    }
    let mut completions = Vec::with_capacity(X4_TASKS);
    for handle in handles {
        handle
            .await
            .map_err(|e| anyhow::anyhow!("X4 任务 panic: {e}"))??;
        completions.push(started.elapsed().as_secs_f64() * 1000.0);
    }
    let total_ms = completions[completions.len() - 1];
    let spread_ms = completions[completions.len() - 1] - completions[0];
    let serial_x4 = single_ms * X4_TASKS as f64;
    ticker.abort();

    rep.record(
        "X4.epoch-total",
        GROUP,
        &format!("{X4_TASKS} 个 CPU 任务 epoch 交错总耗时"),
        "ms",
        vec![total_ms],
        &format!("{note_spin}；串行量级 ≈ {serial_x4:.1} ms"),
    );
    rep.record(
        "X4.epoch-spread",
        GROUP,
        "任务完成时间差（首完成 → 末完成）",
        "ms",
        vec![spread_ms],
        "交错生效 ≈ 单次耗时；首任务独占则 ≈ 任务数 × 单次",
    );
    rep.budget(
        "X4.epoch-spread",
        "epoch 让出必须保证任务交错（完成时间差 < 单次耗时）",
        spread_ms,
        single_ms,
        "ms",
        Cmp::Less,
    );

    // fuel 硬顶：小预算 + 无让出 CPU 循环 → 快速 trap（生产看门狗形态）。
    // trap 判定用 `Trap::OutOfFuel` 类型（错误 Display 顶层是 wasm backtrace，
    // 文案在 cause 链里，字符串匹配不可靠）
    let mut config = Config::new();
    config.consume_fuel(true);
    let engine = Engine::new(&config)?;
    let mut store = Store::new(&engine, ());
    let module = Module::new(&engine, WAT_SPIN)?;
    let instance = wasmtime::Linker::new(&engine).instantiate(&mut store, &module)?;
    let spin = instance.get_typed_func::<i32, i32>(&mut store, "spin")?;
    store.set_fuel(X4_TRAP_FUEL)?;
    let started = Instant::now();
    let trap_error = spin.call(&mut store, i32::MAX).err();
    let trap_ms = started.elapsed().as_secs_f64() * 1000.0;
    let is_fuel_trap = trap_error
        .as_ref()
        .and_then(|e| e.downcast_ref::<wasmtime::Trap>())
        .is_some_and(|t| matches!(t, wasmtime::Trap::OutOfFuel));

    anyhow::ensure!(
        is_fuel_trap,
        "X4 fuel 耗尽应产生 OutOfFuel trap，实际: {:?}",
        trap_error.as_ref().map(|e| e.to_string())
    );
    rep.record(
        "X4.fuel-trap",
        GROUP,
        "fuel 耗尽 trap",
        "ms",
        vec![trap_ms],
        &format!("预算 {X4_TRAP_FUEL}；trap 判定为 OutOfFuel（类型级，非字符串匹配）"),
    );
    rep.budget(
        "X4.fuel-trap",
        "fuel 看门狗必须快速拦截死循环（< 100 ms）",
        trap_ms,
        100.0,
        "ms",
        Cmp::Less,
    );
    Ok(())
}

// ==================== X5 · 同实例并发 guest 任务 ====================

/// X5 同一实例上的并发 guest 任务数
const X5_TASKS: usize = 8;
/// X5 每任务宿主 sleep 时长
const X5_SLEEP_MS: u64 = 100;

/// X5：组件并发 API 下，**同一实例**的多个 guest 任务交错执行。
///
/// `call` / `call_async` 要求独占 `&mut Store`（同实例天然串行）；CM Async
/// ABI（stackless）走另一条门：`Store::run_concurrent` 事件循环 + `call_concurrent`
/// 把每次调用登记为 store 内的 guest task，宿主导入 await 期间任务交错。
/// 若 8 个任务各 sleep 100 ms 而总耗时 ≈ 100 ms，即同实例并发为真。
async fn x5_same_instance_concurrency(rep: &mut Report) -> anyhow::Result<()> {
    let mut config = Config::new();
    config.wasm_component_model_async(true);
    config.concurrency_support(true); // component-model-async feature 下默认开；显式声明以 fail-visible
    let engine = Engine::new(&config)?;
    let component = Component::new(&engine, WAT_CM_WORK)?;

    let mut linker = Linker::new(&engine);
    linker.root().func_wrap_concurrent("sleep", |_, ()| {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(X5_SLEEP_MS)).await;
            wasmtime::error::Ok(())
        })
    })?;

    let mut store = Store::new(&engine, ());
    let instance = linker.instantiate_async(&mut store, &component).await?;
    let work = instance.get_typed_func::<(), ()>(&mut store, "work")?;

    let started = Instant::now();
    let wall_ms = store
        .run_concurrent(async move |accessor| -> AnyhowResult<f64> {
            let mut futures = Vec::with_capacity(X5_TASKS);
            for _ in 0..X5_TASKS {
                futures.push(work.call_concurrent(accessor, ()));
            }
            let results = join_all(futures).await;
            for result in &results {
                result
                    .as_ref()
                    .map_err(|e| anyhow::anyhow!("X5 任务失败: {e:#}"))?;
            }
            anyhow::Ok(started.elapsed().as_secs_f64() * 1000.0)
        })
        .await
        .map_err(|e| anyhow::anyhow!("X5 run_concurrent 失败: {e:#}"))??;

    let theoretical_serial = (X5_TASKS as u64 * X5_SLEEP_MS) as f64;
    let ratio = wall_ms / theoretical_serial.max(1e-9);

    rep.record(
        "X5.wall",
        GROUP,
        &format!("同实例 {X5_TASKS} 个 guest 任务并发总耗时"),
        "ms",
        vec![wall_ms],
        &format!("每任务 sleep {X5_SLEEP_MS} ms；理论串行 {theoretical_serial:.0} ms"),
    );
    rep.record(
        "X5.wall-vs-serial",
        GROUP,
        "同实例并发总耗时 / 理论串行",
        "×",
        vec![ratio],
        "≈ 1/任务数 = 完全交错；≈ 1 = 串行",
    );
    rep.budget(
        "X5.wall-vs-serial",
        "同实例 guest 任务必须交错（总耗时 < 理论串行一半）",
        ratio,
        0.5,
        "×",
        Cmp::Less,
    );
    Ok(())
}

// ==================== 统计助手 ====================

fn median(samples: &[f64]) -> f64 {
    if samples.is_empty() {
        return f64::NAN;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    sorted[sorted.len() / 2]
}

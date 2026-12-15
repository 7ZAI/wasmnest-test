//! worker 调度器性能基准（W 组）。
//!
//! 被测物是 wasm-core 的真实 worker 调度器，经生产同形 `PluginHost` 驱动：
//! 主插件夹具调 `host-worker.submit(worker, input)`，worker 在独立线程 + 独立
//! Store 里执行 `run(input) -> output`，终态经 `events-worker.on-worker-event`
//! 回到主插件。与 `wasm_async`（绕过 PluginHost 的引擎原语）互补：W 组量的是
//! **生产 worker 链路的调度、拷贝与投递成本**。
//!
//! 分组：
//! - **W1 受理**：`worker.submit` 命令往返（返回 jobId 即受理，不含执行）；
//! - **W2 / W3 数据面**：输入 / 输出尺寸扫描（0 B ~ 1 MiB），量 worker ↔ 主插件
//!   的 JSON 字符串传输成本（每次至少 4-5 次 UTF-8 拷贝，见 wasm-core
//!   `manager/worker.rs` 的拷贝路径）；
//! - **W4 空载**：最小 job 的端到端耗时与 `run` 本体耗时；
//! - **W5 单插件吞吐**：1 / 2 / 4 并发（单插件并发上限 4）的 jobs/s；
//! - **W6 全局吞吐**：两个 worker 声明插件各 4 并发，压满宿主全局 8 位；
//! - **W7 持续吞吐**：4 并发连续 2 s 波次，量稳定负载下的吞吐与最差波次。
//!
//! 口径：`e2e` = submit → 主插件收到终态事件（含排队、实例化、执行、投递与
//! 事件轮询粒度）；`run` = 调度器 `duration_us_total` 增量（仅 `run` 本体，
//! 不含编译 / 实例化 / 投递）。两者差值即调度与投递开销。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::report::{micros, Cmp, Report};
use crate::support::worker_env::{self, WorkerBenchEnv, MAIN_ID, PEER_ID};

/// W 组报告标签
const GROUP: &str = "W worker";
/// 单 job 超时（含首次组件编译；冒烟已把冷编译挡在样本外，正常远低于此）
const JOB_TIMEOUT: Duration = Duration::from_secs(120);
/// W1 至少采集的提交样本数（`--iters` 默认 full=5 / 冒烟=1 时样本太少）
const SUBMIT_SAMPLES: usize = 8;
/// 数据面尺寸档（字节）：1 MiB 输入上限内留出 JSON 外壳余量
const PAYLOAD_SIZES: [usize; 6] = [0, 1024, 16 * 1024, 64 * 1024, 256 * 1024, 1_048_000];
/// W5 每档总 job 数（分成并发波次）
const THROUGHPUT_BATCH: usize = 32;
/// W6 每个插件每批提交数（两插件合计 = 全局并发 8）
const GLOBAL_PER_PLUGIN: usize = 4;
/// W7 持续窗口（秒）与窗口内并发
const SUSTAINED_WINDOW_SECS: f64 = 2.0;
const SUSTAINED_CONCURRENCY: usize = 4;

struct Scenario {
    id: &'static str,
    group: &'static str,
    title: &'static str,
    smoke: bool,
}

fn all() -> Vec<Scenario> {
    vec![
        Scenario {
            id: "W1",
            group: "W",
            title: "worker.submit 受理往返",
            smoke: true,
        },
        Scenario {
            id: "W2",
            group: "W",
            title: "worker↔app 输入数据面（0 B ~ 1 MiB）",
            smoke: false,
        },
        Scenario {
            id: "W3",
            group: "W",
            title: "worker→app 输出数据面（0 B ~ 1 MiB）",
            smoke: false,
        },
        Scenario {
            id: "W4",
            group: "W",
            title: "空载 job 端到端与 run 本体",
            smoke: true,
        },
        Scenario {
            id: "W5",
            group: "W",
            title: "单插件并发吞吐（1/2/4）",
            smoke: false,
        },
        Scenario {
            id: "W6",
            group: "W",
            title: "双插件全局并发吞吐（8）",
            smoke: false,
        },
        Scenario {
            id: "W7",
            group: "W",
            title: "持续吞吐（4 并发 × 2 s）",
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
    // 精确点名（`--group W2`）允许冒烟模式单跑非冒烟场景；组过滤（`--group W`）
    // 仍只跑冒烟子集，避免一次点名把整个 W 组拖进来
    let named = |id: &str| group_filter.is_some_and(|value| id.eq_ignore_ascii_case(value));
    let selected: Vec<Scenario> = all()
        .into_iter()
        .filter(|s| match group_filter {
            None => true,
            Some(g) => s.group.eq_ignore_ascii_case(g) || s.id.contains(g),
        })
        .filter(|s| full || s.smoke || named(s.id))
        .collect();

    if selected.is_empty() {
        println!("[worker] 无匹配场景（group={group_filter:?}, full={full}）");
        return Ok(());
    }

    let env = worker_env::build_env(full).await?;
    println!("[worker] 环境就绪：{}", env.describe());

    macro_rules! scenario {
        ($id:literal, $future:expr) => {
            if selected.iter().any(|s| s.id == $id) {
                let t0 = Instant::now();
                match $future.await {
                    Ok(()) => {}
                    Err(e) => {
                        eprintln!("[worker] 场景 {} 失败: {e:#}", $id);
                        rep.failures.push(format!("{}: {e:#}", $id));
                    }
                }
                println!(
                    "[worker] ── {} 完成（{:.0} ms）",
                    $id,
                    t0.elapsed().as_secs_f64() * 1e3
                );
            }
        };
    }

    scenario!("W1", w1_submit(&env, iters, rep));
    scenario!("W2", w2_input_payload(&env, iters, rep));
    scenario!("W3", w3_output_payload(&env, iters, rep));
    scenario!("W4", w4_idle_latency(&env, iters, rep));
    scenario!("W5", w5_concurrency(&env, iters, rep));
    scenario!("W6", w6_global_concurrency(&env, iters, rep));
    scenario!("W7", w7_sustained(&env, iters, rep));

    env.shutdown().await;
    Ok(())
}

// ==================== 测量原语 ====================

/// 单个 job 的一次完整测量
struct JobSample {
    /// `worker.submit` 命令往返（受理）
    submit_us: f64,
    /// submit → 主插件收到终态事件
    e2e_us: f64,
    /// 调度器记录的 `run` 本体重（不含实例化 / 投递）
    run_us: f64,
    /// 终态事件里 worker 返回的 JSON 字符串
    output: String,
}

/// 串行执行一个 job：先等调度器执行完成（本地计数），再等事件可读（投递完成）
async fn run_single_job(
    env: &WorkerBenchEnv,
    plugin_id: &str,
    input: String,
) -> anyhow::Result<JobSample> {
    let before = env.snapshot();
    let started = Instant::now();
    let (job_id, submit_duration) = env.submit(plugin_id, &input).await?;
    let completed = env.wait_completed(&before, 1, JOB_TIMEOUT).await?;
    let events = env
        .wait_for_jobs(&[(plugin_id.to_string(), job_id.clone())], JOB_TIMEOUT)
        .await?;
    let e2e_us = micros(started.elapsed());
    let event = events
        .get(&job_id)
        .ok_or_else(|| anyhow::anyhow!("终态事件缺失: {job_id}"))?;
    anyhow::ensure!(
        event["state"] == "succeeded",
        "job {job_id} 未成功: {event}"
    );
    Ok(JobSample {
        submit_us: micros(submit_duration),
        e2e_us,
        run_us: completed
            .duration_us_total
            .saturating_sub(before.duration_us_total) as f64,
        output: event["output"].as_str().unwrap_or_default().to_string(),
    })
}

/// 提交 `count` 个 job 并返回 `(plugin_id, jobId)` 清单（不等待）
async fn submit_jobs(
    env: &WorkerBenchEnv,
    plugin_id: &str,
    input: &str,
    count: usize,
) -> anyhow::Result<Vec<(String, String)>> {
    let mut jobs = Vec::with_capacity(count);
    for _ in 0..count {
        let (job_id, _) = env.submit(plugin_id, input).await?;
        jobs.push((plugin_id.to_string(), job_id));
    }
    Ok(jobs)
}

/// 执行一轮多插件并发波次并校验全部成功
async fn run_wave(
    env: &WorkerBenchEnv,
    assignments: &[(&str, usize)],
    input: &str,
) -> anyhow::Result<()> {
    let mut jobs = Vec::new();
    for (plugin_id, count) in assignments {
        jobs.extend(submit_jobs(env, plugin_id, input, *count).await?);
    }
    let events = env.wait_for_jobs(&jobs, JOB_TIMEOUT).await?;
    ensure_succeeded(&events)
}

fn ensure_succeeded(events: &HashMap<String, Value>) -> anyhow::Result<()> {
    for (job_id, event) in events {
        anyhow::ensure!(
            event["state"] == "succeeded",
            "job {job_id} 未成功: {event}"
        );
    }
    Ok(())
}

fn assert_echo_len(output: &str, expected: usize) -> anyhow::Result<()> {
    let value: Value = serde_json::from_str(output)
        .map_err(|e| anyhow::anyhow!("worker 输出不是 JSON: {e}; {output}"))?;
    let got = value
        .get("echo")
        .and_then(Value::as_str)
        .map(str::len)
        .unwrap_or(0);
    anyhow::ensure!(got == expected, "echo 回显长度不符: {got} != {expected}");
    Ok(())
}

fn assert_output_text_len(output: &str, expected: usize) -> anyhow::Result<()> {
    let value: Value = serde_json::from_str(output)
        .map_err(|e| anyhow::anyhow!("worker 输出不是 JSON: {e}; {output}"))?;
    let got = value
        .get("text")
        .and_then(Value::as_str)
        .map(str::len)
        .unwrap_or(0);
    anyhow::ensure!(got == expected, "输出文本长度不符: {got} != {expected}");
    Ok(())
}

fn median(samples: &[f64]) -> f64 {
    if samples.is_empty() {
        return f64::NAN;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    sorted[sorted.len() / 2]
}

// ==================== W1 · 提交受理 ====================

/// W1：连续提交小 job，只量 `worker.submit` 命令往返
///
/// 受理路径在 guest 调用栈内同步完成：权限门 → 声明查找 → 输入上限校验 →
/// 入队 → 尝试起 job 线程 → 返回 jobId。执行与投递不在本级样本内。
async fn w1_submit(env: &WorkerBenchEnv, iters: usize, rep: &mut Report) -> anyhow::Result<()> {
    let rounds = iters.max(SUBMIT_SAMPLES);
    let input = json!({ "op": "echo", "text": "submit-probe" }).to_string();

    // 预热：首次 submit 会连带 worker 组件编译，不能算进受理样本
    run_single_job(env, MAIN_ID, input.clone()).await?;

    let mut submit_samples = Vec::with_capacity(rounds);
    let mut jobs = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let (job_id, duration) = env.submit(MAIN_ID, &input).await?;
        submit_samples.push(micros(duration));
        jobs.push((MAIN_ID.to_string(), job_id));
    }
    let events = env.wait_for_jobs(&jobs, JOB_TIMEOUT).await?;
    anyhow::ensure!(
        events.len() == jobs.len(),
        "W1 终态事件数不符: {} != {}",
        events.len(),
        jobs.len()
    );
    ensure_succeeded(&events)?;

    let median = median(&submit_samples);
    rep.record(
        "W1.submit",
        GROUP,
        "worker.submit 受理往返",
        "µs",
        submit_samples,
        &format!("{rounds} 次连续提交；返回 jobId 即受理，不含执行"),
    );
    rep.budget(
        "W1",
        "提交受理不得数量级变慢",
        median,
        5_000.0,
        "µs",
        Cmp::Less,
    );
    Ok(())
}

// ==================== W2 · 输入数据面 ====================

/// W2：固定小输出、扫描输入尺寸——量 app → worker 方向的传输成本
///
/// worker 收到的 `input` 是 JSON 字符串，主插件 `invoke_command` 的 args 也是
/// JSON 字符串：同一份载荷在主插件解析前、submit 参数化后、worker run 入参处
/// 至少各发生一次 UTF-8 拷贝。输入越大，`e2e − run` 的差值越能暴露传输面。
async fn w2_input_payload(
    env: &WorkerBenchEnv,
    iters: usize,
    rep: &mut Report,
) -> anyhow::Result<()> {
    let repeats = iters.max(1);
    for &bytes in &PAYLOAD_SIZES {
        let input = json!({ "op": "echo", "text": "x".repeat(bytes) }).to_string();
        let input_len = input.len() as f64;

        let warmup = run_single_job(env, MAIN_ID, input.clone()).await?;
        assert_echo_len(&warmup.output, bytes)?;

        let mut e2e = Vec::with_capacity(repeats);
        let mut run = Vec::with_capacity(repeats);
        let mut per_byte = Vec::with_capacity(repeats);
        let mut overhead = Vec::with_capacity(repeats);
        for _ in 0..repeats {
            let sample = run_single_job(env, MAIN_ID, input.clone()).await?;
            assert_echo_len(&sample.output, bytes)?;
            e2e.push(sample.e2e_us);
            run.push(sample.run_us);
            if bytes > 0 {
                per_byte.push(sample.e2e_us * 1_000.0 / input_len);
            }
            overhead.push((sample.e2e_us - sample.run_us).max(0.0));
        }

        let e2e_median = median(&e2e);
        rep.record(
            &format!("W2.e2e-{bytes}"),
            GROUP,
            &format!("输入 {bytes} B 端到端"),
            "µs",
            e2e,
            "submit→终态事件可读（含排队 / 实例化 / 执行 / 投递）",
        );
        rep.record(
            &format!("W2.run-{bytes}"),
            GROUP,
            &format!("输入 {bytes} B run 本体"),
            "µs",
            run,
            "调度器 duration_us_total 增量（不含实例化与投递）",
        );
        if !per_byte.is_empty() {
            rep.record(
                &format!("W2.ns-per-byte-{bytes}"),
                GROUP,
                &format!("输入 {bytes} B 每字节成本"),
                "ns/B",
                per_byte,
                "端到端耗时 ÷ 输入 JSON 字节数",
            );
        }
        rep.record(
            &format!("W2.overhead-{bytes}"),
            GROUP,
            &format!("输入 {bytes} B 调度+投递"),
            "µs",
            overhead,
            "端到端 − run 本体（含轮询粒度）",
        );

        if bytes == 0 {
            rep.budget(
                "W2.e2e-zero",
                "空输入端到端不得数量级变慢",
                e2e_median,
                100_000.0,
                "µs",
                Cmp::Less,
            );
        }
        if bytes == *PAYLOAD_SIZES.last().expect("尺寸档非空") {
            rep.budget(
                "W2.e2e-max",
                "1 MiB 输入端到端不得数量级变慢",
                e2e_median,
                500_000.0,
                "µs",
                Cmp::Less,
            );
        }
    }
    Ok(())
}

// ==================== W3 · 输出数据面 ====================

/// W3：固定小输入、扫描输出尺寸——量 worker → app 方向的传输成本
///
/// 输出经 `Finished::event` 包成 JSON → 投递线程 → `on-worker-event`（WIT string）
/// → 夹具静态缓冲 → `worker.events` 命令再序列化回传。大输出在每一步都至少
/// 产生一次拷贝，是「worker 直接回传数据」的主要开销面。
async fn w3_output_payload(
    env: &WorkerBenchEnv,
    iters: usize,
    rep: &mut Report,
) -> anyhow::Result<()> {
    let repeats = iters.max(1);
    for &bytes in &PAYLOAD_SIZES {
        let input = json!({ "op": "big-output", "n": bytes }).to_string();

        let warmup = run_single_job(env, MAIN_ID, input.clone()).await?;
        assert_output_text_len(&warmup.output, bytes)?;

        let mut e2e = Vec::with_capacity(repeats);
        let mut run = Vec::with_capacity(repeats);
        let mut per_byte = Vec::with_capacity(repeats);
        let mut overhead = Vec::with_capacity(repeats);
        for _ in 0..repeats {
            let sample = run_single_job(env, MAIN_ID, input.clone()).await?;
            assert_output_text_len(&sample.output, bytes)?;
            e2e.push(sample.e2e_us);
            run.push(sample.run_us);
            if bytes > 0 {
                per_byte.push(sample.e2e_us * 1_000.0 / bytes as f64);
            }
            overhead.push((sample.e2e_us - sample.run_us).max(0.0));
        }

        let e2e_median = median(&e2e);
        rep.record(
            &format!("W3.e2e-{bytes}"),
            GROUP,
            &format!("输出 {bytes} B 端到端"),
            "µs",
            e2e,
            "submit→终态事件可读（含执行 / 投递 / events 取回）",
        );
        rep.record(
            &format!("W3.run-{bytes}"),
            GROUP,
            &format!("输出 {bytes} B run 本体"),
            "µs",
            run,
            "调度器 duration_us_total 增量（含 worker 侧序列化）",
        );
        if !per_byte.is_empty() {
            rep.record(
                &format!("W3.ns-per-byte-{bytes}"),
                GROUP,
                &format!("输出 {bytes} B 每字节成本"),
                "ns/B",
                per_byte,
                "端到端耗时 ÷ 输出文本字节数",
            );
        }
        rep.record(
            &format!("W3.overhead-{bytes}"),
            GROUP,
            &format!("输出 {bytes} B 调度+投递"),
            "µs",
            overhead,
            "端到端 − run 本体（含事件序列化与轮询粒度）",
        );

        if bytes == *PAYLOAD_SIZES.last().expect("尺寸档非空") {
            rep.budget(
                "W3.e2e-max",
                "1 MiB 输出端到端不得数量级变慢",
                e2e_median,
                500_000.0,
                "µs",
                Cmp::Less,
            );
        }
    }
    Ok(())
}

// ==================== W4 · 空载端到端 ====================

/// W4：最小 job 的端到端与 run 本体（冒烟主链）
async fn w4_idle_latency(
    env: &WorkerBenchEnv,
    iters: usize,
    rep: &mut Report,
) -> anyhow::Result<()> {
    let repeats = iters.max(3);
    let input = json!({ "op": "echo", "text": "x" }).to_string();

    run_single_job(env, MAIN_ID, input.clone()).await?;

    let mut e2e = Vec::with_capacity(repeats);
    let mut run = Vec::with_capacity(repeats);
    let mut submit = Vec::with_capacity(repeats);
    for _ in 0..repeats {
        let sample = run_single_job(env, MAIN_ID, input.clone()).await?;
        assert_echo_len(&sample.output, 1)?;
        e2e.push(sample.e2e_us);
        run.push(sample.run_us);
        submit.push(sample.submit_us);
    }

    let e2e_median = median(&e2e);
    rep.record(
        "W4.e2e",
        GROUP,
        "空载 job 端到端",
        "µs",
        e2e,
        "submit→终态事件可读",
    );
    rep.record(
        "W4.run",
        GROUP,
        "空载 job run 本体",
        "µs",
        run,
        "调度器 duration_us_total 增量",
    );
    rep.record(
        "W4.submit",
        GROUP,
        "空载 job 提交受理",
        "µs",
        submit,
        "仅 worker.submit 往返",
    );
    rep.budget(
        "W4.e2e",
        "空载 job 端到端不得数量级变慢",
        e2e_median,
        100_000.0,
        "µs",
        Cmp::Less,
    );
    Ok(())
}

// ==================== W5 · 单插件并发吞吐 ====================

/// W5：单插件 1 / 2 / 4 并发的批吞吐
///
/// 每轮把 `THROUGHPUT_BATCH` 个 job 按并发度分成波次（波内同时提交、等全部
/// 终态），量「宿主跑 worker」的稳定吞吐。1 档是串行下界，4 档触到单插件
/// 并发上限（`PLUGIN_WORKER_MAX_CONCURRENT_PER_PLUGIN`）。
async fn w5_concurrency(
    env: &WorkerBenchEnv,
    iters: usize,
    rep: &mut Report,
) -> anyhow::Result<()> {
    let input = json!({ "op": "echo", "text": "throughput" }).to_string();

    // 预热：单插件 4 并发一批（含 worker 组件热编译路径）
    run_wave(env, &[(MAIN_ID, 4)], &input).await?;

    for &concurrency in &[1usize, 2, 4] {
        let mut throughput = Vec::with_capacity(iters.max(1));
        let mut batch_ms = Vec::with_capacity(iters.max(1));
        for _ in 0..iters.max(1) {
            let started = Instant::now();
            let mut remaining = THROUGHPUT_BATCH;
            while remaining > 0 {
                let wave = concurrency.min(remaining);
                let jobs = submit_jobs(env, MAIN_ID, &input, wave).await?;
                let events = env.wait_for_jobs(&jobs, JOB_TIMEOUT).await?;
                ensure_succeeded(&events)?;
                remaining -= wave;
            }
            let elapsed = started.elapsed();
            throughput.push(THROUGHPUT_BATCH as f64 / elapsed.as_secs_f64().max(1e-9));
            batch_ms.push(micros(elapsed) / 1_000.0);
        }

        let throughput_median = median(&throughput);
        rep.record(
            &format!("W5.throughput-c{concurrency}"),
            GROUP,
            &format!("单插件 {concurrency} 并发吞吐"),
            "jobs/s",
            throughput,
            &format!("{THROUGHPUT_BATCH} job 批完成口径"),
        );
        rep.record(
            &format!("W5.batch-ms-c{concurrency}"),
            GROUP,
            &format!("单插件 {concurrency} 并发批耗时"),
            "ms",
            batch_ms,
            &format!("{THROUGHPUT_BATCH} job 全部完成"),
        );
        if concurrency == 4 {
            rep.budget(
                "W5.throughput-c4",
                "单插件 4 并发吞吐不得数量级塌陷",
                throughput_median,
                20.0,
                "jobs/s",
                Cmp::Greater,
            );
        }
    }
    Ok(())
}

// ==================== W6 · 双插件全局并发吞吐 ====================

/// W6：两个 worker 声明插件各 4 并发——压满宿主全局 8 并发位
///
/// 单插件的 per-plugin 上限是 4，只有一个属主时全局 8 位永远用不满；worker
/// 私属于声明插件，所以必须摆第二个属主才能回答「宿主整体能同时跑多少 worker」。
/// 用固定 10 ms 的 `spin` job 让 `running` 在提交后可被稳定观测，吞吐是饱和值。
async fn w6_global_concurrency(
    env: &WorkerBenchEnv,
    iters: usize,
    rep: &mut Report,
) -> anyhow::Result<()> {
    let input = json!({ "op": "spin", "ms": 10 }).to_string();

    // 预热两个属主的 worker 路径（PEER 的 worker 组件首次触达会编译）
    run_wave(
        env,
        &[(MAIN_ID, GLOBAL_PER_PLUGIN), (PEER_ID, GLOBAL_PER_PLUGIN)],
        &input,
    )
    .await?;

    let per_plugin_total = THROUGHPUT_BATCH / 2;
    let mut throughput = Vec::with_capacity(iters.max(1));
    let mut running_peaks = Vec::with_capacity(iters.max(1));
    for _ in 0..iters.max(1) {
        let started = Instant::now();
        let mut peak = 0u64;
        let mut remaining = per_plugin_total;
        while remaining > 0 {
            let wave = GLOBAL_PER_PLUGIN.min(remaining);
            let mut jobs = submit_jobs(env, MAIN_ID, &input, wave).await?;
            jobs.extend(submit_jobs(env, PEER_ID, &input, wave).await?);
            // submit 返回时 pump 已占好并发位：此刻的 running 就是实际并行度
            peak = peak.max(env.snapshot().running);
            let events = env.wait_for_jobs(&jobs, JOB_TIMEOUT).await?;
            ensure_succeeded(&events)?;
            remaining -= wave;
        }
        let elapsed = started.elapsed();
        throughput.push(THROUGHPUT_BATCH as f64 / elapsed.as_secs_f64().max(1e-9));
        running_peaks.push(peak as f64);
    }

    let peak_median = median(&running_peaks);
    let throughput_median = median(&throughput);
    rep.record(
        "W6.throughput",
        GROUP,
        "双插件全局吞吐（8 并发）",
        "jobs/s",
        throughput,
        "两插件各 4 并发；每 job 固定 spin 10 ms",
    );
    rep.record(
        "W6.running-peak",
        GROUP,
        "调度器并行峰值",
        "个",
        running_peaks,
        "提交后立即读 snapshot.running；全局上限 8",
    );
    rep.budget(
        "W6.running-peak",
        "双插件必须压满全局 8 并发位",
        peak_median,
        7.5,
        "个",
        Cmp::Greater,
    );
    rep.budget(
        "W6.throughput",
        "双插件全局吞吐不得数量级塌陷",
        throughput_median,
        20.0,
        "jobs/s",
        Cmp::Greater,
    );
    Ok(())
}

// ==================== W7 · 持续吞吐 ====================

/// W7：单插件 4 并发持续 2 s 波次（`--iters` = 窗口数）
///
/// 与 W5 的固定批不同，窗口内背靠背连发，量时间维度上的稳定吞吐与最差波次；
/// 与 boundary S5 的持续负载同口径，但被测物是 worker 调度链路。
async fn w7_sustained(env: &WorkerBenchEnv, iters: usize, rep: &mut Report) -> anyhow::Result<()> {
    let input = json!({ "op": "echo", "text": "sustained" }).to_string();

    run_wave(env, &[(MAIN_ID, SUSTAINED_CONCURRENCY)], &input).await?;

    let windows = iters.max(1);
    let mut throughput = Vec::with_capacity(windows);
    let mut wave_ms: Vec<f64> = Vec::new();
    let mut total_jobs = 0usize;
    let mut failures = 0usize;

    for _ in 0..windows {
        let window_start = Instant::now();
        let mut completed = 0usize;
        while window_start.elapsed().as_secs_f64() < SUSTAINED_WINDOW_SECS {
            let wave_start = Instant::now();
            let jobs = submit_jobs(env, MAIN_ID, &input, SUSTAINED_CONCURRENCY).await?;
            let events = env.wait_for_jobs(&jobs, JOB_TIMEOUT).await?;
            for event in events.values() {
                if event["state"] == "succeeded" {
                    completed += 1;
                } else {
                    failures += 1;
                }
            }
            wave_ms.push(micros(wave_start.elapsed()) / 1_000.0);
        }
        let elapsed = window_start.elapsed().as_secs_f64().max(1e-9);
        total_jobs += completed;
        throughput.push(completed as f64 / elapsed);
    }

    let throughput_min = throughput.iter().cloned().fold(f64::NAN, f64::min);
    let wave_max = wave_ms.iter().cloned().fold(0.0f64, f64::max);
    rep.record(
        "W7.jobs",
        GROUP,
        "持续窗口完成 job 数",
        "个",
        vec![total_jobs as f64],
        &format!("{windows} 轮 × {SUSTAINED_WINDOW_SECS} s × {SUSTAINED_CONCURRENCY} 并发"),
    );
    rep.record(
        "W7.throughput",
        GROUP,
        "持续吞吐",
        "jobs/s",
        throughput,
        "每窗口实测吞吐；门限是数量级下限",
    );
    rep.record(
        "W7.wave-max",
        GROUP,
        "最差波次耗时",
        "ms",
        vec![wave_max],
        "4 个 job 全部完成；卡顿观察值",
    );
    rep.budget(
        "W7.failures",
        "持续负载不得失败",
        failures as f64,
        1.0,
        "个",
        Cmp::Less,
    );
    rep.budget(
        "W7.throughput",
        "持续吞吐不得数量级塌陷",
        throughput_min,
        20.0,
        "jobs/s",
        Cmp::Greater,
    );
    Ok(())
}

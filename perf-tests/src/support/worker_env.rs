//! worker 基准 harness · 环境与测量支撑
//!
//! 职责：
//! 1. 编译 wasm-core 自持的 worker 夹具（wasm32-wasip2）：主插件（导入
//!    `host-worker`、导出 `events-worker`）与 worker 本体（零宿主 import，仅 WASI）；
//! 2. 把产物摆成**两个插件属主**——单插件并发上限 4、宿主全局上限 8，只有双属主
//!    才能把全局并发位压满（worker 私属于声明插件，不能跨插件 submit）；
//! 3. 提供 `submit` / 终态事件等待 / 调度器快照三个取数入口。
//!
//! 为什么不在本仓另写一份 worker 夹具：worker 契约（`wit/worker.wit`）与主插件
//! 契约（`wit/core.wit`）是能力仓的真源；复用 wasm-core 自持夹具，测到的才是生产
//! 同一份 WIT 形状（JSON in / JSON out、`events-worker` 回调、1 MiB 上限）。
//! 两个插件目录只改清单 id，worker 是同一份产物的两个副本（编译缓存按路径键控，
//! 各自首次触达会编译一次——预热把这条冷路径挡在样本外）。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use wasmnest_desktop_lib::wasm_core::PluginHost;
use wasmnest_wasm_core::manager::worker::WorkerStats;

/// 主实例插件 id（发压方 1）
pub const MAIN_ID: &str = "com.wasmnest.worker-bench";
/// 对端实例插件 id（发压方 2；测全局并发位用）
pub const PEER_ID: &str = "com.wasmnest.worker-bench.peer";
/// manifest `workers[].name`（host-worker.submit 的寻址键）
pub const WORKER_NAME: &str = "echo-worker";

/// worker wasm 在插件包 `worker/` 下的文件名
const WORKER_FILE: &str = "guest.wasm";
/// 主插件夹具产物名（cdylib 产物 = 包名下划线形式）
const MAIN_LIB: &str = "wasmnest_fixture_worker_main";
/// worker 夹具产物名
const GUEST_LIB: &str = "wasmnest_fixture_worker_guest";
/// worker 夹具目标三元组（wasip2 组件；与 wasm-core 自持夹具一致）
const WASM_TARGET: &str = "wasm32-wasip2";
/// 夹具产物 profile（夹具自身 `[profile.release]` 为 `opt-level="s" / lto=true`）
const WASM_PROFILE: &str = "release";

/// 基准环境：worker 声明插件 ×2 + 临时目录
pub struct WorkerBenchEnv {
    host: Arc<PluginHost>,
    temp_root: PathBuf,
}

impl WorkerBenchEnv {
    /// 场景执行期的自述（报告头部用）
    pub fn describe(&self) -> String {
        format!(
            "worker 主插件 {MAIN_ID} ×2（含 {PEER_ID}），worker={WORKER_NAME}（wasip2 夹具），临时根 {}",
            self.temp_root.display()
        )
    }

    /// 宿主句柄
    pub fn host(&self) -> Arc<PluginHost> {
        Arc::clone(&self.host)
    }

    /// 经生产同形命令面下发一条命令（`invoke_rust_command`）
    pub async fn call(&self, plugin_id: &str, command: &str, args: Value) -> anyhow::Result<Value> {
        self.host
            .invoke_rust_command(plugin_id, command, args)
            .await
            .map_err(|e| anyhow::anyhow!("invoke {plugin_id}/{command} 失败: {e}"))
    }

    /// 提交一个 worker job（只测受理路径：submit 返回 job id，不等执行）
    pub async fn submit(&self, plugin_id: &str, input: &str) -> anyhow::Result<(String, Duration)> {
        let started = Instant::now();
        let value = self
            .call(
                plugin_id,
                "worker.submit",
                json!({ "worker": WORKER_NAME, "input": input }),
            )
            .await?;
        let elapsed = started.elapsed();
        let job_id = value
            .get("jobId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| anyhow::anyhow!("worker.submit 未返回 jobId: {value}"))?
            .to_string();
        Ok((job_id, elapsed))
    }

    /// 调度器计数快照（吞吐 / 燃料 / 内存峰值的公共数据源）
    pub fn snapshot(&self) -> WorkerStats {
        self.host.wasm_runtime().workers().snapshot()
    }

    /// 取走并清空某个插件已收到的终态事件（原始 JSON 字符串 → Value）
    pub async fn drain_events(&self, plugin_id: &str) -> anyhow::Result<Vec<Value>> {
        let value = self.call(plugin_id, "worker.events", json!({})).await?;
        let raw_events = value
            .get("events")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut events = Vec::with_capacity(raw_events.len());
        for raw in raw_events {
            let raw = raw
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("worker 事件不是字符串: {raw}"))?;
            events.push(
                serde_json::from_str(raw)
                    .map_err(|e| anyhow::anyhow!("worker 事件不是 JSON: {e}; {raw}"))?,
            );
        }
        Ok(events)
    }

    /// 轮询各插件终态事件直到 `wanted` 全部到达（按 jobId 对齐，超时报未到清单）
    pub async fn wait_for_jobs(
        &self,
        wanted: &[(String, String)],
        timeout: Duration,
    ) -> anyhow::Result<HashMap<String, Value>> {
        let mut plugins: Vec<&str> = wanted.iter().map(|(plugin, _)| plugin.as_str()).collect();
        plugins.sort_unstable();
        plugins.dedup();

        let mut pending: HashSet<String> = wanted.iter().map(|(_, job)| job.clone()).collect();
        let mut collected = HashMap::new();
        let deadline = Instant::now() + timeout;
        let mut spins = 0u32;
        loop {
            for plugin in &plugins {
                for event in self.drain_events(plugin).await? {
                    let Some(job_id) = event.get("jobId").and_then(Value::as_str) else {
                        continue;
                    };
                    if pending.remove(job_id) {
                        collected.insert(job_id.to_string(), event);
                    }
                }
            }
            if pending.is_empty() {
                return Ok(collected);
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "等待 worker 终态超时：{} 个 job 未到 {:?}",
                pending.len(),
                pending
            );
            // 前几轮 yields（小 job 通常数百微秒内交付），之后退到短睡眠避免空转
            spins += 1;
            if spins <= 32 {
                tokio::task::yield_now().await;
            } else {
                tokio::time::sleep(Duration::from_micros(500)).await;
            }
        }
    }

    /// 等待调度器累计终态数（succeeded + failed + canceled）相对基线增加 `expect`
    ///
    /// 只读本地原子计数，不占主插件命令面；用于把「worker 执行完成」与「终态事件
    /// 投递到主插件」两个阶段分开计时。
    pub async fn wait_completed(
        &self,
        baseline: &WorkerStats,
        expect: u64,
        timeout: Duration,
    ) -> anyhow::Result<WorkerStats> {
        let start_total = baseline.succeeded + baseline.failed + baseline.canceled;
        let deadline = Instant::now() + timeout;
        let mut spins = 0u32;
        loop {
            let stats = self.snapshot();
            if stats.succeeded + stats.failed + stats.canceled >= start_total + expect {
                return Ok(stats);
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "等待 worker 执行完成超时：{} / {}",
                stats.succeeded + stats.failed + stats.canceled - start_total,
                expect
            );
            spins += 1;
            if spins <= 32 {
                tokio::task::yield_now().await;
            } else {
                tokio::time::sleep(Duration::from_micros(200)).await;
            }
        }
    }

    /// 停用插件并清理临时目录（不留后台线程 / 临时库）
    pub async fn shutdown(self) {
        for id in [MAIN_ID, PEER_ID] {
            let _ = self.host.deactivate_plugin(id, false).await;
        }
        let _ = std::fs::remove_dir_all(&self.temp_root);
    }
}

impl Drop for WorkerBenchEnv {
    fn drop(&mut self) {
        // 场景中途报错时兜底清理临时目录（正常路径 `shutdown` 已删，重复删除无害）
        let _ = std::fs::remove_dir_all(&self.temp_root);
    }
}

/// 构建基准环境：编译夹具 → 摆双属主插件目录 → 建 PluginHost → 激活 → 冒烟
pub async fn build_env(full: bool) -> anyhow::Result<WorkerBenchEnv> {
    let temp_root = std::env::temp_dir().join(format!(
        "wasmnest_worker_bench_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&temp_root)?;

    let fixtures = build_fixtures()?;
    let plugins_dir = temp_root.join("plugins");
    stage_app_dirs(&plugins_dir, &fixtures)?;

    let assembled = crate::support::host::assemble_with_abi(
        &temp_root,
        &plugins_dir,
        Vec::new(),
        wasmnest_wasm_core::manager::runtime::AbiPolicy::UNCONSTRAINED,
    )
    .await?;
    let host = assembled.host;

    for id in [MAIN_ID, PEER_ID] {
        host.activate_plugin(id, false)
            .await
            .map_err(|e| anyhow::anyhow!("激活 {id} 失败: {e}"))?;
    }

    let env = WorkerBenchEnv { host, temp_root };

    // 冒烟探针：submit → 执行 → 事件回主插件整条链先通一次，否则后续测点没有意义
    let (job_id, _) = env
        .submit(MAIN_ID, r#"{"op":"echo","text":"worker-bench"}"#)
        .await?;
    let events = env
        .wait_for_jobs(&[(MAIN_ID.to_string(), job_id)], Duration::from_secs(60))
        .await?;
    anyhow::ensure!(
        events.values().all(|event| event["state"] == "succeeded"),
        "worker 冒烟 job 未成功: {events:?}"
    );
    if full {
        println!("[worker] 夹具就绪：{}", env.describe());
    }
    Ok(env)
}

// ==================== 夹具构建 ====================

/// 夹具共享 target 目录：落本工程 target 桶，不写能力仓 target。
fn fixtures_target_dir() -> PathBuf {
    crate::support::repo_paths::perf_target_dir().join("fixtures")
}

/// 两个夹具的产物路径
struct Fixtures {
    main: PathBuf,
    guest: PathBuf,
}

/// 编译（或复用）worker 主插件与 worker 本体夹具
fn build_fixtures() -> anyhow::Result<Fixtures> {
    let core_root = crate::support::repo_paths::lib_root().join("wasmnest-wasm-core");
    let main_dir = core_root.join("fixtures/worker-main");
    let guest_dir = core_root.join("fixtures/worker-guest");
    let core_wit = core_root.join("wit");

    let main = build_fixture(&main_dir, &core_wit, MAIN_LIB)?;
    let guest = build_fixture(&guest_dir, &core_wit, GUEST_LIB)?;
    Ok(Fixtures { main, guest })
}

/// 构建单个夹具（源码 / 清单 / 锁 / WIT 契约任一更新即重编；产物 mtime 判定）
fn build_fixture(fixture_dir: &Path, core_wit: &Path, lib_name: &str) -> anyhow::Result<PathBuf> {
    let artifact = fixtures_target_dir()
        .join(WASM_TARGET)
        .join(WASM_PROFILE)
        .join(format!("{lib_name}.wasm"));

    let mut sources = vec![
        fixture_dir.join("src/lib.rs"),
        fixture_dir.join("Cargo.toml"),
        fixture_dir.join("Cargo.lock"),
    ];
    for dir in [fixture_dir.join("wit"), core_wit.to_path_buf()] {
        if let Ok(entries) = std::fs::read_dir(dir) {
            sources.extend(
                entries
                    .filter_map(|entry| entry.ok())
                    .map(|entry| entry.path())
                    .filter(|path| path.is_file()),
            );
        }
    }

    let built_at = std::fs::metadata(&artifact)
        .and_then(|meta| meta.modified())
        .ok();
    let stale = built_at.is_none_or(|built_at| {
        sources.iter().any(|source| {
            std::fs::metadata(source)
                .and_then(|meta| meta.modified())
                .map(|modified| modified > built_at)
                .unwrap_or(true)
        })
    });

    if stale {
        println!(
            "[worker] 编译夹具 {}（{WASM_TARGET}/{WASM_PROFILE}）…",
            fixture_dir.display()
        );
        let mut cargo = std::process::Command::new("cargo");
        cargo
            .env("CARGO_TARGET_DIR", fixtures_target_dir())
            .args([
                "build",
                "--target",
                WASM_TARGET,
                "--release",
                "--manifest-path",
            ])
            .arg(fixture_dir.join("Cargo.toml"));
        // wasip2 组件用 stable 即可；保留覆盖口供工具链迁移时跟随
        if let Ok(toolchain) = std::env::var("WORKER_FIXTURE_TOOLCHAIN") {
            cargo.env("RUSTUP_TOOLCHAIN", toolchain);
        }
        // 进程 HOME 可能已被 apps 模块指向沙箱；夹具编译必须用用户真实 HOME
        if let Some(home) = crate::support::home::original_home() {
            cargo.env("HOME", home);
        }
        let status = cargo.status()?;
        anyhow::ensure!(status.success(), "worker 夹具编译失败（exit={status}）");
    }

    anyhow::ensure!(
        artifact.exists(),
        "worker 夹具产物缺失: {}",
        artifact.display()
    );
    Ok(artifact)
}

/// 把产物摆成两个 worker 声明插件目录（目录名必须 = manifest id）
fn stage_app_dirs(plugins_dir: &Path, fixtures: &Fixtures) -> anyhow::Result<()> {
    for id in [MAIN_ID, PEER_ID] {
        let dir = plugins_dir.join(id);
        std::fs::create_dir_all(dir.join("worker"))?;
        let name = if id == PEER_ID {
            "Worker Bench Probe (peer)"
        } else {
            "Worker Bench Probe"
        };
        let manifest = json!({
            "id": id,
            "name": name,
            "version": "0.0.1",
            "platform": "desktop",
            "pluginType": "backend",
            "rustLibrary": MAIN_LIB,
            "permissions": ["worker:run"],
            "workers": [{
                "name": WORKER_NAME,
                "file": WORKER_FILE
            }]
        });
        std::fs::write(
            dir.join("plugin.json"),
            serde_json::to_string_pretty(&manifest)?,
        )?;
        std::fs::copy(&fixtures.main, dir.join(format!("{MAIN_LIB}.wasm")))?;
        std::fs::copy(&fixtures.guest, dir.join("worker").join(WORKER_FILE))?;
    }
    Ok(())
}

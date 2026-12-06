//! 场景模块。首批交付 `bridge` + `apps`；`boundary` 补宿主规模与前端注册表
//! 投影边界；`wasm_async` 探 wasmtime 异步原语；`worker` 测 wasm-core worker
//! 调度器的数据面与吞吐。services / crossend 待第二批。

pub mod apps;
pub mod boundary;
pub mod bridge;
pub mod wasm_async;
pub mod worker;

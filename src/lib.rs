//! Shared Pickaxe mining implementation for native and browser clients.
//! Native and browser adapters use the same protocol and mining primitives.

#[cfg(not(target_arch = "wasm32"))]
pub mod backend;
pub mod backend_kind;
#[cfg(not(target_arch = "wasm32"))]
pub mod benchmark;
#[cfg(all(any(feature = "portable-wgpu", test), not(target_arch = "wasm32")))]
mod block_on;
#[cfg(not(target_arch = "wasm32"))]
pub mod child_process;
#[cfg(not(target_arch = "wasm32"))]
pub mod cli;
pub mod config;
pub mod crypto;
#[cfg(not(target_arch = "wasm32"))]
#[cfg(test)]
#[allow(dead_code, clippy::needless_range_loop)]
mod cuda_miner;
#[cfg(not(target_arch = "wasm32"))]
#[allow(dead_code)]
pub mod cuda_photon;
#[cfg(not(target_arch = "wasm32"))]
#[cfg(test)]
mod cuda_stage_a;
#[cfg(not(target_arch = "wasm32"))]
#[cfg(test)]
mod cuda_stage_a_ref;
#[cfg(not(target_arch = "wasm32"))]
#[cfg(test)]
mod cuda_stage_b;
#[cfg(not(target_arch = "wasm32"))]
#[allow(dead_code)]
pub mod cuda_stage_c;
pub mod donation;
// ELECTRIC on the CPU with keyless claims and pot recovery.
#[cfg(not(target_arch = "wasm32"))]
pub mod electric;
#[cfg(not(target_arch = "wasm32"))]
#[allow(dead_code)]
pub mod electrum;
pub mod gpu_types;
/// The desktop window (`pickaxe gui`), drawn with egui.
#[cfg(all(feature = "gui", not(target_arch = "wasm32")))]
pub mod gui;
// Several GPU tokens on the same GPUs, each for its share of the time.
#[cfg(not(target_arch = "wasm32"))]
pub mod hash_split;
#[cfg(not(target_arch = "wasm32"))]
pub mod hip_photon;
// HTTP GET over rustls for release downloads and P2Pool's API.
#[cfg(not(target_arch = "wasm32"))]
pub mod http;
// Where GPU mining takes its jobs, and the way back to the node.
#[cfg(not(target_arch = "wasm32"))]
pub mod job_source;
// HiveOS, mmpOS and RaveOS.
#[cfg(not(target_arch = "wasm32"))]
pub mod farm_os;
// Nodes, Fulcrum servers and ZMQ found on a computer.
#[allow(dead_code)]
pub mod m29_table;
#[cfg(not(target_arch = "wasm32"))]
pub mod mine_watch;
#[cfg(not(target_arch = "wasm32"))]
pub mod mining_lock;
#[cfg(not(target_arch = "wasm32"))]
#[allow(dead_code)]
pub mod node;
#[cfg(not(target_arch = "wasm32"))]
pub mod node_find;
#[cfg(all(feature = "opencl", not(target_arch = "wasm32")))]
pub mod opencl_photon;
#[cfg(not(target_arch = "wasm32"))]
pub mod session_control;
// BCH P2Pool as a dependency Pickaxe installs, updates and runs.
#[cfg(all(feature = "stratum-v2", not(target_arch = "wasm32")))]
pub mod p2pool;
pub mod proof;
#[allow(dead_code)]
pub mod protocol;
#[cfg(not(target_arch = "wasm32"))]
pub mod reach;
pub mod reward;
#[cfg(not(target_arch = "wasm32"))]
pub mod rigs;
#[cfg(not(target_arch = "wasm32"))]
pub mod runtime;
#[cfg(not(target_arch = "wasm32"))]
#[allow(dead_code)]
pub mod search;
#[cfg(not(target_arch = "wasm32"))]
pub mod self_test;
#[cfg(not(target_arch = "wasm32"))]
#[cfg(test)]
mod stage_b;
#[cfg(not(target_arch = "wasm32"))]
pub mod stratum_v2;
#[cfg(not(target_arch = "wasm32"))]
pub mod telemetry;
#[cfg(not(target_arch = "wasm32"))]
pub mod tls;
#[cfg(not(target_arch = "wasm32"))]
#[allow(dead_code)]
pub mod tui;
pub mod tx;
// Pickaxe's own updates from its signed GitHub releases (docs/updates.md).
// Never in the browser build.
#[cfg(not(target_arch = "wasm32"))]
pub mod update;
#[cfg(feature = "portable-wgpu")]
pub mod wgpu_photon;

pub mod attribution;
#[cfg(all(target_arch = "wasm32", feature = "portable-wgpu"))]
pub mod browser;
pub mod fee;
pub mod live_job;
pub mod mining_job;

mod mining_control;

//! Everything Agent Superviser does that isn't UI: picking models that fit this machine,
//! downloading them from the Hugging Face Hub, running the inference server, and pointing
//! coding harnesses at the guard.

pub mod antigravity;
pub mod app_update;
pub mod autostart;
pub mod awake;
pub mod basalt;
pub mod catalog;
pub mod connect;
pub mod conversations;
pub mod discover;
pub mod entropy_runtime;
pub mod gguf;
pub mod hardware;
pub mod hub;
pub mod hub_segments;
pub mod installed;
pub mod knowledge;
pub(crate) mod managed;
pub mod memory_pressure;
pub mod mlx;
pub mod model_families;
pub mod moeshift;
pub mod omni;
pub mod opencode;
pub mod paths;
pub mod project;
pub mod providers;
pub mod quant;
pub mod runtime;
pub mod sandbox;
pub mod secrets;
pub mod single_instance;
pub mod splash;
pub mod updates;

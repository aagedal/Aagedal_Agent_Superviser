//! A local proxy between a coding harness and its model server that checks each tool call
//! the model makes before the harness runs it. Blocked calls are replaced with a text notice,
//! so the harness runs nothing.
//!
//! Ported from [safeagents](https://github.com/huggingface/safeagents) (Apache-2.0):
//! the request-only checks (undeclared tools, hosts from nowhere), self-protection, the
//! journal and the response/stream rewriting. atif-scan's detectors run through
//! `superviser-scan`, and suspicious calls go to a judge model. Calls a model wrote into its
//! reply text instead of making them are healed into real ones first, and checked the same.

pub mod egress;
pub mod guard;
mod heal;
pub mod journal;
pub mod judge;
pub mod policy;
pub mod project;
pub mod proxy;
pub mod repetition;
pub mod rewrite;
pub mod selfprotect;
pub mod stats;

pub use egress::{
    DEFAULT_TELEMETRY_HOSTS, EgressEvent, EgressHook, EgressMode, EgressPolicy, EgressServer,
    PACKAGE_REGISTRY_HOSTS, provider_allowed_hosts,
};
pub use guard::{CallEvent, Config, Guard, Review, Verdict};
pub use judge::{Judge, JudgeOptions};
pub use project::ProjectRules;
pub use proxy::{
    BeforeCallHook, GuardServer, LoadModelHook, McpHook, PrMcpHook, ProxyOptions, UpstreamTarget,
};
pub use stats::{
    ActiveRequestInfo, ApiProtocol, ClientStats, CompletedRequestUsage, ModelStats,
    ProxyStatsSnapshot, RequestCompletedHook, RequestLogEntry, StatsHook,
};

/// `value` as JSON without whitespace, non-ASCII kept as is.
pub(crate) fn compact_json(value: &serde_json::Value) -> String {
    serde_json::to_string(value).expect("JSON values serialize")
}

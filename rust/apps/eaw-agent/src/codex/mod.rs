//! Codex CLI JSON-RPC app-server, external proofreading providers (DeepSeek, Kimi),
//! and localisation proofreading assistant (`codex-*.mjs`, `proofreading-provider.mjs`).

pub mod assistant;
pub mod executable;
pub mod provider;
pub mod rpc;
pub mod usage;

pub const AI_LOCALISATION_INSTRUCTIONS: &str =
    include_str!("../../../../../apps/agent/src/ai-localisation-instructions.txt");

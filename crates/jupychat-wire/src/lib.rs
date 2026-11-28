//! Shared wire contract, MCP JSON-RPC types, tool registry, and PoW/shaping utilities for `jupy.chat`.

pub mod protocol;
pub mod tools;
pub mod util;

pub use protocol::*;
pub use tools::{cli_tools, jupyter_tools, local_tools, INSTRUCTIONS};
pub use util::*;

pub const SERVER_NAME: &str = "jupy.chat";
pub const SERVER_TITLE: &str = "jupy.chat Jupyter notebook relay";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PROTOCOL_VERSION: &str = "2025-06-18";

pub const TEXT_BUDGET: usize = 32_000;
pub const IMAGE_MAX_B64: usize = 1_200_000;
pub const IMAGE_MAX_N: usize = 4;
pub const JOB_RESULT_CAP_MS: u64 = 25_000;

pub const CLOSE_GOING_AWAY: u16 = 1001;
pub const CLOSE_AUTH_TIMEOUT: u16 = 4001;
pub const CLOSE_BAD_TOKEN: u16 = 4003;
pub const CLOSE_REVOKED: u16 = 4004;

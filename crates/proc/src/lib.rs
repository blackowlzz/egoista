//! Child-process plumbing shared by every adapter.
//!
//! Port of `packages/proc`. The parts adapters build on:
//!
//! - [`cli`]: [`spawn_cli`] starts a vendor CLI the same way on every platform
//!   (PATH × PATHEXT, `.cmd` shims through an escaped `cmd.exe`), plus
//!   detection ([`locate_command`], [`is_installed`], [`command_version`]) and
//!   bounded capture of short commands ([`run_cli`], [`capture_cli`]).
//! - [`kill`]: [`spawn_owned`] and [`ChildControl::kill_tree`]: owned process
//!   groups (`setsid`) on Unix, `taskkill /T /F` on Windows, kill-on-drop.
//! - [`jsonrpc`]: [`StdioJsonRpc`], a JSON-RPC 2.0 peer over a child's stdio.
//! - [`frames`]: bounded line, NDJSON and SSE framing.
//! - [`desktop_path`](mod@desktop_path): the PATH a GUI-launched app needs to find user CLIs.
//! - [`usage_log`] / [`usage_archive`]: resumable parsing of local usage logs.
//! - [`updates`]: CLI version comparison, release lookups and vendor installers.
//! - `mcp_stdio_bridge` (feature `http`): a stdio-to-HTTP MCP bridge run by
//!   this app's own binary.
//!
//! Everything that spawns must run inside a Tokio runtime. Call
//! [`stop_unfinished_trees`] from the app's shutdown path.

pub mod account_home;
pub mod cli;
pub mod desktop_path;
pub mod frames;
pub mod jsonrpc;
pub mod kill;
#[cfg(feature = "http")]
pub mod mcp_stdio_bridge;
pub mod platform;
pub mod symlink;
pub mod updates;
pub mod usage_archive;
pub mod usage_log;

pub use account_home::AccountHomeSource;
pub use cli::{
    CaptureError, CapturedCli, CliOptions, RunCliOptions, SpawnCliError, UnrepresentableArgument,
    argument_prompt_limit, capture_cli, command_override, command_version, invalidate_command_cache, is_installed,
    locate_command, locate_command_sync, native_shim_target, quote_cmd_argument, run_cli, set_command_override,
    spawn_cli, windows_cli_command,
};
pub use desktop_path::{DesktopPathOptions, apply_desktop_path, desktop_path, refresh_windows_path};
pub use frames::{
    LineBuffer, LineReadError, LineReader, MAX_PROTOCOL_FRAME_BYTES, NdjsonItem, NdjsonReader, ProtocolFrameError,
    SseDecoder, SseError, read_sse_data,
};
pub use jsonrpc::{
    IncomingRequest, JsonRpcError, JsonRpcHandler, JsonRpcId, JsonRpcOptions, NoopHandler, RequestOptions, Responder,
    RpcError, RpcProcess, StdioJsonRpc,
};
pub use kill::{
    ChildControl, ExitInfo, KillError, LEFT_RUNNING_LIMIT, OwnedChild, OwnedSpawnOptions, kill_tree, spawn_owned,
    stop_unfinished_trees,
};
pub use platform::{Env, Platform, process_env};

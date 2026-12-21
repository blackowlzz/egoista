# Rust + Tauri port

Private fork. Goal: lightweight, native-feeling IDE. Everything except the React UI (`apps/ui`)
moves to Rust; the UI runs in the Tauri webview and keeps speaking the *same* typed WebSocket
protocol, so the Node server and the Rust server can be diffed against each other while porting.

## Layout (Cargo workspace, `members = ["crates/*"]` + `src-tauri`)

| crate | ports | status |
|---|---|---|
| `contracts` | `packages/contracts` (zod -> JSON Schema -> typify, see `packages/contracts/gen/dump.ts`) | done, 324 types |
| `adapter-api` | `AgentSession`/`ProviderRuntime` from `apps/server/src/adapters.ts` | done (trait) |
| `host-contracts` | dropped: plain TS types, no zod; host messages stay `serde_json::Value` behind a dispatcher (Uint8Array tagged `{$u8: base64}` by `src-tauri/src/bridge.js`) | n/a |
| `proc` | `packages/proc` (spawn_cli, jsonrpc, frames, kill, mcp stdio bridge, usage log) | phase 1 |
| `store` | `apps/server` sqlite/store/history/checkpoint | phase 1 |
| `host` | `apps/desktop/src/host` (PTY terminals, git, gh, project files) | phase 1 |
| `adapter-claude-code` | `packages/adapter-claude-code` (the only provider kept) | phase 2 (in progress) |
| `server` | orchestrator + WS protocol (`apps/server`) | phase 3 |
| `src-tauri` | `apps/desktop` Electron main: window + `window.yolren` bridge + host channel done; menu, tray, updater, supervisor, side-chat window todo | phase 3 (started) |
| `design-agent` | `packages/design-agent` | phase 4 |

Not ported: adapters codex, grok, acp, cursor, antigravity, pi. OpenCode is back: the Node sidecar keeps `adapter-opencode` and offers it with Claude Code (`HARNESS_EDITION=egoista`); no Rust port of it yet. Also not ported: `apps/mobile` (separate Expo app), Electron-only code (replaced by Tauri APIs).

## Rules for every crate

1. Wire compatibility first: JSON on the wire must match the TS implementation byte-for-byte in
   shape (field names, tags, optionality). Generated contract types are the source of truth; never
   hand-edit generated code, change `gen/dump.ts` instead.
2. Port behaviour, not structure. Read the TS source and its `*.test.ts`; port the tests that carry
   behavioural meaning to Rust `#[test]`s. Skip tests that only exercise Electron/Node internals.
3. Optimise where it is free: no per-delta allocation churn, `Arc<str>`/`Bytes` over cloning on the
   streaming path, bounded channels, no polling where a notify/watch exists, avoid copying the item
   array per delta (see "Traps" in AGENTS.md: the per-delta path is the critical path).
4. Cross-platform paths (`std::path`), never shell strings. Windows `.cmd` shim logic lives only in `proc`.
5. Bind local sockets to `127.0.0.1` only. Never log credentials.
6. Each crate must `cargo check` and `cargo test -p <crate>` clean with no warnings before you stop.
   Only edit your own crate dir (+ add deps to your own Cargo.toml). Do not touch the workspace
   root `Cargo.toml` or other crates; if you need a change elsewhere, say so in your final report.
7. Errors: `thiserror` in libraries, `anyhow` at edges. Async runtime: tokio.
8. Final report: what was ported, what was skipped and why, public API summary, known gaps.

AGENTS.md / CLAUDE.md in this tree describe the upstream team's workflow and do not apply here.

//! Wire types generated from the zod schemas in `packages/contracts` (see `gen/dump.ts`).
#![allow(clippy::all, dead_code, non_camel_case_types)]
include!(concat!(env!("OUT_DIR"), "/contracts.rs"));

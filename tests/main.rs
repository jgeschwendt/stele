//! The one integration-test binary: every module below compiles into it, so the shared
//! `common` harness builds once. Sibling files resolve beside this root.

mod cli;
mod common;
mod config;
mod digest;
mod emit;
mod extract;
mod freeze;
mod freshness;
mod gallery;
mod install;
mod liveness;
mod lock;
mod migrate;
mod notation;
mod process;
mod referential;
mod robustness;
mod serve;
mod steleignore;
mod undercover;
mod walkthrough;
mod warnings;

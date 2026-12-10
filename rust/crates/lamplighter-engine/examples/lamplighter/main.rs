// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills

//! The daemon's one-shot scan, for the side-by-side tests of stage 5b
//! (rust/difftest/scantest.py): `--scan[=DIR] --once [--no-gc] -f FILE`.
//! Test-only: nothing installs it, and the C daemon stays the engine
//! until the whole daemon is Rust (doc/RUST-PLAN.md).
//! A Lustre build (stage 5c) addresses entries by FID and reads their
//! stripes, from Lustre or rust/difftest/c/fakelustre.c.

mod cli;
mod daemon;
mod help;
mod posix;

fn main() {
    posix::main()
}

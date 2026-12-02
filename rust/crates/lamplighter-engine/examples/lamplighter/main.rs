// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills

//! The daemon's one-shot scan, for the side-by-side tests of stage 5b
//! (rust/difftest/scantest.py): `--scan[=DIR] --once [--no-gc] -f FILE`.
//! Test-only: nothing installs it, and the C daemon stays the engine
//! until the whole daemon is Rust (doc/RUST-PLAN.md).
//!
//! POSIX builds only so far: a build that addresses entries by FID gets
//! their ids from Lustre (GET_FID), which waits for a Lustre filesystem.

#[cfg(not(feature = "fid"))]
mod daemon;
#[cfg(not(feature = "fid"))]
mod posix;

#[cfg(not(feature = "fid"))]
fn main() {
    posix::main()
}

#[cfg(feature = "fid")]
fn main() {
    eprintln!("lamplighter (Rust, test-only): POSIX builds only so far (FID builds wait for a Lustre filesystem)");
    std::process::exit(95);
}

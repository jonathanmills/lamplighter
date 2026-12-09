---
name: 6h node report
about: A report from the test-node kit (rust/nodekit), stage 6h of the move to Rust
title: "6h node report: <phase> <PASS|DIFF|STOPPED>"
labels: rust, 6h
---

<!-- Read the report before attaching it. The kit replaces site names with
placeholders (the filesystem, hosts, databases, users and groups, paths
outside the sandbox), but you are the last check. -->

**Kit version** (`VERSION` in the kit, or the first line of `summary.txt`):

**Phase:** check / dryrun / sandbox / daemon / cleanup

**Result:** (the last line of `summary.txt`: "phase complete", or "STOPPED: ...")

**The C engine** (installed version, from `summary.txt`):

**What you saw** (anything the report does not say: how long it took, the
machine's load, anything unusual):

**Report:** attach `<work_dir>/reports/<phase>-<time>.tar.gz`

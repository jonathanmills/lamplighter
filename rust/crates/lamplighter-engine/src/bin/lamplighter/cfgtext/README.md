<!-- SPDX-License-Identifier: CECILL-C -->
# The configuration template and defaults

`lamplighter --template` and `lamplighter --defaults` print fixed text,
which C's configuration modules wrote (`rbh_cfg_write_template`,
`rbh_cfg_write_default` and each module's `write_template` and
`write_default`, Copyright (C) CEA/DAM, CeCILL-C). It depends only on the
build: these files are C's output, byte for byte, for the POSIX build and
the Lustre build (with Lustre/HSM and backup, as configure builds it),
from v1.2.0 (the same as v1.0.0). A change to a configuration module's
parameters must be made here too; `rust/difftest/cases/stage6i-cli.toml`
compares them with the C reference.

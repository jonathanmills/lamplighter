# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""Lamplighter web UI back end."""

import re

__version__ = "1.4.1"

_RELEASES = "https://github.com/jonathanmills/lamplighter/releases/tag/v"


def release_url(version: str = __version__) -> str | None:
    """The release page of this version; None for a development build."""
    return _RELEASES + version if re.fullmatch(r"\d+\.\d+\.\d+", version) else None

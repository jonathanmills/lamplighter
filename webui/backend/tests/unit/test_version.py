# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""The running version and the release page it links to."""

import pytest

from lamplighter_webui import __version__, release_url


def test_links_to_the_running_version():
    assert release_url() == f"https://github.com/jonathanmills/lamplighter/releases/tag/v{__version__}"
    assert release_url("12.0.10").endswith("/v12.0.10")


@pytest.mark.parametrize("version", ["1.5.0.dev1", "1.5.0rc1", "1.5", "", "1.4.2/../../x"])
def test_no_link_for_a_development_build(version):
    assert release_url(version) is None

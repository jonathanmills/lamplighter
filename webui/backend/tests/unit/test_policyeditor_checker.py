# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""Policy Editor: reading the syntax checker's output, and the scratch copy
of the main config. The outputs below were recorded from
``lamplighter --test-syntax`` in the 2026-12-05 spike (doc/policy-editor.md).
"""

from lamplighter_webui.policyeditor.checker import parse_output, prepare_main_config

S = "/tmp/lamplighter-pe-abc"
M = "/var/lib/lamplighter/policies.d"


def test_ok_output_has_no_errors():
    assert parse_output(f"Configuration file '{S}/main.conf' has been read successfully", 0, S, M) == ()


def test_unknown_parameter_warning_is_an_error():
    out = ("2026/12/06 00:39:23 [7802/1] Config Check | WARNING: unknown parameter 'frobnicate' "
           "in block 'define_policy' line 82\n"
           f"Configuration file '{S}/main.conf' has been read successfully")
    (e,) = parse_output(out, 0, S, M)
    assert e.message == "unknown parameter 'frobnicate' in block 'define_policy' line 82"
    assert e.line == 82 and e.file is None


def test_policy_error_has_line_but_no_file():
    out = (f"Error reading configuration file '{S}/main.conf': Error 22 reading policies configuration:\n"
           "Policy rule references unknown fileclass 'nonexistent_class', line 83.")
    (e,) = parse_output(out, 1, S, M)
    assert e.message.startswith("Policy rule references unknown fileclass 'nonexistent_class'")
    assert e.line == 83 and e.file is None


def test_lexer_error_names_the_managed_file():
    out = (f"Error reading configuration file '{S}/main.conf': syntax error, unexpected $end, "
           f"expecting END_BLOCK at '' line 78 in '{S}/policies.d/p1.conf'")
    (e,) = parse_output(out, 1, S, M)
    assert e.file == "p1.conf" and e.line == 78
    assert S not in e.message and f"{M}/p1.conf" in e.message


def test_include_error():
    out = (f"Error reading configuration file '{S}/main.conf': in \"{S}/policies.d/index.conf\", line 4: "
           f"error 2 opening file \"{S}/policies.d/x.conf\": No such file or directory")
    (e,) = parse_output(out, 1, S, M)
    assert e.file == "index.conf" and e.line == 4


def test_scanner_failure_without_message():
    (e,) = parse_output("input in flex scanner failed", 2, S, M)
    assert e.message == "input in flex scanner failed"
    (e,) = parse_output("", 139, S, M)
    assert "exit 139" in e.message


def test_password_file_error():
    out = (f"Error reading configuration file '{S}/main.conf': Error 13 reading list manager configuration:\n"
           "Error opening password file /etc/lamplighter.d/.dbpassword : Permission denied")
    (e,) = parse_output(out, 1, S, M)
    assert "Permission denied" in e.message


MAIN = """\
General { fs_path = /lustre; }
ListManager {
    MySQL {
        server = db1;
        password_file = /etc/lamplighter.d/.dbpassword ;  # root only
    }
}
%include "includes/tmpfs.inc"
%include "/etc/lamplighter.d/includes/alerts.inc"
%include "$SITE_EXTRA"
# %include "/var/lib/lamplighter/policies.d/index.conf"
%include "/var/lib/lamplighter/policies.d/index.conf"
"""


def test_prepare_main_config():
    text, found = prepare_main_config(MAIN, "/etc/lamplighter.d", f"{M}/index.conf", f"{S}/policies.d/index.conf",
                                      f"{S}/dummy-password")
    assert found == 1
    lines = text.splitlines()
    assert f'%include "{S}/policies.d/index.conf"' in lines
    assert '%include "/etc/lamplighter.d/includes/tmpfs.inc"' in lines          # made absolute
    assert '%include "/etc/lamplighter.d/includes/alerts.inc"' in lines
    assert '%include "$SITE_EXTRA"' in lines                                   # left alone
    assert '# %include "/var/lib/lamplighter/policies.d/index.conf"' in lines  # comment untouched
    assert f"        password_file = {S}/dummy-password ;  # root only" in lines
    assert "/etc/lamplighter.d/.dbpassword" not in text


def test_prepare_main_config_relative_index_and_missing():
    _, found = prepare_main_config('%include "../../var/lib/lamplighter/policies.d/index.conf"\n',
                                   "/etc/lamplighter.d", f"{M}/index.conf", "/x/index.conf", "/x/pw")
    assert found == 1
    _, found = prepare_main_config('General { fs_path = /x; }\n', "/etc", f"{M}/index.conf", "/x", "/x/pw")
    assert found == 0

# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (C) 2026 Jonathan Mills
"""Policy Editor: reading the syntax checker's output, and the scratch copy
of the main config. The outputs below were recorded from
``lamplighter --test-syntax`` in the 2026-12-05 spike (doc/policy-editor.md).
"""

from lamplighter_webui.policyeditor.checker import copy_site_config, parse_output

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


def site(tmp_path, files: dict[str, str]) -> str:
    for name, text in files.items():
        p = tmp_path / "etc" / name
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text)
    return str(tmp_path / "etc" / "lustre1.conf")


def test_copy_site_config_redirects_everywhere(tmp_path):
    main = site(tmp_path, {
        "lustre1.conf": ('General { fs_path = /lustre; }\n'
                         '%include "includes/db.inc"\n'
                         '%include "$SITE_EXTRA"\n'
                         '# %include "/var/lib/lamplighter/policies.d/index.conf"\n'
                         '%include "includes/policies.inc"\n'),
        # the ListManager block, shared by several filesystems, in its own file
        "includes/db.inc": ("ListManager {\n    MySQL {\n        server = db1;\n"
                            "        password_file = /etc/lamplighter.d/.dbpassword ;  # root only\n    }\n}\n"),
        # the managed index included one level down, by a relative name
        "includes/policies.inc": '%include "../../var/lib/lamplighter/policies.d/index.conf"\n',
    })
    scratch = tmp_path / "scratch"
    scratch.mkdir()
    managed = str(tmp_path / "var/lib/lamplighter/policies.d/index.conf")
    main_copy, found, originals = copy_site_config(main, str(scratch), managed, "/S/index.conf", "/S/pw")
    assert found == 1
    assert main_copy == str(scratch / "main.conf") and originals[main_copy] == main
    copies = {originals[k]: open(k).read() for k in originals}
    assert set(copies) == {main, main.replace("lustre1.conf", "includes/db.inc"),
                           main.replace("lustre1.conf", "includes/policies.inc")}
    db = copies[main.replace("lustre1.conf", "includes/db.inc")]
    assert "password_file = /S/pw ;  # root only" in db and ".dbpassword" not in db
    assert '%include "/S/index.conf"' in copies[main.replace("lustre1.conf", "includes/policies.inc")]
    text = open(main_copy).read()
    assert '%include "$SITE_EXTRA"' in text                                     # left alone
    assert '# %include "/var/lib/lamplighter/policies.d/index.conf"' in text   # a comment
    # every other include points at a scratch copy
    assert all(line.split('"')[1].startswith(str(scratch)) for line in text.splitlines()
               if line.startswith("%include") and "$" not in line)


def test_copy_site_config_unreadable_and_missing(tmp_path):
    main = site(tmp_path, {"lustre1.conf": '%include "/nonexistent.inc"\nGeneral { fs_path = /x; }\n'})
    scratch = tmp_path / "s"
    scratch.mkdir()
    main_copy, found, _ = copy_site_config(main, str(scratch), "/var/lib/lamplighter/policies.d/index.conf",
                                           "/S/index.conf", "/S/pw")
    assert found == 0
    assert '%include "/nonexistent.inc"' in open(main_copy).read()   # the core reports it


def test_copy_site_config_include_loop_stops(tmp_path):
    main = site(tmp_path, {"lustre1.conf": '%include "a.inc"\n', "a.inc": '%include "a.inc"\n'})
    scratch = tmp_path / "s"
    scratch.mkdir()
    _, _, originals = copy_site_config(main, str(scratch), "/x/index.conf", "/S/index.conf", "/S/pw")
    assert len(originals) <= 12


def test_messages_name_the_site_files():
    originals = {f"{S}/site/1-db.inc": "/etc/lamplighter.d/includes/db.inc", f"{S}/main.conf": "/etc/lamplighter.d/l.conf"}
    out = (f"Error reading configuration file '{S}/main.conf': in \"{S}/site/1-db.inc\", line 3: "
           f"'x' unexpected")
    (e,) = parse_output(out, 1, S, M, originals)
    assert e.file == "/etc/lamplighter.d/includes/db.inc" and e.line == 3
    assert S not in e.message


def test_a_checker_that_cannot_start_is_unavailable(tmp_path):
    from lamplighter_webui.policyeditor.checker import CoreSyntaxChecker
    exe = tmp_path / "lamplighter"
    exe.write_text("#!/bin/sh\necho 'lamplighter: error while loading shared libraries: libx.so: cannot open' >&2\nexit 127\n")
    exe.chmod(0o755)
    main = tmp_path / "main.conf"
    main.write_text('%include "/var/lib/lamplighter/policies.d/index.conf"\n')
    r = CoreSyntaxChecker(str(exe), str(main), "/var/lib/lamplighter/policies.d").validate({"index.conf": ""})
    assert not r.ok and not r.available and "cannot run" in r.errors[0].message


def test_site_uses_manager(tmp_path):
    from lamplighter_webui.policyeditor.checker import site_uses_manager
    managed = tmp_path / "var/lib/lamplighter/policies.d"
    managed.mkdir(parents=True)
    (managed / "index.conf").write_text('%include "arch.conf"\n')
    (managed / "arch.conf").write_text("define_policy a {\n    status_manager = lhsm(archive);\n}\n")
    inc = tmp_path / "etc" / "includes"
    inc.mkdir(parents=True)
    (inc / "hsm.inc").write_text("define_policy lhsm_release {\n    status_manager = lhsm(release);\n}\n")
    main = tmp_path / "etc" / "fs.conf"
    main.write_text(f'%include "{managed}/index.conf"\n')
    assert site_uses_manager(str(main), str(managed), "lhsm") is False      # the editor's own files do not count
    main.write_text(f'%include "{managed}/index.conf"\n%include "includes/hsm.inc"\n')
    assert site_uses_manager(str(main), str(managed), "lhsm") is True
    main.write_text('%include "/nonexistent.inc"\n')
    assert site_uses_manager(str(main), str(managed), "lhsm") is None       # unknown: ask, to be safe

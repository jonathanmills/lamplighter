// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's src/robinhood/rbh_daemon.c (the help text and
// display_version) (Copyright (C) CEA/DAM, CeCILL-C).

//! The daemon's --help and --version text, byte for byte as C prints them
//! (generated from the C strings: bold and underline are terminal escapes).

fn cmd_help() -> String {
    let mut s = String::new();
    s.push_str("\x1b[1mUsage:\x1b[m %s [options]\n");
    s
}

fn action_help() -> String {
    let mut s = String::new();
    s.push_str("\x1b[1mActions:\x1b[m\n    \x1b[1m-S\x1b[m, \x1b[1m--scan\x1b[m[=\x1b[4mdir\x1b[0m]\n        Scan the filesystem namespace. If \x1b[4mdir\x1b[0m is specified, only scan the specified subdir.\n");
    if cfg!(feature = "changelogs") {
        s.push_str("    \x1b[1m-r\x1b[m, \x1b[1m--read-log\x1b[m[=\x1b[4mmdt_idx\x1b[0m]\n        Read events from MDT ChangeLog.\n        If \x1b[4mmdt_idx\x1b[0m is specified, only read ChangeLogs for the given MDT.\n        Else, start 1 changelog reader thread per MDT (with DNE).\n");
    }
    s.push_str("    \x1b[1m--run\x1b[m[=all]\n        Run all polices (based on triggers).\n    \x1b[1m--run\x1b[m=\x1b[4mpolicy1\x1b[0m(\x1b[4margs\x1b[0m),\x1b[4mpolicy2\x1b[0m(\x1b[4margs\x1b[0m)...\n        Run the given policies with the specified arguments. \n        See \"Policy run options\" for details about \x1b[4margs\x1b[0m.\n    \x1b[1m-C\x1b[m \x1b[4mpolicy1,policy2...\x1b[0m, \x1b[1m--check-thresholds\x1b[m[=\x1b[4mpolicy1,policy2...\x1b[0m]\n        Only check trigger thresholds without applying policy actions.\n        If no policy is specified (or 'all'), check all triggers.\n");
    s
}

fn run_help() -> String {
    let mut s = String::new();
    s.push_str("\x1b[1mPolicy run options:\x1b[m\n    \x1b[4margs\x1b[0m\n       Comma-separated list of <param>=<value>.\n           e.g. --run=cleanup(target=user:foo,max-count=1000)\n       The following parameters are allowed:\n       \x1b[1mtarget\x1b[m=\x1b[4mtgt\x1b[0m\n           Targeted subset of entries for the policy run.\n           \x1b[4mtgt\x1b[0m can be one of:\n               \x1b[1mall\x1b[m (all entries), \x1b[1muser\x1b[m:\x1b[4musername\x1b[0m, \x1b[1mgroup\x1b[m:\x1b[4mgrpname\x1b[0m,\n               \x1b[1mfile\x1b[m:\x1b[4mpath\x1b[0m, \x1b[1mclass\x1b[m:\x1b[4mfileclass\x1b[0m");
    if cfg!(feature = "lustre") {
        s.push_str(", \x1b[1most\x1b[m:\x1b[4most_idx\x1b[0m, \x1b[1mpool\x1b[m:\x1b[4mpoolname\x1b[0m,\n               \x1b[1mprojid\x1b[m:\x1b[4mprojid\x1b[0m");
    }
    s.push_str(".\n       \x1b[1mmax-count\x1b[m=\x1b[4mnbr\x1b[0m\n           Max number of actions to execute for a policy run.\n       \x1b[1mmax-vol\x1b[m=\x1b[4msize\x1b[0m\n           Max volume of entries impacted by a policy run.\n       \x1b[1mtarget-usage\x1b[m=\x1b[4mpct\x1b[0m\n           Targeted filesystem or OST usage for a policy run, in percent.\n\n    \x1b[1m-t\x1b[m \x1b[4mtgt\x1b[0m, \x1b[1m--target\x1b[m=\x1b[4mtgt\x1b[0m\n        Specify the default target for policy runs (see target syntax above).\n    \x1b[1m--target-usage\x1b[m=\x1b[4mpct\x1b[0m\n       Specifies the default target disk usage (in pct) for 'all', 'ost' or 'pool' targets.\n    \x1b[1m-I\x1b[m, \x1b[1m--ignore-conditions\x1b[m\n        Apply policy to all entries in policy scope, without checking policy rule conditions.\n    \x1b[1m-F\x1b[m, \x1b[1m--force\x1b[m\n        Force applying policies even if no full scan has never been done (partial DB contents).\n    \x1b[1m--no-limit\x1b[m\n        Don't limit the maximum number/volume of policy actions per pass.\n    \x1b[1m--dry-run\x1b[m\n        Only report policy actions that would be performed without really doing them.\n        Note: the Lamplighter database is updated as if the reported actions were really done.\n    \x1b[1m--force-all\x1b[m\n        Force applying a policy to all eligible entries, without considering\n        policy limits and rule conditions.\n        This is equivalent to: --once --no-limit --ignore-conditions --force\n");
    s
}

fn scan_help() -> String {
    let mut s = String::new();
    s.push_str("\x1b[1mScanning options:\x1b[m\n    \x1b[1m--no-gc\x1b[m\n        Garbage collection of entries in DB is a long operation when terminating\n        a scan. This skips this operation if you don't care about removed\n        entries (or don't expect entries to be removed).\n        This is also recommended for partial scanning (see -scan=dir option).\n");
    s
}

fn output_help() -> String {
    let mut s = String::new();
    s.push_str("\x1b[1mOutput options:\x1b[m\n    \x1b[1m--diff\x1b[m=\x1b[4mattrset\x1b[0m\n        When scanning or reading changelogs, display changes for the given set of attributes (to stdout).\n        \x1b[4mattrset\x1b[0m is a list of values in: path,posix,stripe,all,status,notimes,noatime.\n");
    s
}

fn behavior_help() -> String {
    let mut s = String::new();
    s.push_str("\x1b[1mBehavior options:\x1b[m\n    \x1b[1m-O\x1b[m, \x1b[1m--once\x1b[m\n        Perform only one pass of the specified action and exit.\n    \x1b[1m-d\x1b[m, \x1b[1m--detach\x1b[m\n        Daemonize the process (detach from parent process).\n    \x1b[1m--alter-db\x1b[m\n        Allow database schema modifications (backup your DB before using this).\n");
    s
}

fn config_help() -> String {
    let mut s = String::new();
    s.push_str("\x1b[1mConfig file options:\x1b[m\n    \x1b[1m-f\x1b[m \x1b[4mcfg_file\x1b[0m, \x1b[1m--config-file=\x1b[m\x1b[4mcfg_file\x1b[0m\n        Path to configuration file (or short name).\n    \x1b[1m-T\x1b[m \x1b[4moutput_file\x1b[0m, \x1b[1m--template\x1b[m[=\x1b[4moutput_file\x1b[0m]\n        Write a configuration file template to the specified file.\n    \x1b[1m-D\x1b[m, \x1b[1m--defaults\x1b[m\n        Display default configuration values.\n    \x1b[1m--test-syntax\x1b[m\n        Check configuration file and exit.\n    \x1b[1m--list-policies\x1b[m\n        Display the policies of the configuration (JSON) and exit.\n");
    s
}

fn log_help() -> String {
    let mut s = String::new();
    s.push_str("\x1b[1mLog options:\x1b[m\n    \x1b[1m-L\x1b[m \x1b[4mlogfile\x1b[0m, \x1b[1m--log-file=\x1b[m\x1b[4mlogfile\x1b[0m\n        Force the path to the log file (overrides configuration value).\n        Special values \"stdout\" and \"stderr\" can be used.\n    \x1b[1m-l\x1b[m \x1b[4mloglevel\x1b[0m, \x1b[1m--log-level=\x1b[m\x1b[4mloglevel\x1b[0m\n        Force the log verbosity level (overrides configuration value).\n        Allowed values: CRIT, MAJOR, EVENT, VERB, DEBUG, FULL.\n");
    s
}

fn misc_help() -> String {
    let mut s = String::new();
    s.push_str("\x1b[1mMiscellaneous options:\x1b[m\n    \x1b[1m-h\x1b[m, \x1b[1m--help\x1b[m\n        Display a short help about command line options.\n    \x1b[1m-V\x1b[m, \x1b[1m--version\x1b[m\n        Display version info\n    \x1b[1m-p\x1b[m \x1b[4mpidfile\x1b[0m, \x1b[1m--pid-file=\x1b[m\x1b[4mpidfile\x1b[0m\n         Pid file (used for service management).\n");
    s
}

/// display_help
pub fn help(bin: &str) -> String {
    let mut s = cmd_help().replace("%s", bin);
    s.push('\n');
    for part in [action_help(), run_help(), scan_help(), output_help(), behavior_help(), config_help(), log_help()] {
        s.push_str(&part);
        s.push('\n');
    }
    s.push_str(&misc_help());
    s
}

/// display_version
pub fn version() -> String {
    use lamplighter_common::build::*;
    let mut s = String::from("\n");
    s += &format!("Product:         {PACKAGE}\n");
    s += &format!("Version:         {VERSION}-{RELEASE}\n");
    s += &format!("Build:           {BUILD_DATE}\n");
    s += "\nCompilation switches:\n";
    if cfg!(feature = "lustre") {
        s += "    Lustre filesystems\n";
        if let Some(v) = lustre_version() {
            s += &format!("    Lustre Version: {v}\n");
        }
    } else {
        s += "    Posix filesystems\n";
    }
    s += if cfg!(feature = "fid") { "    Address entries by FID\n" } else { "    Address entries by path\n" };
    // (C prints the multiple-MDT line only without DNE, which every
    // changelog build has)
    s += if cfg!(feature = "changelogs") { "    MDT Changelogs supported\n" } else { "    MDT Changelogs disabled\n" };
    s += "\nDatabase binding: MySQL\n\n";
    s += &format!("Report bugs to: <{BUGREPORT}>\n\n");
    s
}

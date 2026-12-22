//! Build and launch `zingolib-cli`, by default mixnet-capable.
//!
//! Usage: `run-cli [--nakednet] [--debug] [--features <list>]
//! [--target-dir <dir>] [--build-only] [<zingolib-cli args...>]`. Those flags
//! are consumed wherever they appear (as are the retired `--nym` and
//! `--release`, no-ops now that they name the defaults); every other
//! argument is forwarded to `zingolib-cli` unchanged. The build is a release
//! build unless `--debug` asks otherwise. `--build-only` stops after the
//! build, which is how a caller pays the compile once
//! before timing anything, and `--target-dir` gives a build its own
//! directory, which is how two differently-featured builds stand side by
//! side without either rebuilding the other.
//!
//! Every build carries the mixnet transport in process. `--nakednet` adds
//! the `experimental-nakednet` feature: a build whose session starts no Nym
//! client and connects directly.
//!
//! The launched session decides its own connectivity: first boot is offline,
//! and only a consent act — a stored standing Connectivity Consent from a
//! previous run, an explicit `--online`/`--server` passed through in the
//! trailing arguments, or the in-session `network on` command (ADR 0026) —
//! takes it online (ADR 0025). This tool implies no consent.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::{exit, Command};

use workbench::repo_root;

const PROG: &str = "run-cli";

/// The flag naming the cargo features the build adds.
const FEATURES_FLAG: &str = "--features";

const NAKEDNET_FEATURE: &str = "experimental-nakednet";

const NAKEDNET_SENDS_FLAG: &str = "--nakednet-sends";

const OFFLINE_FLAG: &str = "--offline";

fn adds_the_opt_in(cli_args: &[&String]) -> bool {
    !cli_args
        .iter()
        .any(|arg| [NAKEDNET_SENDS_FLAG, OFFLINE_FLAG].contains(&arg.as_str()))
}

/// The flag naming the directory the build writes its artifacts to.
const TARGET_DIR_FLAG: &str = "--target-dir";

/// The flags this tool consumes together with the value that follows them.
const VALUE_FLAGS: [&str; 2] = [FEATURES_FLAG, TARGET_DIR_FLAG];

/// The flags this tool consumes on their own.
const BARE_FLAGS: [&str; 5] = [
    "--nym",
    "--release",
    "--nakednet",
    "--build-only",
    "--debug",
];

/// The value following `flag`, which reaches the cargo build and not the CLI.
fn value_of(args: &[String], flag: &str) -> Result<Option<String>, Vec<String>> {
    args.iter()
        .position(|arg| arg == flag)
        .map(|at| {
            args.get(at + 1)
                .cloned()
                .ok_or_else(|| vec![format!("{flag} needs a value")])
        })
        .transpose()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match launch(&args) {
        Ok(code) => exit(code),
        Err(lines) => {
            for line in lines {
                eprintln!("{PROG}: {line}");
            }
            exit(1);
        }
    }
}

/// Build the CLI, run it to completion, and return its exit code.
fn launch(args: &[String]) -> Result<i32, Vec<String>> {
    let nakednet = args.iter().any(|arg| arg == "--nakednet");
    let nym_flag = args.iter().any(|arg| arg == "--nym");
    if nakednet && nym_flag {
        return Err(vec![
            "--nakednet and --nym contradict each other; pass --nakednet for a \
         plain build, or nothing for the mixnet default"
                .to_string(),
        ]);
    }
    if nym_flag {
        eprintln!("{PROG}: note: --nym is now the default and the flag is ignored");
    }
    let debug = args.iter().any(|arg| arg == "--debug");
    let release_flag = args.iter().any(|arg| arg == "--release");
    if debug && release_flag {
        return Err(vec![
            "--debug and --release contradict each other; pass --debug for a \
         debug build, or nothing for the release default"
                .to_string(),
        ]);
    }
    if release_flag {
        eprintln!("{PROG}: note: --release is now the default and the flag is ignored");
    }
    let nym = !nakednet;
    let release = !debug;
    let build_only = args.iter().any(|arg| arg == "--build-only");
    let features = value_of(args, FEATURES_FLAG)?;
    let target_dir = value_of(args, TARGET_DIR_FLAG)?;
    let mut skip_value = false;
    let cli_args: Vec<&String> = args
        .iter()
        .filter(|arg| {
            if skip_value {
                skip_value = false;
                return false;
            }
            if VALUE_FLAGS.contains(&arg.as_str()) {
                skip_value = true;
                return false;
            }
            !BARE_FLAGS.contains(&arg.as_str())
        })
        .collect();

    let root = repo_root()?;
    let profile = if release { "release" } else { "debug" };
    // Naming a build directory is what lets two differently-featured builds
    // stand side by side, so a caller alternating between them pays no
    // rebuild at each switch.
    let builds = target_dir
        .as_ref()
        .map_or_else(|| root.join("target"), PathBuf::from);

    let mut build = Command::new("cargo");
    build
        .current_dir(&root)
        .args(["build", "-p", "zingolib-cli"]);
    if target_dir.is_some() {
        build.arg(TARGET_DIR_FLAG).arg(&builds);
    }
    if release {
        build.arg("--release");
    }
    if !nym {
        build.arg(FEATURES_FLAG).arg(NAKEDNET_FEATURE);
    }
    // Named by the caller, never chosen here: a feature that suspends a
    // ratified refusal is the caller's deliberate act, and burying the
    // choice in this tool would make every invocation carry it silently.
    if let Some(features) = &features {
        build.arg(FEATURES_FLAG).arg(features);
    }
    let status = build
        .status()
        .map_err(|e| vec![format!("failed to run cargo build: {e}")])?;
    if !status.success() {
        return Err(vec![format!(
            "cargo build of zingolib-cli failed ({status})"
        )]);
    }

    let beside = builds.join(profile);

    if build_only {
        eprintln!(
            "{PROG}: built the {profile} CLI into {} and stopped; no session was launched",
            beside.display()
        );
        return Ok(0);
    }

    let cli = beside.join(format!("zingolib-cli{}", std::env::consts::EXE_SUFFIX));
    let mut session = Command::new(&cli);
    if !nym && adds_the_opt_in(&cli_args) {
        session.arg(NAKEDNET_SENDS_FLAG);
    }
    let cli_status = session
        .args(&cli_args)
        .status()
        .map_err(|e| vec![format!("failed to launch {}: {e}", cli.display())]);

    Ok(cli_status?.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::{adds_the_opt_in, NAKEDNET_SENDS_FLAG, OFFLINE_FLAG};

    fn forwarded(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_string()).collect()
    }

    #[test]
    fn the_launcher_adds_the_opt_in_unless_the_session_is_offline_or_already_opts_in() {
        let online = forwarded(&["--online", "balance"]);
        let offline = forwarded(&[OFFLINE_FLAG]);
        let opted_in = forwarded(&[NAKEDNET_SENDS_FLAG, "--online"]);

        assert!(adds_the_opt_in(&online.iter().collect::<Vec<_>>()));
        assert!(!adds_the_opt_in(&offline.iter().collect::<Vec<_>>()));
        assert!(!adds_the_opt_in(&opted_in.iter().collect::<Vec<_>>()));
    }
}

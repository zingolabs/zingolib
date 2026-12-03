//! The spawnable Nym mixnet SOCKS5 proxy process (ADR 0011, consumption
//! model A).
//!
//! The wallet bundles this binary and spawns it as a child process. On
//! startup it connects a [`NymProxy`] to the Nym
//! mixnet, then prints its local SOCKS5 address to stdout as a single line:
//!
//! ```text
//! SOCKS5_ADDR=127.0.0.1:43210
//! ```
//!
//! The bound Exit Node and the address are announced the moment the bind
//! completes; end-to-end verification belongs to the session's sweep, and
//! every later Transmission doubles as a probe.
//!
//! The parent reads the announced line to learn where to dial, then routes send
//! and price-fetch traffic through it. The process serves until either it is
//! interrupted (`Ctrl-C` for a standalone run) or its stdin closes, the
//! signal that the parent wallet has gone, since the supervisor holds that
//! pipe open for the child's whole life. On either it disconnects from the
//! mixnet cleanly. The stdin watchdog is what guarantees no orphaned proxy
//! outlives its parent, even a parent killed with `SIGKILL`. Startup failures
//! are reported on stderr with a non-zero exit so the parent can surface a
//! Mixnet Mode error rather than silently falling back to nakednet.
//!
//! This binary builds only with the `nym` feature and only in this crate's
//! own lockfile, where the nym-sdk stack resolves independently of the
//! parent workspace's crypto-common pin.
#![forbid(unsafe_code)]

use std::io::Write as _;
use tokio::io::AsyncReadExt as _;
use zl_netutils::{
    NYM_EXIT_LINE_PREFIX, NYM_STATUS_LINE_PREFIX, NymProxy, SOCKS5_ADDR_LINE_PREFIX, exit,
};

#[tokio::main]
async fn main() -> std::process::ExitCode {
    match run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("nym-proxy: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// Why the proxy process stopped short of serving.
#[derive(Debug, thiserror::Error)]
enum ProxyExit {
    /// The argument grammar refused what the parent passed.
    #[error(transparent)]
    Arguments(#[from] ArgumentsError),
    /// The mixnet refused the discovery or the bootstrap.
    #[error(transparent)]
    Nym(#[from] zl_netutils::NymProxyError),
    /// The interrupt handler could not be installed.
    #[error("the interrupt handler failed")]
    Interrupt(#[source] std::io::Error),
}

async fn run() -> Result<(), ProxyExit> {
    // The parent's one window onto the exit directory: it cannot query the
    // Nym API itself, since the nym stack resolves only in this lockfile.
    let exit_node = match parse_arguments(std::env::args().skip(1))? {
        Arguments::Discover => {
            for exit_node in NymProxy::discover_exit_nodes().await? {
                emit(format!("{NYM_EXIT_LINE_PREFIX}{exit_node}"));
            }
            return Ok(());
        }
        Arguments::Bind(exit_node) => exit_node,
    };

    // The stdin watchdog covers the bootstrap too: a parent that dies while
    // this child is still binding its exit must take the child with it, not
    // leave an orphan to finish bootstrapping against a closed pipe.
    let proxy = tokio::select! {
        _ = wait_for_parent_exit() => return Ok(()),
        outcome = bootstrap(exit_node) => outcome?,
    };

    // Serve until either the parent goes away (stdin closes — the durable
    // coupling that survives even a SIGKILL of the parent) or an interrupt
    // arrives (Ctrl-C for a standalone run). Then disconnect cleanly.
    tokio::select! {
        _ = wait_for_parent_exit() => {}
        result = tokio::signal::ctrl_c() => { result.map_err(ProxyExit::Interrupt)?; }
    }
    proxy.disconnect().await;
    Ok(())
}

/// - Writes a status line, the bound Exit Node, and the SOCKS5 address to
///   stdout.
/// - Connects a mixnet client to `exit_node` over the network.
async fn bootstrap(exit_node: exit::ExitNodeId) -> Result<NymProxy, ProxyExit> {
    // Narrate the bootstrap on stdout so the parent supervisor can surface
    // live progress (`nym status`) instead of an opaque wait.
    emit(format!("{NYM_STATUS_LINE_PREFIX}binding the drawn exit"));
    let proxy = NymProxy::bind(exit_node).await?;

    emit(format!("{NYM_EXIT_LINE_PREFIX}{}", proxy.exit_node()));
    emit(format!("{SOCKS5_ADDR_LINE_PREFIX}{}", proxy.socks5_addr()));
    Ok(proxy)
}

/// Write one line to stdout, flushed, swallowing write errors: a broken pipe
/// means the parent is gone, which the stdin watchdog turns into a clean
/// exit — a panicking `println!` must never race it onto the terminal.
fn emit(line: String) {
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{line}");
    let _ = stdout.flush();
}

#[derive(Debug, PartialEq, Eq)]
enum Arguments {
    Discover,
    Bind(exit::ExitNodeId),
}

/// A refusal of the proxy binary's argument grammar.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
enum ArgumentsError {
    /// `--exit` arrived without an Exit Node identity.
    #[error("--exit needs an Exit Node identity")]
    MissingExitIdentity,
    #[error("--exit names a blank Exit Node identity")]
    BlankExitIdentity(#[from] exit::BlankExitNodeId),
    #[error("--exit names a second Exit Node, and a proxy binds one")]
    SecondExit,
    #[error("no --exit names the Exit Node to bind")]
    NoExit,
    /// An argument outside the grammar.
    #[error("unknown argument: {argument}")]
    UnknownArgument {
        /// The argument the grammar does not know.
        argument: String,
    },
}

fn parse_arguments(mut args: impl Iterator<Item = String>) -> Result<Arguments, ArgumentsError> {
    let mut exit_node = None;
    let mut discover = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--discover" => discover = true,
            "--exit" => {
                let identity = args.next().ok_or(ArgumentsError::MissingExitIdentity)?;
                let drawn = exit::ExitNodeId::parse(&identity)?;
                if exit_node.replace(drawn).is_some() {
                    return Err(ArgumentsError::SecondExit);
                }
            }
            other => {
                return Err(ArgumentsError::UnknownArgument {
                    argument: other.to_string(),
                });
            }
        }
    }
    match (discover, exit_node) {
        (true, _) => Ok(Arguments::Discover),
        (false, Some(exit_node)) => Ok(Arguments::Bind(exit_node)),
        (false, None) => Err(ArgumentsError::NoExit),
    }
}

/// Resolves when stdin reaches EOF, which happens when the parent closes its
/// end of the pipe, on a clean exit, a panic, or a SIGKILL. Any read error is
/// also treated as "parent gone". Bytes on stdin are ignored: the pipe's
/// openness, not its content, is the signal. For a standalone run stdin is the
/// terminal, which never reaches EOF, so this simply never resolves and
/// Ctrl-C drives shutdown instead.
async fn wait_for_parent_exit() {
    let mut stdin = tokio::io::stdin();
    let mut scratch = [0u8; 64];
    loop {
        match stdin.read(&mut scratch).await {
            Ok(0) | Err(_) => return,
            Ok(_) => continue,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_arguments;
    use zl_netutils::exit::{BlankExitNodeId, ExitNodeId};

    fn parse(args: &[&str]) -> Result<super::Arguments, super::ArgumentsError> {
        parse_arguments(args.iter().map(ToString::to_string))
    }

    fn bind(identity: &str) -> Result<super::Arguments, super::ArgumentsError> {
        Ok(super::Arguments::Bind(ExitNodeId::parse(identity)?))
    }

    fn unknown(argument: &str) -> Result<super::Arguments, super::ArgumentsError> {
        Err(super::ArgumentsError::UnknownArgument {
            argument: argument.to_string(),
        })
    }

    /// HYPOTHESIS: each grammar refusal is a distinct typed variant, so a
    /// wrapper matches the refusal instead of parsing prose. Falsified if a
    /// refusal loses its variant or its payload.
    #[test]
    fn refusals_are_typed_variants() {
        assert_eq!(
            parse(&["--exit"]),
            Err(super::ArgumentsError::MissingExitIdentity)
        );
        assert_eq!(
            parse(&["--exit", " "]),
            Err(super::ArgumentsError::BlankExitIdentity(BlankExitNodeId))
        );
        assert_eq!(parse(&["--bogus"]), unknown("--bogus"));
    }

    /// HYPOTHESIS: the retired `--responsiveness` flag refuses as an unknown
    /// argument, so a version-skewed older parent is diagnosed loudly rather
    /// than silently accepted.
    #[test]
    fn the_retired_class_flag_refuses_as_unknown() {
        assert_eq!(
            parse(&["--responsiveness", "prioritise-speed"]),
            unknown("--responsiveness")
        );
    }

    /// HYPOTHESIS: a proxy binds exactly one Exit Node, so the grammar
    /// yields the one identity `--exit` names and refuses a spawn that
    /// names none or names two. Falsified if either spawn parses.
    #[test]
    fn the_grammar_names_exactly_one_exit() {
        assert_eq!(parse(&["--exit", "id-a"]), bind("id-a"));
        assert_eq!(parse(&[]), Err(super::ArgumentsError::NoExit));
        assert_eq!(
            parse(&["--exit", "id-a", "--exit", "id-b"]),
            Err(super::ArgumentsError::SecondExit)
        );
    }

    /// HYPOTHESIS: `--discover` selects the directory printout and binds
    /// nothing, with or without an exit named beside it.
    #[test]
    fn the_discover_flag_selects_the_printout() {
        assert_eq!(parse(&["--discover"]), Ok(super::Arguments::Discover));
        assert_eq!(
            parse(&["--discover", "--exit", "id-a"]),
            Ok(super::Arguments::Discover)
        );
    }
}

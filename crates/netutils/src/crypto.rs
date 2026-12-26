//! Process-level rustls `CryptoProvider` management.

use std::sync::Arc;

use rustls::crypto::CryptoProvider;

/// Installs rustls's `aws-lc-rs` provider as the process-level default
/// if no provider is installed yet.
///
/// Call this before constructing anything that builds a rustls config.
/// rustls's own auto-selection is unreliable here: it works only when
/// exactly one of rustls's `ring` / `aws_lc_rs` features is enabled, and
/// dependency feature-unification can silently enable both, which panics
/// at runtime. Installing explicitly removes that dependence on the
/// feature graph.
///
/// aws-lc-rs is the workspace's sole provider (ring is excised): it is
/// the only rustls provider with post-quantum key exchange, and the
/// workspace enables rustls's `prefer-post-quantum` feature so the
/// X25519MLKEM768 hybrid group leads outbound (client-role) handshakes.
///
/// The process default is first-install-wins, so an embedder (e.g. a
/// mobile wallet) that has already installed a provider keeps it and
/// this crate handshakes through that provider instead.
pub fn ensure_default_crypto_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        // A racing concurrent install is the only error case; either
        // install serves.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    }
}

/// - Installs rustls's `aws-lc-rs` provider as the process-level default if no provider is
///   installed yet.
pub(crate) fn process_crypto_provider() -> Arc<CryptoProvider> {
    ensure_default_crypto_provider();
    installed_or_aws_lc(CryptoProvider::get_default())
}

fn installed_or_aws_lc(installed: Option<&Arc<CryptoProvider>>) -> Arc<CryptoProvider> {
    match installed {
        Some(provider) => Arc::clone(provider),
        None => Arc::new(rustls::crypto::aws_lc_rs::default_provider()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rustls::crypto::aws_lc_rs;

    use super::installed_or_aws_lc;

    #[test]
    fn an_installed_provider_is_returned_itself() {
        let installed = Arc::new(aws_lc_rs::default_provider());

        let chosen = installed_or_aws_lc(Some(&installed));

        assert!(Arc::ptr_eq(&chosen, &installed));
    }

    #[test]
    fn no_installed_provider_gives_the_aws_lc_rs_suites() {
        let chosen = installed_or_aws_lc(None);

        let chosen_suites: Vec<_> = chosen.cipher_suites.iter().map(|s| s.suite()).collect();
        let aws_lc_suites: Vec<_> = aws_lc_rs::default_provider()
            .cipher_suites
            .iter()
            .map(|s| s.suite())
            .collect();
        assert_eq!(chosen_suites, aws_lc_suites);
    }
}

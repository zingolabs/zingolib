pub(crate) struct TrustedRoots(rustls::RootCertStore);

impl TrustedRoots {
    pub(crate) fn mozilla() -> Self {
        Self(crate::mozilla_roots())
    }

    #[cfg(test)]
    pub(crate) fn for_tests(roots: rustls::RootCertStore) -> Self {
        Self(roots)
    }

    pub(super) fn into_store(self) -> rustls::RootCertStore {
        self.0
    }
}

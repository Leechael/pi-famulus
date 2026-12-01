use std::sync::{Arc, OnceLock};

/// The platform trust store, loaded once per process: on macOS the Keychain
/// walk costs about 200ms and would otherwise block a runtime worker per use.
pub(super) fn native_roots() -> Arc<rustls::RootCertStore> {
    static ROOTS: OnceLock<Arc<rustls::RootCertStore>> = OnceLock::new();
    ROOTS
        .get_or_init(|| {
            let loaded = rustls_native_certs::load_native_certs();
            for error in &loaded.errors {
                eprintln!("intercom tls: platform trust store: {error}");
            }
            let mut roots = rustls::RootCertStore::empty();
            for certificate in loaded.certs {
                if let Err(error) = roots.add(certificate) {
                    eprintln!("intercom tls: ignored platform certificate: {error}");
                }
            }
            Arc::new(roots)
        })
        .clone()
}

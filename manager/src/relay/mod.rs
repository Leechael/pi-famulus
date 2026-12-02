pub mod store;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivationError {
    EncryptionRequired,
    InvalidRelayConfig,
}

impl std::fmt::Display for ActivationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::EncryptionRequired => "EncryptionRequired: relay device messaging requires end-to-end encryption (M2-4b)",
            Self::InvalidRelayConfig => "InvalidRelayConfig: messaging.relay requires a wss://host[:port]/relay/v1 URL and a 64-digit SHA-256 SPKI pin",
        })
    }
}

impl std::error::Error for ActivationError {}

/// Shared listen/dial gate. Only the in-process fixtures can reach the listener.
pub fn require_device_encryption() -> Result<(), ActivationError> {
    Err(ActivationError::EncryptionRequired)
}

// Unreachable from the shipped command/config until M2-4b.
#[allow(dead_code)]
mod admission;
#[allow(dead_code)]
mod serve;
#[cfg(test)]
mod tests;
#[allow(dead_code)]
mod wire;

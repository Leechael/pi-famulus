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

// No listener or wire admission in shipped builds until M2-4b.
#[cfg(test)]
mod admission;
#[cfg(test)]
mod directory;
#[cfg(test)]
mod fixture_client;
#[cfg(test)]
mod fixture_send;
#[cfg(test)]
mod manifest;
#[cfg(test)]
mod serve;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod wire;

pub mod store;

// The server stays in the conformance harness; shipped managers only dial.
#[cfg(test)]
mod admission;
pub(crate) mod client;
pub(crate) mod directory;
pub(crate) mod endpoint;
pub(crate) mod manifest;
#[cfg(test)]
mod serve;
pub(crate) mod submission;
#[cfg(test)]
pub(crate) mod tests;
pub(crate) mod wire;

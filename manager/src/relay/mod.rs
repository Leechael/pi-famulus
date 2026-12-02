pub mod store;

// Unreachable from the shipped command/config until M2-4b.
#[allow(dead_code)]
mod admission;
#[allow(dead_code)]
mod serve;
#[cfg(test)]
mod tests;
#[allow(dead_code)]
mod wire;

//! One integration binary for tests that used to each link blvm-node.
//! The bodies live under tests/bundled so Cargo does not discover them.

#[cfg(feature = "dandelion")]
#[path = "bundled/dandelion/dandelion_property.rs"]
mod dandelion_property;

#[cfg(feature = "dandelion")]
#[path = "bundled/dandelion/dandelion_relay_integration.rs"]
mod dandelion_relay_integration;

#[cfg(feature = "dandelion")]
#[path = "bundled/dandelion/dandelion_suite.rs"]
mod dandelion_suite;

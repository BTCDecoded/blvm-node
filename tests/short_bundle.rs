//! One integration binary for tests that used to each link blvm-node.
//! The bodies live under tests/bundled so Cargo does not discover them.

#[path = "bundled/short/config_validate_security_tests.rs"]
mod config_validate_security_tests;

#[path = "bundled/short/erlay_short_id_tests.rs"]
mod erlay_short_id_tests;

#[path = "bundled/short/event_publisher_tests.rs"]
mod event_publisher_tests;

#[path = "bundled/short/heed3_tests.rs"]
mod heed3_tests;

#[path = "bundled/short/ibd_resume_gap.rs"]
mod ibd_resume_gap;

#[path = "bundled/short/iroh_peer_tracking_tests.rs"]
mod iroh_peer_tracking_tests;

#[path = "bundled/short/peer_stats_tests.rs"]
mod peer_stats_tests;

#[path = "bundled/short/protocol_message_processing_tests.rs"]
mod protocol_message_processing_tests;

#[path = "bundled/short/rpc_routing_tests.rs"]
mod rpc_routing_tests;

#[path = "bundled/short/signet_connect.rs"]
mod signet_connect;

#[path = "bundled/short/storage_arcs_tests.rs"]
mod storage_arcs_tests;

#[path = "bundled/short/storage_heed3_integration_tests.rs"]
mod storage_heed3_integration_tests;

#[path = "bundled/short/tcp_transport_tests.rs"]
mod tcp_transport_tests;

//! One integration binary for tests that used to each link blvm-node.
//! The bodies live under tests/bundled so Cargo does not discover them.

#[path = "bundled/module_short/module_api_hub_edge_cases_tests.rs"]
mod module_api_hub_edge_cases_tests;

#[path = "bundled/module_short/module_audit_rpc_tests.rs"]
mod module_audit_rpc_tests;

#[path = "bundled/module_short/module_manager_tests.rs"]
mod module_manager_tests;

#[path = "bundled/module_short/module_process_monitor_tests.rs"]
mod module_process_monitor_tests;

#[path = "bundled/module_short/module_process_sharing_tests.rs"]
mod module_process_sharing_tests;

#[path = "bundled/module_short/module_security_permissions_tests.rs"]
mod module_security_permissions_tests;

#[path = "bundled/module_short/module_security_validator_tests.rs"]
mod module_security_validator_tests;

#[path = "bundled/module_short/module_version_auto_load_tests.rs"]
mod module_version_auto_load_tests;

//! One integration binary for tests that used to each link blvm-node.
//! The bodies live under tests/bundled so Cargo does not discover them.

#[path = "bundled/utils/utils_arc_tests.rs"]
mod utils_arc_tests;

#[path = "bundled/utils/utils_async_helpers_tests.rs"]
mod utils_async_helpers_tests;

#[path = "bundled/utils/utils_env_tests.rs"]
mod utils_env_tests;

#[path = "bundled/utils/utils_error_tests.rs"]
mod utils_error_tests;

#[path = "bundled/utils/utils_lock_tests.rs"]
mod utils_lock_tests;

#[path = "bundled/utils/utils_option_tests.rs"]
mod utils_option_tests;

#[path = "bundled/utils/utils_signal_tests.rs"]
mod utils_signal_tests;

#[path = "bundled/utils/utils_time_tests.rs"]
mod utils_time_tests;

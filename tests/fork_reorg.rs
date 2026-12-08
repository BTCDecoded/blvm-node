//! One integration binary for tests that used to each link blvm-node.
//! The bodies live under tests/bundled so Cargo does not discover them.

#[path = "bundled/fork_reorg/fork_reorg_chaintips.rs"]
mod fork_reorg_chaintips;

#[path = "bundled/fork_reorg/fork_reorg_equal_work.rs"]
mod fork_reorg_equal_work;

#[path = "bundled/fork_reorg/fork_reorg_events.rs"]
mod fork_reorg_events;

#[path = "bundled/fork_reorg/fork_reorg_regtest.rs"]
mod fork_reorg_regtest;

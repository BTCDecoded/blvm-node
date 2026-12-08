//! One integration binary for tests that used to each link blvm-node.
//! The bodies live under tests/bundled so Cargo does not discover them.

#[path = "bundled/line_qa/line_qa_config_bitcoin_core_convert.rs"]
mod line_qa_config_bitcoin_core_convert;

#[path = "bundled/line_qa/line_qa_config_ibd.rs"]
mod line_qa_config_ibd;

#[path = "bundled/line_qa/line_qa_config_mod.rs"]
mod line_qa_config_mod;

#[path = "bundled/line_qa/line_qa_module_api_hub.rs"]
mod line_qa_module_api_hub;

#[path = "bundled/line_qa/line_qa_module_api_node_api.rs"]
mod line_qa_module_api_node_api;

#[path = "bundled/line_qa/line_qa_module_api_node_api_ipc.rs"]
mod line_qa_module_api_node_api_ipc;

#[path = "bundled/line_qa/line_qa_module_http_mod.rs"]
mod line_qa_module_http_mod;

#[path = "bundled/line_qa/line_qa_module_ipc_protocol.rs"]
mod line_qa_module_ipc_protocol;

#[path = "bundled/line_qa/line_qa_module_ipc_server.rs"]
mod line_qa_module_ipc_server;

#[path = "bundled/line_qa/line_qa_module_manager.rs"]
mod line_qa_module_manager;

#[path = "bundled/line_qa/line_qa_module_sandbox_landlock.rs"]
mod line_qa_module_sandbox_landlock;

#[path = "bundled/line_qa/line_qa_module_services_host.rs"]
mod line_qa_module_services_host;

#[path = "bundled/line_qa/line_qa_module_timers_service.rs"]
mod line_qa_module_timers_service;

#[path = "bundled/line_qa/line_qa_module_timers_types.rs"]
mod line_qa_module_timers_types;

#[path = "bundled/line_qa/line_qa_module_traits.rs"]
mod line_qa_module_traits;

#[path = "bundled/line_qa/line_qa_network_address_db.rs"]
mod line_qa_network_address_db;

#[path = "bundled/line_qa/line_qa_network_block_announced_sync.rs"]
mod line_qa_network_block_announced_sync;

#[path = "bundled/line_qa/line_qa_network_compact_blocks.rs"]
mod line_qa_network_compact_blocks;

#[path = "bundled/line_qa/line_qa_network_lan_security.rs"]
mod line_qa_network_lan_security;

#[path = "bundled/line_qa/line_qa_network_network_manager.rs"]
mod line_qa_network_network_manager;

#[path = "bundled/line_qa/line_qa_network_peer.rs"]
mod line_qa_network_peer;

#[path = "bundled/line_qa/line_qa_network_peer_connections.rs"]
mod line_qa_network_peer_connections;

#[path = "bundled/line_qa/line_qa_network_peer_scoring.rs"]
mod line_qa_network_peer_scoring;

#[path = "bundled/line_qa/line_qa_network_protocol.rs"]
mod line_qa_network_protocol;

#[path = "bundled/line_qa/line_qa_network_utxo_commitments_client.rs"]
mod line_qa_network_utxo_commitments_client;

#[path = "bundled/line_qa/line_qa_node_fee_estimator_mod.rs"]
mod line_qa_node_fee_estimator_mod;

#[path = "bundled/line_qa/line_qa_node_mempool.rs"]
mod line_qa_node_mempool;

#[path = "bundled/line_qa/line_qa_node_mempool_rejects.rs"]
mod line_qa_node_mempool_rejects;

#[path = "bundled/line_qa/line_qa_node_miner.rs"]
mod line_qa_node_miner;

#[path = "bundled/line_qa/line_qa_node_mod.rs"]
mod line_qa_node_mod;

#[path = "bundled/line_qa/line_qa_node_parallel_ibd_local_block.rs"]
mod line_qa_node_parallel_ibd_local_block;

#[path = "bundled/line_qa/line_qa_node_parallel_ibd_mod.rs"]
mod line_qa_node_parallel_ibd_mod;

#[path = "bundled/line_qa/line_qa_node_reorg_executor.rs"]
mod line_qa_node_reorg_executor;

#[path = "bundled/line_qa/line_qa_node_sync.rs"]
mod line_qa_node_sync;

#[path = "bundled/line_qa/line_qa_rpc_auth_impl.rs"]
mod line_qa_rpc_auth_impl;

#[path = "bundled/line_qa/line_qa_rpc_blockchain.rs"]
mod line_qa_rpc_blockchain;

#[path = "bundled/line_qa/line_qa_rpc_control.rs"]
mod line_qa_rpc_control;

#[path = "bundled/line_qa/line_qa_rpc_mempool.rs"]
mod line_qa_rpc_mempool;

#[path = "bundled/line_qa/line_qa_rpc_mining.rs"]
mod line_qa_rpc_mining;

#[path = "bundled/line_qa/line_qa_rpc_mod.rs"]
mod line_qa_rpc_mod;

#[path = "bundled/line_qa/line_qa_rpc_network.rs"]
mod line_qa_rpc_network;

#[path = "bundled/line_qa/line_qa_rpc_rawtx.rs"]
mod line_qa_rpc_rawtx;

#[path = "bundled/line_qa/line_qa_rpc_rest_server.rs"]
mod line_qa_rpc_rest_server;

#[path = "bundled/line_qa/line_qa_rpc_server.rs"]
mod line_qa_rpc_server;

#[path = "bundled/line_qa/line_qa_storage_assumeutxo.rs"]
mod line_qa_storage_assumeutxo;

#[path = "bundled/line_qa/line_qa_storage_bitcoin_core_format.rs"]
mod line_qa_storage_bitcoin_core_format;

#[path = "bundled/line_qa/line_qa_storage_bitcoin_detection.rs"]
mod line_qa_storage_bitcoin_detection;

#[path = "bundled/line_qa/line_qa_storage_blockstore.rs"]
mod line_qa_storage_blockstore;

#[path = "bundled/line_qa/line_qa_storage_chainstate.rs"]
mod line_qa_storage_chainstate;

#[path = "bundled/line_qa/line_qa_storage_database_heed3_impl.rs"]
mod line_qa_storage_database_heed3_impl;

#[path = "bundled/line_qa/line_qa_storage_database_mod.rs"]
mod line_qa_storage_database_mod;

#[path = "bundled/line_qa/line_qa_storage_ibd_autorepair.rs"]
mod line_qa_storage_ibd_autorepair;

#[path = "bundled/line_qa/line_qa_storage_ibd_engine_disk_index.rs"]
mod line_qa_storage_ibd_engine_disk_index;

#[path = "bundled/line_qa/line_qa_storage_ibd_engine_disk_segment.rs"]
mod line_qa_storage_ibd_engine_disk_segment;

#[path = "bundled/line_qa/line_qa_storage_ibd_engine_export.rs"]
mod line_qa_storage_ibd_engine_export;

#[path = "bundled/line_qa/line_qa_storage_ibd_engine_index.rs"]
mod line_qa_storage_ibd_engine_index;

#[path = "bundled/line_qa/line_qa_storage_ibd_engine_memory_age.rs"]
mod line_qa_storage_ibd_engine_memory_age;

#[path = "bundled/line_qa/line_qa_storage_ibd_engine_memory_run.rs"]
mod line_qa_storage_ibd_engine_memory_run;

#[path = "bundled/line_qa/line_qa_storage_ibd_engine_table.rs"]
mod line_qa_storage_ibd_engine_table;

#[path = "bundled/line_qa/line_qa_storage_ibd_utxo_store.rs"]
mod line_qa_storage_ibd_utxo_store;

#[path = "bundled/line_qa/line_qa_storage_mod.rs"]
mod line_qa_storage_mod;

#[path = "bundled/line_qa/line_qa_storage_pruning.rs"]
mod line_qa_storage_pruning;

#[path = "bundled/line_qa/line_qa_storage_txindex.rs"]
mod line_qa_storage_txindex;

#[path = "bundled/line_qa/line_qa_storage_utxostore.rs"]
mod line_qa_storage_utxostore;

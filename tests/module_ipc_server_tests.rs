//! Tests for IPC server (node-side communication handling)

#[cfg(unix)]
#[path = "common/ipc_harness.rs"]
mod ipc_harness;

#[cfg(unix)]
mod tests {
    use blvm_node::module::api::events::EventManager;
    use blvm_node::module::inter_module::api::ModuleAPI;
    use blvm_node::module::ipc::protocol::{EventPayload, FileMetadata};
    use blvm_node::module::ipc::protocol::{RequestMessage, ResponsePayload};
    use blvm_node::module::metrics::manager::Metric;
    use blvm_node::module::process::monitor::ModuleHealth;
    use blvm_node::module::timers::manager::{TaskCallback, TaskId, TimerCallback, TimerId};
    use blvm_node::module::traits::{
        ChainInfo, EventType, LightningInfo, MempoolSize, ModuleError, ModuleInfo, NetworkStats,
        NodeAPI, PaymentState, PeerInfo, SubmitBlockResult,
    };
    use blvm_node::{Block, BlockHeader, Hash, OutPoint, Transaction, UTXO};
    use std::collections::HashMap;
    use std::sync::Arc;

    use super::ipc_harness;
    // Mock NodeAPI that returns test data
    struct MockNodeAPI {
        test_block: Option<Block>,
        test_tx: Option<Transaction>,
        test_hash: Hash,
        test_height: u64,
    }

    impl MockNodeAPI {
        fn new() -> Self {
            Self {
                test_block: None,
                test_tx: None,
                test_hash: [0xaa; 32],
                test_height: 100,
            }
        }
    }

    #[async_trait::async_trait]
    impl NodeAPI for MockNodeAPI {
        async fn get_block(&self, hash: &Hash) -> Result<Option<Block>, ModuleError> {
            if *hash == self.test_hash {
                Ok(self.test_block.clone())
            } else {
                Ok(None)
            }
        }

        async fn get_block_header(&self, hash: &Hash) -> Result<Option<BlockHeader>, ModuleError> {
            if *hash == self.test_hash {
                Ok(Some(BlockHeader {
                    version: 1,
                    prev_block_hash: [0u8; 32],
                    merkle_root: [0u8; 32],
                    timestamp: 1231006505,
                    bits: 0x1d00ffff,
                    nonce: 0,
                }))
            } else {
                Ok(None)
            }
        }

        async fn get_transaction(&self, hash: &Hash) -> Result<Option<Transaction>, ModuleError> {
            if *hash == self.test_hash {
                Ok(self.test_tx.clone())
            } else {
                Ok(None)
            }
        }

        async fn has_transaction(&self, hash: &Hash) -> Result<bool, ModuleError> {
            Ok(*hash == self.test_hash)
        }

        async fn get_chain_tip(&self) -> Result<Hash, ModuleError> {
            Ok(self.test_hash)
        }

        async fn get_block_height(&self) -> Result<u64, ModuleError> {
            Ok(self.test_height)
        }

        async fn get_utxo(&self, _outpoint: &OutPoint) -> Result<Option<UTXO>, ModuleError> {
            Ok(Some(UTXO {
                value: 1000,
                script_pubkey: vec![0x51].into(), // OP_1
                height: 0,

                is_coinbase: false,
            }))
        }

        async fn subscribe_events(
            &self,
            _event_types: Vec<EventType>,
        ) -> Result<
            tokio::sync::mpsc::Receiver<blvm_node::module::ipc::protocol::ModuleMessage>,
            ModuleError,
        > {
            let (_tx, rx) = tokio::sync::mpsc::channel(100);
            Ok(rx)
        }

        async fn get_mempool_transactions(&self) -> Result<Vec<Hash>, ModuleError> {
            Ok(vec![])
        }

        async fn get_mempool_transaction(
            &self,
            _tx_hash: &Hash,
        ) -> Result<Option<Transaction>, ModuleError> {
            Ok(None)
        }

        async fn get_mempool_size(&self) -> Result<MempoolSize, ModuleError> {
            Ok(MempoolSize {
                transaction_count: 0,
                size_bytes: 0,
                total_fee_sats: 0,
            })
        }

        async fn get_network_stats(&self) -> Result<NetworkStats, ModuleError> {
            Ok(NetworkStats {
                peer_count: 0,
                hash_rate: 0.0,
                bytes_sent: 0,
                bytes_received: 0,
            })
        }

        async fn get_network_peers(&self) -> Result<Vec<PeerInfo>, ModuleError> {
            Ok(vec![])
        }

        async fn get_chain_info(&self) -> Result<ChainInfo, ModuleError> {
            Ok(ChainInfo {
                tip_hash: Hash::default(),
                height: 0,
                difficulty: 0.0,
                chain_work: 0,
                is_synced: false,
            })
        }

        async fn get_block_by_height(&self, _height: u64) -> Result<Option<Block>, ModuleError> {
            Ok(None)
        }

        async fn get_lightning_node_url(&self) -> Result<Option<String>, ModuleError> {
            Ok(None)
        }

        async fn get_lightning_info(&self) -> Result<Option<LightningInfo>, ModuleError> {
            Ok(None)
        }

        async fn get_payment_state(
            &self,
            _payment_id: &str,
        ) -> Result<Option<PaymentState>, ModuleError> {
            Ok(None)
        }

        async fn check_transaction_in_mempool(&self, _tx_hash: &Hash) -> Result<bool, ModuleError> {
            Ok(false)
        }

        async fn get_fee_estimate(&self, _target_blocks: u32) -> Result<u64, ModuleError> {
            Ok(1)
        }

        async fn register_rpc_endpoint(
            &self,
            _method: String,
            _description: String,
        ) -> Result<(), ModuleError> {
            Ok(())
        }

        async fn unregister_rpc_endpoint(&self, _method: &str) -> Result<(), ModuleError> {
            Ok(())
        }

        async fn register_timer(
            &self,
            _interval_seconds: u64,
            _callback: Arc<dyn TimerCallback>,
        ) -> Result<TimerId, ModuleError> {
            Ok(0)
        }

        async fn cancel_timer(&self, _timer_id: TimerId) -> Result<(), ModuleError> {
            Ok(())
        }

        async fn schedule_task(
            &self,
            _delay_seconds: u64,
            _callback: Arc<dyn TaskCallback>,
        ) -> Result<TaskId, ModuleError> {
            Ok(0)
        }

        async fn report_metric(&self, _metric: Metric) -> Result<(), ModuleError> {
            Ok(())
        }

        async fn get_module_metrics(&self, _module_id: &str) -> Result<Vec<Metric>, ModuleError> {
            Ok(vec![])
        }

        async fn get_all_metrics(&self) -> Result<HashMap<String, Vec<Metric>>, ModuleError> {
            Ok(HashMap::new())
        }

        async fn read_file(&self, _path: String) -> Result<Vec<u8>, ModuleError> {
            Ok(vec![])
        }

        async fn write_file(&self, _path: String, _data: Vec<u8>) -> Result<(), ModuleError> {
            Ok(())
        }

        async fn delete_file(&self, _path: String) -> Result<(), ModuleError> {
            Ok(())
        }

        async fn list_directory(&self, _path: String) -> Result<Vec<String>, ModuleError> {
            Ok(vec![])
        }

        async fn create_directory(&self, _path: String) -> Result<(), ModuleError> {
            Ok(())
        }

        async fn get_file_metadata(&self, path: String) -> Result<FileMetadata, ModuleError> {
            Ok(FileMetadata {
                path,
                size: 0,
                is_file: false,
                is_directory: false,
                modified: None,
                created: None,
            })
        }

        async fn initialize_module(
            &self,
            _module_id: String,
            _module_data_dir: std::path::PathBuf,
            _base_data_dir: std::path::PathBuf,
        ) -> Result<(), ModuleError> {
            Ok(())
        }

        async fn discover_modules(&self) -> Result<Vec<ModuleInfo>, ModuleError> {
            Ok(vec![])
        }

        async fn get_module_info(
            &self,
            _module_id: &str,
        ) -> Result<Option<ModuleInfo>, ModuleError> {
            Ok(None)
        }

        async fn is_module_available(&self, _module_id: &str) -> Result<bool, ModuleError> {
            Ok(false)
        }

        async fn publish_event(
            &self,
            _event_type: EventType,
            _payload: EventPayload,
        ) -> Result<(), ModuleError> {
            Ok(())
        }

        async fn call_module(
            &self,
            _target_module_id: Option<&str>,
            _method: &str,
            _params: Vec<u8>,
        ) -> Result<Vec<u8>, ModuleError> {
            Ok(vec![])
        }

        async fn register_module_api(&self, _api: Arc<dyn ModuleAPI>) -> Result<(), ModuleError> {
            Ok(())
        }

        async fn unregister_module_api(&self) -> Result<(), ModuleError> {
            Ok(())
        }

        async fn send_mesh_packet_to_module(
            &self,
            _module_id: &str,
            _packet_data: Vec<u8>,
            _peer_addr: String,
        ) -> Result<(), ModuleError> {
            Ok(())
        }

        async fn send_mesh_packet_to_peer(
            &self,
            _peer_addr: String,
            _packet_data: Vec<u8>,
        ) -> Result<(), ModuleError> {
            Ok(())
        }

        async fn send_peer_transport_payload(
            &self,
            _peer_addr: String,
            _message_data: Vec<u8>,
        ) -> Result<(), ModuleError> {
            Ok(())
        }

        async fn get_module_health(
            &self,
            _module_id: &str,
        ) -> Result<Option<ModuleHealth>, ModuleError> {
            Ok(None)
        }

        async fn get_all_module_health(&self) -> Result<Vec<(String, ModuleHealth)>, ModuleError> {
            Ok(vec![])
        }

        async fn report_module_health(&self, _health: ModuleHealth) -> Result<(), ModuleError> {
            Ok(())
        }

        async fn get_block_template(
            &self,
            _rules: Vec<String>,
            _coinbase_script: Option<Vec<u8>>,
            _coinbase_address: Option<String>,
        ) -> Result<blvm_protocol::mining::BlockTemplate, ModuleError> {
            Err(ModuleError::OperationError(
                "stub get_block_template".into(),
            ))
        }

        async fn merge_block_serve_denylist(
            &self,
            _block_hashes: &[Hash],
        ) -> Result<(), ModuleError> {
            Ok(())
        }

        async fn get_block_serve_denylist_snapshot(
            &self,
        ) -> Result<blvm_node::module::traits::BlockServeDenylistSnapshot, ModuleError> {
            Ok(blvm_node::module::traits::BlockServeDenylistSnapshot {
                total_count: 0,
                truncated: false,
                hashes: vec![],
            })
        }

        async fn clear_block_serve_denylist(&self) -> Result<(), ModuleError> {
            Ok(())
        }

        async fn replace_block_serve_denylist(
            &self,
            _block_hashes: &[Hash],
        ) -> Result<(), ModuleError> {
            Ok(())
        }

        async fn merge_tx_serve_denylist(&self, _tx_hashes: &[Hash]) -> Result<(), ModuleError> {
            Ok(())
        }

        async fn get_tx_serve_denylist_snapshot(
            &self,
        ) -> Result<blvm_node::module::traits::TxServeDenylistSnapshot, ModuleError> {
            Ok(blvm_node::module::traits::TxServeDenylistSnapshot {
                total_count: 0,
                truncated: false,
                hashes: vec![],
            })
        }

        async fn clear_tx_serve_denylist(&self) -> Result<(), ModuleError> {
            Ok(())
        }

        async fn replace_tx_serve_denylist(&self, _tx_hashes: &[Hash]) -> Result<(), ModuleError> {
            Ok(())
        }

        async fn get_sync_status(
            &self,
        ) -> Result<blvm_node::module::traits::SyncStatus, ModuleError> {
            Ok(blvm_node::module::traits::SyncStatus {
                phase: "Synced".into(),
                progress: 1.0,
                is_synced: true,
                error_message: None,
            })
        }

        async fn ban_peer(
            &self,
            _peer_addr: &str,
            _ban_duration_seconds: Option<u64>,
        ) -> Result<(), ModuleError> {
            Ok(())
        }

        async fn set_block_serve_maintenance_mode(
            &self,
            _enabled: bool,
        ) -> Result<(), ModuleError> {
            Ok(())
        }

        async fn submit_block(&self, _block: Block) -> Result<SubmitBlockResult, ModuleError> {
            Ok(SubmitBlockResult::Accepted)
        }

        async fn register_core_rpc_override(
            &self,
            _method: String,
            _description: String,
        ) -> Result<(), ModuleError> {
            Ok(())
        }

        async fn unregister_core_rpc_override(&self, _method: &str) -> Result<(), ModuleError> {
            Ok(())
        }

        async fn stream_send(&self, _conn_id: u64, _bytes: Vec<u8>) -> Result<(), ModuleError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_server_handshake_required() {
        let (_temp_dir, socket_path) = ipc_harness::setup_ipc_socket();
        let node_api = Arc::new(MockNodeAPI::new());

        let mut server_handle = ipc_harness::spawn_ipc_server(socket_path.clone(), node_api);

        let mut client =
            ipc_harness::wait_bound_then_connect(&socket_path, &mut server_handle).await;

        // Send handshake
        let correlation_id = client.next_correlation_id();
        let handshake = RequestMessage {
            correlation_id,
            request_type: blvm_node::module::ipc::protocol::MessageType::Handshake,
            payload: blvm_node::module::ipc::protocol::RequestPayload::Handshake {
                module_id: "test-module".to_string(),
                module_name: "Test Module".to_string(),
                version: "1.0.0".to_string(),
            },
        };

        let response = client.request(handshake).await.unwrap();
        assert!(response.success);
        assert_eq!(response.correlation_id, correlation_id);

        match response.payload {
            Some(ResponsePayload::HandshakeAck { node_version }) => {
                assert!(!node_version.is_empty());
            }
            _ => panic!("Expected HandshakeAck"),
        }

        server_handle.abort();
    }

    #[tokio::test]
    async fn unissued_module_id_is_rejected() {
        let (_temp_dir, socket_path) = ipc_harness::setup_ipc_socket();
        let node_api = Arc::new(MockNodeAPI::new());
        let mut server_handle =
            ipc_harness::spawn_ipc_server_with(socket_path.clone(), node_api, |server| server);
        let mut client =
            ipc_harness::wait_bound_then_connect(&socket_path, &mut server_handle).await;
        let correlation_id = client.next_correlation_id();
        let handshake = RequestMessage {
            correlation_id,
            request_type: blvm_node::module::ipc::protocol::MessageType::Handshake,
            payload: blvm_node::module::ipc::protocol::RequestPayload::Handshake {
                module_id: "not-issued".to_string(),
                module_name: "Not Issued".to_string(),
                version: "1.0.0".to_string(),
            },
        };
        let response = client.request(handshake).await.unwrap();
        assert!(!response.success);
        let error = response.error.unwrap_or_default();
        assert!(error.contains("not issued"), "handshake error was {error}");
        server_handle.abort();
    }

    #[tokio::test]
    async fn handshake_without_a_recorded_pid_is_rejected() {
        let (_temp_dir, socket_path) = ipc_harness::setup_ipc_socket();
        let node_api = Arc::new(MockNodeAPI::new());
        let mut server_handle =
            ipc_harness::spawn_ipc_server_with(socket_path.clone(), node_api, |server| {
                server.issue_module_id("test-module");
                server
            });
        let mut client =
            ipc_harness::wait_bound_then_connect(&socket_path, &mut server_handle).await;
        let correlation_id = client.next_correlation_id();
        let handshake = RequestMessage {
            correlation_id,
            request_type: blvm_node::module::ipc::protocol::MessageType::Handshake,
            payload: blvm_node::module::ipc::protocol::RequestPayload::Handshake {
                module_id: "test-module".to_string(),
                module_name: "Test Module".to_string(),
                version: "1.0.0".to_string(),
            },
        };
        let response = client.request(handshake).await.unwrap();
        assert!(!response.success);
        let error = response.error.unwrap_or_default();
        assert!(
            error.contains("process id is not recorded"),
            "handshake error was {error}"
        );
        server_handle.abort();
    }

    #[tokio::test]
    async fn handshake_pid_mismatch_is_rejected() {
        let (_temp_dir, socket_path) = ipc_harness::setup_ipc_socket();
        let node_api = Arc::new(MockNodeAPI::new());
        let mut server_handle =
            ipc_harness::spawn_ipc_server_with(socket_path.clone(), node_api, |server| {
                server.issue_module_id("test-module");
                server.record_module_pid("test-module", std::process::id().wrapping_add(1));
                server
            });
        let mut client =
            ipc_harness::wait_bound_then_connect(&socket_path, &mut server_handle).await;
        let correlation_id = client.next_correlation_id();
        let handshake = RequestMessage {
            correlation_id,
            request_type: blvm_node::module::ipc::protocol::MessageType::Handshake,
            payload: blvm_node::module::ipc::protocol::RequestPayload::Handshake {
                module_id: "test-module".to_string(),
                module_name: "Test Module".to_string(),
                version: "1.0.0".to_string(),
            },
        };
        let response = client.request(handshake).await.unwrap();
        assert!(!response.success);
        let error = response.error.unwrap_or_default();
        assert!(
            error.contains("does not match spawned pid"),
            "handshake error was {error}"
        );
        server_handle.abort();
    }

    #[tokio::test]
    async fn second_socket_with_the_same_module_id_is_rejected() {
        let (_temp_dir, socket_path) = ipc_harness::setup_ipc_socket();
        let node_api = Arc::new(MockNodeAPI::new());
        let mut server_handle =
            ipc_harness::spawn_ipc_server_with(socket_path.clone(), node_api, |server| {
                ipc_harness::issue_test_module(&server, "test-module");
                server
            });
        let mut first =
            ipc_harness::wait_bound_then_connect(&socket_path, &mut server_handle).await;
        let handshake = RequestMessage {
            correlation_id: first.next_correlation_id(),
            request_type: blvm_node::module::ipc::protocol::MessageType::Handshake,
            payload: blvm_node::module::ipc::protocol::RequestPayload::Handshake {
                module_id: "test-module".to_string(),
                module_name: "Test Module".to_string(),
                version: "1.0.0".to_string(),
            },
        };
        let first_response = first.request(handshake).await.unwrap();
        assert!(first_response.success, "first handshake must succeed");

        let mut second = blvm_node::module::ipc::client::ModuleIpcClient::connect(&socket_path)
            .await
            .expect("second connect");
        let handshake = RequestMessage {
            correlation_id: second.next_correlation_id(),
            request_type: blvm_node::module::ipc::protocol::MessageType::Handshake,
            payload: blvm_node::module::ipc::protocol::RequestPayload::Handshake {
                module_id: "test-module".to_string(),
                module_name: "Test Module".to_string(),
                version: "1.0.0".to_string(),
            },
        };
        let second_response = second.request(handshake).await.unwrap();
        assert!(!second_response.success);
        let error = second_response.error.unwrap_or_default();
        assert!(
            error.contains("already has an active IPC session"),
            "handshake error was {error}"
        );
        server_handle.abort();
    }

    #[tokio::test]
    async fn generation_2_rejects_the_published_handshake() {
        let (_temp_dir, socket_path) = ipc_harness::setup_ipc_socket();
        let node_api = Arc::new(MockNodeAPI::new());
        let mut server_handle =
            ipc_harness::spawn_ipc_server_with(socket_path.clone(), node_api, |server| {
                ipc_harness::issue_test_module_with_protocol(&server, "gen2", 2);
                server
            });
        let mut client =
            ipc_harness::wait_bound_then_connect(&socket_path, &mut server_handle).await;
        let correlation_id = client.next_correlation_id();
        let handshake = RequestMessage {
            correlation_id,
            request_type: blvm_node::module::ipc::protocol::MessageType::Handshake,
            payload: blvm_node::module::ipc::protocol::RequestPayload::Handshake {
                module_id: "gen2".to_string(),
                module_name: "Gen2".to_string(),
                version: "1.0.0".to_string(),
            },
        };
        let response = client.request(handshake).await.unwrap();
        assert!(!response.success);
        let error = response.error.unwrap_or_default();
        assert!(
            error.contains("requires HandshakeV2"),
            "handshake error was {error}"
        );
        server_handle.abort();
    }

    #[tokio::test]
    async fn generation_2_accepts_handshake_v2() {
        let (_temp_dir, socket_path) = ipc_harness::setup_ipc_socket();
        let node_api = Arc::new(MockNodeAPI::new());
        let mut server_handle =
            ipc_harness::spawn_ipc_server_with(socket_path.clone(), node_api, |server| {
                ipc_harness::issue_test_module_with_protocol(&server, "gen2", 2);
                server
            });
        let mut client =
            ipc_harness::wait_bound_then_connect(&socket_path, &mut server_handle).await;
        let correlation_id = client.next_correlation_id();
        let handshake = RequestMessage {
            correlation_id,
            request_type: blvm_node::module::ipc::protocol::MessageType::HandshakeV2,
            payload: blvm_node::module::ipc::protocol::RequestPayload::HandshakeV2 {
                module_id: "gen2".to_string(),
                module_name: "Gen2".to_string(),
                version: "1.0.0".to_string(),
                ipc_protocol: 2,
            },
        };
        let response = client.request(handshake).await.unwrap();
        assert!(response.success, "{response:?}");
        assert!(matches!(
            response.payload,
            Some(ResponsePayload::HandshakeAck { .. })
        ));
        server_handle.abort();
    }

    #[tokio::test]
    async fn generation_0_rejects_a_generation_2_handshake() {
        let (_temp_dir, socket_path) = ipc_harness::setup_ipc_socket();
        let node_api = Arc::new(MockNodeAPI::new());
        let mut server_handle =
            ipc_harness::spawn_ipc_server_with(socket_path.clone(), node_api, |server| {
                ipc_harness::issue_test_module(&server, "gen0");
                server
            });
        let mut client =
            ipc_harness::wait_bound_then_connect(&socket_path, &mut server_handle).await;
        let correlation_id = client.next_correlation_id();
        let handshake = RequestMessage {
            correlation_id,
            request_type: blvm_node::module::ipc::protocol::MessageType::HandshakeV2,
            payload: blvm_node::module::ipc::protocol::RequestPayload::HandshakeV2 {
                module_id: "gen0".to_string(),
                module_name: "Gen0".to_string(),
                version: "1.0.0".to_string(),
                ipc_protocol: 2,
            },
        };
        let response = client.request(handshake).await.unwrap();
        assert!(!response.success);
        let error = response.error.unwrap_or_default();
        assert!(
            error.contains("does not match"),
            "handshake error was {error}"
        );
        server_handle.abort();
    }

    #[tokio::test]
    async fn test_server_get_block_request() {
        let (_temp_dir, socket_path) = ipc_harness::setup_ipc_socket();
        let node_api = Arc::new(MockNodeAPI::new());

        let mut server_handle = ipc_harness::spawn_ipc_server(socket_path.clone(), node_api);

        let mut client =
            ipc_harness::wait_bound_then_connect(&socket_path, &mut server_handle).await;

        // Handshake first
        let handshake_id = client.next_correlation_id();
        let handshake = RequestMessage {
            correlation_id: handshake_id,
            request_type: blvm_node::module::ipc::protocol::MessageType::Handshake,
            payload: blvm_node::module::ipc::protocol::RequestPayload::Handshake {
                module_id: "test".to_string(),
                module_name: "Test".to_string(),
                version: "1.0.0".to_string(),
            },
        };
        let _ = client.request(handshake).await;

        // Request block
        let hash: Hash = [0xaa; 32];
        let correlation_id = client.next_correlation_id();
        let request = RequestMessage::get_block(correlation_id, hash);
        let response = client.request(request).await.unwrap();

        assert!(response.success);
        assert_eq!(response.correlation_id, correlation_id);
        match response.payload {
            Some(ResponsePayload::Block(_)) => {}
            _ => panic!("Expected Block payload"),
        }

        server_handle.abort();
    }

    #[tokio::test]
    async fn test_server_get_block_header_request() {
        let (_temp_dir, socket_path) = ipc_harness::setup_ipc_socket();
        let node_api = Arc::new(MockNodeAPI::new());

        let mut server_handle = ipc_harness::spawn_ipc_server(socket_path.clone(), node_api);

        let mut client =
            ipc_harness::wait_bound_then_connect(&socket_path, &mut server_handle).await;

        // Handshake
        let handshake_id = client.next_correlation_id();
        let handshake = RequestMessage {
            correlation_id: handshake_id,
            request_type: blvm_node::module::ipc::protocol::MessageType::Handshake,
            payload: blvm_node::module::ipc::protocol::RequestPayload::Handshake {
                module_id: "test".to_string(),
                module_name: "Test".to_string(),
                version: "1.0.0".to_string(),
            },
        };
        let _ = client.request(handshake).await;

        // Request block header
        let hash: Hash = [0xaa; 32];
        let correlation_id = client.next_correlation_id();
        let request = RequestMessage::get_block_header(correlation_id, hash);
        let response = client.request(request).await.unwrap();

        assert!(response.success);
        match response.payload {
            Some(ResponsePayload::BlockHeader(_)) => {}
            _ => panic!("Expected BlockHeader payload"),
        }

        server_handle.abort();
    }

    #[tokio::test]
    async fn test_server_get_transaction_request() {
        let (_temp_dir, socket_path) = ipc_harness::setup_ipc_socket();
        let node_api = Arc::new(MockNodeAPI::new());

        let mut server_handle = ipc_harness::spawn_ipc_server(socket_path.clone(), node_api);

        let mut client =
            ipc_harness::wait_bound_then_connect(&socket_path, &mut server_handle).await;

        // Handshake
        let handshake_id = client.next_correlation_id();
        let handshake = RequestMessage {
            correlation_id: handshake_id,
            request_type: blvm_node::module::ipc::protocol::MessageType::Handshake,
            payload: blvm_node::module::ipc::protocol::RequestPayload::Handshake {
                module_id: "test".to_string(),
                module_name: "Test".to_string(),
                version: "1.0.0".to_string(),
            },
        };
        let _ = client.request(handshake).await;

        // Request transaction
        let hash: Hash = [0xaa; 32];
        let correlation_id = client.next_correlation_id();
        let request = RequestMessage::get_transaction(correlation_id, hash);
        let response = client.request(request).await.unwrap();

        assert!(response.success);
        match response.payload {
            Some(ResponsePayload::Transaction(_)) => {}
            _ => panic!("Expected Transaction payload"),
        }

        server_handle.abort();
    }

    #[tokio::test]
    async fn test_server_has_transaction_request() {
        let (_temp_dir, socket_path) = ipc_harness::setup_ipc_socket();
        let node_api = Arc::new(MockNodeAPI::new());

        let mut server_handle = ipc_harness::spawn_ipc_server(socket_path.clone(), node_api);

        let mut client =
            ipc_harness::wait_bound_then_connect(&socket_path, &mut server_handle).await;

        // Handshake
        let handshake_id = client.next_correlation_id();
        let handshake = RequestMessage {
            correlation_id: handshake_id,
            request_type: blvm_node::module::ipc::protocol::MessageType::Handshake,
            payload: blvm_node::module::ipc::protocol::RequestPayload::Handshake {
                module_id: "test".to_string(),
                module_name: "Test".to_string(),
                version: "1.0.0".to_string(),
            },
        };
        let _ = client.request(handshake).await;

        // Check if transaction exists
        let hash: Hash = [0xaa; 32];
        let correlation_id = client.next_correlation_id();
        let request = RequestMessage::has_transaction(correlation_id, hash);
        let response = client.request(request).await.unwrap();

        assert!(response.success);
        match response.payload {
            Some(ResponsePayload::Bool(true)) => {}
            _ => panic!("Expected Bool(true) payload"),
        }

        server_handle.abort();
    }

    #[tokio::test]
    async fn test_server_get_chain_tip_request() {
        let (_temp_dir, socket_path) = ipc_harness::setup_ipc_socket();
        let node_api = Arc::new(MockNodeAPI::new());

        let mut server_handle = ipc_harness::spawn_ipc_server(socket_path.clone(), node_api);

        let mut client =
            ipc_harness::wait_bound_then_connect(&socket_path, &mut server_handle).await;

        // Handshake
        let handshake_id = client.next_correlation_id();
        let handshake = RequestMessage {
            correlation_id: handshake_id,
            request_type: blvm_node::module::ipc::protocol::MessageType::Handshake,
            payload: blvm_node::module::ipc::protocol::RequestPayload::Handshake {
                module_id: "test".to_string(),
                module_name: "Test".to_string(),
                version: "1.0.0".to_string(),
            },
        };
        let _ = client.request(handshake).await;

        // Get chain tip
        let correlation_id = client.next_correlation_id();
        let request = RequestMessage::get_chain_tip(correlation_id);
        let response = client.request(request).await.unwrap();

        assert!(response.success);
        match response.payload {
            Some(ResponsePayload::Hash(hash)) => {
                assert_eq!(hash, [0xaa; 32]);
            }
            _ => panic!("Expected Hash payload"),
        }

        server_handle.abort();
    }

    #[tokio::test]
    async fn test_server_get_block_height_request() {
        let (_temp_dir, socket_path) = ipc_harness::setup_ipc_socket();
        let node_api = Arc::new(MockNodeAPI::new());

        let mut server_handle = ipc_harness::spawn_ipc_server(socket_path.clone(), node_api);

        let mut client =
            ipc_harness::wait_bound_then_connect(&socket_path, &mut server_handle).await;

        // Handshake
        let handshake_id = client.next_correlation_id();
        let handshake = RequestMessage {
            correlation_id: handshake_id,
            request_type: blvm_node::module::ipc::protocol::MessageType::Handshake,
            payload: blvm_node::module::ipc::protocol::RequestPayload::Handshake {
                module_id: "test".to_string(),
                module_name: "Test".to_string(),
                version: "1.0.0".to_string(),
            },
        };
        let _ = client.request(handshake).await;

        // Get block height
        let correlation_id = client.next_correlation_id();
        let request = RequestMessage::get_block_height(correlation_id);
        let response = client.request(request).await.unwrap();

        assert!(response.success);
        match response.payload {
            Some(ResponsePayload::U64(height)) => {
                assert_eq!(height, 100);
            }
            _ => panic!("Expected U64 payload"),
        }

        server_handle.abort();
    }

    #[tokio::test]
    async fn test_server_get_utxo_request() {
        let (_temp_dir, socket_path) = ipc_harness::setup_ipc_socket();
        let node_api = Arc::new(MockNodeAPI::new());

        let mut server_handle = ipc_harness::spawn_ipc_server(socket_path.clone(), node_api);

        let mut client =
            ipc_harness::wait_bound_then_connect(&socket_path, &mut server_handle).await;

        // Handshake
        let handshake_id = client.next_correlation_id();
        let handshake = RequestMessage {
            correlation_id: handshake_id,
            request_type: blvm_node::module::ipc::protocol::MessageType::Handshake,
            payload: blvm_node::module::ipc::protocol::RequestPayload::Handshake {
                module_id: "test".to_string(),
                module_name: "Test".to_string(),
                version: "1.0.0".to_string(),
            },
        };
        let _ = client.request(handshake).await;

        // Get UTXO
        let hash: Hash = [0xbb; 32];
        let outpoint = OutPoint { hash, index: 0 };
        let correlation_id = client.next_correlation_id();
        let request = RequestMessage::get_utxo(correlation_id, outpoint);
        let response = client.request(request).await.unwrap();

        assert!(response.success);
        match response.payload {
            Some(ResponsePayload::Utxo(Some(utxo))) => {
                assert_eq!(utxo.value, 1000);
            }
            _ => panic!("Expected Utxo payload"),
        }

        server_handle.abort();
    }

    #[tokio::test]
    async fn test_server_subscribe_events_request() {
        let (_temp_dir, socket_path) = ipc_harness::setup_ipc_socket();
        let node_api = Arc::new(MockNodeAPI::new());
        let event_manager = Arc::new(EventManager::new());

        let event_mgr_clone = Arc::clone(&event_manager);
        let mut server_handle =
            ipc_harness::spawn_ipc_server_with(socket_path.clone(), node_api, move |s| {
                ipc_harness::issue_test_module(&s, "test");
                s.with_event_manager(event_mgr_clone)
            });

        let mut client =
            ipc_harness::wait_bound_then_connect(&socket_path, &mut server_handle).await;

        // Handshake
        let handshake_id = client.next_correlation_id();
        let handshake = RequestMessage {
            correlation_id: handshake_id,
            request_type: blvm_node::module::ipc::protocol::MessageType::Handshake,
            payload: blvm_node::module::ipc::protocol::RequestPayload::Handshake {
                module_id: "test".to_string(),
                module_name: "Test".to_string(),
                version: "1.0.0".to_string(),
            },
        };
        let _ = client.request(handshake).await;

        // Subscribe to events
        let correlation_id = client.next_correlation_id();
        let request = RequestMessage::subscribe_events(
            correlation_id,
            vec![EventType::NewBlock, EventType::NewTransaction],
        );
        let response = client.request(request).await.unwrap();

        assert!(response.success);
        match response.payload {
            Some(ResponsePayload::SubscribeAck) => {}
            _ => panic!("Expected SubscribeAck payload"),
        }

        server_handle.abort();
    }

    #[tokio::test]
    async fn test_server_multiple_requests() {
        let (_temp_dir, socket_path) = ipc_harness::setup_ipc_socket();
        let node_api = Arc::new(MockNodeAPI::new());

        let mut server_handle = ipc_harness::spawn_ipc_server(socket_path.clone(), node_api);

        let mut client =
            ipc_harness::wait_bound_then_connect(&socket_path, &mut server_handle).await;

        // Handshake
        let handshake_id = client.next_correlation_id();
        let handshake = RequestMessage {
            correlation_id: handshake_id,
            request_type: blvm_node::module::ipc::protocol::MessageType::Handshake,
            payload: blvm_node::module::ipc::protocol::RequestPayload::Handshake {
                module_id: "test".to_string(),
                module_name: "Test".to_string(),
                version: "1.0.0".to_string(),
            },
        };
        let _ = client.request(handshake).await;

        // Send multiple requests
        let hash: Hash = [0xaa; 32];
        let requests = vec![
            RequestMessage::get_chain_tip(client.next_correlation_id()),
            RequestMessage::get_block_height(client.next_correlation_id()),
            RequestMessage::has_transaction(client.next_correlation_id(), hash),
        ];

        for request in requests {
            let response = client.request(request).await.unwrap();
            assert!(response.success);
        }

        server_handle.abort();
    }
}

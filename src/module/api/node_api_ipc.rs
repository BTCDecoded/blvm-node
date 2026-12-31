//! NodeAPI IPC wrapper implementation
//!
//! This module provides a NodeAPI trait implementation that translates
//! method calls into IPC requests to the node. This can be reused by all modules.

use crate::module::ipc::ModuleIpcClient;
use crate::module::ipc::protocol::ModuleMessage;
use crate::module::ipc::protocol::{
    EventPayload, MessageType, RequestMessage, RequestPayload, ResponseMessage, ResponsePayload,
};
use crate::module::ipc::session::SessionRequest;
use crate::module::traits::{
    BlockServeDenylistSnapshot, ChainInfo, CtvPaymentContext, EventType, LightningInfo,
    MempoolSize, ModuleError, NetworkStats, NodeAPI, PaymentState, PeerInfo, SyncStatus,
    TxServeDenylistSnapshot,
};
use crate::{Block, BlockHeader, Hash, OutPoint, Transaction, UTXO};
use async_trait::async_trait;
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc, oneshot};

enum Transport {
    Direct(Arc<Mutex<ModuleIpcClient>>),
    Session(mpsc::Sender<SessionRequest>),
}

/// NodeAPI implementation that uses IPC to communicate with the node
pub struct NodeApiIpc {
    transport: Transport,
    /// Module ID for logging and identification
    module_id: String,
    /// Event broadcast sender (for creating multiple receivers)
    event_broadcast: Option<Arc<tokio::sync::broadcast::Sender<ModuleMessage>>>,
}

impl NodeApiIpc {
    /// Create a new NodeAPI IPC wrapper
    pub fn new(ipc_client: Arc<Mutex<ModuleIpcClient>>, module_id: String) -> Self {
        Self {
            transport: Transport::Direct(ipc_client),
            module_id,
            event_broadcast: None,
        }
    }

    pub(crate) fn with_session(requests: mpsc::Sender<SessionRequest>, module_id: String) -> Self {
        Self {
            transport: Transport::Session(requests),
            module_id,
            event_broadcast: None,
        }
    }

    /// Set event broadcast sender (called by ModuleIntegration)
    pub fn set_event_broadcast(
        &mut self,
        broadcast: Arc<tokio::sync::broadcast::Sender<ModuleMessage>>,
    ) {
        self.event_broadcast = Some(broadcast);
    }

    async fn request_message(
        &self,
        mut request: RequestMessage,
    ) -> Result<ResponseMessage, ModuleError> {
        match &self.transport {
            Transport::Direct(client) => {
                let mut client = client.lock().await;
                request.correlation_id = client.next_correlation_id();
                client.request(request).await
            }
            Transport::Session(requests) => {
                let (tx, rx) = oneshot::channel();
                let closed = |_| ModuleError::IpcError("Module IPC session closed".into());
                requests.send((request, tx)).await.map_err(closed)?;
                rx.await
                    .map_err(|_| ModuleError::IpcError("Module IPC session closed".into()))
            }
        }
    }

    /// Helper to send a request and parse the response
    async fn request<T, F>(&self, payload: RequestPayload, parser: F) -> Result<T, ModuleError>
    where
        F: FnOnce(ResponsePayload) -> Result<T, ModuleError>,
    {
        let request = RequestMessage {
            correlation_id: 0,
            request_type: Self::payload_to_message_type(&payload),
            payload,
        };

        let response = self.request_message(request).await?;

        if !response.success {
            return Err(ModuleError::OperationError(
                response
                    .error
                    .unwrap_or_else(|| "Unknown error".to_string()),
            ));
        }

        match response.payload {
            Some(payload) => parser(payload),
            None => Err(ModuleError::OperationError(
                "Empty response payload".to_string(),
            )),
        }
    }

    /// Map RequestPayload to MessageType
    fn payload_to_message_type(payload: &RequestPayload) -> MessageType {
        match payload {
            RequestPayload::GetBlock { .. } => MessageType::GetBlock,
            RequestPayload::GetBlockHeader { .. } => MessageType::GetBlockHeader,
            RequestPayload::GetTransaction { .. } => MessageType::GetTransaction,
            RequestPayload::HasTransaction { .. } => MessageType::HasTransaction,
            RequestPayload::GetChainTip => MessageType::GetChainTip,
            RequestPayload::GetBlockHeight => MessageType::GetBlockHeight,
            RequestPayload::GetUtxo { .. } => MessageType::GetUtxo,
            RequestPayload::GetMempoolTransactions => MessageType::GetMempoolTransactions,
            RequestPayload::GetMempoolTransaction { .. } => MessageType::GetMempoolTransaction,
            RequestPayload::GetMempoolSize => MessageType::GetMempoolSize,
            RequestPayload::GetNetworkStats => MessageType::GetNetworkStats,
            RequestPayload::GetNetworkPeers => MessageType::GetNetworkPeers,
            RequestPayload::GetChainInfo => MessageType::GetChainInfo,
            RequestPayload::GetBlockByHeight { .. } => MessageType::GetBlockByHeight,
            RequestPayload::GetBlockAndWitnesses { .. } => MessageType::GetBlockAndWitnesses,
            RequestPayload::GetLightningNodeUrl => MessageType::GetLightningNodeUrl,
            RequestPayload::GetLightningInfo => MessageType::GetLightningInfo,
            RequestPayload::GetPaymentState { .. } => MessageType::GetPaymentState,
            RequestPayload::CheckTransactionInMempool { .. } => {
                MessageType::CheckTransactionInMempool
            }
            RequestPayload::GetFeeEstimate { .. } => MessageType::GetFeeEstimate,
            RequestPayload::ReadFile { .. } => MessageType::ReadFile,
            RequestPayload::WriteFile { .. } => MessageType::WriteFile,
            RequestPayload::DeleteFile { .. } => MessageType::DeleteFile,
            RequestPayload::ListDirectory { .. } => MessageType::ListDirectory,
            RequestPayload::CreateDirectory { .. } => MessageType::CreateDirectory,
            RequestPayload::GetFileMetadata { .. } => MessageType::GetFileMetadata,
            RequestPayload::SubscribeEvents { .. } => MessageType::SubscribeEvents,
            RequestPayload::Handshake { .. } => MessageType::Handshake,
            RequestPayload::DiscoverModules => MessageType::DiscoverModules,
            RequestPayload::GetModuleInfo { .. } => MessageType::GetModuleInfo,
            RequestPayload::IsModuleAvailable { .. } => MessageType::IsModuleAvailable,
            RequestPayload::PublishEvent { .. } => MessageType::PublishEvent,
            RequestPayload::GetAllMetrics => MessageType::GetAllMetrics,
            RequestPayload::CallModule { .. } => MessageType::CallModule,
            RequestPayload::RegisterModuleApi { .. } => MessageType::RegisterModuleApi,
            RequestPayload::UnregisterModuleApi => MessageType::UnregisterModuleApi,
            RequestPayload::GetModuleHealth { .. } => MessageType::GetModuleHealth,
            RequestPayload::GetAllModuleHealth => MessageType::GetAllModuleHealth,
            RequestPayload::ReportModuleHealth { .. } => MessageType::ReportModuleHealth,
            RequestPayload::SendMeshPacketToPeer { .. } => MessageType::SendMeshPacketToPeer,
            RequestPayload::SendStratumV2MessageToPeer { .. } => {
                MessageType::SendStratumV2MessageToPeer
            }
            RequestPayload::GetBlockTemplate { .. } => MessageType::GetBlockTemplate,
            RequestPayload::GetBlockTemplateWithOutputs { .. } => {
                MessageType::GetBlockTemplateWithOutputs
            }
            RequestPayload::GetBlockTemplateDeclared { .. } => {
                MessageType::GetBlockTemplateDeclared
            }
            RequestPayload::SubmitMempoolTransaction { .. } => {
                MessageType::SubmitMempoolTransaction
            }
            RequestPayload::GetTxMetadata { .. } => MessageType::GetTxMetadata,
            RequestPayload::GetMempoolFeeRateSummary => MessageType::GetMempoolFeeRateSummary,
            RequestPayload::SetAdvertisedServiceBits { .. } => {
                MessageType::SetAdvertisedServiceBits
            }
            RequestPayload::TimerCreate { .. } => MessageType::TimerCreate,
            RequestPayload::TimerCancel { .. } => MessageType::TimerCancel,
            RequestPayload::TimerPause { .. } => MessageType::TimerPause,
            RequestPayload::TimerResume { .. } => MessageType::TimerResume,
            RequestPayload::TimerTrigger { .. } => MessageType::TimerTrigger,
            RequestPayload::TimerGet { .. } => MessageType::TimerGet,
            RequestPayload::TimerList => MessageType::TimerList,
            RequestPayload::HandshakeV2 { .. } => MessageType::HandshakeV2,
            RequestPayload::SubscribeModuleEventNames { .. } => {
                MessageType::SubscribeModuleEventNames
            }
            RequestPayload::HttpRequest { .. } => MessageType::HttpRequest,
            RequestPayload::HttpPost { .. } => MessageType::HttpPost,
            RequestPayload::StreamSend { .. } => MessageType::StreamSend,
            RequestPayload::StreamClose { .. } => MessageType::StreamClose,
            RequestPayload::RegisterFeeEstimators { .. } => MessageType::RegisterFeeEstimators,
            RequestPayload::SubmitFeeTable { .. } => MessageType::SubmitFeeTable,
            RequestPayload::GetFeeTable { .. } => MessageType::GetFeeTable,
            RequestPayload::SubmitBlock { .. } => MessageType::SubmitBlock,
            RequestPayload::QueueReceivedBlock { .. } => MessageType::QueueReceivedBlock,
            RequestPayload::MergeBlockServeDenylist { .. } => MessageType::MergeBlockServeDenylist,
            RequestPayload::GetBlockServeDenylistSnapshot => {
                MessageType::GetBlockServeDenylistSnapshot
            }
            RequestPayload::ClearBlockServeDenylist => MessageType::ClearBlockServeDenylist,
            RequestPayload::ReplaceBlockServeDenylist { .. } => {
                MessageType::ReplaceBlockServeDenylist
            }
            RequestPayload::MergeTxServeDenylist { .. } => MessageType::MergeTxServeDenylist,
            RequestPayload::GetTxServeDenylistSnapshot => MessageType::GetTxServeDenylistSnapshot,
            RequestPayload::ClearTxServeDenylist => MessageType::ClearTxServeDenylist,
            RequestPayload::ReplaceTxServeDenylist { .. } => MessageType::ReplaceTxServeDenylist,
            RequestPayload::GetSyncStatus => MessageType::GetSyncStatus,
            RequestPayload::BanPeer { .. } => MessageType::BanPeer,
            RequestPayload::SetBlockServeMaintenanceMode { .. } => {
                MessageType::SetBlockServeMaintenanceMode
            }
            _ => MessageType::Response,
        }
    }
}

#[async_trait]
impl NodeAPI for NodeApiIpc {
    async fn get_block(&self, hash: &Hash) -> Result<Option<Block>, ModuleError> {
        self.request(
            RequestPayload::GetBlock { hash: *hash },
            |payload| match payload {
                ResponsePayload::Block(block) => Ok(block),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn get_block_header(&self, hash: &Hash) -> Result<Option<BlockHeader>, ModuleError> {
        self.request(
            RequestPayload::GetBlockHeader { hash: *hash },
            |payload| match payload {
                ResponsePayload::BlockHeader(header) => Ok(header),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn get_transaction(&self, hash: &Hash) -> Result<Option<Transaction>, ModuleError> {
        self.request(
            RequestPayload::GetTransaction { hash: *hash },
            |payload| match payload {
                ResponsePayload::Transaction(tx) => Ok(tx),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn has_transaction(&self, hash: &Hash) -> Result<bool, ModuleError> {
        self.request(
            RequestPayload::HasTransaction { hash: *hash },
            |payload| match payload {
                ResponsePayload::Bool(b) => Ok(b),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn get_chain_tip(&self) -> Result<Hash, ModuleError> {
        self.request(RequestPayload::GetChainTip, |payload| match payload {
            ResponsePayload::Hash(hash) => Ok(hash),
            _ => Err(ModuleError::OperationError(
                "Unexpected response type".to_string(),
            )),
        })
        .await
    }

    async fn get_block_height(&self) -> Result<u64, ModuleError> {
        self.request(RequestPayload::GetBlockHeight, |payload| match payload {
            ResponsePayload::U64(height) => Ok(height),
            _ => Err(ModuleError::OperationError(
                "Unexpected response type".to_string(),
            )),
        })
        .await
    }

    async fn get_utxo(&self, outpoint: &OutPoint) -> Result<Option<UTXO>, ModuleError> {
        self.request(
            RequestPayload::GetUtxo {
                outpoint: *outpoint,
            },
            |payload| match payload {
                ResponsePayload::Utxo(utxo) => Ok(utxo),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn subscribe_events(
        &self,
        event_types: Vec<EventType>,
    ) -> Result<mpsc::Receiver<ModuleMessage>, ModuleError> {
        // Send SubscribeEvents IPC request
        let request = RequestMessage {
            correlation_id: 0,
            request_type: MessageType::SubscribeEvents,
            payload: RequestPayload::SubscribeEvents { event_types },
        };

        let response = self.request_message(request).await?;

        if !response.success {
            return Err(ModuleError::IpcError(
                response
                    .error
                    .unwrap_or_else(|| "Subscribe failed".to_string()),
            ));
        }

        // Return a receiver from the broadcast channel
        // If broadcast is not set, create a dummy receiver (shouldn't happen if using ModuleIntegration)
        if let Some(broadcast) = &self.event_broadcast {
            // Create a new receiver from the broadcast channel
            let broadcast_rx = broadcast.subscribe();
            // Convert broadcast receiver to mpsc receiver
            let (tx, rx) = mpsc::channel(100);
            let tx_clone = tx.clone();
            tokio::spawn(async move {
                let mut brx = broadcast_rx;
                while let Ok(msg) = brx.recv().await {
                    if tx_clone.send(msg).await.is_err() {
                        break;
                    }
                }
            });
            Ok(rx)
        } else {
            // Fallback: return empty receiver
            let (_tx, rx) = mpsc::channel(1);
            Ok(rx)
        }
    }

    async fn get_mempool_transactions(&self) -> Result<Vec<Hash>, ModuleError> {
        self.request(
            RequestPayload::GetMempoolTransactions,
            |payload| match payload {
                ResponsePayload::MempoolTransactions(hashes) => Ok(hashes),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn get_mempool_transaction(
        &self,
        tx_hash: &Hash,
    ) -> Result<Option<Transaction>, ModuleError> {
        self.request(
            RequestPayload::GetMempoolTransaction { tx_hash: *tx_hash },
            |payload| match payload {
                ResponsePayload::MempoolTransaction(tx) => Ok(tx),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn get_mempool_size(&self) -> Result<MempoolSize, ModuleError> {
        self.request(RequestPayload::GetMempoolSize, |payload| match payload {
            ResponsePayload::MempoolSize(size) => Ok(size),
            _ => Err(ModuleError::OperationError(
                "Unexpected response type".to_string(),
            )),
        })
        .await
    }

    async fn get_network_stats(&self) -> Result<NetworkStats, ModuleError> {
        self.request(RequestPayload::GetNetworkStats, |payload| match payload {
            ResponsePayload::NetworkStats(stats) => Ok(stats),
            _ => Err(ModuleError::OperationError(
                "Unexpected response type".to_string(),
            )),
        })
        .await
    }

    async fn get_network_peers(&self) -> Result<Vec<PeerInfo>, ModuleError> {
        self.request(RequestPayload::GetNetworkPeers, |payload| match payload {
            ResponsePayload::NetworkPeers(peers) => Ok(peers),
            _ => Err(ModuleError::OperationError(
                "Unexpected response type".to_string(),
            )),
        })
        .await
    }

    async fn get_chain_info(&self) -> Result<ChainInfo, ModuleError> {
        self.request(RequestPayload::GetChainInfo, |payload| match payload {
            ResponsePayload::ChainInfo(info) => Ok(info),
            _ => Err(ModuleError::OperationError(
                "Unexpected response type".to_string(),
            )),
        })
        .await
    }

    async fn get_ctv_payment_context(&self) -> Result<CtvPaymentContext, ModuleError> {
        let bytes = self
            .call_module(
                None,
                crate::module::traits::CTV_PAYMENT_CONTEXT_METHOD,
                Vec::new(),
            )
            .await?;
        bincode::deserialize(&bytes).map_err(|e| ModuleError::SerializationError(e.to_string()))
    }

    async fn get_block_by_height(&self, height: u64) -> Result<Option<Block>, ModuleError> {
        self.request(
            RequestPayload::GetBlockByHeight { height },
            |payload| match payload {
                ResponsePayload::BlockByHeight(block) => Ok(block),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn get_block_and_witnesses(
        &self,
        hash: &Hash,
    ) -> Result<Option<(Block, Vec<Vec<blvm_protocol::segwit::Witness>>)>, ModuleError> {
        self.request(
            RequestPayload::GetBlockAndWitnesses { hash: *hash },
            |payload| match payload {
                ResponsePayload::BlockAndWitnesses { block, witnesses } => {
                    Ok(block.map(|b| (b, witnesses)))
                }
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn get_lightning_node_url(&self) -> Result<Option<String>, ModuleError> {
        self.request(
            RequestPayload::GetLightningNodeUrl,
            |payload| match payload {
                ResponsePayload::LightningNodeUrl(url) => Ok(url),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn get_lightning_info(&self) -> Result<Option<LightningInfo>, ModuleError> {
        self.request(RequestPayload::GetLightningInfo, |payload| match payload {
            ResponsePayload::LightningInfo(info) => Ok(info),
            _ => Err(ModuleError::OperationError(
                "Unexpected response type".to_string(),
            )),
        })
        .await
    }

    async fn get_payment_state(
        &self,
        payment_id: &str,
    ) -> Result<Option<PaymentState>, ModuleError> {
        self.request(
            RequestPayload::GetPaymentState {
                payment_id: payment_id.to_string(),
            },
            |payload| match payload {
                ResponsePayload::PaymentState(state) => Ok(state),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn get_tx_metadata(
        &self,
        txid: &Hash,
    ) -> Result<Option<crate::module::traits::TxBlockMetadata>, ModuleError> {
        self.request(
            RequestPayload::GetTxMetadata { txid: *txid },
            |payload| match payload {
                ResponsePayload::TxMetadata(metadata) => Ok(metadata),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn get_mempool_fee_rate_summary(
        &self,
    ) -> Result<crate::module::traits::MempoolFeeRateSummary, ModuleError> {
        self.request(
            RequestPayload::GetMempoolFeeRateSummary,
            |payload| match payload {
                ResponsePayload::MempoolFeeRateSummary(summary) => Ok(summary),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn check_transaction_in_mempool(&self, tx_hash: &Hash) -> Result<bool, ModuleError> {
        self.request(
            RequestPayload::CheckTransactionInMempool { tx_hash: *tx_hash },
            |payload| match payload {
                ResponsePayload::CheckTransactionInMempool(b) => Ok(b),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn register_fee_estimators(
        &self,
        _module_id: &str,
        specs: Vec<crate::module::ipc::protocol::FeeEstimatorSpecWire>,
    ) -> Result<crate::module::ipc::protocol::FeeEstimatorRegistrationWire, ModuleError> {
        self.request(
            RequestPayload::RegisterFeeEstimators { specs },
            |payload| match payload {
                ResponsePayload::FeeEstimatorsRegistered(registration) => Ok(registration),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn submit_fee_table(
        &self,
        _module_id: &str,
        table: crate::module::ipc::protocol::ExternalFeeTableWire,
    ) -> Result<u64, ModuleError> {
        self.request(
            RequestPayload::SubmitFeeTable { table },
            |payload| match payload {
                ResponsePayload::FeeTableAccepted { generation } => Ok(generation),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn get_fee_table(
        &self,
        view: &str,
        mode: &str,
        targets: &[u32],
    ) -> Result<crate::module::ipc::protocol::NativeFeeTableWire, ModuleError> {
        self.request(
            RequestPayload::GetFeeTable {
                view: view.to_string(),
                mode: mode.to_string(),
                targets: targets.to_vec(),
            },
            |payload| match payload {
                ResponsePayload::NativeFeeTable(table) => Ok(table),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn http_get(
        &self,
        url: &str,
        accept: Option<&str>,
        timeout_ms: u32,
    ) -> Result<(u16, Vec<u8>), ModuleError> {
        self.request(
            RequestPayload::HttpRequest {
                url: url.to_string(),
                accept: accept.map(str::to_string),
                timeout_ms,
            },
            |payload| match payload {
                ResponsePayload::HttpResponse { status, body, .. } => Ok((status, body)),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn http_post(
        &self,
        url: &str,
        content_type: &str,
        body: Vec<u8>,
        authorization: Option<&str>,
        timeout_ms: u32,
    ) -> Result<(u16, Vec<u8>), ModuleError> {
        self.request(
            RequestPayload::HttpPost {
                url: url.to_string(),
                content_type: content_type.to_string(),
                body,
                timeout_ms,
                authorization: authorization.map(str::to_string),
            },
            |payload| match payload {
                ResponsePayload::HttpResponse { status, body, .. } => Ok((status, body)),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn stream_send(&self, conn_id: u64, bytes: Vec<u8>) -> Result<(), ModuleError> {
        self.request(
            RequestPayload::StreamSend { conn_id, bytes },
            |payload| match payload {
                ResponsePayload::Bool(_) => Ok(()),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn get_fee_estimate(&self, target_blocks: u32) -> Result<u64, ModuleError> {
        self.request(
            RequestPayload::GetFeeEstimate { target_blocks },
            |payload| match payload {
                ResponsePayload::FeeEstimate(fee) => Ok(fee),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn register_rpc_endpoint(
        &self,
        method: String,
        description: String,
    ) -> Result<(), ModuleError> {
        let request = RequestMessage {
            correlation_id: 0,
            request_type: MessageType::RegisterRpcEndpoint,
            payload: RequestPayload::RegisterRpcEndpoint {
                method,
                description,
            },
        };

        let response = self.request_message(request).await?;
        if response.success {
            Ok(())
        } else {
            Err(ModuleError::OperationError(response.error.unwrap_or_else(
                || "Failed to register RPC endpoint".to_string(),
            )))
        }
    }

    async fn unregister_rpc_endpoint(&self, method: &str) -> Result<(), ModuleError> {
        let request = RequestMessage {
            correlation_id: 0,
            request_type: MessageType::UnregisterRpcEndpoint,
            payload: RequestPayload::UnregisterRpcEndpoint {
                method: method.to_string(),
            },
        };

        let response = self.request_message(request).await?;
        if response.success {
            Ok(())
        } else {
            Err(ModuleError::OperationError(response.error.unwrap_or_else(
                || "Failed to unregister RPC endpoint".to_string(),
            )))
        }
    }

    async fn register_core_rpc_override(
        &self,
        method: String,
        description: String,
    ) -> Result<(), ModuleError> {
        let request = RequestMessage {
            correlation_id: 0,
            request_type: MessageType::RegisterCoreRpcOverride,
            payload: RequestPayload::RegisterCoreRpcOverride {
                method,
                description,
            },
        };

        let response = self.request_message(request).await?;
        if response.success {
            Ok(())
        } else {
            Err(ModuleError::OperationError(response.error.unwrap_or_else(
                || "Failed to register core RPC override".to_string(),
            )))
        }
    }

    async fn unregister_core_rpc_override(&self, method: &str) -> Result<(), ModuleError> {
        let request = RequestMessage {
            correlation_id: 0,
            request_type: MessageType::UnregisterCoreRpcOverride,
            payload: RequestPayload::UnregisterCoreRpcOverride {
                method: method.to_string(),
            },
        };

        let response = self.request_message(request).await?;
        if response.success {
            Ok(())
        } else {
            Err(ModuleError::OperationError(response.error.unwrap_or_else(
                || "Failed to unregister core RPC override".to_string(),
            )))
        }
    }

    async fn register_timer(
        &self,
        _interval_seconds: u64,
        _callback: Arc<dyn crate::module::timers::manager::TimerCallback>,
    ) -> Result<crate::module::timers::manager::TimerId, ModuleError> {
        Err(ModuleError::OperationError(
            "Timer callbacks cannot be serialized over IPC. Use tokio::time::interval for module-side timers.".to_string(),
        ))
    }

    async fn cancel_timer(
        &self,
        _timer_id: crate::module::timers::manager::TimerId,
    ) -> Result<(), ModuleError> {
        Err(ModuleError::OperationError(
            "Timer callbacks cannot be serialized over IPC. Manage timers locally in the module."
                .to_string(),
        ))
    }

    async fn schedule_task(
        &self,
        _delay_seconds: u64,
        _callback: Arc<dyn crate::module::timers::manager::TaskCallback>,
    ) -> Result<crate::module::timers::manager::TaskId, ModuleError> {
        Err(ModuleError::OperationError(
            "Task callbacks cannot be serialized over IPC. Use tokio::time::sleep for module-side delayed tasks.".to_string(),
        ))
    }

    async fn report_metric(
        &self,
        metric: crate::module::metrics::manager::Metric,
    ) -> Result<(), ModuleError> {
        let request = RequestMessage {
            correlation_id: 0,
            request_type: MessageType::ReportMetric,
            payload: RequestPayload::ReportMetric { metric },
        };

        let response = self.request_message(request).await?;
        if response.success {
            Ok(())
        } else {
            Err(ModuleError::OperationError(
                response
                    .error
                    .unwrap_or_else(|| "Failed to report metric".to_string()),
            ))
        }
    }

    async fn get_module_metrics(
        &self,
        module_id: &str,
    ) -> Result<Vec<crate::module::metrics::manager::Metric>, ModuleError> {
        let request = RequestMessage {
            correlation_id: 0,
            request_type: MessageType::GetModuleMetrics,
            payload: RequestPayload::GetModuleMetrics {
                module_id: module_id.to_string(),
            },
        };

        let response = self.request_message(request).await?;
        match response.payload {
            Some(ResponsePayload::ModuleMetrics(metrics)) => Ok(metrics),
            _ => {
                Err(ModuleError::OperationError(response.error.unwrap_or_else(
                    || "Failed to get module metrics".to_string(),
                )))
            }
        }
    }

    async fn read_file(&self, path: String) -> Result<Vec<u8>, ModuleError> {
        self.request(RequestPayload::ReadFile { path }, |payload| match payload {
            ResponsePayload::FileData(data) => Ok(data),
            _ => Err(ModuleError::OperationError(
                "Unexpected response type".to_string(),
            )),
        })
        .await
    }

    async fn write_file(&self, path: String, data: Vec<u8>) -> Result<(), ModuleError> {
        self.request(
            RequestPayload::WriteFile { path, data },
            |payload| match payload {
                ResponsePayload::Bool(_) | ResponsePayload::SubscribeAck => Ok(()),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn delete_file(&self, path: String) -> Result<(), ModuleError> {
        self.request(
            RequestPayload::DeleteFile { path },
            |payload| match payload {
                ResponsePayload::Bool(_) | ResponsePayload::SubscribeAck => Ok(()),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn list_directory(&self, path: String) -> Result<Vec<String>, ModuleError> {
        self.request(
            RequestPayload::ListDirectory { path },
            |payload| match payload {
                ResponsePayload::DirectoryListing(strings) => Ok(strings),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn create_directory(&self, path: String) -> Result<(), ModuleError> {
        self.request(
            RequestPayload::CreateDirectory { path },
            |payload| match payload {
                ResponsePayload::Bool(_) | ResponsePayload::SubscribeAck => Ok(()),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn get_file_metadata(
        &self,
        path: String,
    ) -> Result<crate::module::ipc::protocol::FileMetadata, ModuleError> {
        self.request(
            RequestPayload::GetFileMetadata { path },
            |payload| match payload {
                ResponsePayload::FileMetadata(metadata) => Ok(metadata),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn initialize_module(
        &self,
        _module_id: String,
        _module_data_dir: std::path::PathBuf,
        _base_data_dir: std::path::PathBuf,
    ) -> Result<(), ModuleError> {
        Err(ModuleError::OperationError(
            "initialize_module should not be called by modules".to_string(),
        ))
    }

    async fn discover_modules(
        &self,
    ) -> Result<Vec<crate::module::traits::ModuleInfo>, ModuleError> {
        self.request(RequestPayload::DiscoverModules, |payload| match payload {
            ResponsePayload::ModuleList(modules) => Ok(modules),
            _ => Err(ModuleError::OperationError(
                "Unexpected response type".to_string(),
            )),
        })
        .await
    }

    async fn get_module_info(
        &self,
        module_id: &str,
    ) -> Result<Option<crate::module::traits::ModuleInfo>, ModuleError> {
        self.request(
            RequestPayload::GetModuleInfo {
                module_id: module_id.to_string(),
            },
            |payload| match payload {
                ResponsePayload::ModuleInfo(info) => Ok(info),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn is_module_available(&self, module_id: &str) -> Result<bool, ModuleError> {
        self.request(
            RequestPayload::IsModuleAvailable {
                module_id: module_id.to_string(),
            },
            |payload| match payload {
                ResponsePayload::ModuleAvailable(available) => Ok(available),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn publish_event(
        &self,
        event_type: EventType,
        payload: EventPayload,
    ) -> Result<(), ModuleError> {
        self.request(
            RequestPayload::PublishEvent {
                event_type,
                payload,
            },
            |payload| match payload {
                ResponsePayload::EventPublished => Ok(()),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn get_all_metrics(
        &self,
    ) -> Result<
        std::collections::HashMap<String, Vec<crate::module::metrics::manager::Metric>>,
        ModuleError,
    > {
        self.request(RequestPayload::GetAllMetrics, |payload| match payload {
            ResponsePayload::AllMetrics(metrics) => Ok(metrics),
            _ => Err(ModuleError::OperationError(
                "Unexpected response type".to_string(),
            )),
        })
        .await
    }

    async fn call_module(
        &self,
        target_module_id: Option<&str>,
        method: &str,
        params: Vec<u8>,
    ) -> Result<Vec<u8>, ModuleError> {
        self.request(
            RequestPayload::CallModule {
                target_module_id: target_module_id.map(|s| s.to_string()),
                method: method.to_string(),
                params,
            },
            |payload| match payload {
                ResponsePayload::ModuleApiResponse(response) => Ok(response),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn register_module_api(
        &self,
        api: Arc<dyn crate::module::inter_module::api::ModuleAPI>,
    ) -> Result<(), ModuleError> {
        let methods = api.list_methods();
        let api_version = api.api_version();
        self.request(
            RequestPayload::RegisterModuleApi {
                methods,
                api_version,
            },
            |payload| match payload {
                ResponsePayload::ModuleApiRegistered => Ok(()),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response to RegisterModuleApi".to_string(),
                )),
            },
        )
        .await
    }

    async fn unregister_module_api(&self) -> Result<(), ModuleError> {
        self.request(
            RequestPayload::UnregisterModuleApi,
            |payload| match payload {
                ResponsePayload::ModuleApiUnregistered => Ok(()),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn send_mesh_packet_to_module(
        &self,
        _module_id: &str,
        _packet_data: Vec<u8>,
        _peer_addr: String,
    ) -> Result<(), ModuleError> {
        Err(ModuleError::OperationError(
            "send_mesh_packet_to_module is not available over IPC - use send_mesh_packet_to_peer instead".to_string(),
        ))
    }

    async fn send_mesh_packet_to_peer(
        &self,
        peer_addr: String,
        packet_data: Vec<u8>,
    ) -> Result<(), ModuleError> {
        self.request(
            RequestPayload::SendMeshPacketToPeer {
                peer_addr,
                packet_data,
            },
            |payload| match payload {
                ResponsePayload::Bool(success) => {
                    if success {
                        Ok(())
                    } else {
                        Err(ModuleError::OperationError(
                            "Failed to send mesh packet".to_string(),
                        ))
                    }
                }
                _ => Err(ModuleError::OperationError(
                    "Invalid response format".to_string(),
                )),
            },
        )
        .await
    }

    async fn send_peer_transport_payload(
        &self,
        peer_addr: String,
        message_data: Vec<u8>,
    ) -> Result<(), ModuleError> {
        self.request(
            RequestPayload::SendStratumV2MessageToPeer {
                peer_addr,
                message_data,
            },
            |payload| match payload {
                ResponsePayload::Bool(success) => {
                    if success {
                        Ok(())
                    } else {
                        Err(ModuleError::OperationError(
                            "Failed to send peer transport payload".to_string(),
                        ))
                    }
                }
                _ => Err(ModuleError::OperationError(
                    "Invalid response format".to_string(),
                )),
            },
        )
        .await
    }

    async fn get_module_health(
        &self,
        module_id: &str,
    ) -> Result<Option<crate::module::process::monitor::ModuleHealth>, ModuleError> {
        self.request(
            RequestPayload::GetModuleHealth {
                module_id: module_id.to_string(),
            },
            |payload| match payload {
                ResponsePayload::ModuleHealth(health) => Ok(health),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn get_all_module_health(
        &self,
    ) -> Result<Vec<(String, crate::module::process::monitor::ModuleHealth)>, ModuleError> {
        self.request(
            RequestPayload::GetAllModuleHealth,
            |payload| match payload {
                ResponsePayload::AllModuleHealth(health) => Ok(health),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn report_module_health(
        &self,
        health: crate::module::process::monitor::ModuleHealth,
    ) -> Result<(), ModuleError> {
        self.request(
            RequestPayload::ReportModuleHealth { health },
            |payload| match payload {
                ResponsePayload::HealthReported => Ok(()),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn get_block_template(
        &self,
        rules: Vec<String>,
        coinbase_script: Option<Vec<u8>>,
        coinbase_address: Option<String>,
    ) -> Result<blvm_protocol::mining::BlockTemplate, ModuleError> {
        self.request(
            RequestPayload::GetBlockTemplate {
                rules,
                coinbase_script,
                coinbase_address,
            },
            |payload| match payload {
                ResponsePayload::BlockTemplate(template) => Ok(template),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn get_block_template_with_outputs(
        &self,
        rules: Vec<String>,
        coinbase_script: Option<Vec<u8>>,
        coinbase_outputs: Vec<(i64, Vec<u8>)>,
    ) -> Result<blvm_protocol::mining::BlockTemplate, ModuleError> {
        self.request(
            RequestPayload::GetBlockTemplateWithOutputs {
                rules,
                coinbase_script,
                coinbase_outputs,
            },
            |payload| match payload {
                ResponsePayload::BlockTemplate(template) => Ok(template),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn get_block_template_declared(
        &self,
        rules: Vec<String>,
        coinbase_script: Option<Vec<u8>>,
        coinbase_outputs: Vec<(i64, Vec<u8>)>,
        declared_txids: Vec<Hash>,
    ) -> Result<blvm_protocol::mining::BlockTemplate, ModuleError> {
        self.request(
            RequestPayload::GetBlockTemplateDeclared {
                rules,
                coinbase_script,
                coinbase_outputs,
                declared_txids,
            },
            |payload| match payload {
                ResponsePayload::BlockTemplate(template) => Ok(template),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn submit_mempool_transaction(
        &self,
        tx: Transaction,
        witnesses: Option<Vec<blvm_protocol::Witness>>,
    ) -> Result<bool, ModuleError> {
        self.request(
            RequestPayload::SubmitMempoolTransaction { tx, witnesses },
            |payload| match payload {
                ResponsePayload::MempoolTransactionSubmitted(added) => Ok(added),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn submit_block(
        &self,
        block: Block,
    ) -> Result<crate::module::traits::SubmitBlockResult, ModuleError> {
        self.request(
            RequestPayload::SubmitBlock { block },
            |payload| match payload {
                ResponsePayload::SubmitBlockResult(result) => Ok(result),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn queue_received_block_bytes(&self, block_bytes: Vec<u8>) -> Result<(), ModuleError> {
        self.request(
            RequestPayload::QueueReceivedBlock { block_bytes },
            |payload| match payload {
                ResponsePayload::ReceivedBlockQueued => Ok(()),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn set_advertised_service_bits(&self, bits: u64) -> Result<(), ModuleError> {
        self.request(
            RequestPayload::SetAdvertisedServiceBits { bits },
            |payload| match payload {
                ResponsePayload::AdvertisedServiceBitsSet => Ok(()),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn merge_block_serve_denylist(&self, block_hashes: &[Hash]) -> Result<(), ModuleError> {
        self.request(
            RequestPayload::MergeBlockServeDenylist {
                block_hashes: block_hashes.to_vec(),
            },
            |payload| match payload {
                ResponsePayload::BlockServeDenylistMerged => Ok(()),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn get_block_serve_denylist_snapshot(
        &self,
    ) -> Result<BlockServeDenylistSnapshot, ModuleError> {
        self.request(
            RequestPayload::GetBlockServeDenylistSnapshot,
            |payload| match payload {
                ResponsePayload::BlockServeDenylistSnapshot(s) => Ok(s),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn clear_block_serve_denylist(&self) -> Result<(), ModuleError> {
        self.request(
            RequestPayload::ClearBlockServeDenylist,
            |payload| match payload {
                ResponsePayload::Bool(true) => Ok(()),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn replace_block_serve_denylist(&self, block_hashes: &[Hash]) -> Result<(), ModuleError> {
        self.request(
            RequestPayload::ReplaceBlockServeDenylist {
                block_hashes: block_hashes.to_vec(),
            },
            |payload| match payload {
                ResponsePayload::Bool(true) => Ok(()),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn merge_tx_serve_denylist(&self, tx_hashes: &[Hash]) -> Result<(), ModuleError> {
        self.request(
            RequestPayload::MergeTxServeDenylist {
                tx_hashes: tx_hashes.to_vec(),
            },
            |payload| match payload {
                ResponsePayload::TxServeDenylistMerged => Ok(()),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn get_tx_serve_denylist_snapshot(&self) -> Result<TxServeDenylistSnapshot, ModuleError> {
        self.request(
            RequestPayload::GetTxServeDenylistSnapshot,
            |payload| match payload {
                ResponsePayload::TxServeDenylistSnapshot(s) => Ok(s),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn clear_tx_serve_denylist(&self) -> Result<(), ModuleError> {
        self.request(
            RequestPayload::ClearTxServeDenylist,
            |payload| match payload {
                ResponsePayload::Bool(true) => Ok(()),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn replace_tx_serve_denylist(&self, tx_hashes: &[Hash]) -> Result<(), ModuleError> {
        self.request(
            RequestPayload::ReplaceTxServeDenylist {
                tx_hashes: tx_hashes.to_vec(),
            },
            |payload| match payload {
                ResponsePayload::Bool(true) => Ok(()),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn get_sync_status(&self) -> Result<SyncStatus, ModuleError> {
        self.request(RequestPayload::GetSyncStatus, |payload| match payload {
            ResponsePayload::NodeSyncStatus(s) => Ok(s),
            _ => Err(ModuleError::OperationError(
                "Unexpected response type".to_string(),
            )),
        })
        .await
    }

    async fn ban_peer(
        &self,
        peer_addr: &str,
        ban_duration_seconds: Option<u64>,
    ) -> Result<(), ModuleError> {
        self.request(
            RequestPayload::BanPeer {
                peer_addr: peer_addr.to_string(),
                ban_duration_seconds,
            },
            |payload| match payload {
                ResponsePayload::Bool(true) => Ok(()),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn timer_create(
        &self,
        spec: crate::module::timers::types::TimerSpec,
        mode: crate::module::timers::types::CreateMode,
    ) -> Result<crate::module::timers::types::TimerInfo, ModuleError> {
        self.request(
            RequestPayload::TimerCreate { spec, mode },
            |payload| match payload {
                ResponsePayload::TimerCreated(info) => Ok(info),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn timer_cancel(
        &self,
        target: crate::module::timers::types::TimerTarget,
    ) -> Result<(), ModuleError> {
        self.request(
            RequestPayload::TimerCancel { target },
            |payload| match payload {
                ResponsePayload::Bool(true) => Ok(()),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn timer_pause(
        &self,
        target: crate::module::timers::types::TimerTarget,
    ) -> Result<(), ModuleError> {
        self.request(
            RequestPayload::TimerPause { target },
            |payload| match payload {
                ResponsePayload::Bool(true) => Ok(()),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn timer_resume(
        &self,
        target: crate::module::timers::types::TimerTarget,
    ) -> Result<(), ModuleError> {
        self.request(
            RequestPayload::TimerResume { target },
            |payload| match payload {
                ResponsePayload::Bool(true) => Ok(()),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn timer_trigger(
        &self,
        target: crate::module::timers::types::TimerTarget,
    ) -> Result<(), ModuleError> {
        self.request(
            RequestPayload::TimerTrigger { target },
            |payload| match payload {
                ResponsePayload::Bool(true) => Ok(()),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn timer_get(
        &self,
        target: crate::module::timers::types::TimerTarget,
    ) -> Result<crate::module::timers::types::TimerInfo, ModuleError> {
        self.request(
            RequestPayload::TimerGet { target },
            |payload| match payload {
                ResponsePayload::TimerInfo(info) => Ok(info),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }

    async fn timer_list(
        &self,
    ) -> Result<Vec<crate::module::timers::types::TimerInfo>, ModuleError> {
        self.request(RequestPayload::TimerList, |payload| match payload {
            ResponsePayload::TimerList(info) => Ok(info),
            _ => Err(ModuleError::OperationError(
                "Unexpected response type".to_string(),
            )),
        })
        .await
    }

    async fn set_block_serve_maintenance_mode(&self, enabled: bool) -> Result<(), ModuleError> {
        self.request(
            RequestPayload::SetBlockServeMaintenanceMode { enabled },
            |payload| match payload {
                ResponsePayload::Bool(true) => Ok(()),
                _ => Err(ModuleError::OperationError(
                    "Unexpected response type".to_string(),
                )),
            },
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::module::ipc::protocol::MessageType;

    #[test]
    fn payload_to_message_type_maps_core_requests() {
        assert!(matches!(
            NodeApiIpc::payload_to_message_type(&RequestPayload::GetBlockHeight),
            MessageType::GetBlockHeight
        ));
        assert!(matches!(
            NodeApiIpc::payload_to_message_type(&RequestPayload::GetNetworkPeers),
            MessageType::GetNetworkPeers
        ));
        assert!(matches!(
            NodeApiIpc::payload_to_message_type(&RequestPayload::GetBlockTemplate {
                rules: vec!["segwit".into()],
                coinbase_script: None,
                coinbase_address: None,
            }),
            MessageType::GetBlockTemplate
        ));
        assert!(matches!(
            NodeApiIpc::payload_to_message_type(&RequestPayload::GetBlockTemplateWithOutputs {
                rules: vec!["segwit".into()],
                coinbase_script: None,
                coinbase_outputs: vec![(50, vec![0x51])],
            }),
            MessageType::GetBlockTemplateWithOutputs
        ));
        assert!(matches!(
            NodeApiIpc::payload_to_message_type(&RequestPayload::GetBlockTemplateDeclared {
                rules: vec!["segwit".into()],
                coinbase_script: None,
                coinbase_outputs: vec![(50, vec![0x51])],
                declared_txids: vec![],
            }),
            MessageType::GetBlockTemplateDeclared
        ));
        assert!(matches!(
            NodeApiIpc::payload_to_message_type(&RequestPayload::SubmitMempoolTransaction {
                tx: Transaction {
                    version: 1,
                    inputs: vec![].into(),
                    outputs: vec![].into(),
                    lock_time: 0,
                },
                witnesses: None,
            }),
            MessageType::SubmitMempoolTransaction
        ));
        assert!(matches!(
            NodeApiIpc::payload_to_message_type(&RequestPayload::BanPeer {
                peer_addr: "127.0.0.1:8333".into(),
                ban_duration_seconds: None,
            }),
            MessageType::BanPeer
        ));
        assert!(matches!(
            NodeApiIpc::payload_to_message_type(&RequestPayload::GetSyncStatus),
            MessageType::GetSyncStatus
        ));
        assert!(matches!(
            NodeApiIpc::payload_to_message_type(&RequestPayload::DiscoverModules),
            MessageType::DiscoverModules
        ));
        assert!(matches!(
            NodeApiIpc::payload_to_message_type(&RequestPayload::GetBlock { hash: [0xab; 32] }),
            MessageType::GetBlock
        ));
        assert!(matches!(
            NodeApiIpc::payload_to_message_type(&RequestPayload::GetMempoolSize),
            MessageType::GetMempoolSize
        ));
        assert!(matches!(
            NodeApiIpc::payload_to_message_type(&RequestPayload::ReadFile {
                path: "test.txt".into()
            }),
            MessageType::ReadFile
        ));
        assert!(matches!(
            NodeApiIpc::payload_to_message_type(&RequestPayload::QueueReceivedBlock {
                block_bytes: vec![0x01, 0x02]
            }),
            MessageType::QueueReceivedBlock
        ));
        assert!(matches!(
            NodeApiIpc::payload_to_message_type(&RequestPayload::SetAdvertisedServiceBits {
                bits: 1 << 26
            }),
            MessageType::SetAdvertisedServiceBits
        ));
        assert!(matches!(
            NodeApiIpc::payload_to_message_type(&RequestPayload::MergeBlockServeDenylist {
                block_hashes: vec![[0x01; 32]]
            }),
            MessageType::MergeBlockServeDenylist
        ));
        assert!(matches!(
            NodeApiIpc::payload_to_message_type(&RequestPayload::GetBlockServeDenylistSnapshot),
            MessageType::GetBlockServeDenylistSnapshot
        ));
        assert!(matches!(
            NodeApiIpc::payload_to_message_type(&RequestPayload::SetBlockServeMaintenanceMode {
                enabled: true
            }),
            MessageType::SetBlockServeMaintenanceMode
        ));
    }
}

//! Main node run loop: block processing, network message poll, health and disk checks.

use anyhow::Result;
use std::sync::Arc;
use tracing::{debug, error, info, warn};

use crate::utils::{HANDSHAKE_POLL_SLEEP, log_error, with_custom_timeout};

/// An unfinished snapshot journal stops the node. Other processing errors stay in the loop.
pub(crate) fn snapshot_journal_failure_stops(err: &str) -> bool {
    err.contains("snapshot journal unfinished")
}

/// The node is still downloading while the connected chain is behind the best header.
///
/// No stored header means header sync has not finished, so the window prune stays available.
pub(crate) fn node_is_in_ibd(chain_height: u64, best_header_height: Option<u64>) -> bool {
    match best_header_height {
        Some(header_height) => chain_height < header_height,
        None => true,
    }
}

/// Block hash for the run-loop event. The wire header is the first 80 bytes.
pub(crate) fn block_hash_from_wire_prefix(block_data: &[u8]) -> Option<[u8; 32]> {
    let header = block_data.get(..80)?;
    Some(crate::storage::hashing::double_sha256(header))
}

/// Main node run loop. Called from `Node::start()` after components are started.
pub(crate) async fn run(node: &mut super::Node) -> Result<()> {
    // Subscribe before any slow startup work so SIGTERM is not missed.
    let mut shutdown_rx = crate::utils::create_shutdown_receiver();
    if *shutdown_rx.borrow() {
        info!("Shutdown already requested before run loop started");
        return Ok(());
    }

    info!("Node running - main loop started");

    // `current_height` is the height of the next block to connect (chain tip + 1).
    let chain_tip = node.storage.chain().get_height()?.unwrap_or(0);
    let mut current_height = chain_tip.saturating_add(1);
    // Coins live in the snapshot, or in the chainstate table when that snapshot
    // has no rows. A set kept here goes stale when generatetoaddress writes the
    // table, and the next network block would replace the table with that set.
    let mut utxo_set = blvm_protocol::UtxoSet::default();
    node.network.replace_utxo_snapshot(utxo_set.clone()).await;

    // Catch up immediately if peers are ahead (do not wait for the periodic check).
    if let Err(e) = node.try_catch_up_ibd(&mut utxo_set).await {
        if super::ibd_error_stops_node(&e) {
            error!("Catch-up sync failed fatally: {e:#}");
            if let Err(stop_err) = node.stop().await {
                warn!("shutdown after fatal catch-up failure failed: {stop_err}");
            }
            return Err(e);
        }
        warn!("Catch-up sync check failed: {}", e);
    }
    if let Ok(Some(h)) = node.storage.chain().get_height() {
        current_height = h.saturating_add(1);
    }

    // Main node loop - coordinates between all components and handles shutdown signals
    let mut loop_counter: u64 = 0;
    loop {
        // Check for shutdown signal (non-blocking)
        if *shutdown_rx.borrow() {
            info!("Shutdown signal received, stopping node gracefully...");
            break;
        }
        // Process any received blocks (non-blocking). Skip while parallel IBD owns sync —
        // accepting inv blocks advances chain_info without UTXO watermark and triggers
        // `[IBD_RESUME]` replay from the watermark (see ibd.log 2026-07-06T06:01:32Z).
        while !crate::node::parallel_ibd::PARALLEL_IBD_SESSION_ACTIVE
            .load(std::sync::atomic::Ordering::Acquire)
            && let Some(block_data) = node.network.try_recv_block()
        {
            if let Ok(Some(h)) = node.storage.chain().get_height() {
                current_height = h.saturating_add(1);
            }
            info!("Processing block from network");
            let blocks_arc = node.storage.blocks();

            // The header is the first 80 wire bytes. process_block parses the block once.
            let block_hash_for_validation =
                block_hash_from_wire_prefix(&block_data).unwrap_or([0u8; 32]);

            // Publish block validation started event
            if let Some(event_publisher) = node
                .module_subsystem
                .as_ref()
                .and_then(|s| s.event_publisher.as_ref())
            {
                event_publisher
                    .publish_block_validation_started(&block_hash_for_validation, current_height)
                    .await;
            }

            let validation_start_time = std::time::Instant::now();
            let prev_tip_header_bits = node
                .storage
                .chain()
                .get_tip_header()
                .ok()
                .flatten()
                .map(|h| h.bits)
                .unwrap_or(0);
            let prev_tip = node.storage.chain().get_tip_hash_and_height().ok();
            match node.sync_coordinator.process_block(
                &blocks_arc,
                &node.protocol,
                Some(&node.storage),
                &block_data,
                current_height,
                &mut utxo_set,
                Some(Arc::clone(&node.metrics)),
                Some(Arc::clone(&node.profiler)),
            ) {
                Ok(true) => {
                    info!("Block accepted at height {}", current_height);

                    let validation_time_ms = validation_start_time.elapsed().as_millis() as u64;
                    let tip_changed = node
                        .storage
                        .chain()
                        .get_tip_hash_and_height()
                        .ok()
                        .zip(prev_tip.as_ref())
                        .is_some_and(|((new_tip, new_h), (old_tip, old_h))| {
                            new_tip != *old_tip || new_h != *old_h
                        });

                    // Publish block validation completed event (success)
                    if let Some(event_publisher) = node
                        .module_subsystem
                        .as_ref()
                        .and_then(|s| s.event_publisher.as_ref())
                    {
                        event_publisher
                            .publish_block_validation_completed(
                                &block_hash_for_validation,
                                current_height,
                                true,
                                validation_time_ms,
                                None,
                            )
                            .await;
                    }

                    if tip_changed {
                        let blocks_arc = node.storage.blocks();
                        let (block_hash, tip_height) = node
                            .storage
                            .chain()
                            .get_tip_hash_and_height()
                            .unwrap_or(([0u8; 32], current_height));

                        let connected = match blocks_arc.get_block(&block_hash) {
                            Ok(Some(block)) => {
                                let witnesses =
                                    crate::node::block_processor::load_witnesses_for_block(
                                        blocks_arc.as_ref(),
                                        &block,
                                        tip_height,
                                        node.protocol.get_protocol_version(),
                                    )
                                    .ok();
                                let obs = crate::node::fee_estimator::block_observation(
                                    &block,
                                    witnesses.as_deref().unwrap_or(&[]),
                                    tip_height,
                                    block_hash,
                                );
                                Some((block, obs))
                            }
                            _ => match crate::node::block_processor::parse_block_from_wire(
                                &block_data,
                            ) {
                                Ok((block, witnesses)) => {
                                    let obs = crate::node::fee_estimator::block_observation(
                                        &block, &witnesses, tip_height, block_hash,
                                    );
                                    Some((block, obs))
                                }
                                Err(err) => {
                                    warn!(
                                        "tip block {block_hash:?} missing after connect at height {tip_height}: {err}"
                                    );
                                    None
                                }
                            },
                        };
                        if let Some((block, obs)) = connected {
                            node.mempool_manager
                                .remove_for_connected_block_at(obs, &block.transactions);
                            node.network
                                .announce_connected_block(block_hash, block.header.clone())
                                .await;
                            if block.header.bits != prev_tip_header_bits
                                && let Some(ep) = node
                                    .module_subsystem
                                    .as_ref()
                                    .and_then(|s| s.event_publisher.as_ref())
                            {
                                ep.publish_mining_difficulty_changed(
                                    prev_tip_header_bits as u32,
                                    block.header.bits as u32,
                                    tip_height,
                                )
                                .await;
                                ep.publish_difficulty_adjusted(
                                    prev_tip_header_bits as u32,
                                    block.header.bits as u32,
                                    tip_height,
                                )
                                .await;
                            }

                            let transaction_count =
                                node.storage.transaction_count().unwrap_or(0) as u64;
                            if !utxo_set.is_empty() {
                                log_error(
                                    || {
                                        node.storage.chain().update_utxo_stats_cache(
                                            &block_hash,
                                            tip_height,
                                            &utxo_set,
                                            transaction_count,
                                        )
                                    },
                                    "Failed to update UTXO stats cache",
                                );
                            }

                            log_error(
                                || {
                                    node.storage.chain().calculate_and_cache_network_hashrate(
                                        tip_height,
                                        &blocks_arc,
                                    )
                                },
                                "Failed to update network hashrate cache",
                            );

                            if let Some(event_publisher) = node
                                .module_subsystem
                                .as_ref()
                                .and_then(|s| s.event_publisher.as_ref())
                            {
                                let mtp = node
                                    .storage
                                    .blocks()
                                    .headers_before_height_for_mtp(tip_height)
                                    .ok()
                                    .filter(|headers| !headers.is_empty())
                                    .map(|headers| {
                                        blvm_protocol::bip113::get_median_time_past(&headers)
                                    })
                                    .unwrap_or(block.header.timestamp);
                                event_publisher
                                    .publish_new_block_at(&block, &block_hash, tip_height, mtp)
                                    .await;
                            }

                            if let Err(e) = persist_connected_utxo_set(&node.storage, &utxo_set) {
                                warn!(
                                    "Failed to persist UTXO set after block {}: {}",
                                    tip_height, e
                                );
                            }
                            node.network.replace_utxo_snapshot(utxo_set.clone()).await;

                            #[cfg(feature = "utxo-commitments")]
                            {
                                if !utxo_set.is_empty()
                                    && let Some(pruning_manager) = node.storage.pruning()
                                    && let (Some(commitment_store), Some(_utxostore)) = (
                                        pruning_manager.commitment_store(),
                                        pruning_manager.utxostore(),
                                    )
                                {
                                    if let Err(e) = pruning_manager
                                        .generate_commitment_from_current_state(
                                            &block_hash,
                                            tip_height,
                                            &utxo_set,
                                            &commitment_store,
                                        )
                                    {
                                        warn!(
                                            "Failed to generate commitment for block {}: {}",
                                            tip_height, e
                                        );
                                    } else {
                                        debug!(
                                            "Generated UTXO commitment for block {}",
                                            tip_height
                                        );
                                    }
                                }
                            }

                            current_height = tip_height + 1;
                        } else {
                            warn!("Failed to load block at active tip height {tip_height}");
                        }
                    }

                    // IBD continues while the connected tip is behind the best stored header.
                    // `current_height` is the next block (tip + 1).
                    let chain_height = current_height.saturating_sub(1);
                    let best_header = node.storage.blocks().highest_stored_height().ok().flatten();
                    let is_ibd = node_is_in_ibd(chain_height, best_header);
                    if let Some(pruning_manager) = node.storage.pruning()
                        && let Ok(Some(prune_stats)) =
                            pruning_manager.incremental_prune_during_ibd(chain_height, is_ibd)
                    {
                        info!(
                            "Incremental pruning during IBD: {} blocks pruned, {} bytes freed",
                            prune_stats.blocks_pruned, prune_stats.storage_freed
                        );
                        // Flush storage to persist pruning changes
                        if let Err(e) = node.storage.flush() {
                            warn!("Failed to flush storage after incremental pruning: {}", e);
                        }
                    }

                    // Check for automatic pruning after block acceptance
                    if let Some(pruning_manager) = node.storage.pruning() {
                        let stats = pruning_manager.get_stats();
                        let should_prune = pruning_manager
                            .should_auto_prune(current_height, stats.last_prune_height);

                        if should_prune {
                            info!("Automatic pruning triggered at height {}", current_height);

                            // Calculate prune height based on configuration
                            let prune_height = pruning_manager
                                .config
                                .keep_window()
                                .map(|keep| current_height.saturating_sub(keep));

                            if let Some(prune_to_height) = prune_height
                                && prune_to_height < current_height
                            {
                                match pruning_manager.prune_to_height(
                                    prune_to_height,
                                    current_height,
                                    false,
                                ) {
                                    Ok(prune_stats) => {
                                        info!(
                                            "Automatic pruning completed: {} blocks pruned, {} blocks kept",
                                            prune_stats.blocks_pruned, prune_stats.blocks_kept
                                        );
                                        // Flush storage to persist pruning changes
                                        use crate::utils::log_error;
                                        log_error(
                                            || node.storage.flush(),
                                            "Failed to flush storage after automatic pruning",
                                        );
                                    }
                                    Err(e) => {
                                        warn!("Automatic pruning failed: {}", e);
                                    }
                                }
                            }
                        }
                    }
                }
                Ok(false) => {
                    warn!("Block rejected at height {}", current_height);
                    if let Err(e) = node.try_catch_up_ibd(&mut utxo_set).await {
                        if super::ibd_error_stops_node(&e) {
                            error!("Catch-up after block rejection failed fatally: {e:#}");
                            if let Err(stop_err) = node.stop().await {
                                warn!("shutdown after fatal catch-up failure failed: {stop_err}");
                            }
                            return Err(e);
                        }
                        warn!("Catch-up after block rejection failed: {}", e);
                    }
                    if let Ok(Some(h)) = node.storage.chain().get_height() {
                        current_height = h.saturating_add(1);
                    }
                    let validation_time_ms = validation_start_time.elapsed().as_millis() as u64;

                    // Publish block validation completed event (failure)
                    if let Some(event_publisher) = node
                        .module_subsystem
                        .as_ref()
                        .and_then(|s| s.event_publisher.as_ref())
                    {
                        event_publisher
                            .publish_block_validation_completed(
                                &block_hash_for_validation,
                                current_height,
                                false,
                                validation_time_ms,
                                Some("Block validation failed"),
                            )
                            .await;
                    }
                }
                Err(e) => {
                    if snapshot_journal_failure_stops(&e.to_string()) {
                        warn!("Error processing block: {e}");
                        if let Err(stop_err) = node.stop().await {
                            warn!("shutdown after unfinished snapshot journal failed: {stop_err}");
                        }
                        return Err(e);
                    }
                    warn!("Error processing block: {}", e);
                    let validation_time_ms = validation_start_time.elapsed().as_millis() as u64;

                    // Publish block validation completed event (error)
                    if let Some(event_publisher) = node
                        .module_subsystem
                        .as_ref()
                        .and_then(|s| s.event_publisher.as_ref())
                    {
                        event_publisher
                            .publish_block_validation_completed(
                                &block_hash_for_validation,
                                current_height,
                                false,
                                validation_time_ms,
                                Some(&format!("Block processing error: {e}")),
                            )
                            .await;
                    }
                }
            }
        }

        // Peer traffic is drained by the background task spawned in start_components
        // (`NetworkManager::process_messages`). Do not call it here: it never returns until
        // the channel closes, which would starve this loop and leave `pending_blocks` undrained.

        tokio::select! {
            biased;
            Ok(()) = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    info!("Shutdown signal received, stopping node gracefully...");
                    break;
                }
            }
            _ = tokio::time::sleep(HANDSHAKE_POLL_SLEEP) => {}
        }

        loop_counter = loop_counter.saturating_add(1);

        // Peers advance the tip while we idle; re-check every ~5s and resume parallel IBD when behind.
        if loop_counter.is_multiple_of(50) {
            if let Err(e) = node.mempool_manager.process_once().await {
                warn!("Mempool maintenance failed: {}", e);
            }
            if let Err(e) = node.try_catch_up_ibd(&mut utxo_set).await {
                if super::ibd_error_stops_node(&e) {
                    error!("Periodic catch-up sync failed fatally: {e:#}");
                    if let Err(stop_err) = node.stop().await {
                        warn!("shutdown after fatal catch-up failure failed: {stop_err}");
                    }
                    return Err(e);
                }
                warn!("Catch-up sync check failed: {}", e);
            }
            if let Ok(Some(h)) = node.storage.chain().get_height() {
                current_height = h.saturating_add(1);
            }
            #[cfg(feature = "production")]
            {
                let data_dir = node.data_dir.as_path();
                if crate::storage::assumeutxo::read_base_blockhash_marker(data_dir)
                    .ok()
                    .flatten()
                    .is_some()
                {
                    let network = node
                        .config
                        .as_ref()
                        .and_then(|c| c.protocol_version.as_deref())
                        .unwrap_or("regtest");
                    let peer_addresses: Vec<String> = node
                        .network
                        .peer_addresses_for_ibd()
                        .iter()
                        .map(|addr| addr.to_string())
                        .collect();
                    crate::node::background_validation::ensure_assumeutxo_background_validation(
                        data_dir,
                        network,
                        Arc::clone(&node.protocol),
                        Arc::clone(&node.network),
                        peer_addresses,
                    );
                }
            }
        }

        // Maintain steady-state outbound peer slots (~30s) so dropped peers are replaced
        // and feelers periodically probe New addresses without overlapping in-flight dials.
        if loop_counter.is_multiple_of(300) && !crate::config::ibd_serve_only() {
            let net = Arc::clone(&node.network);
            tokio::spawn(async move {
                if let Err(e) = net.maintain_outbound_peers().await {
                    debug!("Steady-state outbound maintenance failed: {}", e);
                }
            });
        }

        // Check node health periodically
        node.check_health().await?;

        // Check disk space periodically (every 10 iterations = ~1 second)
        // Use timeout to prevent hanging on slow disk operations
        let counter = node
            .disk_check_counter
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if counter.is_multiple_of(10) {
            let timeout_dur = node.storage_timeout();
            use crate::utils::with_custom_timeout;
            match with_custom_timeout(async { node.check_disk_space().await }, timeout_dur).await {
                Ok(Ok(())) => {
                    // Disk check succeeded
                }
                Ok(Err(e)) => {
                    warn!("Disk space check failed: {}", e);
                    // Continue - disk errors don't stop the node
                }
                Err(_) => {
                    warn!("Disk space check timed out");
                    // Continue - timeout doesn't stop the node
                }
            }
        }
    }

    // Graceful shutdown - stop all components
    info!("Initiating graceful shutdown...");
    node.stop().await?;
    Ok(())
}

/// Write the in-memory map only when connect kept the chain there.
///
/// A snapshot connect clears the map. `store_utxo_set` on that empty map
/// deletes every row in the chainstate table.
pub(crate) fn persist_connected_utxo_set(
    storage: &crate::storage::Storage,
    utxo_set: &blvm_protocol::UtxoSet,
) -> Result<()> {
    if utxo_set.is_empty() {
        return Ok(());
    }
    storage.utxos().store_utxo_set(utxo_set)
}

#[cfg(test)]
mod tests {
    use super::{block_hash_from_wire_prefix, node_is_in_ibd, snapshot_journal_failure_stops};

    #[test]
    fn snapshot_journal_failure_stops_the_node() {
        assert!(snapshot_journal_failure_stops(
            "snapshot journal unfinished: reorg journal tip aa has no header"
        ));
        assert!(!snapshot_journal_failure_stops("peer disconnected"));
        assert!(!snapshot_journal_failure_stops("Block validation failed"));
    }

    #[test]
    fn node_is_in_ibd_follows_the_header_tip() {
        assert!(node_is_in_ibd(5000, Some(5001)));
        assert!(!node_is_in_ibd(5000, Some(5000)));
        assert!(node_is_in_ibd(999, None));
        assert!(!node_is_in_ibd(1000, Some(1000)));
    }

    #[test]
    fn wire_prefix_hash_is_the_first_80_bytes() {
        let mut data = vec![7u8; 120];
        data[79] = 3;
        data[80] = 9;
        let hash = block_hash_from_wire_prefix(&data).unwrap();
        assert_eq!(hash, crate::storage::hashing::double_sha256(&data[..80]));
        assert_ne!(hash, crate::storage::hashing::double_sha256(&data));
        assert!(block_hash_from_wire_prefix(&data[..79]).is_none());
    }

    #[test]
    fn an_empty_connected_set_does_not_erase_the_chainstate_table() {
        use blvm_protocol::{OutPoint, UTXO};

        let temp = tempfile::TempDir::new().unwrap();
        let storage = crate::storage::Storage::new(temp.path()).unwrap();
        let prevout = OutPoint {
            hash: [4u8; 32],
            index: 0,
        };
        storage
            .utxos()
            .add_utxo(
                &prevout,
                &UTXO {
                    value: 50_000,
                    script_pubkey: vec![0x51].into(),
                    height: 1,
                    is_coinbase: true,
                },
            )
            .unwrap();
        super::persist_connected_utxo_set(&storage, &blvm_protocol::UtxoSet::default()).unwrap();
        assert!(storage.utxos().get_utxo(&prevout).unwrap().is_some());

        let replacement = OutPoint {
            hash: [5u8; 32],
            index: 0,
        };
        let mut connected = blvm_protocol::UtxoSet::default();
        connected.insert(
            replacement,
            std::sync::Arc::new(UTXO {
                value: 25_000,
                script_pubkey: vec![0x51].into(),
                height: 2,
                is_coinbase: true,
            }),
        );
        super::persist_connected_utxo_set(&storage, &connected).unwrap();
        assert!(storage.utxos().get_utxo(&prevout).unwrap().is_none());
        assert!(storage.utxos().get_utxo(&replacement).unwrap().is_some());
    }
}

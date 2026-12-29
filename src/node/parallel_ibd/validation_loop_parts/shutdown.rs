// Clean teardown and final durability flush for `run_validation_loop` (Item 5 stage split).

fn shutdown_validation_loop(
    state: &mut ValidationLoopState,
    workers: &mut ValidationWorkers,
) -> Result<()> {
    #[cfg(feature = "production")]
    state
        .skip_undo_flusher
        .close_and_join(&mut state.pending_skip_undos)?;
    #[cfg(not(feature = "production"))]
    let _ = &mut state.pending_skip_undos;
    state.filter_writer.close_and_join();
    super::local_block::publish_ibd_undo_floor(0);

    info!("IBD shutdown: signaling engine append / validation workers");
    workers.engine_append.close_and_join();
    drop(workers.valjob_tx.take());
    state.deferred_dropper.close_and_join();
    state.tip_syncer.close_and_join();
    for worker in workers.validate_workers.drain(..) {
        if let Err(e) = worker.join() {
            warn!("IBD validate worker join error: {:?}", e);
        }
    }
    for worker in workers.muhash_workers.drain(..) {
        if let Err(e) = worker.join() {
            warn!("IBD muhash worker join error: {:?}", e);
        }
    }
    if state.muhash_fold_active {
        let last_drained = state.validation_height.load(Ordering::Relaxed);
        muhash_fold_through(
            &mut state.muhash_folder,
            &workers.muhash_rx,
            &state.ibd_muhash_accumulator,
            last_drained,
        )?;
        info!(
            "IBD shutdown: MuHash folded through h={} (pending={})",
            state.muhash_folder.folded_through(),
            state.muhash_folder.pending_len()
        );
    }

    info!("IBD shutdown: validation workers joined; stopping retire thread");
    if let Some(ref mut w) = workers.ram_retire_worker {
        w.close_and_join();
    }
    retire_thread_shutdown(&mut workers.retire_dispatcher, &state.retire_err)?;
    info!("IBD shutdown: retire thread stopped");

    let mut combined_shutdown_sub_mh =
        join_all_utxo_flush_handles(&state.utxo_flush_handles, "post-retire")?;
    combined_shutdown_sub_mh = combined_shutdown_sub_mh.multiply(&join_all_utxo_flush_handles(
        &state.utxo_flush_handles,
        "final-package",
    )?);
    {
        let mut mh_guard = state.ibd_muhash_accumulator.lock();
        *mh_guard = std::mem::take(&mut *mh_guard).multiply(&combined_shutdown_sub_mh);
    }

    for handle in state.flush_handles.drain(..) {
        match handle.join() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e),
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "Block storage flush thread panicked: {e:?}"
                ));
            }
        }
    }
    let final_commit_job = if workers.commit_seal_worker.is_some() {
        state
            .pending_blocks
            .last()
            .map(|(flat, h, undo)| CommitSealJob {
                height: *h,
                tip_hash: crate::node::parallel_ibd::types::flat_block_hash(flat),
                undo_log: undo.clone(),
                persist_tip: true,
                muhash: seal_muhash_snapshot(
                    state.muhash_fold_active,
                    &mut state.muhash_folder,
                    &workers.muhash_rx,
                    &state.ibd_muhash_accumulator,
                    *h,
                ),
            })
    } else {
        None
    };
    if !state.skip_storage && !state.pending_blocks.is_empty() {
        info!(
            "Flushing final {} pending blocks (before watermark)",
            state.pending_blocks.len()
        );
        state.parallel_ibd.flush_pending_blocks_with_opts(
            &state.blockstore,
            Some(&state.storage),
            &mut state.pending_blocks,
            IbdBlockFlushOpts::shutdown_sync(),
        )?;
    }
    crate::node::reliability_decisions::shutdown_step(state.storage.flush())
        .context("IBD shutdown: storage.flush after block drain failed")?;
    if let Some(mut worker) = workers.commit_seal_worker.take() {
        worker.finish_and_seal(final_commit_job);
    }

    let last_validated = state.next_validation_height.saturating_sub(1);
    let shutdown_requested =
        crate::node::parallel_ibd::IBD_SHUTDOWN_REQUESTED.load(Ordering::Acquire);
    if last_validated < state.effective_end_height() {
        if shutdown_requested {
            if let Some(ref db) = state.utxo_engine {
                db.flush_contiguous_length_sidecar();
            }
            let steps = if state.utxo_engine.is_some() {
                crate::node::reliability_decisions::shutdown_step(
                    state
                        .storage
                        .chain()
                        .persist_engine_validation_tip(last_validated),
                )
                .with_context(|| {
                    format!(
                        "IBD shutdown: failed to persist engine validation tip at h={last_validated}"
                    )
                })
                .and_then(|_| {
                    crate::node::reliability_decisions::shutdown_step(state.storage.flush())
                        .context("IBD shutdown: storage flush after engine resume hint failed")
                })
            } else {
                Ok(())
            };
            crate::node::reliability_decisions::clear_dirty_after_shutdown(steps, || {
                if let Some(data_dir) = state.storage.data_dir() {
                    let engine_path = crate::config::ibd::ibd_engine_path(Some(data_dir.as_path()));
                    crate::storage::ibd_engine::clear_engine_dirty_flag(&engine_path);
                }
            })?;
            info!(
                "IBD shutdown: graceful stop at height {} (target {}); block store flushed",
                last_validated,
                state.effective_end_height()
            );
            return Ok(());
        }
        return Err(anyhow::anyhow!(
            "IBD incomplete: validated through height {} but need {}",
            last_validated,
            state.effective_end_height()
        ));
    }

    crate::node::reliability_decisions::clear_dirty_after_shutdown(
        crate::node::reliability_decisions::shutdown_step(state.storage.flush()).with_context(
            || format!("Failed to flush storage at final shutdown (height {last_validated})"),
        ),
        || {
            if let Some(ref db) = state.utxo_engine {
                db.flush_contiguous_length_sidecar();
            }
            if let Some(data_dir) = state.storage.data_dir() {
                let engine_path = crate::config::ibd_engine_path(Some(data_dir.as_path()));
                crate::storage::ibd_engine::clear_engine_dirty_flag(&engine_path);
            }
            info!("IBD shutdown: validation loop complete");
        },
    )?;
    Ok(())
}

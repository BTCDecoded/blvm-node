use super::*;
use blvm_consensus::reorganization::{BlockUndoLog, UndoEntry};
use blvm_protocol::bip158::build_block_filter;
use blvm_protocol::{BlockHeader, TransactionInput, TransactionOutput, UTXO};

struct Chain {
    _dir: tempfile::TempDir,
    storage: Arc<Storage>,
    blocks: Vec<(Hash, Block)>,
}

fn tx(prevout: OutPoint, script: u8, tag: u8) -> Transaction {
    Transaction {
        version: 1,
        inputs: vec![TransactionInput {
            prevout,
            script_sig: vec![tag, 1],
            sequence: 0xffff_ffff,
        }]
        .into(),
        outputs: vec![TransactionOutput {
            value: 1_000,
            script_pubkey: vec![0x51, script],
        }]
        .into(),
        lock_time: 0,
    }
}

fn coinbase(tag: u8) -> Transaction {
    tx(
        OutPoint {
            hash: ZERO,
            index: 0xffff_ffff,
        },
        0x10 + tag,
        tag,
    )
}

fn out(t: &Transaction) -> OutPoint {
    OutPoint {
        hash: calculate_tx_id(t),
        index: 0,
    }
}

fn block(prev: Hash, nonce: u64, txs: Vec<Transaction>) -> Block {
    Block {
        header: BlockHeader {
            version: 1,
            prev_block_hash: prev,
            merkle_root: ZERO,
            timestamp: 1_600_000_000 + nonce,
            bits: 0,
            nonce,
        },
        transactions: txs.into_boxed_slice(),
    }
}

impl Chain {
    /// Genesis header only, as startup leaves it.
    fn new() -> Self {
        let dir = tempfile::TempDir::new().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        Self::on(dir, storage)
    }

    fn on(dir: tempfile::TempDir, storage: Storage) -> Self {
        let storage = Arc::new(storage);
        let genesis = blvm_protocol::block::genesis_block(blvm_protocol::types::Network::Testnet);
        let hash = storage.blocks().get_block_hash(&genesis);
        storage.chain().initialize(&genesis.header).unwrap();
        storage
            .blocks()
            .store_header(&hash, &genesis.header)
            .unwrap();
        storage.blocks().store_height(0, &hash).unwrap();
        Self {
            _dir: dir,
            storage,
            blocks: vec![(hash, genesis)],
        }
    }

    /// Three blocks; the last spends the first block's coinbase.
    fn with_spend() -> Self {
        Self::new().add_spend()
    }

    fn add_spend(mut self) -> Self {
        let chain = &mut self;
        let first = coinbase(1);
        let spent = out(&first);
        chain.push(vec![first]);
        chain.push(vec![coinbase(2)]);
        chain.push(vec![coinbase(3), tx(spent, 0x30, 3)]);
        self
    }

    fn push(&mut self, txs: Vec<Transaction>) -> Hash {
        let height = self.blocks.len() as u64;
        let b = block(self.tip(), height, txs);
        let hash = self.store(height, &b);
        self.blocks.push((hash, b));
        hash
    }

    fn store(&self, height: u64, b: &Block) -> Hash {
        let blocks = self.storage.blocks();
        let hash = blocks.get_block_hash(b);
        blocks.store_block(b).unwrap();
        blocks.store_header(&hash, &b.header).unwrap();
        blocks.store_height(height, &hash).unwrap();
        self.storage
            .chain()
            .update_tip(&hash, &b.header, height)
            .unwrap();
        hash
    }

    fn tip(&self) -> Hash {
        self.blocks.last().unwrap().0
    }

    fn body(&self, height: usize) -> Option<Vec<u8>> {
        self.storage
            .blocks()
            .get_filter(&self.blocks[height].0)
            .unwrap()
            .map(|(_, data)| data)
    }

    fn header(&self, height: usize) -> Option<Hash> {
        self.storage
            .blocks()
            .get_filter_header(&self.blocks[height].0)
            .unwrap()
    }

    fn expected(&self, height: usize, spent: &[Vec<u8>]) -> Vec<u8> {
        let (hash, b) = &self.blocks[height];
        build_block_filter(hash, &b.transactions, spent)
            .unwrap()
            .filter_data
            .to_vec()
    }

    fn assert_chained(&self) {
        let mut prev = ZERO;
        for height in 0..self.blocks.len() {
            prev = chain_header(&self.body(height).unwrap(), &prev);
            assert_eq!(self.header(height), Some(prev), "height {height}");
        }
    }

    fn scratch_rows(&self) -> usize {
        let tree = self.storage.blocks().metadata_tree().unwrap();
        tree.iter()
            .map(|row| row.unwrap().0)
            .filter(|k| k.starts_with(SCRATCH_PREFIX) || k == SCRATCH_KEY)
            .count()
    }
}

fn undo_for(op: OutPoint, script: Vec<u8>) -> BlockUndoLog {
    let mut undo = BlockUndoLog::new();
    undo.push(UndoEntry {
        outpoint: op,
        previous_utxo: Some(Arc::new(UTXO {
            value: 1_000,
            script_pubkey: script.into(),
            height: 1,
            is_coinbase: false,
        })),
        new_utxo: None,
    });
    undo
}

#[test]
fn catch_up_backfills_without_undo_and_uses_genesis_fallback() {
    let chain = Chain::with_spend();
    assert!(!servable(&chain.storage, &chain.tip()).unwrap());
    assert_eq!(catch_up(&chain.storage, None).unwrap(), CatchUp::Done);
    assert_eq!(hex::encode(chain.body(0).unwrap()), "019dfca8");
    assert_eq!(
        chain.body(3).unwrap(),
        chain.expected(3, &[vec![0x51, 0x11]])
    );
    chain.assert_chained();
    assert_eq!(chain.scratch_rows(), 0);
    assert!(servable(&chain.storage, &chain.tip()).unwrap());
}

#[test]
fn second_pass_leaves_stored_filters_alone() {
    let chain = Chain::with_spend();
    catch_up(&chain.storage, None).unwrap();
    let hash = chain.blocks[2].0;
    chain.storage.blocks().store_filter(&hash, 0, &[0]).unwrap();
    chain.storage.blocks().remove_block_body(&hash).unwrap();
    assert_eq!(catch_up(&chain.storage, None).unwrap(), CatchUp::Done);
    assert_eq!(chain.body(2).unwrap(), vec![0]);
}

#[test]
fn legacy_headers_are_replaced() {
    let chain = Chain::with_spend();
    for (hash, _) in &chain.blocks {
        chain
            .storage
            .blocks()
            .store_filter_header(hash, &[9; 32])
            .unwrap();
    }
    assert!(lookup_or_build(&chain.storage, &chain.blocks[1].0).is_err());
    catch_up(&chain.storage, None).unwrap();
    chain.assert_chained();
}

#[test]
fn interrupted_backfill_resumes() {
    let mut chain = Chain::with_spend();
    let spent = out(&chain.blocks[2].1.transactions[0]);
    chain.push(vec![coinbase(4), tx(spent, 0x31, 4)]);
    let mut pass = Pass::default();
    // Index through 2 and open the scratch table, then fill it partway.
    catch_up_step(&chain.storage, None, &mut pass).unwrap();
    let tree = chain.storage.blocks().metadata_tree().unwrap();
    assert!(tree.contains_key(SCRATCH_KEY).unwrap());
    let mut scratch = Scratch {
        tree: tree.as_ref(),
        staged: FxHashMap::default(),
    };
    scratch.apply(&chain.blocks[0].1, 0).unwrap();
    scratch.apply(&chain.blocks[1].1, 1).unwrap();
    let mut ops: Ops = scratch.staged.into_iter().collect();
    let cursor = IndexTip {
        height: 1,
        hash: chain.blocks[1].0,
    };
    put(&mut ops, SCRATCH_KEY.to_vec(), cursor.encode().to_vec());
    commit(tree.as_ref(), ops).unwrap();

    assert_eq!(catch_up(&chain.storage, None).unwrap(), CatchUp::Done);
    assert_eq!(
        chain.body(4).unwrap(),
        chain.expected(4, &[vec![0x51, 0x12]])
    );
    chain.assert_chained();
    assert_eq!(chain.scratch_rows(), 0);
}

#[test]
fn missing_body_stops_catch_up() {
    let chain = Chain::with_spend();
    chain
        .storage
        .blocks()
        .remove_block_body(&chain.blocks[2].0)
        .unwrap();
    assert_eq!(
        catch_up(&chain.storage, None).unwrap(),
        CatchUp::MissingBody(2)
    );
    assert_eq!(indexed_tip(&chain.storage).unwrap().unwrap().height, 1);
    assert!(!servable(&chain.storage, &chain.blocks[1].0).unwrap());
    assert_eq!(chain.scratch_rows(), 0);
}

#[test]
fn undo_without_same_block_spend_is_enough() {
    let mut chain = Chain::new();
    let external = OutPoint {
        hash: [7; 32],
        index: 1,
    };
    let parent = tx(external, 0x40, 1);
    let child = tx(out(&parent), 0x41, 2);
    let hash = chain.push(vec![coinbase(1), parent, child]);
    chain
        .storage
        .blocks()
        .store_undo_log(&hash, &undo_for(external, vec![0x52]))
        .unwrap();
    index_connected(&chain.storage, &hash, 1).unwrap();
    assert_eq!(chain.body(1).unwrap(), chain.expected(1, &[vec![0x52]]));
    chain.assert_chained();
}

#[test]
fn lookup_serves_stored_filter_and_never_walks_ancestors() {
    let chain = Chain::with_spend();
    catch_up(&chain.storage, Some(2)).unwrap();
    let err = lookup_or_build(&chain.storage, &chain.tip()).unwrap_err();
    assert!(err.to_string().contains("not available"), "{err}");
    assert!(lookup_or_build(&chain.storage, &[5; 32]).unwrap().is_none());

    catch_up(&chain.storage, None).unwrap();
    chain
        .storage
        .blocks()
        .remove_block_body(&chain.tip())
        .unwrap();
    let (body, header) = lookup_or_build(&chain.storage, &chain.tip())
        .unwrap()
        .unwrap();
    assert_eq!(Some(body), chain.body(3));
    assert_eq!(Some(header), chain.header(3));
}

#[test]
fn reorg_moves_the_indexed_tip() {
    let mut chain = Chain::new();
    let fork = chain.push(vec![coinbase(1)]);
    chain.push(vec![coinbase(2)]);
    catch_up(&chain.storage, None).unwrap();

    let other = block(fork, 50, vec![coinbase(5)]);
    let hash = chain.store(2, &other);
    index_connected(&chain.storage, &hash, 2).unwrap();
    assert_eq!(
        indexed_tip(&chain.storage).unwrap(),
        Some(IndexTip { height: 2, hash })
    );
    chain.blocks[2] = (hash, other);
    chain.assert_chained();

    let third = block(fork, 60, vec![coinbase(6)]);
    let hash = chain.store(2, &third);
    assert!(!servable(&chain.storage, &fork).unwrap());
    catch_up(&chain.storage, None).unwrap();
    chain.blocks[2] = (hash, third);
    chain.assert_chained();
}

fn pending(chain: &Chain, height: usize) -> PendingFilter {
    let (hash, b) = &chain.blocks[height];
    let wire = blvm_protocol::serialization::serialize_block(b);
    let flat = blvm_primitives::FlatBlock::parse(Arc::from(wire)).unwrap();
    let spent: &[&[u8]] = if has_spends(b) { &[&[0x51, 0x11]] } else { &[] };
    PendingFilter {
        height: height as u64,
        hash: *hash,
        prev: b.header.prev_block_hash,
        filter: build_from_flat(&flat, hash, spent.iter().copied()).unwrap(),
    }
}

#[test]
fn download_writer_chains_in_order_and_keeps_bodies_past_a_gap() {
    let chain = Chain::with_spend();
    let mut writer = IbdFilterWriter::spawn(Arc::clone(&chain.storage));
    writer.submit(pending(&chain, 1));
    writer.submit(pending(&chain, 3));
    writer.close_and_join();
    assert_eq!(indexed_tip(&chain.storage).unwrap().unwrap().height, 1);
    assert_eq!(
        chain.body(3).unwrap(),
        chain.expected(3, &[vec![0x51, 0x11]])
    );
    assert!(chain.header(3).is_none());

    catch_up(&chain.storage, None).unwrap();
    chain.assert_chained();
}

#[test]
fn seal_waits_for_queued_filters() {
    let chain = Chain::with_spend();
    wait_for_ibd_filters(&chain.storage, 3);
    let mut writer = IbdFilterWriter::spawn(Arc::clone(&chain.storage));
    for height in 1..=3 {
        writer.submit(pending(&chain, height));
        wait_for_ibd_filters(&chain.storage, height as u64 + 10);
        assert!(chain.header(height).is_some(), "height {height}");
    }
    writer.close_and_join();
    wait_for_ibd_filters(&chain.storage, 3);
    chain.assert_chained();
}

#[test]
fn replayed_batch_continues_past_the_indexed_tip() {
    let chain = Chain::with_spend();
    catch_up(&chain.storage, Some(2)).unwrap();
    let batch: Vec<_> = (1..=3).map(|height| pending(&chain, height)).collect();
    assert!(append(&chain.storage, &batch).unwrap());
    assert_eq!(indexed_tip(&chain.storage).unwrap().unwrap().height, 3);
    chain.assert_chained();
}

fn wait_until(done: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn indexed_height(chain: &Chain) -> Option<u64> {
    indexed_tip(&chain.storage).unwrap().map(|tip| tip.height)
}

#[test]
#[serial_test::serial(ibd)]
fn local_repair_closes_gaps_without_a_scratch_pass() {
    let mut chain = Chain::with_spend();
    // Leave a scratch table from an earlier backfill.
    catch_up_step(&chain.storage, None, &mut Pass::default()).unwrap();
    catch_up_step(&chain.storage, None, &mut Pass::default()).unwrap();
    assert!(chain.scratch_rows() > 0);

    start_background(&chain.storage, false);
    wait_until(|| {
        jobs()
            .get(&job_id(&chain.storage))
            .is_some_and(|job| job.blocked)
    });
    assert_eq!(indexed_height(&chain), Some(2));
    assert_eq!(chain.scratch_rows(), 0);
    stop_background(&chain.storage);

    let spent = out(&chain.blocks[1].1.transactions[0]);
    chain
        .storage
        .blocks()
        .store_undo_log(&chain.tip(), &undo_for(spent, vec![0x51, 0x11]))
        .unwrap();
    start_background(&chain.storage, false);
    wait_until(|| indexed_height(&chain) == Some(3));

    // A block connected without its filter is filled in by the next connect.
    chain.push(vec![coinbase(4)]);
    let hash = chain.push(vec![coinbase(5)]);
    index_connected(&chain.storage, &hash, 5).unwrap();
    wait_until(|| indexed_height(&chain) == Some(5));
    chain.assert_chained();

    chain.storage.blocks().clear_height_index(5).unwrap();
    let (parent, b) = &chain.blocks[4];
    chain
        .storage
        .chain()
        .update_tip(parent, &b.header, 4)
        .unwrap();
    chain_rewound(&chain.storage);
    wait_until(|| indexed_height(&chain) == Some(4));
    assert!(servable(&chain.storage, parent).unwrap());

    stop_background(&chain.storage);
    assert!(!jobs().contains_key(&job_id(&chain.storage)));
}

fn tree_of(chain: &Chain) -> Arc<dyn Tree> {
    chain.storage.blocks().metadata_tree().unwrap()
}

fn job_idle(chain: &Chain) -> bool {
    jobs()
        .get(&job_id(&chain.storage))
        .is_some_and(|job| !job.running)
}

fn store_body(chain: &Chain, height: usize, spent: &[Vec<u8>]) {
    let (hash, b) = &chain.blocks[height];
    let filter = build_block_filter(hash, &b.transactions, spent).unwrap();
    chain
        .storage
        .blocks()
        .store_filter(hash, filter.num_elements, &filter.filter_data)
        .unwrap();
}

#[test]
fn every_network_genesis_has_a_filter_without_a_stored_body() {
    use blvm_protocol::{BitcoinProtocolEngine, ProtocolVersion};
    for version in [
        ProtocolVersion::BitcoinV1,
        ProtocolVersion::Testnet3,
        ProtocolVersion::Testnet4,
        ProtocolVersion::Regtest,
        ProtocolVersion::Signet,
    ] {
        let engine = BitcoinProtocolEngine::new(version).unwrap();
        let genesis = &engine.get_network_params().genesis_block;
        let dir = tempfile::TempDir::new().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        storage.chain().initialize(&genesis.header).unwrap();
        let hash = storage.chain().get_tip_hash().unwrap().unwrap();
        storage
            .blocks()
            .store_header(&hash, &genesis.header)
            .unwrap();
        // A genesis hash this store does not use stays unknown.
        assert!(lookup_or_build(&storage, &hash).unwrap().is_none());
        storage.blocks().store_height(0, &hash).unwrap();

        let (body, header) = lookup_or_build(&storage, &hash).unwrap().unwrap();
        let expected = build_block_filter(&hash, &genesis.transactions, &[]).unwrap();
        assert_eq!(&body, expected.filter_data.as_ref(), "{version:?}");
        assert_eq!(header, chain_header(&body, &ZERO));
        assert_eq!(catch_up(&storage, None).unwrap(), CatchUp::Done);
        assert!(servable(&storage, &hash).unwrap(), "{version:?}");
    }
}

#[test]
fn backfill_spans_several_commits() {
    let mut chain = Chain::new();
    let mut prev: Option<(OutPoint, Vec<u8>)> = None;
    let mut expected = Vec::new();
    for i in 0..(2 * CATCH_UP_BLOCKS as u32 + 20) {
        let mut cb = coinbase(1);
        cb.lock_time = u64::from(i);
        cb.outputs[0].script_pubkey = vec![0x51, (i % 250) as u8, (i / 250) as u8];
        let mut txs = vec![cb.clone()];
        let mut spent = Vec::new();
        // The first spend comes late, so filling the scratch table takes several commits.
        if i > CATCH_UP_BLOCKS as u32
            && let Some((op, script)) = prev.take()
        {
            let parent = tx(op, 0x77, 9);
            let child = tx(out(&parent), 0x78, 10);
            txs.extend([parent, child]);
            spent.push(script);
        }
        prev = Some((out(&cb), cb.outputs[0].script_pubkey.to_vec()));
        chain.push(txs);
        expected.push(chain.expected(i as usize + 1, &spent));
    }
    assert_eq!(catch_up(&chain.storage, None).unwrap(), CatchUp::Done);
    for (i, body) in expected.into_iter().enumerate() {
        assert_eq!(chain.body(i + 1), Some(body), "height {}", i + 1);
    }
    chain.assert_chained();
    assert_eq!(chain.scratch_rows(), 0);
}

#[test]
fn scratch_table_handles_empty_and_unspendable_scripts() {
    let mut chain = Chain::new();
    let mut funding = coinbase(1);
    funding.outputs = [vec![], vec![0x6a, 0x01], vec![0x53]]
        .into_iter()
        .map(|script_pubkey| TransactionOutput {
            value: 1_000,
            script_pubkey,
        })
        .collect::<Vec<_>>()
        .into();
    let at = |index| OutPoint {
        hash: calculate_tx_id(&funding),
        index,
    };
    let mut spend = tx(at(0), 0x30, 2);
    let mut second = spend.inputs[0].clone();
    second.prevout = at(2);
    spend.inputs = vec![spend.inputs[0].clone(), second].into();
    chain.push(vec![funding.clone()]);
    chain.push(vec![coinbase(2), spend]);

    let tree = tree_of(&chain);
    let mut scratch = Scratch {
        tree: tree.as_ref(),
        staged: FxHashMap::default(),
    };
    scratch.apply(&chain.blocks[1].1, 1).unwrap();
    assert!(scratch.staged.contains_key(&scratch_key(&at(0))));
    assert!(!scratch.staged.contains_key(&scratch_key(&at(1))));

    assert_eq!(catch_up(&chain.storage, None).unwrap(), CatchUp::Done);
    assert_eq!(
        chain.body(2).unwrap(),
        chain.expected(2, &[vec![], vec![0x53]])
    );
}

#[test]
fn backfill_fails_on_an_unknown_spend() {
    let mut chain = Chain::new();
    let unknown = OutPoint {
        hash: [7; 32],
        index: 0,
    };
    chain.push(vec![coinbase(1), tx(unknown, 0x30, 1)]);
    let err = catch_up(&chain.storage, None).unwrap_err();
    assert!(err.to_string().contains("spent output missing"), "{err}");
    assert!(chain.body(1).is_none());
    assert_eq!(indexed_height(&chain), Some(0));
}

#[test]
fn pruned_history_below_the_gap_ends_the_backfill() {
    let mut chain = Chain::with_spend();
    chain.push(vec![coinbase(4)]);
    // Height 1 has a filter but no body, so the scratch table cannot be filled.
    store_body(&chain, 1, &[]);
    chain
        .storage
        .blocks()
        .remove_block_body(&chain.blocks[1].0)
        .unwrap();
    assert_eq!(
        catch_up(&chain.storage, None).unwrap(),
        CatchUp::MissingBody(1)
    );
    assert_eq!(indexed_height(&chain), Some(2));
    assert_eq!(chain.scratch_rows(), 0);
}

#[test]
fn pruned_body_during_backfill_falls_back_to_stored_filters() {
    let mut chain = Chain::with_spend();
    let spent = out(&chain.blocks[2].1.transactions[0]);
    chain.push(vec![coinbase(4)]);
    chain.push(vec![coinbase(5), tx(spent, 0x31, 5)]);
    store_body(&chain, 4, &[]);
    chain
        .storage
        .blocks()
        .remove_block_body(&chain.blocks[4].0)
        .unwrap();
    assert_eq!(
        catch_up(&chain.storage, None).unwrap(),
        CatchUp::MissingBody(4)
    );
    assert_eq!(indexed_height(&chain), Some(4));
    assert_eq!(chain.scratch_rows(), 0);

    chain
        .storage
        .blocks()
        .store_undo_log(&chain.tip(), &undo_for(spent, vec![0x51, 0x12]))
        .unwrap();
    assert_eq!(catch_up(&chain.storage, None).unwrap(), CatchUp::Done);
    chain.assert_chained();
}

#[test]
fn stale_scratch_table_is_discarded() {
    let chain = Chain::with_spend();
    catch_up(&chain.storage, Some(2)).unwrap();
    let tree = tree_of(&chain);
    let junk = scratch_key(&OutPoint {
        hash: [0xff; 32],
        index: 0,
    });
    let off_chain = IndexTip {
        height: 1,
        hash: [3; 32],
    };
    let ahead = IndexTip {
        height: 3,
        hash: chain.tip(),
    };
    for marker in [
        off_chain.encode().to_vec(),
        ahead.encode().to_vec(),
        vec![9, 9],
        vec![SCRATCH_DROP, 200],
    ] {
        tree.insert(&junk, &[1, 0x51]).unwrap();
        tree.insert(SCRATCH_KEY, &marker).unwrap();
        assert!(matches!(
            catch_up_step(&chain.storage, None, &mut Pass::default()).unwrap(),
            Step::More
        ));
        let row = tree.get(SCRATCH_KEY).unwrap();
        assert!(
            row.is_none() || row == Some(vec![SCRATCH_DROP]),
            "{marker:?}"
        );
    }
    assert_eq!(catch_up(&chain.storage, None).unwrap(), CatchUp::Done);
    chain.assert_chained();
    assert_eq!(chain.scratch_rows(), 0);
}

#[test]
fn scratch_cleanup_is_split_and_spares_other_rows() {
    let chain = Chain::new();
    let tree = tree_of(&chain);
    let mut batch = tree.batch().unwrap();
    // Put CATCH_UP_OPS + 1 rows in the same leading-byte bucket so cleanup must
    // bound every commit to CATCH_UP_OPS rows even within one 1/256 slice.
    for i in 0..=CATCH_UP_OPS as u32 {
        let op = OutPoint {
            hash: [0; 32],
            index: i,
        };
        batch.put(&scratch_key(&op), &[1]);
    }
    let last = scratch_key(&OutPoint {
        hash: [0xff; 32],
        index: u32::MAX,
    });
    batch.put(&last, &[1]);
    batch.put(b"cft:", &[1]);
    batch.put(SCRATCH_KEY, &[SCRATCH_DROP, 0]);
    batch.commit().unwrap();

    drop_scratch_step(tree.as_ref()).unwrap();
    // 2 remaining `cfs:` rows + `SCRATCH_KEY` itself.
    assert_eq!(chain.scratch_rows(), 3);
    assert!(tree.contains_key(SCRATCH_KEY).unwrap());
    assert!(tree.contains_key(&last).unwrap());
    drop_scratch_step(tree.as_ref()).unwrap();
    assert_eq!(chain.scratch_rows(), 0);
    assert!(!tree.contains_key(SCRATCH_KEY).unwrap());
    assert!(tree.contains_key(b"cft:").unwrap());
}

#[test]
fn txindex_supplies_spent_scripts_when_undo_is_empty() {
    let mut chain = Chain::new();
    let mut funding = coinbase(1);
    let mut extra = funding.outputs[0].clone();
    extra.script_pubkey = vec![0x55];
    funding.outputs = vec![funding.outputs[0].clone(), extra].into();
    let first = out(&funding);
    let second = OutPoint { index: 1, ..first };
    let funding_block = chain.push(vec![funding]);
    let hash = chain.push(vec![coinbase(2), tx(first, 0x30, 2), tx(second, 0x31, 3)]);
    // Download below the undo window stores an empty log.
    chain
        .storage
        .blocks()
        .store_undo_log(&hash, &BlockUndoLog::new())
        .unwrap();
    assert!(index_connected(&chain.storage, &hash, 2).is_err());
    assert!(chain.body(2).is_none());

    chain
        .storage
        .transactions()
        .index_block(&chain.blocks[1].1, &funding_block, 1)
        .unwrap();
    catch_up(&chain.storage, Some(1)).unwrap();
    let (body, header) = lookup_or_build(&chain.storage, &hash).unwrap().unwrap();
    assert_eq!(body, chain.expected(2, &[vec![0x51, 0x11], vec![0x55]]));
    assert_eq!(chain.header(2), Some(header));
    // A lookup does not move the indexed tip.
    assert_eq!(indexed_height(&chain), Some(1));
    assert_eq!(catch_up(&chain.storage, None).unwrap(), CatchUp::Done);
    chain.assert_chained();
}

#[test]
fn lookup_chains_a_stored_body_of_a_pruned_block() {
    let chain = Chain::with_spend();
    store_body(&chain, 3, &[vec![0x51, 0x11]]);
    chain
        .storage
        .blocks()
        .remove_block_body(&chain.tip())
        .unwrap();
    assert!(lookup_or_build(&chain.storage, &chain.tip()).is_err());
    catch_up(&chain.storage, Some(2)).unwrap();
    let (body, header) = lookup_or_build(&chain.storage, &chain.tip())
        .unwrap()
        .unwrap();
    assert_eq!(header, chain_header(&body, &chain.header(2).unwrap()));
    chain.assert_chained();
}

#[test]
fn serving_allows_one_block_of_lag() {
    let mut chain = Chain::new();
    let first = chain.push(vec![coinbase(1)]);
    catch_up(&chain.storage, None).unwrap();
    let second = chain.push(vec![coinbase(2)]);
    assert!(servable(&chain.storage, &first).unwrap());
    assert!(!servable(&chain.storage, &second).unwrap());
    assert!(!servable(&chain.storage, &[5; 32]).unwrap());
    chain.push(vec![coinbase(3)]);
    assert!(!servable(&chain.storage, &first).unwrap());
}

#[test]
fn indexed_tip_recovers_when_branch_headers_are_gone() {
    let chain = Chain::with_spend();
    catch_up(&chain.storage, None).unwrap();
    let lost = IndexTip {
        height: 7,
        hash: [8; 32],
    };
    tree_of(&chain).insert(TIP_KEY, &lost.encode()).unwrap();
    assert_eq!(catch_up(&chain.storage, None).unwrap(), CatchUp::Done);
    assert_eq!(
        indexed_tip(&chain.storage).unwrap(),
        Some(IndexTip {
            height: 3,
            hash: chain.tip()
        })
    );

    let empty = Chain::new();
    let tree = tree_of(&empty);
    ensure_versioned(tree.as_ref()).unwrap();
    tree.insert(TIP_KEY, &lost.encode()).unwrap();
    assert_eq!(catch_up(&empty.storage, None).unwrap(), CatchUp::Done);
    empty.assert_chained();
}

#[test]
fn append_anchors_at_genesis_and_defers_to_a_backfill() {
    let chain = Chain::with_spend();
    assert!(append(&chain.storage, &[]).unwrap());
    let batch: Vec<_> = (0..=1).map(|height| pending(&chain, height)).collect();
    assert!(append(&chain.storage, &batch).unwrap());
    assert_eq!(indexed_height(&chain), Some(1));
    // Replaying indexed blocks is complete and leaves the tip alone.
    assert!(append(&chain.storage, &batch[..1]).unwrap());
    assert_eq!(indexed_height(&chain), Some(1));

    tree_of(&chain).insert(SCRATCH_KEY, SCRATCH_EMPTY).unwrap();
    assert!(!append(&chain.storage, &[pending(&chain, 2)]).unwrap());
    assert!(chain.body(2).is_some() && chain.header(2).is_none());
    assert_eq!(indexed_height(&chain), Some(1));
    assert_eq!(catch_up(&chain.storage, None).unwrap(), CatchUp::Done);
    chain.assert_chained();
}

#[test]
fn concurrent_writers_keep_one_header_chain() {
    let mut chain = Chain::with_spend();
    for tag in 4..60 {
        chain.push(vec![coinbase(tag)]);
    }
    let batch: Vec<_> = (1..chain.blocks.len())
        .map(|height| pending(&chain, height))
        .collect();
    std::thread::scope(|scope| {
        scope.spawn(|| catch_up(&chain.storage, None).unwrap());
        scope.spawn(|| {
            for entry in &batch {
                append(&chain.storage, std::slice::from_ref(entry)).unwrap();
            }
        });
        scope.spawn(|| {
            for (hash, _) in &chain.blocks {
                let _ = lookup_or_build(&chain.storage, hash);
            }
        });
    });
    assert_eq!(catch_up(&chain.storage, None).unwrap(), CatchUp::Done);
    assert_eq!(indexed_height(&chain), Some(59));
    chain.assert_chained();
}

#[test]
fn dropping_the_writer_stores_more_than_one_batch() {
    let chain = Chain::new();
    let writer = IbdFilterWriter::spawn(Arc::clone(&chain.storage));
    let filter = pending(&chain, 0).filter;
    let hash_at = |i: usize| {
        let mut hash = [1u8; 32];
        hash[..8].copy_from_slice(&(i as u64).to_be_bytes());
        hash
    };
    let mut prev = chain.tip();
    let total = IBD_BATCH + 10;
    for i in 1..=total {
        writer.submit(PendingFilter {
            height: i as u64,
            hash: hash_at(i),
            prev,
            filter: filter.clone(),
        });
        prev = hash_at(i);
    }
    drop(writer);
    assert_eq!(
        indexed_tip(&chain.storage).unwrap(),
        Some(IndexTip {
            height: total as u64,
            hash: prev
        })
    );
    assert!(
        !WRITERS
            .lock()
            .unwrap()
            .contains_key(&job_id(&chain.storage))
    );
}

#[test]
fn closing_a_writer_releases_waiters() {
    let chain = Chain::new();
    let progress = Arc::new(WriterProgress::default());
    progress.queued.store(5, Ordering::Release);
    let id = job_id(&chain.storage);
    WRITERS.lock().unwrap().insert(id, Arc::clone(&progress));
    let guard = CloseOnDrop(Arc::clone(&progress));
    let storage = Arc::clone(&chain.storage);
    let waiter = std::thread::spawn(move || wait_for_ibd_filters(&storage, 5));
    wait_until(|| progress.state().wanted == 5);
    drop(guard);
    waiter.join().unwrap();
    WRITERS.lock().unwrap().remove(&id);
}

#[test]
#[serial_test::serial(ibd)]
fn background_backfill_retries_after_download() {
    let chain = Chain::with_spend();
    let (second, body) = chain.blocks[2].clone();
    chain.storage.blocks().remove_block_body(&second).unwrap();
    start_background(&chain.storage, true);

    wait_until(|| {
        jobs()
            .get(&job_id(&chain.storage))
            .is_some_and(|job| job.blocked)
    });
    assert_eq!(indexed_height(&chain), Some(1));

    // A blocked job ignores ordinary kicks.
    chain.storage.blocks().store_block(&body).unwrap();
    kick(&chain.storage, false);
    assert!(job_idle(&chain));
    assert_eq!(indexed_height(&chain), Some(1));

    // The end of a download retries it.
    drop(IbdFilterWriter::spawn(Arc::clone(&chain.storage)));
    wait_until(|| indexed_height(&chain) == Some(3) && job_idle(&chain));
    chain.assert_chained();
    assert_eq!(chain.scratch_rows(), 0);
    stop_background(&chain.storage);
}

#[test]
fn catch_up_waits_while_a_download_runs() {
    let chain = Chain::with_spend();
    let weak = Arc::downgrade(&chain.storage);
    let stop = AtomicBool::new(false);

    let polls = std::cell::Cell::new(0);
    let outcome = run_job(&weak, &stop, false, None, || {
        polls.set(polls.get() + 1);
        if polls.get() <= 2 {
            assert_eq!(indexed_height(&chain), None);
            return true;
        }
        false
    });
    assert_eq!(outcome.unwrap(), CatchUp::Done);
    assert_eq!(indexed_height(&chain), Some(3));
    chain.assert_chained();

    // Stopping during a download ends the wait.
    let outcome = run_job(&weak, &stop, false, None, || {
        stop.store(true, Ordering::Release);
        true
    });
    assert_eq!(outcome.unwrap(), CatchUp::Stopped);

    let dropped = std::sync::Weak::new();
    let outcome = run_job(&dropped, &AtomicBool::new(false), false, None, || false);
    assert_eq!(outcome.unwrap(), CatchUp::Stopped);
}

#[test]
#[serial_test::serial(ibd)]
fn backfill_stops_at_durable_ibd_resume_point() {
    let mut chain = Chain::new();
    let first = chain.push(vec![coinbase(1)]);
    chain.push(vec![coinbase(2)]);
    let spent = out(&chain.blocks[1].1.transactions[0]);
    chain.push(vec![coinbase(3), tx(spent, 0x30, 3)]);
    chain.push(vec![coinbase(4)]);
    let _ = first;

    // Chain tip is 4, but durable IBD resume height is 2 (crash mid-IBD).
    chain
        .storage
        .chain()
        .force_set_ibd_utxo_watermark(2)
        .unwrap();
    chain
        .storage
        .chain()
        .force_set_engine_export_height(2)
        .unwrap();

    assert_eq!(catch_up(&chain.storage, None).unwrap(), CatchUp::Done);
    assert_eq!(indexed_height(&chain), Some(2));
    assert_eq!(chain.scratch_rows(), 0);
    assert!(!ready_to_serve(&chain.storage).unwrap());

    // Once IBD advances durable resume to the tip, catch-up completes.
    chain
        .storage
        .chain()
        .force_set_ibd_utxo_watermark(4)
        .unwrap();
    chain
        .storage
        .chain()
        .force_set_engine_export_height(4)
        .unwrap();
    assert_eq!(catch_up(&chain.storage, None).unwrap(), CatchUp::Done);
    assert_eq!(indexed_height(&chain), Some(4));
    assert_eq!(chain.scratch_rows(), 0);
    assert!(ready_to_serve(&chain.storage).unwrap());
    chain.assert_chained();
}

#[test]
#[serial_test::serial(ibd)]
fn background_ceiling_defers_backfill_until_download_ends() {
    let mut chain = Chain::new();
    chain.push(vec![coinbase(1)]);
    chain.push(vec![coinbase(2)]);
    let spent = out(&chain.blocks[1].1.transactions[0]);
    chain.push(vec![coinbase(3), tx(spent, 0x30, 3)]);
    chain.push(vec![coinbase(4)]);

    start_background_with_ceiling(&chain.storage, true, Some(2));
    wait_until(|| indexed_height(&chain) == Some(2) && job_idle(&chain));
    assert_eq!(chain.scratch_rows(), 0);
    assert!(!jobs().get(&job_id(&chain.storage)).unwrap().blocked);

    // Download finishing clears the ceiling and backfills the rest.
    drop(IbdFilterWriter::spawn(Arc::clone(&chain.storage)));
    wait_until(|| indexed_height(&chain) == Some(4) && job_idle(&chain));
    assert_eq!(chain.scratch_rows(), 0);
    chain.assert_chained();
    stop_background(&chain.storage);
}

#[test]
fn in_progress_scratch_stops_when_download_supplies_missing_filters() {
    let mut chain = Chain::new();
    chain.push(vec![coinbase(1)]);
    chain.push(vec![coinbase(2)]);
    chain.push(vec![coinbase(3)]);
    let spent = out(&chain.blocks[1].1.transactions[0]);
    chain.push(vec![coinbase(4), tx(spent, 0x30, 4)]);

    // Start a backfill, advancing only to SCRATCH_EMPTY (cursor not yet at tip=3).
    let mut pass = Pass::default();
    assert!(matches!(
        catch_up_step(&chain.storage, None, &mut pass).unwrap(),
        Step::More
    ));
    assert_eq!(indexed_height(&chain), Some(3));
    let tree = tree_of(&chain);
    assert_eq!(tree.get(SCRATCH_KEY).unwrap(), Some(SCRATCH_EMPTY.to_vec()));
    // Put one scratch row at height 0 (cursor = 0) so we can verify replay stops before 1..=3.
    let zero_tip = IndexTip {
        height: 0,
        hash: chain.blocks[0].0,
    };
    tree.insert(SCRATCH_KEY, &zero_tip.encode()).unwrap();
    tree.insert(&scratch_key(&spent), &[1, 0x51, 0x11]).unwrap();
    // 1 `cfs:` row + `SCRATCH_KEY`.
    assert_eq!(chain.scratch_rows(), 2);

    // Download supplies the missing filter body for height 4 while SCRATCH_KEY is set.
    let entry = PendingFilter {
        height: 4,
        hash: chain.blocks[4].0,
        prev: chain.blocks[3].0,
        filter: build_block_filter(
            &chain.blocks[4].0,
            &chain.blocks[4].1.transactions,
            &[vec![0x51, 0x11]],
        )
        .unwrap(),
    };
    // Because SCRATCH_KEY exists, append stores the body without advancing TIP_KEY.
    assert!(!append(&chain.storage, &[entry]).unwrap());
    assert_eq!(indexed_height(&chain), Some(3));

    // Remove block bodies 1..=3 so any attempt to replay them into scratch would fail or record no_scratch.
    for height in 1..=3 {
        chain
            .storage
            .blocks()
            .remove_block_body(&chain.blocks[height].0)
            .unwrap();
    }

    // Catch-up chains height 4 from the stored body and drops scratch without replaying 1..=3.
    loop {
        if let Step::End(outcome) = catch_up_step(&chain.storage, None, &mut pass).unwrap() {
            assert_eq!(outcome, CatchUp::Done);
            break;
        }
    }
    assert!(pass.no_scratch.is_none());
    assert_eq!(indexed_height(&chain), Some(4));
    assert_eq!(chain.scratch_rows(), 0);
    assert!(!tree.contains_key(SCRATCH_KEY).unwrap());
    chain.assert_chained();
}

#[test]
fn backfill_checks_disk_space_before_and_during_scratch() {
    let chain = Chain::with_spend();
    // 1,100,000 UTXOs * 256 B/UTXO ≈ 268 MiB estimated scratch size (> 256 MiB emergency threshold).
    chain
        .storage
        .chain()
        .force_set_engine_export_utxo_count(1_100_000)
        .unwrap();

    // Not enough free space to start scratch: indexes 0..=2 and refuses scratch.
    let mut pass = Pass {
        available_disk_bytes: Some(1024),
        ..Pass::default()
    };
    let err = catch_up_step(&chain.storage, None, &mut pass).unwrap_err();
    assert!(err.to_string().contains("insufficient disk space"), "{err}");
    assert_eq!(indexed_height(&chain), Some(2));
    assert!(!tree_of(&chain).contains_key(SCRATCH_KEY).unwrap());

    // With enough space, scratch starts.
    pass.available_disk_bytes = Some(512 * 1024 * 1024);
    assert!(matches!(
        catch_up_step(&chain.storage, None, &mut pass).unwrap(),
        Step::More
    ));
    assert!(tree_of(&chain).contains_key(SCRATCH_KEY).unwrap());

    // If free space drops below the emergency floor mid-backfill, scratch aborts and queues drop.
    pass.available_disk_bytes = Some(1024);
    let err = catch_up_step(&chain.storage, None, &mut pass).unwrap_err();
    assert!(err.to_string().contains("insufficient disk space"), "{err}");
    assert_eq!(
        tree_of(&chain).get(SCRATCH_KEY).unwrap(),
        Some(vec![SCRATCH_DROP])
    );
}

#[test]
fn public_helpers_use_the_same_index() {
    use crate::network::bip157_handler::{persist_connected_basic_filter, persist_filters_through};
    let chain = Chain::with_spend();
    persist_filters_through(&chain.storage, 2).unwrap();
    assert_eq!(indexed_height(&chain), Some(2));
    persist_connected_basic_filter(&chain.storage, &chain.tip(), 3).unwrap();
    assert_eq!(indexed_height(&chain), Some(3));
    assert_eq!(
        chain.body(3).unwrap(),
        chain.expected(3, &[vec![0x51, 0x11]])
    );
    chain.assert_chained();

    let pruned = Chain::with_spend();
    pruned
        .storage
        .blocks()
        .remove_block_body(&pruned.blocks[2].0)
        .unwrap();
    let err = persist_filters_through(&pruned.storage, 3).unwrap_err();
    assert!(err.to_string().contains("height 2"), "{err}");
}

#[tokio::test]
async fn rpc_reports_index_progress_and_serves_filters() {
    use crate::storage::hashing::hash_to_rpc_hex;
    let chain = Chain::with_spend();
    let rpc = crate::rpc::blockchain::BlockchainRpc::with_dependencies(Arc::clone(&chain.storage));
    let synced = || async {
        rpc.get_index_info(&serde_json::json!([])).await.unwrap()["basic block filter index"]
            ["synced"]
            .as_bool()
            .unwrap()
    };
    let params = serde_json::json!([hash_to_rpc_hex(&chain.tip())]);

    for (hash, _) in &chain.blocks {
        chain
            .storage
            .blocks()
            .store_filter_header(hash, &[9; 32])
            .unwrap();
    }
    assert!(!synced().await, "legacy headers are not trusted");
    catch_up(&chain.storage, Some(2)).unwrap();
    assert!(!synced().await);
    assert!(rpc.get_block_filter(&params).await.is_err());

    let spent = out(&chain.blocks[1].1.transactions[0]);
    chain
        .storage
        .blocks()
        .store_undo_log(&chain.tip(), &undo_for(spent, vec![0x51, 0x11]))
        .unwrap();
    let reply = rpc.get_block_filter(&params).await.unwrap();
    assert_eq!(reply["filter"], hex::encode(chain.body(3).unwrap()));
    assert_eq!(reply["header"], hex::encode(chain.header(3).unwrap()));
    assert!(synced().await, "headers built on demand complete the index");
    catch_up(&chain.storage, None).unwrap();
    assert!(synced().await);
    assert_eq!(rpc.get_block_filter(&params).await.unwrap(), reply);
    let unknown = serde_json::json!([hash_to_rpc_hex(&[5; 32])]);
    assert!(rpc.get_block_filter(&unknown).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn peers_get_filters_only_from_a_complete_index() {
    use crate::network::NetworkManager;
    use crate::network::protocol::{
        GetCfcheckptMessage, GetCfheadersMessage, GetCfiltersMessage, ProtocolMessage,
        ProtocolParser,
    };
    use crate::network::transport::{TransportAddr, TransportPreference};
    let chain = Chain::with_spend();
    let config = crate::config::NodeConfig {
        serve_compact_filters: true,
        ..Default::default()
    };
    let protocol =
        blvm_protocol::BitcoinProtocolEngine::new(blvm_protocol::ProtocolVersion::Testnet3)
            .unwrap();
    let manager = NetworkManager::with_config(
        "127.0.0.1:0".parse().unwrap(),
        8,
        TransportPreference::TCP_ONLY,
        Some(&config),
    )
    .with_dependencies(
        Arc::new(protocol),
        Arc::clone(&chain.storage),
        Arc::new(crate::node::mempool::MempoolManager::new()),
    );
    let peer: std::net::SocketAddr = "127.0.0.1:18481".parse().unwrap();
    let (conn, mut replies) = crate::network::peer::Peer::pair_for_testing(peer);
    manager
        .peer_manager_mutex()
        .lock()
        .await
        .add_peer(TransportAddr::Tcp(peer), conn)
        .unwrap();

    let stop_hash = chain.blocks[1].0;
    let ask = |filter_type: u8| {
        let wire = |m: ProtocolMessage| ProtocolParser::serialize_message(&m).unwrap();
        let filters = wire(ProtocolMessage::GetCfilters(GetCfiltersMessage {
            filter_type,
            start_height: 1,
            stop_hash,
        }));
        let headers = wire(ProtocolMessage::GetCfheaders(GetCfheadersMessage {
            filter_type,
            start_height: 1,
            stop_hash,
        }));
        let checkpoints = wire(ProtocolMessage::GetCfcheckpt(GetCfcheckptMessage {
            filter_type,
            stop_hash,
        }));
        let manager = &manager;
        async move {
            [
                manager.handle_getcfilters_request(filters, peer).await,
                manager.handle_getcfheaders_request(headers, peer).await,
                manager.handle_getcfcheckpt_request(checkpoints, peer).await,
            ]
        }
    };

    // The requested block is indexed, but the index is two blocks behind:
    // neither advertised nor served.
    catch_up(&chain.storage, Some(1)).unwrap();
    assert_eq!(
        manager.advertised_services() & blvm_protocol::bip157::NODE_COMPACT_FILTERS,
        0
    );
    assert!(ask(0).await.iter().all(Result::is_ok));
    assert!(replies.try_recv().is_err());
    // Other filter types keep their earlier error.
    assert!(ask(1).await.iter().all(Result::is_err));

    catch_up(&chain.storage, None).unwrap();
    assert_ne!(
        manager.advertised_services() & blvm_protocol::bip157::NODE_COMPACT_FILTERS,
        0
    );
    for result in ask(0).await {
        result.unwrap();
    }
    let mut next = || ProtocolParser::parse_message(&replies.try_recv().unwrap()).unwrap();
    assert!(matches!(next(), ProtocolMessage::Cfilter(_)));
    assert!(matches!(next(), ProtocolMessage::Cfheaders(_)));
    assert!(matches!(next(), ProtocolMessage::Cfcheckpt(_)));
}

#[test]
fn index_works_on_every_backend() {
    use crate::storage::database::DatabaseBackend;
    let backends = [
        #[cfg(feature = "heed3")]
        DatabaseBackend::Heed3,
        #[cfg(feature = "rocksdb")]
        DatabaseBackend::RocksDB,
        #[cfg(feature = "redb")]
        DatabaseBackend::Redb,
    ];
    for backend in backends {
        let dir = tempfile::TempDir::new().unwrap();
        let storage = Storage::with_backend(dir.path(), backend).unwrap();
        let mut chain = Chain::on(dir, storage).add_spend();
        let spent = out(&chain.blocks[3].1.transactions[1]);
        chain.push(vec![coinbase(4), tx(spent, 0x31, 4)]);
        for (hash, _) in &chain.blocks {
            chain
                .storage
                .blocks()
                .store_filter_header(hash, &[9; 32])
                .unwrap();
        }
        assert_eq!(catch_up(&chain.storage, Some(3)).unwrap(), CatchUp::Done);
        assert_eq!(
            chain.body(3).unwrap(),
            chain.expected(3, &[vec![0x51, 0x11]])
        );
        assert_eq!(chain.scratch_rows(), 0);
        assert_eq!(catch_up(&chain.storage, None).unwrap(), CatchUp::Done);
        assert_eq!(
            chain.body(4).unwrap(),
            chain.expected(4, &[vec![0x51, 0x30]])
        );
        chain.assert_chained();
        assert_eq!(chain.scratch_rows(), 0);

        let tree = tree_of(&chain);
        for i in 0..5u8 {
            tree.insert(&[b'z', b':', i], &[i]).unwrap();
        }
        let limited = tree.range_keys_limit(b"z:", b"z:\xff", 3).unwrap();
        assert_eq!(
            limited,
            vec![b"z:\x00".to_vec(), b"z:\x01".to_vec(), b"z:\x02".to_vec()]
        );
    }
}

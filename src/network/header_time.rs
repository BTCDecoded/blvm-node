//! Header clock checks shared by every path that writes the height index.

use blvm_protocol::BlockHeader;

/// One header already accepted in this message and not yet stored.
#[derive(Clone, Copy)]
pub(crate) struct PendingHeaderTime {
    pub hash: [u8; 32],
    pub prev: [u8; 32],
    pub timestamp: u64,
}

/// Shared clock gate used by unsolicited, probe, and IBD header ingest.
pub(crate) fn header_clock_allows(
    timestamp: u64,
    parent_hash: [u8; 32],
    pending: &[PendingHeaderTime],
    load: &dyn Fn(&[u8; 32]) -> Option<BlockHeader>,
    now: u64,
) -> bool {
    header_time_ok(
        timestamp,
        median_time_past_before_parent(parent_hash, pending, load),
        now,
    )
}

/// H04 and H05: timestamp is after the parent median and not more than two hours ahead.
pub(crate) fn header_time_ok(timestamp: u64, median_time_past: u64, now: u64) -> bool {
    timestamp > median_time_past
        && timestamp <= now.saturating_add(blvm_consensus::constants::MAX_FUTURE_BLOCK_TIME)
}

/// Median timestamp of the eleven headers ending at `parent_hash`.
///
/// Pending headers from this message win over a stored row. A missing ancestor
/// shortens the window the same way a short stored prefix does.
pub(crate) fn median_time_past_before_parent(
    parent_hash: [u8; 32],
    pending: &[PendingHeaderTime],
    load: &dyn Fn(&[u8; 32]) -> Option<BlockHeader>,
) -> u64 {
    let mut hash = parent_hash;
    let mut stamps = Vec::with_capacity(11);
    for _ in 0..11 {
        if hash == [0u8; 32] {
            break;
        }
        if let Some(pending_header) = pending.iter().rev().find(|item| item.hash == hash) {
            stamps.push(pending_header.timestamp);
            hash = pending_header.prev;
            continue;
        }
        let Some(header) = load(&hash) else {
            break;
        };
        stamps.push(header.timestamp);
        hash = header.prev_block_hash;
    }
    median_u64(&stamps)
}

fn median_u64(stamps: &[u64]) -> u64 {
    if stamps.is_empty() {
        return 0;
    }
    let mut sorted = stamps.to_vec();
    sorted.sort_unstable();
    sorted[sorted.len() / 2]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(prev: [u8; 32], timestamp: u64) -> BlockHeader {
        BlockHeader {
            version: 1,
            prev_block_hash: prev,
            merkle_root: [1u8; 32],
            timestamp,
            bits: 0x207fffff,
            nonce: 0,
        }
    }

    #[test]
    fn future_and_mtp_headers_are_rejected() {
        let now = 1_700_000_000;
        assert!(!header_time_ok(now + 7201, 0, now));
        assert!(!header_time_ok(100, 100, now));
        assert!(header_time_ok(now + 7200, now, now));
        assert!(header_time_ok(101, 100, now));
    }

    #[test]
    fn pending_parent_timestamps_feed_the_median() {
        let genesis = [1u8; 32];
        let parent = [2u8; 32];
        let pending = [PendingHeaderTime {
            hash: parent,
            prev: genesis,
            timestamp: 50,
        }];
        let load = |hash: &[u8; 32]| {
            if *hash == genesis {
                Some(header([0u8; 32], 10))
            } else {
                None
            }
        };
        assert_eq!(median_time_past_before_parent(parent, &pending, &load), 50);
    }

    #[test]
    fn ibd_and_peer_paths_share_the_clock_gate() {
        let parent = [2u8; 32];
        let load = |hash: &[u8; 32]| {
            if *hash == parent {
                Some(header([1u8; 32], 1_700_000_000))
            } else {
                None
            }
        };
        let now = 1_700_000_100;
        assert!(!header_clock_allows(now + 7201, parent, &[], &load, now));
        assert!(!header_clock_allows(1_700_000_000, parent, &[], &load, now));
        assert!(header_clock_allows(1_700_000_001, parent, &[], &load, now));
    }
}

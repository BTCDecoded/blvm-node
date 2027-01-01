//! Header clock checks shared by every path that writes the height index.

use blvm_protocol::BlockHeader;

/// Headers in a median time past.
const MEDIAN_TIME_HEADERS: usize = 11;

/// One header already accepted and not yet stored.
#[derive(Clone, Copy)]
pub(crate) struct PendingHeaderTime {
    pub hash: [u8; 32],
    pub prev: [u8; 32],
    pub timestamp: u64,
}

/// Drops everything except the headers a median ending at `tip` needs.
///
/// Header presync stores nothing, so the next batch needs the end of this one.
pub(crate) fn keep_median_ancestors(pending: &mut Vec<PendingHeaderTime>, tip: &[u8; 32]) {
    let end = pending
        .iter()
        .rposition(|item| item.hash == *tip)
        .map_or(0, |index| index + 1);
    pending.truncate(end);
    pending.drain(..end.saturating_sub(MEDIAN_TIME_HEADERS));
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
    let mut stamps = Vec::with_capacity(MEDIAN_TIME_HEADERS);
    for _ in 0..MEDIAN_TIME_HEADERS {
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

    /// Mainnet 161,990 to 162,003. Header 162,002 is later than 162,003, so a median of only the
    /// two headers before it in its presync batch rejects 162,003.
    #[test]
    fn a_presync_batch_is_checked_against_the_batch_before_it() {
        const FIRST_HEIGHT: usize = 161_990;
        const BATCH_START: usize = 162_001;
        const TIMESTAMPS: [u64; 14] = [
            1326455296, 1326455379, 1326456051, 1326456280, 1326460299, 1326459974, 1326460193,
            1326460621, 1326460749, 1326461264, 1326461262, 1326461462, 1326465959, 1326462241,
        ];
        let hash_at = |height: usize| [(height - FIRST_HEIGHT + 1) as u8; 32];
        let pending_at = |height: usize| PendingHeaderTime {
            hash: hash_at(height),
            prev: hash_at(height - 1),
            timestamp: TIMESTAMPS[height - FIRST_HEIGHT],
        };
        let nothing_stored = |_: &[u8; 32]| None;
        let accepts = |height: usize, pending: &[PendingHeaderTime]| {
            header_clock_allows(
                TIMESTAMPS[height - FIRST_HEIGHT],
                hash_at(height - 1),
                pending,
                &nothing_stored,
                1_700_000_000,
            )
        };

        let batch_only: Vec<_> = (BATCH_START..=162_002).map(pending_at).collect();
        assert!(!accepts(162_003, &batch_only));

        let mut pending: Vec<_> = (FIRST_HEIGHT + 1..BATCH_START).map(pending_at).collect();
        let last_good = hash_at(BATCH_START - 1);
        // A rejected batch must not push out the headers the next peer's batch needs.
        for forged in 100..150u8 {
            pending.push(PendingHeaderTime {
                hash: [forged; 32],
                prev: last_good,
                timestamp: 1_600_000_000,
            });
        }
        keep_median_ancestors(&mut pending, &last_good);
        assert_eq!(pending.len(), 10);
        for height in BATCH_START..=162_003 {
            assert!(accepts(height, &pending), "height {height}");
            pending.push(pending_at(height));
        }

        keep_median_ancestors(&mut pending, &hash_at(162_003));
        assert_eq!(pending.len(), MEDIAN_TIME_HEADERS);
        keep_median_ancestors(&mut pending, &[0xee; 32]);
        assert!(pending.is_empty(), "a stored tip needs no pending headers");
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

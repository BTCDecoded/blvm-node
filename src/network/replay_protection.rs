//! Replay protection for custom protocol messages
//!
//! Provides message ID deduplication, timestamp validation, and request ID tracking
//! to prevent replay attacks on custom protocol messages.

use crate::utils::current_timestamp;
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::{Instant, interval};
use tracing::{debug, warn};

/// Replay protection errors
#[derive(Debug, thiserror::Error)]
pub enum ReplayError {
    #[error("Duplicate message ID: {0}")]
    DuplicateMessageId(String),
    #[error("Timestamp too old: {0} seconds old (max: {1} seconds)")]
    TimestampTooOld(i64, u64),
    #[error("Timestamp too far in future: {0} seconds ahead (max: {1} seconds)")]
    TimestampTooFuture(i64, u64),
    #[error("Duplicate request ID: {0}")]
    DuplicateRequestId(u64),
    #[error("request id table is full")]
    RequestIdTableFull,
    #[error("message id table is full")]
    MessageIdTableFull,
}

/// Bound on request ids remembered inside the expiration window.
const MAX_TRACKED_REQUEST_IDS: usize = 100_000;
/// Bound on message ids remembered inside the expiration window.
const MAX_TRACKED_MESSAGE_IDS: usize = 100_000;

/// Replay protection manager
///
/// Tracks seen message IDs and request IDs to prevent replay attacks.
/// Automatically cleans up old entries to prevent memory exhaustion.
pub struct ReplayProtection {
    /// Tracked message IDs (message_id -> first_seen_timestamp)
    message_ids: Arc<Mutex<HashMap<String, u64>>>,
    /// Tracked request IDs (request_id -> first_seen_timestamp)
    request_ids: Arc<Mutex<HashMap<u64, u64>>>,
    /// Cleanup interval (default: 5 minutes)
    cleanup_interval: Duration,
    /// Message ID expiration (default: 1 hour)
    message_id_expiration: Duration,
    /// Request ID expiration (default: 5 minutes)
    request_id_expiration: Duration,
    /// Future timestamp tolerance (default: 5 minutes)
    future_tolerance: u64,
}

impl ReplayProtection {
    /// Create a new replay protection manager with default settings
    pub fn new() -> Self {
        Self::with_config(
            Duration::from_secs(300),  // cleanup every 5 minutes
            Duration::from_secs(3600), // message IDs expire after 1 hour
            Duration::from_secs(300),  // request IDs expire after 5 minutes
            300,                       // 5 minute future tolerance
        )
    }

    /// Create a new replay protection manager with custom configuration
    pub fn with_config(
        cleanup_interval: Duration,
        message_id_expiration: Duration,
        request_id_expiration: Duration,
        future_tolerance: u64,
    ) -> Self {
        let protection = Self {
            message_ids: Arc::new(Mutex::new(HashMap::new())),
            request_ids: Arc::new(Mutex::new(HashMap::new())),
            cleanup_interval,
            message_id_expiration,
            request_id_expiration,
            future_tolerance,
        };

        // Start cleanup task
        protection.start_cleanup_task();

        protection
    }

    /// Check if a message ID has been seen before.
    ///
    /// Returns `Ok(())` if the message ID is new and `timestamp` is within the acceptable
    /// window (not too old, not too far in the future). Returns `Err` on duplicates or
    /// out-of-window timestamps.
    pub async fn check_message_id(&self, message_id: &str, timestamp: i64) -> Result<()> {
        // Validate timestamp before touching the dedup map.
        Self::validate_timestamp_with_tolerance(
            timestamp,
            self.message_id_expiration.as_secs(),
            self.future_tolerance,
        )
        .context("message timestamp out of window")?;

        let mut message_ids = self.message_ids.lock().await;

        // Check if we've seen this message ID before
        if message_ids.contains_key(message_id) {
            return Err(ReplayError::DuplicateMessageId(message_id.to_string()).into());
        }

        let now = current_timestamp();
        if message_ids.len() >= MAX_TRACKED_MESSAGE_IDS {
            let cutoff = now.saturating_sub(self.message_id_expiration.as_secs());
            message_ids.retain(|_, timestamp| *timestamp > cutoff);
        }
        if message_ids.len() >= MAX_TRACKED_MESSAGE_IDS {
            return Err(ReplayError::MessageIdTableFull.into());
        }
        message_ids.insert(message_id.to_string(), now);

        Ok(())
    }

    /// Check if a request ID has been seen before
    ///
    /// Returns Ok(()) if the request ID is new, or Err(ReplayError) if it's a duplicate.
    pub async fn check_request_id(&self, request_id: u64) -> Result<()> {
        let mut request_ids = self.request_ids.lock().await;

        // Check if we've seen this request ID before
        if let Some(_first_seen) = request_ids.get(&request_id) {
            return Err(ReplayError::DuplicateRequestId(request_id).into());
        }

        let now = current_timestamp();
        if request_ids.len() >= MAX_TRACKED_REQUEST_IDS {
            let cutoff = now.saturating_sub(self.request_id_expiration.as_secs());
            request_ids.retain(|_, timestamp| *timestamp > cutoff);
        }
        if request_ids.len() >= MAX_TRACKED_REQUEST_IDS {
            return Err(ReplayError::RequestIdTableFull.into());
        }
        request_ids.insert(request_id, now);

        Ok(())
    }

    /// Validate a timestamp
    ///
    /// Checks that the timestamp is:
    /// - Not too far in the future (within future_tolerance)
    /// - Not too old (within max_age_seconds)
    ///
    /// Returns Ok(()) if valid, or Err(ReplayError) if invalid.
    pub fn validate_timestamp(timestamp: i64, max_age_seconds: u64) -> Result<()> {
        let future_tolerance = 300; // 5 minutes default
        Self::validate_timestamp_with_tolerance(timestamp, max_age_seconds, future_tolerance)
    }

    /// Validate timestamp with custom future tolerance
    pub fn validate_timestamp_with_tolerance(
        timestamp: i64,
        max_age_seconds: u64,
        future_tolerance: u64,
    ) -> Result<()> {
        let now = current_timestamp() as i64;
        let limit = |seconds: u64| i64::try_from(seconds).unwrap_or(i64::MAX);

        // Check future tolerance
        if timestamp > now.saturating_add(limit(future_tolerance)) {
            return Err(ReplayError::TimestampTooFuture(
                timestamp.saturating_sub(now),
                future_tolerance,
            )
            .into());
        }

        // Check max age
        if timestamp < now.saturating_sub(limit(max_age_seconds)) {
            return Err(ReplayError::TimestampTooOld(
                now.saturating_sub(timestamp),
                max_age_seconds,
            )
            .into());
        }

        Ok(())
    }

    /// Start the cleanup task
    ///
    /// Removes old message IDs and request IDs periodically to prevent memory exhaustion.
    fn start_cleanup_task(&self) {
        let message_ids = Arc::clone(&self.message_ids);
        let request_ids = Arc::clone(&self.request_ids);
        let cleanup_interval = self.cleanup_interval;
        let message_id_expiration = self.message_id_expiration;
        let request_id_expiration = self.request_id_expiration;

        tokio::spawn(async move {
            let mut interval = interval(cleanup_interval);
            loop {
                interval.tick().await;

                let now = current_timestamp();
                let message_id_cutoff = now.saturating_sub(message_id_expiration.as_secs());
                let request_id_cutoff = now.saturating_sub(request_id_expiration.as_secs());

                // Cleanup message IDs
                let mut msg_ids = message_ids.lock().await;
                let before = msg_ids.len();
                msg_ids.retain(|_, &mut timestamp| timestamp > message_id_cutoff);
                let after = msg_ids.len();
                if before > after {
                    debug!(
                        "Replay protection cleanup: removed {} old message IDs ({} remaining)",
                        before - after,
                        after
                    );
                }
                drop(msg_ids);

                // Cleanup request IDs
                let mut req_ids = request_ids.lock().await;
                let before = req_ids.len();
                req_ids.retain(|_, &mut timestamp| timestamp > request_id_cutoff);
                let after = req_ids.len();
                if before > after {
                    debug!(
                        "Replay protection cleanup: removed {} old request IDs ({} remaining)",
                        before - after,
                        after
                    );
                }
            }
        });
    }

    /// Get statistics about tracked entries
    pub async fn stats(&self) -> (usize, usize) {
        let message_ids = self.message_ids.lock().await;
        let request_ids = self.request_ids.lock().await;
        (message_ids.len(), request_ids.len())
    }
}

impl Default for ReplayProtection {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn test_message_id_deduplication() {
        let protection = ReplayProtection::new();
        let message_id = "test-message-id-123";

        // First check should succeed
        assert!(
            protection
                .check_message_id(message_id, current_timestamp() as i64)
                .await
                .is_ok()
        );

        // Second check should fail (duplicate)
        assert!(
            protection
                .check_message_id(message_id, current_timestamp() as i64)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_request_id_deduplication() {
        let protection = ReplayProtection::new();
        let request_id = 12345u64;

        // First check should succeed
        assert!(protection.check_request_id(request_id).await.is_ok());

        // Second check should fail (duplicate)
        assert!(protection.check_request_id(request_id).await.is_err());
    }

    #[test]
    fn extreme_timestamps_and_limits_do_not_overflow() {
        assert!(ReplayProtection::validate_timestamp(i64::MIN, 86_400).is_err());
        assert!(ReplayProtection::validate_timestamp(i64::MAX, 86_400).is_err());
        assert!(ReplayProtection::validate_timestamp(0, u64::MAX).is_ok());
        assert!(ReplayProtection::validate_timestamp_with_tolerance(i64::MIN, 60, 60).is_err());
        assert!(
            ReplayProtection::validate_timestamp_with_tolerance(i64::MAX, 60, u64::MAX).is_ok()
        );
    }

    #[test]
    fn both_validators_classify_extreme_values_alike() {
        let check = |timestamp, max_age| {
            let plain = ReplayProtection::validate_timestamp(timestamp, max_age);
            let custom =
                ReplayProtection::validate_timestamp_with_tolerance(timestamp, max_age, 300);
            let kind = |r: Result<()>| match r {
                Ok(()) => "ok",
                Err(e) if e.to_string().contains("future") => "future",
                Err(_) => "old",
            };
            assert_eq!(kind(plain), kind(custom));
            kind(ReplayProtection::validate_timestamp(timestamp, max_age))
        };
        assert_eq!(check(i64::MIN, 0), "old");
        assert_eq!(check(i64::MIN + 1, 60), "old");
        assert_eq!(check(i64::MAX, u64::MAX), "future");
        for limit in [i64::MAX as u64, i64::MAX as u64 + 1, u64::MAX] {
            assert_eq!(check(0, limit), "ok");
        }
        let err = ReplayProtection::validate_timestamp_with_tolerance(i64::MIN, 60, 0)
            .unwrap_err()
            .to_string();
        assert!(err.contains(&i64::MAX.to_string()), "{err}");
        assert!(ReplayProtection::validate_timestamp_with_tolerance(i64::MAX, 60, 1 << 63).is_ok());
    }

    #[tokio::test]
    async fn an_extreme_timestamp_does_not_consume_a_message_id() {
        let protection = ReplayProtection::new();
        assert!(protection.check_message_id("id", i64::MIN).await.is_err());
        assert!(protection.check_message_id("id", i64::MAX).await.is_err());
        let now = current_timestamp() as i64;
        assert!(protection.check_message_id("id", now).await.is_ok());
    }

    #[test]
    fn test_timestamp_validation() {
        let now = current_timestamp() as i64;

        // Valid timestamp (current time)
        assert!(ReplayProtection::validate_timestamp(now, 3600).is_ok());

        // Valid timestamp (1 minute ago)
        assert!(ReplayProtection::validate_timestamp(now - 60, 3600).is_ok());

        // Invalid timestamp (too old)
        assert!(ReplayProtection::validate_timestamp(now - 4000, 3600).is_err());

        // Invalid timestamp (too far in future)
        assert!(ReplayProtection::validate_timestamp(now + 400, 3600).is_err());
    }

    #[tokio::test]
    async fn test_cleanup() {
        let protection = ReplayProtection::with_config(
            Duration::from_millis(100), // cleanup every 100ms
            Duration::from_millis(200), // message IDs expire after 200ms
            Duration::from_millis(200), // request IDs expire after 200ms
            300,
        );

        // Add some entries
        protection
            .check_message_id("msg1", current_timestamp() as i64)
            .await
            .unwrap();
        protection.check_request_id(1).await.unwrap();

        // Wait for cleanup
        tokio::time::sleep(Duration::from_millis(300)).await;

        // Check that entries are cleaned up
        let (msg_count, req_count) = protection.stats().await;
        assert_eq!(msg_count, 0);
        assert_eq!(req_count, 0);
    }

    #[tokio::test]
    async fn message_id_table_rejects_when_full() {
        let protection = ReplayProtection::new();
        let now = current_timestamp() as i64;
        for i in 0..MAX_TRACKED_MESSAGE_IDS {
            protection
                .check_message_id(&format!("id-{i}"), now)
                .await
                .unwrap();
        }
        let err = protection
            .check_message_id("overflow", now)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("message id table is full"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn future_tolerance_is_the_configured_window() {
        let now = current_timestamp() as i64;
        let tight = ReplayProtection::with_config(
            Duration::from_secs(300),
            Duration::from_secs(3600),
            Duration::from_secs(300),
            1,
        );
        assert!(
            tight
                .check_message_id("tight-future", now + 10)
                .await
                .is_err()
        );

        let defaulted = ReplayProtection::new();
        assert!(
            defaulted
                .check_message_id("default-future", now + 100)
                .await
                .is_ok()
        );
    }
}

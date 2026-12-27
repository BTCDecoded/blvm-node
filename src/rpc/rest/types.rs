//! REST API response types
//!
//! Standardized response format for all REST API endpoints

use crate::utils::current_timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

/// Standard REST API response wrapper
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiResponse<T> {
    /// Response data
    pub data: T,
    /// Metadata about the response
    pub meta: ResponseMeta,
    /// Related resource links
    #[serde(skip_serializing_if = "Option::is_none")]
    pub links: Option<HashMap<String, String>>,
}

/// Response metadata
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseMeta {
    /// Timestamp of the response
    pub timestamp: String,
    /// API version
    pub version: String,
    /// Request ID for tracing
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

/// Error response format
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiError {
    /// Error information
    pub error: ErrorDetails,
    /// Response metadata
    pub meta: ResponseMeta,
}

/// Error details
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorDetails {
    /// Machine-readable error code
    pub code: String,
    /// Human-readable error message
    pub message: String,
    /// Additional error context
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    /// Actionable suggestions for resolving the error
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggestions: Option<Vec<String>>,
}

impl ApiResponse<Value> {
    /// Create a successful response
    pub fn success(data: Value, request_id: Option<String>) -> Self {
        Self {
            data,
            meta: ResponseMeta {
                timestamp: current_timestamp().to_string(),
                version: "1.0".to_string(),
                request_id,
            },
            links: None,
        }
    }

    /// Create a response with links
    pub fn with_links(mut self, links: HashMap<String, String>) -> Self {
        self.links = Some(links);
        self
    }
}

impl ApiError {
    /// Create an error response
    pub fn new(
        code: impl Into<String>,
        message: impl Into<String>,
        details: Option<Value>,
        suggestions: Option<Vec<String>>,
        request_id: Option<String>,
    ) -> Self {
        Self {
            error: ErrorDetails {
                code: code.into(),
                message: message.into(),
                details,
                suggestions,
            },
            meta: ResponseMeta {
                timestamp: current_timestamp().to_string(),
                version: "1.0".to_string(),
                request_id,
            },
        }
    }
}

/// Build "Failed to {context}: {e}" for REST error messages. Use instead of ad hoc format!.
#[inline]
pub fn rest_error_failed(context: &str, e: impl std::fmt::Display) -> String {
    format!("Failed to {context}: {e}")
}

/// Build "Invalid {context}: {e}" for REST error messages. Use instead of ad hoc format!.
#[inline]
pub fn rest_error_invalid(context: &str, e: impl std::fmt::Display) -> String {
    format!("Invalid {context}: {e}")
}

// Helper functions for REST responses
use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};

/// Maximum request body size (1MB) - matches RPC server. Single source: server::DEFAULT_MAX_REQUEST_SIZE.
pub use crate::rpc::server::DEFAULT_MAX_REQUEST_SIZE as MAX_REQUEST_SIZE;

/// REST body read deadline, matching the HTTP header timeout.
pub const REST_BODY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Why a REST body could not be read.
#[derive(Debug, Clone)]
pub enum JsonBodyError {
    InvalidJson(String),
    TooLargeOrRead(String),
    Timeout,
}

impl JsonBodyError {
    pub fn status(&self) -> StatusCode {
        match self {
            Self::InvalidJson(_) => StatusCode::BAD_REQUEST,
            Self::TooLargeOrRead(_) | Self::Timeout => StatusCode::PAYLOAD_TOO_LARGE,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidJson(_) => "BAD_REQUEST",
            Self::TooLargeOrRead(_) | Self::Timeout => "PAYLOAD_TOO_LARGE",
        }
    }
}

impl std::fmt::Display for JsonBodyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidJson(e) => write!(f, "Invalid JSON body: {e}"),
            Self::TooLargeOrRead(e) => write!(f, "Request body too large or read error: {e}"),
            Self::Timeout => write!(f, "Request body timed out"),
        }
    }
}

/// Collect a size-limited body, failing if the read exceeds [`REST_BODY_TIMEOUT`].
pub async fn collect_limited_body(body: Incoming) -> Result<bytes::Bytes, JsonBodyError> {
    use http_body_util::BodyExt;
    use http_body_util::Limited;
    let limited = Limited::new(body, MAX_REQUEST_SIZE);
    match tokio::time::timeout(REST_BODY_TIMEOUT, limited.collect()).await {
        Ok(Ok(collected)) => Ok(collected.to_bytes()),
        Ok(Err(e)) => Err(JsonBodyError::TooLargeOrRead(e.to_string())),
        Err(_) => Err(JsonBodyError::Timeout),
    }
}

/// Read and parse JSON request body with size limit enforcement
pub async fn read_json_body(req: Request<Incoming>) -> Result<Option<Value>, JsonBodyError> {
    let (_, body) = req.into_parts();
    let body_bytes = collect_limited_body(body).await?;

    if body_bytes.is_empty() {
        Ok(None)
    } else {
        match serde_json::from_slice::<Value>(&body_bytes) {
            Ok(v) => Ok(Some(v)),
            Err(e) => Err(JsonBodyError::InvalidJson(e.to_string())),
        }
    }
}

/// Create success response
pub fn success_response(data: Value, request_id: String) -> Response<Full<Bytes>> {
    let response = ApiResponse::success(data, Some(request_id));
    let body = serde_json::to_string(&response).unwrap_or_else(|_| "{}".to_string());

    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .header("Content-Length", body.len())
        .body(Full::new(Bytes::from(body)))
        .unwrap()
}

/// Create error response
pub fn error_response(
    status: StatusCode,
    code: &str,
    message: &str,
    request_id: String,
) -> Response<Full<Bytes>> {
    let error = ApiError::new(code, message, None, None, Some(request_id));
    let body = serde_json::to_string(&error).unwrap_or_else(|_| "{}".to_string());

    Response::builder()
        .status(status)
        .header("Content-Type", "application/json")
        .header("Content-Length", body.len())
        .body(Full::new(Bytes::from(body)))
        .unwrap()
}

#[cfg(test)]
mod json_body_error_tests {
    use super::*;

    #[test]
    fn parse_errors_are_400_and_size_or_timeout_are_413() {
        let parse = JsonBodyError::InvalidJson("expected value".into());
        assert_eq!(parse.status(), StatusCode::BAD_REQUEST);
        assert_eq!(parse.code(), "BAD_REQUEST");

        let size = JsonBodyError::TooLargeOrRead("length limit exceeded".into());
        assert_eq!(size.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(size.code(), "PAYLOAD_TOO_LARGE");

        let timeout = JsonBodyError::Timeout;
        assert_eq!(timeout.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(timeout.code(), "PAYLOAD_TOO_LARGE");
    }
}

//! BIP157 Message Handler
//!
//! Handles incoming BIP157 filter requests and generates appropriate responses
//! using the BlockFilterService.

use crate::network::filter_service::BlockFilterService;
use crate::network::protocol::{
    CfcheckptMessage, CfheadersMessage, CfilterMessage, FilterHeaderData, GetCfcheckptMessage,
    GetCfheadersMessage, GetCfiltersMessage, ProtocolMessage,
};
use crate::storage::Storage;
use anyhow::{Result, anyhow};
use blvm_protocol::Hash;
use std::sync::Arc;

/// Handle GetCfilters request
pub fn handle_getcfilters(
    request: &GetCfiltersMessage,
    filter_service: &BlockFilterService,
    storage: Option<&Arc<Storage>>,
) -> Result<Vec<ProtocolMessage>> {
    // BIP157: Validate filter type
    if request.filter_type != 0 {
        return Err(anyhow!("Unsupported filter type: {}", request.filter_type));
    }

    let Some(storage) = storage else {
        return Ok(Vec::new());
    };

    let start_height = request.start_height;
    let Some(stop_height_u64) = storage.blocks().get_height_by_hash(&request.stop_hash)? else {
        return Ok(Vec::new());
    };
    let Ok(stop_height) = u32::try_from(stop_height_u64) else {
        return Ok(Vec::new());
    };
    if start_height > stop_height || stop_height - start_height >= 1000 {
        return Ok(Vec::new());
    }
    match storage
        .blocks()
        .get_hash_by_height(u64::from(stop_height))?
    {
        Some(active) if active == request.stop_hash => {}
        _ => return Ok(Vec::new()),
    }

    let mut responses = Vec::new();
    for height in start_height..=stop_height {
        let Some(block_hash) = storage.blocks().get_hash_by_height(u64::from(height))? else {
            return Ok(Vec::new());
        };
        let filter = if let Some(cached) = filter_service.get_filter(&block_hash) {
            let body_present = storage.blocks().has_block(&block_hash).unwrap_or(false);
            if !body_present
                && storage
                    .blocks()
                    .get_block(&block_hash)
                    .ok()
                    .flatten()
                    .is_none()
            {
                return Ok(Vec::new());
            }
            cached
        } else if let Ok(Some(outputs)) = storage.blocks().output_scripts_and_prev_hash(&block_hash)
        {
            #[cfg(feature = "production")]
            let spent = storage
                .blocks()
                .spent_script_spans(&block_hash)
                .unwrap_or_default();
            #[cfg(not(feature = "production"))]
            let spent = crate::storage::blockstore::ScriptSpans::default();
            let scripts =
                crate::storage::blockstore::output_and_spent_slices(&outputs.scripts, &spent);

            filter_service.generate_and_cache_filter_for_scripts(
                scripts,
                &[],
                block_hash,
                height,
            )?
        } else {
            return Ok(Vec::new());
        };

        responses.push(ProtocolMessage::Cfilter(CfilterMessage {
            filter_type: 0,
            block_hash,
            filter_data: filter.filter_data,
            num_elements: filter.num_elements,
        }));
    }

    Ok(responses)
}

/// Handle GetCfheaders request
pub fn handle_getcfheaders(
    request: &GetCfheadersMessage,
    filter_service: &BlockFilterService,
) -> Result<ProtocolMessage> {
    // BIP157: Validate filter type
    if request.filter_type != 0 {
        return Err(anyhow!("Unsupported filter type: {}", request.filter_type));
    }

    // Get filter headers in range
    let filter_headers =
        filter_service.get_filter_headers_range(request.start_height, request.stop_hash)?;

    // PreviousFilterHeader is the preceding filter header. Genesis is 32 zero bytes.
    let (prev_header_hash, prev_prev_header_hash) = if request.start_height == 0 {
        ([0u8; 32], [0u8; 32])
    } else {
        let prev_header = filter_service
            .get_prev_filter_header(request.start_height)
            .ok_or_else(|| anyhow!("Previous filter header missing"))?;
        (prev_header.header_hash(), prev_header.prev_header_hash)
    };

    let prev_header_data = FilterHeaderData {
        filter_hash: prev_header_hash,
        prev_header_hash: prev_prev_header_hash,
    };

    Ok(ProtocolMessage::Cfheaders(CfheadersMessage {
        filter_type: request.filter_type,
        stop_hash: request.stop_hash,
        prev_header: prev_header_data,
        filter_headers,
    }))
}

/// Handle GetCfcheckpt request
pub fn handle_getcfcheckpt(
    request: &GetCfcheckptMessage,
    filter_service: &BlockFilterService,
) -> Result<ProtocolMessage> {
    // BIP157: Validate filter type
    if request.filter_type != 0 {
        return Err(anyhow!("Unsupported filter type: {}", request.filter_type));
    }

    // Get filter checkpoints
    let filter_header_hashes = filter_service.get_filter_checkpoints(request.stop_hash)?;

    Ok(ProtocolMessage::Cfcheckpt(CfcheckptMessage {
        filter_type: request.filter_type,
        stop_hash: request.stop_hash,
        filter_header_hashes,
    }))
}

/// Generate Cfilter response for a single block
pub fn generate_cfilter_response(
    block_hash: Hash,
    filter_type: u8,
    filter_service: &BlockFilterService,
) -> Result<ProtocolMessage> {
    if filter_type != 0 {
        return Err(anyhow!("Unsupported filter type: {filter_type}"));
    }

    let filter = filter_service
        .get_filter(&block_hash)
        .ok_or_else(|| anyhow!("Filter not found for block hash"))?;

    Ok(ProtocolMessage::Cfilter(CfilterMessage {
        filter_type,
        block_hash,
        filter_data: filter.filter_data,
        num_elements: filter.num_elements,
    }))
}

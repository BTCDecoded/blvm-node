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

fn resolve_active_stop(storage: &Storage, stop_hash: &Hash) -> Result<Option<u32>> {
    let Some(stop_height_u64) = storage.blocks().get_height_by_hash(stop_hash)? else {
        return Ok(None);
    };
    let Ok(stop_height) = u32::try_from(stop_height_u64) else {
        return Ok(None);
    };
    match storage
        .blocks()
        .get_hash_by_height(u64::from(stop_height))?
    {
        Some(active) if active == *stop_hash => Ok(Some(stop_height)),
        _ => Ok(None),
    }
}

fn stored_basic_filter(
    storage: &Storage,
    hash: &Hash,
) -> Result<Option<blvm_protocol::bip158::CompactBlockFilter>> {
    let Some((num_elements, filter_data)) = storage.blocks().get_filter(hash)? else {
        return Ok(None);
    };
    Ok(Some(blvm_protocol::bip158::CompactBlockFilter {
        filter_data: std::sync::Arc::new(filter_data),
        num_elements,
    }))
}

/// Persist the basic filter and header for one connected block.
pub fn persist_connected_basic_filter(storage: &Storage, hash: &Hash, height: u64) -> Result<()> {
    let filter_service = BlockFilterService::new();
    let spent = crate::storage::basic_filter::spent_scripts_for_basic_filter(storage, hash)?;
    let Some(outputs) = storage.blocks().output_scripts_and_prev_hash(hash)? else {
        return Err(anyhow!("block body missing for filter"));
    };
    let spent_refs: Vec<&[u8]> = spent.iter().map(Vec::as_slice).collect();
    let filter = filter_service.generate_and_cache_filter_for_scripts(
        outputs.scripts.slices(),
        &spent_refs,
        *hash,
        u32::try_from(height).unwrap_or(u32::MAX),
    )?;
    let entry = crate::storage::basic_filter_index::PendingFilter {
        height,
        hash: *hash,
        prev: outputs.prev_hash,
        filter,
    };
    crate::storage::basic_filter_index::append(storage, std::slice::from_ref(&entry))?;
    Ok(())
}

/// Extend the stored filter index through `stop_height`.
pub fn persist_filters_through(storage: &Storage, stop_height: u32) -> Result<()> {
    use crate::storage::basic_filter_index::{CatchUp, catch_up};
    match catch_up(storage, Some(u64::from(stop_height)))? {
        CatchUp::MissingBody(height) => {
            Err(anyhow!("block body missing for filter at height {height}"))
        }
        CatchUp::Done | CatchUp::Stopped => Ok(()),
    }
}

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
    let Some(stop_height) = resolve_active_stop(storage, &request.stop_hash)? else {
        return Ok(Vec::new());
    };
    if start_height > stop_height || stop_height - start_height >= 1000 {
        return Ok(Vec::new());
    }

    let mut responses = Vec::new();
    for height in start_height..=stop_height {
        let Some(block_hash) = storage.blocks().get_hash_by_height(u64::from(height))? else {
            return Ok(Vec::new());
        };
        let filter = match stored_basic_filter(storage, &block_hash)? {
            Some(filter) => filter,
            None => return Ok(Vec::new()),
        };
        let _ = (filter_service, height);

        responses.push(ProtocolMessage::Cfilter(CfilterMessage {
            filter_type: 0,
            block_hash,
            filter_data: filter.filter_data,
            num_elements: filter.num_elements,
        }));
    }

    Ok(responses)
}

/// Handle GetCfheaders request using the in-memory filter service.
///
/// The published two-argument signature stays in place. Node request handling
/// uses [`handle_getcfheaders_for_chain`].
pub fn handle_getcfheaders(
    request: &GetCfheadersMessage,
    filter_service: &BlockFilterService,
) -> Result<ProtocolMessage> {
    if request.filter_type != 0 {
        return Err(anyhow!("Unsupported filter type: {}", request.filter_type));
    }

    let filter_headers =
        filter_service.get_filter_headers_range(request.start_height, request.stop_hash)?;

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

/// Handle GetCfheaders against the active chain in storage.
pub fn handle_getcfheaders_for_chain(
    request: &GetCfheadersMessage,
    filter_service: &BlockFilterService,
    storage: Option<&Arc<Storage>>,
) -> Result<Option<ProtocolMessage>> {
    // BIP157: Validate filter type
    if request.filter_type != 0 {
        return Err(anyhow!("Unsupported filter type: {}", request.filter_type));
    }

    let Some(storage) = storage else {
        return Ok(None);
    };
    let Some(stop_height) = resolve_active_stop(storage, &request.stop_hash)? else {
        return Ok(None);
    };
    if request.start_height > stop_height || stop_height - request.start_height >= 2000 {
        return Ok(None);
    }
    let _ = filter_service;
    let mut filter_headers = Vec::new();
    for height in request.start_height..=stop_height {
        let Some(hash) = storage.blocks().get_hash_by_height(u64::from(height))? else {
            return Ok(None);
        };
        let filter = match stored_basic_filter(storage, &hash)? {
            Some(filter) => filter,
            None => return Ok(None),
        };
        if storage.blocks().get_filter_header(&hash)?.is_none() {
            return Ok(None);
        }
        filter_headers.push(blvm_protocol::bip157::hash256(
            filter.filter_data.as_slice(),
        ));
    }

    let (prev_header_hash, prev_prev_header_hash) = if request.start_height == 0 {
        ([0u8; 32], [0u8; 32])
    } else {
        let prev_hash = storage
            .blocks()
            .get_hash_by_height(u64::from(request.start_height - 1))?
            .ok_or_else(|| anyhow!("Previous filter header missing"))?;
        let Some(header) = storage.blocks().get_filter_header(&prev_hash)? else {
            return Ok(None);
        };
        let prev_prev = if request.start_height == 1 {
            [0u8; 32]
        } else {
            let prev_prev_hash = storage
                .blocks()
                .get_hash_by_height(u64::from(request.start_height - 2))?
                .ok_or_else(|| anyhow!("Previous filter header missing"))?;
            let Some(header) = storage.blocks().get_filter_header(&prev_prev_hash)? else {
                return Ok(None);
            };
            header
        };
        (header, prev_prev)
    };

    let prev_header_data = FilterHeaderData {
        filter_hash: prev_header_hash,
        prev_header_hash: prev_prev_header_hash,
    };

    Ok(Some(ProtocolMessage::Cfheaders(CfheadersMessage {
        filter_type: request.filter_type,
        stop_hash: request.stop_hash,
        prev_header: prev_header_data,
        filter_headers,
    })))
}

/// Handle GetCfcheckpt request using the in-memory filter service.
///
/// The published two-argument signature stays in place. Node request handling
/// uses [`handle_getcfcheckpt_for_chain`].
pub fn handle_getcfcheckpt(
    request: &GetCfcheckptMessage,
    filter_service: &BlockFilterService,
) -> Result<ProtocolMessage> {
    if request.filter_type != 0 {
        return Err(anyhow!("Unsupported filter type: {}", request.filter_type));
    }

    let filter_header_hashes = filter_service.get_filter_checkpoints(request.stop_hash)?;

    Ok(ProtocolMessage::Cfcheckpt(CfcheckptMessage {
        filter_type: request.filter_type,
        stop_hash: request.stop_hash,
        filter_header_hashes,
    }))
}

/// Handle GetCfcheckpt against the active chain in storage.
pub fn handle_getcfcheckpt_for_chain(
    request: &GetCfcheckptMessage,
    filter_service: &BlockFilterService,
    storage: Option<&Arc<Storage>>,
) -> Result<Option<ProtocolMessage>> {
    // BIP157: Validate filter type
    if request.filter_type != 0 {
        return Err(anyhow!("Unsupported filter type: {}", request.filter_type));
    }

    let Some(storage) = storage else {
        return Ok(None);
    };
    let Some(stop_height) = resolve_active_stop(storage, &request.stop_hash)? else {
        return Ok(None);
    };
    let _ = filter_service;
    let mut filter_header_hashes = Vec::new();
    let checkpoint_interval = 1000u32;
    for height in (checkpoint_interval..=stop_height).step_by(checkpoint_interval as usize) {
        let Some(hash) = storage.blocks().get_hash_by_height(u64::from(height))? else {
            return Ok(None);
        };
        match storage.blocks().get_filter_header(&hash)? {
            Some(header) => filter_header_hashes.push(header),
            None => return Ok(None),
        }
    }

    Ok(Some(ProtocolMessage::Cfcheckpt(CfcheckptMessage {
        filter_type: request.filter_type,
        stop_hash: request.stop_hash,
        filter_header_hashes,
    })))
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

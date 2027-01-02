//! Protocol Extensions for Module Registry
//!
//! Extends Bitcoin P2P protocol with module registry messages:
//! - GetModule: Request module by name
//! - Module: Response with module data
//! - GetModuleByHash: Request module by hash (content-addressable)
//! - ModuleByHash: Response with module by hash
//! - ModuleInv: Announce available modules
//! - GetModuleList: Request list of available modules
//! - ModuleList: Response with module list
//!
//! Payment Integration:
//! - If module requires payment, returns PaymentRequest instead of module
//! - Verifies payment before serving module
//! - Supports both P2P and HTTP transports

use crate::module::registry::client::ModuleRegistry;
use crate::module::registry::manifest::ModuleManifest;
use crate::network::protocol::*;
use anyhow::Result;
use std::sync::Arc;

async fn payment_is_released(
    api: &dyn crate::module::traits::NodeAPI,
    payment_id: &str,
    module_name: &str,
    module_hash: &[u8],
    price_sats: Option<u64>,
) -> Result<bool> {
    let params = serde_json::to_vec(&serde_json::json!([payment_id]))?;
    let response = api
        .call_module(Some("blvm-payment"), "getpaymentstate", params)
        .await
        .map_err(|error| anyhow::anyhow!("paid GetModule requires blvm-payment: {error}"))?;
    let value: serde_json::Value = serde_json::from_slice(&response)
        .map_err(|error| anyhow::anyhow!("blvm-payment getpaymentstate: {error}"))?;
    let state = value
        .get("state")
        .and_then(|item| item.as_str())
        .unwrap_or("");
    payment_state_releases(&value, module_name, module_hash, price_sats)
}

fn payment_state_releases(
    value: &serde_json::Value,
    module_name: &str,
    module_hash: &[u8],
    price_sats: Option<u64>,
) -> Result<bool> {
    let state = value
        .get("state")
        .and_then(|item| item.as_str())
        .unwrap_or("");
    if state != "settled" && state != "in_mempool" {
        return Ok(false);
    }
    let bound_name = value
        .get("module_name")
        .and_then(|item| item.as_str())
        .ok_or_else(|| anyhow::anyhow!("paid GetModule payment is missing module_name"))?;
    let bound_hash = value
        .get("module_hash")
        .and_then(|item| item.as_str())
        .ok_or_else(|| anyhow::anyhow!("paid GetModule payment is missing module_hash"))?;
    let bound_amount = value
        .get("amount")
        .or_else(|| value.get("amount_sats"))
        .and_then(|item| item.as_u64())
        .ok_or_else(|| anyhow::anyhow!("paid GetModule payment is missing amount"))?;
    if bound_name != module_name {
        return Ok(false);
    }
    if bound_hash != hex::encode(module_hash) {
        return Ok(false);
    }
    if let Some(price) = price_sats
        && bound_amount != price
    {
        return Ok(false);
    }
    Ok(true)
}

/// Handle GetModule message
///
/// Responds with module data for the requested module name.
/// If module requires payment:
/// 1. Check if payment_id provided
/// 2. If not, return PaymentRequest (via error or special response)
/// 3. If yes, verify payment before serving module
///
/// For free modules:
/// 1. Look up module in registry
/// 2. Load manifest and binary from CAS
/// 3. Return Module response
pub async fn handle_get_module(
    message: GetModuleMessage,
    registry: Option<Arc<ModuleRegistry>>,
    node_api: Option<Arc<dyn crate::module::traits::NodeAPI>>,
    #[cfg(feature = "module-encryption")] encryption: Option<
        std::sync::Arc<crate::module::encryption::ModuleEncryption>,
    >,
    modules_dir: Option<std::path::PathBuf>,
    _node_script: Option<Vec<u8>>, // Reserved: node payment address for 10% payment split when implemented
) -> Result<ModuleMessage> {
    let request_id = message.request_id; // Store for response
    if !crate::module::module_name_is_single_component(&message.name) {
        return Err(anyhow::anyhow!("Invalid module name {}", message.name));
    }
    let registry = match registry {
        Some(r) => r,
        None => {
            return Err(anyhow::anyhow!(
                "Module registry not available: cannot serve module requests"
            ));
        }
    };

    // Fetch module from registry
    let entry = registry
        .fetch_module(&message.name)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to fetch module {}: {}", message.name, e))?;
    if entry.name != message.name {
        return Err(anyhow::anyhow!(
            "Module name mismatch: requested {}, got {}",
            message.name,
            entry.name
        ));
    }

    // Check version if specified
    if let Some(ref requested_version) = message.version
        && entry.version != *requested_version
    {
        return Err(anyhow::anyhow!(
            "Module {} version mismatch: requested {}, available {}",
            message.name,
            requested_version,
            entry.version
        ));
    }

    // Check if module requires payment
    let mut module_binary = entry.binary;
    if let Some(ref payment_section) = entry.manifest.payment
        && payment_section.required
    {
        // Module requires payment
        if let Some(ref payment_id) = message.payment_id {
            // Payment ID provided - verify payment and decrypt if confirmed
            let payment_confirmed = match node_api.as_ref() {
                Some(api) => {
                    payment_is_released(
                        api.as_ref(),
                        payment_id,
                        &message.name,
                        &entry.hash,
                        payment_section.price_sats,
                    )
                    .await?
                }
                None => {
                    return Err(anyhow::anyhow!(
                        "blvm-payment is not available: cannot verify payment for module {}",
                        message.name
                    ));
                }
            };

            // Without encryption a paid module must never return the plaintext binary,
            // whether or not the payment id is confirmed.
            #[cfg(not(feature = "module-encryption"))]
            {
                let _ = payment_confirmed;
                return Err(anyhow::anyhow!(
                    "Paid module {} cannot be served without module encryption",
                    message.name
                ));
            }
            #[cfg(feature = "module-encryption")]
            if payment_confirmed {
                // Payment confirmed - decrypt module
                if let (Some(ref enc), Some(ref modules_dir_path)) = (encryption, modules_dir) {
                    match crate::module::encryption::load_encrypted_module(
                        modules_dir_path,
                        &message.name,
                    )
                    .await
                    {
                        Ok((encrypted_binary, metadata)) => {
                            // Decrypt
                            let module_hash: [u8; 32] =
                                metadata.module_hash[..32].try_into().map_err(|_| {
                                    anyhow::anyhow!("Invalid module hash length in metadata")
                                })?;

                            match crate::module::encryption::load_or_create_master_key(
                                modules_dir_path,
                            ) {
                                Ok(master_key) => match enc.decrypt_module(
                                    &encrypted_binary,
                                    &metadata.nonce,
                                    payment_id,
                                    &module_hash,
                                    &master_key,
                                ) {
                                    Ok(decrypted) => {
                                        tracing::info!(
                                            "Module {} decrypted for payment {}",
                                            message.name,
                                            payment_id
                                        );
                                        module_binary = Some(decrypted);
                                    }
                                    Err(e) => {
                                        return Err(anyhow::anyhow!(
                                            "Failed to decrypt module {}: {}",
                                            message.name,
                                            e
                                        ));
                                    }
                                },
                                Err(e) => {
                                    return Err(anyhow::anyhow!(
                                        "Failed to load module master key for {}: {}",
                                        message.name,
                                        e
                                    ));
                                }
                            }
                        }
                        Err(_) => {
                            return Err(anyhow::anyhow!(
                                "Paid module {} has no encrypted binary to decrypt",
                                message.name
                            ));
                        }
                    }
                } else {
                    return Err(anyhow::anyhow!(
                        "Paid module {} cannot be served without module encryption",
                        message.name
                    ));
                }
            } else {
                // Payment pending - serve encrypted version
                if let Some(ref modules_dir_path) = modules_dir {
                    match crate::module::encryption::load_encrypted_module(
                        modules_dir_path,
                        &message.name,
                    )
                    .await
                    {
                        Ok((encrypted_binary, _metadata)) => {
                            tracing::info!(
                                "Serving encrypted module {} (payment pending)",
                                message.name
                            );
                            module_binary = Some(encrypted_binary);
                        }
                        Err(_) => {
                            // Encrypted module not found - may not be encrypted yet
                            // Return error or serve nothing
                            return Err(anyhow::anyhow!(
                                "Module {} payment pending but encrypted module not found",
                                message.name
                            ));
                        }
                    }
                } else {
                    return Err(anyhow::anyhow!(
                        "Payment pending for module {} but modules directory not configured",
                        message.name
                    ));
                }
            }
        } else {
            // No payment ID provided - return error indicating payment required
            return Err(anyhow::anyhow!(
                "Module {} requires payment. Request payment with GetPaymentRequest message (module_name: {})",
                message.name,
                message.name
            ));
        }
    }

    // Serialize manifest to TOML
    let manifest_toml = toml::to_string(&entry.manifest)
        .map_err(|e| anyhow::anyhow!("Failed to serialize manifest: {e}"))?;

    Ok(ModuleMessage {
        request_id, // Echo request_id for matching
        name: entry.name,
        version: entry.version,
        hash: entry.hash,
        manifest_hash: entry.manifest_hash,
        binary_hash: entry.binary_hash,
        manifest: manifest_toml.into_bytes(),
        binary: module_binary,
    })
}

/// Handle GetModuleByHash message
///
/// Responds with module data for the requested hash (content-addressable).
/// 1. Look up module by hash in CAS
/// 2. Load manifest and binary
/// 3. Return ModuleByHash response
pub async fn handle_get_module_by_hash(
    message: GetModuleByHashMessage,
    registry: Option<Arc<ModuleRegistry>>,
) -> Result<ModuleByHashMessage> {
    let request_id = message.request_id; // Store for response
    let registry = match registry {
        Some(r) => r,
        None => {
            return Err(anyhow::anyhow!(
                "Module registry not available: cannot serve module requests"
            ));
        }
    };

    // Get manifest from CAS
    let cas_arc = registry.cas();
    let manifest_data = {
        let cas = cas_arc.read().await;
        cas.get(&message.hash)
            .map_err(|e| anyhow::anyhow!("Failed to get module manifest from CAS: {e}"))?
    };

    // Parse manifest
    let manifest_str = String::from_utf8(manifest_data.clone())
        .map_err(|e| anyhow::anyhow!("Failed to decode manifest: {e}"))?;
    let manifest: ModuleManifest = toml::from_str(&manifest_str)
        .map_err(|e| anyhow::anyhow!("Failed to parse manifest: {e}"))?;

    // A paid module does not hand out the binary on this path. GetModule is the
    // payment-checked request.
    let payment_required = manifest
        .payment
        .as_ref()
        .is_some_and(|payment| payment.required);
    let binary = if message.include_binary && !payment_required {
        // Get binary hash from manifest and fetch binary from CAS
        if let Some(binary_section) = &manifest.binary {
            if let Some(ref hash_str) = binary_section.hash {
                // Convert hash to ModuleHash format (hex-encoded SHA256)
                if hash_str.len() == 64 {
                    // Hex-encoded SHA256 (64 hex chars = 32 bytes)
                    let hash_bytes = hex::decode(hash_str)
                        .map_err(|e| anyhow::anyhow!("Invalid binary hash hex: {e}"))?;
                    if hash_bytes.len() == 32 {
                        let mut hash_array = [0u8; 32];
                        hash_array.copy_from_slice(&hash_bytes);

                        // Fetch binary from CAS
                        let cas = cas_arc.read().await;
                        cas.get(&hash_array).ok().inspect(|bin_data| {
                            // Verify size matches if specified
                            if let Some(expected_size) = binary_section.size
                                && bin_data.len() != expected_size as usize
                            {
                                tracing::warn!(
                                    "Binary size mismatch: expected {}, got {}",
                                    expected_size,
                                    bin_data.len()
                                );
                            }
                        })
                    } else {
                        return Err(anyhow::anyhow!("Binary hash must be 32 bytes"));
                    }
                } else {
                    return Err(anyhow::anyhow!(
                        "Binary hash must be 64 hex characters (32 bytes)"
                    ));
                }
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    Ok(ModuleByHashMessage {
        request_id, // Echo request_id for matching
        hash: message.hash,
        manifest: manifest_data,
        binary,
    })
}

/// Handle GetModuleList message
///
/// Responds with list of available modules.
/// 1. Get list from registry cache
/// 2. Apply filters (name prefix, max count)
/// 3. Return ModuleList response
pub async fn handle_get_module_list(
    message: GetModuleListMessage,
    registry: Option<Arc<ModuleRegistry>>,
) -> Result<ModuleListMessage> {
    let registry = match registry {
        Some(r) => r,
        None => {
            return Err(anyhow::anyhow!(
                "Module registry not available: cannot serve module list"
            ));
        }
    };

    // Get cached modules
    let name_prefix = message.name_prefix.clone();
    let max_count = message.max_count;
    let cache_arc = registry.local_cache();
    let mut modules: Vec<ModuleInventoryItem> = {
        let cache = cache_arc.read().await;
        cache
            .list_modules()
            .iter()
            .filter_map(|name| {
                // Apply name prefix filter if specified
                if let Some(prefix) = &name_prefix
                    && !name.starts_with(prefix)
                {
                    return None;
                }

                // Get cached module entry
                cache.get(name).map(|cached| ModuleInventoryItem {
                    name: cached.name.clone(),
                    version: cached.version.clone(),
                    hash: cached.hash,
                })
            })
            .collect()
    };

    // Apply max count limit
    if let Some(max) = max_count {
        modules.truncate(max as usize);
    }

    Ok(ModuleListMessage { modules })
}

/// Serialize GetModule message to protocol format
pub fn serialize_get_module(message: &GetModuleMessage) -> Result<Vec<u8>> {
    use crate::network::protocol::ProtocolParser;
    ProtocolParser::serialize_message(&ProtocolMessage::GetModule(message.clone()))
}

/// Deserialize Module message from protocol format
pub fn deserialize_module(data: &[u8]) -> Result<ModuleMessage> {
    use crate::network::protocol::ProtocolParser;
    match ProtocolParser::parse_message(data)? {
        ProtocolMessage::Module(msg) => Ok(msg),
        _ => Err(anyhow::anyhow!("Expected Module message")),
    }
}

/// Serialize GetModuleByHash message to protocol format
pub fn serialize_get_module_by_hash(message: &GetModuleByHashMessage) -> Result<Vec<u8>> {
    use crate::network::protocol::ProtocolParser;
    ProtocolParser::serialize_message(&ProtocolMessage::GetModuleByHash(message.clone()))
}

/// Deserialize ModuleByHash message from protocol format
pub fn deserialize_module_by_hash(data: &[u8]) -> Result<ModuleByHashMessage> {
    use crate::network::protocol::ProtocolParser;
    match ProtocolParser::parse_message(data)? {
        ProtocolMessage::ModuleByHash(msg) => Ok(msg),
        _ => Err(anyhow::anyhow!("Expected ModuleByHash message")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn get_module_list_without_registry_errors() {
        let msg = GetModuleListMessage {
            name_prefix: None,
            max_count: None,
        };
        assert!(handle_get_module_list(msg, None).await.is_err());
    }

    #[tokio::test]
    async fn get_module_rejects_a_parent_path() {
        let msg = GetModuleMessage {
            request_id: 1,
            name: "../x".into(),
            version: None,
            payment_id: None,
        };
        let err = handle_get_module(
            msg,
            None,
            None,
            #[cfg(feature = "module-encryption")]
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("Invalid module name"), "{text}");
        assert!(!text.contains("registry not available"), "{text}");
    }

    #[tokio::test]
    async fn get_module_without_registry_errors() {
        let msg = GetModuleMessage {
            request_id: 1,
            name: "test-mod".into(),
            version: None,
            payment_id: None,
        };
        assert!(
            handle_get_module(
                msg,
                None,
                None,
                #[cfg(feature = "module-encryption")]
                None,
                None,
                None,
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn get_module_by_hash_without_registry_errors() {
        let msg = GetModuleByHashMessage {
            request_id: 2,
            hash: [0xab; 32],
            include_binary: true,
        };
        assert!(handle_get_module_by_hash(msg, None).await.is_err());
    }

    #[test]
    fn settled_payment_for_module_a_does_not_unlock_module_b() {
        let hash_a = [0x11u8; 32];
        let hash_b = [0x22u8; 32];
        let settled_a = serde_json::json!({
            "state": "settled",
            "module_name": "mod-a",
            "module_hash": hex::encode(hash_a),
            "amount": 1000,
        });
        assert!(payment_state_releases(&settled_a, "mod-a", &hash_a, Some(1000)).unwrap());
        assert!(!payment_state_releases(&settled_a, "mod-b", &hash_b, Some(1000)).unwrap());
        let unbound = serde_json::json!({
            "state": "settled",
            "request_id": "pay-a",
        });
        let err = payment_state_releases(&unbound, "mod-a", &hash_a, Some(1000)).unwrap_err();
        assert!(err.to_string().contains("module_name"), "{err}");
    }

    #[cfg(not(feature = "module-encryption"))]
    #[test]
    fn paid_get_module_fails_closed_without_module_encryption() {
        let src = include_str!("module_registry_extensions.rs");
        let payment = src
            .find("if let Some(ref payment_id) = message.payment_id")
            .expect("paid GetModule checks payment_id");
        let closed = src
            .find("cannot be served without module encryption")
            .expect("paid GetModule fails closed without encryption");
        let decrypt = src
            .find("module_binary = Some(decrypted)")
            .expect("encrypted serve path");
        assert!(
            payment < closed && closed < decrypt,
            "without encryption a paid GetModule must fail before any binary is served"
        );
    }
}

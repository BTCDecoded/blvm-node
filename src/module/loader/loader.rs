//! Module loader implementation
//!
//! Handles dynamic module loading, initialization, and configuration.
//! Includes cryptographic signature verification for signed modules.

use std::collections::HashMap;
use std::path::Path;
use tracing::{debug, info, warn};

use crate::module::manager::ModuleManager;
use crate::module::registry::discovery::DiscoveredModule;
use crate::module::traits::ModuleError;

/// Module loader for loading and initializing modules
pub struct ModuleLoader;

impl ModuleLoader {
    /// Load a discovered module
    pub async fn load_discovered_module(
        manager: &mut ModuleManager,
        discovered: &DiscoveredModule,
        config: HashMap<String, String>,
    ) -> Result<(), ModuleError> {
        info!("Loading module: {}", discovered.manifest.name);

        #[cfg(feature = "module-bootstrap")]
        {
            let is_wasm =
                discovered.binary_path.extension().and_then(|s| s.to_str()) == Some("wasm");

            if !is_wasm {
                if let Some(registry_url) = manager.registry_url() {
                    let client = crate::module::github_release_install::ReleaseClient::new()?;

                    match crate::module::github_release_install::try_fetch_expected_sha_for_native_module(
                        &client,
                        registry_url,
                        &discovered.manifest,
                    )
                    .await
                    {
                        Ok(expected_sha) => {
                            let binary_content = tokio::fs::read(&discovered.binary_path)
                                .await
                                .map_err(|e| {
                                    ModuleError::CryptoError(format!("Failed to read binary: {e}"))
                                })?;
                            use sha2::{Digest, Sha256};
                            let actual = hex::encode(Sha256::digest(&binary_content));
                            if actual != expected_sha {
                                return Err(ModuleError::OperationError(format!(
                                    "SHA256 mismatch for module '{}' (GitHub release checksums): expected {} got {}",
                                    discovered.manifest.name, expected_sha, actual
                                )));
                            }
                            info!(
                                "Module {} binary verified against GitHub release checksums",
                                discovered.manifest.name
                            );
                        }
                        Err(e) => {
                            if let Some(h) = discovered
                                .manifest
                                .binary
                                .as_ref()
                                .and_then(|b| b.hash.as_ref())
                            {
                                crate::module::validation::signature_verifier::verify_stored_binary_hash(
                                    &discovered.manifest,
                                    &discovered.binary_path,
                                    h,
                                )?;
                                warn!(
                                    "Module {}: could not fetch GitHub release checksums ({}); verified against module.toml [binary].hash",
                                    discovered.manifest.name, e
                                );
                            } else {
                                return Err(e);
                            }
                        }
                    }
                } else {
                    Self::verify_manifest_binary_hash_if_present(
                        &discovered.manifest,
                        &discovered.binary_path,
                    )?;
                }
            } else {
                Self::verify_manifest_binary_hash_if_present(
                    &discovered.manifest,
                    &discovered.binary_path,
                )?;
            }
        }

        #[cfg(not(feature = "module-bootstrap"))]
        {
            Self::verify_manifest_binary_hash_if_present(
                &discovered.manifest,
                &discovered.binary_path,
            )?;
        }

        // Verify signatures if present. Unsigned modules load only when the
        // operator set `modules.allow_unsigned_modules`.
        if discovered.manifest.has_signatures() {
            debug!(
                "Module {} has signatures, verifying...",
                discovered.manifest.name
            );
            crate::module::validation::verify_module_signatures(
                &discovered.manifest,
                &discovered.binary_path,
            )?;
            info!("Module {} signatures verified", discovered.manifest.name);
        } else if !manager.allow_unsigned_modules() {
            return Err(ModuleError::OperationError(format!(
                "Module {} has no signatures; set modules.allow_unsigned_modules to load it",
                discovered.manifest.name
            )));
        } else {
            warn!(
                "Module {} has no signatures; loading because allow_unsigned_modules is set",
                discovered.manifest.name
            );
        }

        manager.check_requires_apis(&discovered.manifest).await?;
        manager.adopt_replaced_data(&discovered.manifest)?;

        let metadata = discovered.manifest.to_metadata();

        manager
            .load_module(
                &discovered.manifest.name,
                &discovered.binary_path,
                metadata,
                config,
            )
            .await?;
        manager.record_declaration(&discovered.manifest).await;
        if let Err(err) = manager.bind_declared_services(&discovered.manifest).await {
            let _ = manager.unload_module(&discovered.manifest.name).await;
            return Err(err);
        }
        Ok(())
    }

    /// If the manifest declares `[binary].hash`, ensure the on-disk file matches.
    fn verify_manifest_binary_hash_if_present(
        manifest: &crate::module::registry::manifest::ModuleManifest,
        binary_path: &Path,
    ) -> Result<(), ModuleError> {
        if let Some(bin) = &manifest.binary
            && let Some(h) = &bin.hash
        {
            crate::module::validation::signature_verifier::verify_stored_binary_hash(
                manifest,
                binary_path,
                h,
            )?;
        }
        Ok(())
    }

    /// Load all modules in dependency order
    pub async fn load_modules_in_order(
        manager: &mut ModuleManager,
        discovered_modules: &[DiscoveredModule],
        load_order: &[String],
        module_configs: &HashMap<String, HashMap<String, String>>,
    ) -> Result<(), ModuleError> {
        let mut first_err = None;
        for module_name in load_order {
            // Find the discovered module
            let discovered = discovered_modules
                .iter()
                .find(|m| m.manifest.name == *module_name)
                .ok_or_else(|| ModuleError::ModuleNotFound(module_name.clone()))?;

            // Get module config (or empty default)
            let config = module_configs.get(module_name).cloned().unwrap_or_default();

            // Load the module. One failure must not skip the modules after it.
            // An early `loadmodule` can already have started this name.
            if let Err(e) = Self::load_discovered_module(manager, discovered, config).await {
                if e.to_string().contains("already loaded") {
                    continue;
                }
                warn!("Failed to auto-load module {module_name}: {e}");
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }

        if let Some(e) = first_err {
            return Err(e);
        }
        Ok(())
    }

    /// Load module configuration from file
    pub fn load_module_config<P: AsRef<Path>>(
        module_name: &str,
        config_path: P,
    ) -> Result<HashMap<String, String>, ModuleError> {
        if !config_path.as_ref().exists() {
            debug!("No config file for module {}, using defaults", module_name);
            return Ok(HashMap::new());
        }

        // Try TOML first
        if let Ok(contents) = std::fs::read_to_string(&config_path)
            && let Ok(config) = toml::from_str::<HashMap<String, toml::Value>>(&contents)
        {
            // Convert TOML values to strings
            let mut string_config = HashMap::new();
            for (key, value) in config {
                let value_str = match value {
                    toml::Value::String(s) => s,
                    toml::Value::Integer(i) => i.to_string(),
                    toml::Value::Float(f) => f.to_string(),
                    toml::Value::Boolean(b) => b.to_string(),
                    toml::Value::Array(arr) => arr
                        .iter()
                        .map(|v| v.to_string())
                        .collect::<Vec<_>>()
                        .join(","),
                    toml::Value::Table(map) => {
                        // Nested tables become dot-notation keys
                        let mut result = Vec::new();
                        for (subkey, subvalue) in map {
                            result.push(format!("{key}.{subkey}"));
                            result.push(subvalue.to_string());
                        }
                        result.join(",")
                    }
                    toml::Value::Datetime(dt) => dt.to_string(),
                };
                string_config.insert(key, value_str);
            }
            return Ok(string_config);
        }

        // If TOML parsing failed, try simple key=value format
        let contents = std::fs::read_to_string(&config_path)
            .map_err(|e| ModuleError::op_err("Failed to read config file", e))?;

        let mut config = HashMap::new();
        for line in contents.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            if let Some((key, value)) = line.split_once('=') {
                config.insert(key.trim().to_string(), value.trim().to_string());
            }
        }

        Ok(config)
    }
}

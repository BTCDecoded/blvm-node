//! Resolve official module binaries from GitHub Releases.
//!
//! Bootstrap uses `registry/modules.json` **`repo`** (`owner/name`), the semantic
//! **`version`** from `module.toml`, and a **`sha256sums.txt`** asset attached to
//! the matching release tag (`v` + version). Download URLs are derived; hashes
//! come only from that checksum file (same as release CI publishes).

use crate::module::traits::ModuleError;

/// Tag name on GitHub (e.g. `v0.1.2`).
pub fn release_tag(version: &str) -> String {
    format!("v{}", version.trim())
}

/// Version of the artifact a constraint resolved to.
///
/// Module release jobs tag `v{version}` from the commit whose `module.toml`
/// still names the previous version, then push the bump onto the default
/// branch with `[skip ci]`. The tag file therefore lags the release. The
/// GitHub release version is the artifact; checksums on that tag are what
/// bootstrap verifies. An unpinned fetch keeps the manifest version.
pub fn manifest_version_for_release(toml_version: &str, release_version: Option<&str>) -> String {
    match release_version.map(str::trim).filter(|v| !v.is_empty()) {
        Some(release) if toml_version != release => release.to_string(),
        _ => toml_version.to_string(),
    }
}

/// Release artifact base name for the node platform key (e.g. `x86_64-linux`).
pub fn artifact_name(module_name: &str, platform: &str) -> Result<String, ModuleError> {
    let suffix = match platform {
        "x86_64-linux" => "-x86_64-linux",
        "aarch64-linux" => "-aarch64-linux",
        "x86_64-windows" => "-x86_64-windows.exe",
        "x86_64-apple" => "-x86_64-apple",
        "aarch64-apple" => "-aarch64-apple",
        _ => {
            return Err(ModuleError::OperationError(format!(
                "Unsupported platform for GitHub release bootstrap: {platform}"
            )));
        }
    };
    Ok(format!("{module_name}{suffix}"))
}

/// `https://github.com/{owner}/{repo}/releases/download/{tag}/{filename}`
pub fn release_download_url(github_repo: &str, tag: &str, filename: &str) -> String {
    format!("https://github.com/{github_repo}/releases/download/{tag}/{filename}")
}

/// Checksums file names to try (release workflows publish `sha256sums.txt`).
pub const CHECKSUM_FILENAMES: &[&str] = &["sha256sums.txt", "SHA256SUMS"];

/// Default Git ref for `module.toml` when the registry omits `module_toml_url` (repo-root convention).
pub const DEFAULT_MODULE_MANIFEST_REF: &str = "main";

/// Repositories for the modules `ModuleConfig::default()` enables.
/// Used when `modules.json` has not yet listed the name.
pub fn builtin_default_module_repo(name: &str) -> Option<&'static str> {
    match name {
        "blvm-miniscript" => Some("BTCDecoded/blvm-miniscript"),
        "blvm-zmq" => Some("BTCDecoded/blvm-zmq"),
        "blvm-index" => Some("BTCDecoded/blvm-index"),
        _ => None,
    }
}

/// Raw GitHub URL for `module.toml` at the repository root (`owner/name` + ref), like a `Cargo.toml` layout.
pub fn default_module_toml_raw_url(github_repo: &str, git_ref: &str) -> String {
    let github_repo = github_repo.trim();
    let git_ref = git_ref.trim();
    format!("https://raw.githubusercontent.com/{github_repo}/{git_ref}/module.toml")
}

/// Parse GNU `sha256sum` output for a single file name.
pub fn sha256_from_checksums(content: &str, filename: &str) -> Result<String, ModuleError> {
    let wanted = filename.trim();
    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let hash = parts.next().ok_or_else(|| {
            ModuleError::OperationError("Invalid sha256sums line (no hash)".to_string())
        })?;
        if hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        let path_field = parts.collect::<Vec<_>>().join(" ");
        if path_field.is_empty() {
            continue;
        }
        let path_field = path_field.strip_prefix('*').unwrap_or(&path_field);
        let base = std::path::Path::new(path_field)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(path_field);
        if base == wanted || path_field == wanted {
            return Ok(hash.to_ascii_lowercase());
        }
    }
    Err(ModuleError::OperationError(format!(
        "No SHA256 line for '{wanted}' in checksums file"
    )))
}

/// `owner/repo` from registry index.
pub fn validate_github_repo(repo: &str) -> Result<(), ModuleError> {
    let repo = repo.trim();
    if repo.is_empty() {
        return Err(ModuleError::OperationError(
            "Registry entry missing non-empty `repo` (expected owner/repo)".to_string(),
        ));
    }
    let mut parts = repo.split('/');
    let (Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(ModuleError::OperationError(format!(
            "Registry `repo` must be `owner/name`, got: {repo}"
        )));
    };
    let owner_ok = !owner.is_empty()
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let name_ok = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-');
    if !owner_ok || !name_ok {
        return Err(ModuleError::OperationError(format!(
            "Registry `repo` must be `owner/name` with a GitHub owner and [A-Za-z0-9._-] name, got: {repo}"
        )));
    }
    Ok(())
}

/// Checksums files stay small. Release artifacts are capped separately.
pub const MAX_CHECKSUM_BODY_BYTES: usize = 1024 * 1024;
/// Upper bound for one GitHub HTTPS body during module bootstrap.
pub const MAX_MODULE_ARTIFACT_BYTES: usize = 64 * 1024 * 1024;

/// Host of an HTTPS URL, using the same parser `hyper` uses for the request.
/// Userinfo (`user:pass@host`) is rejected so a crafted authority cannot pass
/// an allowlist check and then connect to a different host.
fn https_host(url: &str) -> Option<String> {
    let uri: http::Uri = url.parse().ok()?;
    if uri.scheme_str() != Some("https") {
        return None;
    }
    let authority = uri.authority()?;
    if authority.as_str().contains('@') {
        return None;
    }
    let host = uri.host()?;
    if host.is_empty() {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

fn github_https_host_ok(url: &str) -> bool {
    let Some(host) = https_host(url) else {
        return false;
    };
    matches!(
        host.as_str(),
        "github.com"
            | "api.github.com"
            | "raw.githubusercontent.com"
            | "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
    )
}

/// A bootstrap redirect must stay on HTTPS and either keep the original host
/// or land on a GitHub release host.
fn redirect_target_allowed(origin_url: &str, next: &str) -> bool {
    let Some(next_host) = https_host(next) else {
        return false;
    };
    let same_origin = https_host(origin_url).as_ref() == Some(&next_host);
    same_origin || github_https_host_ok(next)
}

fn append_capped(body: &mut Vec<u8>, chunk: &[u8], max_bytes: usize) -> Result<(), ModuleError> {
    if body.len().saturating_add(chunk.len()) > max_bytes {
        return Err(ModuleError::OperationError(format!(
            "HTTPS body exceeds {max_bytes} bytes"
        )));
    }
    body.extend_from_slice(chunk);
    Ok(())
}

/// HTTPS GET for module bootstrap. `ring` plus the platform verifier; no aws-lc.
#[cfg(feature = "module-bootstrap")]
#[derive(Clone)]
pub struct ReleaseClient {
    inner: hyper_util::client::legacy::Client<
        hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
        http_body_util::Empty<hyper::body::Bytes>,
    >,
}

#[cfg(feature = "module-bootstrap")]
impl ReleaseClient {
    pub fn new() -> Result<Self, ModuleError> {
        let connector = hyper_rustls::HttpsConnectorBuilder::new()
            .with_platform_verifier()
            .https_only()
            .enable_http1()
            .build();
        let inner =
            hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
                .build(connector);
        Ok(Self { inner })
    }

    /// GET, following up to five `https://` redirects. Returns status and body.
    pub async fn get(
        &self,
        url: &str,
        accept: Option<&str>,
    ) -> Result<(u16, Vec<u8>), ModuleError> {
        self.get_limited(url, accept, MAX_MODULE_ARTIFACT_BYTES)
            .await
    }

    pub async fn get_limited(
        &self,
        url: &str,
        accept: Option<&str>,
        max_bytes: usize,
    ) -> Result<(u16, Vec<u8>), ModuleError> {
        if https_host(url).is_none() {
            return Err(ModuleError::OperationError(format!(
                "GET {url} is not a usable HTTPS URL"
            )));
        }
        let mut current = url.to_string();
        for _ in 0..5 {
            let (status, location, body) = tokio::time::timeout(
                std::time::Duration::from_secs(60),
                self.once(&current, accept, max_bytes),
            )
            .await
            .map_err(|_| {
                ModuleError::OperationError(format!("GET {current} timed out after 60s"))
            })??;
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                let Some(next) = location else {
                    return Err(ModuleError::OperationError(format!(
                        "GET {current} returned HTTP {status} without a Location header"
                    )));
                };
                if https_host(&next).is_none() {
                    return Err(ModuleError::OperationError(format!(
                        "GET {current} redirected to a non-https URL"
                    )));
                }
                if !redirect_target_allowed(url, &next) {
                    return Err(ModuleError::OperationError(format!(
                        "GET {current} redirected to a host that is not GitHub"
                    )));
                }
                current = next;
                continue;
            }
            return Ok((status, body));
        }
        Err(ModuleError::OperationError(format!(
            "GET {url} followed more than 5 redirects"
        )))
    }

    async fn once(
        &self,
        url: &str,
        accept: Option<&str>,
        max_bytes: usize,
    ) -> Result<(u16, Option<String>, Vec<u8>), ModuleError> {
        let mut builder = hyper::Request::builder()
            .method(hyper::Method::GET)
            .uri(url)
            .header(
                hyper::header::USER_AGENT,
                concat!("blvm-node/", env!("CARGO_PKG_VERSION")),
            );
        if let Some(accept) = accept {
            builder = builder.header(hyper::header::ACCEPT, accept);
        }
        let request = builder
            .body(http_body_util::Empty::<hyper::body::Bytes>::new())
            .map_err(|e| ModuleError::op_err("Building HTTPS request", e))?;
        let response = self
            .inner
            .request(request)
            .await
            .map_err(|e| ModuleError::op_err("HTTPS request failed", e))?;
        let status = response.status().as_u16();
        let location = response
            .headers()
            .get(hyper::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let mut body = Vec::new();
        let mut incoming = response.into_body();
        while let Some(frame) = http_body_util::BodyExt::frame(&mut incoming).await {
            let frame = frame.map_err(|e| ModuleError::op_err("Reading HTTPS body", e))?;
            if let Some(chunk) = frame.data_ref() {
                append_capped(&mut body, chunk, max_bytes).map_err(|_| {
                    ModuleError::OperationError(format!("GET {url} body exceeds {max_bytes} bytes"))
                })?;
            }
        }
        Ok((status, location, body))
    }
}

/// Host platform key for GitHub release artifacts (e.g. `x86_64-linux`).
#[cfg(feature = "module-bootstrap")]
pub fn host_platform_key() -> Result<&'static str, ModuleError> {
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    {
        Ok("x86_64-linux")
    }
    #[cfg(all(target_arch = "aarch64", target_os = "linux"))]
    {
        Ok("aarch64-linux")
    }
    #[cfg(all(target_arch = "x86_64", target_os = "windows"))]
    {
        Ok("x86_64-windows")
    }
    #[cfg(all(target_arch = "x86_64", target_os = "macos"))]
    {
        Ok("x86_64-apple")
    }
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    {
        Ok("aarch64-apple")
    }
    #[cfg(not(any(
        all(target_arch = "x86_64", target_os = "linux"),
        all(target_arch = "aarch64", target_os = "linux"),
        all(target_arch = "x86_64", target_os = "windows"),
        all(target_arch = "x86_64", target_os = "macos"),
        all(target_arch = "aarch64", target_os = "macos"),
    )))]
    {
        Err(ModuleError::OperationError(
            "GitHub release layout is not supported on this host triple".to_string(),
        ))
    }
}

/// Look up `owner/name` for a module in the registry index (`modules.json`).
#[cfg(feature = "module-bootstrap")]
pub async fn fetch_registry_github_repo(
    client: &ReleaseClient,
    registry_url: &str,
    module_name: &str,
) -> Result<String, ModuleError> {
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct RegistryEntry {
        name: String,
        repo: String,
    }

    let (status, bytes) = client.get(registry_url, None).await?;
    if !(200..300).contains(&status) {
        return Err(ModuleError::OperationError(format!(
            "GET {registry_url} returned HTTP {status}"
        )));
    }
    let entries: Vec<RegistryEntry> = serde_json::from_slice(&bytes)
        .map_err(|e| ModuleError::op_err("Registry JSON parse failed", e))?;
    entries
        .into_iter()
        .find(|e| e.name == module_name)
        .map(|e| e.repo)
        .ok_or_else(|| {
            ModuleError::OperationError(format!(
                "Module '{module_name}' not found in registry at {registry_url}"
            ))
        })
}

/// List semver release versions (`tag_name` without leading `v`) from GitHub Releases JSON.
#[cfg(feature = "module-bootstrap")]
pub fn parse_github_release_versions(json: &[u8]) -> Result<Vec<String>, ModuleError> {
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct Release {
        tag_name: String,
        draft: bool,
        prerelease: bool,
    }

    let releases: Vec<Release> = serde_json::from_slice(json)
        .map_err(|e| ModuleError::op_err("GitHub releases JSON parse failed", e))?;

    let mut versions = Vec::new();
    for release in releases {
        if release.draft || release.prerelease {
            continue;
        }
        let version = release.tag_name.trim().trim_start_matches('v').to_string();
        if crate::module::version_constraint::parse_semver_triple(&version).is_some() {
            versions.push(version);
        }
    }
    Ok(versions)
}

/// List semver release versions (`tag_name` without leading `v`) from GitHub Releases.
#[cfg(feature = "module-bootstrap")]
pub async fn fetch_github_release_versions(
    client: &ReleaseClient,
    github_repo: &str,
) -> Result<Vec<String>, ModuleError> {
    let url = format!("https://api.github.com/repos/{github_repo}/releases?per_page=100");
    let (status, bytes) = client
        .get(&url, Some("application/vnd.github+json"))
        .await?;
    if !(200..300).contains(&status) {
        return Err(ModuleError::OperationError(format!(
            "GET {url} returned HTTP {status}"
        )));
    }
    parse_github_release_versions(&bytes)
}

/// Resolve the highest GitHub release version matching a constraint (e.g. `0.1.*`).
#[cfg(feature = "module-bootstrap")]
pub async fn resolve_release_version_for_constraint(
    client: &ReleaseClient,
    github_repo: &str,
    constraint: &str,
) -> Result<String, ModuleError> {
    let constraint = constraint.trim();
    if constraint.is_empty() || constraint == "*" {
        return Err(ModuleError::OperationError(
            "resolve_release_version_for_constraint requires a pinned constraint".to_string(),
        ));
    }
    let versions = fetch_github_release_versions(client, github_repo).await?;
    crate::module::version_constraint::select_highest_matching_version(&versions, constraint)
}

/// Download the release checksums file (`sha256sums.txt` or `SHA256SUMS`) as UTF-8 text.
#[cfg(feature = "module-bootstrap")]
pub async fn fetch_release_checksums_text(
    client: &ReleaseClient,
    github_repo: &str,
    tag: &str,
) -> Result<String, ModuleError> {
    for cf in CHECKSUM_FILENAMES {
        let url = release_download_url(github_repo, tag, cf);
        let (status, bytes) = client
            .get_limited(&url, None, MAX_CHECKSUM_BODY_BYTES)
            .await?;
        if status == 404 {
            continue;
        }
        if !(200..300).contains(&status) {
            return Err(ModuleError::OperationError(format!(
                "GET {url} returned HTTP {status}"
            )));
        }
        return std::str::from_utf8(&bytes)
            .map(|s| s.to_string())
            .map_err(|e| ModuleError::op_err("Checksums file is not UTF-8", e));
    }
    Err(ModuleError::OperationError(format!(
        "No checksums file at GitHub release {tag} for {github_repo} (tried {CHECKSUM_FILENAMES:?})"
    )))
}

/// Expected SHA-256 (hex, lowercase) for this host's release artifact from `sha256sums.txt`.
#[cfg(feature = "module-bootstrap")]
pub async fn try_fetch_expected_sha_for_native_module(
    client: &ReleaseClient,
    registry_url: &str,
    manifest: &crate::module::registry::manifest::ModuleManifest,
) -> Result<String, ModuleError> {
    let platform = host_platform_key()?;
    let artifact = artifact_name(&manifest.name, platform)?;
    let github_repo = fetch_registry_github_repo(client, registry_url, &manifest.name).await?;
    validate_github_repo(&github_repo)?;
    let tag = release_tag(&manifest.version);
    let checksum_text = fetch_release_checksums_text(client, &github_repo, &tag).await?;
    sha256_from_checksums(&checksum_text, &artifact)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_default_modules_have_repos() {
        assert_eq!(
            builtin_default_module_repo("blvm-miniscript"),
            Some("BTCDecoded/blvm-miniscript")
        );
        assert_eq!(
            builtin_default_module_repo("blvm-zmq"),
            Some("BTCDecoded/blvm-zmq")
        );
        assert_eq!(
            builtin_default_module_repo("blvm-index"),
            Some("BTCDecoded/blvm-index")
        );
        assert!(builtin_default_module_repo("blvm-payment").is_none());
    }

    #[test]
    fn sha256_from_checksums_finds_line() {
        let content = "7216f60f508ff0e82c161e902726deb81cfaba2ee0e10d08c4e0c2e893a9ec2e  blvm-fibre-x86_64-linux\n";
        assert_eq!(
            sha256_from_checksums(content, "blvm-fibre-x86_64-linux").unwrap(),
            "7216f60f508ff0e82c161e902726deb81cfaba2ee0e10d08c4e0c2e893a9ec2e"
        );
    }

    #[test]
    fn sha256_from_checksums_star_prefix() {
        let h = "a".repeat(64);
        let content = format!("{h} *foo-x86_64-linux\n");
        assert_eq!(
            sha256_from_checksums(&content, "foo-x86_64-linux").unwrap(),
            h
        );
    }

    #[test]
    fn sha256_from_checksums_rejects_suffix_only_match() {
        let h = "b".repeat(64);
        let content = format!("{h}  evil-foo-x86_64-linux\n");
        assert!(sha256_from_checksums(&content, "foo-x86_64-linux").is_err());
    }

    #[test]
    fn validate_github_repo_rejects_path_and_query() {
        assert!(validate_github_repo("BTCDecoded/blvm-zmq").is_ok());
        assert!(validate_github_repo("evil.com/x").is_err());
        assert!(validate_github_repo("owner/name?foo=1").is_err());
        assert!(validate_github_repo("../evil").is_err());
    }

    #[test]
    fn github_redirect_hosts_are_the_named_allowlist() {
        assert!(github_https_host_ok("https://github.com/BTCDecoded/blvm"));
        assert!(github_https_host_ok(
            "https://objects.githubusercontent.com/foo"
        ));
        assert!(github_https_host_ok(
            "https://release-assets.githubusercontent.com/foo"
        ));
        assert!(!github_https_host_ok("https://evil.github.com/foo"));
        assert!(!github_https_host_ok("https://example.com/foo"));
        assert!(github_https_host_ok("https://GITHUB.COM/foo"));
        assert!(!github_https_host_ok(
            "https://github.com:x@evil.com/payload"
        ));
        assert_eq!(https_host("https://[::1]/foo").as_deref(), Some("[::1]"));
    }

    #[test]
    fn https_body_over_the_cap_errors() {
        let mut body = vec![0u8; 8];
        assert!(append_capped(&mut body, &[1, 2, 3], 10).is_err());
        assert_eq!(body.len(), 8);
        append_capped(&mut body, &[1, 2], 10).unwrap();
        assert_eq!(body.len(), 10);
    }

    #[cfg(feature = "module-bootstrap")]
    #[tokio::test]
    async fn release_client_rejects_a_non_https_url() {
        let client = ReleaseClient::new().unwrap();
        let err = client
            .get("http://example.com/module", None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not a usable HTTPS URL"), "{err}");
    }

    #[test]
    fn custom_registry_redirect_allows_same_origin_or_github() {
        let origin = "https://registry.example/mod";
        assert!(redirect_target_allowed(
            origin,
            "https://registry.example/other"
        ));
        assert!(redirect_target_allowed(
            origin,
            "https://objects.githubusercontent.com/foo"
        ));
        assert!(!redirect_target_allowed(origin, "https://evil.example/foo"));
        assert!(!redirect_target_allowed(
            origin,
            "http://registry.example/other"
        ));
        assert!(!redirect_target_allowed(
            "https://github.com/BTCDecoded/blvm-zmq/releases/download/v0.1.0/mod",
            "https://evil.example/foo"
        ));
        assert!(!redirect_target_allowed(
            "https://github.com/BTCDecoded/blvm-zmq/releases/download/v0.1.0/mod",
            "https://github.com:x@evil.com/payload"
        ));
        assert!(!redirect_target_allowed(
            origin,
            "https://registry.example:x@127.0.0.1/secret"
        ));
        assert!(https_host("https://registry.example/modules.json").is_some());
    }

    #[test]
    fn release_tag_strips_no_extra_v() {
        assert_eq!(release_tag("0.1.2"), "v0.1.2");
    }

    #[test]
    fn lagged_tag_manifest_installs_as_the_release() {
        // v0.1.11's module.toml still says 0.1.10; main says 0.1.11.
        assert_eq!(
            manifest_version_for_release("0.1.10", Some("0.1.11")),
            "0.1.11"
        );
    }

    #[test]
    fn matching_manifest_keeps_its_version() {
        assert_eq!(
            manifest_version_for_release("0.1.11", Some("0.1.11")),
            "0.1.11"
        );
        assert_eq!(manifest_version_for_release("0.1.11", None), "0.1.11");
    }

    #[test]
    fn default_module_toml_raw_url_shape() {
        assert_eq!(
            default_module_toml_raw_url("Foo/bar", "main"),
            "https://raw.githubusercontent.com/Foo/bar/main/module.toml"
        );
    }

    #[cfg(feature = "module-bootstrap")]
    #[test]
    fn parse_github_release_versions_skips_draft_prerelease_and_non_semver() {
        let json = br#"[
          {"tag_name":"v0.1.0","draft":false,"prerelease":false},
          {"tag_name":"v0.2.0","draft":true,"prerelease":false},
          {"tag_name":"v0.3.0-rc1","draft":false,"prerelease":true},
          {"tag_name":"not-a-version","draft":false,"prerelease":false},
          {"tag_name":"v0.1.5","draft":false,"prerelease":false}
        ]"#;
        let versions = parse_github_release_versions(json).unwrap();
        assert_eq!(versions, vec!["0.1.0".to_string(), "0.1.5".to_string()]);
    }

    #[cfg(feature = "module-bootstrap")]
    #[test]
    fn resolve_release_version_for_constraint_picks_highest_patch() {
        let json = br#"[
          {"tag_name":"v0.1.0","draft":false,"prerelease":false},
          {"tag_name":"v0.1.5","draft":false,"prerelease":false},
          {"tag_name":"v0.2.0","draft":false,"prerelease":false}
        ]"#;
        let versions = parse_github_release_versions(json).unwrap();
        let picked =
            crate::module::version_constraint::select_highest_matching_version(&versions, "0.1.*")
                .unwrap();
        assert_eq!(picked, "0.1.5");
    }
}

//! Reads the published versions of the ARS image from its registry, so an admin can pull an older
//! one, for example when Bohemia rolls an update back.
//!
//! The image is tagged `<branch>` (floating) and `<version>` (pinned) by the ars-image CI. The
//! pinned tags don't say which branch they belong to, so the branch is read from the image's
//! `de.grad.arsa.branch` label.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
};

use futures::{StreamExt, stream};
use regex::Regex;
use reqwest::{Client, Response, StatusCode, header};
use serde::Deserialize;
use tokio::sync::RwLock;

use crate::shared::ArsaError;

pub const BRANCH_LABEL: &str = "de.grad.arsa.branch";
pub const VERSION_LABEL: &str = "de.grad.arsa.version";

/// The tags the CI pushes for a game version, like `1.9.0.47`.
static VERSION_TAG_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d+(\.\d+)+$").expect("Regex is invalid"));

/// What the images' config blobs say, by the digest of the manifest a tag pointed to. A digest
/// names immutable content, so the entries never go stale.
static IMAGE_INFO_CACHE: LazyLock<RwLock<HashMap<String, ImageInfo>>> =
    LazyLock::new(Default::default);

/// How many tags are looked up at the same time.
const CONCURRENT_LOOKUPS: usize = 6;

const MANIFEST_ACCEPT: &str = "application/vnd.oci.image.index.v1+json, \
    application/vnd.docker.distribution.manifest.list.v2+json, \
    application/vnd.oci.image.manifest.v1+json, \
    application/vnd.docker.distribution.manifest.v2+json";

#[derive(Debug, Clone, PartialEq)]
pub struct ImageInfo {
    pub branch: Option<String>,
    pub version: Option<String>,
    /// When the image was built
    pub created: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PublishedVersion {
    pub tag: String,
    pub info: ImageInfo,
}

pub fn is_version_tag(tag: &str) -> bool {
    VERSION_TAG_REGEX.is_match(tag)
}

/// Sorts version tags newest first, comparing them number by number.
pub fn sort_newest_first(versions: &mut [PublishedVersion]) {
    fn key(tag: &str) -> Vec<u64> {
        tag.split('.')
            .map(|part| part.parse().unwrap_or(0))
            .collect()
    }
    versions.sort_by_key(|version| std::cmp::Reverse(key(&version.tag)));
}

/// Splits an image name like `ghcr.io/gruppe-adler/ars-image` into the registry's host and the
/// repository. Names without a registry host are on Docker Hub.
pub fn split_image_name(image: &str) -> (String, String) {
    match image.split_once('/') {
        Some((host, repo)) if host.contains('.') || host.contains(':') || host == "localhost" => {
            let host = if host == "docker.io" {
                "registry-1.docker.io"
            } else {
                host
            };
            (host.to_string(), repo.to_string())
        }
        Some(_) => ("registry-1.docker.io".to_string(), image.to_string()),
        None => (
            "registry-1.docker.io".to_string(),
            format!("library/{image}"),
        ),
    }
}

/// Lists the version tags of `image` and what their images say about themselves. Tags that can't
/// be read are left out.
pub async fn list_published_versions(image: &str) -> Result<Vec<PublishedVersion>, ArsaError> {
    let registry = Registry::connect(image).await?;

    let tags: Vec<String> = registry
        .tags()
        .await?
        .into_iter()
        .filter(|tag| is_version_tag(tag))
        .collect();

    let registry = Arc::new(registry);
    let mut versions: Vec<PublishedVersion> = stream::iter(tags)
        .map(|tag| {
            let registry = registry.clone();
            async move {
                match registry.image_info(&tag).await {
                    Ok(info) => Some(PublishedVersion { tag, info }),
                    Err(err) => {
                        eprintln!("Can't read the image {image}:{tag}: {err:?}");
                        None
                    }
                }
            }
        })
        .buffer_unordered(CONCURRENT_LOOKUPS)
        .filter_map(|version| async move { version })
        .collect()
        .await;

    sort_newest_first(&mut versions);
    Ok(versions)
}

struct Registry {
    client: Client,
    /// Base URL of the repository, like `https://ghcr.io/v2/gruppe-adler/ars-image`
    base: String,
    token: Option<String>,
}

impl Registry {
    /// Gets an anonymous pull token, if the registry wants one.
    async fn connect(image: &str) -> Result<Self, ArsaError> {
        let (host, repo) = split_image_name(image);
        let mut registry = Registry {
            client: Client::new(),
            base: format!("https://{host}/v2/{repo}"),
            token: None,
        };

        let response = registry
            .client
            .get(format!("https://{host}/v2/"))
            .send()
            .await?;
        if response.status() == StatusCode::UNAUTHORIZED
            && let Some(challenge) = response
                .headers()
                .get(header::WWW_AUTHENTICATE)
                .and_then(|value| value.to_str().ok())
        {
            registry.token = Some(registry.fetch_token(challenge, &repo).await?);
        }

        Ok(registry)
    }

    async fn fetch_token(&self, challenge: &str, repo: &str) -> Result<String, ArsaError> {
        let params = parse_bearer_challenge(challenge).ok_or_else(|| {
            ArsaError::UnknownError(format!("unsupported registry authentication: {challenge}"))
        })?;
        let realm = params.get("realm").ok_or_else(|| {
            ArsaError::UnknownError(format!(
                "registry authentication without realm: {challenge}"
            ))
        })?;

        let mut query = vec![("scope", format!("repository:{repo}:pull"))];
        if let Some(service) = params.get("service") {
            query.push(("service", service.clone()));
        }

        #[derive(Deserialize)]
        struct TokenResponse {
            token: Option<String>,
            access_token: Option<String>,
        }
        let response: TokenResponse = self
            .client
            .get(realm)
            .query(&query)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        response
            .token
            .or(response.access_token)
            .ok_or_else(|| ArsaError::UnknownError("the registry sent no token".to_string()))
    }

    async fn get(&self, path: &str, accept: Option<&str>) -> Result<Response, ArsaError> {
        let mut request = self.client.get(format!("{}/{path}", self.base));
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        if let Some(accept) = accept {
            request = request.header(header::ACCEPT, accept);
        }
        Ok(request.send().await?.error_for_status()?)
    }

    async fn tags(&self) -> Result<Vec<String>, ArsaError> {
        #[derive(Deserialize)]
        struct TagList {
            tags: Option<Vec<String>>,
        }
        let list: TagList = self.get("tags/list?n=1000", None).await?.json().await?;
        Ok(list.tags.unwrap_or_default())
    }

    async fn image_info(&self, tag: &str) -> Result<ImageInfo, ArsaError> {
        let response = self
            .get(&format!("manifests/{tag}"), Some(MANIFEST_ACCEPT))
            .await?;
        let digest = response
            .headers()
            .get("docker-content-digest")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);

        if let Some(digest) = &digest
            && let Some(info) = IMAGE_INFO_CACHE.read().await.get(digest)
        {
            return Ok(info.clone());
        }

        let mut manifest: Manifest = response.json().await?;
        if let Some(manifests) = manifest.manifests {
            // An index: the server runs the linux/amd64 image.
            let image = manifests
                .into_iter()
                .find(|entry| {
                    entry.platform.as_ref().is_some_and(|platform| {
                        platform.os == "linux" && platform.architecture == "amd64"
                    })
                })
                .ok_or_else(|| {
                    ArsaError::UnknownError(format!("{tag} has no linux/amd64 image"))
                })?;
            manifest = self
                .get(
                    &format!("manifests/{}", image.digest),
                    Some(MANIFEST_ACCEPT),
                )
                .await?
                .json()
                .await?;
        }
        let config = manifest
            .config
            .ok_or_else(|| ArsaError::UnknownError(format!("{tag} has no image config")))?;

        let blob: ConfigBlob = self
            .get(&format!("blobs/{}", config.digest), None)
            .await?
            .json()
            .await?;
        let labels = blob
            .config
            .and_then(|config| config.labels)
            .unwrap_or_default();
        let info = ImageInfo {
            branch: labels.get(BRANCH_LABEL).cloned(),
            version: labels.get(VERSION_LABEL).cloned(),
            created: blob.created,
        };

        if let Some(digest) = digest {
            IMAGE_INFO_CACHE.write().await.insert(digest, info.clone());
        }
        Ok(info)
    }
}

/// The parameters of a `Bearer realm="…",service="…",scope="…"` challenge.
fn parse_bearer_challenge(challenge: &str) -> Option<HashMap<String, String>> {
    let (scheme, params) = challenge.trim().split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    static PARAM: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(\w+)="([^"]*)""#).expect("Regex is invalid"));
    Some(
        PARAM
            .captures_iter(params)
            .map(|captures| (captures[1].to_string(), captures[2].to_string()))
            .collect(),
    )
}

#[derive(Deserialize)]
struct Manifest {
    /// Set on an index
    manifests: Option<Vec<ManifestEntry>>,
    /// Set on an image manifest
    config: Option<Descriptor>,
}

#[derive(Deserialize)]
struct ManifestEntry {
    digest: String,
    platform: Option<Platform>,
}

#[derive(Deserialize)]
struct Platform {
    os: String,
    architecture: String,
}

#[derive(Deserialize)]
struct Descriptor {
    digest: String,
}

#[derive(Deserialize)]
struct ConfigBlob {
    created: Option<String>,
    config: Option<ConfigBlobConfig>,
}

#[derive(Deserialize)]
struct ConfigBlobConfig {
    #[serde(rename = "Labels")]
    labels: Option<HashMap<String, String>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_version_tags() {
        assert!(is_version_tag("1.9.0.47"));
        assert!(is_version_tag("1.6"));
        assert!(!is_version_tag("stable"));
        assert!(!is_version_tag("experimental"));
        assert!(!is_version_tag("1"));
        assert!(!is_version_tag("1.9.0.47.stable"));
        assert!(!is_version_tag("1.9.0.47-rc"));
        assert!(!is_version_tag(""));
    }

    #[test]
    fn sorts_versions_numerically() {
        let version = |tag: &str| PublishedVersion {
            tag: tag.to_string(),
            info: ImageInfo {
                branch: None,
                version: None,
                created: None,
            },
        };
        let mut versions = vec![
            version("1.9.0.5"),
            version("1.10.0.1"),
            version("1.9.0.47"),
            version("1.8.0.13"),
        ];
        sort_newest_first(&mut versions);
        let tags: Vec<&str> = versions.iter().map(|v| v.tag.as_str()).collect();
        assert_eq!(tags, ["1.10.0.1", "1.9.0.47", "1.9.0.5", "1.8.0.13"]);
    }

    #[test]
    fn splits_image_names() {
        assert_eq!(
            split_image_name("ghcr.io/gruppe-adler/ars-image"),
            ("ghcr.io".to_string(), "gruppe-adler/ars-image".to_string())
        );
        assert_eq!(
            split_image_name("localhost:5000/ars-image"),
            ("localhost:5000".to_string(), "ars-image".to_string())
        );
        assert_eq!(
            split_image_name("someone/ars-image"),
            (
                "registry-1.docker.io".to_string(),
                "someone/ars-image".to_string()
            )
        );
        assert_eq!(
            split_image_name("docker.io/someone/ars-image"),
            (
                "registry-1.docker.io".to_string(),
                "someone/ars-image".to_string()
            )
        );
        assert_eq!(
            split_image_name("ars-image"),
            (
                "registry-1.docker.io".to_string(),
                "library/ars-image".to_string()
            )
        );
    }

    #[test]
    fn parses_bearer_challenges() {
        let params = parse_bearer_challenge(
            r#"Bearer realm="https://ghcr.io/token",service="ghcr.io",scope="repository:user/image:pull""#,
        )
        .unwrap();
        assert_eq!(params["realm"], "https://ghcr.io/token");
        assert_eq!(params["service"], "ghcr.io");
        assert!(parse_bearer_challenge(r#"Basic realm="registry""#).is_none());
    }
}

#[cfg(test)]
mod network_tests {
    /// Reads the real registry: `cargo test lists_ghcr_versions -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "needs the network"]
    async fn lists_ghcr_versions() {
        let versions = super::list_published_versions("ghcr.io/gruppe-adler/ars-image")
            .await
            .unwrap();
        for version in &versions {
            println!("{} {:?}", version.tag, version.info);
        }
        assert!(!versions.is_empty());
        assert!(versions.iter().all(|v| v.info.branch.is_some()));
    }
}

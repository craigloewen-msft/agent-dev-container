//! Fetching Features from OCI registries such as `ghcr.io` (the `oci` cargo feature).
//!
//! Anonymous pulls only: when a registry answers 401, an anonymous bearer token is
//! requested from its `WWW-Authenticate` realm.

use crate::features::OciReference;
use crate::{Error, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Component, Path};

const MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
/// Features are small; this only stops a misbehaving registry.
const MAX_BYTES: u64 = 256 * 1024 * 1024;

/// Downloads the Feature `reference` into folder `dir` (replacing it), using `agent` (which
/// sets TLS, proxies and timeouts). `dir` only appears once it's complete.
pub fn fetch_feature(agent: &ureq::Agent, reference: &OciReference, dir: &Path) -> Result<()> {
    let tarball = download_feature(agent, reference)?;
    unpack_feature(reference, &tarball, dir)
}

/// Downloads the Feature tarball of `reference` (its manifest's first layer), checking it
/// against its digest.
pub fn download_feature(agent: &ureq::Agent, reference: &OciReference) -> Result<Vec<u8>> {
    let fail = |message: String| Error::Fetch { reference: reference.to_string(), message };
    let OciReference { registry, repository, version } = reference;
    let mut token = None;
    let manifest =
        get(agent, &format!("https://{registry}/v2/{repository}/manifests/{version}"), &mut token).map_err(fail)?;
    let manifest: Value = serde_json::from_slice(&manifest).map_err(|e| fail(format!("invalid manifest: {e}")))?;
    let digest = manifest["layers"][0]["digest"].as_str().ok_or_else(|| fail("the manifest has no layers".into()))?;
    let blob = get(agent, &format!("https://{registry}/v2/{repository}/blobs/{digest}"), &mut token).map_err(fail)?;
    let actual: String = Sha256::digest(&blob).iter().map(|b| format!("{b:02x}")).collect();
    if digest.strip_prefix("sha256:") != Some(actual.as_str()) {
        return Err(fail(format!("the download doesn't match its digest {digest}")));
    }
    Ok(blob)
}

/// Unpacks Feature `tarball` into `dir` (replacing it). `dir` only appears once it's
/// complete. A Feature with a link that could lead out of its folder is refused.
pub fn unpack_feature(reference: &OciReference, tarball: &[u8], dir: &Path) -> Result<()> {
    let fail = |message: String| Error::Fetch { reference: reference.to_string(), message };
    check_links(tarball).map_err(fail)?;
    let parent = dir.parent().ok_or_else(|| fail(format!("{} has no parent folder", dir.display())))?;
    std::fs::create_dir_all(parent).map_err(|e| Error::io(format!("creating {}", parent.display()), e))?;
    let name = dir.file_name().unwrap_or_default().to_string_lossy();
    let partial = parent.join(format!("{name}.{}.partial", std::process::id()));
    let _ = std::fs::remove_dir_all(&partial);
    let result =
        tar::Archive::new(tarball).unpack(&partial).map_err(|e| fail(format!("unpacking: {e}"))).and_then(|()| {
            if partial.join("devcontainer-feature.json").is_file() {
                Ok(())
            } else {
                Err(fail("it has no devcontainer-feature.json".into()))
            }
        });
    if let Err(e) = result {
        let _ = std::fs::remove_dir_all(&partial);
        return Err(e);
    }
    let _ = std::fs::remove_dir_all(dir);
    std::fs::rename(&partial, dir).map_err(|e| Error::io(format!("saving {}", dir.display()), e))
}

/// Fails if a link in `tarball` has a target that isn't simply a path down from where it is.
/// `..` is refused even when it stays inside, because a hard link to a symbolic link moves it to
/// another folder. Only the paths are looked at, so no target is opened.
fn check_links(tarball: &[u8]) -> std::result::Result<(), String> {
    let unreadable = |e: std::io::Error| format!("unpacking: {e}");
    for entry in tar::Archive::new(tarball).entries().map_err(unreadable)? {
        let entry = entry.map_err(unreadable)?;
        let Some(target) = entry.link_name().map_err(unreadable)? else { continue };
        if !target.components().all(|part| matches!(part, Component::Normal(_) | Component::CurDir)) {
            let path = entry.path().map_err(unreadable)?;
            return Err(format!("its link {} to {} may lead out of its folder", path.display(), target.display()));
        }
    }
    Ok(())
}

/// GETs `url` from a registry, getting an anonymous bearer token when it asks for one.
fn get(agent: &ureq::Agent, url: &str, token: &mut Option<String>) -> std::result::Result<Vec<u8>, String> {
    for _ in 0..2 {
        let mut request = agent.get(url).header("Accept", MANIFEST_TYPE);
        if let Some(token) = token.as_deref() {
            request = request.header("Authorization", &format!("Bearer {token}"));
        }
        let response = request.config().http_status_as_error(false).build().call().map_err(|e| e.to_string())?;
        let status = response.status().as_u16();
        if status == 401 && token.is_none() {
            let challenge = response
                .headers()
                .get("www-authenticate")
                .and_then(|v| v.to_str().ok())
                .ok_or("the registry asks to sign in")?
                .to_string();
            *token = Some(bearer_token(agent, &challenge)?);
            continue;
        }
        if status != 200 {
            return Err(format!("{url} returned HTTP {status}"));
        }
        let mut body = Vec::new();
        response.into_body().into_reader().take(MAX_BYTES).read_to_end(&mut body).map_err(|e| e.to_string())?;
        return Ok(body);
    }
    Err(format!("{url}: the registry refused anonymous access"))
}

/// An anonymous token for challenge `Bearer realm="...",service="...",scope="..."`.
fn bearer_token(agent: &ureq::Agent, challenge: &str) -> std::result::Result<String, String> {
    let params = challenge.strip_prefix("Bearer ").ok_or_else(|| format!("unsupported sign-in {challenge}"))?;
    let mut fields = BTreeMap::new();
    for part in params.split(',') {
        if let Some((key, value)) = part.trim().split_once('=') {
            fields.insert(key.to_string(), value.trim_matches('"').to_string());
        }
    }
    let realm = fields.get("realm").ok_or("the sign-in challenge has no realm")?;
    let mut request = agent.get(realm);
    for key in ["service", "scope"] {
        if let Some(value) = fields.get(key) {
            request = request.query(key, value);
        }
    }
    let response = request.call().map_err(|e| format!("getting a registry token: {e}"))?;
    let body: Value = serde_json::from_reader(response.into_body().into_reader()).map_err(|e| e.to_string())?;
    body["token"]
        .as_str()
        .or_else(|| body["access_token"].as_str())
        .map(str::to_string)
        .ok_or_else(|| "the registry returned no token".to_string())
}

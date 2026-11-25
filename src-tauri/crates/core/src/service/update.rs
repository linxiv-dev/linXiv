//! update: the native-package updater's two GETs, to the pinned GitHub repo.

use serde::de::DeserializeOwned;

use crate::error::{CoreError, Result};
use crate::sources::http;
pub use crate::sources::pdf_metadata::sha256;

/// Upper bound on a downloaded native package, against an absurd response.
const MAX_UPDATE_PACKAGE_BYTES: u64 = 300 * 1024 * 1024;

/// The pinned repo's latest release.
pub async fn latest_release<T: DeserializeOwned>(client: &reqwest::Client) -> Result<T> {
    let resp = client
        .get("https://api.github.com/repos/linxiv-dev/linXiv/releases/latest")
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "linXiv-updater")
        .send()
        .await
        .map_err(|e| CoreError::Upstream(format!("Could not reach GitHub: {e}")))?;
    http::reply(resp, "GitHub release lookup").await
}

/// The package at `url`; one past `MAX_UPDATE_PACKAGE_BYTES` is refused.
pub async fn download(client: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    let failed = |e| CoreError::Upstream(format!("Download failed: {e}"));
    let resp = client.get(url).send().await.map_err(failed)?;
    let resp = http::ok(resp, |r| format!("Download failed: HTTP {}", r.status()))?;
    let over = "Release asset is larger than expected; refusing to install";
    let over = CoreError::Validation(over.into());
    let (mut bytes, max) = (Vec::new(), MAX_UPDATE_PACKAGE_BYTES);
    http::copy_body(resp, &mut bytes, max, over, "Download failed").await?;
    Ok(bytes)
}

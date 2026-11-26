//! update: the native-package updater's two GETs, to the pinned GitHub repo.

use crate::sources::http::ApiCommand;

use crate::error::{CoreError, Result};
use crate::sources::http;
pub use crate::sources::pdf_metadata::sha256;

/// Upper bound on a downloaded native package, against an absurd response.
const MAX_UPDATE_PACKAGE_BYTES: u64 = 300 * 1024 * 1024;

/// The pinned repo's latest release.
#[derive(junc_opt::GET)]
#[endpoint(GET "/repos/linxiv-dev/linXiv/releases/latest", host = "https://api.github.com", reply = GhRelease)]
struct LatestRelease {
    #[header("Accept")]
    accept: &'static str,
    #[header("User-Agent")]
    agent: &'static str,
}

#[derive(serde::Deserialize)]
pub struct GhRelease {
    pub assets: Vec<GhReleaseAsset>,
}

#[derive(serde::Deserialize)]
pub struct GhReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
    pub digest: Option<String>,
}

pub async fn latest_release(client: &reqwest::Client) -> Result<GhRelease> {
    let cmd = LatestRelease {
        accept: "application/vnd.github+json",
        agent: "linXiv-updater",
    };
    let req = client.get(cmd.url());
    let req = cmd
        .headers()
        .into_iter()
        .fold(req, |req, (k, v)| req.header(k, v));
    let resp = req.send().await;
    let resp = resp.map_err(|e| CoreError::Upstream(format!("Could not reach GitHub: {e}")))?;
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

//! The `.lxproj` zip read boundary: open, manifest parse, DB-free preview.

use std::io::{Cursor, Read, Seek};

use super::dto::{ImportPreview, Manifest};
use super::import::preview_from_manifest;
use crate::error::{CoreError, Result};

/// Read + parse `manifest.json` from an open archive; a missing entry is a
/// "not a valid .lxproj file" error.
pub(super) fn read_manifest<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    label: &str,
) -> Result<Manifest> {
    let mut entry = archive.by_name("manifest.json").map_err(|_| {
        CoreError::BadRequest(format!(
            "{label} is not a valid .lxproj file: manifest.json missing"
        ))
    })?;
    let mut buf = Vec::new();
    // A corrupt or malformed manifest is bad input, not a server fault.
    entry
        .read_to_end(&mut buf)
        .map_err(|e| CoreError::BadRequest(e.to_string()))?;
    serde_json::from_slice(&buf)
        .map_err(|e| CoreError::BadRequest(format!("{label} manifest.json: {e}")))
}

/// Open `.lxproj` bytes; bytes that aren't a zip are a 400.
pub(super) fn open_archive(bytes: &[u8]) -> Result<zip::ZipArchive<Cursor<&[u8]>>> {
    zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| CoreError::BadRequest(e.to_string()))
}

/// Parse `.lxproj` bytes and return a preview without touching the DB.
pub fn preview_import(bytes: &[u8]) -> Result<ImportPreview> {
    let mut archive = open_archive(bytes)?;
    let manifest = read_manifest(&mut archive, "archive")?;
    Ok(preview_from_manifest(&manifest))
}

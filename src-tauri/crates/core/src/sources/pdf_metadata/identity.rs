//! The deterministic `local:<sha256(bytes)[:16 hex]>` source id.

use crate::models::local_source_id;
use sha2::{Digest, Sha256};

pub(crate) fn pdf_source_id(bytes: &[u8]) -> String {
    local_source_id(&sha256(bytes)[..16])
}

/// In lowercase hex.
pub(crate) fn sha256(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_known_vector() {
        // sha256("") = e3b0c442...; pdf id keeps the first 16 hex chars.
        assert_eq!(&pdf_source_id(b"")[..22], "local:e3b0c44298fc1c14");
        assert_eq!(
            pdf_source_id(b"stable pdf bytes"),
            // sha256("stable pdf bytes")[:16]
            format!("local:{}", &sha256(b"stable pdf bytes")[..16])
        );
    }
}

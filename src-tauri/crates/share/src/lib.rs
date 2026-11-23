//! linxiv-share: the p2p transport over core's share documents
//! ([`linxiv_core::share_doc`], re-exported here).

mod transport;

pub use linxiv_core::service::export_import::valid_share_id;
pub use linxiv_core::share_doc::*;
pub use linxiv_p2p::CustomRelay;
#[cfg(feature = "sync-beelay")]
pub use transport::{
    doc_admin_marker, doc_member_meta, doc_presence, member_id_from_hex, member_id_hex,
    E2eeSyncOutcome, MemberId, ProjectInvite, Role,
};
pub use transport::{ShareNode, ShareTicket, ALPN};

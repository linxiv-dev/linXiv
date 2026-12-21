//! Service layer — orchestration between the surfaces and storage.

// Every file here is a module, listed by build.rs.
include!("../service.mods.rs");

// rustfmt can't see through `include!`.
#[cfg(rustfmt)]
#[path = "../service.mods.rs"]
mod listed;

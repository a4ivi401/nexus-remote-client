//! Nexus Remote client core: identity, transport, host and viewer sessions,
//! LAN discovery and Wake-on-LAN. UI-agnostic.
#![forbid(unsafe_code)]

pub mod audit;
pub mod config;
pub mod discovery;
pub mod host;
pub mod keystore;
pub mod lockout;
pub mod media;
pub mod node;
pub mod rendezvous;
pub mod viewer;
pub mod wakeup;
pub mod wol;

pub use nexus_proto as proto;
pub use nexus_proto::tls;

pub mod identity {
    pub use nexus_proto::tls::Identity;
}

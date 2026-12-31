//! A modern, simple TCP tunnel in Rust that exposes local ports to a remote
//! server, bypassing standard NAT connection firewalls.
//!
//! This is the library crate documentation. If you're looking for usage
//! information about the binary, see the command below.
//!
//! ```shell
//! $ bore help
//! ```
//!
//! There are two components to the crate, offering implementations of the
//! server network daemon and client local forwarding proxy. Both are public
//! members and can be run programmatically with a Tokio 1.0 runtime.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

/// Full version string of this build: `"<semver> - <branch> - <sha8>"`.
///
/// Defined in the library, not the binary, because the admin API reports it
/// (`/admin/api/v1/config`, field `server_version`). A measurement campaign
/// that cannot name the build it was taken against is not evidence, and an
/// operator asking "which build is my server running?" should not have to
/// have shell access to the container to find out.
pub const FULL_VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " - ",
    env!("GIT_BRANCH"),
    " - ",
    env!("GIT_SHA_SHORT"),
);

mod adaptive_nat;
pub mod admin;
pub mod admin_api;
pub mod admin_http;
pub mod admin_views;
pub mod auth;
pub mod basicauth;
pub mod certinfo;
pub mod client;
pub mod edge;
pub mod fast_link;
pub mod fdlimit;
pub mod firewall;
pub mod holepunch;
mod http_framing;
mod http_inject;
mod http_requests;
pub mod last_day;
mod limits;
pub mod liveness;
pub mod mux;
pub mod pool;
#[cfg(feature = "udp")]
pub mod portmap;
mod preauth;
pub mod prefixed;
pub mod reconnect;
pub mod secret;
pub mod server;
pub mod shared;
pub mod ssh_jump;
#[cfg(feature = "ssh-gateway")]
pub mod sshgw;
#[cfg(feature = "ssh-gateway")]
pub mod sshgw_auth;
pub mod transfer;
pub mod transfer_link;
#[doc(hidden)]
pub mod transfer_link_cli;
pub mod transport;
pub mod udp_diagnostic;
pub mod vhost;
#[cfg(all(
    feature = "vpn",
    any(
        target_os = "linux",
        target_os = "macos",
        target_os = "windows",
        target_os = "android"
    )
))]
pub mod vpn;
#[cfg(feature = "vpn")]
pub mod vpn_server;
pub mod web_transfer;
#[doc(hidden)]
pub mod web_transfer_cli;
pub mod web_transfer_http;
pub mod web_transfer_protocol;
pub mod weblog;

//! The web application firewall: the rules AWS WAF turns on by default, on the
//! requests of a vhost.

pub mod catalog;
#[rustfmt::skip]
mod crs;
mod decode;
mod engine;
mod hints;
mod inspect;
mod urls;

pub(super) use crs::VERSION as PATTERNS_VERSION;
pub(super) use inspect::{BodyOf, Checks, Finding, BODY_WINDOW};

#[cfg(test)]
mod tests;

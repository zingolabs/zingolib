//! URI-encapsulated payments. A payment is an amount of ZEC held by a
//! one-account wallet whose only spending secret travels inside a URI, so
//! whoever holds the URI can take the funds.
//!
//! [`uri`] encodes and decodes the payment URI. [`wallet`] derives the
//! payment wallet and its address from a decoded URI.

pub mod uri;
pub mod wallet;

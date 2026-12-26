//! The version-specific host layer.
//!
//! Every generated type belongs to one plugin API version, so the adapters, the
//! host imports and their bindings live in one tree per version:
//!
//! - [`v8`] drives `hearthsound:plugin@0.8.0`, the current package in `wit/`;
//! - [`v7`] drives the frozen `hearthsound:plugin@0.7.0` package in
//!   `wit/since_v0.7/`;
//! - [`v6`] drives the frozen `hearthsound:plugin@0.6.0` package in
//!   `wit/since_v0.6/`;
//! - [`v5`] drives the frozen `hearthsound:plugin@0.5.0` package in
//!   `wit/since_v0.5/`;
//! - [`v4`] drives the frozen `hearthsound:plugin@0.4.0` package in
//!   `wit/since_v0.4/`.
//!
//! Everything that enforces policy stays in the shared modules: the store pool,
//! the permission checks inside the imports, the process table, the file grants
//! and the manifest rules. A fix there therefore applies to every hosted
//! version, and only a change to the interfaces themselves reaches this
//! directory.

pub(crate) mod v4;
pub(crate) mod v5;
pub(crate) mod v6;
pub(crate) mod v7;
pub(crate) mod v8;

//! The kernel's library interface: the operations, one implementation
//! each, that every interface (the CLI, MCP, `serve`, and a program that
//! links this crate) reaches through one registry.
//!
//! A host keeps one [`Kernel`] and opens each [`Graph`] by its exact root.

#![deny(dead_code, unused)]

pub mod agents;
pub mod backup;
mod call;
pub mod caller;
pub mod chain;
pub mod changes;
pub mod code_main;
pub mod config;
pub mod context;
#[doc(hidden)]
pub mod credentials;
pub mod derived;
pub mod doctor;
pub mod entries;
pub mod envelope;
pub mod events;
pub mod export_receipt;
pub mod foreign;
pub mod git_env;
pub mod goals;
pub mod graph_ref;
pub mod graph_repair;
pub mod graph_sync;
pub mod graph_write;
pub mod guard;
pub mod hook;
pub mod host;
pub mod init;
pub mod kernel;
pub mod leases;
pub mod mail;
pub mod mcp;
pub mod migrate;
#[doc(hidden)]
pub mod migration_fs;
#[doc(hidden)]
pub mod op;
pub mod pack;
pub mod place;
pub mod queue;
pub mod record;
pub mod records;
#[doc(hidden)]
pub mod redact;
pub mod registry;
pub mod requirements;
pub mod scratch;
pub mod search;
pub mod serve;
pub mod session;
pub mod settled;
pub mod setup;
pub mod shown;
pub mod skills;
pub mod source;
pub mod store;
pub mod sub;
#[cfg(test)]
mod time;
pub mod validate;
pub mod view;
pub mod wake;
pub mod walks;
pub mod work;

pub use call::{Call, CallInputs, take_process_side_file_warnings, unidentified_person_refusal};
pub use kernel::{
    FilesLock, Folder, GRAPH_FORMAT, Graph, Kernel, MAIL_SCHEMA_VERSION, Mode, OpenOptions,
    Options, STORE_SCHEMA_VERSION, StoreVersions, VERSION,
};
pub use mdkg_coord_sqlite::Upgrade;
pub use mdkg_format::{Code, Diagnostic, actor};
pub use mdkg_graph::{ErrorKind, GraphError};
pub use mdkg_ops::{Caller, GraphRef, OpSpec, Report, Request, Scope, Transport, When};
pub use registry::{OPS, find, served};
pub use sub::{Item, Stopper, Subscription};

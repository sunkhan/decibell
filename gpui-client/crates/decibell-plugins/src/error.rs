//! Error types for the Decibell plugin runtime and host services.

use std::fmt;

#[derive(Debug)]
pub enum PluginError {
    Manifest(String),
    InvalidId(String),
    Archive(String),
    CapabilityDenied(String),
    StorageQuota(String),
    PathEscape(String),
    HttpFetch(String),
    Ingest(String),
    Wasm(String),
    Io(String),
}

impl fmt::Display for PluginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PluginError::Manifest(m) => write!(f, "manifest error: {m}"),
            PluginError::InvalidId(id) => write!(f, "invalid plugin id: {id}"),
            PluginError::Archive(m) => write!(f, "archive error: {m}"),
            PluginError::CapabilityDenied(m) => write!(f, "capability denied: {m}"),
            PluginError::StorageQuota(m) => write!(f, "storage quota exceeded: {m}"),
            PluginError::PathEscape(m) => write!(f, "path escapes allowed root: {m}"),
            PluginError::HttpFetch(m) => write!(f, "http fetch error: {m}"),
            PluginError::Ingest(m) => write!(f, "local ingest error: {m}"),
            PluginError::Wasm(m) => write!(f, "wasm runtime error: {m}"),
            PluginError::Io(m) => write!(f, "io error: {m}"),
        }
    }
}

impl std::error::Error for PluginError {}

impl From<std::io::Error> for PluginError {
    fn from(err: std::io::Error) -> Self {
        PluginError::Io(err.to_string())
    }
}

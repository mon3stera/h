mod client;
mod config;
mod model;
mod plugin;
mod runtime;
mod stdio;

pub use client::Client;
pub use config::{Config, Server};
pub use model::{Output, Tool};
pub use plugin::McpPlugin;
pub use runtime::Runtime;
pub use stdio::Stdio;

#[cfg(test)]
mod tests;

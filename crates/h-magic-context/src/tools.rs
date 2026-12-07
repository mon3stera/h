//! Tools registered by `h-magic-context` into `h-core`'s [`ToolSink`].

pub mod memory;

pub use memory::{
    CtxDeletePresenter, CtxDeleteTool, CtxMemoryPresenter, CtxMemoryTool, CtxSearchPresenter,
    CtxSearchTool,
};

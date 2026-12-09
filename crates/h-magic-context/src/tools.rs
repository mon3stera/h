//! Tools registered by `h-magic-context` into `h-core`'s [`ToolSink`].

pub mod memory;
pub mod paragraph;

pub use memory::{
    CtxDeletePresenter, CtxDeleteTool, CtxMemoryPresenter, CtxMemoryTool, CtxSearchPresenter,
    CtxSearchTool,
};
pub use paragraph::{
    CtxExpandPresenter, CtxExpandTool, CtxReducePresenter, CtxReduceTool, ParagraphSpec,
    parse_paragraph_spec,
};

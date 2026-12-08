//! History item types: the [`Message`] variants a context records, and the
//! provider-native web [`Search`] items with their view-facing projection.

use serde::{Deserialize, Serialize};

use crate::{
    input::{Image, UserInput},
    model::Compaction,
    tool::Summary,
};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum SearchStatus {
    Running,
    Succeeded,
    Failed,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SearchSource {
    url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    title: Option<String>,
}

impl SearchSource {
    pub fn new(url: impl Into<String>, title: Option<String>) -> Self {
        Self {
            url: url.into(),
            title,
        }
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum SearchAction {
    Query {
        query: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sources: Vec<SearchSource>,
    },
    Open {
        url: Option<String>,
    },
    Find {
        url: String,
        pattern: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Search {
    id: String,
    status: SearchStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    action: Option<SearchAction>,
    /// Opaque provider-native search item. Only the originating provider is
    /// expected to deserialize and replay these bytes.
    state: Vec<u8>,
}

impl Search {
    pub fn new(
        id: impl Into<String>,
        status: SearchStatus,
        action: Option<SearchAction>,
        state: Vec<u8>,
    ) -> Self {
        Self {
            id: id.into(),
            status,
            action,
            state,
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn status(&self) -> SearchStatus {
        self.status
    }

    pub fn action(&self) -> Option<&SearchAction> {
        self.action.as_ref()
    }

    pub fn state(&self) -> &[u8] {
        &self.state
    }
}

/// The view-facing projection of a [`Search`]: everything a UI can render,
/// with none of the provider-native replay bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SearchView {
    id: String,
    status: SearchStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    action: Option<SearchAction>,
}

impl SearchView {
    pub fn new(id: impl Into<String>, status: SearchStatus, action: Option<SearchAction>) -> Self {
        Self {
            id: id.into(),
            status,
            action,
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn status(&self) -> SearchStatus {
        self.status
    }

    pub fn action(&self) -> Option<&SearchAction> {
        self.action.as_ref()
    }
}

impl From<&Search> for SearchView {
    fn from(search: &Search) -> Self {
        Self::new(
            search.id().to_owned(),
            search.status(),
            search.action().cloned(),
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Message {
    System(String),
    User(UserInput),
    Assistant(String),
    /// Opaque provider-native reasoning item. Only the originating provider is
    /// expected to deserialize and replay these bytes.
    Reasoning(Vec<u8>),
    Search(Search),
    Compaction(Compaction),
    ToolCallResult {
        call_id: String,
        output: String,
        #[serde(default)]
        summary: Option<Summary>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<Image>,
    },
    ToolCall {
        call_id: String,
        name: String,
        arguments: String,
    },
}

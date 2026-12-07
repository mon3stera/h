//! Optional HTTP clients for OpenAI-compatible embeddings and standard
//! `/v1/rerank` rerankers, behind traits so tests can substitute doubles.

use std::time::Duration;

use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::config::{EmbeddingConfig, RerankConfig};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

#[async_trait::async_trait]
pub trait Embedder: Send + Sync + 'static {
    fn model(&self) -> &str;
    fn dimensions(&self) -> usize;
    async fn embed(&self, text: &str) -> anyhow::Result<Vec<f32>>;
}

#[async_trait::async_trait]
pub trait Reranker: Send + Sync + 'static {
    /// Returns `(document_index, relevance_score)` sorted descending.
    async fn rerank(
        &self,
        query: &str,
        documents: &[String],
        top_n: usize,
    ) -> anyhow::Result<Vec<(usize, f64)>>;
}

pub struct HttpEmbedder {
    client: Client,
    endpoint: String,
    api_key: String,
    model: String,
    dimensions: usize,
}

impl HttpEmbedder {
    pub fn from_config(config: &EmbeddingConfig) -> anyhow::Result<Self> {
        let client = Client::builder().timeout(REQUEST_TIMEOUT).build()?;
        let base = config.base_url.trim_end_matches('/');
        let endpoint = if base.ends_with("/embeddings") {
            base.to_owned()
        } else {
            format!("{base}/embeddings")
        };

        Ok(Self {
            client,
            endpoint,
            api_key: config.api_key.clone(),
            model: config.model.clone(),
            dimensions: config.dimensions,
        })
    }
}

#[derive(Serialize)]
struct EmbeddingRequest<'a> {
    model: &'a str,
    input: &'a str,
    dimensions: usize,
}

#[derive(Deserialize)]
struct EmbeddingResponse {
    data: Vec<EmbeddingItem>,
}

#[derive(Deserialize)]
struct EmbeddingItem {
    embedding: Vec<f32>,
}

#[async_trait::async_trait]
impl Embedder for HttpEmbedder {
    fn model(&self) -> &str {
        &self.model
    }

    fn dimensions(&self) -> usize {
        self.dimensions
    }

    async fn embed(&self, text: &str) -> anyhow::Result<Vec<f32>> {
        let response = self
            .client
            .post(&self.endpoint)
            .bearer_auth(&self.api_key)
            .json(&EmbeddingRequest {
                model: &self.model,
                input: text,
                dimensions: self.dimensions,
            })
            .send()
            .await?
            .error_for_status()?
            .json::<EmbeddingResponse>()
            .await?;

        let vector = response
            .data
            .into_iter()
            .next()
            .map(|item| item.embedding)
            .ok_or_else(|| anyhow::anyhow!("embedding response contained no vectors"))?;

        anyhow::ensure!(
            vector.len() == self.dimensions,
            "embedding dimension mismatch: expected {}, got {}",
            self.dimensions,
            vector.len()
        );

        Ok(vector)
    }
}

pub struct HttpReranker {
    client: Client,
    endpoint: String,
    api_key: String,
    model: String,
    default_top_n: usize,
}

impl HttpReranker {
    pub fn from_config(config: &RerankConfig) -> anyhow::Result<Self> {
        let client = Client::builder().timeout(REQUEST_TIMEOUT).build()?;
        let base = config.base_url.trim_end_matches('/');
        let endpoint = if base.ends_with("/rerank") {
            base.to_owned()
        } else {
            format!("{base}/rerank")
        };

        Ok(Self {
            client,
            endpoint,
            api_key: config.api_key.clone(),
            model: config.model.clone(),
            default_top_n: config.top_n,
        })
    }
}

#[derive(Serialize)]
struct RerankRequest<'a> {
    model: &'a str,
    query: &'a str,
    documents: &'a [String],
    top_n: usize,
}

#[derive(Deserialize)]
struct RerankResponse {
    results: Vec<RerankItem>,
}

#[derive(Deserialize)]
struct RerankItem {
    index: usize,
    relevance_score: f64,
}

#[async_trait::async_trait]
impl Reranker for HttpReranker {
    async fn rerank(
        &self,
        query: &str,
        documents: &[String],
        top_n: usize,
    ) -> anyhow::Result<Vec<(usize, f64)>> {
        if documents.is_empty() {
            return Ok(Vec::new());
        }

        let top_n = top_n
            .min(self.default_top_n.max(top_n))
            .min(documents.len());
        let response = self
            .client
            .post(&self.endpoint)
            .bearer_auth(&self.api_key)
            .json(&RerankRequest {
                model: &self.model,
                query,
                documents,
                top_n,
            })
            .send()
            .await?
            .error_for_status()?
            .json::<RerankResponse>()
            .await?;

        let mut ranked = response
            .results
            .into_iter()
            .filter(|item| item.index < documents.len())
            .map(|item| (item.index, item.relevance_score))
            .collect::<Vec<_>>();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1));

        Ok(ranked)
    }
}

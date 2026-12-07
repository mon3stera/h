//! Tests for the OpenAI provider, grouped by topic. Shared helpers live here.

use super::*;
use crate::{config::ReasoningEffort, provider::Provider};
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

mod compact;
mod config;
mod convert;
mod tool_schema;

async fn read_request(stream: &mut TcpStream) -> (String, Value) {
    let mut request = Vec::new();

    let (header_end, content_len) = loop {
        let mut chunk = [0; 4_096];
        let len = stream.read(&mut chunk).await.unwrap();
        assert!(len > 0, "the client closed before sending HTTP headers");
        request.extend_from_slice(&chunk[..len]);

        let Some(header_end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") else {
            continue;
        };
        let headers = str::from_utf8(&request[..header_end]).unwrap();
        let content_len = headers
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(str::trim)
                    .and_then(|len| len.parse::<usize>().ok())
            })
            .unwrap_or_default();

        break (header_end, content_len);
    };

    let body_start = header_end + 4;
    while request.len() < body_start + content_len {
        let mut chunk = [0; 4_096];
        let len = stream.read(&mut chunk).await.unwrap();
        assert!(len > 0, "the client closed before sending the HTTP body");
        request.extend_from_slice(&chunk[..len]);
    }

    let headers = str::from_utf8(&request[..header_end]).unwrap();
    let path = headers
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .to_owned();
    let body = serde_json::from_slice(&request[body_start..body_start + content_len]).unwrap();

    (path, body)
}

async fn respond(stream: &mut TcpStream, status: &str, body: Value) {
    let body = body.to_string();
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    );

    stream.write_all(response.as_bytes()).await.unwrap();
}

fn provider(reasoning_effort: ReasoningEffort) -> OpenAIProvider {
    OpenAIProvider::from_config(OpenAIProviderConfig::new(
        "https://example.com",
        "secret",
        "gpt-5.6-sol",
        reasoning_effort,
    ))
}

//! Conversion of conversation messages into Anthropic system and message
//! content blocks.

use anthropic_rust_sdk::{ContentBlockParam, MessageContent, MessageParam, Role};
use serde_json::{Value, json};

use super::StoredCompaction;
use crate::{
    context::{Message, Search},
    input::{InputPart, UserInput},
};

pub(super) fn conversation(
    input: &[Message],
) -> anyhow::Result<(Vec<ContentBlockParam>, Vec<MessageParam>)> {
    let mut system = Vec::new();
    let mut messages = Vec::new();

    for message in input {
        match message {
            Message::System(text) => system.push(ContentBlockParam::text(text)),
            Message::User(input) => append(&mut messages, Role::User, user_blocks(input)),
            Message::Assistant(text) => append(
                &mut messages,
                Role::Assistant,
                vec![ContentBlockParam::text(text)],
            ),
            Message::Reasoning(state) => append(
                &mut messages,
                Role::Assistant,
                vec![native_block(state, "reasoning")?],
            ),
            Message::Search(search) => append(
                &mut messages,
                Role::Assistant,
                native_search_blocks(search)?,
            ),
            Message::Compaction(compaction) => {
                let stored = serde_json::from_slice::<StoredCompaction>(compaction.state())?;
                if stored.protocol != "anthropic" {
                    anyhow::bail!("stored compaction belongs to another provider")
                }

                for message in stored.messages {
                    let MessageContent::Blocks(blocks) = message.content else {
                        anyhow::bail!("stored Anthropic compaction must use content blocks")
                    };

                    append(&mut messages, message.role, blocks);
                }
            }
            Message::ToolCall {
                call_id,
                name,
                arguments,
            } => {
                let input = serde_json::from_str::<Value>(arguments)?;
                append(
                    &mut messages,
                    Role::Assistant,
                    vec![block(
                        "tool_use",
                        json!({
                            "id": call_id,
                            "name": name,
                            "input": input,
                        }),
                    )],
                );
            }
            Message::ToolCallResult {
                call_id,
                output,
                images,
                ..
            } => {
                let content = if images.is_empty() {
                    json!(output)
                } else {
                    let mut blocks = Vec::with_capacity(1 + images.len());
                    if !output.is_empty() {
                        blocks.push(json!({
                            "type": "text",
                            "text": output,
                        }));
                    }
                    for image in images {
                        blocks.push(json!({
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": image.media_type(),
                                "data": image.encoded(),
                            },
                        }));
                    }
                    json!(blocks)
                };

                append(
                    &mut messages,
                    Role::User,
                    vec![block(
                        "tool_result",
                        json!({
                            "tool_use_id": call_id,
                            "content": content,
                        }),
                    )],
                )
            }
        }
    }

    Ok((system, messages))
}

fn append(messages: &mut Vec<MessageParam>, role: Role, blocks: Vec<ContentBlockParam>) {
    if blocks.is_empty() {
        return;
    }

    if let Some(last) = messages.last_mut()
        && last.role == role
        && let MessageContent::Blocks(content) = &mut last.content
    {
        content.extend(blocks);
        return;
    }

    messages.push(MessageParam {
        role,
        content: MessageContent::Blocks(blocks),
    });
}

fn user_blocks(input: &UserInput) -> Vec<ContentBlockParam> {
    let mut blocks = Vec::with_capacity(input.parts().len() * 2);
    let mut image_index = 0_usize;

    for part in input.parts() {
        match part {
            InputPart::Text(text) if !text.is_empty() => {
                blocks.push(ContentBlockParam::text(text));
            }
            InputPart::Text(_) => {}
            InputPart::Image(image) => {
                image_index += 1;
                blocks.push(ContentBlockParam::text(format!("[Image {image_index}]")));
                blocks.push(block(
                    "image",
                    json!({
                        "source": {
                            "type": "base64",
                            "media_type": image.media_type(),
                            "data": image.encoded(),
                        },
                    }),
                ));
            }
        }
    }

    blocks
}

fn native_block(state: &[u8], kind: &str) -> anyhow::Result<ContentBlockParam> {
    let block = serde_json::from_slice::<ContentBlockParam>(state)?;
    let supported = match kind {
        "reasoning" => matches!(block.block_type.as_str(), "thinking" | "redacted_thinking"),
        _ => false,
    };

    if !supported {
        anyhow::bail!("stored {kind} state belongs to another provider")
    }

    Ok(block)
}

fn native_search_blocks(search: &Search) -> anyhow::Result<Vec<ContentBlockParam>> {
    let blocks = serde_json::from_slice::<Vec<ContentBlockParam>>(search.state())?;
    let valid = matches!(
        blocks.as_slice(),
        [request, result]
            if request.block_type == "server_tool_use"
                && result.block_type == "web_search_tool_result"
    );

    if !valid {
        anyhow::bail!("stored search state belongs to another provider")
    }

    Ok(blocks)
}

fn block(block_type: &str, fields: Value) -> ContentBlockParam {
    ContentBlockParam {
        block_type: block_type.to_owned(),
        fields,
    }
}

pub(super) fn redact_images(value: &mut Value) -> usize {
    match value {
        Value::Array(values) => values.iter_mut().map(redact_images).sum(),
        Value::Object(object) => {
            let is_image = object.get("type").and_then(Value::as_str) == Some("image");

            if is_image
                && let Some(data) = object
                    .get_mut("source")
                    .and_then(Value::as_object_mut)
                    .and_then(|source| source.get_mut("data"))
            {
                *data = Value::String("[image data]".to_owned());
            }

            usize::from(is_image) + object.values_mut().map(redact_images).sum::<usize>()
        }
        _ => 0,
    }
}

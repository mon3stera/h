use std::path::Path;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::fs;

use crate::input::{Image, MAX_IMAGE_BYTES};

use super::{
    DisplayBlock, Presentation, Presenter, Summary, ToolCall, ToolCallOutcome, ToolCallResult,
    ToolCallStatus, ToolOutput, TypedTool,
};

const SUMMARY_VERSION: u32 = 1;
pub const DEFAULT_IMAGE_ROWS: u16 = 14;
pub const MIN_IMAGE_ROWS: u16 = 4;
pub const MAX_IMAGE_ROWS: u16 = 40;

#[derive(Clone, Deserialize, JsonSchema)]
pub struct DisplayImageToolArgs {
    /// Local path to the image file to display (PNG, JPEG, WebP, or GIF; supports `~`).
    pub path: String,
    /// Optional short caption displayed underneath the image.
    #[serde(default)]
    pub caption: Option<String>,
    /// Optional maximum height in terminal rows (default 14, clamped to 4..=40).
    #[serde(default)]
    pub max_rows: Option<u16>,
}

#[derive(Debug, Serialize)]
pub struct DisplayImageToolOutput {
    pub path: String,
    pub media_type: String,
    pub width: u32,
    pub height: u32,
    pub bytes: usize,
    pub max_rows: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
}

#[derive(Deserialize)]
struct DisplayImageSummary {
    path: String,
    width: u32,
    height: u32,
}

pub struct DisplayImageTool;

#[async_trait::async_trait]
impl TypedTool for DisplayImageTool {
    type Arguments = DisplayImageToolArgs;
    type Output = DisplayImageToolOutput;

    fn name(&self) -> &'static str {
        "display_image"
    }

    fn description(&self) -> &'static str {
        "Display a local image file (PNG, JPEG, WebP, or GIF) inline in the user's terminal. Use this when showing plots, screenshots, diagrams, or generated images to the user."
    }

    async fn call(&self, arguments: Self::Arguments) -> anyhow::Result<ToolOutput<Self::Output>> {
        let expanded = shellexpand::tilde(arguments.path.trim()).into_owned();
        anyhow::ensure!(!expanded.is_empty(), "image path must not be empty");

        let canonical = fs::canonicalize(Path::new(&expanded))
            .await
            .map_err(|error| anyhow::anyhow!("cannot access image {expanded:?}: {error}"))?;
        let metadata = fs::metadata(&canonical).await?;
        anyhow::ensure!(
            metadata.is_file(),
            "image path is not a regular file: {}",
            canonical.display()
        );
        anyhow::ensure!(
            metadata.len() <= MAX_IMAGE_BYTES as u64,
            "image is {} bytes, exceeding the {} byte limit",
            metadata.len(),
            MAX_IMAGE_BYTES
        );

        let bytes = fs::read(&canonical).await?;
        let image = Image::from_bytes(&bytes)?.ok_or_else(|| {
            anyhow::anyhow!(
                "unsupported or unrecognized image format (expected PNG, JPEG, WebP, or GIF): {}",
                canonical.display()
            )
        })?;
        let resolved_path = canonical.to_string_lossy().into_owned();
        let max_rows = arguments
            .max_rows
            .unwrap_or(DEFAULT_IMAGE_ROWS)
            .clamp(MIN_IMAGE_ROWS, MAX_IMAGE_ROWS);
        let caption = arguments
            .caption
            .map(|c| c.trim().to_owned())
            .filter(|c| !c.is_empty());

        let summary = Summary::new(
            SUMMARY_VERSION,
            json!({
                "path": resolved_path,
                "width": image.width(),
                "height": image.height(),
            }),
        );

        Ok(ToolOutput::new(DisplayImageToolOutput {
            path: resolved_path,
            media_type: image.media_type().to_owned(),
            width: image.width(),
            height: image.height(),
            bytes: image.bytes().len(),
            max_rows,
            caption,
        })
        .with_summary(summary))
    }

    fn compact(&self, summary: &Summary) -> anyhow::Result<Option<String>> {
        let info = summary.deserialize::<DisplayImageSummary>(SUMMARY_VERSION)?;
        Ok(Some(format!(
            "Displayed image {} ({}x{}).",
            info.path, info.width, info.height
        )))
    }
}

pub struct DisplayImagePresenter;

impl Presenter for DisplayImagePresenter {
    fn running(&self, call: &ToolCall) -> Presentation {
        let path = call
            .arguments
            .get("path")
            .and_then(Value::as_str)
            .map(str::to_owned);

        Presentation {
            call_id: call.id.clone(),
            name: "DisplayImage".to_owned(),
            label: "built-in".to_owned(),
            target: path,
            status: ToolCallStatus::Running,
            blocks: Vec::new(),
            detail_blocks: Vec::new(),
        }
    }

    fn completed(&self, call: &ToolCall, result: &ToolCallResult) -> Presentation {
        let arg_path = call
            .arguments
            .get("path")
            .and_then(Value::as_str)
            .map(str::to_owned);

        let (status, blocks, detail_blocks) = match &result.outcome {
            ToolCallOutcome::Success(output) => {
                let path = output
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| arg_path.clone())
                    .unwrap_or_default();
                let media_type = output
                    .get("media_type")
                    .and_then(Value::as_str)
                    .unwrap_or("image");
                let width = output
                    .get("width")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let height = output
                    .get("height")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let bytes = output.get("bytes").and_then(Value::as_u64).unwrap_or(0);
                let max_rows = output
                    .get("max_rows")
                    .and_then(Value::as_u64)
                    .and_then(|v| u16::try_from(v).ok())
                    .unwrap_or(DEFAULT_IMAGE_ROWS)
                    .clamp(MIN_IMAGE_ROWS, MAX_IMAGE_ROWS);
                let caption = output
                    .get("caption")
                    .and_then(Value::as_str)
                    .map(str::to_owned);

                let blocks = vec![DisplayBlock::Image {
                    path,
                    caption,
                    width,
                    height,
                    max_rows,
                }];
                let detail_blocks = vec![DisplayBlock::Summary(format!(
                    "Image: {media_type} {width}x{height} ({})",
                    format_byte_size(bytes)
                ))];
                (ToolCallStatus::Succeeded, blocks, detail_blocks)
            }
            ToolCallOutcome::Failure { message } => (
                ToolCallStatus::Failed {
                    message: message.clone(),
                },
                vec![DisplayBlock::Summary("Failed to display image".to_owned())],
                Vec::new(),
            ),
        };

        Presentation {
            call_id: call.id.clone(),
            name: "DisplayImage".to_owned(),
            label: "built-in".to_owned(),
            target: arg_path,
            status,
            blocks,
            detail_blocks,
        }
    }
}

fn format_byte_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::ToolCallId;

    // Minimal valid 1x1 transparent PNG.
    const TINY_PNG: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, b'I', b'D', b'A', b'T', 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, b'I',
        b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
    ];

    #[tokio::test]
    async fn display_image_validates_png_clamps_rows_and_emits_image_block() {
        let dir = std::env::temp_dir().join(format!("h-display-img-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sample.png");
        std::fs::write(&file, TINY_PNG).unwrap();

        let out = DisplayImageTool
            .call(DisplayImageToolArgs {
                path: file.to_string_lossy().into_owned(),
                caption: Some("  Loss curve  ".to_owned()),
                max_rows: Some(99),
            })
            .await
            .unwrap();

        assert_eq!(out.value().media_type, "image/png");
        assert_eq!(out.value().width, 1);
        assert_eq!(out.value().height, 1);
        assert_eq!(out.value().max_rows, MAX_IMAGE_ROWS);
        assert_eq!(out.value().caption.as_deref(), Some("Loss curve"));

        let summary = out.summary().expect("summary present");
        let compacted = DisplayImageTool.compact(summary).unwrap().unwrap();
        assert!(compacted.contains("(1x1)"));

        let call = ToolCall::new(
            ToolCallId::from("call-img"),
            "display_image",
            json!({ "path": file.to_string_lossy() }),
        );
        let result = ToolCallResult::success(
            call.id.clone(),
            serde_json::to_value(out.value()).unwrap(),
        );
        let pres = DisplayImagePresenter.completed(&call, &result);
        assert_eq!(pres.name, "DisplayImage");
        assert!(matches!(
            pres.blocks.as_slice(),
            [DisplayBlock::Image {
                width: 1,
                height: 1,
                max_rows: MAX_IMAGE_ROWS,
                caption: Some(caption),
                ..
            }] if caption == "Loss curve"
        ));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn display_image_rejects_non_image_file() {
        let dir = std::env::temp_dir().join(format!("h-display-txt-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("notes.txt");
        std::fs::write(&file, b"plain text").unwrap();

        let err = DisplayImageTool
            .call(DisplayImageToolArgs {
                path: file.to_string_lossy().into_owned(),
                caption: None,
                max_rows: None,
            })
            .await
            .expect_err("non-image should fail");
        assert!(!err.to_string().is_empty());

        let _ = std::fs::remove_dir_all(dir);
    }
}

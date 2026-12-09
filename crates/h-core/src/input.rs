use std::sync::Arc;

use anyhow::ensure;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{
    Deserialize, Deserializer, Serialize, Serializer, de::Error as _, ser::SerializeStruct,
};

/// Images larger than this are rejected before they enter session history.
pub const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;

const SUPPORTED_MEDIA_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];

/// An encoded image attachment that can be archived and sent by any provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    media_type: Arc<str>,
    data: Arc<str>,
    width: u32,
    height: u32,
    bytes: usize,
}

impl Image {
    pub fn new(
        media_type: impl Into<String>,
        data: impl AsRef<[u8]>,
        width: u32,
        height: u32,
    ) -> anyhow::Result<Self> {
        let (media_type, data) = (media_type.into(), data.as_ref());

        validate_image(&media_type, data.len(), width, height)?;

        Ok(Self {
            media_type: Arc::from(media_type),
            data: Arc::from(STANDARD.encode(data)),
            width,
            height,
            bytes: data.len(),
        })
    }

    pub fn from_base64(
        media_type: String,
        data: String,
        width: u32,
        height: u32,
    ) -> anyhow::Result<Self> {
        let bytes = STANDARD
            .decode(&data)
            .map_err(|error| anyhow::anyhow!("invalid image data: {error}"))?;

        validate_image(&media_type, bytes.len(), width, height)?;

        Ok(Self {
            media_type: Arc::from(media_type),
            data: Arc::from(data),
            width,
            height,
            bytes: bytes.len(),
        })
    }

    /// Sniffs the leading bytes of a file and returns the matching image MIME
    /// type if it is one of the supported formats (PNG, JPEG, WebP, GIF).
    pub fn sniff_media_type(header: &[u8]) -> Option<&'static str> {
        if header.len() >= 8 && header[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
            return Some("image/png");
        }
        if header.len() >= 3 && header[..3] == [0xFF, 0xD8, 0xFF] {
            return Some("image/jpeg");
        }
        if header.len() >= 6 && (&header[..6] == b"GIF87a" || &header[..6] == b"GIF89a") {
            return Some("image/gif");
        }
        if header.len() >= 12 && &header[..4] == b"RIFF" && &header[8..12] == b"WEBP" {
            return Some("image/webp");
        }
        None
    }

    /// Parses raw image bytes into an [`Image`] if they match a supported image
    /// format. Returns `Ok(None)` when the bytes do not start with a known
    /// image signature.
    pub fn from_bytes(bytes: &[u8]) -> anyhow::Result<Option<Self>> {
        let Some(media_type) = Self::sniff_media_type(bytes) else {
            return Ok(None);
        };
        let (width, height) = image_dimensions(media_type, bytes)?;
        Ok(Some(Self::new(media_type, bytes, width, height)?))
    }

    pub fn media_type(&self) -> &str {
        &self.media_type
    }

    pub fn encoded(&self) -> &str {
        &self.data
    }

    pub fn bytes(&self) -> Vec<u8> {
        STANDARD
            .decode(self.data.as_bytes())
            .expect("stored image data was validated before construction")
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn byte_len(&self) -> usize {
        self.bytes
    }

    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.media_type, self.data)
    }

    /// Generic 32-by-32 patch estimate used for local context accounting.
    pub fn estimated_tokens(&self) -> usize {
        let columns = self.width.div_ceil(32) as usize;
        let rows = self.height.div_ceil(32) as usize;

        columns.saturating_mul(rows)
    }
}

fn image_dimensions(media_type: &str, bytes: &[u8]) -> anyhow::Result<(u32, u32)> {
    match media_type {
        "image/png" => png_dimensions(bytes),
        "image/gif" => gif_dimensions(bytes),
        "image/jpeg" => jpeg_dimensions(bytes),
        "image/webp" => webp_dimensions(bytes),
        other => anyhow::bail!("unsupported image media type: {other}"),
    }
}

fn png_dimensions(bytes: &[u8]) -> anyhow::Result<(u32, u32)> {
    ensure!(bytes.len() >= 24 && &bytes[12..16] == b"IHDR", "invalid PNG header");
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Ok((width, height))
}

fn gif_dimensions(bytes: &[u8]) -> anyhow::Result<(u32, u32)> {
    ensure!(bytes.len() >= 10, "invalid GIF header");
    let width = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
    let height = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
    Ok((width, height))
}

fn jpeg_dimensions(bytes: &[u8]) -> anyhow::Result<(u32, u32)> {
    let mut index = 2_usize;
    while index < bytes.len() {
        // Skip padding 0xFF bytes before marker code.
        while index < bytes.len() && bytes[index] != 0xFF {
            index += 1;
        }
        while index < bytes.len() && bytes[index] == 0xFF {
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        let marker = bytes[index];
        index += 1;

        // Standalone markers without length payload (RST0..RST7, SOI, EOI, TEM).
        if matches!(marker, 0x00 | 0x01 | 0xD0..=0xD9) {
            if marker == 0xD9 {
                break;
            }
            continue;
        }

        ensure!(index + 2 <= bytes.len(), "truncated JPEG segment");
        let length = usize::from(u16::from_be_bytes([bytes[index], bytes[index + 1]]));
        ensure!(length >= 2 && index + length <= bytes.len(), "invalid JPEG segment length");

        // Start Of Frame markers (baseline, extended, progressive, lossless, etc.)
        if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) {
            ensure!(length >= 7, "truncated JPEG SOF segment");
            let height = u32::from(u16::from_be_bytes([bytes[index + 3], bytes[index + 4]]));
            let width = u32::from(u16::from_be_bytes([bytes[index + 5], bytes[index + 6]]));
            return Ok((width, height));
        }

        index += length;
    }

    anyhow::bail!("could not locate JPEG frame dimensions")
}

fn webp_dimensions(bytes: &[u8]) -> anyhow::Result<(u32, u32)> {
    ensure!(bytes.len() >= 30, "invalid WebP header");
    match &bytes[12..16] {
        b"VP8 " => {
            // Lossy VP8 bitstream: 3-byte frame tag + 3-byte start code (0x9D 0x01 0x2A)
            ensure!(
                bytes[23] == 0x9D && bytes[24] == 0x01 && bytes[25] == 0x2A,
                "invalid VP8 start code"
            );
            let width = u32::from(u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF);
            let height = u32::from(u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF);
            Ok((width, height))
        }
        b"VP8L" => {
            // Lossless VP8L: signature byte 0x2F at offset 20, followed by 14-bit width-1 & height-1
            ensure!(bytes[20] == 0x2F, "invalid VP8L signature");
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            let width = (bits & 0x3FFF) + 1;
            let height = ((bits >> 14) & 0x3FFF) + 1;
            Ok((width, height))
        }
        b"VP8X" => {
            // Extended WebP: 24-bit little-endian (width - 1) at 24..27, (height - 1) at 27..30
            let width = u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]) + 1;
            let height = u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]) + 1;
            Ok((width, height))
        }
        _ => anyhow::bail!("unsupported WebP chunk header"),
    }
}

fn validate_image(media_type: &str, bytes: usize, width: u32, height: u32) -> anyhow::Result<()> {
    ensure!(
        SUPPORTED_MEDIA_TYPES.contains(&media_type),
        "unsupported image media type: {media_type}"
    );
    ensure!(bytes > 0, "image data is empty");
    ensure!(
        bytes <= MAX_IMAGE_BYTES,
        "image exceeds the {} byte limit",
        MAX_IMAGE_BYTES
    );
    ensure!(width > 0 && height > 0, "image dimensions must be nonzero");

    Ok(())
}

impl Serialize for Image {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut image = serializer.serialize_struct("Image", 4)?;

        image.serialize_field("media_type", self.media_type())?;
        image.serialize_field("data", self.encoded())?;
        image.serialize_field("width", &self.width)?;
        image.serialize_field("height", &self.height)?;
        image.end()
    }
}

impl<'de> Deserialize<'de> for Image {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct StoredImage {
            media_type: String,
            data: String,
            width: u32,
            height: u32,
        }

        let stored = StoredImage::deserialize(deserializer)?;

        Self::from_base64(stored.media_type, stored.data, stored.width, stored.height)
            .map_err(D::Error::custom)
    }
}

/// One ordered component of a user message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputPart {
    Text(String),
    Image(Image),
}

/// Provider-independent user input with ordered text and image parts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UserInput {
    parts: Vec<InputPart>,
}

impl UserInput {
    pub fn new(parts: Vec<InputPart>) -> Self {
        Self { parts }
    }

    pub fn from_text_and_images(text: String, images: Vec<Image>) -> Self {
        let mut parts = Vec::with_capacity(usize::from(!text.is_empty()) + images.len());

        if !text.is_empty() {
            parts.push(InputPart::Text(text));
        }
        parts.extend(images.into_iter().map(InputPart::Image));

        Self { parts }
    }

    pub fn parts(&self) -> &[InputPart] {
        &self.parts
    }

    pub fn images(&self) -> impl Iterator<Item = &Image> {
        self.parts.iter().filter_map(|part| match part {
            InputPart::Image(image) => Some(image),
            InputPart::Text(_) => None,
        })
    }

    pub fn image_count(&self) -> usize {
        self.images().count()
    }

    pub fn has_images(&self) -> bool {
        self.parts
            .iter()
            .any(|part| matches!(part, InputPart::Image(_)))
    }

    pub fn text(&self) -> String {
        self.parts
            .iter()
            .filter_map(|part| match part {
                InputPart::Text(text) => Some(text.as_str()),
                InputPart::Image(_) => None,
            })
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        !self.has_images() && self.text().trim().is_empty()
    }

    pub fn display(&self) -> String {
        let (text, image_count) = (self.text(), self.image_count());

        if image_count == 0 {
            return text;
        }

        let labels = (1..=image_count)
            .map(|index| format!("[Image {index}]"))
            .collect::<Vec<_>>()
            .join("  ");

        if text.trim().is_empty() {
            labels
        } else {
            format!("{text}\n\n{labels}")
        }
    }
}

impl From<String> for UserInput {
    fn from(text: String) -> Self {
        Self::new(vec![InputPart::Text(text)])
    }
}

impl From<&str> for UserInput {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

impl<'de> Deserialize<'de> for UserInput {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum StoredInput {
            Legacy(String),
            Structured { parts: Vec<InputPart> },
        }

        match StoredInput::deserialize(deserializer)? {
            StoredInput::Legacy(text) => Ok(text.into()),
            StoredInput::Structured { parts } => Ok(Self::new(parts)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image() -> Image {
        Image::new("image/png", [1, 2, 3], 64, 33).unwrap()
    }

    #[test]
    fn legacy_text_deserializes_as_structured_input() {
        let input = serde_json::from_str::<UserInput>(r#""old prompt""#).unwrap();

        assert_eq!(input, UserInput::from("old prompt"));
        assert_eq!(
            serde_json::to_value(input).unwrap()["parts"][0]["Text"],
            "old prompt"
        );
    }

    #[test]
    fn image_only_input_is_not_empty() {
        let input = UserInput::from_text_and_images(String::new(), vec![image()]);

        assert!(!input.is_empty());
        assert_eq!(input.display(), "[Image 1]");
    }

    #[test]
    fn image_round_trips_through_archive_json() {
        let input = UserInput::from_text_and_images("inspect".to_owned(), vec![image()]);
        let stored = serde_json::to_string(&input).unwrap();
        let restored = serde_json::from_str::<UserInput>(&stored).unwrap();

        assert_eq!(restored, input);
        assert_eq!(restored.images().next().unwrap().bytes(), [1, 2, 3]);
        assert_eq!(restored.display(), "inspect\n\n[Image 1]");
    }

    #[test]
    fn patch_estimate_rounds_both_dimensions_up() {
        assert_eq!(image().estimated_tokens(), 4);
    }

    #[test]
    fn from_bytes_parses_png_gif_jpeg_and_webp_dimensions() {
        // Minimal PNG header (8-byte signature + length + IHDR + width=320, height=240)
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend_from_slice(&13_u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&320_u32.to_be_bytes());
        png.extend_from_slice(&240_u32.to_be_bytes());
        let parsed_png = Image::from_bytes(&png).unwrap().unwrap();
        assert_eq!(parsed_png.media_type(), "image/png");
        assert_eq!((parsed_png.width(), parsed_png.height()), (320, 240));

        // Minimal GIF89a header (64x48)
        let mut gif = b"GIF89a".to_vec();
        gif.extend_from_slice(&64_u16.to_le_bytes());
        gif.extend_from_slice(&48_u16.to_le_bytes());
        let parsed_gif = Image::from_bytes(&gif).unwrap().unwrap();
        assert_eq!(parsed_gif.media_type(), "image/gif");
        assert_eq!((parsed_gif.width(), parsed_gif.height()), (64, 48));

        // Minimal JPEG with SOI + SOF0 (width=800, height=600)
        let jpeg = vec![
            0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x02, 0x58, 0x03, 0x20, 0x01, 0x01, 0x11,
            0x00, 0xFF, 0xD9,
        ];
        let parsed_jpeg = Image::from_bytes(&jpeg).unwrap().unwrap();
        assert_eq!(parsed_jpeg.media_type(), "image/jpeg");
        assert_eq!((parsed_jpeg.width(), parsed_jpeg.height()), (800, 600));

        // Minimal extended WebP (VP8X, width=1024, height=512)
        let mut webp = b"RIFF".to_vec();
        webp.extend_from_slice(&22_u32.to_le_bytes());
        webp.extend_from_slice(b"WEBPVP8X");
        webp.extend_from_slice(&10_u32.to_le_bytes());
        webp.extend_from_slice(&[0_u8; 4]);
        let w = (1024_u32 - 1).to_le_bytes();
        let h = (512_u32 - 1).to_le_bytes();
        webp.extend_from_slice(&w[..3]);
        webp.extend_from_slice(&h[..3]);
        let parsed_webp = Image::from_bytes(&webp).unwrap().unwrap();
        assert_eq!(parsed_webp.media_type(), "image/webp");
        assert_eq!((parsed_webp.width(), parsed_webp.height()), (1024, 512));

        // Plain text returns Ok(None)
        assert!(Image::from_bytes(b"hello world").unwrap().is_none());
    }
}

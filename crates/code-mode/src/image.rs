//! Inline images are validated at the JavaScript/IPC boundary, never by consumers.
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImageMediaType {
    #[serde(rename = "image/png")]
    Png,
    #[serde(rename = "image/jpeg")]
    Jpeg,
    #[serde(rename = "image/webp")]
    Webp,
    #[serde(rename = "image/gif")]
    Gif,
}
impl ImageMediaType {
    pub fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
            Self::Gif => "image/gif",
        }
    }
    pub fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Webp => "webp",
            Self::Gif => "gif",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct InlineImage {
    media_type: ImageMediaType,
    bytes: Vec<u8>,
}
impl InlineImage {
    pub fn from_bytes(media_type: ImageMediaType, bytes: &[u8]) -> Result<Self> {
        ensure!(!bytes.is_empty(), "image must not be empty");
        Ok(Self {
            media_type,
            bytes: bytes.to_vec(),
        })
    }
    pub fn media_type(&self) -> ImageMediaType {
        self.media_type
    }
    pub fn base64(&self) -> String {
        STANDARD.encode(&self.bytes)
    }
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.media_type.mime(), self.base64())
    }
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    pub fn encoded_len(&self) -> usize {
        self.bytes.len().div_ceil(3) * 4 + self.media_type.mime().len() + 13
    }
}
impl TryFrom<String> for InlineImage {
    type Error = anyhow::Error;
    fn try_from(value: String) -> Result<Self> {
        let (header, encoded) = value
            .split_once(',')
            .context("image expects a base64 image data URI, not a file path")?;
        let media_type = match header {
            "data:image/png;base64" => ImageMediaType::Png,
            "data:image/jpeg;base64" => ImageMediaType::Jpeg,
            "data:image/webp;base64" => ImageMediaType::Webp,
            "data:image/gif;base64" => ImageMediaType::Gif,
            _ => bail!("unsupported image data URI"),
        };
        ensure!(!encoded.is_empty(), "image must not be empty");
        let bytes = STANDARD.decode(encoded).context("invalid image base64")?;
        Ok(Self { media_type, bytes })
    }
}
impl From<InlineImage> for String {
    fn from(image: InlineImage) -> String {
        image.data_url()
    }
}

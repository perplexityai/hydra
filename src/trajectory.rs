use anyhow::Result;
use hydra_code_mode_daemon::InlineImage;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Clone, Serialize)]
struct ImageArtifact {
    path: PathBuf,
    mime_type: String,
    sha256: String,
}

fn digest(url: &str) -> String {
    format!("{:x}", Sha256::digest(url.as_bytes()))
}

/// Plain message JSONL, partitioned by peer and compaction segment.
/// Images refer to retained artifacts relative to the run's log directory.
pub(crate) struct Trajectory {
    directory: PathBuf,
    file: File,
    images: HashMap<String, ImageArtifact>,
}

impl Trajectory {
    pub(crate) fn new(directory: PathBuf, messages: &[Value]) -> Result<Self> {
        fs::create_dir_all(&directory)?;
        let file = Self::create_segment(&directory, 0)?;
        let mut trajectory = Self {
            directory,
            file,
            images: HashMap::new(),
        };
        trajectory.append(messages)?;
        Ok(trajectory)
    }

    fn create_segment(directory: &Path, segment: u64) -> Result<File> {
        Ok(OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(directory.join(format!("segment-{segment:03}.jsonl")))?)
    }

    pub(crate) fn start_segment(&mut self, segment: u64, messages: &[Value]) -> Result<()> {
        self.file = Self::create_segment(&self.directory, segment)?;
        self.append(messages)
    }

    pub(crate) fn append(&mut self, messages: &[Value]) -> Result<()> {
        for message in messages {
            let mut line = serde_json::to_vec(&self.normalize(message))?;
            line.push(b'\n');
            self.file.write_all(&line)?;
        }
        Ok(())
    }

    pub(crate) fn register_image(
        &mut self,
        root: &Path,
        url: &str,
        saved_path: &Path,
        mime_type: &str,
    ) -> Result<()> {
        let sha256 = digest(url);
        self.images.entry(sha256.clone()).or_insert(ImageArtifact {
            path: saved_path.strip_prefix(root)?.to_owned(),
            mime_type: mime_type.to_owned(),
            sha256,
        });
        Ok(())
    }

    /// Retain images emitted directly by JavaScript, reusing typed-tool artifacts.
    pub(crate) fn retain_image(
        &mut self,
        root: &Path,
        artifacts: &Path,
        image: &InlineImage,
    ) -> Result<()> {
        let url = image.data_url();
        if self.images.contains_key(&digest(&url)) {
            return Ok(());
        }
        fs::create_dir_all(artifacts)?;
        let path = artifacts.join(format!(
            "image-{}.{}",
            uuid::Uuid::new_v4(),
            image.media_type().extension()
        ));
        fs::write(&path, image.bytes())?;
        self.register_image(root, &url, &path, image.media_type().mime())
    }

    fn normalize(&self, value: &Value) -> Value {
        let Some(parts) = value.get("content").and_then(Value::as_array) else {
            return value.clone();
        };
        let mut message: serde_json::Map<_, _> = value
            .as_object()
            .unwrap()
            .iter()
            .filter(|(key, _)| key.as_str() != "content")
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let parts = parts
            .iter()
            .map(|part| {
                if part["type"] != "image_url" {
                    return part.clone();
                }
                let Some(image) = part["image_url"]["url"]
                    .as_str()
                    .and_then(|url| self.images.get(&digest(url)))
                else {
                    return part.clone();
                };
                let mut fields: serde_json::Map<_, _> = part["image_url"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .filter(|(key, _)| key.as_str() != "url")
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect();
                fields.insert("url".into(), json!({"artifact":image}));
                let mut part: serde_json::Map<_, _> = part
                    .as_object()
                    .unwrap()
                    .iter()
                    .filter(|(key, _)| key.as_str() != "image_url")
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect();
                part.insert("image_url".into(), Value::Object(fields));
                Value::Object(part)
            })
            .collect();
        message.insert("content".into(), Value::Array(parts));
        Value::Object(message)
    }
}

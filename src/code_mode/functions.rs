//! Local functions callable from JavaScript through `tools.*`.

use super::{CallContext, files::read_regular};
use crate::protocol::{FunctionResult, ImageResult, ReadResult};
use anyhow::{Context, Result, ensure};
use hydra_code_mode_daemon::FunctionDefinition;
use serde::Deserialize;
use serde_json::json;
use std::{
    fs,
    io::{Cursor, Write},
    path::Path,
};

const BASH_DESCRIPTION: &str = "Runs a bash command and returns its output.

The working directory carries over between calls while it stays inside the workspace; environment variables and other shell state do not.

You are notified when a background command finishes. Your final response kills any still running.

Use read, edit, and write for files instead of cat, sed, or echo.";

/// Bash tool.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Bash {
    command: String,
    timeout: Option<u64>,
    description: Option<String>,
    #[serde(default)]
    run_in_background: bool,
}

impl Bash {
    pub(super) fn definition() -> FunctionDefinition {
        FunctionDefinition {
            name: "bash".into(),
            description: BASH_DESCRIPTION.into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "command": {"description": "The command to execute", "type": "string"},
                    "timeout": {"description": "Timeout in milliseconds. Default 2 minutes, max 10 minutes; with run_in_background, default 10 minutes, max 2 hours.", "type": "number", "minimum": 1000},
                    "description": {
                        "description": "Short description of what the command does, in active voice",
                        "type": "string"
                    },
                    "run_in_background": {
                        "description": "Run the command in the background; you will be notified when it finishes",
                        "type": "boolean"
                    }
                },
                "required": ["command"],
                "additionalProperties": false
            }),
            output_schema: json!({"type": "string"}),
            deferred: false,
        }
    }

    pub(super) async fn call(self, context: &CallContext<'_>) -> Result<FunctionResult> {
        let request = super::bash::Request {
            command: &self.command,
            timeout: self.timeout,
            description: self.description,
            run_in_background: self.run_in_background,
            in_cell: context.in_cell,
        };
        context
            .shell
            .run(context.cwd, context.artifacts, request)
            .await
            .map(FunctionResult::Bash)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Read {
    file_path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

impl Read {
    pub(super) fn definition() -> FunctionDefinition {
        FunctionDefinition {
            name: "read".into(),
            deferred: false,
            description: concat!(
                "Read a UTF-8 text file or PNG/JPEG image. Paths are workspace-relative or absolute. ",
                "Returns {content} for text or {image_url, saved_path, ...} for images. Top-level text previews ",
                "are limited to 16384 bytes; inside exec, content is the whole file or requested line range. Maximum file size 20 MiB; decoded images are limited to 64 MiB.",
            ).into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file_path": {"description": "The absolute path to the file to read", "type": "string"},
                    "offset": {
                        "description": "The line number to start reading from. Only provide if the file is too large to read at once",
                        "type": "integer",
                        "minimum": 0
                    },
                    "limit": {
                        "description": "The number of lines to read. Only provide if the file is too large to read at once.",
                        "type": "integer",
                        "exclusiveMinimum": 0
                    }
                },
                "required": ["file_path"],
                "additionalProperties": false
            }),
            output_schema: json!({
                "anyOf": [
                    {
                        "type": "object",
                        "properties": {
                            "path": {"type": "string"},
                            "content": {"type": "string", "description": "The whole file or requested line range inside exec; otherwise at most its first 16384 bytes."},
                            "truncated": {"type": "boolean"}
                        },
                        "required": ["path", "content", "truncated"]
                    },
                    {
                        "type": "object",
                        "properties": {
                            "path": {"type": "string"},
                            "saved_path": {"type": "string", "description": "Retained copy of the image."},
                            "mime_type": {"type": "string", "enum": ["image/png", "image/jpeg"]},
                            "width": {"type": "integer"},
                            "height": {"type": "integer"},
                            "image_url": {"type": "string", "description": "Base64 data URL; pass to image()."}
                        },
                        "required": ["path", "saved_path", "mime_type", "width", "height", "image_url"]
                    }
                ]
            }),
        }
    }

    pub(super) async fn call(self, context: &CallContext<'_>) -> Result<FunctionResult> {
        let (cwd, artifacts) = (context.cwd.to_owned(), context.artifacts.to_owned());
        let in_cell = context.in_cell;
        context
            .files
            .blocking(move || self.read(&cwd, &artifacts, in_cell))
            .await
    }

    fn read(&self, cwd: &Path, artifacts: &Path, in_cell: bool) -> Result<FunctionResult> {
        const MAX_BYTES: usize = 20 * 1024 * 1024;
        let source = cwd.join(&self.file_path);
        let (_, bytes) = read_regular(&source, MAX_BYTES, false).context("reading file")?;
        let Ok(format) = image::guess_format(&bytes) else {
            let text = std::str::from_utf8(&bytes)
                .context("file is not UTF-8 text or a supported image")?;
            ensure!(self.limit != Some(0), "limit must be positive");
            let lines = text
                .split_inclusive('\n')
                .skip(self.offset.unwrap_or(1).saturating_sub(1))
                .take(self.limit.unwrap_or(usize::MAX));
            let text = &lines.collect::<String>();
            let mut end = if in_cell {
                text.len()
            } else {
                text.len().min(16_384)
            };
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            return Ok(FunctionResult::Read(ReadResult {
                path: source,
                content: text[..end].to_owned(),
                truncated: end < text.len(),
            }));
        };
        let media_type = match format {
            image::ImageFormat::Png => hydra_code_mode_daemon::ImageMediaType::Png,
            image::ImageFormat::Jpeg => hydra_code_mode_daemon::ImageMediaType::Jpeg,
            _ => anyhow::bail!("read accepts PNG or JPEG images; convert with a shell command"),
        };
        let mut reader = image::ImageReader::with_format(Cursor::new(&bytes), format);
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(64 * 1024 * 1024);
        reader.limits(limits);
        let decoded = reader.decode().context("decoding image")?;
        fs::create_dir_all(artifacts)?;
        let saved = artifacts.join(format!(
            "{}.{}",
            uuid::Uuid::new_v4(),
            media_type.extension()
        ));
        fs::write(&saved, &bytes).context("retaining image")?;
        Ok(FunctionResult::Image(ImageResult {
            path: source,
            saved_path: saved,
            mime_type: media_type,
            width: decoded.width(),
            height: decoded.height(),
            image_url: Some(hydra_code_mode_daemon::InlineImage::from_bytes(
                media_type, &bytes,
            )?),
        }))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Edit {
    file_path: String,
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

impl Edit {
    pub(super) fn definition() -> FunctionDefinition {
        FunctionDefinition {
            name: "edit".into(),
            deferred: false,
            description: concat!(
                "Replace old_string with new_string in a UTF-8 file. old_string must occur exactly once ",
                "unless replace_all is set. Paths are relative to the workspace or absolute. Other file ",
                "operations are available through shell commands.",
            ).into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file_path": {"description": "The absolute path to the file to modify", "type": "string"},
                    "old_string": {"description": "The text to replace", "type": "string"},
                    "new_string": {
                        "description": "The text to replace it with (must be different from old_string)",
                        "type": "string"
                    },
                    "replace_all": {
                        "description": "Replace all occurrences of old_string (default false)",
                        "default": false,
                        "type": "boolean"
                    }
                },
                "required": ["file_path", "old_string", "new_string"],
                "additionalProperties": false
            }),
            output_schema: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}, "replacements": {"type": "integer", "minimum": 1}},
                "required": ["path", "replacements"]
            }),
        }
    }

    pub(super) async fn call(self, context: &CallContext<'_>) -> Result<FunctionResult> {
        ensure!(!self.old_string.is_empty(), "old_string must not be empty");
        ensure!(
            self.old_string != self.new_string,
            "No changes to make: old_string and new_string are exactly the same."
        );
        let path = context.cwd.join(self.file_path);
        context
            .files
            .edit(path, move |path| {
                edit(path, &self.old_string, &self.new_string, self.replace_all)
            })
            .await
    }
}

fn edit(path: &Path, old: &str, new: &str, replace_all: bool) -> Result<FunctionResult> {
    const MAX_BYTES: usize = 8 * 1024 * 1024;
    let (file, bytes) = read_regular(path, MAX_BYTES, true).context("reading file for edit")?;
    let text = String::from_utf8(bytes).context("edit requires UTF-8")?;
    let matches = text.matches(old).count();
    ensure!(matches > 0, "String to replace not found in file.");
    ensure!(
        replace_all || matches == 1,
        "Found {matches} matches of the string to replace, but replace_all is false. To replace all occurrences, set replace_all to true. To replace only one occurrence, please provide more context to uniquely identify the instance."
    );
    let replacements = if replace_all { matches } else { 1 };
    let edited = text.replacen(old, new, replacements);
    ensure!(
        edited.len() <= MAX_BYTES,
        "edited file exceeds 8 MiB; file unchanged"
    );
    let mut replacement =
        tempfile::NamedTempFile::new_in(path.parent().context("edit path has no parent")?)?;
    replacement
        .as_file()
        .set_permissions(file.metadata()?.permissions())?;
    replacement
        .write_all(edited.as_bytes())
        .context("writing edited file")?;
    replacement.persist(path).context("replacing edited file")?;
    Ok(FunctionResult::Edit {
        path: path.to_owned(),
        replacements: replacements as u64,
    })
}

/// Write, alongside edit.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WriteFile {
    file_path: String,
    content: String,
}

impl WriteFile {
    pub(super) fn definition() -> FunctionDefinition {
        FunctionDefinition {
            name: "write".into(),
            deferred: false,
            description: "Create or overwrite a file.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file_path": {"description": "The absolute path to the file to write (must be absolute, not relative)", "type": "string"},
                    "content": {"description": "The content to write to the file", "type": "string"}
                },
                "required": ["file_path", "content"],
                "additionalProperties": false
            }),
            output_schema: json!({
                "type": "object",
                "properties": {
                    "success": {"type": "boolean", "const": true},
                    "file_path": {"type": "string"},
                    "size_bytes": {"type": "integer"},
                    "lines": {"type": "integer"}
                },
                "required": ["success", "file_path", "size_bytes", "lines"]
            }),
        }
    }

    pub(super) async fn call(self, context: &CallContext<'_>) -> Result<FunctionResult> {
        let path = context.cwd.join(&self.file_path);
        context
            .files
            .blocking(move || {
                ensure!(
                    !path.is_dir(),
                    "Path is a directory, not a file: {}",
                    self.file_path
                );
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent).context("creating parent directories")?;
                }
                fs::write(&path, &self.content).context("writing file")?;
                Ok(FunctionResult::Write {
                    success: true,
                    lines: self.content.matches('\n').count() + 1,
                    size_bytes: self.content.len(),
                    file_path: self.file_path,
                })
            })
            .await
    }
}

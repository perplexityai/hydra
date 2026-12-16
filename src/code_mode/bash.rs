//! Per-peer shell with persistent working directory and background jobs.

use anyhow::{Context, Result, bail};
use std::{
    fs,
    io::{Read as _, Seek as _, SeekFrom},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{process::Command, sync::watch};

const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const MAX_TIMEOUT_MS: u64 = 600_000;
const DEFAULT_BACKGROUND_MS: u64 = 600_000;
const MAX_BACKGROUND_MS: u64 = 7_200_000;
const MAX_INLINE_CHARS: u64 = 30_000;
const PREVIEW_CHARS: u64 = 2_000;
const MAX_FAILURE_CHARS: u64 = 10_000;
/// Fits the code-mode daemon's 24 MiB message limit, like read's 20 MiB file limit.
const MAX_CELL_OUTPUT_BYTES: u64 = 20 * 1024 * 1024;
const ENV: [(&str, &str); 9] = [
    ("NO_COLOR", "1"),
    ("TERM", "dumb"),
    ("LANG", "C.UTF-8"),
    ("LC_CTYPE", "C.UTF-8"),
    ("LC_ALL", "C.UTF-8"),
    ("COLORTERM", ""),
    ("PAGER", "cat"),
    ("GIT_PAGER", "cat"),
    ("GH_PAGER", "cat"),
];

/// One peer's shell. Dropping it kills its running commands.
#[derive(Default)]
pub struct Shell {
    cwd: Mutex<Option<PathBuf>>,
    background: Mutex<Vec<Background>>,
}

struct Background {
    id: String,
    description: String,
    output: PathBuf,
    process: Arc<Process>,
}

pub(super) struct Request<'a> {
    pub command: &'a str,
    pub timeout: Option<u64>,
    pub description: Option<String>,
    pub run_in_background: bool,
    /// Inside exec, results go to the script, so output is returned whole.
    pub in_cell: bool,
}

impl Shell {
    pub(super) async fn run(
        &self,
        workspace: &Path,
        artifacts: &Path,
        request: Request<'_>,
    ) -> Result<String> {
        if let Some(ms) = request.timeout.filter(|&ms| ms < 1_000) {
            bail!(
                "`timeout` is in milliseconds; you passed {ms} ({:.1}s). Use 600000 for 10 minutes.",
                ms as f64 / 1000.0
            );
        }
        let workspace = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_owned());
        let cwd = self
            .cwd
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(workspace.clone());
        let id = format!("b{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let tasks = artifacts.join("tasks");
        fs::create_dir_all(&tasks)?;
        let output = tasks.join(format!("{id}.output"));
        let cwd_file = tasks.join(format!("{id}.cwd"));
        let process = Process::spawn(request.command, &cwd, &output, &cwd_file)
            .with_context(|| format!("starting command in {}", cwd.display()))?;
        let description = request
            .description
            .unwrap_or_else(|| request.command.to_owned());
        if request.run_in_background {
            let limit = request
                .timeout
                .unwrap_or(DEFAULT_BACKGROUND_MS)
                .min(MAX_BACKGROUND_MS);
            self.background(&id, description, &output, process, limit);
            return Ok(format!(
                "Command running in background with ID: {id}. Output is being written to: {}. You will be notified when it completes. It is killed after {}, or by your final response.",
                output.display(),
                span(limit)
            ));
        }
        let timeout = request
            .timeout
            .unwrap_or(DEFAULT_TIMEOUT_MS)
            .min(MAX_TIMEOUT_MS);
        let mut exit = process.exit.clone();
        let waited = tokio::time::timeout(
            Duration::from_millis(timeout),
            exit.wait_for(Option::is_some),
        )
        .await;
        let code = match waited {
            Ok(code) => code?.unwrap(),
            Err(_) => {
                self.background(&id, description, &output, process, DEFAULT_BACKGROUND_MS);
                let mut text = format!(
                    "Command did not complete within its {timeout}ms timeout and was moved to the background with ID: {id}. Output is being written to: {}\nIt is killed after {} more minutes, or by your final response. A longer command needs `run_in_background`.",
                    output.display(),
                    DEFAULT_BACKGROUND_MS / 60_000
                );
                if request
                    .command
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|word| matches!(word, "cd" | "pushd" | "popd" | "chdir"))
                {
                    text.push_str(&format!(
                        "\nSession cwd remains {}; directory changes made by the backgrounded command do not apply to subsequent commands.",
                        cwd.display()
                    ));
                }
                return Ok(text);
            }
        };
        let valid = valid(request.command, code);
        let body = if request.in_cell && fs::metadata(&output)?.len() <= MAX_CELL_OUTPUT_BYTES {
            String::from_utf8_lossy(&fs::read(&output)?).into_owned()
        } else if valid {
            inline(&output)?
        } else {
            excerpt(&output)?
        };
        let mut text = if valid {
            body.trim_end().to_owned()
        } else {
            format!("Exit code {code}\n{body}").trim_end().to_owned()
        };
        if let Ok(next) = fs::read_to_string(&cwd_file) {
            let _ = fs::remove_file(&cwd_file);
            let next = PathBuf::from(next.trim_end());
            let inside = next.starts_with(&workspace);
            *self.cwd.lock().unwrap() = inside.then_some(next);
            if !inside {
                let note = format!("Shell cwd was reset to {}", workspace.display());
                text = [text, note].join("\n").trim_start().to_owned();
            }
        }
        if valid { Ok(text) } else { bail!("{text}") }
    }

    fn background(
        &self,
        id: &str,
        description: String,
        output: &Path,
        process: Process,
        limit_ms: u64,
    ) {
        let process = Arc::new(process);
        let (stopping, mut exit) = (Arc::downgrade(&process), process.exit.clone());
        tokio::spawn(async move {
            let limit = Duration::from_millis(limit_ms);
            if tokio::time::timeout(limit, exit.wait_for(Option::is_some))
                .await
                .is_err()
                && let Some(process) = stopping.upgrade()
            {
                process.stopped.store(true, Ordering::Release);
                process.kill();
            }
        });
        self.background.lock().unwrap().push(Background {
            id: id.to_owned(),
            description,
            output: output.to_owned(),
            process,
        });
    }

    /// Notifications for background commands that have finished.
    pub(crate) fn notifications(&self) -> Vec<String> {
        let mut background = self.background.lock().unwrap();
        let (finished, still_running) = std::mem::take(&mut *background)
            .into_iter()
            .partition(|task| task.process.exit.borrow().is_some());
        *background = still_running;
        finished.iter().map(Background::notification).collect()
    }
}

impl Background {
    fn notification(&self) -> String {
        let code = self.process.exit.borrow().unwrap_or(-1);
        let description = &self.description;
        let (status, summary) = if self.process.stopped.load(Ordering::Acquire) {
            (
                "killed",
                format!(
                    "Background command \"{description}\" was stopped after reaching its background time limit"
                ),
            )
        } else if code == 0 {
            (
                "completed",
                format!("Background command \"{description}\" completed (exit code 0)"),
            )
        } else {
            (
                "failed",
                format!("Background command \"{description}\" failed with exit code {code}"),
            )
        };
        format!(
            "<system-reminder>\n[SYSTEM NOTIFICATION - NOT USER INPUT]\nThis is an automated background-task event, NOT a message from the user.\nDo NOT interpret this as user acknowledgement, confirmation, or response to any pending question.\n<task-notification>\n<task-id>{}</task-id>\n<output-file>{}</output-file>\n<status>{status}</status>\n<summary>{summary}</summary>\n</task-notification>\n</system-reminder>",
            self.id,
            self.output.display()
        )
    }
}

struct Process {
    group: i32,
    stopped: AtomicBool,
    exit: watch::Receiver<Option<i32>>,
}

impl Process {
    fn spawn(command: &str, cwd: &Path, output: &Path, cwd_file: &Path) -> Result<Self> {
        let file = fs::File::create(output)?;
        // Record the final directory so `cd` carries over.
        let script = format!(
            "eval {} < /dev/null\n__status=$?\npwd -P >| {} 2>/dev/null\nexit $__status",
            quote(command),
            quote(&cwd_file.to_string_lossy())
        );
        // A script file, unlike `bash -c`, has no argument length limit.
        let script_file = cwd_file.with_extension("sh");
        fs::write(&script_file, script)?;
        let mut child = Command::new("bash")
            .arg(&script_file)
            .current_dir(cwd)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("HOME", cwd)
            .envs(ENV)
            .stdin(Stdio::null())
            .stdout(file.try_clone()?)
            .stderr(file)
            .process_group(0)
            .spawn()?;
        let group = child.id().context("command exited before it started")? as i32;
        let (sender, exit) = watch::channel(None);
        tokio::spawn(async move {
            let code = match child.wait().await {
                Ok(status) => {
                    use std::os::unix::process::ExitStatusExt as _;
                    status
                        .code()
                        .or_else(|| status.signal().map(|signal| 128 + signal))
                        .unwrap_or(-1)
                }
                Err(_) => -1,
            };
            let _ = fs::remove_file(&script_file);
            // Jobs it left behind end with the command; run_in_background keeps work running.
            // SAFETY: signals only this command's process group.
            unsafe {
                libc::kill(-group, libc::SIGKILL);
            }
            sender.send_replace(Some(code));
        });
        Ok(Self {
            group,
            stopped: AtomicBool::new(false),
            exit,
        })
    }

    fn kill(&self) {
        // SAFETY: signals only this command's process group.
        unsafe {
            libc::kill(-self.group, libc::SIGKILL);
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if self.exit.borrow().is_none() {
            self.kill();
        }
    }
}

/// A time limit in minutes, as the tool description gives them.
fn span(ms: u64) -> String {
    if ms.is_multiple_of(60_000) {
        format!("{} min", ms / 60_000)
    } else {
        format!("{} s", ms as f64 / 1000.0)
    }
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Exit code 1 is a valid result only for commands where it is a benign outcome.
fn valid(command: &str, code: i32) -> bool {
    let mut words = command.split_whitespace();
    code == 0
        || code == 1
            && match words.next() {
                Some("grep" | "rg" | "egrep" | "fgrep" | "find" | "diff" | "test" | "[") => true,
                Some("git") => matches!(words.next(), Some("diff" | "grep")),
                _ => false,
            }
}

/// A valid result inline, or past the limit, the file path plus a preview.
fn inline(output: &Path) -> Result<String> {
    let size = fs::metadata(output)?.len();
    if size <= MAX_INLINE_CHARS {
        return Ok(read_range(output, 0, size)?.trim_end().to_owned());
    }
    Ok(format!(
        "<persisted-output>\nOutput too large ({:.1}KB). Full output saved to: {}\n\nPreview (first 2KB):\n{}\n...\n</persisted-output>",
        size as f64 / 1024.0,
        output.display(),
        read_range(output, 0, PREVIEW_CHARS)?
    ))
}

/// A failure inline, or past the limit, its head and tail.
fn excerpt(output: &Path) -> Result<String> {
    let size = fs::metadata(output)?.len();
    if size <= MAX_FAILURE_CHARS {
        return Ok(read_range(output, 0, size)?.trim_end().to_owned());
    }
    let half = MAX_FAILURE_CHARS / 2;
    Ok(format!(
        "{}\n\n... [{} characters truncated] ...\n\n{}",
        read_range(output, 0, half)?,
        size - MAX_FAILURE_CHARS,
        read_range(output, size - half, half)?.trim_end()
    ))
}

fn read_range(path: &Path, start: u64, len: u64) -> Result<String> {
    let mut file = fs::File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(len).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(command: &str) -> Request<'_> {
        Request {
            command,
            timeout: None,
            description: None,
            run_in_background: false,
            in_cell: true,
        }
    }
    #[tokio::test]
    async fn shell_carries_only_workspace_cwd_across_calls() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let shell = Shell::default();
        shell
            .run(
                root,
                root,
                request("mkdir nested && cd nested && export TEMPORARY=yes"),
            )
            .await
            .unwrap();
        let output = shell
            .run(root, root, request("test -z \"$TEMPORARY\" && pwd -P"))
            .await
            .unwrap();
        assert_eq!(
            Path::new(&output),
            root.canonicalize().unwrap().join("nested")
        );
        let output = shell.run(root, root, request("cd /")).await.unwrap();
        assert!(output.contains("cwd was reset"));
        let output = shell.run(root, root, request("pwd -P")).await.unwrap();
        assert_eq!(Path::new(&output), root.canonicalize().unwrap());
    }

    #[tokio::test]
    async fn dropping_shell_stops_background_work() {
        let dir = tempfile::tempdir().unwrap();
        let shell = Shell::default();
        let work = Request {
            run_in_background: true,
            ..request("sleep 30")
        };
        shell.run(dir.path(), dir.path(), work).await.unwrap();
        let mut exit = shell.background.lock().unwrap()[0].process.exit.clone();
        drop(shell);
        let code = tokio::time::timeout(Duration::from_secs(3), exit.wait_for(Option::is_some))
            .await
            .unwrap()
            .unwrap();
        assert_ne!(*code, Some(0));
    }
}

//! External status-line command execution for `ChatWidget`.
//!
//! When configured, the footer status line is rendered from a user-supplied
//! command instead of the built-in item list. The command runs asynchronously,
//! receives a stable JSON payload on stdin, and returns the first stdout line.

use super::*;
use codex_ansi_escape::ansi_escape_line;
use serde::Serialize;
use std::path::PathBuf;
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::time::Duration;

const DEFAULT_STATUS_LINE_COMMAND_TIMEOUT_MS: u64 = 1_000;

#[derive(Clone, Debug, Default)]
pub(super) struct StatusLineCommandState {
    next_request_id: u64,
    pending_request: Option<PendingStatusLineCommandRequest>,
    last_attempted_input_json: Option<String>,
    last_output: Option<Option<ratatui::text::Line<'static>>>,
    last_error: Option<String>,
}

#[derive(Clone, Debug)]
struct PendingStatusLineCommandRequest {
    id: u64,
    input_json: String,
}

#[derive(Debug, Serialize)]
struct StatusLineCommandPayload {
    version: u8,
    cwd: String,
    workspace: StatusLineWorkspacePayload,
    model: StatusLineModelPayload,
    context_window: StatusLineContextWindowPayload,
    session: StatusLineSessionPayload,
    limits: StatusLineLimitsPayload,
    codex: StatusLineCodexPayload,
}

#[derive(Debug, Serialize)]
struct StatusLineWorkspacePayload {
    current_dir: String,
    project_root: Option<String>,
    git_branch: Option<String>,
}

#[derive(Debug, Serialize)]
struct StatusLineModelPayload {
    id: String,
    display_name: String,
    reasoning_effort: String,
    fast_mode: bool,
}

#[derive(Debug, Serialize)]
struct StatusLineContextWindowPayload {
    remaining_percentage: Option<i64>,
    used_percentage: Option<i64>,
    window_size_tokens: Option<i64>,
    total_tokens: i64,
    input_tokens: i64,
    output_tokens: i64,
}

#[derive(Debug, Serialize)]
struct StatusLineSessionPayload {
    id: Option<String>,
}

#[derive(Debug, Serialize)]
struct StatusLineLimitsPayload {
    primary: Option<StatusLineLimitPayload>,
    secondary: Option<StatusLineLimitPayload>,
}

#[derive(Debug, Serialize)]
struct StatusLineLimitPayload {
    label: String,
    used_percentage: f64,
    remaining_percentage: f64,
    resets_at: Option<String>,
}

#[derive(Debug, Serialize)]
struct StatusLineCodexPayload {
    version: String,
}

impl ChatWidget {
    pub(super) fn refresh_status_line_from_command(&mut self) {
        let Some(command_config) = self.config.tui_status_line_command.clone() else {
            self.bottom_pane.set_status_line_enabled(false);
            self.set_status_line(None);
            return;
        };

        let input_json = match serde_json::to_string(&self.status_line_command_payload()) {
            Ok(input_json) => input_json,
            Err(err) => {
                self.on_warning(format!("Status line command payload serialization failed: {err}"));
                self.bottom_pane.set_status_line_enabled(false);
                self.set_status_line(None);
                return;
            }
        };

        self.maybe_request_status_line_command_refresh(command_config, input_json);

        let line = self.status_line_command_state.rendered_output();
        self.bottom_pane.set_status_line_enabled(line.is_some());
        self.set_status_line(line);
    }

    pub(crate) fn apply_status_line_command_result(
        &mut self,
        request_id: u64,
        input_json: String,
        result: Result<Option<String>, String>,
    ) {
        let Some(pending) = self.status_line_command_state.pending_request.take() else {
            return;
        };
        if pending.id != request_id {
            self.status_line_command_state.pending_request = Some(pending);
            return;
        }

        self.status_line_command_state.last_attempted_input_json = Some(input_json);

        match result {
            Ok(output) => {
                self.status_line_command_state.last_output =
                    Some(output.map(|line| ansi_escape_line(&line)));
                self.status_line_command_state.last_error = None;
            }
            Err(err) => {
                let warn = self
                    .status_line_command_state
                    .last_error
                    .as_ref()
                    .is_none_or(|prev| prev != &err);
                self.status_line_command_state.last_error = Some(err.clone());
                if warn {
                    self.on_warning(format!("Status line command failed: {err}"));
                }
            }
        }
    }

    fn maybe_request_status_line_command_refresh(
        &mut self,
        command_config: codex_config::types::StatusLineCommand,
        input_json: String,
    ) {
        if self
            .status_line_command_state
            .pending_request
            .as_ref()
            .is_some_and(|pending| pending.input_json == input_json)
            || self
                .status_line_command_state
                .last_attempted_input_json
                .as_ref()
                .is_some_and(|last| last == &input_json)
        {
            return;
        }

        if self.status_line_command_state.pending_request.is_some() {
            return;
        }

        let request_id = self.status_line_command_state.next_request_id;
        self.status_line_command_state.next_request_id = self
            .status_line_command_state
            .next_request_id
            .saturating_add(1);
        self.status_line_command_state.pending_request = Some(PendingStatusLineCommandRequest {
            id: request_id,
            input_json: input_json.clone(),
        });

        let app_event_tx = self.app_event_tx.clone();
        let cwd = self.status_line_cwd().to_path_buf();
        tokio::spawn(async move {
            let result = run_status_line_command(command_config, cwd, input_json.clone()).await;
            app_event_tx.send(AppEvent::StatusLineCommandUpdated {
                request_id,
                input_json,
                result,
            });
        });
    }

    fn status_line_command_payload(&mut self) -> StatusLineCommandPayload {
        let cwd = self.status_line_cwd().to_path_buf();
        let project_root = self
            .status_line_project_root_for_cwd(&cwd)
            .map(|path| path.to_string_lossy().to_string());
        let total_usage = self.status_line_total_usage();

        StatusLineCommandPayload {
            version: 1,
            cwd: cwd.to_string_lossy().to_string(),
            workspace: StatusLineWorkspacePayload {
                current_dir: cwd.to_string_lossy().to_string(),
                project_root,
                git_branch: self.status_line_branch.clone(),
            },
            model: StatusLineModelPayload {
                id: self.current_model().to_string(),
                display_name: self.model_display_name().to_string(),
                reasoning_effort: Self::status_line_reasoning_effort_label(
                    self.effective_reasoning_effort(),
                )
                .to_string(),
                fast_mode: matches!(self.config.service_tier, Some(ServiceTier::Fast)),
            },
            context_window: StatusLineContextWindowPayload {
                remaining_percentage: self.status_line_context_remaining_percent(),
                used_percentage: self.status_line_context_used_percent(),
                window_size_tokens: self.status_line_context_window_size(),
                total_tokens: total_usage.tokens_in_context_window(),
                input_tokens: total_usage.input_tokens,
                output_tokens: total_usage.output_tokens,
            },
            session: StatusLineSessionPayload {
                id: self.thread_id.map(|id| id.to_string()),
            },
            limits: StatusLineLimitsPayload {
                primary: self.status_line_command_limit_payload(/*secondary*/ false),
                secondary: self.status_line_command_limit_payload(/*secondary*/ true),
            },
            codex: StatusLineCodexPayload {
                version: CODEX_CLI_VERSION.to_string(),
            },
        }
    }

    fn status_line_command_limit_payload(&self, secondary: bool) -> Option<StatusLineLimitPayload> {
        let snapshot = self.rate_limit_snapshots_by_limit_id.get("codex")?;
        let window = if secondary {
            snapshot.secondary.as_ref()?
        } else {
            snapshot.primary.as_ref()?
        };
        let label = window
            .window_minutes
            .map(get_limits_duration)
            .unwrap_or_else(|| {
                if secondary {
                    "weekly".to_string()
                } else {
                    "5h".to_string()
                }
            });
        let remaining_percentage = (100.0f64 - window.used_percent).clamp(0.0f64, 100.0f64);
        Some(StatusLineLimitPayload {
            label,
            used_percentage: window.used_percent,
            remaining_percentage,
            resets_at: window.resets_at.clone(),
        })
    }
}

impl StatusLineCommandState {
    pub(super) fn rendered_output(&self) -> Option<ratatui::text::Line<'static>> {
        self.last_output.as_ref().and_then(std::clone::Clone::clone)
    }
}

async fn run_status_line_command(
    command_config: codex_config::types::StatusLineCommand,
    cwd: PathBuf,
    input_json: String,
) -> Result<Option<String>, String> {
    let argv = parse_status_line_command(&command_config.command)?;
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| "status line command is empty".to_string())?;

    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = command
        .spawn()
        .map_err(|err| format!("failed to spawn `{}`: {err}", command_config.command))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "status line command stdin was unavailable".to_string())?;
    stdin
        .write_all(input_json.as_bytes())
        .await
        .map_err(|err| format!("failed to write command stdin: {err}"))?;
    drop(stdin);

    let timeout_ms = command_config
        .timeout_ms
        .unwrap_or(DEFAULT_STATUS_LINE_COMMAND_TIMEOUT_MS);
    let output = tokio::time::timeout(Duration::from_millis(timeout_ms), child.wait_with_output())
        .await
        .map_err(|_| format!("timed out after {timeout_ms}ms"))?
        .map_err(|err| format!("failed to read command output: {err}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let suffix = if stderr.is_empty() {
            String::new()
        } else {
            format!(": {stderr}")
        };
        return Err(format!("exited with status {}{suffix}", output.status));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout.lines().next().unwrap_or_default();
    if line.is_empty() {
        Ok(None)
    } else {
        Ok(Some(line.to_string()))
    }
}

fn parse_status_line_command(command: &str) -> Result<Vec<String>, String> {
    let parts = {
        #[cfg(windows)]
        {
            winsplit::split(command)
        }
        #[cfg(not(windows))]
        {
            shlex::split(command).ok_or_else(|| "failed to parse command".to_string())?
        }
    };

    if parts.is_empty() {
        Err("status line command is empty".to_string())
    } else {
        Ok(parts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn parse_status_line_command_rejects_empty_input() {
        assert_eq!(
            parse_status_line_command("").unwrap_err(),
            "status line command is empty".to_string()
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn run_status_line_command_returns_first_stdout_line() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let script_path = dir.path().join("statusline.sh");
        fs::write(
            &script_path,
            "#!/bin/sh\ncat >/dev/null\nprintf '\\033[2mhello\\033[0m\\nsecond line\\n'\n",
        )
        .expect("write script");
        let mut perms = fs::metadata(&script_path).expect("metadata").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).expect("chmod");

        let output = run_status_line_command(
            codex_config::types::StatusLineCommand {
                command: script_path.to_string_lossy().to_string(),
                timeout_ms: Some(250),
            },
            dir.path().to_path_buf(),
            "{\"ok\":true}".to_string(),
        )
        .await
        .expect("status line command output");

        assert_eq!(output, Some("\u{1b}[2mhello\u{1b}[0m".to_string()));
    }
}

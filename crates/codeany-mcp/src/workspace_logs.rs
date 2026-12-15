//! Push structured shell output as MCP log data. Use the same AGL cursors as
//! TaskOutput, so reconnecting clients can recover output independently.
use std::sync::atomic::{AtomicU8, Ordering};

use super::{RemoteWorkspaceOpts, write_packet};
use anyhow::{Context, Result};
use serde_json::{Value, json};

const LEVELS: &[&str] = &[
    "debug",
    "info",
    "notice",
    "warning",
    "error",
    "critical",
    "alert",
    "emergency",
];
static LEVEL: AtomicU8 = AtomicU8::new(1);

pub(super) fn set_level(params: &Value) -> Result<Value> {
    let level = LEVELS
        .iter()
        .position(|level| params["level"] == *level)
        .context("invalid MCP log level")?;
    LEVEL.store(level as u8, Ordering::Relaxed);
    Ok(json!({}))
}

pub(super) fn follow(workspace: RemoteWorkspaceOpts, id: String) {
    std::thread::spawn(move || {
        let (mut stdout, mut stderr) = (0, 0);
        let mut was_truncated = false;
        loop {
            let result = codeany_core::device_cli::call(
                Some(&workspace.device),
                "workspace.tool_call.v2",
                json!({
                    "grant": workspace.grant, "tool": "TaskOutput",
                    "arguments": { "task_id": id, "stdout_offset": stdout, "stderr_offset": stderr, "wait_ms": 25000 }
                }),
            );
            let Ok(chunk) = result else { break };
            let Some(next_stdout) = chunk["stdout_offset"].as_u64() else {
                break;
            };
            let Some(next_stderr) = chunk["stderr_offset"].as_u64() else {
                break;
            };
            let done = chunk["status"] == "completed" && chunk["has_more"] == false;
            let truncated = chunk["truncated"] == true;
            if LEVEL.load(Ordering::Relaxed) <= 1
                && (done
                    || truncated != was_truncated
                    || stdout != next_stdout
                    || stderr != next_stderr)
                && write_packet(&json!({
                    "jsonrpc": "2.0", "method": "notifications/message",
                    "params": { "logger": "codeany_workspace", "level": "info", "data": {
                        "task_id": id, "stdout_offset": stdout, "stderr_offset": stderr,
                        "stdout": chunk["stdout"], "stderr": chunk["stderr"], "done": done,
                        "exit_code": chunk["exit_code"], "truncated": chunk["truncated"],
                        "timed_out": chunk["timed_out"], "cancelled": chunk["cancelled"]
                    }}
                }))
                .is_err()
            {
                break;
            }
            if done {
                break;
            }
            was_truncated = truncated;
            stdout = next_stdout;
            stderr = next_stderr;
        }
    });
}

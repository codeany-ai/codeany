//! AGL owns the process and its bounded output buffers. A workspace grant owns
//! the set of execution IDs it may read or stop, including across reconnects.
use std::{
    collections::HashMap,
    sync::LazyLock,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::{GRANTS, Grant, require_write_access};
use agl::{machine::Executions, session::Origin};

static EXECUTIONS: LazyLock<Executions> = LazyLock::new(Executions::default);

pub(crate) async fn shutdown_jobs() {
    EXECUTIONS.shutdown().await;
}

const RETENTION: Duration = Duration::from_secs(600); // AGL retention after exit
pub(super) const BACKGROUND_MAX_MS: u64 = 30 * 60 * 1000; // AGL execution deadline

#[derive(Clone, Debug)]
pub(super) struct Job {
    description: String,
    expires: Instant,
}

pub(super) fn cancel_all(jobs: &mut HashMap<String, Job>) {
    for (id, _) in jobs.drain() {
        let _ = EXECUTIONS.cancel(json!({"execution_id": id}), &Origin::Local);
    }
}

fn with_jobs<T>(token: &str, f: impl FnOnce(&mut HashMap<String, Job>) -> Result<T>) -> Result<T> {
    let mut grants = GRANTS.lock().unwrap();
    let grant = grants.get_mut(token).context("workspace grant revoked")?;
    require_write_access(grant, "background tasks")?;
    grant.jobs.retain(|_, job| job.expires > Instant::now());
    f(&mut grant.jobs)
}

fn check_job(token: &str, id: &str) -> Result<()> {
    with_jobs(token, |jobs| {
        if !jobs.contains_key(id) {
            bail!("unknown workspace task: {id}");
        }
        Ok(())
    })
}

pub(super) fn start(
    grant: &Grant,
    params: &mut Value,
    args: &Value,
    monitor: bool,
) -> Result<String> {
    let id = uuid::Uuid::new_v4().to_string();
    let timeout = Duration::from_millis(params["timeout_ms"].as_u64().context("timeout required")?);
    let description = args["description"]
        .as_str()
        .or_else(|| params["command"].as_str())
        .unwrap_or("WebSocket monitor")
        .chars()
        .take(160)
        .collect();
    params["execution_id"] = json!(id);
    // Starting and recording ownership under the same lock prevents a process
    // from escaping if the grant is revoked while the command starts.
    with_jobs(&grant.token, |jobs| {
        EXECUTIONS.start(params.clone(), Some("CodeAny".into()), &Origin::Local)?;
        jobs.insert(
            id.clone(),
            Job {
                description,
                expires: Instant::now() + timeout + RETENTION,
            },
        );
        Ok(())
    })?;
    if monitor {
        tokio::spawn(watch(grant.token.clone(), id.clone()));
    }
    Ok(id)
}

// AGL reattaches to this exact start (same ID and fingerprint). Dropping the
// wait future on timeout leaves the process running under its workspace grant.
pub(super) async fn wait_foreground(params: Value, wait_ms: u64) -> Result<Option<Value>> {
    let wait = EXECUTIONS.exec(params, Some("CodeAny".into()), &Origin::Local);
    tokio::time::timeout(Duration::from_millis(wait_ms), wait)
        .await
        .ok()
        .transpose()
}

async fn list_tasks(token: &str) -> Result<Value> {
    let known = with_jobs(token, |jobs| Ok(jobs.clone()))?;
    let mut tasks = std::collections::BTreeMap::new();
    for (id, job) in known {
        // AGL can evict a completed result before its time-based expiry.
        let state = EXECUTIONS
            .read(json!({"execution_id": id, "limit": 4}), &Origin::Local)
            .await;
        if let Ok(state) = state {
            tasks.insert(
                id.clone(),
                json!({"task_id": id, "description": job.description, "status": state["status"]}),
            );
        } else {
            with_jobs(token, |jobs| Ok(jobs.remove(&id)))?;
        }
    }
    with_jobs(token, |_| {
        Ok(json!({"tasks": tasks.into_values().collect::<Vec<_>>() }))
    })
}

pub(super) async fn task_call(grant: &Grant, tool: &str, args: &Value) -> Result<Value> {
    if tool == "TaskList" {
        return list_tasks(&grant.token).await;
    }
    let id = args["task_id"].as_str().context("task_id required")?;
    check_job(&grant.token, id)?;
    if tool == "TaskStop" {
        return EXECUTIONS.cancel(json!({"execution_id": id}), &Origin::Local);
    }
    let reply = EXECUTIONS
        .read(
            json!({
                "execution_id": id, "stdout_offset": args["stdout_offset"].as_u64().unwrap_or(0),
                "stderr_offset": args["stderr_offset"].as_u64().unwrap_or(0),
                "wait_ms": args["wait_ms"].as_u64().unwrap_or(0).min(25_000),
                "limit": args["limit"].as_u64().unwrap_or(8192).clamp(4, 65536)
            }),
            &Origin::Local,
        )
        .await?;
    check_job(&grant.token, id)?;
    if reply["status"] == "completed" {
        with_jobs(&grant.token, |jobs| {
            if let Some(job) = jobs.get_mut(id) {
                job.expires = job.expires.min(Instant::now() + RETENTION);
            }
            Ok(())
        })?;
    }
    Ok(reply)
}

// Wake the originating thread when new output is available. Keep command output
// in TaskOutput's tool result; it must never become a user instruction.
async fn watch(token: String, id: String) {
    let mut stdout = 0;
    let mut stderr = 0;
    loop {
        let Ok(grant) = super::lookup_grant(&token) else {
            return;
        };
        let Ok(reply) = task_call(&grant, "TaskOutput", &json!({
            "task_id": id, "stdout_offset": stdout, "stderr_offset": stderr, "wait_ms": 25_000, "limit": 65536
        })).await else { return };
        let next_stdout = reply["stdout_offset"].as_u64().unwrap_or(stdout);
        let next_stderr = reply["stderr_offset"].as_u64().unwrap_or(stderr);
        let done = reply["status"] == "completed" && reply["has_more"] == false;
        if done || next_stdout != stdout || next_stderr != stderr {
            let result = crate::live::serve("workspace.monitor_ready".into(), json!({
                "grant": token, "task_id": id, "stdout_offset": stdout, "stderr_offset": stderr, "done": done
            })).await;
            match result {
                Ok(Value::Bool(true)) => {
                    if done {
                        return;
                    }
                    stdout = next_stdout;
                    stderr = next_stderr;
                }
                Ok(_) => {} // Busy thread; coalesce output before the next delivery.
                Err(_) => return,
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
}

pub(crate) fn monitor_notice(params: &Value) -> Result<(u64, String)> {
    let grant = super::lookup_grant(params["grant"].as_str().context("grant required")?)?;
    let id = params["task_id"].as_str().context("task ID required")?;
    check_job(&grant.token, id)?;
    let status = if params["done"] == true {
        "finished"
    } else {
        "has new output"
    };
    let stdout = params["stdout_offset"]
        .as_u64()
        .context("stdout offset required")?;
    let stderr = params["stderr_offset"]
        .as_u64()
        .context("stderr offset required")?;
    Ok((
        grant.thread_id,
        format!(
            "CodeAny Monitor task {id} {status}. Read the command output with the workspace TaskOutput tool (task_id={id}, stdout_offset={stdout}, stderr_offset={stderr})."
        ),
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::remote_workspace::{
        issue_grant, revoke_thread_grants, serve_tool_call, tests::temp_dir, update_grant_access,
    };

    async fn call(token: &str, tool: &str, args: Value) -> Result<Value> {
        serve_tool_call(json!({"grant": token, "tool": tool, "arguments": args})).await
    }

    #[tokio::test]
    async fn jobs_stream_stop_and_revoke_on_the_project_device() {
        let root = temp_dir("jobs");
        let token = issue_grant(9021, &root, "full", "runner").unwrap();
        let other = issue_grant(9022, &root, "edit", "runner").unwrap();
        let start = |command: &str| json!({"command":command, "run_in_background":true, "description":"test"});
        let id = call(
            &token,
            "Bash",
            start("printf abcd; sleep .2; printf efgh; printf oops >&2"),
        )
        .await
        .unwrap()["task_id"]
            .clone();
        assert_eq!(
            call(&token, "TaskList", json!({})).await.unwrap()["tasks"][0]["task_id"],
            id
        );
        assert!(
            call(&other, "TaskOutput", json!({"task_id":id}))
                .await
                .is_err()
        );
        assert!(
            call(&other, "TaskStop", json!({"task_id":id}))
                .await
                .is_err()
        );
        let mut args = json!({"task_id":id, "limit":4,"wait_ms":1000});
        let (mut out, mut err) = (String::new(), String::new());
        loop {
            let page = call(&token, "TaskOutput", args.clone()).await.unwrap();
            out.push_str(page["stdout"].as_str().unwrap());
            err.push_str(page["stderr"].as_str().unwrap());
            args["stdout_offset"] = page["stdout_offset"].clone();
            args["stderr_offset"] = page["stderr_offset"].clone();
            if page["status"] == "completed" && page["has_more"] == false {
                assert_eq!(page["exit_code"], 0);
                break;
            }
        }
        assert_eq!(out, "abcdefgh");
        assert_eq!(err, "oops");

        let short = call(
            &token,
            "Bash",
            json!({"command":"printf quick", "background_on_timeout":true,"timeout":1000}),
        )
        .await
        .unwrap();
        assert_eq!(short["text"], "quick");
        let resumed = call(&token,"Bash",json!({"command":"echo once >> runs; sleep 1.5; printf done", "background_on_timeout":true,"timeout":1000})).await.unwrap();
        assert_eq!(resumed["foreground_timed_out"], true);
        let output = call(
            &token,
            "TaskOutput",
            json!({"task_id":resumed["task_id"], "wait_ms":3000}),
        )
        .await
        .unwrap();
        assert_eq!(output["stdout"], "done");
        assert_eq!(
            std::fs::read_to_string(root.join("runs")).unwrap(),
            "once\n"
        );

        let id = call(&token, "Bash", start("sleep 60")).await.unwrap()["task_id"].clone();
        call(&token, "TaskStop", json!({"task_id":id}))
            .await
            .unwrap();
        assert_eq!(
            call(&token, "TaskOutput", json!({"task_id":id,"wait_ms":5000}))
                .await
                .unwrap()["cancelled"],
            true
        );
        let id = call(&token, "Bash", start("sleep 60")).await.unwrap()["task_id"].clone();
        update_grant_access(9021, "read_only");
        assert!(call(&token, "Bash", start("pwd")).await.is_err());
        assert!(
            call(&token, "TaskOutput", json!({"task_id":id}))
                .await
                .is_err()
        );
        let state = EXECUTIONS
            .read(json!({"execution_id":id,"wait_ms":5000}), &Origin::Local)
            .await
            .unwrap();
        assert_eq!(state["cancelled"], true);
        revoke_thread_grants(9021);
        revoke_thread_grants(9022);
        std::fs::remove_dir_all(root).unwrap();
    }
}

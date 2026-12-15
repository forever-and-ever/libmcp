//! Process fixture for two-phase release handoff tests.

use std::fs;
use std::io::{self, BufRead as _};
use std::path::PathBuf;
use std::time::Duration;

use libmcp::{
    FrameLimit, HandoffOutcome, LIBMCP_HANDOFF_SOCKET_ENV, LIBMCP_RELEASE_CHANNEL_ENV,
    ReleaseRuntime, SupervisorConfig, load_release, load_snapshot_file_from_env, run_supervised,
    write_frame_blocking, write_snapshot_file,
};
use libmcp_testkit as _;
use serde as _;
use serde_json::json;
use tempfile as _;

const SERVER: &str = "handoff-fixture";
const STATE_ENV: &str = "LIBMCP_TEST_HANDOFF_STATE";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    match std::env::args().nth(1).as_deref() {
        Some("duplex-host") => {
            let channel = path_env(LIBMCP_RELEASE_CHANNEL_ENV)?;
            let release = load_release(&channel, SERVER)?;
            return Ok(run_supervised(SupervisorConfig::try_new(
                SERVER,
                channel,
                release,
                Vec::new(),
            )?)?);
        }
        Some("duplex-worker") => return Ok(duplex()?),
        _ => {}
    }
    let successor = std::env::var_os(LIBMCP_HANDOFF_SOCKET_ENV).is_some();
    if successor && std::env::var_os("LIBMCP_TEST_HANDOFF_FAIL").is_some() {
        return Err(io::Error::other("injected successor initialization failure").into());
    }

    let mut release = ReleaseRuntime::discover(SERVER)?;
    if successor {
        let snapshot = load_snapshot_file_from_env::<serde_json::Value>(STATE_ENV, 1024)?
            .ok_or_else(|| io::Error::other("successor received no snapshot"))?;
        if snapshot != json!({"session": "preserved"}) {
            return Err(io::Error::other("successor received the wrong snapshot").into());
        }
        release.admit_successor()?;
        fs::write(path_env("LIBMCP_TEST_CHILD_MARKER")?, b"live\n")?;
        return Ok(());
    }

    if !release.observe()?.rollout_ready() {
        return Err(io::Error::other("fixture found no selected successor").into());
    }
    let capsule = write_snapshot_file(
        "libmcp-handoff-fixture",
        &json!({
            "session": "preserved"
        }),
    )?;
    let outcome = release.handoff(STATE_ENV, capsule.path(), Duration::from_secs(5));
    let result = match outcome {
        Ok(HandoffOutcome::Relinquish) => "relinquish\n".to_owned(),
        Ok(HandoffOutcome::Retained) => "retained:no-successor\n".to_owned(),
        Err(error) => format!("retained:{error}\n"),
    };
    fs::write(path_env("LIBMCP_TEST_PARENT_MARKER")?, result)?;
    Ok(())
}

fn path_env(name: &str) -> io::Result<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{name} is unset")))
}

// A synchronous worker writes progress before it reads the next frame. The
// final reply attests how many client notifications actually crossed the pipe.
fn duplex() -> io::Result<()> {
    let mut out = io::stdout().lock();
    let mut received = 0usize;
    for line in io::stdin().lock().lines() {
        let request: serde_json::Value = serde_json::from_str(&line?)?;
        let result = match request["method"].as_str() {
            Some("initialize") => json!({"capabilities":{},"serverInfo":{"version":"1"}}),
            Some("tools/list") => json!({"tools":[]}),
            Some("notifications/roots/list_changed") => {
                received += 1;
                continue;
            }
            Some("ping") => {
                if let Some(token) = request.pointer("/params/_meta/progressToken") {
                    let padding = "p".repeat(8192);
                    for step in 0..512 {
                        let notification = json!({"jsonrpc":"2.0","method":"notifications/progress",
                            "params":{"progressToken":token,"progress":step,"message":padding}});
                        write_frame_blocking(
                            &mut out,
                            &serde_json::to_vec(&notification)?,
                            FrameLimit::DEFAULT,
                        )?;
                    }
                }
                json!({"received":received})
            }
            _ => continue,
        };
        let reply = json!({"jsonrpc":"2.0","id":request["id"],"result":result});
        write_frame_blocking(&mut out, &serde_json::to_vec(&reply)?, FrameLimit::DEFAULT)?;
    }
    Ok(())
}

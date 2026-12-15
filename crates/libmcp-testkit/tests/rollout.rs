//! Failure-atomic release-channel and live-handoff acceptance tests.
#![cfg_attr(
    not(unix),
    allow(
        unused_crate_dependencies,
        reason = "live handoff is an explicitly Unix-only acceptance surface"
    )
)]
#![cfg(unix)]

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use libmcp::{
    FrameLimit, LIBMCP_RELEASE_CHANNEL_ENV, LIBMCP_RELEASE_GENERATION_ENV, ReleaseId,
    ReleaseManifest, ReleasePointer, ReleaseProvenance, StateCompatibility, TimedFrameReadOutcome,
    TimedFrameReader, write_frame_blocking,
};
use libmcp_testkit as _;
use serde as _;
use serde_json::json;

#[test]
fn successor_hydrates_before_the_incumbent_relinquishes() -> io::Result<()> {
    let fixture = fixture("parent")?;
    let parent = fixture.root.path().join("parent");
    let child = fixture.root.path().join("child");
    let status = Command::new(binary())
        .arg("parent")
        .env("XDG_RUNTIME_DIR", fixture.root.path())
        .env(LIBMCP_RELEASE_CHANNEL_ENV, &fixture.channel)
        .env(LIBMCP_RELEASE_GENERATION_ENV, "0".repeat(64))
        .env("LIBMCP_TEST_PARENT_MARKER", &parent)
        .env("LIBMCP_TEST_CHILD_MARKER", &child)
        .status()?;
    assert!(status.success());
    assert_eq!(fs::read_to_string(parent)?, "relinquish\n");
    wait_for(&child)?;
    assert_eq!(fs::read_to_string(child)?, "live\n");
    Ok(())
}

#[test]
fn failed_successor_leaves_the_incumbent_authoritative() -> io::Result<()> {
    let fixture = fixture("parent")?;
    let parent = fixture.root.path().join("parent-failed");
    let child = fixture.root.path().join("child-failed");
    let status = Command::new(binary())
        .arg("parent")
        .env("XDG_RUNTIME_DIR", fixture.root.path())
        .env(LIBMCP_RELEASE_CHANNEL_ENV, &fixture.channel)
        .env(LIBMCP_RELEASE_GENERATION_ENV, "0".repeat(64))
        .env("LIBMCP_TEST_PARENT_MARKER", &parent)
        .env("LIBMCP_TEST_CHILD_MARKER", &child)
        .env("LIBMCP_TEST_HANDOFF_FAIL", "1")
        .status()?;
    assert!(status.success());
    assert!(fs::read_to_string(parent)?.starts_with("retained:"));
    assert!(!child.exists());
    Ok(())
}

// Both pipes exceed their bounds concurrently. Notification traffic has no
// pending ID and can fill a mailbox sized for every admitted request. The
// host must keep consuming worker output instead of waiting inside a send.
#[test]
fn full_duplex_notifications_do_not_block_public_responses() -> io::Result<()> {
    let fixture = fixture("duplex-worker")?;
    let mut host = Command::new(binary())
        .arg("duplex-host")
        .env(LIBMCP_RELEASE_CHANNEL_ENV, &fixture.channel)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = host
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("no host stdin"))?;
    let output = host
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("no host stdout"))?;
    let mut reader = TimedFrameReader::new(output, FrameLimit::DEFAULT);
    let mut frames = 0;
    let mut read = || -> io::Result<serde_json::Value> {
        match reader.read_frame(Duration::from_secs(15))? {
            TimedFrameReadOutcome::Frame(bytes) => {
                frames += 1;
                Ok(serde_json::from_slice(&bytes)?)
            }
            other => Err(io::Error::other(format!(
                "duplex output stopped after {frames} frames: {other:?}"
            ))),
        }
    };

    write_frame_blocking(
        &mut input,
        br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
        FrameLimit::DEFAULT,
    )?;
    assert_eq!(read()?["id"], 1);
    write_frame_blocking(
        &mut input,
        br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        FrameLimit::DEFAULT,
    )?;
    write_frame_blocking(
        &mut input,
        br#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        FrameLimit::DEFAULT,
    )?;
    assert_eq!(read()?["id"], 2);

    let run = thread::scope(|scope| {
        let writer = scope.spawn(|| -> io::Result<()> {
            let mut send = |bytes: &[u8]| write_frame_blocking(&mut input, bytes, FrameLimit::DEFAULT);
            send(br#"{"jsonrpc":"2.0","id":3,"method":"ping","params":{"_meta":{"progressToken":"task"}}}"#)?;
            let frame = serde_json::to_vec(&json!({"jsonrpc":"2.0","method":"notifications/roots/list_changed",
                "params":{"_meta":{"reason":"c".repeat(8192)}}}))?;
            for _ in 0..512 {
                send(&frame)?;
            }
            send(br#"{"jsonrpc":"2.0","id":4,"method":"ping"}"#)
        });
        let result = (|| -> io::Result<()> {
            for step in 0..512 {
                if read()?["params"]["progress"] != step {
                    return Err(io::Error::other("lost or repeated progress"));
                }
            }
            let first = read()?;
            let last = read()?;
            if first["id"] != 3
                || first["result"]["received"] != 0
                || last["id"] != 4
                || last["result"]["received"] != 512
            {
                return Err(io::Error::other(
                    "duplex stream lost a notification or reply",
                ));
            }
            Ok(())
        })();
        if result.is_err() {
            let _killed = host.kill();
        }
        let sent = writer
            .join()
            .map_err(|_| io::Error::other("client writer panicked"))?;
        result.and(sent)
    });
    drop(input);
    let status = host.wait()?;
    run?;
    assert!(status.success());
    Ok(())
}

struct Fixture {
    root: tempfile::TempDir,
    channel: PathBuf,
}

fn fixture(mode: &str) -> io::Result<Fixture> {
    let root = tempfile::tempdir()?;
    let source = binary();
    let binary_sha256 = ReleaseId::digest_file(&source)?;
    let generation = ReleaseId::digest_bytes(b"handoff fixture release")?;
    let server_root = root.path().join("handoff-fixture");
    let release_dir = server_root.join("releases").join(generation.as_str());
    fs::create_dir_all(&release_dir)?;
    let executable = release_dir.join("server");
    let _copied = fs::copy(&source, &executable)?;
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
    let provenance = ReleaseProvenance::try_new(
        root.path().to_owned(),
        "1111111111111111111111111111111111111111",
        ReleaseId::try_new("2".repeat(64))?,
        "rustc test",
        "2026-08-09T00:00:00Z",
    )?;
    let manifest = ReleaseManifest::try_new(
        "handoff-fixture",
        generation,
        binary_sha256,
        executable,
        vec![mode.to_owned()],
        StateCompatibility::Stateless,
        provenance,
    )?;
    let manifest_path = release_dir.join("manifest.json");
    fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;
    fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o600))?;
    let channel = server_root.join("current.json");
    let pointer = ReleasePointer::try_new(manifest_path)?;
    fs::write(&channel, serde_json::to_vec(&pointer)?)?;
    fs::set_permissions(&channel, fs::Permissions::from_mode(0o600))?;
    Ok(Fixture { root, channel })
}

fn binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_handoff-fixture"))
}

fn wait_for(path: &Path) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !path.exists() {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("{} was not created", path.display()),
            ));
        }
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

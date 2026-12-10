//! Connecting through an SSH tunnel, against the fixture in `tests/docker`
//! (sshd plus a Redis on the container's loopback only). Needs Docker and
//! OpenSSH (`ssh`, `ssh-keygen`, `ssh-keyscan`):
//! `cargo test --test ssh -- --ignored --test-threads=1`.

mod ssh_support;
#[path = "support/mod.rs"]
mod support;

use std::{
    path::Path,
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};

use redis_rover::internals::{Action, RedisEvent, SshProfile, SshTarget, Tunnel, TunnelEvent};
use ssh_support::{keygen, SshFixture, REDIS_PORT, SSH_PORT, USER};
use support::Harness;

/// A failing `ssh` must end rrover well within this.
const FAIL_WITHIN: Duration = Duration::from_secs(30);

/// `rrover args…` with `config` (JSON5) as its only configuration. Returns
/// the output and the pid it ran as.
fn rrover(config: &str, args: &[&str]) -> (Output, u32) {
    static RUNS: AtomicU32 = AtomicU32::new(0);
    let run = RUNS.fetch_add(1, Ordering::Relaxed);
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("ssh-run-{}-{run}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a config dir");
    std::fs::write(dir.join("config.json5"), config).expect("write config");
    let child = Command::new(env!("CARGO_BIN_EXE_rrover"))
        .args(args)
        .env("REDIS_ROVER_CONFIG", &dir)
        .env("REDIS_ROVER_DATA", &dir)
        .env_remove("REDIS_URL")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("rrover runs");
    let pid = child.id();
    let out = child.wait_with_output().expect("rrover ends");
    let _ = std::fs::remove_dir_all(&dir);
    (out, pid)
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A config with profile `t`: the fixture's Redis through its sshd.
fn profile(fixture: &SshFixture, extra: &str) -> String {
    format!(
        r#"{{ profiles: {{ t: {{ url: "{}", ssh: {}, {extra} }} }} }}"#,
        fixture.redis_url(),
        fixture.ssh_block()
    )
}

/// What `pid` left behind: tunnel directories, and `ssh` processes still
/// forwarding to one of them.
fn leftovers(pid: u32) -> (Vec<String>, String) {
    let prefix = format!("rrover-ssh-{pid}-");
    let dirs = [std::env::temp_dir(), "/tmp".into()]
        .iter()
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(&prefix))
        .collect();
    let ps = Command::new("pgrep")
        .args(["-fl", &prefix])
        .output()
        .expect("pgrep runs");
    (dirs, String::from_utf8_lossy(&ps.stdout).trim().to_owned())
}

fn assert_nothing_left(pid: u32) {
    let (dirs, processes) = leftovers(pid);
    assert!(dirs.is_empty(), "tunnel directories left: {dirs:?}");
    assert!(processes.is_empty(), "ssh left running: {processes}");
}

#[test]
#[ignore = "needs Docker and OpenSSH"]
fn a_profile_reaches_redis_through_the_tunnel_and_cleans_up() {
    let fixture = SshFixture::start();
    let (out, pid) = rrover(&profile(&fixture, ""), &["t", "--probe"]);
    let report = stdout(&out);
    assert!(out.status.success(), "{report}{}", stderr(&out));
    assert!(
        report.contains(&format!("ssh 127.0.0.1 → redis://127.0.0.1:{REDIS_PORT}")),
        "{report}"
    );
    assert!(report.contains("PONG"), "{report}");
    assert!(report.contains("role      master"), "{report}");
    assert_nothing_left(pid);

    // The same URL without the tunnel names nothing on this machine.
    let (out, _) = rrover("{}", &["--url", &fixture.redis_url(), "--probe"]);
    assert!(!out.status.success(), "{}", stdout(&out));
}

/// `kill`, a process manager, or a closed tmux pane signals rrover alone:
/// `ssh` must not outlive it.
#[test]
#[ignore = "needs Docker and OpenSSH"]
fn a_stop_signal_stops_ssh_too() {
    let fixture = SshFixture::start();
    let dir =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("ssh-signal-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a config dir");
    // Busy after the tunnel is up: the password command runs then.
    let config = profile(&fixture, r#"password_command: "sleep 60; echo x""#);
    std::fs::write(dir.join("config.json5"), config).expect("write config");
    let mut child = Command::new(env!("CARGO_BIN_EXE_rrover"))
        .args(["t", "--probe"])
        .env("REDIS_ROVER_CONFIG", &dir)
        .env("REDIS_ROVER_DATA", &dir)
        .env_remove("REDIS_URL")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("rrover runs");
    let pid = child.id();

    let started = Instant::now();
    while leftovers(pid).1.is_empty() {
        assert!(started.elapsed() < FAIL_WITHIN, "the tunnel never came up");
        std::thread::sleep(Duration::from_millis(50));
    }
    // Let `ssh` log in and the forward come up.
    std::thread::sleep(Duration::from_secs(1));

    // A Ctrl-C typed while the external editor has the terminal reaches
    // the whole process group: `ssh` must not drop the tunnel for it.
    let (_, processes) = leftovers(pid);
    let ssh_pid = processes
        .split_whitespace()
        .next()
        .expect("an ssh pid")
        .to_owned();
    for signal in ["-INT", "-QUIT"] {
        let _ = Command::new("kill").args([signal, &ssh_pid]).status();
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            leftovers(pid).1.starts_with(&ssh_pid),
            "ssh died of SIG{}",
            &signal[1..]
        );
    }

    let killed = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .expect("kill runs");
    assert!(killed.success());

    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait") {
            break status;
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "rrover ignored SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(!status.success());
    std::thread::sleep(Duration::from_millis(300));
    assert_nothing_left(pid);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The tunnel comes up whatever the URL; when the SSH host can't reach
/// the server, the error says so instead of only "connection closed".
#[test]
#[ignore = "needs Docker and OpenSSH"]
fn a_server_the_ssh_host_cant_reach_is_named_as_such() {
    let fixture = SshFixture::start();
    let config = format!(
        r#"{{ profiles: {{ t: {{ url: "redis://127.0.0.1:{}", ssh: {} }} }} }}"#,
        REDIS_PORT + 1,
        fixture.ssh_block()
    );
    let (out, pid) = rrover(&config, &["t", "--probe"]);
    assert!(!out.status.success(), "{}", stdout(&out));
    let error = stderr(&out);
    assert!(
        error.contains("the SSH host could not reach the server"),
        "{error}"
    );
    assert!(error.contains("open failed"), "{error}");
    assert_nothing_left(pid);
}

#[test]
#[ignore = "needs Docker and OpenSSH"]
fn print_target_shows_the_tunnel_without_running_ssh() {
    // No fixture: nothing answers, and nothing has to.
    let config = r#"{ profiles: { t: { url: "redis://127.0.0.1:6379", ssh: { host: "no-such-host.invalid", user: "ops" } } } }"#;
    let (out, pid) = rrover(config, &["t", "--print-target"]);
    let report = stdout(&out);
    assert!(out.status.success(), "{report}{}", stderr(&out));
    let rows: Vec<String> = report
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    for expected in [
        "ssh ops@no-such-host.invalid (profile t)",
        "environment unknown (ssh tunnel)",
        "read-only yes (environment default)",
    ] {
        assert!(rows.iter().any(|r| r == expected), "{expected}:\n{report}");
    }
    assert_nothing_left(pid);
}

#[test]
#[ignore = "needs Docker and OpenSSH"]
fn a_password_command_authenticates_through_the_tunnel() {
    // Made for this run only, so no password is written in the source.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let password = format!("rr{:x}{nanos:x}", std::process::id());
    let fixture = SshFixture::start_with_password(&password);
    let config = profile(
        &fixture,
        &format!(r#"password_command: "printf {password}""#),
    );
    let (out, _) = rrover(&config, &["t", "--probe"]);
    let report = stdout(&out);
    assert!(out.status.success(), "{report}{}", stderr(&out));
    assert!(report.contains("PONG"), "{report}");
    assert!(!report.contains(&password), "{report}");
}

#[test]
#[ignore = "needs Docker and OpenSSH"]
fn an_untrusted_host_key_is_refused_fast_and_leaves_nothing() {
    let fixture = SshFixture::start();
    std::fs::write(fixture.known_hosts(), "").expect("empty known_hosts");
    let started = Instant::now();
    let (out, pid) = rrover(&profile(&fixture, ""), &["t", "--probe"]);
    let err = stderr(&out);
    assert!(!out.status.success(), "{}", stdout(&out));
    assert!(
        started.elapsed() < FAIL_WITHIN,
        "took {:?}",
        started.elapsed()
    );
    assert!(err.contains("Host key verification failed"), "{err}");
    assert_nothing_left(pid);
}

#[test]
#[ignore = "needs Docker and OpenSSH"]
fn a_refused_key_is_reported_fast_and_leaves_nothing() {
    let fixture = SshFixture::start();
    keygen(&fixture.dir().join("id")); // a new key the server doesn't know
    let started = Instant::now();
    let (out, pid) = rrover(&profile(&fixture, ""), &["t", "--probe"]);
    let err = stderr(&out);
    assert!(!out.status.success(), "{}", stdout(&out));
    assert!(
        started.elapsed() < FAIL_WITHIN,
        "took {:?}",
        started.elapsed()
    );
    assert!(err.contains("Permission denied"), "{err}");
    assert_nothing_left(pid);
}

fn ssh_target(fixture: &SshFixture) -> SshTarget {
    SshTarget::from_profile(&SshProfile {
        host: "127.0.0.1".into(),
        user: Some(USER.into()),
        port: Some(SSH_PORT),
        identity_file: Some(fixture.key()),
        jump: None,
        options: vec![
            format!("UserKnownHostsFile={}", fixture.known_hosts().display()),
            "StrictHostKeyChecking=yes".into(),
            "IdentitiesOnly=yes".into(),
            "BatchMode=yes".into(),
        ],
    })
    .expect("a valid ssh target")
}

/// The runner's connections all go through one tunnel, as the app's do.
#[tokio::test]
#[ignore = "needs Docker and OpenSSH"]
async fn the_keyspace_loads_through_the_tunnel() {
    let fixture = SshFixture::start();
    for i in 0..30 {
        fixture.cli(&["SET", &format!("ssh:key:{i}"), "v"]);
    }
    let remote = redis::ConnectionAddr::Tcp("127.0.0.1".into(), REDIS_PORT);
    let tunnel = Tunnel::open(&ssh_target(&fixture), "127.0.0.1", REDIS_PORT, false)
        .await
        .expect("the tunnel opens");
    let info = redis::IntoConnectionInfo::into_connection_info("redis://127.0.0.1")
        .expect("a URL")
        .set_addr(tunnel.local().addr(&remote));
    let client = redis::Client::open(info).expect("a client");
    let mut h = Harness::new(client, true).await;
    let mut keys = h.fetch_all_pages().await;
    keys.sort();
    assert_eq!(keys.len(), 30, "{keys:?}");
    assert!(keys.iter().all(|k| k.starts_with("ssh:key:")), "{keys:?}");
    h.shutdown().await;
    tunnel.close().await;
}

/// The runner loads keys again, retrying while its connections reconnect.
async fn loads_again(h: &mut Harness, within: Duration) {
    let deadline = Instant::now() + within;
    loop {
        h.send(RedisEvent::FetchKeys);
        let answer = h
            .expect("keys or a failure", |a| {
                matches!(
                    a,
                    Action::LoadKeysIntoKeySpace | Action::KeysLoadAborted | Action::Error(_)
                )
            })
            .await;
        eprintln!("after the restart: {answer:?}");
        if answer == Action::LoadKeysIntoKeySpace {
            // Late answers to the failed attempts.
            h.drain(Duration::from_millis(500)).await;
            return;
        }
        assert!(
            Instant::now() < deadline,
            "no keys after the tunnel came back"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// A cut tunnel is restarted on the same local end, and the session's
/// connections carry on through it.
#[tokio::test]
#[ignore = "needs Docker and OpenSSH"]
async fn a_cut_tunnel_is_restarted_and_the_session_carries_on() {
    let fixture = SshFixture::start();
    fixture.cli(&["SET", "before", "1"]);
    let remote = redis::ConnectionAddr::Tcp("127.0.0.1".into(), REDIS_PORT);
    let tunnel = Tunnel::open(&ssh_target(&fixture), "127.0.0.1", REDIS_PORT, false)
        .await
        .expect("the tunnel opens");
    let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    tunnel.on_event(move |event| {
        let _ = events_tx.send(event);
    });
    let info = redis::IntoConnectionInfo::into_connection_info("redis://127.0.0.1")
        .expect("a URL")
        .set_addr(tunnel.local().addr(&remote));
    let mut h = Harness::new(redis::Client::open(info).expect("a client"), true).await;
    assert_eq!(h.fetch_all_pages().await, vec!["before".to_owned()]);

    let started = Instant::now();
    fixture.cut_sessions();
    for expected in [TunnelEvent::Lost, TunnelEvent::Restored] {
        let event = tokio::time::timeout(Duration::from_secs(20), events.recv())
            .await
            .ok()
            .flatten();
        assert_eq!(event, Some(expected));
    }
    eprintln!("tunnel back after {:?}", started.elapsed());

    fixture.cli(&["SET", "after", "1"]);
    loads_again(&mut h, Duration::from_secs(15)).await;
    let mut keys = h.fetch_all_pages().await;
    keys.sort();
    assert_eq!(keys, vec!["after".to_owned(), "before".to_owned()]);
    h.shutdown().await;
    tunnel.close().await;
}

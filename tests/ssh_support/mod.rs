//! Starts the SSH fixture in `tests/docker` (sshd plus a Redis on the
//! container's loopback) for one test and removes it on drop. The client key
//! and `known_hosts` are made fresh for each fixture: nothing in `~/.ssh` is
//! read or written, and host keys are checked, not skipped.

#![allow(dead_code)]

use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Once,
    time::{Duration, Instant},
};

const IMAGE: &str = "rrover-test-ssh";
/// sshd, published on the host.
pub const SSH_PORT: u16 = 7300;
/// Redis inside the container, on its loopback only.
pub const REDIS_PORT: u16 = 6399;
pub const USER: &str = "rover";

fn docker(args: &[&str]) -> std::process::Output {
    Command::new("docker")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("docker runs")
}

fn build_image() {
    static BUILD: Once = Once::new();
    BUILD.call_once(|| {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/docker");
        let dockerfile = dir.join("ssh.Dockerfile");
        let out = docker(&[
            "build",
            "-q",
            "-t",
            IMAGE,
            "-f",
            dockerfile.to_str().expect("UTF-8 path"),
            dir.to_str().expect("UTF-8 path"),
        ]);
        assert!(
            out.status.success(),
            "docker build failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    });
}

/// `ssh-keygen` an unencrypted ed25519 key at `path`.
pub fn keygen(path: &Path) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(path.with_extension("pub"));
    let out = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "rrover-test", "-f"])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .expect("ssh-keygen runs");
    assert!(out.status.success(), "ssh-keygen failed");
}

/// The running fixture. Dropping it removes the container, also when the
/// test panics.
pub struct SshFixture {
    name: String,
    dir: PathBuf,
    password: Option<String>,
}

impl SshFixture {
    pub fn start() -> Self {
        Self::launch(None)
    }

    /// Redis requires `password` (`requirepass`).
    pub fn start_with_password(password: &str) -> Self {
        Self::launch(Some(password))
    }

    fn launch(password: Option<&str>) -> Self {
        build_image();
        let dir =
            Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("ssh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a fixture dir");
        let key = dir.join("id");
        keygen(&key);
        let pubkey = std::fs::read_to_string(key.with_extension("pub")).expect("public key");

        let name = format!("rrover-test-ssh-{}", std::process::id());
        let _ = docker(&["rm", "-f", &name]);
        let key_env = format!("RROVER_FIXTURE_PUBKEY={}", pubkey.trim());
        let auth_env = password.map(|p| format!("RROVER_FIXTURE_PASSWORD={p}"));
        // Loopback only: nothing outside this machine reaches the fixture.
        let publish = format!("127.0.0.1:{SSH_PORT}:22");
        let mut args = vec!["run", "-d", "--name", &name, "-p", &publish, "-e", &key_env];
        if let Some(env) = &auth_env {
            args.extend(["-e", env]);
        }
        args.push(IMAGE);
        let out = docker(&args);
        if !out.status.success() {
            // `run` may have created the container before failing (a port
            // in use): don't leave it behind.
            let _ = docker(&["rm", "-f", &name]);
            panic!(
                "docker run failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let fixture = Self {
            name,
            dir,
            password: password.map(str::to_owned),
        };
        fixture.wait_ready();
        fixture
    }

    /// Until Redis is up and sshd hands out its host keys, which go into
    /// this fixture's `known_hosts`.
    fn wait_ready(&self) {
        let deadline = Instant::now() + Duration::from_mins(1);
        loop {
            let ready = docker(&["exec", &self.name, "test", "-f", "/data/ready"])
                .status
                .success();
            let scan = Command::new("ssh-keyscan")
                .args(["-T", "2", "-p", &SSH_PORT.to_string(), "127.0.0.1"])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .expect("ssh-keyscan runs");
            if ready && !scan.stdout.is_empty() {
                std::fs::write(self.known_hosts(), &scan.stdout).expect("write known_hosts");
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the ssh fixture never became ready"
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn key(&self) -> PathBuf {
        self.dir.join("id")
    }

    pub fn known_hosts(&self) -> PathBuf {
        self.dir.join("known_hosts")
    }

    /// The URL of the fixture's Redis as seen from the SSH host.
    #[allow(clippy::unused_self)] // reads as a property of the running fixture
    pub fn redis_url(&self) -> String {
        format!("redis://127.0.0.1:{REDIS_PORT}")
    }

    /// The JSON5 `ssh` block for this fixture. `BatchMode` makes a refused
    /// key fail instead of prompting for a password.
    pub fn ssh_block(&self) -> String {
        format!(
            r#"{{ host: "127.0.0.1", port: {SSH_PORT}, user: "{USER}", identity_file: "{}", options: ["UserKnownHostsFile={}", "StrictHostKeyChecking=yes", "IdentitiesOnly=yes", "BatchMode=yes"] }}"#,
            self.key().display(),
            self.known_hosts().display(),
        )
    }

    /// `redis-cli args…` inside the container; its output.
    pub fn cli(&self, args: &[&str]) -> String {
        let auth = self.password.as_ref().map(|p| format!("REDISCLI_AUTH={p}"));
        let port = REDIS_PORT.to_string();
        let mut full = vec!["exec"];
        if let Some(env) = &auth {
            full.extend(["-e", env]);
        }
        full.extend([self.name.as_str(), "redis-cli", "-p", &port]);
        full.extend_from_slice(args);
        let out = docker(&full);
        assert!(out.status.success(), "redis-cli {args:?} failed");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// End every SSH session (the tunnels), keeping sshd up for new ones.
    pub fn cut_sessions(&self) {
        let out = docker(&["exec", &self.name, "pkill", "-f", &format!("sshd.*{USER}")]);
        assert!(out.status.success(), "no ssh session to cut");
    }
}

impl Drop for SshFixture {
    fn drop(&mut self) {
        let _ = docker(&["rm", "-f", &self.name]);
    }
}

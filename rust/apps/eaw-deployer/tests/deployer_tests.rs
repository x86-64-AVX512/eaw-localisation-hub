//! Unit and live loopback SSH/SFTP integration tests for `eaw-deployer`.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::Read;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, UNIX_EPOCH};

use eaw_deployer::deployment_core::{
    RawDeploymentRequest, RemoteDeploymentParams, create_server_payload, deployment_id,
    fingerprint_sha256, remote_deployment_command, remote_inspection_command, shell_quote,
    validate_deployment_request,
};
use eaw_deployer::ssh_client::SshConnection;
use flate2::read::GzDecoder;
use russh::keys::{Algorithm, HashAlg, PrivateKey};
use russh::server::{Auth, ChannelOpenHandle, Msg, Server as _, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId};
use russh_sftp::protocol::{
    FileAttributes, Handle, OpenFlags, SftpHandle, SftpString, Status, StatusCode, Version,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use tar::Archive;
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use uuid::Uuid;

fn raw_request(json_val: serde_json::Value) -> RawDeploymentRequest {
    serde_json::from_value(json_val).expect("valid raw JSON")
}

#[test]
fn validates_ssh_targets_and_refuses_dangerous_remote_roots() {
    let valid = validate_deployment_request(raw_request(json!({
        "host": "203.0.113.10",
        "port": 22,
        "username": "root",
        "remoteRoot": "/opt/eaw-localisation-hub/",
        "password": "secret"
    })))
    .unwrap();
    assert_eq!(valid.remote_root, "/opt/eaw-localisation-hub");
    assert_eq!(valid.port, 22);

    for bad_root in ["/", "/opt/../root", "/opt/..", "relative/path", "/opt/a b"] {
        let err = validate_deployment_request(raw_request(json!({
            "host": "203.0.113.10",
            "port": 22,
            "username": "root",
            "remoteRoot": bad_root,
            "password": "secret"
        })))
        .unwrap_err();
        assert!(
            err.contains("безопасным абсолютным"),
            "root={bad_root}: {err}"
        );
    }

    let err = validate_deployment_request(raw_request(json!({
        "host": "host; reboot",
        "port": 22,
        "username": "root",
        "remoteRoot": "/opt/hub",
        "password": "secret"
    })))
    .unwrap_err();
    assert!(err.contains("адрес VPS"), "{err}");

    let err = validate_deployment_request(raw_request(json!({
        "host": "203.0.113.10",
        "port": 70000,
        "username": "root",
        "remoteRoot": "/opt/hub",
        "password": "secret"
    })))
    .unwrap_err();
    assert!(err.contains("SSH-порт"), "{err}");

    let err = validate_deployment_request(raw_request(json!({
        "host": "203.0.113.10",
        "port": 22,
        "username": "root",
        "remoteRoot": "/opt/hub"
    })))
    .unwrap_err();
    assert!(err.contains("пароль или SSH-ключ"), "{err}");
}

#[test]
fn pins_host_keys_quotes_shell_values_and_formats_deployment_id() {
    assert_eq!(
        fingerprint_sha256(b"host-key"),
        "SHA256:CfEOS9w3pHE4KlqjcQFwWyWMmyRvvPoehydyMhTxpzg"
    );
    assert_eq!(shell_quote("a'b"), r#"'a'"'"'b'"#);

    // 2026-09-01T12:34:56Z in Unix seconds
    let ts = UNIX_EPOCH + Duration::from_secs(1_788_266_096);
    assert_eq!(
        deployment_id("0.8.6F4", ts).unwrap(),
        "0.8.6F4-20260901T123456Z"
    );

    // Verify ssh_key PublicKey fingerprint matches raw OpenSSH wire bytes SHA-256.
    let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let pub_key = key.public_key();
    let wire_bytes = pub_key.to_bytes().unwrap();
    assert_eq!(
        fingerprint_sha256(&wire_bytes),
        pub_key.fingerprint(HashAlg::Sha256).to_string()
    );
}

#[test]
fn remote_deployment_script_preserves_state_and_enforces_security_baseline() {
    let digest = "a".repeat(64);
    let command = remote_deployment_command(&RemoteDeploymentParams {
        remote_root: "/opt/eaw-localisation-hub",
        upload_path: "/tmp/release.tar.gz",
        release_id: "0.8.9-beta.6-test",
        expected_digest: &digest,
        prefer_offline: false,
    })
    .unwrap();
    for required in [
        "sha256sum -c -",
        "! -name '.env'",
        "! -name 'docker-compose.override.yml'",
        "! -name 'compose.override.yaml'",
        "! -name rollbacks -exec rm -rf -- {} + 2>/dev/null || true",
        "Deployment failed; restoring previous release.",
        "trying the existing server image as an offline base.",
        "Dockerfile.incremental",
        "docker compose up -d --no-build server",
        "/health",
        "docker compose build --pull server",
        "org.eawhub.runtime-security",
        "Offline base lacks the required Node.js and CA security baseline",
    ] {
        assert!(command.contains(required), "missing: {required}");
    }

    assert!(
        remote_deployment_command(&RemoteDeploymentParams {
            remote_root: "/opt/hub",
            upload_path: "/tmp/a.tar.gz",
            release_id: "../bad",
            expected_digest: &digest,
            prefer_offline: false,
        })
        .is_err()
    );
    assert!(
        remote_deployment_command(&RemoteDeploymentParams {
            remote_root: "/opt/hub",
            upload_path: "/tmp/a.tar.gz",
            release_id: "ok",
            expected_digest: "not-hex",
            prefer_offline: false,
        })
        .is_err()
    );
}

#[test]
fn server_payload_excludes_secrets_preserves_modes_and_cleans_up_on_drop() {
    let root =
        std::env::temp_dir().join(format!("eaw-deployer-fixture-{}", Uuid::new_v4().simple()));
    for dir in [
        "apps/server",
        "packages/shared",
        "deploy/backups",
        "deploy/rollbacks",
        "scripts",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    for (rel, body) in [
        ("Dockerfile", "FROM scratch"),
        ("package.json", "{}"),
        ("package-lock.json", "{}"),
        ("VERSION", "0.8.9-beta.6"),
        ("apps/server/main.mjs", "export {}"),
        ("packages/shared/constants.mts", "export {}"),
        ("deploy/docker-compose.yml", "services: {}"),
        ("deploy/install.sh", "#!/bin/sh\necho ok\n"),
        ("scripts/manage-server.mjs", "export {}"),
        ("scripts/check-node-runtime.mjs", "export {}"),
        ("deploy/.env", "SECRET=yes"),
        ("deploy/docker-compose.override.yml", "LOCAL_TLS=yes"),
        ("deploy/compose.override.yaml", "LOCAL_PATH=yes"),
        ("deploy/backups/private.enc", "private"),
        ("deploy/rollbacks/old.tar.gz", "old"),
        ("deploy/debug.log", "log"),
        ("deploy/partial.tmp", "tmp"),
    ] {
        fs::write(root.join(rel), body).unwrap();
    }

    let archive_path;
    {
        let payload = create_server_payload(&root, "0.8.9-beta.6").unwrap();
        archive_path = payload.archive_path.clone();
        assert_eq!(payload.digest.len(), 64);

        let actual_digest = hex::encode(Sha256::digest(fs::read(&payload.archive_path).unwrap()));
        assert_eq!(payload.digest, actual_digest);

        let mut archive = Archive::new(GzDecoder::new(File::open(&payload.archive_path).unwrap()));
        let mut entries: BTreeMap<String, (u32, Vec<u8>)> = BTreeMap::new();
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let path = entry.path().unwrap().to_string_lossy().replace('\\', "/");
            let mode = entry.header().mode().unwrap();
            let mut content = Vec::new();
            entry.read_to_end(&mut content).unwrap();
            entries.insert(path, (mode, content));
        }

        for required in [
            "Dockerfile",
            "package.json",
            "package-lock.json",
            "VERSION",
            "apps/server/main.mjs",
            "packages/shared/constants.mts",
            "deploy/docker-compose.yml",
            "deploy/install.sh",
            "scripts/manage-server.mjs",
            "scripts/check-node-runtime.mjs",
            "deployment.json",
        ] {
            assert!(entries.contains_key(required), "missing entry: {required}");
        }
        assert_eq!(entries["deploy/install.sh"].0, 0o755);

        let manifest: serde_json::Value =
            serde_json::from_slice(&entries["deployment.json"].1).unwrap();
        assert_eq!(manifest["version"], "0.8.9-beta.6");

        for name in entries.keys() {
            assert!(
                !name.contains(".env")
                    && !name.contains("override")
                    && !name.contains("backups")
                    && !name.contains("rollbacks")
                    && !name.ends_with(".log")
                    && !name.ends_with(".tmp"),
                "forbidden entry leaked into payload: {name}"
            );
        }
    }

    assert!(
        !archive_path.exists(),
        "temporary server archive must be cleaned up on Drop"
    );
    let _ = fs::remove_dir_all(&root);
}

#[derive(Clone)]
struct MockSshServer {
    allowed_pubkey: russh::keys::PublicKey,
    uploaded_files: Arc<StdMutex<HashMap<String, Vec<u8>>>>,
}

impl russh::server::Server for MockSshServer {
    type Handler = MockSshSession;

    fn new_client(&mut self, _: Option<SocketAddr>) -> Self::Handler {
        MockSshSession {
            allowed_pubkey: self.allowed_pubkey.clone(),
            uploaded_files: Arc::clone(&self.uploaded_files),
            channels: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

struct MockSshSession {
    allowed_pubkey: russh::keys::PublicKey,
    uploaded_files: Arc<StdMutex<HashMap<String, Vec<u8>>>>,
    channels: Arc<Mutex<HashMap<ChannelId, Channel<Msg>>>>,
}

impl russh::server::Handler for MockSshSession {
    type Error = russh::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        if user == "deployer" && password == "correct-password" {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        if user == "deployer" && key.public_key == &self.allowed_pubkey {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.lock().await.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel_id: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let cmd = String::from_utf8_lossy(data);
        session.channel_success(channel_id)?;
        if cmd.contains("VERSION") {
            session.data(channel_id, "0.8.9-beta.5\n")?;
            session.exit_status_request(channel_id, 0)?;
        } else if cmd == "fail-me" {
            session.extended_data(channel_id, 1, "boom stderr\n")?;
            session.exit_status_request(channel_id, 42)?;
        } else {
            session.data(channel_id, "line-1\nline-2\n")?;
            session.extended_data(channel_id, 1, "warn-1\n")?;
            session.exit_status_request(channel_id, 0)?;
        }
        session.eof(channel_id)?;
        session.close(channel_id)?;
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel_id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if name == "sftp"
            && let Some(channel) = self.channels.lock().await.remove(&channel_id)
        {
            session.channel_success(channel_id)?;
            let sftp = MockSftp {
                uploaded_files: Arc::clone(&self.uploaded_files),
                open_handles: HashMap::new(),
            };
            tokio::spawn(async move {
                russh_sftp::server::run(channel.into_stream(), sftp).await;
            });
        } else {
            session.channel_failure(channel_id)?;
        }
        Ok(())
    }
}

struct MockSftp {
    uploaded_files: Arc<StdMutex<HashMap<String, Vec<u8>>>>,
    open_handles: HashMap<Vec<u8>, String>,
}

impl russh_sftp::server::Handler for MockSftp {
    type Error = StatusCode;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn init(
        &mut self,
        _version: u32,
        _extensions: HashMap<String, String>,
    ) -> Result<Version, Self::Error> {
        Ok(Version::new())
    }

    async fn open(
        &mut self,
        id: u32,
        filename: SftpString,
        _pflags: OpenFlags,
        _attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        let name = filename.to_string();
        let handle = format!("h-{}", self.open_handles.len()).into_bytes();
        self.open_handles.insert(handle.clone(), name.clone());
        self.uploaded_files.lock().unwrap().insert(name, Vec::new());
        Ok(Handle {
            id,
            handle: SftpHandle::from(handle),
        })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, Self::Error> {
        let name = self
            .open_handles
            .get(handle.as_bytes())
            .ok_or(StatusCode::Failure)?;
        let mut files = self.uploaded_files.lock().unwrap();
        let buf = files.get_mut(name).ok_or(StatusCode::Failure)?;
        let start = offset as usize;
        let end = start + data.len();
        if buf.len() < end {
            buf.resize(end, 0);
        }
        buf[start..end].copy_from_slice(&data);
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: "Ok".into(),
            language_tag: "en-US".into(),
        })
    }

    async fn close(&mut self, id: u32, handle: SftpHandle) -> Result<Status, Self::Error> {
        self.open_handles.remove(handle.as_bytes());
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: "Ok".into(),
            language_tag: "en-US".into(),
        })
    }
}

#[tokio::test]
async fn ssh_pinning_encrypted_key_auth_exec_and_sftp_upload_work_end_to_end() {
    let server_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let expected_fp = server_key
        .public_key()
        .fingerprint(HashAlg::Sha256)
        .to_string();

    let client_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let client_pubkey = client_key.public_key().clone();
    let encrypted_key = client_key
        .encrypt(&mut rand::rng(), b"key-passphrase-123")
        .unwrap();
    let temp_dir = std::env::temp_dir().join(format!("eaw-ssh-test-{}", Uuid::new_v4().simple()));
    fs::create_dir_all(&temp_dir).unwrap();
    let key_path = temp_dir.join("id_ed25519");
    fs::write(
        &key_path,
        encrypted_key
            .to_openssh(russh::keys::ssh_key::LineEnding::LF)
            .unwrap()
            .as_str(),
    )
    .unwrap();

    let uploaded_files = Arc::new(StdMutex::new(HashMap::new()));
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server_config = Arc::new(russh::server::Config {
        auth_rejection_time: Duration::from_millis(50),
        auth_rejection_time_initial: Some(Duration::from_millis(0)),
        keys: vec![server_key],
        ..Default::default()
    });
    let mut server = MockSshServer {
        allowed_pubkey: client_pubkey,
        uploaded_files: Arc::clone(&uploaded_files),
    };
    let server_task = tokio::spawn(async move {
        let _ = server.run_on_socket(server_config, &listener).await;
    });

    // 1. Missing fingerprint with allow_untrusted=false must be rejected.
    let untrusted_req = validate_deployment_request(raw_request(json!({
        "host": "127.0.0.1",
        "port": port,
        "username": "deployer",
        "remoteRoot": "/opt/eaw-hub",
        "password": "correct-password"
    })))
    .unwrap();
    assert!(SshConnection::connect(&untrusted_req, false).await.is_err());

    // 2. Wrong fingerprint with allow_untrusted=false must be rejected.
    let wrong_fp_req = validate_deployment_request(raw_request(json!({
        "host": "127.0.0.1",
        "port": port,
        "username": "deployer",
        "remoteRoot": "/opt/eaw-hub",
        "password": "correct-password",
        "hostFingerprint": "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
    })))
    .unwrap();
    assert!(SshConnection::connect(&wrong_fp_req, false).await.is_err());

    // 3. Inspection with allow_untrusted=true returns exact fingerprint and remote VERSION.
    let conn = SshConnection::connect(&untrusted_req, true).await.unwrap();
    assert_eq!(conn.fingerprint, expected_fp);
    let inspect_out = conn
        .execute(&remote_inspection_command("/opt/eaw-hub"), |_, _| {})
        .await
        .unwrap();
    assert_eq!(inspect_out.stdout.trim(), "0.8.9-beta.5");
    conn.close().await;

    // 4. Pinned fingerprint + encrypted Ed25519 private key auth + streaming exec + SFTP upload.
    let key_req = validate_deployment_request(raw_request(json!({
        "host": "127.0.0.1",
        "port": port,
        "username": "deployer",
        "remoteRoot": "/opt/eaw-hub",
        "privateKeyPath": key_path.to_string_lossy(),
        "privateKeyPassphrase": "key-passphrase-123",
        "hostFingerprint": expected_fp
    })))
    .unwrap();
    let conn = SshConnection::connect(&key_req, false).await.unwrap();

    let mut streamed: Vec<(String, String)> = Vec::new();
    let exec_ok = conn
        .execute("echo-test", |kind, line| {
            streamed.push((kind.to_owned(), line.to_owned()));
        })
        .await
        .unwrap();
    assert!(exec_ok.stdout.contains("line-2"));
    assert!(streamed.contains(&("stdout".into(), "line-1".into())));
    assert!(streamed.contains(&("stdout".into(), "line-2".into())));
    assert!(streamed.contains(&("stderr".into(), "warn-1".into())));

    let exec_err = conn.execute("fail-me", |_, _| {}).await.unwrap_err();
    assert!(exec_err.contains("кодом 42"), "{exec_err}");
    assert!(exec_err.contains("boom stderr"), "{exec_err}");

    let payload_file = temp_dir.join("upload.bin");
    let expected_bytes: Vec<u8> = (0..150_000usize).map(|i| (i % 251) as u8).collect();
    fs::write(&payload_file, &expected_bytes).unwrap();
    conn.upload(&payload_file, "/tmp/eaw-hub-test.tar.gz")
        .await
        .unwrap();
    conn.close().await;

    let received = uploaded_files
        .lock()
        .unwrap()
        .get("/tmp/eaw-hub-test.tar.gz")
        .cloned()
        .expect("uploaded file present");
    assert_eq!(received.len(), expected_bytes.len());
    assert_eq!(Sha256::digest(&received), Sha256::digest(&expected_bytes));

    server_task.abort();
    let _ = fs::remove_dir_all(&temp_dir);
}

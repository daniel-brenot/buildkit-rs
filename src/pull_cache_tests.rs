use super::*;
use oci_distribution::client::ClientProtocol;
use oci_distribution::secrets::RegistryAuth;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

fn digest(bytes: &[u8]) -> String {
    format!(
        "sha256:{}",
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    )
}

struct Registry {
    address: String,
    revision: Arc<AtomicUsize>,
    fail: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<String>>>,
    stopped: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Registry {
    fn start(require_auth: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let revision = Arc::new(AtomicUsize::new(0));
        let fail = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (rev, failed, stop, seen) = (
            revision.clone(),
            fail.clone(),
            stopped.clone(),
            requests.clone(),
        );
        let worker = std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let (mut conn, _) = match listener.accept() {
                    Ok(c) => c,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(e) => panic!("accept: {e}"),
                };
                conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut request = Vec::new();
                let mut byte = [0u8];
                while !request.ends_with(b"\r\n\r\n") {
                    if conn.read(&mut byte).unwrap_or(0) == 0 {
                        break;
                    }
                    request.push(byte[0]);
                }
                let request = String::from_utf8_lossy(&request);
                let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                seen.lock().unwrap().push(path.clone());
                let layer = b"fixture layer";
                let config = serde_json::to_vec(&serde_json::json!({
                    "architecture":"arm64", "os":"linux",
                    "config":{"Cmd":[format!("revision-{}", rev.load(Ordering::Relaxed))]},
                    "rootfs":{"type":"layers", "diff_ids":[digest(layer)]}
                }))
                .unwrap();
                let manifest = serde_json::to_vec(&serde_json::json!({
                    "schemaVersion":2,
                    "mediaType":"application/vnd.oci.image.manifest.v1+json",
                    "config":{"mediaType":"application/vnd.oci.image.config.v1+json", "digest":digest(&config), "size":config.len()},
                    "layers":[{"mediaType":IMAGE_LAYER_GZIP_MEDIA_TYPE, "digest":digest(layer), "size":layer.len()}]
                })).unwrap();
                let authenticated = request.lines().any(|line| {
                    line.split_once(':').is_some_and(|(name, value)| {
                        name.eq_ignore_ascii_case("authorization")
                            && value.trim() == "Basic dXNlcjpwYXNzd29yZA=="
                    })
                });
                let (status, kind, body) = if require_auth && !authenticated {
                    ("401 Unauthorized", "application/json", b"{}".to_vec())
                } else if failed.load(Ordering::Relaxed) {
                    (
                        "503 Service Unavailable",
                        "application/json",
                        b"{}".to_vec(),
                    )
                } else if path.contains("/manifests/") {
                    (
                        "200 OK",
                        "application/vnd.oci.image.manifest.v1+json",
                        manifest,
                    )
                } else if path.ends_with(&digest(&config)) {
                    ("200 OK", "application/octet-stream", config)
                } else if path.ends_with(&digest(layer)) {
                    ("200 OK", "application/octet-stream", layer.to_vec())
                } else if path == "/v2/" {
                    ("200 OK", "application/json", b"{}".to_vec())
                } else {
                    ("404 Not Found", "application/json", b"{}".to_vec())
                };
                let challenge = if status.starts_with("401") {
                    "WWW-Authenticate: Basic realm=\"fixture\"\r\n"
                } else {
                    ""
                };
                let response = format!("HTTP/1.1 {status}\r\n{challenge}Content-Type: {kind}\r\nContent-Length: {}\r\nDocker-Content-Digest: {}\r\nConnection: close\r\n\r\n", body.len(), digest(&body));
                let _ = conn.write_all(response.as_bytes());
                let _ = conn.write_all(&body);
            }
        });
        Self {
            address,
            revision,
            fail,
            requests,
            stopped,
            worker: Some(worker),
        }
    }
    fn take_requests(&self) -> Vec<String> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}
impl Drop for Registry {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
        self.worker.take().unwrap().join().unwrap();
    }
}

#[tokio::test]
async fn cached_pull_checks_registry_but_skips_blobs_and_repairs_misses() {
    exercise_cache(false).await;
}

#[tokio::test]
async fn authenticated_cached_pull_keeps_credentials_for_manifests_and_blobs() {
    exercise_cache(true).await;
}

async fn exercise_cache(require_auth: bool) {
    let registry = Registry::start(require_auth);
    let platform = Platform::parse("linux/arm64").unwrap();
    let reference = Reference::try_from(format!("{}/fixture:latest", registry.address)).unwrap();
    let mut config = ClientConfig::default();
    config.protocol = ClientProtocol::Http;
    config.platform_resolver = Some(platform_resolver(platform.clone()));
    let client = Client::new(config);
    let tmp = std::env::temp_dir().join(format!(
        "xvisor-pull-test-{}-{}",
        std::process::id(),
        registry.address.replace(':', "-")
    ));
    let store = ImageStore::new(tmp.clone());
    let auth = if require_auth {
        RegistryAuth::Basic("user".into(), "password".into())
    } else {
        RegistryAuth::Anonymous
    };
    let pull = || async {
        pull_image_with_client(
            &store,
            &reference,
            &platform,
            &mut NullProgress,
            &client,
            &auth,
        )
        .await
    };
    assert!(pull().await.unwrap().updated);
    let initial = registry.take_requests();
    assert_eq!(initial.iter().filter(|p| p.contains("/blobs/")).count(), 2);

    assert!(!pull().await.unwrap().updated);
    let cached = registry.take_requests();
    assert!(cached.iter().any(|p| p.contains("/manifests/")));
    assert!(!cached.iter().any(|p| p.contains("/blobs/")));

    registry.revision.store(1, Ordering::Relaxed);
    let changed = pull().await.unwrap();
    assert!(changed.updated);
    assert_eq!(changed.config.config.unwrap().cmd.unwrap(), ["revision-1"]);
    assert_eq!(
        registry
            .take_requests()
            .iter()
            .filter(|p| p.contains("/blobs/"))
            .count(),
        2
    );

    std::fs::write(
        store.image_dir(&reference, &platform).join("config.json"),
        b"invalid json",
    )
    .unwrap();
    assert!(pull().await.unwrap().updated);
    assert!(store.image_config(&reference, &platform).is_ok());
    assert_eq!(
        registry
            .take_requests()
            .iter()
            .filter(|p| p.contains("/blobs/"))
            .count(),
        2
    );

    std::fs::remove_file(
        store
            .image_dir(&reference, &platform)
            .join("layers/0.tar.gz"),
    )
    .unwrap();
    assert!(pull().await.unwrap().updated);
    assert!(store.has_layer(&reference, &platform, 0));
    registry.take_requests();

    registry.fail.store(true, Ordering::Relaxed);
    assert!(
        pull().await.is_err(),
        "a cache hit must not hide registry failure"
    );
    drop(store);
    std::fs::remove_dir_all(tmp).unwrap();
}

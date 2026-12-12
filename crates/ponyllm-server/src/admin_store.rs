//! Admin-facing configuration persistence boundary (WEB-03 / multi-node HA).
//!
//! The server never touches the filesystem directly: the CLI (or any embedder)
//! injects a `ConfigStore` implementation at construction time. The SDK path
//! leaves it `None` — admin write endpoints then answer
//! `503 admin_store_unavailable` instead of breaking embedded builds.
//!
//! Multi-node HA (2026-09-28): the trait is `async` (kept dyn-compatible via
//! `#[async_trait]`) and carries an explicit version token so the Kubernetes
//! backend can implement optimistic concurrency on the Secret's
//! `resourceVersion` and map a 409 conflict back to the HTTP If-Match 412
//! semantics at the admin layer.

use std::collections::BTreeMap;

use async_trait::async_trait;
use ponyllm_config::ConfigFile;

/// Version carrier for optimistic concurrency across backends.
///
/// - [`ConfigVersion::File`] wraps the on-disk `config_version` (single-process
///   writes serialize on `admin_write_lock`, so the file backend is best-effort).
/// - [`ConfigVersion::Kubernetes`] wraps the Secret `resourceVersion` used as
///   the CAS precondition on every write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigVersion {
    File(u64),
    Kubernetes(String),
}

impl ConfigVersion {
    /// Opaque wire representation persisted alongside a loaded config; the
    /// backend that produced it is the only consumer that must understand it.
    pub fn as_string(&self) -> String {
        match self {
            ConfigVersion::File(v) => v.to_string(),
            ConfigVersion::Kubernetes(rv) => rv.clone(),
        }
    }
}

/// Store-level error model. `Conflict` is the optimistic-concurrency signal
/// (map to HTTP 412 at the admin layer); `NotFound` is a missing truth source
/// (operator accident — map to 503 with a distinct code so ops can tell
/// "Secret deleted" from "config broken"); everything else is a real backend
/// failure (map to 500).
#[derive(Debug)]
pub enum ConfigStoreError {
    Io(std::io::Error),
    InvalidData(String),
    NotFound(String),
    Conflict {
        expected: Option<ConfigVersion>,
        current: Option<ConfigVersion>,
    },
    Timeout {
        operation: &'static str,
        duration: std::time::Duration,
    },
}

impl std::fmt::Display for ConfigStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigStoreError::Io(e) => write!(f, "config store io error: {}", e),
            ConfigStoreError::InvalidData(m) => write!(f, "config store invalid data: {}", m),
            ConfigStoreError::NotFound(m) => write!(f, "config store missing: {}", m),
            ConfigStoreError::Conflict { expected, current } => write!(
                f,
                "config store version conflict (expected {:?}, current {:?})",
                expected.as_ref().map(|v| v.as_string()),
                current.as_ref().map(|v| v.as_string()),
            ),
            ConfigStoreError::Timeout { operation, duration } => write!(
                f,
                "config store operation '{}' timed out after {:?}",
                operation, duration
            ),
        }
    }
}

impl std::error::Error for ConfigStoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ConfigStoreError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for ConfigStoreError {
    fn from(e: std::io::Error) -> Self {
        ConfigStoreError::Io(e)
    }
}

pub type StoreResult<T> = Result<T, ConfigStoreError>;

/// Configuration persistence boundary. `load` returns the parsed config and
/// the version token that `save` must present unchanged for the write to
/// proceed (optimistic concurrency).
#[async_trait]
pub trait ConfigStore: Send + Sync {
    /// Load the current configuration together with its version token.
    async fn load(&self) -> StoreResult<(ConfigFile, ConfigVersion)>;
    /// Persist the configuration atomically, guarded by `version` (the token
    /// returned by the most recent [`ConfigStore::load`]).
    async fn save(&self, config: &ConfigFile, version: &ConfigVersion) -> StoreResult<()>;

    /// Last Antigravity rotation marker (epoch seconds), when the backend can
    /// store it. Default no-op (`None`) keeps single-instance backends
    /// unchanged; the Kubernetes backend persists it as a Secret data key so
    /// every replica shares one cross-replica rotation clock.
    async fn load_rotated_at(&self) -> StoreResult<Option<u64>> {
        Ok(None)
    }
    /// Persist the Antigravity rotation marker (epoch seconds). Default no-op.
    async fn patch_rotated_at(&self, _epoch_secs: u64) -> StoreResult<()> {
        Ok(())
    }

    /// Directory that holds the config file, when the backend is filesystem
    /// backed. Used by the admin audit trail to place `admin-audit-*.jsonl`
    /// next to the config it describes. Non-file backends (Kubernetes Secret,
    /// in-memory) return `None`, which disables on-disk audit persistence
    /// without changing any other behaviour.
    fn config_dir(&self) -> Option<std::path::PathBuf> {
        None
    }
}

/// Filesystem-backed store: resolves the config path once at construction.
/// The version token is the on-disk `config_version` (informational; the file
/// backend has no cross-process CAS — single-instance deployments serialize
/// writes on `admin_write_lock`).
pub struct FileConfigStore {
    path: String,
}

impl FileConfigStore {
    pub fn new(path: impl Into<String>) -> Self {
        Self { path: path.into() }
    }
}

#[async_trait]
impl ConfigStore for FileConfigStore {
    async fn load(&self) -> StoreResult<(ConfigFile, ConfigVersion)> {
        let content = std::fs::read_to_string(&self.path)?;
        let config = toml::from_str::<ConfigFile>(&content)
            .map_err(|e| ConfigStoreError::InvalidData(e.to_string()))?;
        let version = ConfigVersion::File(config.config_version);
        Ok((config, version))
    }

    async fn save(&self, config: &ConfigFile, _version: &ConfigVersion) -> StoreResult<()> {
        config.save_to_path(&self.path)?;
        Ok(())
    }

    fn config_dir(&self) -> Option<std::path::PathBuf> {
        std::path::Path::new(&self.path)
            .parent()
            .map(|p| p.to_path_buf())
            .filter(|p| !p.as_os_str().is_empty())
    }
}

// ---------------------------------------------------------------------------
// Kubernetes Secret backed store
// ---------------------------------------------------------------------------

/// Raw view of a Secret that the store needs. Deliberately decoupled from
/// k8s-openapi types so tests can inject an in-memory fake without touching
/// the Kubernetes resource model.
#[derive(Debug, Clone, Default)]
pub struct SecretSnapshot {
    /// `metadata.resourceVersion` (the optimistic-concurrency token).
    pub resource_version: Option<String>,
    /// Base64-decoded raw bytes per data key.
    pub data: BTreeMap<String, Vec<u8>>,
}

/// Minimal Kubernetes Secret read/patch surface (GET + JSON Merge PATCH with a
/// resourceVersion precondition). Implemented by [`KubeSecretApi`] in
/// production; tests use in-memory fakes and wiremock-backed servers.
#[async_trait]
pub trait SecretApi: Send + Sync {
    /// GET the named Secret in the configured namespace.
    async fn get(&self, name: &str) -> StoreResult<SecretSnapshot>;
    /// JSON Merge PATCH: replace (a submap of) `data` and carry
    /// `metadata.resourceVersion` so the API server rejects stale writes with
    /// a 409 Conflict, mapped to [`ConfigStoreError::Conflict`].
    async fn patch_data(
        &self,
        name: &str,
        resource_version: &str,
        data: &BTreeMap<String, Vec<u8>>,
    ) -> StoreResult<()>;
    /// Namespace for the target resource.
    fn namespace(&self) -> &str;
}

/// Kubernetes Secrets are base64-encoded on the wire (RFC 4648 std alphabet,
/// with padding). Production read/write goes through k8s-openapi's
/// `ByteString`, which handles base64 internally; the helpers below exist for
/// tests to assert the wire format.
#[cfg(test)]
fn base64_encode(raw: &[u8]) -> String {
    use base64::Engine;
    const BASE64_STANDARD: base64::engine::GeneralPurpose =
        base64::engine::GeneralPurpose::new(&base64::alphabet::STANDARD, base64::engine::general_purpose::PAD);
    BASE64_STANDARD.encode(raw)
}

#[cfg(test)]
fn base64_decode(encoded: &str) -> StoreResult<Vec<u8>> {
    use base64::Engine;
    const BASE64_STANDARD: base64::engine::GeneralPurpose =
        base64::engine::GeneralPurpose::new(&base64::alphabet::STANDARD, base64::engine::general_purpose::PAD);
    BASE64_STANDARD
        .decode(encoded)
        .map_err(|e| ConfigStoreError::InvalidData(format!("invalid base64 in Secret data: {}", e)))
}

/// Default timeout for Kubernetes API server read requests (5000ms).
/// Prevents the data gateway from hanging when the K8s control plane is partitioned or offline,
/// while providing sufficient buffer against cross-node tail latency during cold starts.
pub const DEFAULT_KUBE_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(5000);

/// Default timeout for Kubernetes API server write requests (5000ms).
/// Avoids false-negative split-brain writes during slow etcd fsync while still providing a hard timeout barrier.
pub const DEFAULT_KUBE_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(5000);

pub const MIN_KUBE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(100);
pub const MAX_KUBE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(30_000);

/// Production [`SecretApi`] backed by kube-rs against the real API server.
#[derive(Clone)]
pub struct KubeSecretApi {
    namespace: String,
    api: kube::Api<k8s_openapi::api::core::v1::Secret>,
    read_timeout: std::time::Duration,
    write_timeout: std::time::Duration,
}

impl KubeSecretApi {
    pub fn new(client: kube::Client, namespace: impl Into<String>) -> Self {
        Self::with_timeouts(
            client,
            namespace,
            DEFAULT_KUBE_READ_TIMEOUT,
            DEFAULT_KUBE_WRITE_TIMEOUT,
        )
    }

    pub fn with_timeout(
        client: kube::Client,
        namespace: impl Into<String>,
        timeout: std::time::Duration,
    ) -> Self {
        Self::with_timeouts(client, namespace, timeout, timeout)
    }

    pub fn with_timeouts(
        client: kube::Client,
        namespace: impl Into<String>,
        read_timeout: std::time::Duration,
        write_timeout: std::time::Duration,
    ) -> Self {
        let ns = namespace.into();
        let api = kube::Api::namespaced(client, ns.as_str());
        Self {
            namespace: ns,
            api,
            read_timeout,
            write_timeout,
        }
    }

    /// The read timeout (GET requests). Kept as [`timeout`] for backward compatibility.
    pub fn timeout(&self) -> std::time::Duration {
        self.read_timeout
    }

    pub fn read_timeout(&self) -> std::time::Duration {
        self.read_timeout
    }

    pub fn write_timeout(&self) -> std::time::Duration {
        self.write_timeout
    }

    fn api(&self) -> &kube::Api<k8s_openapi::api::core::v1::Secret> {
        &self.api
    }
}

fn map_kube_err(e: kube::Error, expected_rv: Option<&str>) -> ConfigStoreError {
    match e {
        kube::Error::Api(ref api) if api.code == 409 => ConfigStoreError::Conflict {
            expected: expected_rv.map(|rv| ConfigVersion::Kubernetes(rv.to_string())),
            current: None,
        },
        kube::Error::Api(ref api) if api.code == 404 => {
            ConfigStoreError::NotFound(api.message.clone())
        }
        other => ConfigStoreError::Io(std::io::Error::other(other.to_string())),
    }
}

#[async_trait]
impl SecretApi for KubeSecretApi {
    async fn get(&self, name: &str) -> StoreResult<SecretSnapshot> {
        let api = self.api();
        let fut = api.get(name);
        let secret = tokio::time::timeout(self.read_timeout, fut)
            .await
            .map_err(|_| ConfigStoreError::Timeout {
                operation: "get",
                duration: self.read_timeout,
            })?
            .map_err(|e| map_kube_err(e, None))?;
        let mut data = BTreeMap::new();
        if let Some(map) = secret.data {
            for (k, v) in map {
                // k8s-openapi ByteString holds the base64-DECODED raw bytes.
                data.insert(k, v.0);
            }
        }
        Ok(SecretSnapshot {
            resource_version: secret.metadata.resource_version,
            data,
        })
    }

    async fn patch_data(
        &self,
        name: &str,
        resource_version: &str,
        data: &BTreeMap<String, Vec<u8>>,
    ) -> StoreResult<()> {
        use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
        use k8s_openapi::ByteString;

        let data_map: BTreeMap<String, ByteString> = data
            .iter()
            .map(|(k, v)| (k.clone(), ByteString(v.clone())))
            .collect();
        let patch = k8s_openapi::api::core::v1::Secret {
            metadata: ObjectMeta {
                resource_version: Some(resource_version.to_string()),
                ..Default::default()
            },
            data: Some(data_map),
            ..Default::default()
        };
        let pp = kube::api::PatchParams::default();
        let merge = kube::api::Patch::Merge(&patch);
        let api = self.api();
        let fut = api.patch(name, &pp, &merge);
        tokio::time::timeout(self.write_timeout, fut)
            .await
            .map_err(|_| ConfigStoreError::Timeout {
                operation: "patch",
                duration: self.write_timeout,
            })?
            .map(|_| ())
            .map_err(|e| map_kube_err(e, Some(resource_version)))
    }

    fn namespace(&self) -> &str {
        &self.namespace
    }
}

/// Kubernetes Secret backed store: the configuration truth source for
/// multi-node deployments. Reads `data['ponyllm.toml']` from the Secret named
/// by the operator (default `ponyllm-live-config`); writes patch that single
/// data key under the `resourceVersion` optimistic-lock precondition.
pub struct KubernetesConfigStore {
    api: std::sync::Arc<dyn SecretApi>,
    secret_name: String,
    data_key: String,
}

impl KubernetesConfigStore {
    /// Point the store at an arbitrary [`SecretApi`] (production kube client
    /// or test fake).
    pub fn with_api(
        api: std::sync::Arc<dyn SecretApi>,
        secret_name: impl Into<String>,
        data_key: impl Into<String>,
    ) -> Self {
        Self {
            api,
            secret_name: secret_name.into(),
            data_key: data_key.into(),
        }
    }

    /// Load the config together with a **raw-bytes content hash** of the
    /// `data['ponyllm.toml']` payload (SHA-256 over the base64-decoded bytes,
    /// computed BEFORE parsing). This is the stable change-detection identity
    /// for the kubernetes poller: raw bytes only change when the Secret
    /// content changes, whereas hashing the *parsed* config is nondeterministic
    /// (HashMap iteration order varies per parse — P1-arch S1-1).
    pub async fn load_raw_hash(&self) -> StoreResult<(String, ConfigFile)> {
        use sha2::{Digest, Sha256};
        let snap = self.api.get(&self.secret_name).await?;
        let raw = snap
            .data
            .get(self.data_key.as_str())
            .ok_or_else(|| {
                ConfigStoreError::InvalidData(format!(
                    "Secret '{}' has no data key '{}'",
                    self.secret_name, self.data_key
                ))
            })?
            .clone();
        let mut hasher = Sha256::new();
        hasher.update(&raw);
        let digest = hasher.finalize();
        let identity = digest
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect::<String>();
        let content = String::from_utf8(raw)
            .map_err(|e| ConfigStoreError::InvalidData(format!("config not UTF-8: {}", e)))?;
        let config = toml::from_str::<ConfigFile>(&content)
            .map_err(|e| ConfigStoreError::InvalidData(e.to_string()))?;
        Ok((identity, config))
    }

    /// Build the store from the ambient kube environment (in-cluster service
    /// account, or local kubeconfig for dev). Secret: `ponyllm-live-config`,
    /// data key: `ponyllm.toml`.
    pub async fn from_env(secret_name: &str) -> StoreResult<Self> {
        let config = kube::Config::infer()
            .await
            .map_err(|e| ConfigStoreError::Io(std::io::Error::other(format!("kube config: {}", e))))?;
        let client = kube::Client::try_from(config)
            .map_err(|e| ConfigStoreError::Io(std::io::Error::other(format!("kube client: {}", e))))?;
        let namespace = std::env::var("PONYLLM_NAMESPACE")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| {
                // In-cluster default; harmless when running with a local kubeconfig.
                "ponyllm".to_string()
            });
        let parse_timeout_var = |var_name: &str, default: std::time::Duration| -> std::time::Duration {
            match std::env::var(var_name) {
                Ok(raw) => {
                    let trimmed = raw.trim();
                    match trimmed.parse::<u64>() {
                        Ok(ms) => {
                            let dur = std::time::Duration::from_millis(ms);
                            if dur < MIN_KUBE_TIMEOUT {
                                tracing::warn!(
                                    env_var = var_name,
                                    given_ms = ms,
                                    clamped_ms = MIN_KUBE_TIMEOUT.as_millis() as u64,
                                    "timeout below minimum allowed, clamping"
                                );
                                MIN_KUBE_TIMEOUT
                            } else if dur > MAX_KUBE_TIMEOUT {
                                tracing::warn!(
                                    env_var = var_name,
                                    given_ms = ms,
                                    clamped_ms = MAX_KUBE_TIMEOUT.as_millis() as u64,
                                    "timeout above maximum allowed, clamping"
                                );
                                MAX_KUBE_TIMEOUT
                            } else {
                                dur
                            }
                        }
                        Err(e) => {
                            tracing::warn!(
                                env_var = var_name,
                                val = trimmed,
                                error = %e,
                                default_ms = default.as_millis() as u64,
                                "failed to parse timeout env var, falling back to default"
                            );
                            default
                        }
                    }
                }
                Err(_) => default,
            }
        };

        // Legacy/fallback general timeout env var
        let base_timeout = parse_timeout_var("PONYLLM_KUBE_TIMEOUT_MS", DEFAULT_KUBE_READ_TIMEOUT);
        let read_timeout = parse_timeout_var("PONYLLM_KUBE_READ_TIMEOUT_MS", base_timeout);
        let write_timeout = parse_timeout_var(
            "PONYLLM_KUBE_WRITE_TIMEOUT_MS",
            if std::env::var("PONYLLM_KUBE_TIMEOUT_MS").is_ok() {
                base_timeout
            } else {
                DEFAULT_KUBE_WRITE_TIMEOUT
            },
        );

        tracing::info!(
            read_timeout_ms = read_timeout.as_millis() as u64,
            write_timeout_ms = write_timeout.as_millis() as u64,
            namespace = %namespace,
            secret_name = %secret_name,
            "initialized kubernetes config store with timeouts"
        );

        Ok(Self::with_api(
            std::sync::Arc::new(KubeSecretApi::with_timeouts(
                client,
                namespace,
                read_timeout,
                write_timeout,
            )),
            secret_name,
            "ponyllm.toml",
        ))
    }

    pub fn data_key(&self) -> &str {
        &self.data_key
    }

    pub fn secret_name(&self) -> &str {
        &self.secret_name
    }
}


/// `rotated_at` auxiliary data key (epoch seconds) written beside the config
/// so every replica shares one cross-replica Antigravity rotation clock.
const ROTATED_AT_KEY: &str = "rotated_at";

impl KubernetesConfigStore {
    /// Read the shared Antigravity rotation marker (epoch seconds), if any.
    async fn load_rotated_at_raw(&self) -> StoreResult<Option<u64>> {
        let snap = self.api.get(&self.secret_name).await?;
        match snap.data.get(ROTATED_AT_KEY) {
            None => Ok(None),
            Some(bytes) => {
                let text = std::str::from_utf8(bytes).map_err(|e| {
                    ConfigStoreError::InvalidData(format!("rotated_at not UTF-8: {}", e))
                })?;
                text.trim()
                    .parse::<u64>()
                    .map(Some)
                    .map_err(|e| ConfigStoreError::InvalidData(format!("rotated_at invalid: {}", e)))
            }
        }
    }
}

#[async_trait]
impl crate::admin_store::ConfigStore for KubernetesConfigStore {
    async fn load(&self) -> StoreResult<(ConfigFile, ConfigVersion)> {
        let snap = self.api.get(&self.secret_name).await?;
        let raw = snap
            .data
            .get(self.data_key.as_str())
            .ok_or_else(|| {
                ConfigStoreError::InvalidData(format!(
                    "Secret '{}' has no data key '{}'",
                    self.secret_name, self.data_key
                ))
            })?
            .clone();
        let content = String::from_utf8(raw)
            .map_err(|e| ConfigStoreError::InvalidData(format!("config not UTF-8: {}", e)))?;
        let config = toml::from_str::<ConfigFile>(&content)
            .map_err(|e| ConfigStoreError::InvalidData(e.to_string()))?;
        // A Secret without a resourceVersion cannot participate in optimistic
        // concurrency; refuse loudly instead of saving with an empty
        // precondition (which the apiserver treats as an unconditional write).
        let version = ConfigVersion::Kubernetes(snap.resource_version.ok_or_else(|| {
            ConfigStoreError::InvalidData(format!(
                "Secret '{}' has no metadata.resourceVersion",
                self.secret_name
            ))
        })?);
        Ok((config, version))
    }

    async fn save(&self, config: &ConfigFile, version: &ConfigVersion) -> StoreResult<()> {
        let resource_version = match version {
            ConfigVersion::Kubernetes(rv) => rv.clone(),
            ConfigVersion::File(_) => {
                return Err(ConfigStoreError::InvalidData(
                    "kubernetes config store requires a Kubernetes(resourceVersion) version token"
                        .to_string(),
                ))
            }
        };
        let content = toml::to_string_pretty(config)
            .map_err(|e| ConfigStoreError::InvalidData(format!("config serialization: {}", e)))?;
        let mut data = BTreeMap::new();
        data.insert(self.data_key.clone(), content.into_bytes());
        self.api
            .patch_data(&self.secret_name, &resource_version, &data)
            .await
    }

    /// The cross-replica rotation clock: `data['rotated_at']` (epoch seconds).
    async fn load_rotated_at(&self) -> StoreResult<Option<u64>> {
        self.load_rotated_at_raw().await
    }

    /// Persist the rotation clock under optimistic concurrency: re-GET for a
    /// fresh resourceVersion, then merge-patch the marker. Conflicts surface
    /// as [`ConfigStoreError::Conflict`] for the caller's bounded retry.
    async fn patch_rotated_at(&self, epoch_secs: u64) -> StoreResult<()> {
        let snap = self.api.get(&self.secret_name).await?;
        let rv = snap.resource_version.ok_or_else(|| {
            ConfigStoreError::InvalidData(format!(
                "Secret '{}' has no metadata.resourceVersion",
                self.secret_name
            ))
        })?;
        let mut data = BTreeMap::new();
        data.insert(ROTATED_AT_KEY.to_string(), epoch_secs.to_string().into_bytes());
        self.api
            .patch_data(&self.secret_name, &rv, &data)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> ConfigFile {
        toml::from_str(ponyllm_config::generate_sample_config()).unwrap()
    }

    #[tokio::test]
    async fn file_store_roundtrip_preserves_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ponyllm.toml");
        std::fs::write(&path, ponyllm_config::generate_sample_config()).unwrap();

        let store = FileConfigStore::new(path.to_str().unwrap());
        let (loaded, version) = store.load().await.unwrap();
        assert!(loaded.gateway.web_enabled);
        assert_eq!(loaded.gateway.bind, "127.0.0.1:8080");
        assert_eq!(version, ConfigVersion::File(loaded.config_version));
        let mut modified = loaded.clone();
        modified.gateway.web_dist_dir = "web/dist-mutated".to_string();
        store.save(&modified, &version).await.unwrap();

        let (reloaded, _) = store.load().await.unwrap();
        assert_eq!(reloaded.gateway.web_dist_dir, "web/dist-mutated");
    }

    #[tokio::test]
    async fn file_store_load_missing_file_is_io_error() {
        let store = FileConfigStore::new("Z:/definitely/missing/ponyllm.toml");
        let err = store.load().await.unwrap_err();
        assert!(matches!(err, ConfigStoreError::Io(_)), "got {:?}", err);
    }

    #[tokio::test]
    async fn file_store_ignores_version_token_for_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ponyllm.toml");
        std::fs::write(&path, ponyllm_config::generate_sample_config()).unwrap();
        let store = FileConfigStore::new(path.to_str().unwrap());
        let (cfg, _) = store.load().await.unwrap();
        // A stale token must not block the file backend (single-instance CAS).
        store
            .save(&cfg, &ConfigVersion::File(cfg.config_version.saturating_sub(1)))
            .await
            .unwrap();
    }

    // ---------------------------------------------------------------------
    // In-memory fake SecretApi + KubernetesConfigStore trait-level tests
    // ---------------------------------------------------------------------

    #[derive(Default)]
    struct FakeSecretApi {
        secret: std::sync::Mutex<FakeSecretState>,
    }

    #[derive(Default)]
    struct FakeSecretState {
        rv: u64,
        data: BTreeMap<String, Vec<u8>>,
        /// When set, every patch is rejected with a conflict (simulates an
        /// external writer bumping the resourceVersion mid-flight).
        force_conflict: bool,
        /// Payloads captured from the last patch (for assertions).
        last_patch: Option<(String, BTreeMap<String, Vec<u8>>)>,
    }

    impl FakeSecretApi {
        fn seed_toml(&self, cfg: &ConfigFile) {
            let content = toml::to_string_pretty(cfg).unwrap();
            let mut guard = self.secret.lock().unwrap();
            guard.rv = 100;
            guard.data.insert("ponyllm.toml".to_string(), content.into_bytes());
        }

        fn version_bytes(&self) -> SecretSnapshot {
            let guard = self.secret.lock().unwrap();
            SecretSnapshot {
                resource_version: Some(guard.rv.to_string()),
                data: guard.data.clone(),
            }
        }
    }

    #[async_trait]
    impl SecretApi for FakeSecretApi {
        async fn get(&self, _name: &str) -> StoreResult<SecretSnapshot> {
            Ok(self.version_bytes())
        }

        async fn patch_data(
            &self,
            _name: &str,
            resource_version: &str,
            data: &BTreeMap<String, Vec<u8>>,
        ) -> StoreResult<()> {
            let mut guard = self.secret.lock().unwrap();
            if guard.force_conflict || guard.rv.to_string() != resource_version {
                return Err(ConfigStoreError::Conflict {
                    expected: Some(ConfigVersion::Kubernetes(resource_version.to_string())),
                    current: Some(ConfigVersion::Kubernetes(guard.rv.to_string())),
                });
            }
            guard.data.extend(data.clone());
            guard.last_patch = Some((resource_version.to_string(), data.clone()));
            guard.rv += 1;
            Ok(())
        }

        fn namespace(&self) -> &str {
            "ponyllm"
        }
    }

    fn kube_store(fake: std::sync::Arc<FakeSecretApi>) -> KubernetesConfigStore {
        KubernetesConfigStore::with_api(fake, "ponyllm-live-config", "ponyllm.toml")
    }

    #[tokio::test]
    async fn kube_store_roundtrip_and_version_carrier() {
        let fake = std::sync::Arc::new(FakeSecretApi::default());
        let cfg = sample_config();
        fake.seed_toml(&cfg);
        let store = kube_store(fake.clone());

        let (loaded, version) = store.load().await.unwrap();
        assert_eq!(version, ConfigVersion::Kubernetes("100".to_string()));
        assert!(loaded.gateway.web_enabled);

        let mut modified = loaded.clone();
        modified.gateway.web_dist_dir = "web/dist-mutated".to_string();
        store.save(&modified, &version).await.unwrap();

        let (reloaded, version2) = store.load().await.unwrap();
        assert_eq!(reloaded.gateway.web_dist_dir, "web/dist-mutated");
        assert_eq!(version2, ConfigVersion::Kubernetes("101".to_string()));
        assert_eq!(reloaded.config_version, modified.config_version);
    }

    #[tokio::test]
    async fn kube_store_stale_version_maps_to_conflict() {
        let fake = std::sync::Arc::new(FakeSecretApi::default());
        let cfg = sample_config();
        fake.seed_toml(&cfg);
        let store = kube_store(fake.clone());

        let (loaded, version) = store.load().await.unwrap();
        assert_eq!(version, ConfigVersion::Kubernetes("100".to_string()));

        // Another writer bumps the Secret behind our back.
        fake.secret.lock().unwrap().rv = 200;
        let mut modified = loaded.clone();
        modified.gateway.web_dist_dir = "web/dist-mutated".to_string();
        let err = store.save(&modified, &version).await.unwrap_err();
        assert!(
            matches!(err, ConfigStoreError::Conflict { .. }),
            "expected Conflict, got {:?}",
            err
        );
    }

    #[tokio::test]
    async fn kube_store_forced_conflict_even_with_fresh_rv() {
        let fake = std::sync::Arc::new(FakeSecretApi::default());
        let cfg = sample_config();
        fake.seed_toml(&cfg);
        fake.secret.lock().unwrap().force_conflict = true;
        let store = kube_store(fake.clone());

        let (loaded, version) = store.load().await.unwrap();
        let err = store.save(&loaded, &version).await.unwrap_err();
        assert!(matches!(err, ConfigStoreError::Conflict { .. }));
    }

    #[tokio::test]
    async fn kube_store_missing_data_key_is_invalid_data() {
        let fake = std::sync::Arc::new(FakeSecretApi::default());
        // No seed: data map empty => missing 'ponyllm.toml' key.
        let store = kube_store(fake.clone());
        let err = store.load().await.unwrap_err();
        assert!(matches!(err, ConfigStoreError::InvalidData(_)), "got {:?}", err);
    }

    #[test]
    fn wire_base64_roundtrip_helpers() {
        let raw = b"hello ponyllm \xf0\x9f\x9a\x80";
        let encoded = base64_encode(raw);
        assert_eq!(base64_decode(&encoded).unwrap(), raw);
        // The wire format must be the standard padded encoding Kubernetes uses.
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
    }

    #[test]
    fn default_kube_read_timeout_baseline() {
        assert_eq!(
            DEFAULT_KUBE_READ_TIMEOUT,
            std::time::Duration::from_millis(5000),
            "read timeout must be 5000ms to tolerate cross-node tail latency during cold start"
        );
    }
}
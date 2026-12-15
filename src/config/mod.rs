//! Configuration management for Systemg.

/// Supervisor-level configuration (`supervisor.xml`) — distinct from project
/// manifests; holds supervisor-wide defaults such as log-rotation caps.
pub mod supervisor;

/// The manifest duration grammar shared by validation and the runtime.
pub mod duration;

mod include;
use std::{
    collections::{BTreeSet, HashMap},
    env, fmt, fs,
    path::{Path, PathBuf},
    time::Duration,
};

pub use include::resolve_includes;
use regex::Regex;
use serde::{Deserialize, Deserializer, de::Error as _};
use sha2::{Digest, Sha256};
use tracing::warn;

/// Restart policy that relaunches a service after every exit.
const RESTART_ALWAYS: &str = "always";
/// Restart policy that relaunches a service only after an unsuccessful exit.
const RESTART_ON_FAILURE: &str = "on-failure";
/// Restart policy that never relaunches a service.
const RESTART_NEVER: &str = "never";

use crate::{
    error::ProcessManagerError,
    metrics::{MetricsSettings, SpilloverSettings},
    state_store::LOOSE_PROJECT_ID,
};

/// Current manifest schema version used by the runtime after migration.
pub const CURRENT_MANIFEST_VERSION: Version = Version::V2;

/// Supported manifest schema versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Version {
    /// The Systemg manifest schema with warn-and-run sandbox keys (legacy
    /// behaviour retained for backward compatibility).
    V2,
    /// The fail-closed schema: unenforceable security keys refuse to start the
    /// service instead of running unprotected.
    V3,
}

impl Version {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "2" => Ok(Self::V2),
            "3" => Ok(Self::V3),
            "1" => Err(
                "manifest version '1' is no longer supported; bump `version` to \"2\" \
                 (run `sysg migrate` and `sysg purge` before upgrading)"
                    .to_string(),
            ),
            other => Err(format!(
                "unsupported manifest version '{other}'; supported versions: 2, 3"
            )),
        }
    }

    /// Whether this schema enforces sandbox keys fail-closed: an unenforceable
    /// security request refuses the service rather than running it unprotected.
    pub fn is_fail_closed(self) -> bool {
        matches!(self, Version::V3)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::V2 => f.write_str("2"),
            Self::V3 => f.write_str("3"),
        }
    }
}

impl serde::Serialize for Version {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Version {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct VersionVisitor;

        impl<'de> serde::de::Visitor<'de> for VersionVisitor {
            type Value = Version;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a manifest version as a string or integer")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Version::parse(value).map_err(E::custom)
            }

            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Version::parse(&value.to_string()).map_err(E::custom)
            }

            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                if value < 0 {
                    return Err(E::custom(format!(
                        "unsupported manifest version '{value}'; supported versions: 2"
                    )));
                }
                Version::parse(&value.to_string()).map_err(E::custom)
            }
        }

        deserializer.deserialize_any(VersionVisitor)
    }
}

/// Represents the structure of the configuration file.
#[derive(Debug, Deserialize, Clone)]
pub struct Config {
    /// Configuration version.
    pub version: Version,
    /// Stable project namespace and display metadata.
    #[serde(default)]
    pub project: ProjectConfig,
    /// Map of service names to their respective configurations.
    pub services: HashMap<String, ServiceConfig>,
    /// Root directory from which relative paths are resolved.
    pub project_dir: Option<String>,
    /// Optional environment variables that apply to all services by default.
    /// Service-level env configurations override these root-level settings.
    pub env: Option<EnvConfig>,
    /// Metrics collection configuration.
    #[serde(default)]
    pub metrics: MetricsConfig,
    /// Service output logging defaults.
    #[serde(default)]
    pub logs: LogsConfig,
    /// Status and inspect snapshot collection configuration.
    #[serde(default)]
    pub status: StatusConfig,
}

#[derive(Debug, Deserialize)]
struct ManifestHeader {
    version: Version,
}

/// Version 1 manifest schema as accepted from YAML before migration.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigV1 {
    /// Configuration version.
    pub version: Version,
    /// Deprecated single-project declaration. Superseded by `projects`, but still
    /// accepted (with a warning) so existing manifests keep working.
    #[serde(default)]
    pub project: Option<ProjectConfigInput>,
    /// Canonical multi-project map keyed by project id. Each entry groups its own
    /// services; a file may declare one or many.
    #[serde(default)]
    pub projects: Option<HashMap<String, ProjectEntry>>,
    /// Services with no project (a loose bundle). With `projects`, these are the
    /// project-less units; with the legacy `project`, these are its services.
    #[serde(default)]
    pub services: HashMap<String, ServiceConfig>,
    /// Root directory from which relative paths are resolved.
    pub project_dir: Option<String>,
    /// The folder the manifest's projects run from. The loader reads it from
    /// the raw manifest before env expansion (see [`run_base`]), so this field
    /// only makes the schema accept the key.
    #[serde(default, rename = "root")]
    _root: Option<serde_yaml::Value>,
    /// Optional environment variables that apply to all services by default.
    pub env: Option<EnvConfig>,
    /// Metrics collection configuration.
    #[serde(default)]
    pub metrics: MetricsConfig,
    /// Service output logging defaults.
    #[serde(default)]
    pub logs: LogsConfig,
    /// Status and inspect snapshot collection configuration.
    #[serde(default)]
    pub status: StatusConfig,
}

/// One project inside a `projects:` map. The map key supplies the id; the entry
/// carries its display name and services, plus optional per-project overrides.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectEntry {
    /// Human-friendly display name. Defaults to the project id (the map key).
    #[serde(default)]
    pub name: Option<String>,
    /// Services belonging to this project.
    pub services: HashMap<String, ServiceConfig>,
    /// Optional per-project environment overrides.
    #[serde(default)]
    pub env: Option<EnvConfig>,
    /// Optional per-project logging defaults.
    #[serde(default)]
    pub logs: Option<LogsConfig>,
}

impl TryFrom<ConfigV1> for Config {
    type Error = String;

    fn try_from(value: ConfigV1) -> Result<Self, Self::Error> {
        if !matches!(value.version, Version::V2 | Version::V3) {
            return Err(format!(
                "unsupported manifest version {}; expected version 2 or 3",
                value.version
            ));
        }

        if value.project.is_some() && value.projects.is_some() {
            return Err("a manifest may use 'project' or 'projects', not both; \
                 run 'sysg migrate' to convert 'project' to 'projects'"
                .to_string());
        }

        // Single-value callers (the CLI, validation, status fallbacks) get the
        // FIRST project of a multi-project file. The supervisor uses the
        // fan-out path (`into_configs`) to load every project; this keeps the
        // 40+ `load_config` call sites working without each needing to know
        // about multi-project files.
        let mut projects = value.into_configs()?;
        if projects.is_empty() {
            return Ok(Config::default());
        }
        Ok(projects.remove(0))
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: CURRENT_MANIFEST_VERSION,
            project: ProjectConfig::default(),
            services: HashMap::new(),
            project_dir: None,
            env: None,
            metrics: MetricsConfig::default(),
            logs: LogsConfig::default(),
            status: StatusConfig::default(),
        }
    }
}

impl ConfigV1 {
    /// Fans a v1 manifest into one `Config` per declared project, plus one for
    /// any project-less (loose) top-level services. Each returned `Config` is a
    /// normal single-project config the supervisor already knows how to load.
    fn into_configs(self) -> Result<Vec<Config>, String> {
        if self.project.is_some() && self.projects.is_some() {
            return Err(
                "a manifest may use 'project' or 'projects', not both".to_string()
            );
        }

        // The declared schema version rides into every resulting Config so the
        // privilege layer can decide fail-closed enforcement per manifest.
        let version = self.version;

        let mut configs = Vec::new();

        if let Some(projects) = self.projects {
            let mut entries: Vec<(String, ProjectEntry)> = projects.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            for (id, entry) in entries {
                let mut project_services = entry.services;
                tag_project_scope(&mut project_services, &id);
                configs.push(Config {
                    version,
                    project: ProjectConfig {
                        name: entry.name.unwrap_or_else(|| id.clone()),
                        id,
                        loose: false,
                    },
                    services: project_services,
                    project_dir: self.project_dir.clone(),
                    env: entry.env.or_else(|| self.env.clone()),
                    metrics: self.metrics.clone(),
                    logs: entry.logs.unwrap_or_else(|| self.logs.clone()),
                    status: self.status.clone(),
                });
            }

            if !self.services.is_empty() {
                let mut loose = self.services;
                tag_project_scope(&mut loose, LOOSE_PROJECT_SCOPE);
                configs.push(Config {
                    version,
                    project: ProjectConfig::default(),
                    services: loose,
                    project_dir: self.project_dir,
                    env: self.env,
                    metrics: self.metrics,
                    logs: self.logs,
                    status: self.status,
                });
            }

            return Ok(configs);
        }

        // A single-project file has no fan-out scope. Clearing it rather than
        // trusting what parsed keeps `project_scope` an internal stamp: it keys
        // state hashes and names projects in diagnostics, neither of which a
        // manifest gets to forge.
        let mut services = self.services;
        for service in services.values_mut() {
            service.project_scope = None;
        }

        configs.push(Config {
            version,
            project: self.project.map(Into::into).unwrap_or_default(),
            services,
            project_dir: self.project_dir,
            env: self.env,
            metrics: self.metrics,
            logs: self.logs,
            status: self.status,
        });
        Ok(configs)
    }
}
const METRICS_DEFAULT_RETENTION_MINUTES: u64 = 720; // 12 hours
const METRICS_DEFAULT_SAMPLE_INTERVAL_SECS: u64 = 1;
const METRICS_DEFAULT_MAX_MEMORY_BYTES: usize = 10 * 1024 * 1024;
const METRICS_DEFAULT_SPILLOVER_SEGMENT_BYTES: u64 = 256 * 1024;
const STATUS_DEFAULT_SNAPSHOT_INTERVAL_SECS: u64 = 5;
/// Default maximum size, in bytes, for an active service log file before rotation.
pub const LOGS_DEFAULT_MAX_BYTES: u64 = 10 * 1024 * 1024;
/// Default number of rotated service log files retained per active log.
pub const LOGS_DEFAULT_MAX_FILES: usize = 5;

/// Process-wide log-rotation defaults, set once by the supervisor from its
/// `supervisor.xml`. When unset, the hardcoded `LOGS_DEFAULT_*` apply. This is
/// the fallback beneath per-service and per-project `logs` blocks, so a user can
/// raise/lower the caps for every service via one supervisor config knob.
static LOG_DEFAULTS: std::sync::OnceLock<(u64, usize)> = std::sync::OnceLock::new();

/// Sets the process-wide log-rotation defaults (max_bytes, max_files). Called by
/// the supervisor at startup after loading `supervisor.xml`. Idempotent — the
/// first call wins (the supervisor sets it once before any service launches).
pub fn set_log_defaults(max_bytes: u64, max_files: usize) {
    let _ = LOG_DEFAULTS.set((max_bytes, max_files));
}

/// The active default (max_bytes, max_files): the supervisor-configured value if
/// set, else the hardcoded constants.
fn log_defaults() -> (u64, usize) {
    *LOG_DEFAULTS
        .get()
        .unwrap_or(&(LOGS_DEFAULT_MAX_BYTES, LOGS_DEFAULT_MAX_FILES))
}

/// Stable project namespace and display metadata.
#[derive(Debug, Clone, serde::Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct ProjectConfig {
    /// Durable project identifier used to group runtime state.
    pub id: String,
    /// Human-friendly display name. Changing this does not change identity.
    pub name: String,
    /// Whether this project was derived from a manifest that declared none of
    /// its own. Presentation groups these together; identity keeps them apart.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub loose: bool,
}

/// YAML shapes accepted for top-level project metadata before normalization.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ProjectConfigInput {
    /// Shorthand project declaration: `project: my_project`.
    Id(String),
    /// Explicit project declaration with stable id and display name.
    Fields {
        /// Durable project identifier used to group runtime state.
        id: String,
        /// Optional human-friendly display name.
        name: Option<String>,
    },
}

impl From<ProjectConfigInput> for ProjectConfig {
    fn from(input: ProjectConfigInput) -> Self {
        match input {
            ProjectConfigInput::Id(id) => Self {
                name: id.clone(),
                id,
                loose: false,
            },
            ProjectConfigInput::Fields { id, name } => Self {
                name: name.unwrap_or_else(|| id.clone()),
                id,
                loose: false,
            },
        }
    }
}

fn validate_project_id(id: &str) -> Result<(), ProcessManagerError> {
    if id.is_empty() {
        return Err(ProcessManagerError::ConfigParseError(
            serde_yaml::Error::custom("project.id must not be empty"),
        ));
    }

    if !id
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
    {
        return Err(ProcessManagerError::ConfigParseError(
            serde_yaml::Error::custom(
                "project.id may only contain ASCII letters, numbers, '_', '-', or '.'",
            ),
        ));
    }

    // The id becomes a directory name under `projects/`. `.` and `..` pass the
    // character check but address the projects root and the state root, so a
    // manifest declaring one would aim every state write — and a scoped purge —
    // outside its own project.
    if id == "." || id == ".." {
        return Err(ProcessManagerError::ConfigParseError(
            serde_yaml::Error::custom("project.id must not be '.' or '..'"),
        ));
    }

    if id == LOOSE_PROJECT_ID {
        return Err(ProcessManagerError::ConfigParseError(
            serde_yaml::Error::custom(format!(
                "project.id '{LOOSE_PROJECT_ID}' is reserved for legacy loose state"
            )),
        ));
    }

    // `state_key` writes an unfinalized (empty) id under `none`. A project that
    // could call itself `none` would key into that same segment and read back
    // another project's rows as its own.
    if id == UNFINALIZED_PROJECT_SEGMENT {
        return Err(ProcessManagerError::ConfigParseError(
            serde_yaml::Error::custom(format!(
                "project.id '{UNFINALIZED_PROJECT_SEGMENT}' is reserved"
            )),
        ));
    }

    Ok(())
}

/// Derives a project id for a manifest that declares no project of its own.
///
/// Loose configs used to share one `__loose__` id, which made them share one
/// registry slot: adding a second evicted the first and killed its services.
/// The id therefore comes from the manifest path, which is what actually
/// distinguishes them.
///
/// The full file stem is kept — the trailing hash a managed unit carries is its
/// command+cwd identity, and three `gamecast-tunnel-*.yaml` files differing only
/// by that hash must not collapse onto one id. The path discriminator is then
/// always appended, never only on an apparent clash: derivation sees one path at
/// a time and cannot know another directory holds the same filename, so
/// `/a/svc.yaml` and `/b/svc.yaml` would otherwise both derive `svc` and
/// reinstate the eviction this exists to prevent.
pub fn loose_project_id(config_path: &Path) -> String {
    let stem = config_path
        .file_stem()
        .map(|stem| stem.to_string_lossy())
        .unwrap_or_default();
    let slug: String = stem
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug.trim_matches(['-', '.']);
    let discriminator = path_discriminator(config_path);
    if slug.is_empty() {
        format!("loose-{discriminator}")
    } else {
        format!("{slug}-{discriminator}")
    }
}

/// A stable hash of a manifest's path, appended to every derived loose id so two
/// manifests never share one.
///
/// Uses SHA-256 rather than `DefaultHasher`, whose output is explicitly not
/// stable across releases — this value lands in a directory name that has to
/// survive a toolchain upgrade. 64 bits keeps accidental collision negligible
/// without making the id unreadable.
pub fn path_discriminator(config_path: &Path) -> String {
    let digest = Sha256::digest(config_path.to_string_lossy().as_bytes());
    digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Resolves a manifest path to the form loose ids are derived from.
///
/// Derivation hashes the path, so the same file reached two ways — relative vs
/// absolute, or through a symlink — would otherwise become two projects. A path
/// that cannot be canonicalized (the file is gone) is returned unchanged so the
/// caller still fails on the missing manifest rather than here.
pub fn canonical_manifest_path(config_path: &Path) -> PathBuf {
    config_path
        .canonicalize()
        .unwrap_or_else(|_| config_path.to_path_buf())
}

fn resolve_project_config(
    mut project: ProjectConfig,
    config_path: &Path,
) -> Result<ProjectConfig, ProcessManagerError> {
    if project.id.is_empty() {
        // A project-less manifest (top-level `services:`) is its own project,
        // identified by the file it came from.
        project.id = loose_project_id(&canonical_manifest_path(config_path));
        project.name = project.id.clone();
        project.loose = true;
        validate_project_id(&project.id)?;
    } else {
        validate_project_id(&project.id)?;
        if project.name.trim().is_empty() {
            project.name = project.id.clone();
        }
    }

    Ok(project)
}

/// Output sink for supervised service stdout/stderr.
#[derive(Debug, Deserialize, Clone, Copy, serde::Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum LogSink {
    /// Persist service output to systemg-managed log files.
    #[default]
    File,
    /// Discard service output without creating log writer threads or files.
    None,
}

/// Logging configuration shared by global and service-level config blocks.
#[derive(Debug, Deserialize, Clone, serde::Serialize, Default)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub struct LogsConfig {
    /// Where service stdout/stderr should be sent.
    pub sink: Option<LogSink>,
    /// Maximum active log-file size before rotation.
    pub max_bytes: Option<u64>,
    /// Number of rotated files to retain per active log.
    pub max_files: Option<usize>,
}

/// Fully resolved logging policy for a service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, Deserialize)]
pub struct EffectiveLogsConfig {
    /// Where service stdout/stderr should be sent.
    pub sink: LogSink,
    /// Maximum active log-file size before rotation.
    pub max_bytes: u64,
    /// Number of rotated files to retain per active log.
    pub max_files: usize,
}

impl Default for EffectiveLogsConfig {
    fn default() -> Self {
        let (max_bytes, max_files) = log_defaults();
        Self {
            sink: LogSink::File,
            max_bytes,
            max_files,
        }
    }
}

impl LogsConfig {
    /// Resolves this logging block over the built-in defaults.
    pub fn to_effective(&self) -> EffectiveLogsConfig {
        Self::merge(None, Some(self))
    }

    /// Resolves service logging over global logging and built-in defaults.
    pub fn merge(
        global: Option<&LogsConfig>,
        service: Option<&LogsConfig>,
    ) -> EffectiveLogsConfig {
        let defaults = EffectiveLogsConfig::default();
        EffectiveLogsConfig {
            sink: service
                .and_then(|logs| logs.sink)
                .or_else(|| global.and_then(|logs| logs.sink))
                .unwrap_or(defaults.sink),
            max_bytes: service
                .and_then(|logs| logs.max_bytes)
                .or_else(|| global.and_then(|logs| logs.max_bytes))
                .unwrap_or(defaults.max_bytes),
            max_files: service
                .and_then(|logs| logs.max_files)
                .or_else(|| global.and_then(|logs| logs.max_files))
                .unwrap_or(defaults.max_files),
        }
    }
}

/// Snapshot collection mode for status and inspect views.
#[derive(Debug, Deserialize, Clone, Copy, serde::Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum StatusSnapshotMode {
    /// Use persisted state only; no background live process snapshot refresh.
    Off,
    /// Collect cheap service state without process tree expansion.
    #[default]
    Summary,
    /// Collect the full process tree and runtime command details.
    Detailed,
}

/// Status and inspect snapshot configuration.
#[derive(Debug, Deserialize, Clone, serde::Serialize)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub struct StatusConfig {
    /// Snapshot collection mode.
    pub snapshot_mode: StatusSnapshotMode,
    /// Interval between background status snapshot refreshes.
    pub snapshot_interval_secs: u64,
}

impl Default for StatusConfig {
    fn default() -> Self {
        Self {
            snapshot_mode: StatusSnapshotMode::Summary,
            snapshot_interval_secs: STATUS_DEFAULT_SNAPSHOT_INTERVAL_SECS,
        }
    }
}

impl StatusConfig {
    /// Returns the clamped snapshot refresh interval.
    pub fn snapshot_interval(&self) -> Duration {
        Duration::from_secs(self.snapshot_interval_secs.clamp(1, 300))
    }
}

/// Top-level metrics configuration block.
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
#[serde(deny_unknown_fields)]
pub struct MetricsConfig {
    /// Number of minutes to retain in-memory samples (minimum: 1).
    pub retention_minutes: u64,
    /// Sampling interval in seconds (clamped between 1 and 60).
    pub sample_interval_secs: u64,
    /// Maximum memory used across all ring buffers (bytes).
    pub max_memory_bytes: usize,
    /// Optional directory path for spillover segments.
    pub spillover_path: Option<String>,
    /// Maximum bytes to persist on disk for spillover segments.
    pub spillover_max_bytes: Option<u64>,
    /// Preferred segment size when rotating spillover files.
    pub spillover_segment_bytes: Option<u64>,
}

impl Default for MetricsConfig {
    /// Returns the default this item.
    fn default() -> Self {
        Self {
            retention_minutes: METRICS_DEFAULT_RETENTION_MINUTES,
            sample_interval_secs: METRICS_DEFAULT_SAMPLE_INTERVAL_SECS,
            max_memory_bytes: METRICS_DEFAULT_MAX_MEMORY_BYTES,
            spillover_path: None,
            spillover_max_bytes: None,
            spillover_segment_bytes: None,
        }
    }
}

impl MetricsConfig {
    /// Converts the configuration into runtime settings.
    pub fn to_settings(&self, project_dir: Option<&Path>) -> MetricsSettings {
        let retention_minutes = self.retention_minutes.max(1);
        let sample_interval_secs = self.sample_interval_secs.clamp(1, 60);
        let max_memory_bytes = self.max_memory_bytes.max(128 * 1024);

        let spillover = self.spillover_path.as_ref().and_then(|raw| {
            let mut path = PathBuf::from(raw);
            if path.is_relative()
                && let Some(base) = project_dir
            {
                path = base.join(path);
            }

            let max_bytes = self.spillover_max_bytes.unwrap_or(6 * 1024 * 1024);
            if max_bytes == 0 {
                return None;
            }

            Some(SpilloverSettings {
                directory: path,
                max_bytes,
                segment_bytes: self
                    .spillover_segment_bytes
                    .unwrap_or(METRICS_DEFAULT_SPILLOVER_SEGMENT_BYTES),
            })
        });

        MetricsSettings {
            retention: Duration::from_secs(retention_minutes * 60),
            sample_interval: Duration::from_secs(sample_interval_secs),
            max_memory_bytes,
            spillover,
        }
    }
}

/// Skip configuration for a service.
#[derive(Debug, Deserialize, Clone, serde::Serialize)]
#[serde(untagged)]
pub enum SkipConfig {
    /// Boolean flag that, when `true`, always skips the service.
    Flag(bool),
    /// Command that decides whether the service should be skipped.
    /// A zero exit status means the service is skipped.
    Command(String),
}

/// Spawn mode configuration for dynamic child process creation.
#[derive(Debug, Deserialize, Clone, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SpawnMode {
    /// Static mode - no dynamic spawning allowed (default).
    Static,
    /// Dynamic mode - allows runtime spawning of child processes.
    Dynamic,
}

/// Configuration for dynamic process spawning.
#[derive(Debug, Deserialize, Clone, serde::Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SpawnConfig {
    /// Spawn mode (static or dynamic).
    pub mode: Option<SpawnMode>,
    /// Resource and safety limits for dynamically spawned children.
    pub limits: Option<SpawnLimitsConfig>,
}

/// Resource limits and policies for dynamically spawned children.
#[derive(Debug, Deserialize, Clone, serde::Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SpawnLimitsConfig {
    /// Maximum number of direct children allowed.
    pub children: Option<u32>,
    /// Maximum depth of the spawn tree (levels of recursion).
    pub depth: Option<u32>,
    /// Maximum total descendants across all levels.
    pub descendants: Option<u32>,
    /// Total memory limit shared by entire spawn tree.
    pub total_memory: Option<String>,
    /// Policy for handling process tree termination.
    pub termination_policy: Option<TerminationPolicy>,
}

/// Policy for handling process termination in spawn trees.
#[derive(Debug, Deserialize, Clone, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TerminationPolicy {
    /// Cascade - terminate all descendants when parent dies.
    Cascade,
    /// Orphan - leave children running when parent dies.
    Orphan,
    /// Reparent - reassign children to init process.
    Reparent,
}

/// Readiness condition a dependency must reach before dependents start.
#[derive(Debug, Default, Deserialize, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DependsOnCondition {
    /// Dependency is running (and passed its health check, if any).
    #[default]
    Started,
    /// Dependency exited successfully before dependents start.
    Completed,
}

/// A single `depends_on` entry: a bare service name or a detailed form
/// with an explicit readiness condition.
#[derive(Debug, Deserialize, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(untagged)]
pub enum DependsOn {
    /// Bare service name; waits for the dependency to start.
    Name(String),
    /// Detailed form selecting how long to wait for the dependency.
    Detailed {
        /// Name of the dependency service.
        service: String,
        /// Condition the dependency must reach.
        #[serde(default)]
        condition: DependsOnCondition,
    },
}

impl DependsOn {
    /// Name of the dependency service.
    pub fn service(&self) -> &str {
        match self {
            DependsOn::Name(name) => name,
            DependsOn::Detailed { service, .. } => service,
        }
    }

    /// Condition the dependency must reach before dependents start.
    pub fn condition(&self) -> DependsOnCondition {
        match self {
            DependsOn::Name(_) => DependsOnCondition::Started,
            DependsOn::Detailed { condition, .. } => *condition,
        }
    }
}

impl From<&str> for DependsOn {
    fn from(name: &str) -> Self {
        DependsOn::Name(name.to_string())
    }
}

impl From<String> for DependsOn {
    fn from(name: String) -> Self {
        DependsOn::Name(name)
    }
}

/// Configuration for an individual service.
///
/// Unknown keys are refused rather than ignored: a misspelled or retired key
/// reads as configuration that is in force when it is not — a manifest can
/// declare alerting, isolation or a schedule and get none of it, with nothing
/// in `validate` or the logs to say so.
#[derive(Debug, Default, Deserialize, Clone, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceConfig {
    /// Command used to start the service, run through `sh -c`.
    ///
    /// Empty when the service declares `exec` instead; load-time normalisation
    /// fills it from the argv so identity, status, and diagnostics keep one
    /// command text to show.
    #[serde(default)]
    pub command: String,
    /// Argv form: the program and its arguments, run directly with no shell.
    ///
    /// A shell wrapper stays resident for the life of the service, so the
    /// tracked pid is the shell rather than the workload. Declaring argv
    /// removes it — signals, metrics, and exit status then land on the process
    /// that does the work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec: Option<Vec<String>>,
    /// Directory the service runs in, overriding the manifest's directory.
    ///
    /// Without it a command needing a different directory has to say
    /// `cd elsewhere && ...`, which forces a shell and keeps a wrapper
    /// resident for as long as the service runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    /// Optional environment variables for the service.
    pub env: Option<EnvConfig>,
    /// User that should own the running process.
    pub user: Option<String>,
    /// Primary group for the running process.
    pub group: Option<String>,
    /// Supplementary groups to apply after switching users.
    #[serde(default, rename = "supplementary_groups")]
    pub supplementary_groups: Option<Vec<String>>,
    /// Resource limit configuration applied prior to exec.
    pub limits: Option<LimitsConfig>,
    /// Linux capabilities retained for the service when started as root.
    pub capabilities: Option<Vec<String>>,
    /// Namespace and confinement settings for sandboxed execution.
    pub isolation: Option<IsolationConfig>,
    /// Restart policy (e.g., "always", "on-failure", "never").
    pub restart_policy: Option<String>,
    /// Backoff time before restarting a failed service.
    pub backoff: Option<String>,
    /// Maximum number of restart attempts before giving up (None = unlimited).
    pub max_restarts: Option<u32>,
    /// List of services that must start before this service.
    pub depends_on: Option<Vec<DependsOn>>,
    /// Deployment strategy configuration.
    pub deployment: Option<DeploymentConfig>,
    /// Hooks for successful starts and unsuccessful exits.
    pub hooks: Option<Hooks>,
    /// Cron configuration for scheduled service execution.
    pub cron: Option<CronConfig>,
    /// Optional skip configuration that determines if the service should be skipped.
    pub skip: Option<SkipConfig>,
    /// Dynamic process spawning configuration.
    pub spawn: Option<SpawnConfig>,
    /// Service output logging overrides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logs: Option<LogsConfig>,
    /// Project this service belongs to, injected during multi-project fan-out so
    /// identical service configs in different projects hash distinctly and never
    /// collide in the shared pid/state files. `None` for single-project files, so
    /// their existing state-file keys stay byte-for-byte unchanged (no migration).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_scope: Option<String>,
    /// Command-bearing fields as written, before `${VAR}` expansion. Anything
    /// that shows one of these fields (status, inspect, logs, diagnostics)
    /// reads it from here so values pulled from the environment (proxy
    /// passwords, API tokens) never reach the output. Never serialized, so it
    /// stays out of the service hash.
    #[serde(skip)]
    pub templates: HashMap<CommandField, String>,
    /// The `(name, value)` pairs `${VAR}` expansion substituted into the
    /// service command, captured at load. Lets the supervisor put `${NAME}`
    /// back into a live command line read from the process table. Never
    /// serialized, so it stays inside the process that loaded the config.
    #[serde(skip)]
    pub expansions: Expansions,
}

/// `(name, value)` pairs substituted into a service command. `Debug` prints
/// only the names, so logging a `ServiceConfig` never prints the values.
#[derive(Clone, Default)]
pub struct Expansions(pub Vec<(String, String)>);

impl fmt::Debug for Expansions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.0.iter().map(|(name, _)| name))
            .finish()
    }
}

/// A service field that holds a command or URL worth hiding secrets in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommandField {
    /// `command`, or `exec` rendered as a shell line.
    Command,
    /// `deployment.pre_start`.
    PreStart,
    /// `deployment.health_check.command`.
    HealthCommand,
    /// `deployment.health_check.url`.
    HealthUrl,
    /// `deployment.blue_green.switch_command`.
    SwitchCommand,
    /// `deployment.blue_green.candidate_health_check.command`.
    CandidateCommand,
    /// `deployment.blue_green.candidate_health_check.url`.
    CandidateUrl,
    /// `deployment.blue_green.switch_verify.command`.
    VerifyCommand,
    /// `deployment.blue_green.switch_verify.url`.
    VerifyUrl,
    /// `hooks.onstart.command`.
    OnStart,
    /// `hooks.onerr.command`.
    OnErr,
    /// `skip` in its command form.
    Skip,
}

impl CommandField {
    /// Every field, for collecting templates.
    pub const ALL: [CommandField; 12] = [
        CommandField::Command,
        CommandField::PreStart,
        CommandField::HealthCommand,
        CommandField::HealthUrl,
        CommandField::SwitchCommand,
        CommandField::CandidateCommand,
        CommandField::CandidateUrl,
        CommandField::VerifyCommand,
        CommandField::VerifyUrl,
        CommandField::OnStart,
        CommandField::OnErr,
        CommandField::Skip,
    ];

    /// Reads this field's text from a service, rendering `exec` for `Command`.
    fn read(self, service: &ServiceConfig) -> Option<String> {
        let deployment = service.deployment.as_ref();
        let blue_green = deployment.and_then(|d| d.blue_green.as_ref());
        let health = deployment.and_then(|d| d.health_check.as_ref());
        let candidate = blue_green.and_then(|b| b.candidate_health_check.as_ref());
        let verify = blue_green.and_then(|b| b.switch_verify.as_ref());
        let hooks = service.hooks.as_ref();
        match self {
            CommandField::Command => Some(match service.exec.as_deref() {
                Some(argv) => render_argv(argv),
                None => service.command.clone(),
            }),
            CommandField::PreStart => deployment.and_then(|d| d.pre_start.clone()),
            CommandField::HealthCommand => health.and_then(|h| h.command.clone()),
            CommandField::HealthUrl => health.and_then(|h| h.url.clone()),
            CommandField::SwitchCommand => {
                blue_green.and_then(|b| b.switch_command.clone())
            }
            CommandField::CandidateCommand => candidate.and_then(|h| h.command.clone()),
            CommandField::CandidateUrl => candidate.and_then(|h| h.url.clone()),
            CommandField::VerifyCommand => verify.and_then(|h| h.command.clone()),
            CommandField::VerifyUrl => verify.and_then(|h| h.url.clone()),
            CommandField::OnStart => hooks
                .and_then(|h| h.onstart.as_ref())
                .map(|a| a.command.clone()),
            CommandField::OnErr => hooks
                .and_then(|h| h.onerr.as_ref())
                .map(|a| a.command.clone()),
            CommandField::Skip => match &service.skip {
                Some(SkipConfig::Command(command)) => Some(command.clone()),
                _ => None,
            },
        }
    }
}

impl ServiceConfig {
    /// Returns `field` as it should be shown to anyone: the text as written
    /// when known, otherwise `fallback`, with URL credentials masked.
    pub fn shown(&self, field: CommandField, fallback: &str) -> String {
        crate::redact::redact_command(
            self.templates
                .get(&field)
                .map(String::as_str)
                .unwrap_or(fallback),
        )
    }

    /// Returns the service command as it should be shown to anyone.
    pub fn display_command(&self) -> String {
        self.shown(CommandField::Command, &self.command)
    }

    /// Returns a live command line of this service as it should be shown:
    /// every value `${VAR}` expansion put into the command is swapped back
    /// for `${NAME}`, then URL credentials are masked.
    ///
    /// Values are matched in one leftmost-longest pass so a short value never
    /// splits a longer one (`PORT=123` inside `TOKEN=abc123`).
    pub fn shown_runtime(&self, text: &str) -> String {
        let mut pairs: Vec<&(String, String)> = self
            .expansions
            .0
            .iter()
            .filter(|(_, value)| !value.is_empty())
            .collect();
        pairs.sort_by(|a, b| {
            b.1.len()
                .cmp(&a.1.len())
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.0.cmp(&b.0))
        });
        pairs.dedup_by(|a, b| a.1 == b.1);
        if pairs.is_empty() {
            return crate::redact::redact_command(text);
        }

        let pattern = pairs
            .iter()
            .map(|(_, value)| regex::escape(value))
            .collect::<Vec<_>>()
            .join("|");
        let Ok(values) = Regex::new(&pattern) else {
            return self.display_command();
        };
        let names: HashMap<&str, &str> = pairs
            .iter()
            .map(|(name, value)| (value.as_str(), name.as_str()))
            .collect();
        let restored = values.replace_all(text, |caps: &regex::Captures| {
            format!("${{{}}}", names.get(&caps[0]).copied().unwrap_or_default())
        });
        crate::redact::redact_command(&restored)
    }
}

/// Resource limit overrides configured per service.
#[derive(Debug, Deserialize, Clone, serde::Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct LimitsConfig {
    /// Maximum number of open file descriptors (`RLIMIT_NOFILE`).
    pub nofile: Option<LimitValue>,
    /// Maximum number of processes (`RLIMIT_NPROC`).
    pub nproc: Option<LimitValue>,
    /// Maximum locked memory in bytes (`RLIMIT_MEMLOCK`).
    pub memlock: Option<LimitValue>,
    /// CPU scheduling priority (`nice` value, -20..19).
    pub nice: Option<i32>,
    /// CPU affinity mask specified as CPU indices.
    pub cpu_affinity: Option<Vec<u16>>,
    /// Optional cgroup v2 parameters applied after spawn.
    pub cgroup: Option<CgroupConfig>,
}

/// Configuration options for cgroup v2 controllers.
#[derive(Debug, Deserialize, Clone, serde::Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct CgroupConfig {
    /// Absolute path for the cgroup base. When omitted, a root supervisor uses
    /// `/sys/fs/cgroup/systemg` and a non-root supervisor uses the cgroup that
    /// systemd delegated to it.
    pub root: Option<String>,
    /// Memory limit written to `memory.max` (e.g., `512M`, `max`).
    pub memory_max: Option<String>,
    /// CPU quota written to `cpu.max` (e.g., `max` or `200000 100000`).
    pub cpu_max: Option<String>,
    /// CPU weight written to `cpu.weight` (between 1 and 10000).
    pub cpu_weight: Option<u64>,
}

/// Value accepted for `setrlimit`-backed configuration entries.
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum LimitValue {
    /// A fixed numeric soft+hard limit.
    Fixed(u64),
    /// Unlimited (maps to `RLIM_INFINITY`).
    Unlimited,
}

impl<'de> Deserialize<'de> for LimitValue {
    /// Handles deserialize.
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        /// Represents limit visitor.
        struct LimitVisitor;

        impl<'de> serde::de::Visitor<'de> for LimitVisitor {
            type Value = LimitValue;

            /// Handles expecting.
            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str(
                    "a non-negative integer, an optional size suffix (e.g. 512M), or 'unlimited'",
                )
            }

            /// Visits u64.
            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(LimitValue::Fixed(value))
            }

            /// Visits str.
            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                match parse_limit(value) {
                    Ok(bytes) => Ok(LimitValue::Fixed(bytes)),
                    Err(LimitParseError::Unlimited) => Ok(LimitValue::Unlimited),
                    Err(LimitParseError::Invalid(_)) => {
                        Err(E::invalid_value(serde::de::Unexpected::Str(value), &self))
                    }
                }
            }

            /// Visits i64.
            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                if value < 0 {
                    return Err(E::invalid_value(
                        serde::de::Unexpected::Signed(value),
                        &"non-negative integer",
                    ));
                }
                Ok(LimitValue::Fixed(value as u64))
            }
        }

        deserializer.deserialize_any(LimitVisitor)
    }
}

#[derive(Debug)]
/// Defines limit parse error values.
enum LimitParseError {
    Unlimited,
    Invalid(String),
}

/// Parses limit.
fn parse_limit(input: &str) -> Result<u64, LimitParseError> {
    let trimmed = input.trim();
    if trimmed.eq_ignore_ascii_case("unlimited") {
        return Err(LimitParseError::Unlimited);
    }

    let normalized = trimmed.replace('_', "");
    let without_bytes = normalized.trim_end_matches(&['B', 'b'][..]);

    let (number_part, factor) = match without_bytes.chars().last() {
        Some(suffix) if suffix.is_ascii_alphabetic() => {
            let len = without_bytes.len() - suffix.len_utf8();
            let number_part = &without_bytes[..len];
            let multiplier = match suffix.to_ascii_uppercase() {
                'K' => 1u128 << 10,
                'M' => 1u128 << 20,
                'G' => 1u128 << 30,
                'T' => 1u128 << 40,
                _ => return Err(LimitParseError::Invalid(trimmed.to_string())),
            };
            (number_part.trim(), multiplier)
        }
        _ => (without_bytes.trim(), 1u128),
    };

    if number_part.is_empty() {
        return Err(LimitParseError::Invalid(trimmed.to_string()));
    }

    let value = number_part
        .parse::<u128>()
        .map_err(|_| LimitParseError::Invalid(trimmed.to_string()))?;

    let bytes = value
        .checked_mul(factor)
        .ok_or_else(|| LimitParseError::Invalid(trimmed.to_string()))?;

    u64::try_from(bytes).map_err(|_| LimitParseError::Invalid(trimmed.to_string()))
}

impl std::fmt::Display for LimitParseError {
    /// Handles fmt.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LimitParseError::Unlimited => write!(f, "value represents unlimited"),
            LimitParseError::Invalid(value) => write!(f, "invalid limit value '{value}'"),
        }
    }
}

impl std::error::Error for LimitParseError {}

/// Linux namespace and confinement options.
#[derive(Debug, Deserialize, Clone, serde::Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct IsolationConfig {
    /// Enable network namespace isolation.
    pub network: Option<bool>,
    /// Enable mount namespace isolation.
    pub mount: Option<bool>,
    /// Enable PID namespace isolation.
    pub pid: Option<bool>,
    /// Enable user namespace isolation.
    pub user: Option<bool>,
    /// Apply seccomp filtering profile.
    pub seccomp: Option<String>,
    /// AppArmor profile to enforce.
    pub apparmor_profile: Option<String>,
    /// SELinux context to apply.
    pub selinux_context: Option<String>,
    /// Restrict device access similar to `PrivateDevices`.
    pub private_devices: Option<bool>,
    /// Restrict temporary directories similar to `PrivateTmp`.
    pub private_tmp: Option<bool>,
    /// Landlock filesystem sandbox: confine the service to the listed paths.
    pub landlock: Option<LandlockConfig>,
}

/// Landlock filesystem confinement. Paths not covered here become inaccessible
/// to the service. Enforced fail-closed under schema v3.
#[derive(Debug, Deserialize, Clone, serde::Serialize, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LandlockConfig {
    /// Paths the service may read (and traverse).
    #[serde(default)]
    pub ro_paths: Vec<PathBuf>,
    /// Paths the service may read and write.
    #[serde(default)]
    pub rw_paths: Vec<PathBuf>,
}

impl ServiceConfig {
    /// Returns whether this service should restart after an unsuccessful exit.
    pub(crate) fn restarts_after_failure(&self) -> bool {
        matches!(
            self.restart_policy.as_deref(),
            Some(RESTART_ALWAYS | RESTART_ON_FAILURE)
        )
    }

    /// Returns whether this service should restart after a successful exit.
    pub(crate) fn restarts_after_success(&self) -> bool {
        self.restart_policy.as_deref() == Some(RESTART_ALWAYS)
    }

    /// Returns whether this service explicitly disables automatic restarts.
    pub(crate) fn restart_is_disabled(&self) -> bool {
        self.restart_policy.as_deref() == Some(RESTART_NEVER)
    }

    /// Resolves effective logging settings for this service.
    pub fn effective_logs(&self, global: &LogsConfig) -> EffectiveLogsConfig {
        LogsConfig::merge(Some(global), self.logs.as_ref())
    }

    /// Computes a stable hash of this service configuration, excluding the service name.
    /// This hash is used to identify the service state across renames.
    ///
    /// # Returns
    /// A 16-character hexadecimal string representing the first 64 bits of the SHA256 hash.
    ///
    /// Serializes through `serde_json::Value` (a `BTreeMap`-backed object) so map
    /// fields like `env.vars` emit their keys in sorted order. Serializing `self`
    /// directly walks the source `HashMap`s in random per-instance order, so two
    /// independent loads of the same manifest would hash differently and every
    /// hash-based comparison (idempotent re-registration, restart reconcile
    /// diffing, state keys) would spuriously see a change. This canonical form is
    /// stable across loads.
    pub fn compute_hash(&self) -> String {
        let mut value = serde_json::to_value(self)
            .expect("ServiceConfig should always be serializable");
        // `command` is rendered from `exec` for display, so hashing both would
        // tie a service's identity to how argv happens to be printed.
        if self.exec.is_some()
            && let Some(map) = value.as_object_mut()
        {
            map.remove("command");
        }
        let json =
            serde_json::to_string(&value).expect("JSON value is always serializable");
        let mut hasher = Sha256::new();
        hasher.update(json.as_bytes());
        let result = hasher.finalize();
        format!(
            "{:016x}",
            u64::from_be_bytes(result[0..8].try_into().unwrap())
        )
    }
}

/// Builds the SG0210 diagnostic for a manifest field the runtime cannot read.
///
/// The field path is the whole point: the old failure said only "Invalid
/// duration value" from inside a start attempt, leaving the operator to find
/// which of a manifest's durations it meant.
pub fn manifest_field_diag(
    path: &str,
    value: &str,
    reason: &str,
) -> crate::diag::Diagnostic {
    crate::diag::Diagnostic::error(
        crate::diag::SgCode::ManifestFieldInvalid,
        format!("`{path}` holds a value systemg cannot read"),
    )
    .note(format!("`{value}` — {reason}"))
    .note("the manifest was refused; nothing it declares was touched")
    .help_cmd("check the whole manifest", "sysg validate -c <config>")
    .help_docs()
}

/// Parses a byte size such as `512M` into a plain byte count.
///
/// Exposed so the cgroup writer can turn a manifest's suffixed size into the
/// decimal count `memory.max` actually accepts.
pub fn parse_byte_limit(raw: &str) -> Option<u64> {
    parse_limit(raw).ok()
}

/// Whether a `cpu.max` value is one the kernel will accept: `max`, or a quota
/// and period pair.
fn cpu_max_is_valid(raw: &str) -> bool {
    let mut parts = raw.split_whitespace();
    let Some(quota) = parts.next() else {
        return false;
    };
    // The kernel spells the sentinel lowercase, and rejects a zero quota or
    // period outright; accepting either here would bless a value that fails at
    // the controller and leaves the service unbounded.
    let quota_ok = quota == "max" || quota.parse::<u64>().is_ok_and(|value| value > 0);
    let period_ok = match parts.next() {
        Some(period) => period.parse::<u64>().is_ok_and(|value| value > 0),
        None => true,
    };
    quota_ok && period_ok && parts.next().is_none()
}

/// Renders argv as a copy-pasteable command line for display and identity.
fn render_argv(argv: &[String]) -> String {
    argv.iter()
        .map(|word| {
            if word.is_empty()
                || word
                    .chars()
                    .any(|c| c.is_whitespace() || "\"'\\$`*?[]{}()<>|&;#~!".contains(c))
            {
                format!("'{}'", word.replace('\'', "'\\''"))
            } else {
                word.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Rejects one duration field, naming its dotted path. Absent fields pass.
fn check_duration(path: &str, raw: Option<&str>) -> Result<(), ProcessManagerError> {
    let Some(raw) = raw else {
        return Ok(());
    };
    duration::parse(raw).map(|_| ()).map_err(|reason| {
        ProcessManagerError::ManifestFieldInvalid {
            path: path.to_string(),
            value: raw.to_string(),
            reason: reason.to_string(),
        }
    })
}

/// Rejects a byte-size field, naming its dotted path. Absent fields pass.
///
/// An unreadable size used to fall back to "no limit at all": the parse
/// returned `None` and the ceiling simply vanished, so a manifest that asked
/// for a memory cap ran with none and nothing said so.
fn check_byte_size(
    path: &str,
    raw: Option<&str>,
    allow_max: bool,
) -> Result<(), ProcessManagerError> {
    let Some(raw) = raw else {
        return Ok(());
    };
    if allow_max && raw.trim().eq_ignore_ascii_case("max") {
        return Ok(());
    }
    match parse_limit(raw) {
        Ok(_) => Ok(()),
        Err(_) => Err(ProcessManagerError::ManifestFieldInvalid {
            path: path.to_string(),
            value: raw.to_string(),
            reason: if allow_max {
                "expected a byte size such as 512M, or `max`".to_string()
            } else {
                "expected a byte size such as 512M".to_string()
            },
        }),
    }
}

/// Rejects a deployment strategy the runtime cannot parse.
///
/// Delegates to the runtime's own parser rather than restating the accepted
/// spellings: a validator that accepted a spelling `start` then silently
/// downgraded to the default is the exact drift this check exists to stop.
fn check_strategy(path: &str, raw: Option<&str>) -> Result<(), ProcessManagerError> {
    let Some(raw) = raw else {
        return Ok(());
    };
    <crate::constants::DeploymentStrategy as std::str::FromStr>::from_str(raw)
        .map(|_| ())
        .map_err(|_| ProcessManagerError::ManifestFieldInvalid {
            path: path.to_string(),
            value: raw.to_string(),
            reason: "expected one of: rolling, immediate".to_string(),
        })
}

/// Rejects every duration on a health check. `interval` additionally refuses
/// zero: the probe loop sleeps for it between attempts, so zero busy-spins
/// rather than meaning "no wait".
fn check_health_check(
    path: &str,
    health_check: Option<&HealthCheckConfig>,
) -> Result<(), ProcessManagerError> {
    let Some(health_check) = health_check else {
        return Ok(());
    };
    if let Some(raw) = health_check.interval.as_deref() {
        duration::parse_positive(raw).map_err(|reason| {
            ProcessManagerError::ManifestFieldInvalid {
                path: format!("{path}.interval"),
                value: raw.to_string(),
                reason: reason.to_string(),
            }
        })?;
    }
    check_duration(
        &format!("{path}.attempt_timeout"),
        health_check.attempt_timeout.as_deref(),
    )?;
    check_duration(
        &format!("{path}.total_timeout"),
        health_check.total_timeout.as_deref(),
    )
}

/// Deployment strategy configuration for a service.
#[derive(Debug, Deserialize, Clone, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeploymentConfig {
    /// Deployment strategy: "rolling" or "immediate".
    pub strategy: Option<String>,
    /// Command to run before starting the new service.
    pub pre_start: Option<String>,
    /// Health check configuration.
    pub health_check: Option<HealthCheckConfig>,
    /// Grace period before stopping the old service instance.
    pub grace_period: Option<String>,
    /// Optional blue/green rollout settings for single-host zero-downtime deployments.
    pub blue_green: Option<BlueGreenDeploymentConfig>,
}

/// Blue/green rollout configuration used by rolling deployments on a single host.
#[derive(Debug, Deserialize, Clone, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct BlueGreenDeploymentConfig {
    /// Environment variable used to inject the selected slot value (defaults to "PORT").
    pub env_var: Option<String>,
    /// Two slot values (commonly two port numbers) used as alternating targets.
    pub slots: Vec<String>,
    /// Command executed to switch traffic to the candidate slot once healthy.
    pub switch_command: Option<String>,
    /// Optional health check for candidate validation (supports `{slot}` substitution).
    pub candidate_health_check: Option<HealthCheckConfig>,
    /// Optional health check to verify after switch command completes.
    pub switch_verify: Option<HealthCheckConfig>,
    /// Optional path for persisting the active slot state.
    pub state_path: Option<String>,
}

/// Health check configuration used during rolling deployments.
#[derive(Debug, Clone, serde::Serialize)]
pub struct HealthCheckConfig {
    /// Optional health check URL.
    pub url: Option<String>,
    /// Optional command-based health check.
    pub command: Option<String>,
    /// Time between health check attempts (e.g., "2s").
    pub interval: Option<String>,
    /// Per-probe timeout cap (e.g., "30s"). Bounds each individual attempt;
    /// it does not control the service's whole readiness window.
    pub attempt_timeout: Option<String>,
    /// Total readiness budget (e.g., "5m"). Probing continues for at least this
    /// long even when connection failures return immediately. YAML also accepts
    /// `timeout` for compatibility with early v2 manifests.
    pub total_timeout: Option<String>,
    /// Number of retries before giving up.
    pub retries: Option<u32>,
    /// `url` as written, before `${VAR}` expansion. Never serialized.
    #[serde(skip)]
    pub url_template: Option<String>,
    /// `command` as written, before `${VAR}` expansion. Never serialized.
    #[serde(skip)]
    pub command_template: Option<String>,
}

impl HealthCheckConfig {
    /// Returns what this check probes, as it should be shown in logs and
    /// diagnostics: the command or URL as written, with URL credentials
    /// masked. Command wins when both are set, matching how the check runs.
    pub fn shown_target(&self) -> String {
        let target = self
            .command
            .as_ref()
            .map(|command| self.command_template.as_ref().unwrap_or(command))
            .or_else(|| {
                self.url
                    .as_ref()
                    .map(|url| self.url_template.as_ref().unwrap_or(url))
            })
            .map(String::as_str)
            .unwrap_or("<unconfigured>");
        crate::redact::redact_command(target)
    }

    /// Returns the check's command as it should be shown.
    pub fn shown_command(&self) -> String {
        crate::redact::redact_command(
            self.command_template
                .as_deref()
                .or(self.command.as_deref())
                .unwrap_or_default(),
        )
    }

    /// Returns the check's URL as it should be shown.
    pub fn shown_url(&self) -> String {
        crate::redact::redact_command(
            self.url_template
                .as_deref()
                .or(self.url.as_deref())
                .unwrap_or_default(),
        )
    }

    /// Stamps the as-written URL and command onto this check.
    fn attach_templates(&mut self, url: Option<&String>, command: Option<&String>) {
        self.url_template = url.cloned();
        self.command_template = command.cloned();
    }
}

/// Deserializes the YAML shape accepted for generic health checks before validation.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHealthCheckConfig {
    url: Option<String>,
    command: Option<String>,
    interval: Option<String>,
    attempt_timeout: Option<String>,
    #[serde(alias = "timeout")]
    total_timeout: Option<String>,
    retries: Option<u32>,
}

impl<'de> Deserialize<'de> for HealthCheckConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawHealthCheckConfig::deserialize(deserializer)?;
        if raw.url.is_none() && raw.command.is_none() {
            return Err(D::Error::custom(
                "health check requires at least one of 'url' or 'command'",
            ));
        }

        Ok(Self {
            url: raw.url,
            command: raw.command,
            interval: raw.interval,
            attempt_timeout: raw.attempt_timeout,
            total_timeout: raw.total_timeout,
            retries: raw.retries,
            url_template: None,
            command_template: None,
        })
    }
}

/// Represents environment variables for a service.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct EnvConfig {
    /// Optional path to an environment file.
    pub file: Option<String>,
    /// Key-value pairs of environment variables.
    pub vars: Option<HashMap<String, String>>,
    /// Whether to strip caller/session-scoped variables (e.g. `SSH_AUTH_SOCK`)
    /// from the service environment. Defaults to `true`.
    pub clear_session_vars: Option<bool>,
    /// Additional inherited variables to remove from the service environment.
    pub strip: Option<Vec<String>>,
    /// Whether a privilege-dropped service inherits the supervisor's environment.
    /// Defaults to `false`: services that switch user/group start from a clean
    /// environment so root's variables (secrets, `LD_*`) do not leak across the
    /// privilege boundary. Set `true` to opt back into full inheritance.
    pub inherit_env: Option<bool>,
}

#[derive(Debug, Deserialize)]
/// Deserializes supported `env` block shapes before normalizing them into `EnvConfig`.
struct RawEnvConfig {
    /// Optional path to an environment file.
    file: Option<String>,
    /// Explicit nested environment variables.
    vars: Option<HashMap<String, String>>,
    /// Whether to strip caller/session-scoped variables from the service env.
    clear_session_vars: Option<bool>,
    /// Additional inherited variables to remove from the service env.
    strip: Option<Vec<String>>,
    /// Whether a privilege-dropped service inherits the supervisor environment.
    inherit_env: Option<bool>,
    /// Direct key/value pairs provided alongside `file` or instead of `vars`.
    #[serde(flatten)]
    entries: HashMap<String, String>,
}

impl<'de> Deserialize<'de> for EnvConfig {
    /// Deserializes an environment block, accepting either nested `vars` or direct key/value
    /// entries under `env`.
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawEnvConfig::deserialize(deserializer)?;
        let mut vars = raw.entries;

        if let Some(explicit_vars) = raw.vars {
            vars.extend(explicit_vars);
        }

        Ok(Self {
            file: raw.file,
            vars: if vars.is_empty() { None } else { Some(vars) },
            clear_session_vars: raw.clear_session_vars,
            strip: raw.strip,
            inherit_env: raw.inherit_env,
        })
    }
}

impl EnvConfig {
    /// Reads and validates explicit child environment assignments without
    /// changing the supervisor environment.
    pub fn resolve(&self, base: &Path) -> std::io::Result<HashMap<String, String>> {
        let mut values = match self.path(base) {
            Some(path) => load_env_file(&path)?,
            None => HashMap::new(),
        };
        if let Some(vars) = &self.vars {
            for (key, value) in vars {
                validate_env_pair(key, value)?;
                values.insert(key.clone(), value.clone());
            }
        }
        if self.strip.as_ref().is_some_and(|keys| {
            keys.iter().any(|key| validate_env_pair(key, "").is_err())
        }) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid environment variable name in env.strip",
            ));
        }
        Ok(values)
    }

    /// Resolves the full path to the env file based on a base directory.
    pub fn path(&self, base: &Path) -> Option<PathBuf> {
        self.file.as_ref().map(|f| {
            let path = Path::new(f);
            if path.is_absolute() || path.exists() {
                path.to_path_buf()
            } else {
                base.join(path)
            }
        })
    }

    /// Returns the inherited environment variables that must be removed from a
    /// service process. Session-scoped variables are stripped unless
    /// `clear_session_vars` is `false`; `strip` entries are always removed.
    /// A variable explicitly set in `vars` is never stripped.
    pub fn vars_to_strip(&self) -> Vec<String> {
        let mut to_strip: Vec<String> = Vec::new();

        if self.clear_session_vars.unwrap_or(true) {
            to_strip.extend(
                crate::constants::SESSION_SCOPED_ENV_VARS
                    .iter()
                    .map(|var| var.to_string()),
            );
        }

        if let Some(extra) = &self.strip {
            to_strip.extend(extra.iter().cloned());
        }

        if let Some(vars) = &self.vars {
            to_strip.retain(|var| !vars.contains_key(var));
        }

        to_strip.sort();
        to_strip.dedup();
        to_strip
    }

    /// Merges two EnvConfig instances, with the service-level config taking precedence.
    /// Returns a new EnvConfig that combines root and service-level settings.
    pub fn merge(
        root: Option<&EnvConfig>,
        service: Option<&EnvConfig>,
    ) -> Option<EnvConfig> {
        match (root, service) {
            (None, None) => None,
            (Some(r), None) => Some(r.clone()),
            (None, Some(s)) => Some(s.clone()),
            (Some(root_cfg), Some(service_cfg)) => {
                let mut merged_vars = root_cfg.vars.clone().unwrap_or_default();
                if let Some(service_vars) = &service_cfg.vars {
                    merged_vars.extend(service_vars.clone());
                }
                let file = service_cfg.file.clone().or_else(|| root_cfg.file.clone());

                let mut merged_strip = root_cfg.strip.clone().unwrap_or_default();
                if let Some(service_strip) = &service_cfg.strip {
                    merged_strip.extend(service_strip.clone());
                }

                Some(EnvConfig {
                    file,
                    vars: if merged_vars.is_empty() {
                        None
                    } else {
                        Some(merged_vars)
                    },
                    clear_session_vars: service_cfg
                        .clear_session_vars
                        .or(root_cfg.clear_session_vars),
                    strip: if merged_strip.is_empty() {
                        None
                    } else {
                        Some(merged_strip)
                    },
                    inherit_env: service_cfg.inherit_env.or(root_cfg.inherit_env),
                })
            }
        }
    }
}

/// Command executed for a service hook.
#[derive(Debug, Deserialize, Clone, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct HookAction {
    /// Shell command to execute for this hook.
    pub command: String,
    /// Optional timeout for the hook command (e.g., "5s", "1m").
    pub timeout: Option<String>,
    /// `command` as written, before `${VAR}` expansion. Never serialized.
    #[serde(skip)]
    pub command_template: Option<String>,
}

impl HookAction {
    /// Returns the hook command as it should be shown in logs.
    pub fn shown(&self) -> String {
        crate::redact::redact_command(
            self.command_template.as_deref().unwrap_or(&self.command),
        )
    }
}

/// Hooks that run after a successful start or unsuccessful exit.
#[derive(Debug, Deserialize, Clone, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Hooks {
    /// Hook to execute after the service starts successfully.
    pub onstart: Option<HookAction>,
    /// Hook to execute after the service exits unsuccessfully.
    pub onerr: Option<HookAction>,
}

/// Cron configuration for scheduled service execution.
#[derive(Debug, Deserialize, Clone, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct CronConfig {
    /// Cron expression defining the schedule (e.g., "0 * * * * *").
    pub expression: String,
    /// Optional timezone for cron scheduling (defaults to system timezone).
    pub timezone: Option<String>,
    /// Optional cap on how long one run may take (e.g., "90m"). A run past it
    /// is killed and recorded as timed out. Unset, a run is never killed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<String>,
}

/// Project segment used for a config that has not been finalized yet, and so
/// carries no id. Reserved by `validate_project_id` so no real project can key
/// into it.
pub const UNFINALIZED_PROJECT_SEGMENT: &str = "none";

/// Builds the persistent state key for a service: `{version}:{project}:{service}`.
///
/// This uniquely identifies a service in the state and cron files. Unlike a
/// config hash, two services with identical commands get distinct keys because
/// their names differ.
///
/// A loose service keys under its derived project id like any other; there is no
/// longer a shared `none` segment for them to collide in.
///
/// An empty id still maps to `none`. A config carries one only between parsing
/// and finalization — `into_configs` builds every project that way before
/// `resolve_project_config` assigns the real id — so this is reachable without a
/// bug, and it must not alias onto a real project's key. `none` is a segment no
/// validated project id can equal, since `.`/`..`/`__loose__` are rejected and a
/// derived id always carries a path discriminator.
pub fn state_key(version: Version, project_id: &str, service: &str) -> String {
    let project = if project_id.is_empty() {
        UNFINALIZED_PROJECT_SEGMENT
    } else {
        project_id
    };
    format!("v{version}:{project}:{service}")
}

impl Config {
    /// The persistent state key for one of this config's services.
    pub fn state_key(&self, service: &str) -> String {
        state_key(self.version, &self.project.id, service)
    }

    /// Maps each service name to its persistent state key.
    pub fn state_keys(&self) -> HashMap<String, String> {
        self.services
            .keys()
            .map(|name| (name.clone(), self.state_key(name)))
            .collect()
    }

    /// Computes a mapping from service names to their configuration hashes.
    /// This is used to identify services across renames.
    pub fn service_hashes(&self) -> HashMap<String, String> {
        self.services
            .iter()
            .map(|(name, config)| (name.clone(), config.compute_hash()))
            .collect()
    }

    /// Gets the configuration hash for a specific service by name.
    /// Returns None if the service doesn't exist.
    pub fn get_service_hash(&self, service_name: &str) -> Option<String> {
        self.services
            .get(service_name)
            .map(|cfg| cfg.compute_hash())
    }

    /// Settles each service on one command form and fills the display text.
    ///
    /// A service declares either `command` (shell form) or `exec` (argv form),
    /// never both and never neither. The argv form is rendered into `command`
    /// here so everything downstream — status, logs, hashing, diagnostics —
    /// keeps reading a single field.
    pub fn validate_commands(&mut self) -> Result<(), ProcessManagerError> {
        let mut names: Vec<String> = self.services.keys().cloned().collect();
        names.sort();
        for name in names {
            let scope = self.services[&name].project_scope.clone();
            let base = match scope.as_deref() {
                Some(project) if project != LOOSE_PROJECT_SCOPE => {
                    format!("projects.{project}.services.{name}")
                }
                _ => format!("services.{name}"),
            };
            let service = self
                .services
                .get_mut(&name)
                .expect("service present in this config");

            match service.exec.as_deref() {
                // Normalisation fills `command` from the argv, so a config
                // validated twice -- loaded, handed to the supervisor, loaded
                // again -- must not read its own rendering as a second form.
                Some(argv)
                    if !service.command.trim().is_empty()
                        && service.command != render_argv(argv) =>
                {
                    return Err(ProcessManagerError::ManifestFieldInvalid {
                        path: format!("{base}.exec"),
                        value: render_argv(argv),
                        reason: "the service also declares `command`; keep one form"
                            .to_string(),
                    });
                }
                Some(argv) if argv.is_empty() || argv[0].trim().is_empty() => {
                    return Err(ProcessManagerError::ManifestFieldInvalid {
                        path: format!("{base}.exec"),
                        value: render_argv(argv),
                        reason: "an argv list needs a program to run".to_string(),
                    });
                }
                Some(argv) => {
                    service.command = render_argv(argv);
                }
                None if service.command.trim().is_empty() => {
                    return Err(ProcessManagerError::ManifestFieldInvalid {
                        path: format!("{base}.command"),
                        value: String::new(),
                        reason: "declare `command` (shell form) or `exec` (argv form)"
                            .to_string(),
                    });
                }
                None => {}
            }
        }
        Ok(())
    }

    /// Rejects any duration-valued field the runtime could not interpret.
    ///
    /// Runs at load time so `validate`, `start`, `restart`, and the supervisor
    /// all refuse the same manifests. Before this, durations were parsed lazily
    /// at the point of use, which let `validate` bless a manifest that `start`
    /// then failed on.
    pub fn validate_durations(&self) -> Result<(), ProcessManagerError> {
        let mut names: Vec<&String> = self.services.keys().collect();
        names.sort();
        for name in names {
            let service = &self.services[name];
            // A `projects:` manifest fans out into one Config per project, so a
            // bare `services.db.backoff` would not say which project's `db` it
            // meant. The scope stamped during fan-out is what distinguishes
            // them; a legacy single-project file has none, and top-level
            // services alongside `projects:` are loose, so both stay unqualified
            // — their path is literally `services.<name>` in the file.
            let base = match service.project_scope.as_deref() {
                Some(project) if project != LOOSE_PROJECT_SCOPE => {
                    format!("projects.{project}.services.{name}")
                }
                _ => format!("services.{name}"),
            };
            check_duration(&format!("{base}.backoff"), service.backoff.as_deref())?;

            if let Some(raw) = service
                .cron
                .as_ref()
                .and_then(|cron| cron.timeout.as_deref())
            {
                duration::parse_positive(raw).map_err(|reason| {
                    ProcessManagerError::ManifestFieldInvalid {
                        path: format!("{base}.cron.timeout"),
                        value: raw.to_string(),
                        reason: reason.to_string(),
                    }
                })?;
            }

            if let Some(hooks) = &service.hooks {
                for (hook, action) in [
                    ("onstart", hooks.onstart.as_ref()),
                    ("onerr", hooks.onerr.as_ref()),
                ] {
                    if let Some(action) = action {
                        check_duration(
                            &format!("{base}.hooks.{hook}.timeout"),
                            action.timeout.as_deref(),
                        )?;
                    }
                }
            }

            if let Some(spawn) = &service.spawn
                && let Some(limits) = &spawn.limits
            {
                check_byte_size(
                    &format!("{base}.spawn.limits.total_memory"),
                    limits.total_memory.as_deref(),
                    false,
                )?;
            }

            if let Some(cgroup) = service.limits.as_ref().and_then(|l| l.cgroup.as_ref())
            {
                let cgroup_base = format!("{base}.limits.cgroup");
                check_byte_size(
                    &format!("{cgroup_base}.memory_max"),
                    cgroup.memory_max.as_deref(),
                    true,
                )?;
                if let Some(weight) = cgroup.cpu_weight
                    && !(1..=10_000).contains(&weight)
                {
                    return Err(ProcessManagerError::ManifestFieldInvalid {
                        path: format!("{cgroup_base}.cpu_weight"),
                        value: weight.to_string(),
                        reason: "expected a value between 1 and 10000".to_string(),
                    });
                }
                if let Some(cpu_max) = cgroup.cpu_max.as_deref()
                    && !cpu_max_is_valid(cpu_max)
                {
                    return Err(ProcessManagerError::ManifestFieldInvalid {
                        path: format!("{cgroup_base}.cpu_max"),
                        value: cpu_max.to_string(),
                        reason: "expected `max`, or a quota and period such as `200000 100000`"
                            .to_string(),
                    });
                }
            }

            let Some(deployment) = &service.deployment else {
                continue;
            };
            let base = format!("{base}.deployment");
            // An unrecognised strategy used to fall through to `immediate`, so a
            // typo silently turned a rolling deployment into a hard restart.
            check_strategy(&format!("{base}.strategy"), deployment.strategy.as_deref())?;
            check_duration(
                &format!("{base}.grace_period"),
                deployment.grace_period.as_deref(),
            )?;
            check_health_check(
                &format!("{base}.health_check"),
                deployment.health_check.as_ref(),
            )?;

            if let Some(blue_green) = &deployment.blue_green {
                let base = format!("{base}.blue_green");
                check_health_check(
                    &format!("{base}.candidate_health_check"),
                    blue_green.candidate_health_check.as_ref(),
                )?;
                check_health_check(
                    &format!("{base}.switch_verify"),
                    blue_green.switch_verify.as_ref(),
                )?;
            }
        }
        Ok(())
    }

    /// Returns services ordered so dependencies start before dependents.
    pub fn service_start_order(&self) -> Result<Vec<String>, ProcessManagerError> {
        let mut indegree: HashMap<String, usize> =
            self.services.keys().map(|name| (name.clone(), 0)).collect();
        let mut graph: HashMap<String, Vec<String>> = HashMap::new();

        for (service, cfg) in &self.services {
            if let Some(deps) = &cfg.depends_on {
                for dep in deps {
                    let dep_name = dep.service();
                    if !self.services.contains_key(dep_name) {
                        return Err(ProcessManagerError::UnknownDependency {
                            service: service.clone(),
                            dependency: dep_name.to_string(),
                        });
                    }

                    *indegree.get_mut(service).expect("service must exist") += 1;
                    graph
                        .entry(dep_name.to_string())
                        .or_default()
                        .push(service.clone());
                }
            }
        }

        let mut ready: BTreeSet<String> = indegree
            .iter()
            .filter(|&(_, &deg)| deg == 0)
            .map(|(name, _)| name.clone())
            .collect();

        let mut order = Vec::with_capacity(self.services.len());

        while let Some(service) = ready.pop_first() {
            order.push(service.clone());

            if let Some(children) = graph.get(&service) {
                for child in children {
                    if let Some(deg) = indegree.get_mut(child) {
                        *deg -= 1;
                        if *deg == 0 {
                            ready.insert(child.clone());
                        }
                    }
                }
            }
        }

        if order.len() != self.services.len() {
            let remaining: Vec<String> = indegree
                .into_iter()
                .filter(|(_, deg)| *deg > 0)
                .map(|(name, _)| name)
                .collect();

            return Err(ProcessManagerError::DependencyCycle {
                cycle: remaining.join(" -> "),
            });
        }

        Ok(order)
    }

    /// Returns a map of each service to the services that depend on it.
    pub fn reverse_dependencies(&self) -> HashMap<String, Vec<String>> {
        let mut map: HashMap<String, Vec<String>> = HashMap::new();

        for (service, cfg) in &self.services {
            if let Some(deps) = &cfg.depends_on {
                for dep in deps {
                    map.entry(dep.service().to_string())
                        .or_default()
                        .push(service.clone());
                }
            }
        }

        for dependents in map.values_mut() {
            dependents.sort();
        }

        map
    }
}

/// Expands environment variables within a string.
fn expand_env_vars(
    input: &str,
    values: &HashMap<String, String>,
) -> Result<String, ProcessManagerError> {
    let re = Regex::new(r"\$\{?([A-Za-z_][A-Za-z0-9_]*)\}?").unwrap();
    let mut missing = None;
    let result = re.replace_all(input, |caps: &regex::Captures| {
        let var_name = &caps[1];
        match values.get(var_name) {
            Some(value) => value.clone(),
            None => {
                if missing.is_none() {
                    missing = Some(var_name.to_string());
                }
                String::new()
            }
        }
    });

    if let Some(var_name) = missing {
        return Err(ProcessManagerError::MissingEnvVar(var_name));
    }

    Ok(result.to_string())
}

/// Expands environment variables in every string scalar of a YAML tree.
fn expand_env_vars_value(
    value: serde_yaml::Value,
    values: &HashMap<String, String>,
) -> Result<serde_yaml::Value, ProcessManagerError> {
    use serde_yaml::Value;
    Ok(match value {
        Value::String(text) => Value::String(expand_env_vars(&text, values)?),
        Value::Mapping(map) => {
            let mut out = serde_yaml::Mapping::with_capacity(map.len());
            for (key, val) in map {
                let key = expand_env_vars_value(key, values)?;
                let val = expand_env_vars_value(val, values)?;
                if out.insert(key, val).is_some() {
                    return Err(env_config_error(
                        "duplicate key after environment expansion",
                    ));
                }
            }
            Value::Mapping(out)
        }
        Value::Sequence(seq) => Value::Sequence(
            seq.into_iter()
                .map(|value| expand_env_vars_value(value, values))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Value::Tagged(mut tagged) => {
            tagged.value = expand_env_vars_value(tagged.value, values)?;
            Value::Tagged(tagged)
        }
        other => other,
    })
}

/// Validates the platform-independent environment assignment contract.
fn validate_env_pair(key: &str, value: &str) -> std::io::Result<()> {
    if key.is_empty() || key.contains(['=', '\0']) || value.contains('\0') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid environment variable assignment",
        ));
    }
    Ok(())
}

/// Parses an env file atomically into a local map, without exposing its values
/// in diagnostics or mutating the process environment.
fn load_env_file(path: &Path) -> std::io::Result<HashMap<String, String>> {
    let content = fs::read_to_string(path)?;
    let mut values = HashMap::new();
    for (index, raw) in content.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let malformed = || {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "invalid environment assignment at {}:{}",
                    path.display(),
                    index + 1
                ),
            )
        };
        let (key, value) = line.split_once('=').ok_or_else(malformed)?;
        let key = key.trim();
        let mut value = value.trim();
        if value.starts_with('"') {
            if value.len() < 2 || !value.ends_with('"') {
                return Err(malformed());
            }
            value = &value[1..value.len() - 1];
        }
        validate_env_pair(key, value).map_err(|_| malformed())?;
        values.insert(key.to_string(), value.to_string());
    }
    Ok(values)
}

/// Parses a manifest using its declared schema version and migrates it to the
/// current runtime configuration shape.
pub fn parse_config_manifest(content: &str) -> Result<Config, serde_yaml::Error> {
    let header: ManifestHeader = serde_yaml::from_str(content)?;
    // V2 and V3 share the same manifest shape; the version only changes
    // whether unenforceable sandbox keys fail closed at spawn time.
    match header.version {
        Version::V2 | Version::V3 => {
            let config: ConfigV1 = serde_yaml::from_str(content)?;
            config.try_into().map_err(serde_yaml::Error::custom)
        }
    }
}

/// Parses a manifest into one `Config` per declared project (plus one for any
/// loose top-level services). Single-project and legacy `project:` files yield a
/// one-element vec; a `projects:` map yields one per entry. This is the ingest
/// path the supervisor uses so one file can fan out into many project runtimes.
pub fn parse_config_projects(content: &str) -> Result<Vec<Config>, serde_yaml::Error> {
    parse_config_projects_with_legacy(content).map(|(configs, _)| configs)
}

fn parse_config_projects_with_legacy(
    content: &str,
) -> Result<(Vec<Config>, bool), serde_yaml::Error> {
    let header: ManifestHeader = serde_yaml::from_str(content)?;
    match header.version {
        Version::V2 | Version::V3 => {
            let config: ConfigV1 = serde_yaml::from_str(content)?;
            let legacy = config.projects.is_none() && uses_legacy_project_shape(&config);
            let configs = config.into_configs().map_err(serde_yaml::Error::custom)?;
            Ok((configs, legacy))
        }
    }
}

/// Whether a manifest uses the deprecated single-project shape (an explicit
/// `project:` block, or top-level services with no `projects:` map).
fn uses_legacy_project_shape(config: &ConfigV1) -> bool {
    config.project.is_some() || !config.services.is_empty()
}

/// Scope marker for the project-less (loose) service bundle in a multi-project
/// manifest, so loose services hash distinctly from any real project's.
///
/// This is a parse-time marker, applied before the manifest path that derives a
/// loose project's real id is known. It stays fixed so a service's hash does not
/// change with the file it lives at; the state directory is keyed by the derived
/// id instead.
///
/// Consequence: two identically-defined services in two different loose files
/// share a `compute_hash()`. State no longer collides on that — it is keyed by
/// project — but the Linux cgroup directory in `privilege.rs` still names itself
/// from the hash, so under Linux, as root, with an explicit `limits.cgroup`,
/// those two services would share a cgroup. Qualifying the hash by the derived
/// id would fix it and would also change every existing hash, which the loose
/// state migration matches against; it is deferred until after that lands.
const LOOSE_PROJECT_SCOPE: &str = LOOSE_PROJECT_ID;

/// Stamps each service with its owning project so identical service configs in
/// different projects hash distinctly and never collide in shared state.
fn tag_project_scope(services: &mut HashMap<String, ServiceConfig>, scope: &str) {
    for service in services.values_mut() {
        service.project_scope = Some(scope.to_string());
    }
}

/// Rewrites a legacy `project:` + `services:` manifest into the canonical
/// `projects:` form, returning the converted YAML. A manifest that already uses
/// `projects:` (and has no legacy `project:`) is returned unchanged.
pub fn migrate_manifest(content: &str) -> Result<String, ProcessManagerError> {
    use serde_yaml::{Mapping, Value};

    let mut root: Value =
        serde_yaml::from_str(content).map_err(ProcessManagerError::ConfigParseError)?;
    let Value::Mapping(map) = &mut root else {
        return Err(ProcessManagerError::ConfigParseError(
            serde_yaml::Error::custom("manifest root must be a mapping"),
        ));
    };

    let project_key = Value::String("project".into());
    let projects_key = Value::String("projects".into());
    let services_key = Value::String("services".into());
    let name_key = Value::String("name".into());
    let id_key = Value::String("id".into());

    if map.contains_key(&projects_key) {
        return Ok(content.to_string());
    }

    let Some(project_val) = map.remove(&project_key) else {
        // No project block and no projects: nothing to migrate.
        return Ok(content.to_string());
    };

    // Derive id and optional name from the legacy `project:` block.
    let (id, name) = match project_val {
        Value::String(id) => (id, None),
        Value::Mapping(pm) => {
            let id = pm
                .get(&id_key)
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| {
                    ProcessManagerError::ConfigParseError(serde_yaml::Error::custom(
                        "legacy project block is missing an id",
                    ))
                })?;
            let name = pm
                .get(&name_key)
                .and_then(Value::as_str)
                .map(str::to_string);
            (id, name)
        }
        _ => {
            return Err(ProcessManagerError::ConfigParseError(
                serde_yaml::Error::custom("unrecognized project block shape"),
            ));
        }
    };

    let services = map
        .remove(&services_key)
        .unwrap_or(Value::Mapping(Mapping::new()));

    let mut entry = Mapping::new();
    if let Some(name) = name {
        entry.insert(name_key, Value::String(name));
    }
    entry.insert(services_key, services);

    let mut projects = Mapping::new();
    projects.insert(Value::String(id), Value::Mapping(entry));
    map.insert(projects_key, Value::Mapping(projects));

    // A migrated manifest is a current manifest: bump the schema version so the
    // output boots on the current runtime without a second edit.
    map.insert(
        Value::String("version".into()),
        Value::String(CURRENT_MANIFEST_VERSION.to_string()),
    );

    serde_yaml::to_string(&root).map_err(ProcessManagerError::ConfigParseError)
}

/// Loads and parses the configuration file, expanding environment variables.
pub fn load_config(config_path: Option<&str>) -> Result<Config, ProcessManagerError> {
    let config_path = config_path.map(Path::new).unwrap_or_else(|| {
        if Path::new("systemg.yaml").exists() {
            Path::new("systemg.yaml")
        } else {
            Path::new("sysg.yaml")
        }
    });

    let file = fs::File::open(config_path).map_err(|e| {
        ProcessManagerError::ConfigReadError(std::io::Error::new(
            e.kind(),
            format!("{} ({})", e, config_path.display()),
        ))
    })?;

    load_config_from_file(file, config_path)
}

/// Parses configuration from an already-open, trust-validated descriptor.
///
/// Reading from the same `File` that [`crate::runtime::open_trusted_config`]
/// validated closes the check-to-use race a stat-then-reopen sequence would
/// leave: the bytes parsed here are exactly the bytes that passed validation.
pub fn load_config_from_file(
    file: fs::File,
    config_path: &Path,
) -> Result<Config, ProcessManagerError> {
    let mut configs = load_projects_from_file_inner(file, config_path, false)?;
    if !configs.is_empty() {
        return Ok(configs.remove(0));
    }
    let mut config = Config::default();
    config.project_dir = Some(
        config_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_string_lossy()
            .to_string(),
    );
    config.project = resolve_project_config(config.project, config_path)?;
    Ok(config)
}

/// Loads a manifest into one `Config` per project it declares, applying the same
/// env resolution and validation as [`load_config_from_file`] to each. This is
/// how one file fans out into the multiple project runtimes the supervisor holds.
pub fn load_projects_from_file(
    file: fs::File,
    config_path: &Path,
) -> Result<Vec<Config>, ProcessManagerError> {
    load_projects_from_file_inner(file, config_path, true)
}

/// Shared body of the project loaders, parameterized on whether a deprecated
/// manifest shape warns.
fn load_projects_from_file_inner(
    mut file: fs::File,
    config_path: &Path,
    warn_legacy: bool,
) -> Result<Vec<Config>, ProcessManagerError> {
    use std::io::Read;

    let mut content = String::new();
    file.read_to_string(&mut content).map_err(|e| {
        ProcessManagerError::ConfigReadError(std::io::Error::new(
            e.kind(),
            format!("{} ({})", e, config_path.display()),
        ))
    })?;
    let content = resolve_includes(&content, config_path)?;
    load_projects_from_content(content, config_path, warn_legacy)
}

/// Loads projects without the deprecated-shape warning, for readers that only
/// inspect a manifest. `validate` renders a report; a raw tracing line above it
/// on every single-project manifest is noise, not a finding.
pub(crate) fn load_projects_quiet(
    file: fs::File,
    config_path: &Path,
) -> Result<Vec<Config>, ProcessManagerError> {
    load_projects_from_file_inner(file, config_path, false)
}

/// Loads projects from an already-assembled manifest snapshot, e.g. the
/// resolved YAML persisted in an upgrade handoff. Expansion is structural
/// because a snapshot may have lost its original scalar styles.
pub fn load_projects_from_snapshot(
    content: &str,
    config_path: &Path,
) -> Result<Vec<Config>, ProcessManagerError> {
    load_projects_from_content(content.to_string(), config_path, true)
}

/// Resolves include-expanded manifests with local env scopes before fan-out
/// and per-project validation.
fn load_projects_from_content(
    content: String,
    config_path: &Path,
    warn_legacy: bool,
) -> Result<Vec<Config>, ProcessManagerError> {
    let manifest_dir = config_path.parent().unwrap_or_else(|| Path::new("."));

    parse_config_projects(&content).map_err(ProcessManagerError::ConfigParseError)?;
    let (expanded_content, templates, base_path) =
        expand_manifest_env(&content, manifest_dir)?;
    let (configs, legacy) = parse_config_projects_with_legacy(&expanded_content)
        .map_err(ProcessManagerError::ConfigParseError)?;

    if legacy && warn_legacy {
        let project = configs
            .first()
            .map(|config| config.project.id.as_str())
            .filter(|id| !id.is_empty())
            .unwrap_or(LOOSE_PROJECT_ID);
        warn!(
            "project '{}' uses deprecated 'project:' in '{}'; run \"sysg migrate '{}'\" to convert it to 'projects:'",
            project,
            config_path.display(),
            config_path.display()
        );
    }

    let mut finalized = Vec::with_capacity(configs.len());
    for mut config in configs {
        config.project_dir = Some(base_path.to_string_lossy().to_string());
        config.project = resolve_project_config(config.project, config_path)?;
        for service in config.services.values_mut() {
            service.env = EnvConfig::merge(config.env.as_ref(), service.env.as_ref());
            if let Some(env) = &service.env {
                env.resolve(&base_path)
                    .map_err(ProcessManagerError::ConfigReadError)?;
            }
        }
        config.validate_commands()?;
        config.validate_durations()?;
        config.service_start_order()?;
        attach_raw_commands(&mut config, &templates);
        finalized.push(config);
    }
    Ok(finalized)
}

/// Service identity as `(project scope, service name)`, the pair that is
/// unique across every project a manifest declares.
type ServiceKey = (Option<String>, String);

/// Command provenance captured using the same local scope as interpolation.
struct CommandTemplates {
    fields: HashMap<CommandField, String>,
    expansions: Expansions,
}

/// Local environment snapshot and command provenance for one manifest load.
struct EnvLoader<'a> {
    base: &'a Path,
    ambient: HashMap<String, String>,
    templates: HashMap<ServiceKey, CommandTemplates>,
}

fn env_config_error(message: &str) -> ProcessManagerError {
    ProcessManagerError::ConfigParseError(serde_yaml::Error::custom(message))
}

fn block_env(
    block: &serde_yaml::Mapping,
) -> Result<Option<EnvConfig>, ProcessManagerError> {
    block
        .get(serde_yaml::Value::String("env".to_string()))
        .map(|value| serde_yaml::from_value::<Option<EnvConfig>>(value.clone()))
        .transpose()
        .map(Option::flatten)
        .map_err(ProcessManagerError::ConfigParseError)
}

impl EnvLoader<'_> {
    fn values(
        &self,
        config: Option<&EnvConfig>,
    ) -> Result<HashMap<String, String>, ProcessManagerError> {
        let mut values = self.ambient.clone();
        if let Some(config) = config {
            values.extend(
                config
                    .resolve(self.base)
                    .map_err(ProcessManagerError::ConfigReadError)?,
            );
        }
        Ok(values)
    }

    fn block(
        &mut self,
        mut block: serde_yaml::Mapping,
        config: Option<EnvConfig>,
        scope: Option<String>,
    ) -> Result<serde_yaml::Mapping, ProcessManagerError> {
        use serde_yaml::Value;
        let services_key = Value::String("services".to_string());
        let services = block.remove(&services_key);
        let values = self.values(config.as_ref())?;
        let Value::Mapping(mut expanded) =
            expand_env_vars_value(Value::Mapping(block), &values)?
        else {
            return Err(env_config_error("expected a project mapping"));
        };
        if let Some(services) = services {
            let Value::Mapping(services) = services else {
                return Err(env_config_error("services must be a mapping"));
            };
            let mut entries = serde_yaml::Mapping::new();
            for (name, value) in services {
                let service: ServiceConfig = serde_yaml::from_value(value.clone())
                    .map_err(ProcessManagerError::ConfigParseError)?;
                let merged = EnvConfig::merge(config.as_ref(), service.env.as_ref());
                let values = self.values(merged.as_ref())?;
                let name = name
                    .as_str()
                    .ok_or_else(|| env_config_error("service name must be a string"))?;
                let name = expand_env_vars(name, &values)?;
                let fields: HashMap<_, _> = CommandField::ALL
                    .into_iter()
                    .filter_map(|field| field.read(&service).map(|text| (field, text)))
                    .collect();
                let expansions = fields
                    .get(&CommandField::Command)
                    .map(|template| Expansions(referenced_env_values(template, &values)))
                    .unwrap_or_default();
                let value = expand_env_vars_value(value, &values)?;
                if entries.insert(Value::String(name.clone()), value).is_some() {
                    return Err(env_config_error(
                        "duplicate service after environment expansion",
                    ));
                }
                self.templates.insert(
                    (scope.clone(), name),
                    CommandTemplates { fields, expansions },
                );
            }
            expanded.insert(services_key, Value::Mapping(entries));
        }
        Ok(expanded)
    }
}

/// The folder a manifest's projects run from.
///
/// Without `root` it is the manifest's own folder, exactly as written. With
/// `root`, a relative value resolves from the manifest's folder and an
/// absolute one is used as written. The result must be an existing directory,
/// or the manifest is refused at load, so `start` and `validate` agree.
fn run_base(
    root: Option<&serde_yaml::Value>,
    manifest_dir: &Path,
) -> Result<PathBuf, ProcessManagerError> {
    use serde_yaml::Value;
    let invalid =
        |value: String, reason: String| ProcessManagerError::ManifestFieldInvalid {
            path: "root".to_string(),
            value,
            reason,
        };
    let raw = match root {
        None | Some(Value::Null) => return Ok(manifest_dir.to_path_buf()),
        Some(Value::String(raw)) => raw,
        Some(other) => {
            let shown = serde_yaml::to_string(other).unwrap_or_default();
            return Err(invalid(
                shown.trim().to_string(),
                "expected a folder path".to_string(),
            ));
        }
    };
    let joined = manifest_dir.join(raw);
    let resolved = joined.canonicalize().map_err(|err| {
        let reason = if err.kind() == std::io::ErrorKind::NotFound {
            format!("{} does not exist", joined.display())
        } else {
            format!("cannot resolve {}: {err}", joined.display())
        };
        invalid(raw.clone(), reason)
    })?;
    if !resolved.is_dir() {
        return Err(invalid(
            raw.clone(),
            format!("{} is not a directory", resolved.display()),
        ));
    }
    Ok(resolved)
}

/// Expands each project and service in its own scope on the YAML tree, so
/// values cannot introduce YAML syntax or influence sibling services.
///
/// Returns the run base too. `root` is taken out before expansion and put back
/// as written: env files resolve from the run base, so `root` cannot depend on
/// them.
fn expand_manifest_env(
    content: &str,
    manifest_dir: &Path,
) -> Result<(String, HashMap<ServiceKey, CommandTemplates>, PathBuf), ProcessManagerError>
{
    use serde_yaml::Value;
    let Value::Mapping(mut root) =
        serde_yaml::from_str(content).map_err(ProcessManagerError::ConfigParseError)?
    else {
        return Err(env_config_error("manifest must be a mapping"));
    };
    let root_key = Value::String("root".to_string());
    let run_root = root.remove(&root_key);
    let base = run_base(run_root.as_ref(), manifest_dir)?;
    let mut loader = EnvLoader {
        base: &base,
        ambient: env::vars_os()
            .filter_map(|(key, value)| {
                Some((key.into_string().ok()?, value.into_string().ok()?))
            })
            .collect(),
        templates: HashMap::new(),
    };
    let root_env = block_env(&root)?;
    let projects_key = Value::String("projects".to_string());
    let projects = root.remove(&projects_key).filter(|value| !value.is_null());
    let scope = projects.as_ref().map(|_| LOOSE_PROJECT_SCOPE.to_string());
    let mut expanded = loader.block(root, root_env.clone(), scope)?;
    if let Some(projects) = projects {
        let Value::Mapping(projects) = projects else {
            return Err(env_config_error("projects must be a mapping"));
        };
        let mut entries = serde_yaml::Mapping::new();
        for (id, entry) in projects {
            let Value::Mapping(entry) = entry else {
                return Err(env_config_error("project must be a mapping"));
            };
            let config = block_env(&entry)?.or_else(|| root_env.clone());
            let values = loader.values(config.as_ref())?;
            let id = id
                .as_str()
                .ok_or_else(|| env_config_error("project id must be a string"))?;
            let id = expand_env_vars(id, &values)?;
            let entry = loader.block(entry, config, Some(id.clone()))?;
            if entries
                .insert(Value::String(id), Value::Mapping(entry))
                .is_some()
            {
                return Err(env_config_error(
                    "duplicate project after environment expansion",
                ));
            }
        }
        expanded.insert(projects_key, Value::Mapping(entries));
    }
    if let Some(run_root) = run_root {
        expanded.insert(root_key, run_root);
    }
    let content = serde_yaml::to_string(&Value::Mapping(expanded))
        .map_err(ProcessManagerError::ConfigParseError)?;
    let templates = loader.templates;
    Ok((content, templates, base))
}

/// Returns the `(name, value)` of every variable `template` references, read
/// from the environment the loader just expanded it against.
fn referenced_env_values(
    template: &str,
    values: &HashMap<String, String>,
) -> Vec<(String, String)> {
    let re = Regex::new(r"\$\{?([A-Za-z_][A-Za-z0-9_]*)\}?").unwrap();
    let mut pairs: Vec<(String, String)> = re
        .captures_iter(template)
        .filter_map(|caps| {
            let name = caps[1].to_string();
            values.get(&name).cloned().map(|value| (name, value))
        })
        .collect();
    pairs.sort();
    pairs.dedup();
    pairs
}

/// Stamps each service with its command-bearing fields as written.
fn attach_raw_commands(
    config: &mut Config,
    templates: &HashMap<ServiceKey, CommandTemplates>,
) {
    for (name, service) in config.services.iter_mut() {
        let key = (service.project_scope.clone(), name.clone());
        if let Some(template) = templates.get(&key) {
            service.templates = template.fields.clone();
            service.expansions = template.expansions.clone();
        }
        let fields = &service.templates;
        if let Some(hooks) = service.hooks.as_mut() {
            if let Some(action) = hooks.onstart.as_mut() {
                action.command_template = fields.get(&CommandField::OnStart).cloned();
            }
            if let Some(action) = hooks.onerr.as_mut() {
                action.command_template = fields.get(&CommandField::OnErr).cloned();
            }
        }
        let Some(deployment) = service.deployment.as_mut() else {
            continue;
        };
        if let Some(check) = deployment.health_check.as_mut() {
            check.attach_templates(
                fields.get(&CommandField::HealthUrl),
                fields.get(&CommandField::HealthCommand),
            );
        }
        let Some(blue_green) = deployment.blue_green.as_mut() else {
            continue;
        };
        if let Some(check) = blue_green.candidate_health_check.as_mut() {
            check.attach_templates(
                fields.get(&CommandField::CandidateUrl),
                fields.get(&CommandField::CandidateCommand),
            );
        }
        if let Some(check) = blue_green.switch_verify.as_mut() {
            check.attach_templates(
                fields.get(&CommandField::VerifyUrl),
                fields.get(&CommandField::VerifyCommand),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{fs::File, io::Write};

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn state_key_is_unique_per_service_and_has_no_shared_loose_segment() {
        assert_eq!(state_key(Version::V2, "foo", "bar"), "v2:foo:bar");
        // The legacy loose id is no longer special: a project carrying it keys
        // under it like any other, so derived loose ids never share a key.
        assert_eq!(
            state_key(Version::V2, crate::state_store::LOOSE_PROJECT_ID, "bar"),
            "v2:__loose__:bar"
        );
        // Same-command services in the same project get distinct keys by name.
        assert_ne!(
            state_key(Version::V2, "foo", "api"),
            state_key(Version::V2, "foo", "worker")
        );
    }

    #[test]
    fn an_unfinalized_empty_id_keys_under_none_and_cannot_alias_a_project() {
        // `into_configs` builds every project with an empty id before
        // finalization, so this is reachable without a bug; it must not collide
        // with any validated project id.
        assert_eq!(state_key(Version::V2, "", "bar"), "v2:none:bar");
        // Nothing may call itself `none`, or it would key into that segment and
        // read an unfinalized config's rows back as its own.
        assert!(validate_project_id(UNFINALIZED_PROJECT_SEGMENT).is_err());
        assert_ne!(
            state_key(Version::V2, "", "bar"),
            state_key(Version::V2, "none-a1b2c3d4e5f60718", "bar")
        );
    }

    #[test]
    fn projects_map_fans_out_into_one_config_per_entry() {
        let configs = parse_config_projects(
            r#"
version: "2"
projects:
  foo:
    name: "Foo"
    services:
      bar: { command: "sleep 1" }
  boo:
    services:
      shine: { command: "sleep 1" }
services:
  loose: { command: "sleep 1" }
"#,
        )
        .expect("multi-project manifest parses");

        assert_eq!(configs.len(), 3);
        let foo = configs.iter().find(|c| c.project.id == "foo").unwrap();
        assert_eq!(foo.project.name, "Foo");
        assert!(foo.services.contains_key("bar"));
        let boo = configs.iter().find(|c| c.project.id == "boo").unwrap();
        assert_eq!(boo.project.name, "boo");
        assert!(boo.services.contains_key("shine"));
        // The loose bundle has an empty (default) project id and holds `loose`.
        let loose = configs.iter().find(|c| c.project.id.is_empty()).unwrap();
        assert!(loose.services.contains_key("loose"));
    }

    #[test]
    fn legacy_single_project_still_parses_as_one_config() {
        let configs = parse_config_projects(
            r#"
version: "2"
project: { id: legacy }
services:
  worker: { command: "sleep 1" }
"#,
        )
        .expect("legacy manifest parses");
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].project.id, "legacy");
        assert!(configs[0].services.contains_key("worker"));
    }

    #[test]
    fn migrate_converts_legacy_project_to_projects() {
        let converted = migrate_manifest(
            r#"
version: "2"
project:
  id: shop
  name: "Shop"
services:
  api: { command: "sleep 1" }
"#,
        )
        .expect("migration succeeds");

        // The converted text parses into exactly the shop project with api.
        let configs = parse_config_projects(&converted).expect("converted parses");
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].project.id, "shop");
        assert_eq!(configs[0].project.name, "Shop");
        assert!(configs[0].services.contains_key("api"));
        assert!(converted.contains("projects:"));
        assert!(!converted.contains("\nproject:"));
    }

    #[test]
    fn migrate_leaves_projects_manifest_unchanged() {
        let src = "version: \"1\"\nprojects:\n  foo:\n    services:\n      s: { command: \"x\" }\n";
        assert_eq!(migrate_manifest(src).unwrap(), src);
    }

    #[test]
    fn project_and_projects_together_is_rejected() {
        let err = parse_config_projects(
            r#"
version: "2"
project: { id: a }
projects:
  b:
    services:
      s: { command: "sleep 1" }
"#,
        )
        .expect_err("both keys must be rejected");
        assert!(err.to_string().contains("project"));
    }

    #[test]
    fn expand_env_vars_errors_on_missing_variable() {
        let _guard = crate::test_utils::env_lock();
        unsafe {
            env::remove_var("SYSTEMG_DEFINITELY_UNSET_VAR");
        }
        let err =
            expand_env_vars("value: ${SYSTEMG_DEFINITELY_UNSET_VAR}", &HashMap::new())
                .expect_err("missing variable should error");
        assert!(
            matches!(err, ProcessManagerError::MissingEnvVar(name) if name == "SYSTEMG_DEFINITELY_UNSET_VAR")
        );
    }

    #[test]
    fn parse_manifest_accepts_string_version() {
        let config = parse_config_manifest(
            r#"
version: "2"
services:
  api:
    command: "echo ok"
"#,
        )
        .expect("parse manifest");

        assert_eq!(config.version, Version::V2);
        assert_eq!(config.services["api"].command, "echo ok");
    }

    #[test]
    fn parse_manifest_accepts_integer_version() {
        let config = parse_config_manifest(
            r#"
version: 2
services:
  api:
    command: "echo ok"
"#,
        )
        .expect("parse manifest");

        assert_eq!(config.version, Version::V2);
        assert_eq!(config.services["api"].command, "echo ok");
    }

    #[test]
    fn load_config_accepts_project_object() {
        let dir = tempdir().expect("tempdir");
        let yaml_path = dir.path().join("systemg.yaml");
        fs::write(
            &yaml_path,
            r#"
version: "2"
project:
  id: arbitration
  name: Arbitration
services:
  api:
    command: "echo ok"
"#,
        )
        .expect("write config");

        let config = load_config(Some(yaml_path.to_str().unwrap())).unwrap();

        assert_eq!(config.project.id, "arbitration");
        assert_eq!(config.project.name, "Arbitration");
    }

    #[test]
    fn display_command_keeps_env_values_out() {
        let _guard = crate::test_utils::env_lock();
        unsafe {
            env::set_var("SYSTEMG_TEST_PROXY_PASS", "hunter2");
        }
        let dir = tempdir().expect("tempdir");
        let yaml_path = dir.path().join("systemg.yaml");
        fs::write(
            &yaml_path,
            r#"
version: "2"
projects:
  scrape:
    services:
      shell:
        command: "run --proxy http://me:${SYSTEMG_TEST_PROXY_PASS}@gate:7000"
      argv:
        exec: ["run", "--token", "${SYSTEMG_TEST_PROXY_PASS}"]
      literal:
        command: "run --proxy http://me:plain@gate:7000"
      deploy:
        command: "run"
        skip: "check ${SYSTEMG_TEST_PROXY_PASS}"
        deployment:
          pre_start: "migrate --password ${SYSTEMG_TEST_PROXY_PASS}"
          health_check:
            url: "http://me:${SYSTEMG_TEST_PROXY_PASS}@localhost:8080/health?key=${SYSTEMG_TEST_PROXY_PASS}"
        hooks:
          onstart:
            command: "notify ${SYSTEMG_TEST_PROXY_PASS}"
"#,
        )
        .expect("write config");

        for config in [
            load_config(Some(yaml_path.to_str().unwrap())).unwrap(),
            load_projects_from_file(fs::File::open(&yaml_path).unwrap(), &yaml_path)
                .unwrap()
                .remove(0),
        ] {
            let shell = &config.services["shell"];
            assert!(shell.command.contains("hunter2"));
            assert_eq!(shell.display_command(), "run --proxy http://***@gate:7000");
            let argv = config.services["argv"].display_command();
            assert_eq!(argv, "run --token '${SYSTEMG_TEST_PROXY_PASS}'");
            assert_eq!(
                config.services["literal"].display_command(),
                "run --proxy http://***@gate:7000"
            );

            let deploy = &config.services["deploy"];
            let pre_start = deploy
                .deployment
                .as_ref()
                .and_then(|d| d.pre_start.as_deref())
                .unwrap();
            assert_eq!(
                deploy.shown(CommandField::PreStart, pre_start),
                "migrate --password ${SYSTEMG_TEST_PROXY_PASS}"
            );
            assert_eq!(
                deploy.shown(CommandField::Skip, "fallback"),
                "check ${SYSTEMG_TEST_PROXY_PASS}"
            );
            let health = deploy
                .deployment
                .as_ref()
                .and_then(|d| d.health_check.as_ref())
                .unwrap();
            assert!(health.url.as_deref().unwrap().contains("hunter2"));
            assert_eq!(
                health.shown_target(),
                "http://***@localhost:8080/health?key=${SYSTEMG_TEST_PROXY_PASS}"
            );
            let onstart = deploy
                .hooks
                .as_ref()
                .and_then(|h| h.onstart.as_ref())
                .unwrap();
            assert_eq!(onstart.shown(), "notify ${SYSTEMG_TEST_PROXY_PASS}");
        }
        unsafe {
            env::remove_var("SYSTEMG_TEST_PROXY_PASS");
        }
    }

    #[test]
    fn shown_runtime_restores_longest_value_first() {
        let service = ServiceConfig {
            expansions: Expansions(vec![
                ("EMPTY".into(), String::new()),
                ("PORT".into(), "123".into()),
                ("TOKEN".into(), "abc123".into()),
                ("ALIAS".into(), "abc123".into()),
                ("PASS".into(), "hunter2".into()),
            ]),
            ..ServiceConfig::default()
        };
        assert_eq!(
            service.shown_runtime(
                "run --port 123 --token abc123 --proxy http://u:hunter2@gate --key hunter2"
            ),
            "run --port ${PORT} --token ${ALIAS} --proxy http://***@gate --key ${PASS}"
        );
        assert_eq!(
            ServiceConfig::default().shown_runtime("run http://u:p@h"),
            "run http://***@h"
        );
    }

    #[test]
    fn display_command_follows_expanded_project_and_service_names() {
        let _guard = crate::test_utils::env_lock();
        unsafe {
            env::set_var("SYSTEMG_TEST_PROJ", "zzzz");
            env::set_var("SYSTEMG_TEST_SVC", "worker");
            env::set_var("SYSTEMG_TEST_TOKEN", "hunter2");
        }
        let dir = tempdir().expect("tempdir");
        let yaml_path = dir.path().join("systemg.yaml");
        fs::write(
            &yaml_path,
            r#"
version: "2"
projects:
  zzz:
    services:
      worker:
        command: "run zzz"
  ${SYSTEMG_TEST_PROJ}:
    services:
      ${SYSTEMG_TEST_SVC}:
        command: "run --token ${SYSTEMG_TEST_TOKEN}"
"#,
        )
        .expect("write config");

        let configs =
            load_projects_from_file(fs::File::open(&yaml_path).unwrap(), &yaml_path)
                .unwrap();
        let shown: HashMap<_, _> = configs
            .iter()
            .map(|config| {
                (
                    config.project.id.clone(),
                    config.services["worker"].display_command(),
                )
            })
            .collect();
        assert_eq!(shown["zzz"], "run zzz");
        assert_eq!(shown["zzzz"], "run --token ${SYSTEMG_TEST_TOKEN}");
        unsafe {
            env::remove_var("SYSTEMG_TEST_PROJ");
            env::remove_var("SYSTEMG_TEST_SVC");
            env::remove_var("SYSTEMG_TEST_TOKEN");
        }
    }

    #[test]
    fn load_config_accepts_project_shorthand() {
        let dir = tempdir().expect("tempdir");
        let yaml_path = dir.path().join("systemg.yaml");
        fs::write(
            &yaml_path,
            r#"
version: "2"
project: arbitration
services:
  api:
    command: "echo ok"
"#,
        )
        .expect("write config");

        let config = load_config(Some(yaml_path.to_str().unwrap())).unwrap();

        assert_eq!(config.project.id, "arbitration");
        assert_eq!(config.project.name, "arbitration");
    }

    #[test]
    fn load_config_derives_a_missing_project_id_from_the_manifest_path() {
        let dir = tempdir().expect("tempdir");
        let yaml_path = dir.path().join("systemg.yaml");
        fs::write(
            &yaml_path,
            r#"
version: "2"
services:
  api:
    command: "echo ok"
"#,
        )
        .expect("write config");

        let config = load_config(Some(yaml_path.to_str().unwrap())).unwrap();

        assert!(
            config.project.id.starts_with("systemg-"),
            "got '{}'",
            config.project.id
        );
        assert!(config.project.loose);
        validate_project_id(&config.project.id).expect("derived id must be valid");
    }

    #[test]
    fn loose_ids_keep_the_hash_that_distinguishes_sibling_units() {
        // The three gamecast-tunnel units differ only by the writer's
        // command+cwd hash. Dropping it collapses them onto one id, which is
        // the single-slot collision that killed the running service.
        let ids: Vec<String> = [
            "/units/gamecast-tunnel-3a2a1f8c6425.yaml",
            "/units/gamecast-tunnel-5a9ce32857ea.yaml",
            "/units/gamecast-tunnel-6df683933138.yaml",
        ]
        .iter()
        .map(|path| loose_project_id(Path::new(path)))
        .collect();

        for (id, hash) in ids
            .iter()
            .zip(["3a2a1f8c6425", "5a9ce32857ea", "6df683933138"])
        {
            assert!(
                id.starts_with(&format!("gamecast-tunnel-{hash}-")),
                "got '{id}'"
            );
        }
        let unique: BTreeSet<&String> = ids.iter().collect();
        assert_eq!(unique.len(), 3, "sibling units must not share an id");
    }

    #[test]
    fn loose_ids_are_stable_across_calls() {
        let path = Path::new("/units/ngrok-tunnel-8d7ba8fac7f4.yaml");
        assert_eq!(loose_project_id(path), loose_project_id(path));
    }

    #[test]
    fn a_derived_loose_id_is_a_valid_project_id() {
        for path in [
            "/units/gamecast-tunnel-3a2a1f8c6425.yaml",
            "/tmp/weird name!/svc.yaml",
            "/units/.hidden.yaml",
        ] {
            let id = loose_project_id(Path::new(path));
            validate_project_id(&id).unwrap_or_else(|err| {
                panic!("'{path}' derived invalid id '{id}': {err}")
            });
            assert!(!id.is_empty());
        }
    }

    #[test]
    fn an_unusable_stem_falls_back_to_a_path_discriminated_id() {
        let id = loose_project_id(Path::new("/units/---.yaml"));
        assert!(id.starts_with("loose-"), "got '{id}'");
        validate_project_id(&id).expect("fallback id must be valid");
    }

    #[test]
    fn same_filename_in_two_directories_derives_two_ids() {
        // Derivation sees one path at a time, so the discriminator is always
        // appended; otherwise both of these become `svc` and evict each other.
        assert_ne!(
            loose_project_id(Path::new("/a/svc.yaml")),
            loose_project_id(Path::new("/b/svc.yaml"))
        );
    }

    #[test]
    fn a_stem_colliding_with_the_legacy_loose_id_is_discriminated() {
        let id = loose_project_id(Path::new("/units/__loose__.yaml"));
        assert_ne!(id, crate::state_store::LOOSE_PROJECT_ID);
        validate_project_id(&id).expect("derived id must be valid");
    }

    #[test]
    fn distinct_paths_get_distinct_discriminators() {
        assert_ne!(
            path_discriminator(Path::new("/a/unit.yaml")),
            path_discriminator(Path::new("/b/unit.yaml"))
        );
    }

    #[test]
    fn a_named_project_is_not_marked_loose() {
        let dir = tempdir().expect("tempdir");
        let yaml_path = dir.path().join("systemg.yaml");
        fs::write(
            &yaml_path,
            r#"
version: "2"
project: arbitration
services:
  api:
    command: "echo ok"
"#,
        )
        .expect("write config");

        let config = load_config(Some(yaml_path.to_str().unwrap())).unwrap();

        assert_eq!(config.project.id, "arbitration");
        assert!(!config.project.loose);
    }

    #[test]
    fn a_loose_service_keys_state_under_its_derived_id() {
        assert_eq!(
            state_key(
                Version::V2,
                "gamecast-tunnel-3a2a1f8c6425",
                "gamecast-tunnel"
            ),
            "v2:gamecast-tunnel-3a2a1f8c6425:gamecast-tunnel"
        );
    }

    #[test]
    fn parse_manifest_rejects_missing_version() {
        let err = parse_config_manifest(
            r#"
services:
  api:
    command: "echo ok"
"#,
        )
        .expect_err("missing version should fail");

        assert!(err.to_string().contains("missing field `version`"));
    }

    #[test]
    fn parse_manifest_rejects_unsupported_version() {
        let err = parse_config_manifest(
            r#"
version: "9"
services:
  api:
    command: "echo ok"
"#,
        )
        .expect_err("unsupported version should fail");

        assert!(
            err.to_string()
                .contains("unsupported manifest version '9'; supported versions: 2, 3"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn parse_manifest_accepts_v3_and_marks_fail_closed() {
        let config = parse_config_manifest(
            r#"
version: "3"
services:
  api:
    command: "echo ok"
"#,
        )
        .expect("v3 manifest parses");
        assert_eq!(config.version, Version::V3);
        assert!(config.version.is_fail_closed());
    }

    #[test]
    fn parse_manifest_rejects_v1_with_bump_hint() {
        let err = parse_config_manifest(
            r#"
version: "1"
services:
  api:
    command: "echo ok"
"#,
        )
        .expect_err("v1 should be rejected");

        assert!(
            err.to_string().contains("no longer supported")
                && err.to_string().contains("\"2\""),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn migrates_v1_manifest_to_current_config() {
        let mut services = HashMap::new();
        services.insert("api".into(), minimal_service(None));

        let current = Config::try_from(ConfigV1 {
            version: Version::V2,
            project: Some(ProjectConfigInput::Fields {
                id: "systemg".into(),
                name: Some("Systemg".into()),
            }),
            projects: None,
            services,
            project_dir: Some("/tmp/systemg".into()),
            _root: None,
            env: Some(EnvConfig {
                file: Some(".env".into()),
                vars: Some(HashMap::from([("RUST_LOG".into(), "debug".into())])),
                clear_session_vars: None,
                strip: None,
                inherit_env: None,
            }),
            metrics: MetricsConfig {
                retention_minutes: 30,
                ..MetricsConfig::default()
            },
            logs: LogsConfig {
                sink: Some(LogSink::None),
                ..LogsConfig::default()
            },
            status: StatusConfig {
                snapshot_mode: StatusSnapshotMode::Detailed,
                snapshot_interval_secs: 15,
            },
        })
        .expect("migrate v1 config");

        assert_eq!(current.version, CURRENT_MANIFEST_VERSION);
        assert_eq!(current.project.id, "systemg");
        assert_eq!(current.project.name, "Systemg");
        assert_eq!(current.project_dir.as_deref(), Some("/tmp/systemg"));
        assert_eq!(current.services["api"].command, "echo ok");
        assert_eq!(current.metrics.retention_minutes, 30);
        assert_eq!(current.logs.sink, Some(LogSink::None));
        assert_eq!(current.status.snapshot_mode, StatusSnapshotMode::Detailed);
    }

    #[test]
    fn test_load_env_file() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join(".env");
        let mut file = File::create(&file_path).unwrap();
        writeln!(file, "TEST_KEY=TEST_VALUE").unwrap();
        writeln!(file, "ANOTHER_KEY=ANOTHER_VALUE").unwrap();

        let values = load_env_file(&file_path).unwrap();

        assert_eq!(values["TEST_KEY"], "TEST_VALUE");
        assert_eq!(values["ANOTHER_KEY"], "ANOTHER_VALUE");
    }

    #[test]
    fn test_load_config_with_absolute_env_path() {
        let dir = tempdir().unwrap();
        let env_path = dir.path().join("absolute.env");
        let mut env_file = File::create(&env_path).unwrap();
        writeln!(env_file, "MY_TEST_VAR=HelloWorld").unwrap();

        let yaml_path = dir.path().join("config.yaml");
        let mut yaml_file = File::create(&yaml_path).unwrap();
        writeln!(
            yaml_file,
            r#"
        version: "2"
        services:
          service1:
            command: "echo ${{MY_TEST_VAR}}"
            env:
              file: "{}"
              vars:
                TEST: "test"
        "#,
            env_path.to_str().unwrap()
        )
        .unwrap();

        let config = load_config(Some(yaml_path.to_str().unwrap())).unwrap();
        let base_path = Path::new(config.project_dir.as_ref().unwrap());
        let service = &config.services["service1"];

        let resolved = service.env.as_ref().unwrap().path(base_path).unwrap();
        assert_eq!(resolved, env_path);
        assert!(resolved.is_absolute());
    }

    #[test]
    fn test_load_config_with_relative_env_path() {
        let dir = tempdir().unwrap();
        let env_path = dir.path().join("relative.env");
        let mut env_file = File::create(&env_path).unwrap();
        writeln!(env_file, "REL_VAR=42").unwrap();

        let yaml_path = dir.path().join("systemg.yaml");
        let mut yaml_file = File::create(&yaml_path).unwrap();
        writeln!(
            yaml_file,
            r#"
version: "2"
services:
  rel_service:
    command: "echo ${{REL_VAR}}"
    env:
      file: "relative.env"
      vars:
        DB: "local"
"#
        )
        .unwrap();

        let config = load_config(Some(yaml_path.to_str().unwrap())).unwrap();
        let service = &config.services["rel_service"];
        let base_path = Path::new(config.project_dir.as_ref().unwrap());
        assert_eq!(
            service.env.as_ref().unwrap().path(base_path).unwrap(),
            env_path
        );
    }

    fn minimal_service(depends_on: Option<Vec<&str>>) -> ServiceConfig {
        ServiceConfig {
            command: "echo ok".into(),
            exec: None,
            working_dir: None,
            env: None,
            user: None,
            group: None,
            supplementary_groups: None,
            limits: None,
            capabilities: None,
            isolation: None,
            restart_policy: None,
            backoff: None,
            max_restarts: None,
            depends_on: depends_on
                .map(|deps| deps.into_iter().map(DependsOn::from).collect()),
            deployment: None,
            hooks: None,
            cron: None,
            skip: None,
            spawn: None,
            logs: None,
            project_scope: None,
            templates: HashMap::new(),
            expansions: Default::default(),
        }
    }

    #[test]
    /// Verifies dependency ordering remains stable across a simple chain.
    fn service_start_order_resolves_dependencies() {
        let mut services = HashMap::new();
        services.insert("a".into(), minimal_service(None));
        services.insert("b".into(), minimal_service(Some(vec!["a"])));
        services.insert("c".into(), minimal_service(Some(vec!["b"])));

        let config = Config {
            version: Version::V2,
            project: ProjectConfig::default(),
            services,
            project_dir: None,
            env: None,
            metrics: MetricsConfig::default(),
            logs: crate::config::LogsConfig::default(),
            status: crate::config::StatusConfig::default(),
        };

        let order = config.service_start_order().unwrap();
        assert_eq!(order, vec!["a", "b", "c"]);
    }

    #[test]
    /// Verifies a clean exit can satisfy `completed` regardless of restart policy.
    fn completed_dependency_accepts_always_policy() {
        let mut build = minimal_service(None);
        build.restart_policy = Some(RESTART_ALWAYS.to_string());
        let mut app = minimal_service(None);
        app.depends_on = Some(vec![DependsOn::Detailed {
            service: "build".to_string(),
            condition: DependsOnCondition::Completed,
        }]);

        let config = Config {
            version: Version::V2,
            project: ProjectConfig::default(),
            services: HashMap::from([
                ("build".to_string(), build),
                ("app".to_string(), app),
            ]),
            project_dir: None,
            env: None,
            metrics: MetricsConfig::default(),
            logs: LogsConfig::default(),
            status: StatusConfig::default(),
        };

        assert_eq!(config.service_start_order().unwrap(), vec!["build", "app"]);
    }

    #[test]
    fn service_start_order_unknown_dependency_error() {
        let mut services = HashMap::new();
        services.insert("a".into(), minimal_service(Some(vec!["missing"])));

        let config = Config {
            version: Version::V2,
            project: ProjectConfig::default(),
            services,
            project_dir: None,
            env: None,
            metrics: MetricsConfig::default(),
            logs: crate::config::LogsConfig::default(),
            status: crate::config::StatusConfig::default(),
        };

        match config.service_start_order() {
            Err(ProcessManagerError::UnknownDependency {
                service,
                dependency,
            }) => {
                assert_eq!(service, "a");
                assert_eq!(dependency, "missing");
            }
            other => panic!("expected unknown dependency error, got {other:?}"),
        }
    }

    #[test]
    fn service_start_order_cycle_error() {
        let mut services = HashMap::new();
        services.insert("a".into(), minimal_service(Some(vec!["b"])));
        services.insert("b".into(), minimal_service(Some(vec!["a"])));

        let config = Config {
            version: Version::V2,
            project: ProjectConfig::default(),
            services,
            project_dir: None,
            env: None,
            metrics: MetricsConfig::default(),
            logs: crate::config::LogsConfig::default(),
            status: crate::config::StatusConfig::default(),
        };

        match config.service_start_order() {
            Err(ProcessManagerError::DependencyCycle { cycle }) => {
                assert!(cycle.contains("a"));
                assert!(cycle.contains("b"));
            }
            other => panic!("expected dependency cycle error, got {other:?}"),
        }
    }

    #[test]
    fn logs_config_defaults_to_file_with_rotation() {
        let config: Config = serde_yaml::from_str(
            r#"
version: "2"
services:
  api:
    command: "echo ok"
"#,
        )
        .unwrap();

        let service = &config.services["api"];
        let logs = service.effective_logs(&config.logs);
        assert_eq!(logs.sink, LogSink::File);
        assert_eq!(logs.max_bytes, LOGS_DEFAULT_MAX_BYTES);
        assert_eq!(logs.max_files, LOGS_DEFAULT_MAX_FILES);
    }

    #[test]
    fn service_logs_override_global_logs_config() {
        let config: Config = serde_yaml::from_str(
            r#"
version: "2"
logs:
  sink: file
  max_bytes: 2048
  max_files: 4
services:
  api:
    command: "echo ok"
    logs:
      sink: none
      max_files: 0
"#,
        )
        .unwrap();

        let service = &config.services["api"];
        let logs = service.effective_logs(&config.logs);
        assert_eq!(logs.sink, LogSink::None);
        assert_eq!(logs.max_bytes, 2048);
        assert_eq!(logs.max_files, 0);
    }

    #[test]
    fn logs_config_rejects_unknown_sink() {
        let err = serde_yaml::from_str::<Config>(
            r#"
version: "2"
logs:
  sink: journald
services:
  api:
    command: "echo ok"
"#,
        )
        .unwrap_err();

        assert!(err.to_string().contains("journald"));
    }

    #[test]
    fn status_config_defaults_to_summary_snapshots() {
        let config: Config = serde_yaml::from_str(
            r#"
version: "2"
services:
  api:
    command: "echo ok"
"#,
        )
        .unwrap();

        assert_eq!(config.status.snapshot_mode, StatusSnapshotMode::Summary);
        assert_eq!(config.status.snapshot_interval_secs, 5);
        assert_eq!(config.status.snapshot_interval(), Duration::from_secs(5));
    }

    #[test]
    fn status_config_parses_detailed_mode_and_clamps_interval() {
        let config: Config = serde_yaml::from_str(
            r#"
version: "2"
status:
  snapshot_mode: detailed
  snapshot_interval_secs: 0
services:
  api:
    command: "echo ok"
"#,
        )
        .unwrap();

        assert_eq!(config.status.snapshot_mode, StatusSnapshotMode::Detailed);
        assert_eq!(config.status.snapshot_interval(), Duration::from_secs(1));
    }

    #[test]
    fn status_config_rejects_unknown_snapshot_mode() {
        let err = serde_yaml::from_str::<Config>(
            r#"
version: "2"
status:
  snapshot_mode: deep
services:
  api:
    command: "echo ok"
"#,
        )
        .unwrap_err();

        assert!(err.to_string().contains("deep"));
    }

    #[test]
    fn test_env_merge_both_none() {
        let result = EnvConfig::merge(None, None);
        assert!(result.is_none());
    }

    #[test]
    fn test_env_merge_root_only() {
        let root = EnvConfig {
            file: Some("root.env".into()),
            vars: Some(HashMap::from([("ROOT_VAR".into(), "root_value".into())])),
            clear_session_vars: None,
            strip: None,
            inherit_env: None,
        };

        let result = EnvConfig::merge(Some(&root), None).unwrap();
        assert_eq!(result.file, Some("root.env".into()));
        assert_eq!(
            result.vars.as_ref().unwrap().get("ROOT_VAR"),
            Some(&"root_value".to_string())
        );
    }

    #[test]
    fn test_env_merge_service_only() {
        let service = EnvConfig {
            file: Some("service.env".into()),
            vars: Some(HashMap::from([(
                "SERVICE_VAR".into(),
                "service_value".into(),
            )])),
            clear_session_vars: None,
            strip: None,
            inherit_env: None,
        };

        let result = EnvConfig::merge(None, Some(&service)).unwrap();
        assert_eq!(result.file, Some("service.env".into()));
        assert_eq!(
            result.vars.as_ref().unwrap().get("SERVICE_VAR"),
            Some(&"service_value".to_string())
        );
    }

    #[test]
    fn test_env_merge_service_overrides_root() {
        let root = EnvConfig {
            file: Some("root.env".into()),
            vars: Some(HashMap::from([
                ("SHARED_VAR".into(), "root_value".into()),
                ("ROOT_ONLY".into(), "root_only_value".into()),
            ])),
            clear_session_vars: None,
            strip: None,
            inherit_env: None,
        };

        let service = EnvConfig {
            file: Some("service.env".into()),
            vars: Some(HashMap::from([
                ("SHARED_VAR".into(), "service_value".into()),
                ("SERVICE_ONLY".into(), "service_only_value".into()),
            ])),
            clear_session_vars: None,
            strip: None,
            inherit_env: None,
        };

        let result = EnvConfig::merge(Some(&root), Some(&service)).unwrap();
        assert_eq!(result.file, Some("service.env".into()));
        let vars = result.vars.unwrap();
        assert_eq!(vars.get("SHARED_VAR"), Some(&"service_value".to_string()));
        assert_eq!(vars.get("ROOT_ONLY"), Some(&"root_only_value".to_string()));
        assert_eq!(
            vars.get("SERVICE_ONLY"),
            Some(&"service_only_value".to_string())
        );
    }

    #[test]
    fn vars_to_strip_defaults_to_session_vars() {
        let env = EnvConfig {
            file: None,
            vars: None,
            clear_session_vars: None,
            strip: None,
            inherit_env: None,
        };
        let stripped = env.vars_to_strip();
        for var in crate::constants::SESSION_SCOPED_ENV_VARS {
            assert!(stripped.contains(&var.to_string()));
        }
    }

    #[test]
    fn vars_to_strip_preserves_explicit_vars() {
        let env = EnvConfig {
            file: None,
            vars: Some(HashMap::from([("SSH_TTY".into(), "/dev/pts/0".into())])),
            clear_session_vars: None,
            strip: None,
            inherit_env: None,
        };
        assert!(!env.vars_to_strip().contains(&"SSH_TTY".to_string()));
    }

    #[test]
    fn vars_to_strip_respects_clear_session_vars_false() {
        let env = EnvConfig {
            file: None,
            vars: None,
            clear_session_vars: Some(false),
            strip: Some(vec!["FOO".into()]),
            inherit_env: None,
        };
        let stripped = env.vars_to_strip();
        assert_eq!(stripped, vec!["FOO".to_string()]);
    }

    #[test]
    fn compute_hash_is_stable_across_independent_env_maps() {
        // Two independently-built HashMaps with the same entries iterate in
        // different orders; the canonical hash must not depend on that order.
        let build = || {
            let mut vars = HashMap::new();
            for (k, v) in [
                ("ALPHA", "1"),
                ("BRAVO", "2"),
                ("CHARLIE", "3"),
                ("DELTA", "4"),
                ("ECHO", "5"),
                ("FOXTROT", "6"),
                ("PATH", "/usr/bin"),
                ("RUST_LOG", "debug"),
            ] {
                vars.insert(k.to_string(), v.to_string());
            }
            ServiceConfig {
                command: "run".into(),
                env: Some(EnvConfig {
                    vars: Some(vars),
                    ..Default::default()
                }),
                ..Default::default()
            }
        };
        let first = build().compute_hash();
        for _ in 0..64 {
            assert_eq!(build().compute_hash(), first);
        }
    }

    #[test]
    fn compute_hash_still_changes_on_a_real_change() {
        let base = ServiceConfig {
            command: "run".into(),
            ..Default::default()
        };
        let changed = ServiceConfig {
            command: "run --v2".into(),
            ..Default::default()
        };
        assert_ne!(base.compute_hash(), changed.compute_hash());

        let mut env_added = base.clone();
        env_added.env = Some(EnvConfig {
            vars: Some(HashMap::from([("A".into(), "1".into())])),
            ..Default::default()
        });
        assert_ne!(base.compute_hash(), env_added.compute_hash());
    }

    #[test]
    fn inherit_env_parses_and_defaults_to_none() {
        let env: EnvConfig = serde_yaml::from_str("inherit_env: true\n").unwrap();
        assert_eq!(env.inherit_env, Some(true));

        let default: EnvConfig = serde_yaml::from_str("FOO: bar\n").unwrap();
        assert_eq!(default.inherit_env, None);
    }

    #[test]
    fn merge_prefers_service_inherit_env_then_root() {
        let root = EnvConfig {
            inherit_env: Some(true),
            ..Default::default()
        };
        let service = EnvConfig {
            inherit_env: Some(false),
            ..Default::default()
        };
        let merged = EnvConfig::merge(Some(&root), Some(&service)).unwrap();
        assert_eq!(merged.inherit_env, Some(false));

        let service_unset = EnvConfig::default();
        let merged = EnvConfig::merge(Some(&root), Some(&service_unset)).unwrap();
        assert_eq!(merged.inherit_env, Some(true));
    }

    #[test]
    fn test_env_merge_service_file_only_overrides_root() {
        let root = EnvConfig {
            file: Some("root.env".into()),
            vars: Some(HashMap::from([("ROOT_VAR".into(), "root_value".into())])),
            clear_session_vars: None,
            strip: None,
            inherit_env: None,
        };

        let service = EnvConfig {
            file: Some("service.env".into()),
            vars: None,
            clear_session_vars: None,
            strip: None,
            inherit_env: None,
        };

        let result = EnvConfig::merge(Some(&root), Some(&service)).unwrap();
        assert_eq!(result.file, Some("service.env".into()));
        let vars = result.vars.unwrap();
        assert_eq!(vars.get("ROOT_VAR"), Some(&"root_value".to_string()));
    }

    #[test]
    fn test_env_config_deserializes_direct_inline_vars() {
        let env: EnvConfig = serde_yaml::from_str(
            r#"
file: ".env"
RUST_LOG: "debug"
ESPER_ENGINE_SERVICE_URL: "http://127.0.0.1:4100"
"#,
        )
        .unwrap();

        assert_eq!(env.file.as_deref(), Some(".env"));
        let vars = env.vars.unwrap();
        assert_eq!(vars.get("RUST_LOG"), Some(&"debug".to_string()));
        assert_eq!(
            vars.get("ESPER_ENGINE_SERVICE_URL"),
            Some(&"http://127.0.0.1:4100".to_string())
        );
    }

    #[test]
    fn test_env_config_deserializes_nested_and_direct_vars() {
        let env: EnvConfig = serde_yaml::from_str(
            r#"
file: ".env"
vars:
  POSTGRES_URI: "postgres://localhost/db"
RUST_LOG: "debug"
"#,
        )
        .unwrap();

        assert_eq!(env.file.as_deref(), Some(".env"));
        let vars = env.vars.unwrap();
        assert_eq!(
            vars.get("POSTGRES_URI"),
            Some(&"postgres://localhost/db".to_string())
        );
        assert_eq!(vars.get("RUST_LOG"), Some(&"debug".to_string()));
    }

    #[test]
    fn test_load_config_with_root_env() {
        let dir = tempdir().unwrap();
        let root_env_path = dir.path().join("root.env");
        let mut root_env_file = File::create(&root_env_path).unwrap();
        writeln!(root_env_file, "ROOT_VAR=from_root_file").unwrap();

        let yaml_path = dir.path().join("systemg.yaml");
        let mut yaml_file = File::create(&yaml_path).unwrap();
        writeln!(
            yaml_file,
            r#"
version: "2"
env:
  file: "root.env"
  vars:
    GLOBAL_VAR: "global_value"
services:
  service1:
    command: "echo ${{ROOT_VAR}} ${{GLOBAL_VAR}}"
  service2:
    command: "echo ${{ROOT_VAR}} ${{GLOBAL_VAR}}"
"#
        )
        .unwrap();

        let config = load_config(Some(yaml_path.to_str().unwrap())).unwrap();
        for service_name in ["service1", "service2"] {
            let service = &config.services[service_name];
            let env = service.env.as_ref().unwrap();
            let vars = env.vars.as_ref().unwrap();
            assert_eq!(vars.get("GLOBAL_VAR"), Some(&"global_value".to_string()));
        }
    }

    #[test]
    fn test_load_config_with_direct_service_env_vars() {
        let dir = tempdir().unwrap();
        let yaml_path = dir.path().join("systemg.yaml");
        let mut yaml_file = File::create(&yaml_path).unwrap();
        writeln!(
            yaml_file,
            r#"
version: "2"
services:
  service1:
    command: "echo ok"
    env:
      RUST_LOG: "debug"
      API_URL: "http://127.0.0.1:4100"
"#
        )
        .unwrap();

        let config = load_config(Some(yaml_path.to_str().unwrap())).unwrap();
        let service = &config.services["service1"];
        let env = service.env.as_ref().unwrap();
        let vars = env.vars.as_ref().unwrap();
        assert_eq!(vars.get("RUST_LOG"), Some(&"debug".to_string()));
        assert_eq!(
            vars.get("API_URL"),
            Some(&"http://127.0.0.1:4100".to_string())
        );
    }

    #[test]
    fn test_load_config_merges_root_and_service_direct_env_vars() {
        let dir = tempdir().unwrap();
        let yaml_path = dir.path().join("systemg.yaml");
        let mut yaml_file = File::create(&yaml_path).unwrap();
        writeln!(
            yaml_file,
            r#"
version: "2"
env:
  REDIS_URI: "redis://127.0.0.1:6379"
services:
  service1:
    command: "echo ok"
    env:
      RUST_LOG: "debug"
"#
        )
        .unwrap();

        let config = load_config(Some(yaml_path.to_str().unwrap())).unwrap();
        let service = &config.services["service1"];
        let env = service.env.as_ref().unwrap();
        let vars = env.vars.as_ref().unwrap();
        assert_eq!(
            vars.get("REDIS_URI"),
            Some(&"redis://127.0.0.1:6379".to_string())
        );
        assert_eq!(vars.get("RUST_LOG"), Some(&"debug".to_string()));
    }

    #[test]
    fn test_load_config_service_env_overrides_root() {
        let dir = tempdir().unwrap();
        let root_env_path = dir.path().join("root.env");
        let mut root_env_file = File::create(&root_env_path).unwrap();
        writeln!(root_env_file, "ROOT_FILE_VAR=root").unwrap();

        let service_env_path = dir.path().join("service.env");
        let mut service_env_file = File::create(&service_env_path).unwrap();
        writeln!(service_env_file, "SERVICE_FILE_VAR=service").unwrap();

        let yaml_path = dir.path().join("systemg.yaml");
        let mut yaml_file = File::create(&yaml_path).unwrap();
        writeln!(
            yaml_file,
            r#"
version: "2"
env:
  file: "root.env"
  vars:
    SHARED: "root_value"
    ROOT_ONLY: "root"
services:
  service1:
    command: "echo test"
    env:
      file: "service.env"
      vars:
        SHARED: "service_value"
        SERVICE_ONLY: "service"
  service2:
    command: "echo test"
"#
        )
        .unwrap();

        let config = load_config(Some(yaml_path.to_str().unwrap())).unwrap();
        let service1 = &config.services["service1"];
        let env1 = service1.env.as_ref().unwrap();
        assert_eq!(env1.file, Some("service.env".into()));
        let vars1 = env1.vars.as_ref().unwrap();
        assert_eq!(vars1.get("SHARED"), Some(&"service_value".to_string()));
        assert_eq!(vars1.get("ROOT_ONLY"), Some(&"root".to_string()));
        assert_eq!(vars1.get("SERVICE_ONLY"), Some(&"service".to_string()));
        let service2 = &config.services["service2"];
        let env2 = service2.env.as_ref().unwrap();
        assert_eq!(env2.file, Some("root.env".into()));
        let vars2 = env2.vars.as_ref().unwrap();
        assert_eq!(vars2.get("SHARED"), Some(&"root_value".to_string()));
        assert_eq!(vars2.get("ROOT_ONLY"), Some(&"root".to_string()));
        assert!(vars2.get("SERVICE_ONLY").is_none());
    }

    #[test]
    fn load_config_parses_blue_green_deployment_block() {
        let dir = tempdir().expect("tempdir");
        let yaml_path = dir.path().join("systemg.yaml");
        let mut yaml_file = File::create(&yaml_path).expect("create yaml");
        writeln!(
            yaml_file,
            r#"
version: "2"
services:
  web:
    command: "python app.py"
    deployment:
      strategy: "rolling"
      blue_green:
        env_var: "PORT"
        slots: ["8000", "8001"]
        switch_command: "echo switch"
        candidate_health_check:
          url: "http://127.0.0.1:{{slot}}/health"
          interval: "1s"
        switch_verify:
          command: "test -f /tmp/api-ready"
        state_path: ".state/web-slot.xml"
"#
        )
        .expect("write yaml");

        let config = load_config(Some(yaml_path.to_str().expect("yaml path")))
            .expect("load config");
        let deployment = config
            .services
            .get("web")
            .expect("web service")
            .deployment
            .as_ref()
            .expect("deployment");
        let blue_green = deployment.blue_green.as_ref().expect("blue_green");

        assert_eq!(deployment.strategy.as_deref(), Some("rolling"));
        assert_eq!(blue_green.env_var.as_deref(), Some("PORT"));
        assert_eq!(blue_green.slots, vec!["8000", "8001"]);
        assert_eq!(
            blue_green
                .candidate_health_check
                .as_ref()
                .and_then(|check| check.url.as_deref()),
            Some("http://127.0.0.1:{slot}/health")
        );
        assert_eq!(
            blue_green
                .candidate_health_check
                .as_ref()
                .and_then(|check| check.interval.as_deref()),
            Some("1s")
        );
        assert_eq!(
            blue_green
                .switch_verify
                .as_ref()
                .and_then(|check| check.command.as_deref()),
            Some("test -f /tmp/api-ready")
        );
    }

    #[test]
    fn load_config_rejects_health_check_without_url_or_command() {
        let dir = tempdir().expect("tempdir");
        let yaml_path = dir.path().join("systemg.yaml");
        let mut yaml_file = File::create(&yaml_path).expect("create yaml");
        writeln!(
            yaml_file,
            r#"
version: "2"
services:
  web:
    command: "python app.py"
    deployment:
      strategy: "rolling"
      health_check:
        attempt_timeout: "30s"
"#
        )
        .expect("write yaml");

        let err = load_config(Some(yaml_path.to_str().expect("yaml path")))
            .expect_err("health check should fail validation");

        assert!(
            err.to_string()
                .contains("health check requires at least one of 'url' or 'command'"),
            "unexpected error: {err}"
        );
    }

    #[test]
    /// Verifies the early-v2 `timeout` spelling maps to the total readiness budget.
    fn load_config_accepts_health_timeout_alias() {
        let dir = tempdir().expect("tempdir");
        let yaml_path = dir.path().join("systemg.yaml");
        let mut yaml_file = File::create(&yaml_path).expect("create yaml");
        writeln!(
            yaml_file,
            r#"
version: "2"
services:
  web:
    command: "python app.py"
    deployment:
      health_check:
        url: "http://localhost:8000/health"
        timeout: "300s"
        retries: 10
"#
        )
        .expect("write yaml");

        let config = load_config(Some(yaml_path.to_str().expect("yaml path")))
            .expect("load config");
        let health = config.services["web"]
            .deployment
            .as_ref()
            .and_then(|deployment| deployment.health_check.as_ref())
            .expect("health check");

        assert_eq!(health.total_timeout.as_deref(), Some("300s"));
        assert_eq!(health.retries, Some(10));
    }

    #[test]
    /// Verifies misspelled health-check fields fail manifest loading.
    fn load_config_rejects_unknown_health_check_field() {
        let dir = tempdir().expect("tempdir");
        let yaml_path = dir.path().join("systemg.yaml");
        let mut yaml_file = File::create(&yaml_path).expect("create yaml");
        writeln!(
            yaml_file,
            r#"
version: "2"
services:
  web:
    command: "python app.py"
    deployment:
      health_check:
        url: "http://localhost:8000/health"
        total_timout: "300s"
"#
        )
        .expect("write yaml");

        let err = load_config(Some(yaml_path.to_str().expect("yaml path")))
            .expect_err("unknown health field should fail validation");

        assert!(
            err.to_string().contains("unknown field `total_timout`"),
            "unexpected error: {err}"
        );
    }

    /// Every nested block a manifest can write must refuse an unknown key, not
    /// ignore it. `ServiceConfig` alone was strict, so a typo one level down —
    /// in `spawn`, `limits`, `isolation`, `landlock` — read as configuration
    /// that was in force when it was not. The docs' own `spawn: {limit: 50}`
    /// parsed cleanly and did nothing.
    #[test]
    fn nested_blocks_reject_unknown_keys() {
        let cases = [
            (
                "spawn",
                "    spawn:\n      mode: dynamic\n      limit: 50\n",
                "limit",
            ),
            (
                "spawn.limits",
                "    spawn:\n      mode: dynamic\n      limits:\n        childs: 4\n",
                "childs",
            ),
            ("limits", "    limits:\n      nofiles: 1024\n", "nofiles"),
            (
                "limits.cgroup",
                "    limits:\n      cgroup:\n        memory_maxx: 512M\n",
                "memory_maxx",
            ),
            (
                "isolation",
                "    isolation:\n      netwrok: true\n",
                "netwrok",
            ),
            (
                "isolation.landlock",
                "    isolation:\n      landlock:\n        ro_path:\n          - /usr\n",
                "ro_path",
            ),
            ("logs", "    logs:\n      max_byte: 100\n", "max_byte"),
            (
                "cron",
                "    cron:\n      expresion: \"* * * * * *\"\n",
                "expresion",
            ),
            (
                "hooks",
                "    hooks:\n      onstart:\n        cmd: \"echo hi\"\n",
                "cmd",
            ),
            (
                "deployment",
                "    deployment:\n      strategey: rolling\n",
                "strategey",
            ),
        ];

        for (block, snippet, bad_key) in cases {
            let dir = tempdir().expect("tempdir");
            let yaml_path = dir.path().join("systemg.yaml");
            let mut yaml_file = File::create(&yaml_path).expect("create yaml");
            write!(
                yaml_file,
                "version: \"2\"\nservices:\n  web:\n    command: \"python app.py\"\n{snippet}"
            )
            .expect("write yaml");

            let err = load_config(Some(yaml_path.to_str().expect("yaml path")))
                .err()
                .unwrap_or_else(|| {
                    panic!("{block}: a typo must be refused, not silently ignored")
                });
            assert!(
                err.to_string().contains(bad_key),
                "{block}: error should name `{bad_key}`, got: {err}"
            );
        }
    }

    /// A value the runtime cannot read must be refused, not silently downgraded
    /// to "no limit" or to a different strategy than the one written.
    #[test]
    fn unreadable_values_are_refused_not_defaulted() {
        let cases = [
            (
                "spawn.limits.total_memory",
                "    spawn:\n      mode: dynamic\n      limits:\n        total_memory: \"lots\"\n",
            ),
            (
                "limits.cgroup.memory_max",
                "    limits:\n      cgroup:\n        memory_max: \"half\"\n",
            ),
            (
                "limits.cgroup.cpu_weight",
                "    limits:\n      cgroup:\n        cpu_weight: 99999\n",
            ),
            (
                "limits.cgroup.cpu_max",
                "    limits:\n      cgroup:\n        cpu_max: \"fast\"\n",
            ),
            (
                "deployment.strategy",
                "    deployment:\n      strategy: rollling\n",
            ),
        ];

        for (field, snippet) in cases {
            let dir = tempdir().expect("tempdir");
            let yaml_path = dir.path().join("systemg.yaml");
            let mut yaml_file = File::create(&yaml_path).expect("create yaml");
            write!(
                yaml_file,
                "version: \"2\"\nservices:\n  web:\n    command: \"python app.py\"\n{snippet}"
            )
            .expect("write yaml");

            let err = load_config(Some(yaml_path.to_str().expect("yaml path")))
                .err()
                .unwrap_or_else(|| {
                    panic!("{field}: an unreadable value must be refused")
                });
            assert!(
                err.to_string().contains(field),
                "{field}: the error should name the field, got: {err}"
            );
        }
    }

    /// The readable forms must keep working — the point is refusing nonsense,
    /// not tightening what a valid manifest may say.
    #[test]
    fn readable_limit_values_still_load() {
        let dir = tempdir().expect("tempdir");
        let yaml_path = dir.path().join("systemg.yaml");
        let mut yaml_file = File::create(&yaml_path).expect("create yaml");
        write!(
            yaml_file,
            r#"version: "2"
services:
  web:
    command: "python app.py"
    spawn:
      mode: dynamic
      limits:
        total_memory: "2G"
    limits:
      cgroup:
        memory_max: "512M"
        cpu_max: "200000 100000"
        cpu_weight: 200
    deployment:
      strategy: rolling
"#
        )
        .expect("write yaml");

        load_config(Some(yaml_path.to_str().expect("yaml path")))
            .expect("a manifest with readable limits must load");
    }

    #[test]
    fn cgroup_memory_max_is_encoded_as_bytes() {
        assert_eq!(parse_byte_limit("512M"), Some(512 * 1024 * 1024));
        assert_eq!(parse_byte_limit("nope"), None);
    }

    #[test]
    fn hash_computation_is_stable() {
        let config1 = ServiceConfig {
            command: "test command".to_string(),
            exec: None,
            working_dir: None,
            env: None,
            user: None,
            group: None,
            supplementary_groups: None,
            limits: None,
            capabilities: None,
            isolation: None,
            restart_policy: Some("always".to_string()),
            backoff: Some("5s".to_string()),
            max_restarts: Some(3),
            depends_on: None,
            deployment: None,
            hooks: None,
            cron: Some(CronConfig {
                expression: "0 * * * * *".to_string(),
                timezone: Some("UTC".to_string()),
                timeout: None,
            }),
            skip: None,
            spawn: None,
            logs: None,
            project_scope: None,
            templates: HashMap::new(),
            expansions: Default::default(),
        };

        let config2 = ServiceConfig {
            command: "test command".to_string(),
            exec: None,
            working_dir: None,
            env: None,
            user: None,
            group: None,
            supplementary_groups: None,
            limits: None,
            capabilities: None,
            isolation: None,
            restart_policy: Some("always".to_string()),
            backoff: Some("5s".to_string()),
            max_restarts: Some(3),
            depends_on: None,
            deployment: None,
            hooks: None,
            cron: Some(CronConfig {
                expression: "0 * * * * *".to_string(),
                timezone: Some("UTC".to_string()),
                timeout: None,
            }),
            skip: None,
            spawn: None,
            logs: None,
            project_scope: None,
            templates: HashMap::new(),
            expansions: Default::default(),
        };

        let hash1 = config1.compute_hash();
        let hash2 = config2.compute_hash();

        assert_eq!(
            hash1, hash2,
            "Identical configs should produce identical hashes"
        );
        assert_eq!(hash1.len(), 16, "Hash should be 16 characters");
    }

    #[test]
    fn hash_changes_with_config_changes() {
        let base_config = ServiceConfig {
            command: "test command".to_string(),
            exec: None,
            working_dir: None,
            env: None,
            user: None,
            group: None,
            supplementary_groups: None,
            limits: None,
            capabilities: None,
            isolation: None,
            restart_policy: None,
            backoff: None,
            max_restarts: None,
            depends_on: None,
            deployment: None,
            hooks: None,
            cron: None,
            skip: None,
            spawn: None,
            logs: None,
            project_scope: None,
            templates: HashMap::new(),
            expansions: Default::default(),
        };

        let modified_command = ServiceConfig {
            command: "different command".to_string(),
            ..base_config.clone()
        };

        let modified_cron = ServiceConfig {
            cron: Some(CronConfig {
                expression: "*/5 * * * * *".to_string(),
                timezone: None,
                timeout: None,
            }),
            ..base_config.clone()
        };
        let modified_logs = ServiceConfig {
            logs: Some(LogsConfig {
                sink: Some(LogSink::None),
                ..LogsConfig::default()
            }),
            ..base_config.clone()
        };

        let base_hash = base_config.compute_hash();
        let command_hash = modified_command.compute_hash();
        let cron_hash = modified_cron.compute_hash();
        let logs_hash = modified_logs.compute_hash();

        assert_ne!(
            base_hash, command_hash,
            "Changing command should change hash"
        );
        assert_ne!(base_hash, cron_hash, "Adding cron should change hash");
        assert_ne!(
            base_hash, logs_hash,
            "Changing service logs should change hash"
        );
        assert_ne!(
            command_hash, cron_hash,
            "Different changes should produce different hashes"
        );
    }

    #[test]
    fn service_rename_preserves_hash() {
        let config = ServiceConfig {
            command: "echo hello".to_string(),
            exec: None,
            working_dir: None,
            env: None,
            user: None,
            group: None,
            supplementary_groups: None,
            limits: None,
            capabilities: None,
            isolation: None,
            restart_policy: Some("always".to_string()),
            backoff: None,
            max_restarts: None,
            depends_on: None,
            deployment: None,
            hooks: None,
            cron: Some(CronConfig {
                expression: "0 * * * * *".to_string(),
                timezone: Some("UTC".to_string()),
                timeout: None,
            }),
            skip: None,
            spawn: None,
            logs: None,
            project_scope: None,
            templates: HashMap::new(),
            expansions: Default::default(),
        };
        let hash = config.compute_hash();
        assert_eq!(hash.len(), 16);

        let renamed_config = config.clone();
        let renamed_hash = renamed_config.compute_hash();

        assert_eq!(
            hash, renamed_hash,
            "Hash should be the same after 'renaming' (using same config)"
        );
    }

    #[test]
    fn parse_limit_accepts_suffixes() {
        let kib = parse_limit("4K").expect("parse 4K");
        assert_eq!(kib, 4 * 1024);

        let mib = parse_limit("512M").expect("parse 512M");
        assert_eq!(mib, 512 * 1024 * 1024);

        let gib = parse_limit("1G").expect("parse 1G");
        assert_eq!(gib, 1024 * 1024 * 1024);

        let plain = parse_limit("1_000").expect("parse underscores");
        assert_eq!(plain, 1_000);
    }

    #[test]
    fn parse_limit_rejects_invalid_strings() {
        match parse_limit("ten") {
            Err(LimitParseError::Invalid(msg)) => assert_eq!(msg, "ten"),
            other => panic!("expected invalid error, got {other:?}"),
        }
    }
}

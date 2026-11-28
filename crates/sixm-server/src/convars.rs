//! Console variables: named settings shared by the server, the console and scripts.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Duration;

use ring::digest::{Digest, SHA256, digest};
use sixm_core::ConvarKind;
use sixm_net::Identity;
use sixm_sql::{
    MAX_MAX_RESULT_BYTES, MAX_MAX_ROWS, MAX_POOL_SIZE, MAX_TIMEOUT, MIN_MAX_RESULT_BYTES,
    MIN_TIMEOUT, SqlLimits,
};
use subtle::ConstantTimeEq;

/// Convar naming the folder that is scanned for resources.
const RESOURCES_PATH: &str = "sixm_resourcesPath";
/// Convar naming the folder storing server resource key-value files.
pub(crate) const KVP_PATH: &str = "sixm_kvpPath";
/// Convar naming the file that keeps the server's certificate. Empty means a
/// new certificate on every start.
const IDENTITY_FILE: &str = "sixm_identityFile";
/// Convar naming the frame rate of the main loop.
const TICK_RATE: &str = "sixm_tickRate";
/// Convar naming the address the server listens on, e.g. `0.0.0.0:30120`.
pub(crate) const ENDPOINT: &str = "endpoint_add_udp";
/// Convar naming the most players accepted at once.
const MAX_CLIENTS: &str = "sv_maxclients";
/// Convar naming the server, shown to players when they connect.
const SERVER_NAME: &str = "sv_hostname";
/// Whether `/players.json` lists identifiers. Off unless set to `true`.
const EXPOSE_IDENTIFIERS: &str = "sv_exposePlayerIdentifiers";
/// Password protecting `POST /rcon`. Unset or empty disables remote console access.
pub(crate) const RCON_PASSWORD: &str = "rcon_password";
/// Whether the HTTP listener runs. On unless set to `false` or `0`.
const HTTP_ENABLED: &str = "sv_httpEnabled";
/// Whether `PerformHttpRequest` may connect to loopback, link-local, or private
/// network addresses. Off unless set to `true` or `1`.
pub(crate) const HTTP_ALLOW_PRIVATE: &str = "sv_httpAllowPrivate";
/// Per-player server event rate limit in events/sec (`0` disables, default `60`).
const PLAYER_EVENT_RATE_LIMIT: &str = "sv_playerEventRateLimit";
/// Whether `GET /metrics` exposes Prometheus metrics. Off unless set to `true` or `1`.
const METRICS_ENABLED: &str = "sv_metricsEnabled";
/// Whether `GET /admin` serves the built-in admin UI (also requires `rcon_password`).
pub(crate) const ADMIN_UI_ENABLED: &str = "sv_adminUiEnabled";
/// Optional HTTP(S) URL for periodic master-server discovery heartbeats.
const MASTER_URL: &str = "sv_masterUrl";
/// Interval in seconds between master-server heartbeats (default `30`, `10..=3600`).
const HEARTBEAT_INTERVAL: &str = "sv_heartbeatInterval";
/// Whether client-initiated state bag writes are rejected (`false` by default).
/// Stored in lower case so hot-path packet checks do not allocate.
const STATE_BAG_STRICT_MODE: &str = "sv_statebagstrictmode";
/// Frame duration threshold in milliseconds above which a hitch warning is logged
/// (`0` disables, default `50`). Stored in lower case so hot-path checks do not allocate.
const HITCH_WARNING_MS: &str = "sixm_hitchwarningms";
/// Trusted reverse-proxy CIDR list for `X-Forwarded-For` / `X-Real-IP`.
pub(crate) const PROXY_IP_RANGES: &str = "sv_proxyIPRanges";
/// Optional HTTP Basic Auth username protecting `GET /metrics`.
const PROMETHEUS_BASIC_AUTH_USER: &str = "sv_prometheusBasicAuthUser";
/// Optional HTTP Basic Auth password protecting `GET /metrics`.
pub(crate) const PROMETHEUS_BASIC_AUTH_PASSWORD: &str = "sv_prometheusBasicAuthPassword";
/// Database connection string. Credentials are held outside the public convar store.
pub(crate) const MYSQL_CONNECTION_STRING: &str = "mysql_connection_string";
const DB_POOL_SIZE: &str = "sixm_dbpoolsize";
const DB_TIMEOUT_MS: &str = "sixm_dbtimeoutms";
const DB_MAX_ROWS: &str = "sixm_dbmaxrows";
const DB_MAX_RESULT_BYTES: &str = "sixm_dbmaxresultbytes";
const DB_SLOW_QUERY_WARN_MS: &str = "sixm_dbslowquerywarnms";
const SQL_TUNING_CONVARS: [&str; 5] = [
    DB_POOL_SIZE,
    DB_TIMEOUT_MS,
    DB_MAX_ROWS,
    DB_MAX_RESULT_BYTES,
    DB_SLOW_QUERY_WARN_MS,
];
const MODERATION_PATH: &str = "sixm_moderationpath";
const ALLOWLIST_ENABLED: &str = "sv_allowlistenabled";
const TEMP_BAN_SECONDS: &str = "sixm_tempbanseconds";
pub(crate) const RESTART_INTERVAL_MINUTES: &str = "sixm_restartIntervalMinutes";
const MODERATION_CONVARS: [&str; 3] = [MODERATION_PATH, ALLOWLIST_ENABLED, TEMP_BAN_SECONDS];
pub(crate) const MAX_BAN_SECONDS: u64 = 30 * 24 * 60 * 60;

/// Security-critical and bootstrap convars writable only from the server
/// console or `server.cfg`.
const CONSOLE_ONLY_CONVARS: [&str; 19] = [
    RCON_PASSWORD,
    HTTP_ALLOW_PRIVATE,
    HTTP_ENABLED,
    EXPOSE_IDENTIFIERS,
    IDENTITY_FILE,
    RESOURCES_PATH,
    KVP_PATH,
    ENDPOINT,
    PLAYER_EVENT_RATE_LIMIT,
    METRICS_ENABLED,
    ADMIN_UI_ENABLED,
    MASTER_URL,
    HEARTBEAT_INTERVAL,
    STATE_BAG_STRICT_MODE,
    PROXY_IP_RANGES,
    PROMETHEUS_BASIC_AUTH_USER,
    PROMETHEUS_BASIC_AUTH_PASSWORD,
    MYSQL_CONNECTION_STRING,
    RESTART_INTERVAL_MINUTES,
];
/// Convar naming how many seconds a resource's HTTP handler may take to
/// complete its response.
const HTTP_HANDLER_TIMEOUT: &str = "sixm_httpHandlerTimeout";
/// Convar naming how many seconds a deferred connection may wait for `done`.
const DEFERRAL_TIMEOUT: &str = "sixm_deferralTimeout";
/// Convar naming how many seconds an HTTP request from `PerformHttpRequest`
/// may take, unless its options give another timeout.
const HTTP_TIMEOUT: &str = "sixm_httpTimeout";
/// Convar naming how many threads run the HTTP requests of
/// `PerformHttpRequest`. Read when the first request starts.
const HTTP_WORKERS: &str = "sixm_httpWorkers";
/// Convar naming the model of the ped created for each player.
const PLAYER_MODEL: &str = "sixm_playerModel";
/// Convar naming the distance in metres within which a player is sent
/// entities. Stored in lower case, as the store keeps every name, so that
/// reading it does not allocate.
const CULL_RADIUS: &str = "sixm_cullradius";

/// Most entities one client may create at once. Replicated, so the client
/// refuses at the same limit without asking.
const MAX_CLIENT_ENTITIES: &str = "sixm_maxClientEntities";
/// The limit when `sixm_maxClientEntities` is not set, and the largest one.
const DEFAULT_MAX_CLIENT_ENTITIES: i64 = 64;
const MAX_CLIENT_ENTITIES_LIMIT: i64 = 4096;
/// Global entity creation lockdown mode (`inactive`, `relaxed`, `strict`),
/// overridable per routing bucket.
const ENTITY_LOCKDOWN: &str = "sv_entityLockdown";
const DEFAULT_ENTITY_LOCKDOWN: &str = "inactive";

/// Certificate file when `sixm_identityFile` is not set.
const DEFAULT_IDENTITY_FILE: &str = "cache/server-identity.bin";
/// Listen address when `endpoint_add_udp` is not set.
const DEFAULT_ENDPOINT: &str = "0.0.0.0:30120";
/// Player limit when `sv_maxclients` is not set.
const DEFAULT_MAX_CLIENTS: i64 = 32;
/// Smallest and largest player limit the server honours.
const MIN_CLIENTS: i64 = 1;
const MAX_CLIENTS_LIMIT: i64 = 1024;
/// Server name when `sv_hostname` is not set.
const DEFAULT_SERVER_NAME: &str = "SixM Server";
/// Deferral timeout in seconds when `sixm_deferralTimeout` is not set.
const DEFAULT_DEFERRAL_TIMEOUT: i64 = 120;
/// Handler timeout in seconds when `sixm_httpHandlerTimeout` is not set, and
/// the clamp. The listener's own limit in `sixm-net` is above the largest value.
const DEFAULT_HTTP_HANDLER_TIMEOUT: i64 = 25;
const MIN_HTTP_HANDLER_TIMEOUT: i64 = 1;
const MAX_HTTP_HANDLER_TIMEOUT: i64 = 120;
/// HTTP request timeout in seconds when `sixm_httpTimeout` is not set.
const DEFAULT_HTTP_TIMEOUT: i64 = 30;
/// Smallest and largest HTTP timeout in seconds the server honours.
const MIN_HTTP_TIMEOUT: i64 = 1;
const MAX_HTTP_TIMEOUT: i64 = 600;
/// HTTP worker threads when `sixm_httpWorkers` is not set, and the clamp.
const DEFAULT_HTTP_WORKERS: i64 = 8;
const MIN_HTTP_WORKERS: i64 = 1;
const MAX_HTTP_WORKERS: i64 = 64;
/// Model name of a player's ped when `sixm_playerModel` is not set.
const DEFAULT_PLAYER_MODEL: &str = "player";
/// Scoping radius in metres when `sixm_cullRadius` is not set, and the largest
/// the server honours.
const DEFAULT_CULL_RADIUS: f32 = 424.0;
const MAX_CULL_RADIUS: f32 = 100_000.0;
/// Smallest and largest deferral timeout in seconds the server honours.
const MIN_DEFERRAL_TIMEOUT: i64 = 1;
const MAX_DEFERRAL_TIMEOUT: i64 = 3600;
/// Default and upper clamp for `sv_playerEventRateLimit` (events/sec, `0` disables).
const DEFAULT_PLAYER_EVENT_RATE_LIMIT: i64 = 60;
const MAX_PLAYER_EVENT_RATE_LIMIT: i64 = 10_000;
/// Default and clamp (seconds) for `sv_heartbeatInterval`.
const DEFAULT_HEARTBEAT_INTERVAL: i64 = 30;
const MIN_HEARTBEAT_INTERVAL: i64 = 10;
const MAX_HEARTBEAT_INTERVAL: i64 = 3600;
/// Default and upper clamp (ms) for `sixm_hitchWarningMs` (`0` disables).
const DEFAULT_HITCH_WARNING_MS: u64 = 50;
const MAX_HITCH_WARNING_MS: u64 = 60_000;

/// A stored convar: its value and the kind the last store gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    value: String,
    kind: ConvarKind,
}

/// The convar store. Names are case-insensitive and kept in lower case.
#[derive(Debug)]
pub(crate) struct Convars {
    values: BTreeMap<String, Entry>,
    readers: BTreeMap<String, BTreeSet<String>>,
    rcon_password: Option<Digest>,
    prometheus_password: Option<String>,
}

impl Convars {
    /// A store holding the built-in defaults, all plain.
    pub(crate) fn new() -> Self {
        let mut convars = Self {
            values: BTreeMap::new(),
            readers: BTreeMap::new(),
            rcon_password: None,
            prometheus_password: None,
        };
        convars.set(RESOURCES_PATH, "resources", ConvarKind::Plain);
        convars.set(IDENTITY_FILE, DEFAULT_IDENTITY_FILE, ConvarKind::Plain);
        convars.set(TICK_RATE, "20", ConvarKind::Plain);
        convars.set(ENDPOINT, DEFAULT_ENDPOINT, ConvarKind::Plain);
        convars.set(
            MAX_CLIENTS,
            &DEFAULT_MAX_CLIENTS.to_string(),
            ConvarKind::Plain,
        );
        convars.set(SERVER_NAME, DEFAULT_SERVER_NAME, ConvarKind::Plain);
        convars.set(
            DEFERRAL_TIMEOUT,
            &DEFAULT_DEFERRAL_TIMEOUT.to_string(),
            ConvarKind::Plain,
        );
        convars.set(
            HTTP_TIMEOUT,
            &DEFAULT_HTTP_TIMEOUT.to_string(),
            ConvarKind::Plain,
        );
        convars.set(
            HTTP_WORKERS,
            &DEFAULT_HTTP_WORKERS.to_string(),
            ConvarKind::Plain,
        );
        convars.set(PLAYER_MODEL, DEFAULT_PLAYER_MODEL, ConvarKind::Plain);
        convars.set(
            CULL_RADIUS,
            &DEFAULT_CULL_RADIUS.to_string(),
            ConvarKind::Plain,
        );
        convars.set(
            MAX_CLIENT_ENTITIES,
            &DEFAULT_MAX_CLIENT_ENTITIES.to_string(),
            ConvarKind::Replicated,
        );
        convars.set(ENTITY_LOCKDOWN, DEFAULT_ENTITY_LOCKDOWN, ConvarKind::Plain);
        convars.set(
            PLAYER_EVENT_RATE_LIMIT,
            &DEFAULT_PLAYER_EVENT_RATE_LIMIT.to_string(),
            ConvarKind::Plain,
        );
        convars.set(
            HEARTBEAT_INTERVAL,
            &DEFAULT_HEARTBEAT_INTERVAL.to_string(),
            ConvarKind::Plain,
        );
        convars.set(
            HITCH_WARNING_MS,
            &DEFAULT_HITCH_WARNING_MS.to_string(),
            ConvarKind::Plain,
        );
        let limits = SqlLimits::default();
        for (name, value) in [
            (DB_POOL_SIZE, limits.pool_size.to_string()),
            (DB_TIMEOUT_MS, limits.timeout.as_millis().to_string()),
            (DB_MAX_ROWS, limits.max_rows.to_string()),
            (DB_MAX_RESULT_BYTES, limits.max_result_bytes.to_string()),
            (
                DB_SLOW_QUERY_WARN_MS,
                limits
                    .slow_query_warn
                    .unwrap_or_default()
                    .as_millis()
                    .to_string(),
            ),
        ] {
            convars.set(name, &value, ConvarKind::Plain);
        }
        convars.set(MODERATION_PATH, "cache/moderation", ConvarKind::Plain);
        convars.set(ALLOWLIST_ENABLED, "false", ConvarKind::Plain);
        convars.set(TEMP_BAN_SECONDS, "3600", ConvarKind::Plain);
        convars.set(RESTART_INTERVAL_MINUTES, "0", ConvarKind::Plain);
        convars
    }

    /// The value of `name`, if it is set.
    pub(crate) fn get(&self, name: &str) -> Option<&str> {
        self.values
            .get(&name.to_ascii_lowercase())
            .map(|entry| entry.value.as_str())
    }

    /// The kind of `name`, if it is set.
    pub(crate) fn kind(&self, name: &str) -> Option<ConvarKind> {
        self.values
            .get(&name.to_ascii_lowercase())
            .map(|entry| entry.kind)
    }

    /// Whether `name` is a console-only convar that scripts and remote users
    /// cannot change.
    pub(crate) fn is_console_only(name: &str) -> bool {
        CONSOLE_ONLY_CONVARS
            .iter()
            .any(|protected| name.eq_ignore_ascii_case(protected))
            || Self::is_sql_tuning(name)
            || Self::is_moderation_setting(name)
    }

    pub(crate) fn is_sql_tuning(name: &str) -> bool {
        SQL_TUNING_CONVARS
            .iter()
            .any(|setting| name.eq_ignore_ascii_case(setting))
    }

    pub(crate) fn is_moderation_setting(name: &str) -> bool {
        MODERATION_CONVARS
            .iter()
            .any(|setting| name.eq_ignore_ascii_case(setting))
    }

    /// Configured periodic restart interval, clamped to seven days.
    pub(crate) fn restart_interval_minutes(&self) -> u64 {
        self.get(RESTART_INTERVAL_MINUTES)
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0)
            .clamp(0, 10_080)
            .unsigned_abs()
    }

    pub(crate) fn moderation_path(&self) -> PathBuf {
        self.values
            .get(MODERATION_PATH)
            .map(|entry| entry.value.trim())
            .filter(|value| !value.is_empty())
            .unwrap_or("cache/moderation")
            .into()
    }

    pub(crate) fn allowlist_enabled(&self) -> bool {
        self.values.get(ALLOWLIST_ENABLED).is_some_and(|entry| {
            let value = entry.value.trim();
            value == "1" || value.eq_ignore_ascii_case("true")
        })
    }

    pub(crate) fn temp_ban_duration(&self) -> Duration {
        let seconds = self
            .values
            .get(TEMP_BAN_SECONDS)
            .and_then(|entry| entry.value.trim().parse::<i64>().ok())
            .unwrap_or(3600)
            .max(1)
            .unsigned_abs()
            .min(MAX_BAN_SECONDS);
        Duration::from_secs(seconds)
    }

    /// Database settings parsed only when an operator changes a setting.
    pub(crate) fn sql_limits(&self) -> SqlLimits {
        let defaults = SqlLimits::default();
        let millis =
            |duration: Duration| usize::try_from(duration.as_millis()).unwrap_or(usize::MAX);
        let number = |name, default, min, max| {
            self.values
                .get(name)
                .and_then(|entry| entry.value.trim().parse::<i128>().ok())
                .map_or(default, |value| {
                    usize::try_from(value).unwrap_or(if value < 0 { 0 } else { usize::MAX })
                })
                .clamp(min, max)
        };
        let warning = number(
            DB_SLOW_QUERY_WARN_MS,
            millis(defaults.slow_query_warn.unwrap_or_default()),
            0,
            millis(MAX_TIMEOUT),
        );
        SqlLimits {
            pool_size: number(DB_POOL_SIZE, defaults.pool_size, 1, MAX_POOL_SIZE),
            timeout: Duration::from_millis(number(
                DB_TIMEOUT_MS,
                millis(defaults.timeout),
                millis(MIN_TIMEOUT),
                millis(MAX_TIMEOUT),
            ) as u64),
            max_rows: number(DB_MAX_ROWS, defaults.max_rows, 1, MAX_MAX_ROWS),
            max_result_bytes: number(
                DB_MAX_RESULT_BYTES,
                defaults.max_result_bytes,
                MIN_MAX_RESULT_BYTES,
                MAX_MAX_RESULT_BYTES,
            ),
            slow_query_warn: (warning != 0).then(|| Duration::from_millis(warning as u64)),
            ..defaults
        }
    }

    /// Adds a reader of an ordinary convar. Public convars have no private-read policy.
    pub(crate) fn add_reader(&mut self, name: &str, resource: &str) -> Result<(), &'static str> {
        if name.eq_ignore_ascii_case(RCON_PASSWORD) {
            return Err("rcon_password is console-only");
        }
        if name.eq_ignore_ascii_case(PROMETHEUS_BASIC_AUTH_PASSWORD) {
            return Err("sv_prometheusBasicAuthPassword is console-only");
        }
        if Self::is_console_only(name) {
            return Err("console-only convars cannot have script readers");
        }
        if matches!(
            self.kind(name),
            Some(ConvarKind::Replicated | ConvarKind::ServerInfo)
        ) {
            return Err("only plain convars can have private readers");
        }
        self.readers
            .entry(name.to_ascii_lowercase())
            .or_default()
            .insert(resource.to_owned());
        Ok(())
    }

    /// Removes `resource` as a reader of `name`. Returns `(removed, still_restricted)`.
    pub(crate) fn remove_reader(&mut self, name: &str, resource: &str) -> (bool, bool) {
        let key = name.to_ascii_lowercase();
        let Some(readers) = self.readers.get_mut(&key) else {
            return (false, false);
        };
        let removed = readers.remove(resource);
        let still_restricted = if readers.is_empty() {
            self.readers.remove(&key);
            false
        } else {
            true
        };
        (removed, still_restricted)
    }

    /// Every `(convar, resource)` reader entry in deterministic order.
    pub(crate) fn readers(&self) -> Vec<(String, String)> {
        self.readers
            .iter()
            .flat_map(|(convar, resources)| {
                resources
                    .iter()
                    .map(move |resource| (convar.clone(), resource.clone()))
            })
            .collect()
    }

    /// Whether a convar with this lowercase name has an explicit read policy.
    pub(crate) fn is_restricted(&self, key: &str) -> bool {
        self.readers.contains_key(key)
    }

    /// Unrestricted convars are readable by every resource.
    pub(crate) fn can_read(&self, key: &str, resource: &str) -> bool {
        self.readers
            .get(key)
            .is_none_or(|readers| readers.contains(resource))
    }

    pub(crate) fn get_for_resource(&self, name: &str, resource: &str) -> Option<&str> {
        let key = name.to_ascii_lowercase();
        if !self.can_read(&key, resource) {
            return None;
        }
        self.values.get(&key).map(|entry| entry.value.as_str())
    }

    /// Stores `value` under `name` with `kind`, replacing any previous entry.
    /// Returns the kind the convar had before, or `None` when it was not set.
    pub(crate) fn set(&mut self, name: &str, value: &str, kind: ConvarKind) -> Option<ConvarKind> {
        self.values
            .insert(
                name.to_ascii_lowercase(),
                Entry {
                    value: value.to_owned(),
                    kind,
                },
            )
            .map(|previous| previous.kind)
    }

    /// Every server-info convar as `(name, value)`, in name order.
    pub(crate) fn server_info(&self) -> Vec<(String, String)> {
        self.values
            .iter()
            .filter(|(_, entry)| entry.kind == ConvarKind::ServerInfo)
            .map(|(name, entry)| (name.clone(), entry.value.clone()))
            .collect()
    }

    /// Every replicated convar as `(name, value)`, in name order.
    pub(crate) fn replicated(&self) -> Vec<(String, String)> {
        self.values
            .iter()
            .filter(|(_, entry)| entry.kind == ConvarKind::Replicated)
            .map(|(name, entry)| (name.clone(), entry.value.clone()))
            .collect()
    }

    /// The folder to scan for resources. Relative paths are relative to the working directory.
    pub(crate) fn resources_path(&self) -> PathBuf {
        PathBuf::from(self.get(RESOURCES_PATH).unwrap_or("resources"))
    }

    /// Frames per second, from the tick-rate convar. Clamped to `1..=1000`;
    /// a value that is not a number means the default of 20.
    pub(crate) fn tick_rate(&self) -> u64 {
        self.get(TICK_RATE)
            .and_then(|value| value.trim().parse::<i64>().ok())
            .map_or(20, |rate| rate.clamp(1, 1000).unsigned_abs())
    }

    /// Where the server's certificate comes from: the file named by
    /// `sixm_identityFile`, or a fresh certificate when the convar is empty.
    pub(crate) fn identity(&self) -> Identity {
        let path = self
            .get(IDENTITY_FILE)
            .unwrap_or(DEFAULT_IDENTITY_FILE)
            .trim();
        if path.is_empty() {
            Identity::Ephemeral
        } else {
            Identity::Persistent(PathBuf::from(path))
        }
    }

    /// The address to listen on, as written. It is parsed when the network starts.
    pub(crate) fn endpoint(&self) -> &str {
        self.get(ENDPOINT).unwrap_or(DEFAULT_ENDPOINT)
    }

    /// The name sent to players in the welcome message.
    pub(crate) fn server_name(&self) -> &str {
        self.get(SERVER_NAME).unwrap_or(DEFAULT_SERVER_NAME)
    }

    /// How long a connection that `playerConnecting` deferred may wait for
    /// `done`. Clamped to `1..=3600` seconds; a value that is not a number
    /// means the default of 120.
    pub(crate) fn deferral_timeout(&self) -> Duration {
        let seconds = self
            .get(DEFERRAL_TIMEOUT)
            .and_then(|value| value.trim().parse::<i64>().ok())
            .unwrap_or(DEFAULT_DEFERRAL_TIMEOUT);
        Duration::from_secs(
            seconds
                .clamp(MIN_DEFERRAL_TIMEOUT, MAX_DEFERRAL_TIMEOUT)
                .unsigned_abs(),
        )
    }

    /// The default timeout of an HTTP request, from `sixm_httpTimeout`. Clamped
    /// to `1` to `600` seconds; a value that is not a number means 30.
    pub(crate) fn http_timeout(&self) -> Duration {
        let seconds = self
            .get(HTTP_TIMEOUT)
            .and_then(|value| value.trim().parse::<i64>().ok())
            .unwrap_or(DEFAULT_HTTP_TIMEOUT);
        Duration::from_secs(
            seconds
                .clamp(MIN_HTTP_TIMEOUT, MAX_HTTP_TIMEOUT)
                .unsigned_abs(),
        )
    }

    /// The number of HTTP worker threads, from `sixm_httpWorkers`. Clamped to
    /// `1` to `64`; a value that is not a number means 8.
    pub(crate) fn http_workers(&self) -> usize {
        let workers = self
            .get(HTTP_WORKERS)
            .and_then(|value| value.trim().parse::<i64>().ok())
            .unwrap_or(DEFAULT_HTTP_WORKERS);
        usize::try_from(workers.clamp(MIN_HTTP_WORKERS, MAX_HTTP_WORKERS)).unwrap_or(1)
    }

    /// Whether the HTTP listener runs, from `sv_httpEnabled`. Only `false` and
    /// `0` turn it off.
    pub(crate) fn http_enabled(&self) -> bool {
        self.get(HTTP_ENABLED).is_none_or(|value| {
            let value = value.trim();
            !(value.eq_ignore_ascii_case("false") || value == "0")
        })
    }

    /// How long a resource's HTTP handler may take to complete its response,
    /// from `sixm_httpHandlerTimeout`. Clamped to `1` to `120` seconds; a value
    /// that is not a number means 25.
    pub(crate) fn http_handler_timeout(&self) -> Duration {
        let seconds = self
            .get(HTTP_HANDLER_TIMEOUT)
            .and_then(|value| value.trim().parse::<i64>().ok())
            .unwrap_or(DEFAULT_HTTP_HANDLER_TIMEOUT);
        Duration::from_secs(
            seconds
                .clamp(MIN_HTTP_HANDLER_TIMEOUT, MAX_HTTP_HANDLER_TIMEOUT)
                .unsigned_abs(),
        )
    }

    /// Whether `/players.json` lists player identifiers, from
    /// `sv_exposePlayerIdentifiers`. Only the value `true` turns it on.
    pub(crate) fn expose_player_identifiers(&self) -> bool {
        self.get(EXPOSE_IDENTIFIERS)
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("true"))
    }

    /// Whether `PerformHttpRequest` may connect to private or loopback
    /// addresses, from `sv_httpAllowPrivate`. Only `true` or `1` turns it on.
    pub(crate) fn http_allow_private(&self) -> bool {
        self.is_truthy(HTTP_ALLOW_PRIVATE)
    }

    /// Whether `GET /metrics` exposes Prometheus metrics, from `sv_metricsEnabled`.
    /// Only `true` or `1` turns it on.
    pub(crate) fn metrics_enabled(&self) -> bool {
        self.is_truthy(METRICS_ENABLED)
    }

    /// Whether `GET /admin` is enabled, from `sv_adminUiEnabled`.
    /// Only `true` or `1` turns it on (still requires `rcon_password`).
    pub(crate) fn admin_ui_enabled(&self) -> bool {
        self.is_truthy(ADMIN_UI_ENABLED)
    }

    /// Whether client-initiated state bag writes are rejected (`sv_stateBagStrictMode`).
    /// Off unless set to `true` or `1`.
    pub(crate) fn state_bag_strict_mode(&self) -> bool {
        self.values.get(STATE_BAG_STRICT_MODE).is_some_and(|entry| {
            let value = entry.value.trim();
            value.eq_ignore_ascii_case("true") || value == "1"
        })
    }

    fn is_truthy(&self, name: &str) -> bool {
        self.get(name).is_some_and(|value| {
            let value = value.trim();
            value.eq_ignore_ascii_case("true") || value == "1"
        })
    }

    /// Per-player server event rate limit in events/sec (`0` disables, default `60`,
    /// clamped to `0..=10_000`).
    pub(crate) fn player_event_rate_limit(&self) -> u32 {
        let value = self
            .get(PLAYER_EVENT_RATE_LIMIT)
            .and_then(|value| value.trim().parse::<i64>().ok())
            .unwrap_or(DEFAULT_PLAYER_EVENT_RATE_LIMIT);
        u32::try_from(value.clamp(0, MAX_PLAYER_EVENT_RATE_LIMIT)).unwrap_or(0)
    }

    /// Optional master-server heartbeat URL, from `sv_masterUrl`.
    pub(crate) fn master_url(&self) -> Option<&str> {
        self.get(MASTER_URL)
            .map(str::trim)
            .filter(|url| !url.is_empty())
    }

    /// Interval between master-server heartbeats, from `sv_heartbeatInterval`,
    /// clamped to `10..=3600` seconds (default `30`).
    pub(crate) fn heartbeat_interval(&self) -> Duration {
        let seconds = self
            .get(HEARTBEAT_INTERVAL)
            .and_then(|value| value.trim().parse::<i64>().ok())
            .unwrap_or(DEFAULT_HEARTBEAT_INTERVAL);
        Duration::from_secs(
            seconds
                .clamp(MIN_HEARTBEAT_INTERVAL, MAX_HEARTBEAT_INTERVAL)
                .unsigned_abs(),
        )
    }

    /// Updates the credential outside the convar map exposed to scripts and clients.
    pub(crate) fn set_rcon_password(&mut self, password: &str) {
        self.rcon_password = (!password.is_empty()).then(|| digest(&SHA256, password.as_bytes()));
    }

    /// The configured digest, or `None` when RCON is disabled.
    pub(crate) fn rcon_password(&self) -> Option<&Digest> {
        self.rcon_password.as_ref()
    }

    /// Updates `sv_prometheusBasicAuthPassword` outside the convar map exposed to scripts.
    pub(crate) fn set_prometheus_password(&mut self, password: &str) {
        self.prometheus_password = (!password.is_empty()).then(|| password.to_owned());
    }

    /// Verifies `Authorization` on `GET /metrics`. When neither
    /// `sv_prometheusBasicAuthUser` nor `sv_prometheusBasicAuthPassword` is set,
    /// returns `true`. When either is non-empty, both must be configured and match
    /// HTTP Basic Auth in constant time.
    pub(crate) fn check_prometheus_basic_auth(&self, auth_header: Option<&str>) -> bool {
        let user = self
            .get(PROMETHEUS_BASIC_AUTH_USER)
            .filter(|u| !u.is_empty());
        let password = self
            .prometheus_password
            .as_deref()
            .filter(|p| !p.is_empty());
        match (user, password) {
            (None, None) => true,
            (Some(u), Some(p)) => {
                let Some(header) = auth_header else {
                    return false;
                };
                let Some(encoded) = header
                    .strip_prefix("Basic ")
                    .or_else(|| header.strip_prefix("basic "))
                    .map(str::trim)
                else {
                    return false;
                };
                let expected = encode_base64(format!("{u}:{p}").as_bytes());
                let expected_digest = digest(&SHA256, expected.as_bytes());
                let supplied_digest = digest(&SHA256, encoded.as_bytes());
                bool::from(expected_digest.as_ref().ct_eq(supplied_digest.as_ref()))
            }
            // Fail closed if only one of username/password is configured.
            _ => false,
        }
    }

    /// The model name of each player's ped, from `sixm_playerModel`.
    pub(crate) fn player_model(&self) -> &str {
        self.get(PLAYER_MODEL).unwrap_or(DEFAULT_PLAYER_MODEL)
    }

    /// The radius of entity scoping in metres, from `sixm_cullRadius`. Clamped
    /// to `0` to `100000`; zero turns scoping off, and every player is then sent
    /// every entity. A value that is not a number means the default of 424.
    pub(crate) fn cull_radius(&self) -> f32 {
        self.values
            .get(CULL_RADIUS)
            .and_then(|entry| entry.value.trim().parse::<f32>().ok())
            .filter(|radius| radius.is_finite())
            .unwrap_or(DEFAULT_CULL_RADIUS)
            .clamp(0.0, MAX_CULL_RADIUS)
    }

    /// The most entities one client may create at once, from
    /// `sixm_maxClientEntities`. Clamped to `0..=4096`; a value that is not a
    /// number means the default of 64.
    pub(crate) fn max_client_entities(&self) -> usize {
        let value = self
            .get(MAX_CLIENT_ENTITIES)
            .and_then(|value| value.trim().parse::<i64>().ok())
            .unwrap_or(DEFAULT_MAX_CLIENT_ENTITIES);
        usize::try_from(value.clamp(0, MAX_CLIENT_ENTITIES_LIMIT)).unwrap_or(0)
    }

    /// The global entity lockdown mode, from `sv_entityLockdown`: `inactive`,
    /// `relaxed` or `strict`. Any other value falls back to `inactive`.
    pub(crate) fn entity_lockdown(&self) -> &str {
        match self.get(ENTITY_LOCKDOWN).map(str::trim) {
            Some("relaxed") => "relaxed",
            Some("strict") => "strict",
            _ => DEFAULT_ENTITY_LOCKDOWN,
        }
    }

    /// The most players accepted at once. Clamped to `1..=1024`; a value that
    /// is not a number means the default of 32.
    pub(crate) fn max_clients(&self) -> usize {
        let value = self
            .get(MAX_CLIENTS)
            .and_then(|value| value.trim().parse::<i64>().ok())
            .unwrap_or(DEFAULT_MAX_CLIENTS);
        usize::try_from(value.clamp(MIN_CLIENTS, MAX_CLIENTS_LIMIT)).unwrap_or(1)
    }

    /// Frame hitch threshold in milliseconds, from `sixm_hitchWarningMs`.
    /// Stored lowercase so hot-path tick checks never allocate. `0` disables.
    pub(crate) fn hitch_warning_ms(&self) -> u64 {
        self.values
            .get(HITCH_WARNING_MS)
            .and_then(|entry| entry.value.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_HITCH_WARNING_MS)
            .min(MAX_HITCH_WARNING_MS)
    }
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        let triple = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_interval_defaults_clamps_and_is_console_only() {
        let mut convars = Convars::new();
        assert_eq!(convars.restart_interval_minutes(), 0);
        assert!(Convars::is_console_only(RESTART_INTERVAL_MINUTES));
        assert_eq!(
            convars.kind(RESTART_INTERVAL_MINUTES),
            Some(ConvarKind::Plain)
        );
        for (value, expected) in [("5", 5), ("-1", 0), ("20000", 10_080), ("bad", 0)] {
            convars.set(RESTART_INTERVAL_MINUTES, value, ConvarKind::Plain);
            assert_eq!(convars.restart_interval_minutes(), expected, "{value}");
        }
    }

    #[test]
    fn http_workers_default_clamp_and_fall_back() {
        let mut convars = Convars::new();
        assert_eq!(convars.http_workers(), 8);
        for (value, expected) in [("3", 3), ("0", 1), ("1000", 64), ("many", 8)] {
            convars.set(HTTP_WORKERS, value, ConvarKind::Plain);
            assert_eq!(convars.http_workers(), expected, "{value}");
        }
    }

    #[test]
    fn http_handler_timeout_default_clamp_and_fall_back() {
        let mut convars = Convars::new();
        assert_eq!(convars.http_handler_timeout(), Duration::from_secs(25));
        for (value, expected) in [("1", 1), ("0", 1), ("500", 120), ("slow", 25)] {
            convars.set(HTTP_HANDLER_TIMEOUT, value, ConvarKind::Plain);
            assert_eq!(
                convars.http_handler_timeout(),
                Duration::from_secs(expected),
                "{value}"
            );
        }
    }

    #[test]
    fn http_is_on_unless_switched_off() {
        let mut convars = Convars::new();
        assert!(convars.http_enabled());
        for (value, expected) in [("false", false), ("0", false), ("true", true), ("1", true)] {
            convars.set(HTTP_ENABLED, value, ConvarKind::Plain);
            assert_eq!(convars.http_enabled(), expected, "{value}");
        }
    }

    #[test]
    fn identifiers_are_hidden_unless_exposed() {
        let mut convars = Convars::new();
        assert!(!convars.expose_player_identifiers());
        convars.set(EXPOSE_IDENTIFIERS, "true", ConvarKind::Plain);
        assert!(convars.expose_player_identifiers());
        convars.set(EXPOSE_IDENTIFIERS, "1", ConvarKind::Plain);
        assert!(!convars.expose_player_identifiers());
    }

    #[test]
    fn built_in_convars_are_plain_but_the_client_entity_limit() {
        let convars = Convars::new();
        assert_eq!(convars.kind(SERVER_NAME), Some(ConvarKind::Plain));
        assert_eq!(
            convars.replicated(),
            vec![(MAX_CLIENT_ENTITIES.to_ascii_lowercase(), "64".to_owned())]
        );
    }

    #[test]
    fn the_last_store_decides_the_kind() {
        let mut convars = Convars::new();
        assert_eq!(convars.kind("game_mode"), None);

        let before = convars.set("Game_Mode", "race", ConvarKind::Replicated);
        assert_eq!(before, None);
        assert_eq!(convars.kind("game_mode"), Some(ConvarKind::Replicated));

        let before = convars.set("game_mode", "info", ConvarKind::ServerInfo);
        assert_eq!(before, Some(ConvarKind::Replicated));
        assert_eq!(convars.kind("GAME_MODE"), Some(ConvarKind::ServerInfo));

        let before = convars.set("game_mode", "plain", ConvarKind::Plain);
        assert_eq!(before, Some(ConvarKind::ServerInfo));
        assert_eq!(convars.get("GAME_MODE"), Some("plain"));
        assert_eq!(convars.kind("game_mode"), Some(ConvarKind::Plain));
    }

    #[test]
    fn the_cull_radius_is_clamped_and_zero_turns_scoping_off() {
        let mut convars = Convars::new();
        assert_eq!(convars.cull_radius(), 424.0);
        convars.set("sixm_cullRadius", "50", ConvarKind::Plain);
        assert_eq!(convars.cull_radius(), 50.0);
        convars.set("SIXM_CULLRADIUS", "0", ConvarKind::Plain);
        assert_eq!(convars.cull_radius(), 0.0);
        convars.set("sixm_cullRadius", "-5", ConvarKind::Plain);
        assert_eq!(convars.cull_radius(), 0.0);
        convars.set("sixm_cullRadius", "1e9", ConvarKind::Plain);
        assert_eq!(convars.cull_radius(), 100_000.0);
        convars.set("sixm_cullRadius", "far", ConvarKind::Plain);
        assert_eq!(convars.cull_radius(), 424.0);
        convars.set("sixm_cullRadius", "NaN", ConvarKind::Plain);
        assert_eq!(convars.cull_radius(), 424.0);
    }

    #[test]
    fn only_replicated_convars_are_listed_with_their_latest_value() {
        let mut convars = Convars::new();
        convars.set("a", "1", ConvarKind::Plain);
        convars.set("b", "2", ConvarKind::ServerInfo);
        convars.set("d", "4", ConvarKind::Replicated);
        convars.set("c", "3", ConvarKind::Replicated);
        convars.set("c", "5", ConvarKind::Replicated);
        let default_replicated = (MAX_CLIENT_ENTITIES.to_ascii_lowercase(), "64".to_owned());
        assert_eq!(
            convars.replicated(),
            [
                ("c".to_owned(), "5".to_owned()),
                ("d".to_owned(), "4".to_owned()),
                default_replicated.clone(),
            ]
        );

        convars.set("c", "gone", ConvarKind::Plain);
        assert_eq!(
            convars.replicated(),
            [("d".to_owned(), "4".to_owned()), default_replicated]
        );
    }

    #[test]
    fn entity_lockdown_accepts_known_modes_and_falls_back_to_inactive() {
        let mut convars = Convars::new();
        assert_eq!(convars.entity_lockdown(), "inactive");
        for (value, expected) in [
            ("relaxed", "relaxed"),
            ("strict", "strict"),
            ("bogus", "inactive"),
            ("inactive", "inactive"),
        ] {
            convars.set(ENTITY_LOCKDOWN, value, ConvarKind::Plain);
            assert_eq!(convars.entity_lockdown(), expected, "{value}");
        }
    }

    #[test]
    fn console_only_convars_and_reader_removal_work() {
        let mut convars = Convars::new();
        assert!(!convars.http_allow_private());
        convars.set(HTTP_ALLOW_PRIVATE, "true", ConvarKind::Plain);
        assert!(convars.http_allow_private());
        assert!(Convars::is_console_only("SV_HTTPALLOWPRIVATE"));
        assert!(Convars::is_console_only("sixm_kvpPath"));
        assert!(!Convars::is_console_only("sv_hostname"));
        assert!(convars.add_reader("sv_httpAllowPrivate", "app").is_err());

        convars.add_reader("api_key", "a").expect("add a");
        convars.add_reader("api_key", "b").expect("add b");
        assert_eq!(
            convars.readers(),
            [
                ("api_key".to_owned(), "a".to_owned()),
                ("api_key".to_owned(), "b".to_owned()),
            ]
        );
        assert_eq!(convars.remove_reader("API_KEY", "a"), (true, true));
        assert!(convars.is_restricted("api_key"));
        assert!(!convars.can_read("api_key", "a"));
        assert!(convars.can_read("api_key", "b"));
        assert_eq!(convars.remove_reader("api_key", "b"), (true, false));
        assert!(!convars.is_restricted("api_key"));
        assert!(convars.can_read("api_key", "a"));
    }

    #[test]
    fn ops_and_rate_limit_convars_clamp_and_are_console_only() {
        let mut convars = Convars::new();
        assert_eq!(convars.player_event_rate_limit(), 60);
        assert!(!convars.metrics_enabled());
        assert!(!convars.admin_ui_enabled());
        assert!(!convars.state_bag_strict_mode());
        assert_eq!(convars.master_url(), None);
        assert_eq!(convars.heartbeat_interval(), Duration::from_secs(30));

        for (value, expected) in [
            ("0", 0),
            ("-5", 0),
            ("120", 120),
            ("999999", 10_000),
            ("bad", 60),
        ] {
            convars.set(PLAYER_EVENT_RATE_LIMIT, value, ConvarKind::Plain);
            assert_eq!(convars.player_event_rate_limit(), expected, "{value}");
        }

        for (value, expected) in [("5", 10), ("60", 60), ("9999", 3600), ("invalid", 30)] {
            convars.set(HEARTBEAT_INTERVAL, value, ConvarKind::Plain);
            assert_eq!(
                convars.heartbeat_interval(),
                Duration::from_secs(expected),
                "{value}"
            );
        }

        convars.set(METRICS_ENABLED, "1", ConvarKind::Plain);
        assert!(convars.metrics_enabled());
        convars.set(ADMIN_UI_ENABLED, "true", ConvarKind::Plain);
        assert!(convars.admin_ui_enabled());
        convars.set(STATE_BAG_STRICT_MODE, "true", ConvarKind::Plain);
        assert!(convars.state_bag_strict_mode());
        convars.set(STATE_BAG_STRICT_MODE, "false", ConvarKind::Plain);
        assert!(!convars.state_bag_strict_mode());
        convars.set(STATE_BAG_STRICT_MODE, "1", ConvarKind::Plain);
        assert!(convars.state_bag_strict_mode());
        convars.set(MASTER_URL, " https://master.example/hb ", ConvarKind::Plain);
        assert_eq!(convars.master_url(), Some("https://master.example/hb"));
        assert_eq!(convars.hitch_warning_ms(), 50);
        for (value, expected) in [("0", 0), ("25", 25), ("999999", 60_000), ("bad", 50)] {
            convars.set(HITCH_WARNING_MS, value, ConvarKind::Plain);
            assert_eq!(convars.hitch_warning_ms(), expected, "{value}");
        }

        for protected in [
            "sv_playerEventRateLimit",
            "sv_metricsEnabled",
            "sv_adminUiEnabled",
            "sv_masterUrl",
            "sv_heartbeatInterval",
            "sv_stateBagStrictMode",
            "sv_proxyIPRanges",
            "sv_prometheusBasicAuthUser",
            "sv_prometheusBasicAuthPassword",
        ] {
            assert!(Convars::is_console_only(protected), "{protected}");
        }
        assert!(convars.check_prometheus_basic_auth(None));

        convars.set(PROMETHEUS_BASIC_AUTH_USER, "prom", ConvarKind::Plain);
        // Half-configured fails closed.
        assert!(!convars.check_prometheus_basic_auth(None));
        assert!(!convars.check_prometheus_basic_auth(Some("Basic cHJvbTo=")));

        convars.set_prometheus_password("s3cr3t");
        assert!(!convars.check_prometheus_basic_auth(None));
        assert!(!convars.check_prometheus_basic_auth(Some("Bearer s3cr3t")));
        assert!(!convars.check_prometheus_basic_auth(Some("Basic d3Jvbmc6d3Jvbmc=")));
        // "prom:s3cr3t" -> cHJvbTpzM2NyM3Q=
        assert!(convars.check_prometheus_basic_auth(Some("Basic cHJvbTpzM2NyM3Q=")));
        assert!(convars.check_prometheus_basic_auth(Some("basic cHJvbTpzM2NyM3Q=")));
    }
}

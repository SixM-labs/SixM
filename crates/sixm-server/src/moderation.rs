//! Persistent admission rules for certificate-verified player licenses.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sixm_core::ScriptError;
use sixm_kvp::KvpStore;
use sixm_net::Fingerprint;

const BANS: &str = "moderation-bans";
const ALLOWLIST: &str = "moderation-allowlist";
const DEFAULT_REASON: &str = "Banned from server";

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Ban {
    pub(crate) reason: String,
    pub(crate) expires_at_ms: Option<u64>,
    pub(crate) author: String,
}

#[derive(Debug)]
pub(crate) struct Moderation {
    store: KvpStore,
    bans: HashMap<Fingerprint, Ban>,
    allowlist: HashSet<Fingerprint>,
}

impl Moderation {
    pub(crate) fn open(path: PathBuf) -> Result<Self, ScriptError> {
        let mut store = KvpStore::new(path);
        store.preload(BANS).map_err(storage_error)?;
        store.preload(ALLOWLIST).map_err(storage_error)?;
        let mut bans = HashMap::new();
        for key in store.keys(BANS, "") {
            let fingerprint = persisted_license(&key)?;
            let bytes = store
                .get(BANS, &key)
                .ok_or_else(|| storage_error("missing ban value"))?;
            let ban: Ban = serde_json::from_slice(&bytes).map_err(storage_error)?;
            bans.insert(fingerprint, ban);
        }
        let mut allowlist = HashSet::new();
        for key in store.keys(ALLOWLIST, "") {
            let fingerprint = persisted_license(&key)?;
            if store.get(ALLOWLIST, &key).as_deref() != Some(b"1") {
                return Err(storage_error("invalid allowlist value"));
            }
            allowlist.insert(fingerprint);
        }
        Ok(Self {
            store,
            bans,
            allowlist,
        })
    }

    pub(crate) fn denial(&self, fingerprint: Fingerprint, allowlist_enabled: bool) -> Option<&str> {
        if let Some(ban) = self.bans.get(&fingerprint)
            && ban.expires_at_ms.is_none_or(|expiry| expiry > unix_ms())
        {
            return Some(&ban.reason);
        }
        if allowlist_enabled && !self.allowlist.contains(&fingerprint) {
            return Some("You are not on the server allowlist");
        }
        None
    }

    pub(crate) fn ban(
        &mut self,
        fingerprint: Fingerprint,
        reason: &str,
        author: &str,
        duration: Option<Duration>,
    ) -> Result<&str, ScriptError> {
        let reason = reason.trim();
        let reason = if reason.is_empty() {
            DEFAULT_REASON
        } else {
            reason
        };
        if reason.len() > 256 || reason.chars().any(char::is_control) {
            return Err(ScriptError::Runtime(
                "ban reason must be at most 256 bytes and contain no control characters".into(),
            ));
        }
        let expires_at_ms = duration
            .map(|d| unix_ms().saturating_add(u64::try_from(d.as_millis()).unwrap_or(u64::MAX)));
        let ban = Ban {
            reason: reason.to_owned(),
            expires_at_ms,
            author: author.to_owned(),
        };
        let value = serde_json::to_vec(&ban).map_err(storage_error)?;
        let key = license_key(fingerprint);
        if !self.store.set(BANS, &key, &value) {
            return Err(storage_error("could not persist ban"));
        }
        self.bans.insert(fingerprint, ban);
        Ok(&self.bans[&fingerprint].reason)
    }

    pub(crate) fn unban(&mut self, fingerprint: Fingerprint) -> bool {
        let existed = self.bans.remove(&fingerprint).is_some();
        self.store.delete(BANS, &license_key(fingerprint));
        existed
    }

    pub(crate) fn allowlist_add(&mut self, fingerprint: Fingerprint) -> Result<bool, ScriptError> {
        if self.allowlist.contains(&fingerprint) {
            return Ok(false);
        }
        if !self.store.set(ALLOWLIST, &license_key(fingerprint), b"1") {
            return Err(storage_error("could not persist allowlist entry"));
        }
        self.allowlist.insert(fingerprint);
        Ok(true)
    }

    pub(crate) fn allowlist_remove(&mut self, fingerprint: Fingerprint) -> bool {
        let existed = self.allowlist.remove(&fingerprint);
        self.store.delete(ALLOWLIST, &license_key(fingerprint));
        existed
    }

    pub(crate) fn active_bans(&self) -> Vec<(Fingerprint, &Ban)> {
        let now = unix_ms();
        let mut active: Vec<_> = self
            .bans
            .iter()
            .filter(|(_, ban)| ban.expires_at_ms.is_none_or(|expiry| expiry > now))
            .map(|(id, ban)| (*id, ban))
            .collect();
        active.sort_by_cached_key(|(id, _)| id.to_string());
        active
    }

    pub(crate) fn allowlist_entries(&self) -> Vec<Fingerprint> {
        let mut entries: Vec<_> = self.allowlist.iter().copied().collect();
        entries.sort_by_cached_key(ToString::to_string);
        entries
    }

    pub(crate) fn flush_due(&mut self, now: Instant) {
        self.store.flush_due(now);
    }

    pub(crate) fn shutdown(&mut self) {
        self.store.shutdown();
    }
}

pub(crate) fn parse_license(value: &str) -> Result<Fingerprint, ScriptError> {
    let raw = if value
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("license:"))
    {
        &value[8..]
    } else {
        value
    };
    raw.parse()
        .map_err(|_| ScriptError::Runtime("invalid license fingerprint".into()))
}

fn persisted_license(key: &str) -> Result<Fingerprint, ScriptError> {
    let fingerprint = parse_license(key)?;
    if key == license_key(fingerprint) {
        Ok(fingerprint)
    } else {
        Err(storage_error("invalid stored license key"))
    }
}

pub(crate) fn license_key(fingerprint: Fingerprint) -> String {
    format!("license:{fingerprint}")
}

fn unix_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

fn storage_error(error: impl std::fmt::Display) -> ScriptError {
    ScriptError::Runtime(format!("moderation storage: {error}"))
}

use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::RwLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const NUM_SHARDS: usize = 64;
const MIN_CACHE_PROMPT_LEN: usize = 1024;
const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(300); // 5 minutes
const LONG_CACHE_TTL: Duration = Duration::from_secs(3600); // 1 hour (DeepSeek / Codex / ChatGPT / Anthropic 1h)
const MAX_ENTRIES_PER_SHARD: usize = 2048;
/// Default cap on persisted entries to keep snapshot files compact.
pub const DEFAULT_SNAPSHOT_MAX_ENTRIES: usize = 4096;

/// Resolve provider-aware prompt cache retention TTL.
///
/// DeepSeek and Codex/ChatGPT retain prefix caches for ~1 hour; Anthropic
/// ephemeral 5m, OpenAI automatic prefix cache, and Gemini default to 5 minutes.
pub fn provider_cache_ttl(provider: &str) -> Duration {
    let lower = provider.to_ascii_lowercase();
    if lower.contains("deepseek") || lower.contains("codex") || lower.contains("chatgpt") {
        LONG_CACHE_TTL
    } else {
        DEFAULT_CACHE_TTL
    }
}

/// Prefix fingerprint computed strictly from the first stable prefix (1536 chars).
/// This ensures subsequent turns in multi-turn dialogues still hit the same prefix fingerprint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PrefixFingerprint(pub u64);

impl PrefixFingerprint {
    pub const PREFIX_LEN: usize = 1536;

    pub fn compute(prompt: &str) -> Option<Self> {
        if prompt.len() < MIN_CACHE_PROMPT_LEN {
            return None;
        }
        let prefix = safe_char_slice(prompt, 0, Self::PREFIX_LEN);
        let mut hasher = DefaultHasher::new();
        prefix.hash(&mut hasher);
        Some(Self(hasher.finish()))
    }

    pub fn as_u64(&self) -> u64 {
        self.0
    }
}

/// 24-byte compact prefix fingerprint (legacy format kept for full exact matches)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CacheFingerprint {
    pub len: u32,
    pub head_hash: u64,
    pub tail_hash: u64,
    pub mid_hash: u64,
}

/// Helper to safely slice string on char boundaries
fn safe_char_slice(s: &str, start_byte: usize, max_len: usize) -> &str {
    if s.is_empty() {
        return "";
    }
    let actual_start = if start_byte >= s.len() {
        s.len()
    } else {
        let mut idx = start_byte;
        while idx > 0 && !s.is_char_boundary(idx) {
            idx -= 1;
        }
        idx
    };

    let target_end = (actual_start + max_len).min(s.len());
    let mut actual_end = target_end;
    while actual_end > actual_start && !s.is_char_boundary(actual_end) {
        actual_end -= 1;
    }

    &s[actual_start..actual_end]
}

impl CacheFingerprint {
    pub fn compute(prompt: &str) -> Option<Self> {
        if prompt.len() < MIN_CACHE_PROMPT_LEN {
            return None;
        }

        let len = prompt.len() as u32;
        let head_slice = safe_char_slice(prompt, 0, 512);
        let tail_start = prompt.len().saturating_sub(512);
        let tail_slice = safe_char_slice(prompt, tail_start, 512);
        let mid_start = prompt.len() / 4;
        let mid_slice = safe_char_slice(prompt, mid_start, 512);

        let mut h1 = DefaultHasher::new();
        head_slice.hash(&mut h1);
        let head_hash = h1.finish();

        let mut h2 = DefaultHasher::new();
        tail_slice.hash(&mut h2);
        let tail_hash = h2.finish();

        let mut h3 = DefaultHasher::new();
        mid_slice.hash(&mut h3);
        let mid_hash = h3.finish();

        Some(Self {
            len,
            head_hash,
            tail_hash,
            mid_hash,
        })
    }
}

#[derive(Debug, Clone)]
struct CacheEntry {
    provider_name: String,
    expires_at: Instant,
}

/// Serializable hot-cache entry for cross-restart prompt-cache affinity persistence.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HotCacheEntrySnapshot {
    pub len: u32,
    pub head_hash: u64,
    pub tail_hash: u64,
    pub mid_hash: u64,
    pub provider_name: String,
    /// Absolute UTC epoch milliseconds when this cache affinity expires.
    pub expires_at_ms: u64,
}

fn current_epoch_ms() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis() as u64)
}

/// 64-shard lock-striped hot cache tracker
#[derive(Debug)]
pub struct HotCacheTracker {
    shards: Vec<RwLock<HashMap<CacheFingerprint, CacheEntry>>>,
}

impl Default for HotCacheTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl HotCacheTracker {
    pub fn new() -> Self {
        let mut shards = Vec::with_capacity(NUM_SHARDS);
        for _ in 0..NUM_SHARDS {
            shards.push(RwLock::new(HashMap::new()));
        }
        Self { shards }
    }

    fn shard_idx(&self, fp: &CacheFingerprint) -> usize {
        if fp.len == 0 && fp.tail_hash == 0 && fp.mid_hash == 0 {
            self.shard_idx_u64(fp.head_hash)
        } else {
            (fp.head_hash ^ fp.tail_hash) as usize % NUM_SHARDS
        }
    }

    fn shard_idx_u64(&self, val: u64) -> usize {
        (val ^ (val >> 32)) as usize % NUM_SHARDS
    }

    /// Record a prompt dispatch to a specific provider using its provider-aware TTL.
    pub fn record_dispatch(&self, prompt: &str, provider: &str) {
        let ttl = provider_cache_ttl(provider);
        self.record_dispatch_with_ttl(prompt, provider, ttl);
    }

    /// Record a prompt dispatch with an explicit cache TTL (clamped to 1s..=1h).
    pub fn record_dispatch_with_ttl(&self, prompt: &str, provider: &str, ttl: Duration) {
        let clamped_ttl = ttl.clamp(Duration::from_secs(1), LONG_CACHE_TTL);
        let now = Instant::now();
        let Some(expires_at) = now.checked_add(clamped_ttl) else {
            return;
        };

        if let Some(pfp) = PrefixFingerprint::compute(prompt) {
            let fp = CacheFingerprint {
                len: 0,
                head_hash: pfp.0,
                tail_hash: 0,
                mid_hash: 0,
            };
            let idx = self.shard_idx_u64(pfp.0);
            if let Ok(mut map) = self.shards[idx].write() {
                if map.len() >= MAX_ENTRIES_PER_SHARD {
                    map.retain(|_, entry| entry.expires_at > now);
                }
                map.insert(
                    fp,
                    CacheEntry {
                        provider_name: provider.to_string(),
                        expires_at,
                    },
                );
            }
        }
        if let Some(fp) = CacheFingerprint::compute(prompt) {
            let idx = self.shard_idx(&fp);
            if let Ok(mut map) = self.shards[idx].write() {
                if map.len() >= MAX_ENTRIES_PER_SHARD {
                    map.retain(|_, entry| entry.expires_at > now);
                }
                map.insert(
                    fp,
                    CacheEntry {
                        provider_name: provider.to_string(),
                        expires_at,
                    },
                );
            }
        }
    }

    /// Probe if a prompt prefix matches a recently used hot provider
    pub fn probe_cached_provider(&self, prompt: &str) -> Option<String> {
        let now = Instant::now();
        // First check prefix fingerprint (matches multi-turn appended conversations)
        if let Some(pfp) = PrefixFingerprint::compute(prompt) {
            let idx = self.shard_idx_u64(pfp.0);
            if let Ok(map) = self.shards[idx].read() {
                let pseudo_fp = CacheFingerprint {
                    len: 0,
                    head_hash: pfp.0,
                    tail_hash: 0,
                    mid_hash: 0,
                };
                if let Some(entry) = map.get(&pseudo_fp) {
                    if entry.expires_at > now {
                        return Some(entry.provider_name.clone());
                    }
                }
            }
        }

        let fp = CacheFingerprint::compute(prompt)?;
        let idx = self.shard_idx(&fp);
        let map = self.shards[idx].read().ok()?;
        if let Some(entry) = map.get(&fp) {
            if entry.expires_at > now {
                return Some(entry.provider_name.clone());
            }
        }
        None
    }

    /// Export active (non-expired) entries for cross-restart persistence,
    /// capped to `max_entries` freshest entries.
    pub fn export_snapshot(&self, max_entries: usize) -> Vec<HotCacheEntrySnapshot> {
        if max_entries == 0 {
            return Vec::new();
        }
        let now = Instant::now();
        let Some(now_ms) = current_epoch_ms() else {
            return Vec::new();
        };
        let mut out = Vec::new();

        for shard in &self.shards {
            if let Ok(map) = shard.read() {
                for (fp, entry) in map.iter() {
                    if let Some(remaining) = entry.expires_at.checked_duration_since(now) {
                        if !remaining.is_zero() {
                            out.push(HotCacheEntrySnapshot {
                                len: fp.len,
                                head_hash: fp.head_hash,
                                tail_hash: fp.tail_hash,
                                mid_hash: fp.mid_hash,
                                provider_name: entry.provider_name.clone(),
                                expires_at_ms: now_ms.saturating_add(remaining.as_millis() as u64),
                            });
                        }
                    }
                }
            }
        }

        // Keep the freshest entries when truncating.
        if out.len() > max_entries {
            out.sort_by(|a, b| b.expires_at_ms.cmp(&a.expires_at_ms));
            out.truncate(max_entries);
        }
        out
    }

    /// Restore non-expired hot-cache entries from a persisted snapshot.
    /// Entries already expired relative to wall clock are ignored.
    pub fn import_snapshot(&self, entries: &[HotCacheEntrySnapshot]) {
        let now = Instant::now();
        let Some(now_ms) = current_epoch_ms() else {
            return;
        };

        for item in entries {
            if item.expires_at_ms <= now_ms || item.provider_name.is_empty() {
                continue;
            }
            let remaining_ms = item.expires_at_ms - now_ms;
            let remaining = Duration::from_millis(remaining_ms).min(LONG_CACHE_TTL);
            let Some(expires_at) = now.checked_add(remaining) else {
                continue;
            };
            let fp = CacheFingerprint {
                len: item.len,
                head_hash: item.head_hash,
                tail_hash: item.tail_hash,
                mid_hash: item.mid_hash,
            };
            let idx = self.shard_idx(&fp);
            if let Ok(mut map) = self.shards[idx].write() {
                if map.len() >= MAX_ENTRIES_PER_SHARD {
                    map.retain(|_, entry| entry.expires_at > now);
                }
                if map.len() < MAX_ENTRIES_PER_SHARD {
                    map.insert(
                        fp,
                        CacheEntry {
                            provider_name: item.provider_name.clone(),
                            expires_at,
                        },
                    );
                }
            }
        }
    }

    /// Cleanup expired entries across all shards
    pub fn cleanup_expired(&self) {
        let now = Instant::now();
        for shard in &self.shards {
            if let Ok(mut map) = shard.write() {
                map.retain(|_, entry| entry.expires_at > now);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_cache_ttl_distinguishes_long_and_default_providers() {
        assert_eq!(provider_cache_ttl("deepseek"), Duration::from_secs(3600));
        assert_eq!(provider_cache_ttl("DeepSeek-Pro"), Duration::from_secs(3600));
        assert_eq!(provider_cache_ttl("codex-sub"), Duration::from_secs(3600));
        assert_eq!(provider_cache_ttl("chatgpt-plus"), Duration::from_secs(3600));
        assert_eq!(provider_cache_ttl("anthropic"), Duration::from_secs(300));
        assert_eq!(provider_cache_ttl("openai"), Duration::from_secs(300));
    }

    #[test]
    fn snapshot_roundtrip_restores_live_and_skips_expired() {
        let prompt = "a".repeat(2048);
        let tracker = HotCacheTracker::new();
        tracker.record_dispatch(&prompt, "deepseek");
        let mut exported = tracker.export_snapshot(128);
        assert!(!exported.is_empty());

        // Inject an already-expired entry to verify import filters it out.
        exported.push(HotCacheEntrySnapshot {
            len: 0,
            head_hash: 999_999,
            tail_hash: 0,
            mid_hash: 0,
            provider_name: "stale-provider".to_string(),
            expires_at_ms: 1,
        });

        let restored = HotCacheTracker::new();
        restored.import_snapshot(&exported);
        assert_eq!(
            restored.probe_cached_provider(&prompt).as_deref(),
            Some("deepseek")
        );
        // Expired entry was not loaded.
        let re_exported = restored.export_snapshot(128);
        assert!(re_exported
            .iter()
            .all(|e| e.provider_name != "stale-provider"));
    }
}

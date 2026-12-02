use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

use crate::error::RkitError;

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Configuration options for the cache
#[derive(Debug, Clone)]
pub struct CacheConfig {
    /// Time-to-live for cache entries in seconds
    pub ttl_seconds: u64,
    /// Maximum number of entries in the cache (None for unlimited)
    pub max_entries: Option<usize>,
    /// Custom cache file path (None for default)
    pub cache_path: Option<PathBuf>,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            ttl_seconds: 24 * 60 * 60, // 24 hours
            max_entries: None,
            cache_path: None,
        }
    }
}

/// Represents errors that can occur in the cache module
#[derive(Debug, Error)]
pub enum CacheError {
    #[error("Failed to acquire lock: {0}")]
    LockError(String),

    #[error("Cache entry expired: {0}")]
    EntryExpired(PathBuf),

    #[error("Invalid cache version: {0}")]
    InvalidVersion(u32),

    #[error("Failed to read/write cache file: {0}")]
    IoError(#[from] std::io::Error),

    #[error("Failed to parse cache: {0}")]
    ParseError(#[from] serde_json::Error),

    #[error("Failed to get system time: {0}")]
    TimeError(String),

    #[error("Failed to create cache directory: {0}")]
    DirectoryError(#[from] RkitError),

    #[error("Cache is full: {0} entries")]
    CacheFull(usize),

    #[error("Invalid cache entry: {0}")]
    InvalidEntryError(String),
}

// Type alias for cache-specific results
type CacheResult<T> = Result<T, CacheError>;

/// Represents a cache entry for a git repository
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct CacheEntry {
    /// The path to the repository
    pub path: PathBuf,
    /// Last modification time of the repository
    pub last_modified: u64,
    /// Last time the cache entry was validated
    pub last_checked: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct CacheData {
    entries: HashMap<PathBuf, CacheEntry>,
    #[serde(default)]
    scans: Vec<ScanCacheRecord>,
    version: u32,
}

#[derive(Debug, Serialize, Deserialize)]
struct ScanCacheRecord {
    key: ScanCacheKey,
    entry: ScanCacheEntry,
}

#[derive(Serialize)]
struct CacheDataRef<'a> {
    entries: &'a HashMap<PathBuf, CacheEntry>,
    scans: Vec<ScanCacheRecordRef<'a>>,
    version: u32,
}

#[derive(Serialize)]
struct ScanCacheRecordRef<'a> {
    key: &'a ScanCacheKey,
    entry: &'a ScanCacheEntry,
}

#[derive(Debug, Default)]
struct CacheState {
    entries: HashMap<PathBuf, CacheEntry>,
    scans: HashMap<ScanCacheKey, ScanCacheEntry>,
}

/// Stable cache key for a repository scan.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, Hash)]
pub struct ScanCacheKey {
    pub root: PathBuf,
    pub max_depth: Option<usize>,
    pub follow_links: bool,
    pub same_file_system: bool,
    pub max_repos: Option<usize>,
    pub stop_at_git: bool,
}

/// Cached result for a repository scan.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ScanCacheEntry {
    pub repos: Vec<PathBuf>,
    pub last_checked: u64,
}

pub struct Cache {
    state: RwLock<CacheState>,
    cache_path: PathBuf,
    pub config: CacheConfig,
}

impl Cache {
    pub fn new() -> Self {
        Self::with_config(CacheConfig::default())
    }

    pub fn with_config(config: CacheConfig) -> Self {
        let cache_path = config
            .cache_path
            .clone()
            .unwrap_or_else(|| match get_cache_path() {
                Ok(path) => path,
                Err(e) => {
                    log::warn!("Failed to get cache path: {e}");
                    let temp_path = env::temp_dir().join("rkit").join("cache.json");
                    if let Err(e) = validate_cache_path(&temp_path) {
                        log::error!("Failed to validate temp cache path: {e}");
                    }
                    temp_path
                }
            });

        let state = match load_cache(&cache_path) {
            Ok(state) => state,
            Err(e) => {
                log::warn!("Failed to load cache: {e}");
                CacheState::default()
            }
        };
        Self {
            state: RwLock::new(state),
            cache_path,
            config,
        }
    }

    pub fn get(&self, path: &Path) -> Option<CacheEntry> {
        let now = get_current_time().ok()?;
        // Try read lock first to avoid write contention
        {
            let state = self.state.read().ok()?;
            if let Some(entry) = state.entries.get(path) {
                if Self::validate_entry_at(entry, self.config.ttl_seconds, now) {
                    return Some(entry.clone());
                }
            } else {
                return None;
            }
        }

        // Entry exists but appeared invalid — re-check under write lock to avoid TOCTOU race
        let mut state = self.state.write().ok()?;
        let now = get_current_time().ok()?;
        if let Some(entry) = state.entries.get(path) {
            if Self::validate_entry_at(entry, self.config.ttl_seconds, now) {
                return Some(entry.clone());
            }
            state.entries.remove(path);
            state
                .scans
                .retain(|_, scan| !scan.repos.iter().any(|repo| repo == path));
            let _ = self.save_with_state(&state);
        }
        None
    }

    pub fn insert(&self, path: PathBuf, entry: CacheEntry) -> CacheResult<()> {
        // Validate entry before insertion
        if !Self::validate_entry(&entry, self.config.ttl_seconds) {
            return Err(CacheError::InvalidEntryError(format!(
                "Invalid cache entry for path: {}",
                path.display()
            )));
        }

        let mut state = self
            .state
            .write()
            .map_err(|_| CacheError::LockError("Failed to acquire cache write lock".to_string()))?;

        // Check if we need to enforce max entries (allow updating existing keys)
        if let Some(max_entries) = self.config.max_entries
            && !state.entries.contains_key(&path)
            && state.entries.len() >= max_entries
        {
            return Err(CacheError::CacheFull(max_entries));
        }

        log::debug!("Inserting cache entry for path: {}", path.display());
        state.entries.insert(path, entry);
        log::debug!("Current cache size: {} entries", state.entries.len());

        // Save without acquiring another lock
        self.save_with_state(&state)?;
        Ok(())
    }

    pub fn validate_and_update(&self) -> CacheResult<()> {
        let now = get_current_time()?;
        let mut state = self
            .state
            .write()
            .map_err(|_| CacheError::LockError("Failed to acquire cache write lock".to_string()))?;

        let entries_before = state.entries.len();
        let scans_before = state.scans.len();
        let ttl_seconds = self.config.ttl_seconds;

        // Use retain for in-place filtering
        state.entries.retain(|path, entry| {
            let is_valid = Self::validate_entry_at(entry, ttl_seconds, now);
            if !is_valid {
                log::debug!("Removing invalid cache entry: {}", path.display());
            }
            is_valid
        });
        let valid_paths: HashSet<PathBuf> = state.entries.keys().cloned().collect();
        state.scans.retain(|_, scan| {
            Self::validate_scan_entry_at(scan, ttl_seconds, now)
                && scan.repos.iter().all(|path| valid_paths.contains(path))
        });

        // Only write to disk if anything actually changed
        if state.entries.len() != entries_before || state.scans.len() != scans_before {
            self.save_with_state(&state)?;
        }

        Ok(())
    }

    /// Validates multiple paths in a single operation
    /// Returns a vector of paths that have valid cache entries
    pub fn validate_entries(&self, paths: &[PathBuf]) -> CacheResult<Vec<PathBuf>> {
        let now = get_current_time()?;
        let state = self
            .state
            .read()
            .map_err(|_| CacheError::LockError("Failed to acquire cache read lock".to_string()))?;

        Ok(paths
            .iter()
            .filter(|path| {
                state
                    .entries
                    .get(*path)
                    .map(|entry| Self::validate_entry_at(entry, self.config.ttl_seconds, now))
                    .unwrap_or(false)
            })
            .cloned()
            .collect())
    }

    /// Returns a valid cached repository scan, if one exists for the exact scan options.
    pub fn get_scan(&self, key: &ScanCacheKey) -> Option<Vec<PathBuf>> {
        let now = get_current_time().ok()?;
        {
            let state = self.state.read().ok()?;
            if let Some(scan) = state.scans.get(key) {
                if Self::validate_scan_entry_at(scan, self.config.ttl_seconds, now)
                    && scan.repos.iter().all(|path| {
                        state
                            .entries
                            .get(path)
                            .map(|entry| {
                                Self::validate_entry_at(entry, self.config.ttl_seconds, now)
                            })
                            .unwrap_or(false)
                    })
                {
                    return Some(scan.repos.clone());
                }
            } else {
                return None;
            }
        }

        // Re-check under write lock to avoid TOCTOU eviction of a concurrent fresh scan
        let mut state = self.state.write().ok()?;
        let now = get_current_time().ok()?;
        if let Some(scan) = state.scans.get(key) {
            if Self::validate_scan_entry_at(scan, self.config.ttl_seconds, now)
                && scan.repos.iter().all(|path| {
                    state
                        .entries
                        .get(path)
                        .map(|entry| Self::validate_entry_at(entry, self.config.ttl_seconds, now))
                        .unwrap_or(false)
                })
            {
                return Some(scan.repos.clone());
            }
            state.scans.remove(key);
            let _ = self.save_with_state(&state);
        }
        None
    }

    /// Stores an exact repository scan result and the discovered repositories.
    pub fn update_scan_and_save(&self, key: ScanCacheKey, repos: &[PathBuf]) -> CacheResult<()> {
        let now = get_current_time()?;
        let mut state = self
            .state
            .write()
            .map_err(|_| CacheError::LockError("Failed to acquire cache write lock".to_string()))?;

        for path in repos {
            if let Some(max_entries) = self.config.max_entries
                && !state.entries.contains_key(path)
                && state.entries.len() >= max_entries
            {
                break;
            }
            state.entries.insert(path.clone(), Self::update_entry(path));
        }
        state.scans.insert(
            key,
            ScanCacheEntry {
                repos: repos.to_vec(),
                last_checked: now,
            },
        );

        self.save_with_state(&state)
    }

    /// Removes cached scan results whose root contains the changed path.
    pub fn invalidate_scans_for_path(&self, changed_path: &Path) -> CacheResult<()> {
        let mut state = self
            .state
            .write()
            .map_err(|_| CacheError::LockError("Failed to acquire cache write lock".to_string()))?;

        let before = state.scans.len();
        state
            .scans
            .retain(|key, _| !changed_path.starts_with(&key.root));
        if state.scans.len() != before {
            self.save_with_state(&state)?;
        }
        Ok(())
    }

    /// Updates a repository entry and invalidates affected scan caches in a single atomic save.
    pub fn update_and_invalidate_scans(&self, path: &Path) -> CacheResult<()> {
        let entry = Self::update_entry(path);
        if !Self::validate_entry(&entry, self.config.ttl_seconds) {
            return Err(CacheError::InvalidEntryError(format!(
                "Invalid cache entry for path: {}",
                path.display()
            )));
        }

        let mut state = self
            .state
            .write()
            .map_err(|_| CacheError::LockError("Failed to acquire cache write lock".to_string()))?;

        if let Some(max_entries) = self.config.max_entries
            && !state.entries.contains_key(path)
            && state.entries.len() >= max_entries
        {
            return Err(CacheError::CacheFull(max_entries));
        }

        state.entries.insert(path.to_path_buf(), entry);
        state.scans.retain(|key, _| !path.starts_with(&key.root));
        self.save_with_state(&state)
    }

    pub fn save(&self) -> CacheResult<()> {
        let state = self
            .state
            .read()
            .map_err(|_| CacheError::LockError("Failed to acquire cache read lock".to_string()))?;

        self.save_with_state(&state)
    }

    fn save_with_state(&self, state: &CacheState) -> CacheResult<()> {
        if let Some(parent) = self.cache_path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                CacheError::DirectoryError(RkitError::DirectoryCreationError {
                    path: parent.to_path_buf(),
                    source: e,
                })
            })?;
        }

        let cache_data = CacheDataRef {
            entries: &state.entries,
            scans: state
                .scans
                .iter()
                .map(|(key, entry)| ScanCacheRecordRef { key, entry })
                .collect(),
            version: 2,
        };

        log::debug!("Saving cache to: {}", self.cache_path.display());
        log::debug!("Cache entries to save: {}", state.entries.len());

        // Create a process-unique temporary file for atomic write
        let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp_name = format!(
            "{}.{}.{}.tmp",
            self.cache_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("cache"),
            std::process::id(),
            seq
        );
        let temp_path = self.cache_path.with_file_name(temp_name);
        let json = serde_json::to_string(&cache_data)?;

        // Write exclusively to a brand-new temp file (O_EXCL) to prevent symlink clobbering.
        // Only remove `temp_path` if we actually created it.
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)?;
        if let Err(e) = file.write_all(json.as_bytes()) {
            drop(file);
            let _ = fs::remove_file(&temp_path);
            return Err(CacheError::IoError(e));
        }
        drop(file);

        // Atomic rename
        if let Err(e) = fs::rename(&temp_path, &self.cache_path) {
            // Clean up temp file on error
            let _ = fs::remove_file(&temp_path);
            return Err(CacheError::IoError(e));
        }

        Ok(())
    }

    fn validate_scan_entry_at(entry: &ScanCacheEntry, ttl_seconds: u64, now: u64) -> bool {
        now.saturating_sub(entry.last_checked) <= ttl_seconds
    }

    fn validate_entry_at(entry: &CacheEntry, ttl_seconds: u64, now: u64) -> bool {
        // Check if the entry has expired
        if now.saturating_sub(entry.last_checked) > ttl_seconds {
            log::debug!("Cache entry expired for path: {}", entry.path.display());
            return false;
        }

        // Single stat syscall: if `<repo>/.git` exists, `<repo>` also exists
        let is_git_repo = entry.path.join(".git").exists();
        if !is_git_repo {
            log::debug!(
                "Cache entry is missing or not a git repository: {}",
                entry.path.display()
            );
        }

        is_git_repo
    }

    pub fn validate_entry(entry: &CacheEntry, ttl_seconds: u64) -> bool {
        let now = match get_current_time() {
            Ok(time) => time,
            Err(e) => {
                log::error!("Failed to get current time: {e}");
                return false;
            }
        };

        Self::validate_entry_at(entry, ttl_seconds, now)
    }

    pub fn update_entry(path: &Path) -> CacheEntry {
        let now = get_current_time().unwrap_or_else(|e| {
            log::error!("Failed to get current time: {e}");
            0
        });

        let metadata = fs::metadata(path).ok();
        let last_modified = metadata
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(now);

        CacheEntry {
            path: path.to_path_buf(),
            last_modified,
            last_checked: now,
        }
    }

    /// Updates an existing entry and saves it to the cache
    pub fn update_and_save(&self, path: &Path) -> CacheResult<()> {
        log::debug!(
            "Updating and saving cache entry for path: {}",
            path.display()
        );
        let entry = Self::update_entry(path);
        self.insert(path.to_path_buf(), entry)
    }

    /// Updates multiple entries and saves them to the cache
    pub fn update_and_save_many(&self, paths: &[PathBuf]) -> CacheResult<()> {
        log::debug!("Updating and saving {} cache entries", paths.len());
        let mut state = self
            .state
            .write()
            .map_err(|_| CacheError::LockError("Failed to acquire cache write lock".to_string()))?;

        for path in paths {
            let entry = Self::update_entry(path);
            state.entries.insert(path.clone(), entry);
        }

        self.save_with_state(&state)
    }

    /// Get the TTL in seconds for cache entries
    pub fn ttl_seconds(&self) -> u64 {
        self.config.ttl_seconds
    }
}

impl Default for Cache {
    fn default() -> Self {
        Self::new()
    }
}

fn get_current_time() -> CacheResult<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| CacheError::TimeError(format!("Failed to get system time: {e}")))
        .map(|d| d.as_secs())
}

/// Validates a cache path and ensures its parent directory exists
fn validate_cache_path(path: &Path) -> CacheResult<()> {
    // Check if path is absolute
    if !path.is_absolute() {
        return Err(CacheError::DirectoryError(RkitError::ConfigError(format!(
            "Cache path must be absolute: {}",
            path.display()
        ))));
    }

    // Check for path traversal attempts using component inspection
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(CacheError::DirectoryError(RkitError::ConfigError(
            "Path traversal detected in cache path".to_string(),
        )));
    }

    if let Some(parent) = path.parent() {
        if !parent.exists() {
            log::debug!("Creating cache directory: {}", parent.display());
            fs::create_dir_all(parent).map_err(|e| {
                CacheError::DirectoryError(RkitError::DirectoryCreationError {
                    path: parent.to_path_buf(),
                    source: e,
                })
            })?;
        }

        // Verify directory permissions
        if !parent.is_dir() {
            return Err(CacheError::DirectoryError(RkitError::ConfigError(format!(
                "Cache parent path exists but is not a directory: {}",
                parent.display()
            ))));
        }

        // Check if we have write permissions
        if let Err(e) = fs::metadata(parent) {
            return Err(CacheError::DirectoryError(RkitError::ConfigError(format!(
                "Cannot access cache directory: {e}"
            ))));
        }
    }

    if path.exists() && !path.is_file() {
        return Err(CacheError::DirectoryError(RkitError::ConfigError(format!(
            "Cache path exists but is not a file: {}",
            path.display()
        ))));
    }

    Ok(())
}

/// Gets the platform-specific cache path
fn get_cache_path() -> CacheResult<PathBuf> {
    let config_dir = if cfg!(windows) {
        dirs::config_dir().ok_or_else(|| {
            CacheError::DirectoryError(RkitError::ConfigError(
                "Failed to get Windows config directory".to_string(),
            ))
        })?
    } else {
        let home = dirs::home_dir().ok_or_else(|| {
            CacheError::DirectoryError(RkitError::ConfigError(
                "Failed to get home directory".to_string(),
            ))
        })?;
        home.join(".config")
    };

    let cache_path = config_dir.join("rkit").join("cache.json");

    // Log the cache path for debugging
    log::debug!("Using cache path: {}", cache_path.display());

    validate_cache_path(&cache_path)?;
    Ok(cache_path)
}

fn load_cache(cache_path: &Path) -> CacheResult<CacheState> {
    if !cache_path.exists() {
        return Ok(CacheState::default());
    }

    let contents = fs::read_to_string(cache_path)?;
    match serde_json::from_str::<CacheData>(&contents) {
        Ok(data) if data.version == 1 || data.version == 2 => Ok(CacheState {
            entries: data.entries,
            scans: data
                .scans
                .into_iter()
                .map(|record| (record.key, record.entry))
                .collect(),
        }),
        Ok(data) => {
            log::warn!("Invalid cache version: {}", data.version);
            Err(CacheError::InvalidVersion(data.version))
        }
        Err(e) => {
            log::warn!("Failed to parse cache file: {e}");
            Err(CacheError::ParseError(e))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn create_git_repo(path: &Path) {
        fs::create_dir_all(path.join(".git")).unwrap();
    }

    fn scan_key(root: &Path) -> ScanCacheKey {
        ScanCacheKey {
            root: root.to_path_buf(),
            max_depth: Some(4),
            follow_links: false,
            same_file_system: true,
            max_repos: None,
            stop_at_git: true,
        }
    }

    #[test]
    fn test_scan_cache_returns_exact_scan_result() {
        let dir = tempdir().unwrap();
        let repo = dir.path().join("repo");
        create_git_repo(&repo);
        let cache = Cache::with_config(CacheConfig {
            cache_path: Some(dir.path().join("cache.json")),
            ..Default::default()
        });
        let key = scan_key(dir.path());

        cache
            .update_scan_and_save(key.clone(), std::slice::from_ref(&repo))
            .unwrap();

        assert_eq!(cache.get_scan(&key), Some(vec![repo]));
    }

    #[test]
    fn test_scan_cache_is_invalidated_when_repo_disappears() {
        let dir = tempdir().unwrap();
        let repo = dir.path().join("repo");
        create_git_repo(&repo);
        let cache = Cache::with_config(CacheConfig {
            cache_path: Some(dir.path().join("cache.json")),
            ..Default::default()
        });
        let key = scan_key(dir.path());
        cache
            .update_scan_and_save(key.clone(), std::slice::from_ref(&repo))
            .unwrap();

        fs::remove_dir_all(&repo).unwrap();

        assert_eq!(cache.get_scan(&key), None);
    }

    #[test]
    fn test_update_and_invalidate_scans_removes_matching_root() {
        let dir = tempdir().unwrap();
        let repo1 = dir.path().join("repo1");
        let repo2 = dir.path().join("repo2");
        create_git_repo(&repo1);
        create_git_repo(&repo2);

        let cache = Cache::with_config(CacheConfig {
            cache_path: Some(dir.path().join("cache.json")),
            ..Default::default()
        });
        let key = scan_key(dir.path());
        cache
            .update_scan_and_save(key.clone(), std::slice::from_ref(&repo1))
            .unwrap();

        cache.update_and_invalidate_scans(&repo2).unwrap();

        assert_eq!(cache.get_scan(&key), None);
        assert!(cache.get(&repo2).is_some());
    }

    #[test]
    fn test_insert_allows_updating_existing_key_at_max_entries() {
        let dir = tempdir().unwrap();
        let repo1 = dir.path().join("repo1");
        let repo2 = dir.path().join("repo2");
        create_git_repo(&repo1);
        create_git_repo(&repo2);

        let cache = Cache::with_config(CacheConfig {
            cache_path: Some(dir.path().join("cache.json")),
            max_entries: Some(1),
            ..Default::default()
        });

        cache.update_and_save(&repo1).unwrap();
        // Updating existing key should succeed even at capacity
        cache.update_and_save(&repo1).unwrap();
        // Inserting a second distinct key should fail with CacheFull
        assert!(matches!(
            cache.update_and_save(&repo2),
            Err(CacheError::CacheFull(1))
        ));
    }

    #[test]
    fn test_load_v1_cache_format() {
        let dir = tempdir().unwrap();
        let repo = dir.path().join("repo");
        create_git_repo(&repo);
        let cache_path = dir.path().join("cache.json");
        let now = get_current_time().unwrap();
        let v1_json = serde_json::json!({
            "entries": {
                repo.to_string_lossy().to_string(): {
                    "path": repo,
                    "last_modified": now,
                    "last_checked": now
                }
            },
            "version": 1
        });
        fs::write(&cache_path, v1_json.to_string()).unwrap();

        let cache = Cache::with_config(CacheConfig {
            cache_path: Some(cache_path),
            ..Default::default()
        });
        assert!(cache.get(&repo).is_some());
    }
}

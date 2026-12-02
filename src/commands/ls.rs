use ignore::{WalkBuilder, WalkState};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

use crate::CACHE;
use crate::cache::{Cache, CacheError, ScanCacheKey};
use crate::error::{RkitError, RkitResult};

pub const DEFAULT_MAX_DEPTH: usize = 10;

#[derive(Debug)]
struct PerformanceMetrics {
    total_duration: Duration,
    repo_count: usize,
    scanned_dirs: usize,
}

#[derive(Debug, Clone)]
pub struct WalkerConfig {
    pub max_depth: Option<usize>,
    pub follow_links: bool,
    pub same_file_system: bool,
    pub threads: usize,
    pub max_repos: Option<usize>,
    pub stop_at_git: bool,
    pub use_cache: bool,
}

impl Default for WalkerConfig {
    fn default() -> Self {
        Self {
            max_depth: Some(DEFAULT_MAX_DEPTH),
            follow_links: false,
            same_file_system: true,
            threads: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1),
            max_repos: None,
            stop_at_git: true,
            use_cache: true,
        }
    }
}

struct ThreadRepos {
    local: Vec<PathBuf>,
    shared: Arc<Mutex<Vec<PathBuf>>>,
}

impl Drop for ThreadRepos {
    fn drop(&mut self) {
        if !self.local.is_empty()
            && let Ok(mut repos) = self.shared.lock()
        {
            repos.append(&mut self.local);
        }
    }
}

pub fn list_repos(project_root: &Path, full: bool, config: Option<WalkerConfig>) -> RkitResult<()> {
    let stdout = io::stdout();
    let mut writer = BufWriter::new(stdout.lock());
    list_repos_with_cache(project_root, full, config, &CACHE, &mut writer)
}

pub fn list_repos_with_cache(
    project_root: &Path,
    full: bool,
    config: Option<WalkerConfig>,
    cache: &Cache,
    writer: &mut impl Write,
) -> RkitResult<()> {
    let config = config.unwrap_or_default();
    if config.max_repos == Some(0) {
        return Ok(());
    }
    let start = Instant::now();
    let cache_key = ScanCacheKey {
        root: project_root.to_path_buf(),
        max_depth: config.max_depth,
        follow_links: config.follow_links,
        same_file_system: config.same_file_system,
        max_repos: config.max_repos,
        stop_at_git: config.stop_at_git,
    };

    if config.use_cache
        && let Some(cached_repos) = cache.get_scan(&cache_key)
    {
        for path in cached_repos {
            write_repo_path(writer, project_root, &path, full)?;
        }
        writer.flush().map_err(RkitError::IoError)?;
        return Ok(());
    }

    // Build parallel walker using configured threads
    let walker = WalkBuilder::new(project_root)
        .max_depth(config.max_depth)
        .follow_links(config.follow_links)
        .same_file_system(config.same_file_system)
        .threads(config.threads)
        .git_ignore(false)
        .ignore(false)
        .parents(false)
        .build_parallel();

    let repo_count = Arc::new(AtomicUsize::new(0));
    let scanned_dirs = Arc::new(AtomicUsize::new(0));
    let discovered_repos = Arc::new(Mutex::new(Vec::new()));

    walker.run(|| {
        let repo_count = Arc::clone(&repo_count);
        let scanned_dirs = Arc::clone(&scanned_dirs);
        let mut thread_repos = ThreadRepos {
            local: Vec::new(),
            shared: Arc::clone(&discovered_repos),
        };
        Box::new(move |result| {
            scanned_dirs.fetch_add(1, Ordering::Relaxed);
            match result {
                Ok(entry) => {
                    // Only check for .git if this entry is a directory
                    if entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                        // Single stat syscall instead of read_dir + iterate
                        if is_git_repository(entry.path()) {
                            let prev = repo_count.fetch_add(1, Ordering::Relaxed);
                            thread_repos.local.push(entry.path().to_path_buf());

                            if let Some(max_repos) = config.max_repos
                                && prev + 1 >= max_repos
                            {
                                log::info!("Reached maximum number of repositories ({max_repos})");
                                return WalkState::Quit;
                            }

                            if config.stop_at_git {
                                return WalkState::Skip;
                            }
                        }
                    }
                }
                Err(e) => log::error!("Error walking directory: {e}"),
            }
            WalkState::Continue
        })
    });

    let scanned_dirs = scanned_dirs.load(Ordering::Relaxed);
    let mut discovered_repos = match Arc::try_unwrap(discovered_repos) {
        Ok(mutex) => mutex.into_inner().unwrap_or_default(),
        Err(arc) => arc.lock().map(|g| g.clone()).unwrap_or_default(),
    };
    discovered_repos.sort();
    discovered_repos.dedup();
    if let Some(max_repos) = config.max_repos {
        discovered_repos.truncate(max_repos);
    }
    let repo_count = discovered_repos.len();

    for path in &discovered_repos {
        write_repo_path(writer, project_root, path, full)?;
    }

    // Flush writer to ensure all output is written
    writer.flush().map_err(RkitError::IoError)?;

    // Cache all discovered repositories
    if !discovered_repos.is_empty()
        && let Err(e) = cache.update_scan_and_save(cache_key, &discovered_repos)
    {
        match e {
            CacheError::LockError(msg) => log::warn!("Failed to acquire cache lock: {msg}"),
            CacheError::DirectoryError(e) => {
                log::warn!("Failed to access cache directory: {e}")
            }
            CacheError::IoError(e) => log::warn!("Failed to write cache: {e}"),
            e => log::warn!("Failed to save discovered repositories to cache: {e}"),
        }
    }

    let metrics = PerformanceMetrics {
        total_duration: start.elapsed(),
        repo_count,
        scanned_dirs,
    };

    log::info!(
        "Scanned {} directories, found {} repositories in {:?}",
        metrics.scanned_dirs,
        metrics.repo_count,
        metrics.total_duration
    );

    Ok(())
}

fn is_git_repository(path: &Path) -> bool {
    path.join(".git").exists()
}

fn write_repo_path(
    writer: &mut impl Write,
    project_root: &Path,
    path: &Path,
    full: bool,
) -> RkitResult<()> {
    if full {
        writeln!(writer, "{}", path.display()).map_err(RkitError::IoError)?;
    } else if let Ok(relative_path) = path.strip_prefix(project_root) {
        if relative_path.as_os_str().is_empty() {
            writeln!(writer, ".").map_err(RkitError::IoError)?;
        } else {
            writeln!(writer, "{}", relative_path.display()).map_err(RkitError::IoError)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::CacheConfig;
    use std::fs;
    use std::path::Path;
    use tempfile::tempdir;

    fn create_git_repo(path: &Path) {
        fs::create_dir_all(path.join(".git")).unwrap();
    }

    fn test_cache(dir: &Path) -> Cache {
        Cache::with_config(CacheConfig {
            cache_path: Some(dir.join("cache.json")),
            ..Default::default()
        })
    }

    fn run_ls(root: &Path, full: bool, config: Option<WalkerConfig>, cache: &Cache) -> Vec<String> {
        let mut buf = Vec::new();
        list_repos_with_cache(root, full, config, cache, &mut buf).unwrap();
        String::from_utf8(buf)
            .unwrap()
            .lines()
            .map(String::from)
            .collect()
    }

    #[test]
    fn test_list_repos_relative() {
        let dir = tempdir().unwrap();
        let cache_dir = tempdir().unwrap();
        let cache = test_cache(cache_dir.path());
        create_git_repo(&dir.path().join("repo1"));
        create_git_repo(&dir.path().join("repo2"));

        let lines = run_ls(dir.path(), false, None, &cache);
        assert_eq!(lines, vec!["repo1", "repo2"]);
    }

    #[test]
    fn test_list_repos_full() {
        let dir = tempdir().unwrap();
        let cache_dir = tempdir().unwrap();
        let cache = test_cache(cache_dir.path());
        let repo1 = dir.path().join("repo1");
        let repo2 = dir.path().join("repo2");
        create_git_repo(&repo1);
        create_git_repo(&repo2);

        let lines = run_ls(dir.path(), true, None, &cache);
        assert_eq!(
            lines,
            vec![
                repo1.to_string_lossy().to_string(),
                repo2.to_string_lossy().to_string(),
            ]
        );
    }

    #[test]
    fn test_list_repos_with_max_repos_config() {
        let dir = tempdir().unwrap();
        let cache_dir = tempdir().unwrap();
        let cache = test_cache(cache_dir.path());
        create_git_repo(&dir.path().join("repo1"));
        create_git_repo(&dir.path().join("repo2"));

        let config = WalkerConfig {
            max_repos: Some(1),
            ..Default::default()
        };

        let lines = run_ls(dir.path(), false, Some(config), &cache);
        assert_eq!(lines.len(), 1);

        let zero_config = WalkerConfig {
            max_repos: Some(0),
            ..Default::default()
        };
        let zero_lines = run_ls(dir.path(), false, Some(zero_config), &cache);
        assert!(zero_lines.is_empty());
    }

    #[test]
    fn test_list_repos_when_project_root_is_git_repo() {
        let dir = tempdir().unwrap();
        let cache_dir = tempdir().unwrap();
        let cache = test_cache(cache_dir.path());
        create_git_repo(dir.path());

        let lines = run_ls(dir.path(), false, None, &cache);
        assert_eq!(lines, vec!["."]);
    }

    #[test]
    fn test_list_repos_with_depth_config() {
        let dir = tempdir().unwrap();
        let cache_dir = tempdir().unwrap();
        let cache = test_cache(cache_dir.path());
        let repo1 = dir.path().join("level1").join("repo1");
        let repo2 = dir.path().join("level1").join("level2").join("repo2");
        create_git_repo(&repo1);
        create_git_repo(&repo2);

        let config = WalkerConfig {
            max_depth: Some(2), // Should find repo1 but not repo2
            ..Default::default()
        };

        let lines = run_ls(dir.path(), false, Some(config), &cache);
        assert_eq!(
            lines,
            vec![
                Path::new("level1")
                    .join("repo1")
                    .to_string_lossy()
                    .to_string()
            ]
        );
    }

    #[test]
    fn test_list_repos_with_threads_config() {
        let dir = tempdir().unwrap();
        let cache_dir = tempdir().unwrap();
        let cache = test_cache(cache_dir.path());
        create_git_repo(&dir.path().join("repo1"));

        let config = WalkerConfig {
            threads: 1,
            ..Default::default()
        };

        let lines = run_ls(dir.path(), false, Some(config), &cache);
        assert_eq!(lines, vec!["repo1"]);
    }

    #[test]
    fn test_list_repos_no_git_repos() {
        let dir = tempdir().unwrap();
        let cache_dir = tempdir().unwrap();
        let cache = test_cache(cache_dir.path());
        fs::create_dir_all(dir.path().join("not_a_repo")).unwrap();
        fs::create_dir_all(dir.path().join("also_not_a_repo")).unwrap();

        let lines = run_ls(dir.path(), false, None, &cache);
        assert!(lines.is_empty());
    }

    #[test]
    fn test_list_repos_no_cache_discovers_new_repo() {
        let dir = tempdir().unwrap();
        let cache_dir = tempdir().unwrap();
        let cache = test_cache(cache_dir.path());
        create_git_repo(&dir.path().join("repo1"));

        // Populate scan cache
        let initial = run_ls(dir.path(), false, None, &cache);
        assert_eq!(initial, vec!["repo1"]);

        // Add a new repo outside rkit clone
        create_git_repo(&dir.path().join("repo2"));

        // Cached scan still returns repo1; --no-cache discovers repo2 and refreshes cache
        let cached = run_ls(dir.path(), false, None, &cache);
        assert_eq!(cached, vec!["repo1"]);

        let fresh = run_ls(
            dir.path(),
            false,
            Some(WalkerConfig {
                use_cache: false,
                ..Default::default()
            }),
            &cache,
        );
        assert_eq!(fresh, vec!["repo1", "repo2"]);

        let refreshed_cached = run_ls(dir.path(), false, None, &cache);
        assert_eq!(refreshed_cached, vec!["repo1", "repo2"]);
    }

    #[test]
    fn test_walker_config_default() {
        let config = WalkerConfig::default();
        assert_eq!(config.max_depth, Some(DEFAULT_MAX_DEPTH));
        assert!(!config.follow_links);
        assert!(config.same_file_system);
        assert!(config.threads > 0);
        assert_eq!(config.max_repos, None);
        assert!(config.stop_at_git);
        assert!(config.use_cache);
    }
}

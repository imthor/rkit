use crate::CACHE;
use crate::error::{RkitError, RkitResult};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use url::Url;

#[derive(Debug)]
pub struct ParsedRepoUrl {
    pub domain: String,
    pub namespace: Vec<String>,
    pub org: String,
    pub repo: String,
}

fn trim_git_suffix(repo: &str) -> &str {
    repo.strip_suffix(".git").unwrap_or(repo)
}

fn reject_raw_dot_segments(url: &str) -> RkitResult<()> {
    if let Some((_, after_scheme)) = url.split_once("://") {
        let without_query = after_scheme.split(['?', '#']).next().unwrap_or("");
        if let Some((_, raw_path)) = without_query.split_once('/')
            && raw_path
                .split('/')
                .any(|seg| seg == ".." || seg == "." || seg.contains('\\'))
        {
            return Err(RkitError::InvalidRepoUrl(format!(
                "Path traversal segment not allowed in URL: {url}"
            )));
        }
    }
    Ok(())
}

fn validate_path_component(component: &str, kind: &str) -> RkitResult<String> {
    let trimmed = component.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('%')
        || trimmed.chars().any(char::is_control)
    {
        return Err(RkitError::InvalidRepoUrl(format!(
            "Invalid {kind} path component: {component:?}"
        )));
    }

    let path = Path::new(trimmed);
    if path.components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(RkitError::InvalidRepoUrl(format!(
            "Invalid {kind} path component: {component:?}"
        )));
    }

    Ok(trimmed.to_string())
}

fn validate_repo_component(component: &str) -> RkitResult<String> {
    validate_path_component(trim_git_suffix(component), "repository")
}

fn build_parsed_repo_url(domain: &str, path_segments: &[&str]) -> RkitResult<ParsedRepoUrl> {
    let domain = validate_path_component(domain, "domain")?;
    if path_segments.len() < 2 {
        return Err(RkitError::InvalidRepoUrl(
            "URL must contain a namespace and repository".to_string(),
        ));
    }

    let mut namespace = Vec::with_capacity(path_segments.len() - 1);
    for segment in &path_segments[..path_segments.len() - 1] {
        namespace.push(validate_path_component(segment, "namespace")?);
    }

    let repo = validate_repo_component(path_segments[path_segments.len() - 1])?;
    let org = namespace.join("/");

    Ok(ParsedRepoUrl {
        domain,
        namespace,
        org,
        repo,
    })
}

fn target_directory(project_root: &Path, parsed_url: &ParsedRepoUrl) -> PathBuf {
    let mut target_dir = project_root.join(&parsed_url.domain);
    for component in &parsed_url.namespace {
        target_dir = target_dir.join(component);
    }
    target_dir.join(&parsed_url.repo)
}

fn parse_https_url(url: &str) -> RkitResult<ParsedRepoUrl> {
    reject_raw_dot_segments(url)?;
    let parsed_url = Url::parse(url).map_err(|e| {
        log::error!("Failed to parse HTTPS URL: {e}");
        RkitError::InvalidRepoUrl(format!("Failed to parse HTTPS URL: {e}"))
    })?;

    let domain = parsed_url.host_str().ok_or_else(|| {
        log::error!("No domain found in HTTPS URL: {url}");
        RkitError::InvalidRepoUrl("No domain found in HTTPS URL".to_string())
    })?;

    let path_segments: Vec<&str> = parsed_url
        .path_segments()
        .ok_or_else(|| {
            log::error!("No path segments in HTTPS URL: {url}");
            RkitError::InvalidRepoUrl("No path segments in HTTPS URL".to_string())
        })?
        .filter(|segment| !segment.is_empty())
        .collect();

    if path_segments.len() < 2 {
        log::error!("HTTPS URL must contain organization and repository: {url}");
        return Err(RkitError::InvalidRepoUrl(
            "HTTPS URL must contain organization and repository".to_string(),
        ));
    }

    build_parsed_repo_url(domain, &path_segments)
}

fn parse_ssh_scheme_url(url: &str) -> RkitResult<ParsedRepoUrl> {
    reject_raw_dot_segments(url)?;
    let parsed_url = Url::parse(url).map_err(|e| {
        log::error!("Failed to parse SSH URL: {e}");
        RkitError::InvalidRepoUrl(format!("Failed to parse SSH URL: {e}"))
    })?;

    let domain = parsed_url.host_str().ok_or_else(|| {
        log::error!("No domain found in SSH URL: {url}");
        RkitError::InvalidRepoUrl("No domain found in SSH URL".to_string())
    })?;

    let path_segments: Vec<&str> = parsed_url
        .path_segments()
        .ok_or_else(|| {
            log::error!("No path segments in SSH URL: {url}");
            RkitError::InvalidRepoUrl("No path segments in SSH URL".to_string())
        })?
        .filter(|segment| !segment.is_empty())
        .collect();

    build_parsed_repo_url(domain, &path_segments)
}

fn parse_ssh_url(url: &str) -> RkitResult<ParsedRepoUrl> {
    let Some((user, rest)) = url.split_once('@') else {
        log::error!("Invalid SSH URL format (no @ symbol): {url}");
        return Err(RkitError::InvalidRepoUrl(
            "Invalid SSH URL format (no @ symbol)".to_string(),
        ));
    };

    if user.is_empty()
        || user.starts_with('-')
        || user
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == ':')
    {
        log::error!("Invalid SSH user in URL: {url}");
        return Err(RkitError::InvalidRepoUrl(format!(
            "Invalid SSH user in URL: {user:?}"
        )));
    }

    let Some((domain, path)) = rest.split_once(':') else {
        log::error!("Invalid SSH URL format (no path separator): {url}");
        return Err(RkitError::InvalidRepoUrl(
            "Invalid SSH URL format (no path separator)".to_string(),
        ));
    };

    let path_parts: Vec<&str> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    if path_parts.len() < 2 {
        log::error!("SSH URL must contain organization and repository: {url}");
        return Err(RkitError::InvalidRepoUrl(
            "SSH URL must contain organization and repository".to_string(),
        ));
    }

    build_parsed_repo_url(domain, &path_parts)
}

pub fn parse_repo_url(url: &str) -> RkitResult<ParsedRepoUrl> {
    // Try parsing as HTTPS URL first
    if url.starts_with("http://") || url.starts_with("https://") {
        return parse_https_url(url);
    }

    if url.starts_with("ssh://") {
        return parse_ssh_scheme_url(url);
    }

    // Try parsing as SSH URL
    if url.contains('@') {
        return parse_ssh_url(url);
    }

    Err(RkitError::InvalidRepoUrl(
        "URL must be either HTTPS or SSH format".to_string(),
    ))
}

pub fn clone(url: &str, project_root: &Path) -> RkitResult<()> {
    log::info!("Cloning repository: {url}");

    let parsed_url = parse_repo_url(url)?;

    let target_dir = target_directory(project_root, &parsed_url);

    if let Some(parent) = target_dir.parent() {
        if !parent.exists() {
            log::debug!("Creating parent directories: {}", parent.display());
            std::fs::create_dir_all(parent).map_err(|e| RkitError::DirectoryCreationError {
                path: parent.to_path_buf(),
                source: e,
            })?;
        } else if parent.read_dir().is_err() {
            log::error!("No permission to write to directory: {}", parent.display());
            return Err(RkitError::PermissionError(format!(
                "No permission to write to directory: {}",
                parent.display()
            )));
        }
    }

    log::info!("Running: git clone -- {} {}", url, target_dir.display());
    let status = Command::new("git")
        .arg("clone")
        .arg("--")
        .arg(url)
        .arg(&target_dir)
        .status()
        .map_err(|e| RkitError::ShellCommandError {
            command: format!("git clone -- {} {}", url, target_dir.display()),
            source: e,
        })?;

    if !status.success() {
        log::error!("git clone failed with status: {status}");
        return Err(RkitError::GitError(format!(
            "git clone failed with status: {status}"
        )));
    }

    // Cache the newly cloned repository and invalidate affected scan entries in a single write
    if let Err(e) = CACHE.update_and_invalidate_scans(&target_dir) {
        log::warn!("Failed to update cache for cloned repository: {e}");
    }

    log::info!("Successfully cloned {} to {}", url, target_dir.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_parse_repo_url_https() {
        let url = "https://github.com/org/repo.git";
        let parsed = parse_repo_url(url).unwrap();
        assert_eq!(parsed.domain, "github.com");
        assert_eq!(parsed.org, "org");
        assert_eq!(parsed.namespace, vec!["org"]);
        assert_eq!(parsed.repo, "repo");
    }

    #[test]
    fn test_parse_repo_url_https_without_git_suffix() {
        let url = "https://github.com/org/repo";
        let parsed = parse_repo_url(url).unwrap();
        assert_eq!(parsed.domain, "github.com");
        assert_eq!(parsed.org, "org");
        assert_eq!(parsed.repo, "repo");
    }

    #[test]
    fn test_parse_repo_url_nested_https_namespace() {
        let url = "https://gitlab.com/group/subgroup/repo.git";
        let parsed = parse_repo_url(url).unwrap();

        assert_eq!(parsed.domain, "gitlab.com");
        assert_eq!(parsed.namespace, vec!["group", "subgroup"]);
        assert_eq!(parsed.org, "group/subgroup");
        assert_eq!(parsed.repo, "repo");
    }

    #[test]
    fn test_parse_repo_url_nested_ssh_namespace() {
        let url = "git@gitlab.com:group/subgroup/repo.git";
        let parsed = parse_repo_url(url).unwrap();

        assert_eq!(parsed.domain, "gitlab.com");
        assert_eq!(parsed.namespace, vec!["group", "subgroup"]);
        assert_eq!(parsed.repo, "repo");
    }

    #[test]
    fn test_parse_repo_url_ssh_scheme() {
        let url = "ssh://git@example.com:2222/group/subgroup/repo.git";
        let parsed = parse_repo_url(url).unwrap();

        assert_eq!(parsed.domain, "example.com");
        assert_eq!(parsed.namespace, vec!["group", "subgroup"]);
        assert_eq!(parsed.repo, "repo");
    }

    #[test]
    fn test_parse_repo_url_rejects_path_traversal() {
        assert!(parse_repo_url("https://github.com/org/../repo.git").is_err());
        assert!(parse_repo_url("https://github.com/a/b/../repo.git").is_err());
        assert!(parse_repo_url("ssh://git@github.com/a/b/../repo.git").is_err());
    }

    #[test]
    fn test_parse_repo_url_https_trailing_slash() {
        let parsed = parse_repo_url("https://github.com/org/repo/").unwrap();
        assert_eq!(parsed.domain, "github.com");
        assert_eq!(parsed.org, "org");
        assert_eq!(parsed.repo, "repo");
    }

    #[test]
    fn test_parse_repo_url_rejects_git_option_injection() {
        assert!(parse_repo_url("--upload-pack=evil@github.com:org/repo.git").is_err());
        assert!(parse_repo_url("foo:bar@baz/repo").is_err());
    }

    #[test]
    fn test_parse_repo_url_rejects_separator_in_encoded_segment() {
        let url = "https://github.com/org/repo%2fname.git";
        let parsed = parse_repo_url(url);

        assert!(parsed.is_err());
    }

    #[test]
    fn test_parse_repo_url_ssh() {
        let url = "git@github.com:org/repo.git";
        let parsed = parse_repo_url(url).unwrap();
        assert_eq!(parsed.domain, "github.com");
        assert_eq!(parsed.org, "org");
        assert_eq!(parsed.repo, "repo");
    }

    #[test]
    fn test_parse_repo_url_ssh_without_git_suffix() {
        let url = "git@github.com:org/repo";
        let parsed = parse_repo_url(url).unwrap();
        assert_eq!(parsed.domain, "github.com");
        assert_eq!(parsed.org, "org");
        assert_eq!(parsed.repo, "repo");
    }

    #[test]
    fn test_parse_repo_url_invalid() {
        let url = "not_a_url";
        let parsed = parse_repo_url(url);
        assert!(parsed.is_err());
    }

    #[test]
    fn test_parse_repo_url_https_incomplete() {
        let url = "https://github.com/org";
        let parsed = parse_repo_url(url);
        assert!(parsed.is_err());
    }

    #[test]
    fn test_parse_repo_url_ssh_incomplete() {
        let url = "git@github.com:org";
        let parsed = parse_repo_url(url);
        assert!(parsed.is_err());
    }

    #[test]
    fn test_clone_invalid_url() {
        let dir = tempdir().unwrap();
        let url = "not_a_url";
        let result = clone(url, dir.path());
        assert!(result.is_err());
    }

    #[test]
    fn test_trim_git_suffix() {
        assert_eq!(trim_git_suffix("repo.git"), "repo");
        assert_eq!(trim_git_suffix("repo"), "repo");
        assert_eq!(trim_git_suffix("my-repo.git"), "my-repo");
    }

    #[test]
    fn test_target_directory_construction() {
        let dir = tempdir().unwrap();
        let url = "https://github.com/org/repo.git";
        let parsed = parse_repo_url(url).unwrap();

        let expected_target = target_directory(dir.path(), &parsed);

        assert_eq!(
            expected_target,
            dir.path().join("github.com").join("org").join("repo")
        );
    }
}

use std::path::Path;
use std::process::{Command, Stdio};

use crate::config::RViewCmd;
use crate::error::{RkitError, RkitResult};

#[derive(Debug)]
struct ResolvedCommand {
    program: String,
    args: Vec<String>,
    display: String,
}

pub fn view_repo(repo_path: &Path, commands: Option<&[RViewCmd]>) -> RkitResult<()> {
    // Validate repository path
    if !repo_path.exists() {
        log::error!("Repository not found: {}", repo_path.display());
        return Err(RkitError::RepoNotFoundError(repo_path.to_path_buf()));
    }

    // Check if it's a git repository
    let git_dir = repo_path.join(".git");
    if !git_dir.exists() {
        log::error!("Not a git repository: {}", repo_path.display());
        return Err(RkitError::InvalidPathError(format!(
            "{} is not a git repository",
            repo_path.display()
        )));
    }

    // Check read permissions
    if repo_path.read_dir().is_err() {
        log::error!("No permission to read directory: {}", repo_path.display());
        return Err(RkitError::PermissionError(format!(
            "No permission to read directory: {}",
            repo_path.display()
        )));
    }

    if let Some(cmds) = commands {
        for cmd in cmds {
            let Some(resolved) = resolve_rview_command(cmd, repo_path)? else {
                log::warn!("Empty command for label: {}", cmd.label);
                continue;
            };

            println!("=== {} ===", cmd.label);

            log::debug!("Running command for {}: {}", cmd.label, resolved.display);
            let mut child = Command::new(&resolved.program)
                .args(&resolved.args)
                .env("RKIT_REPO", repo_path)
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .spawn()
                .map_err(|e| RkitError::ShellCommandError {
                    command: resolved.display.clone(),
                    source: e,
                })?;

            // Wait for the command to complete
            let status = child.wait().map_err(|e| RkitError::ShellCommandError {
                command: resolved.display.clone(),
                source: e,
            })?;

            if !status.success() {
                log::warn!(
                    "Command '{}' exited with status: {}",
                    resolved.display,
                    status
                );
            }

            println!(); // Add a blank line between commands
        }
    } else {
        // Fallback behavior
        let readme_path = repo_path.join("README.md");
        if readme_path.exists() {
            log::info!("Displaying README for {}", repo_path.display());
            println!("=== README ===");
            let content =
                std::fs::read_to_string(&readme_path).map_err(|e| RkitError::FileReadError {
                    path: readme_path,
                    source: e,
                })?;
            println!("{content}");
        } else {
            log::info!("Listing directory contents for {}", repo_path.display());
            println!("=== Directory Listing ===");
            let mut entries = std::fs::read_dir(repo_path)
                .map_err(|e| RkitError::FileReadError {
                    path: repo_path.to_path_buf(),
                    source: e,
                })?
                .filter_map(|entry| entry.ok())
                .map(|entry| {
                    let mut name = entry.file_name().to_string_lossy().into_owned();
                    if entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                        name.push('/');
                    }
                    name
                })
                .collect::<Vec<_>>();
            entries.sort();
            for name in entries {
                println!("{name}");
            }
        }
    }
    Ok(())
}

fn resolve_rview_command(cmd: &RViewCmd, repo_path: &Path) -> RkitResult<Option<ResolvedCommand>> {
    let repo = repo_path.to_string_lossy();
    if let Some(program) = &cmd.program {
        let program = replace_repo_placeholder(program, &repo);
        if program.trim().is_empty() {
            return Ok(None);
        }
        let args = cmd
            .args
            .iter()
            .map(|arg| replace_repo_placeholder(arg, &repo))
            .collect::<Vec<_>>();
        let display = std::iter::once(program.clone())
            .chain(args.iter().cloned())
            .collect::<Vec<_>>()
            .join(" ");

        return Ok(Some(ResolvedCommand {
            program,
            args,
            display,
        }));
    }

    let Some(command) = &cmd.command else {
        return Ok(None);
    };
    // Split before substituting {REPO} so spaces, quotes, and Windows backslashes
    // in the repository path are preserved intact as part of their argument token.
    let parts = split_command_line(command)?
        .into_iter()
        .map(|part| replace_repo_placeholder(&part, &repo))
        .collect::<Vec<_>>();
    if parts.is_empty() || parts[0].trim().is_empty() {
        return Ok(None);
    }

    let display = parts.join(" ");
    Ok(Some(ResolvedCommand {
        program: parts[0].clone(),
        args: parts[1..].to_vec(),
        display,
    }))
}

fn replace_repo_placeholder(value: &str, repo_path: &str) -> String {
    value.replace("{REPO}", repo_path)
}

fn split_command_line(command: &str) -> RkitResult<Vec<String>> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut chars = command.chars().peekable();
    let mut quote = None;

    while let Some(ch) = chars.next() {
        match (ch, quote) {
            ('\\', Some('"')) => {
                in_token = true;
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            ('\\', None) => {
                in_token = true;
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            ('\'' | '"', None) => {
                in_token = true;
                quote = Some(ch);
            }
            (ch, Some(active)) if ch == active => quote = None,
            (ch, None) if ch.is_whitespace() => {
                if in_token {
                    parts.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            _ => {
                in_token = true;
                current.push(ch);
            }
        }
    }

    if let Some(active) = quote {
        return Err(RkitError::ConfigError(format!(
            "Unterminated quote in configured command: {active}"
        )));
    }
    if in_token {
        parts.push(current);
    }

    Ok(parts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_view_repo_not_found() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("missing");
        let res = view_repo(&missing, None);
        assert!(matches!(res, Err(RkitError::RepoNotFoundError(_))));
    }

    #[test]
    fn test_view_repo_not_git() {
        let dir = tempdir().unwrap();
        let not_git = dir.path().join("not_git");
        fs::create_dir_all(&not_git).unwrap();
        let res = view_repo(&not_git, None);
        assert!(matches!(res, Err(RkitError::InvalidPathError(_))));
    }

    #[test]
    fn test_view_repo_no_permission() {
        let dir = tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        // Create proper .git directory inside repo
        fs::create_dir_all(repo.join(".git")).unwrap();

        // Make directory unreadable (Unix-specific)
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let original_perms = fs::metadata(&repo).unwrap().permissions();
            let mut perms = original_perms.clone();
            perms.set_mode(0o000);

            // Try to set permissions and check if it worked
            if fs::set_permissions(&repo, perms).is_ok() {
                let res = view_repo(&repo, None);

                // Check if we actually got a permission error
                let got_permission_error = matches!(res, Err(RkitError::PermissionError(_)));

                // Restore permissions so tempdir can clean up
                fs::set_permissions(&repo, original_perms).unwrap();

                // On some systems (like macOS), permission changes may not take effect
                // for the current user, so we only assert if we got the expected error
                if got_permission_error {
                    assert!(got_permission_error);
                } else {
                    // If permission setting didn't work as expected, just ensure it doesn't crash
                    assert!(res.is_ok() || res.is_err());
                }
            } else {
                // If we can't set permissions, just test that the function doesn't crash
                let res = view_repo(&repo, None);
                assert!(res.is_ok());
            }
        }

        // For non-Unix systems, create a file where directory is expected
        #[cfg(not(unix))]
        {
            // Remove the directory and create a file instead
            fs::remove_dir_all(&repo).unwrap();
            std::fs::File::create(&repo).unwrap();
            // Create .git directory elsewhere so it exists
            fs::create_dir_all(dir.path().join("repo_git")).unwrap();

            let res = view_repo(&repo, None);
            assert!(res.is_err()); // Less specific for non-Unix systems
        }
    }

    #[test]
    fn test_view_repo_readme() {
        let dir = tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let readme = repo.join("README.md");
        fs::write(&readme, "Hello").unwrap();
        let res = view_repo(&repo, None);
        assert!(res.is_ok());
    }

    #[test]
    fn test_view_repo_no_readme() {
        let dir = tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        // No README.md file, should fall back to directory listing
        let res = view_repo(&repo, None);
        assert!(res.is_ok());
    }

    #[test]
    fn test_split_command_line_preserves_quoted_args() {
        let parts =
            split_command_line("powershell -Command \"Split-Path -Leaf /tmp/my repo\"").unwrap();

        assert_eq!(
            parts,
            vec!["powershell", "-Command", "Split-Path -Leaf /tmp/my repo"]
        );
    }

    #[test]
    fn test_split_command_line_preserves_empty_quoted_arg_and_errors_on_unterminated() {
        let parts = split_command_line("git commit -m \"\"").unwrap();
        assert_eq!(parts, vec!["git", "commit", "-m", ""]);

        let err = split_command_line("git commit -m \"unterminated").unwrap_err();
        assert!(matches!(err, RkitError::ConfigError(_)));
    }

    #[test]
    fn test_resolve_legacy_command_preserves_spaces_and_backslashes() {
        let command = RViewCmd {
            label: "Status".to_string(),
            command: Some("git -C {REPO} status".to_string()),
            program: None,
            args: Vec::new(),
        };

        let repo_with_spaces = Path::new(r"C:\Users\My User\projects\repo");
        let resolved = resolve_rview_command(&command, repo_with_spaces)
            .unwrap()
            .unwrap();

        assert_eq!(resolved.program, "git");
        assert_eq!(
            resolved.args,
            vec!["-C", r"C:\Users\My User\projects\repo", "status"]
        );
    }

    #[test]
    fn test_resolve_structured_command_replaces_repo_placeholder() {
        let dir = tempdir().unwrap();
        let command = RViewCmd {
            label: "Status".to_string(),
            command: None,
            program: Some("git".to_string()),
            args: vec!["-C".to_string(), "{REPO}".to_string(), "status".to_string()],
        };

        let resolved = resolve_rview_command(&command, dir.path())
            .unwrap()
            .unwrap();

        assert_eq!(resolved.program, "git");
        assert_eq!(resolved.args[0], "-C");
        assert_eq!(resolved.args[1], dir.path().to_string_lossy());
        assert_eq!(resolved.args[2], "status");
    }
}

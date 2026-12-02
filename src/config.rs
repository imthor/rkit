use crate::error::{RkitError, RkitResult};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Serialize, Deserialize)]
pub struct RViewCmd {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Config {
    pub project_root: String,
    pub rview: Option<Vec<RViewCmd>>,
}

impl Config {
    fn get_default_config() -> RkitResult<Config> {
        let config_str = if cfg!(windows) {
            include_str!("../etc/default_config_windows.yaml")
        } else {
            include_str!("../etc/default_config_linux.yaml")
        };

        let config: Config = serde_yml::from_str(config_str)?;
        Ok(config)
    }

    pub fn load_or_create() -> RkitResult<Self> {
        // Use platform-specific config directory
        let config_dir = if cfg!(windows) {
            // On Windows, use %APPDATA%\rkit
            dirs::config_dir()
                .ok_or_else(|| {
                    RkitError::ConfigError("Could not find config directory".to_string())
                })?
                .join("rkit")
        } else {
            // On Unix-like systems, use ~/.config/rkit
            dirs::home_dir()
                .ok_or_else(|| RkitError::ConfigError("Could not find home directory".to_string()))?
                .join(".config")
                .join("rkit")
        };

        fs::create_dir_all(&config_dir).map_err(|e| RkitError::DirectoryCreationError {
            path: config_dir.clone(),
            source: e,
        })?;

        let config_path = config_dir.join("config.yaml");

        if !config_path.exists() {
            let default_config = Self::get_default_config()?;
            let yaml = serde_yml::to_string(&default_config)?;
            fs::write(&config_path, yaml).map_err(|e| RkitError::FileWriteError {
                path: config_path.clone(),
                source: e,
            })?;
        }

        let config_str =
            fs::read_to_string(&config_path).map_err(|e| RkitError::FileReadError {
                path: config_path,
                source: e,
            })?;
        let config: Config = serde_yml::from_str(&config_str)?;

        Ok(config)
    }

    pub fn expand_project_root(&self) -> RkitResult<PathBuf> {
        let expanded = if cfg!(windows) {
            // On Windows, expand %USERPROFILE% only when present
            if self.project_root.contains("%USERPROFILE%") {
                let userprofile = std::env::var("USERPROFILE")
                    .map_err(|_| RkitError::EnvVarError("USERPROFILE".to_string()))?;
                self.project_root.replace("%USERPROFILE%", &userprofile)
            } else {
                self.project_root.clone()
            }
        } else {
            // On Unix-like systems, expand ~
            if let Some(rest) = self.project_root.strip_prefix("~/") {
                let home = dirs::home_dir().ok_or_else(|| {
                    RkitError::ConfigError("Could not find home directory".to_string())
                })?;
                return Ok(home.join(rest));
            } else if self.project_root == "~" {
                return dirs::home_dir().ok_or_else(|| {
                    RkitError::ConfigError("Could not find home directory".to_string())
                });
            } else {
                self.project_root.clone()
            }
        };
        Ok(PathBuf::from(expanded))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_expand_project_root_absolute_unchanged() {
        let path = if cfg!(windows) {
            r"D:\projects"
        } else {
            "/tmp/rkit-projects"
        };
        let cfg = Config {
            project_root: path.to_string(),
            rview: None,
        };
        assert_eq!(cfg.expand_project_root().unwrap(), PathBuf::from(path));
    }

    #[cfg(not(windows))]
    #[test]
    fn test_expand_project_root_tilde() {
        let home = dirs::home_dir().unwrap();
        let cfg = Config {
            project_root: "~/projects".to_string(),
            rview: None,
        };
        assert_eq!(cfg.expand_project_root().unwrap(), home.join("projects"));

        let cfg_home = Config {
            project_root: "~".to_string(),
            rview: None,
        };
        assert_eq!(cfg_home.expand_project_root().unwrap(), home);
    }
}

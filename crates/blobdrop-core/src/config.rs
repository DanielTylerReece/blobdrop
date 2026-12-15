//! User settings, stored as TOML in `~/.config/blobdrop/config.toml`. Never holds secrets.

use crate::model::Tier;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

pub const BLOCK_SIZES_MIB: [u32; 6] = [4, 8, 16, 32, 64, 128];
pub const PARALLEL_RANGE: std::ops::RangeInclusive<u32> = 1..=16;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub tenant_id: Option<String>,
    pub client_id: Option<String>,
    pub subscription_id: Option<String>,
    pub resource_group: Option<String>,
    pub storage_account: Option<String>,
    pub upload_container: Option<String>,
    pub default_tier: Tier,
    pub block_size_mib: u32,
    pub parallel_blocks: u32,
    pub ask_tier: bool,
    pub random_folder: bool,
    pub copy_link: bool,
    pub download_disposition: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            tenant_id: None,
            client_id: None,
            subscription_id: None,
            resource_group: None,
            storage_account: None,
            upload_container: None,
            default_tier: Tier::Hot,
            block_size_mib: 8,
            parallel_blocks: 4,
            ask_tier: true,
            random_folder: true,
            copy_link: true,
            download_disposition: true,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read or write {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("{path} is not valid settings: {source}")]
    Parse {
        path: PathBuf,
        source: toml::de::Error,
    },
}

impl Config {
    /// Default location, honouring `XDG_CONFIG_HOME`.
    pub fn default_path() -> PathBuf {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| {
                PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config")
            });
        base.join("blobdrop").join("config.toml")
    }

    /// Missing file means defaults. Out-of-range values are replaced by defaults.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => {
                return Err(ConfigError::Io {
                    path: path.into(),
                    source,
                });
            }
        };
        let mut cfg: Config = toml::from_str(&text).map_err(|source| ConfigError::Parse {
            path: path.into(),
            source,
        })?;
        cfg.sanitize();
        Ok(cfg)
    }

    /// Writes via a temporary file and rename, so a crash never leaves half a file.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        let io_err = |source| ConfigError::Io {
            path: path.into(),
            source,
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(io_err)?;
        }
        let text = toml::to_string_pretty(self).expect("Config always serialises");
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text).map_err(io_err)?;
        std::fs::rename(&tmp, path).map_err(io_err)
    }

    pub fn sanitize(&mut self) {
        let d = Self::default();
        if !BLOCK_SIZES_MIB.contains(&self.block_size_mib) {
            self.block_size_mib = d.block_size_mib;
        }
        if !PARALLEL_RANGE.contains(&self.parallel_blocks) {
            self.parallel_blocks = d.parallel_blocks;
        }
    }

    /// Memory one upload can hold at once, in MiB, shown under the settings.
    pub fn memory_per_upload_mib(&self) -> u32 {
        self.block_size_mib * self.parallel_blocks
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_gives_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::load(&dir.path().join("nope.toml")).unwrap();
        assert_eq!(cfg, Config::default());
        assert_eq!(cfg.memory_per_upload_mib(), 32);
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("config.toml");
        let cfg = Config {
            storage_account: Some("exampleaccount".into()),
            default_tier: Tier::Cool,
            block_size_mib: 64,
            parallel_blocks: 12,
            random_folder: false,
            ..Config::default()
        };
        cfg.save(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap(), cfg);
        assert!(!path.with_extension("toml.tmp").exists());
    }

    #[test]
    fn partial_file_fills_in_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        std::fs::write(&path, "default_tier = \"cold\"\n").unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.default_tier, Tier::Cold);
        assert_eq!(cfg.block_size_mib, 8);
        assert!(cfg.ask_tier);
    }

    #[test]
    fn out_of_range_values_fall_back_to_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        std::fs::write(&path, "block_size_mib = 7\nparallel_blocks = 99\n").unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!((cfg.block_size_mib, cfg.parallel_blocks), (8, 4));
    }

    #[test]
    fn garbage_is_a_parse_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        std::fs::write(&path, "default_tier = \"archive\"\n").unwrap();
        assert!(matches!(
            Config::load(&path),
            Err(ConfigError::Parse { .. })
        ));
    }
}

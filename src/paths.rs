//! Where Night Porter keeps things. XDG layout on macOS and Linux (`~/.config`, `~/.local/share`).

use anyhow::{Context, Result};
use etcetera::BaseStrategy;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
}

impl Paths {
    /// Honours `NIGHTPORTER_HOME` (used by tests and for running several isolated instances).
    pub fn detect() -> Result<Self> {
        if let Some(home) = std::env::var_os("NIGHTPORTER_HOME") {
            let home = PathBuf::from(home);
            return Ok(Self::at(&home.join("config"), &home.join("data")));
        }
        let s = etcetera::choose_base_strategy().context("cannot find home directory")?;
        Ok(Self::at(&s.config_dir().join("nightporter"), &s.data_dir().join("nightporter")))
    }

    pub fn at(config_dir: &Path, data_dir: &Path) -> Self {
        Self { config_dir: config_dir.into(), data_dir: data_dir.into() }
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }
    pub fn repos_dir(&self) -> PathBuf {
        self.config_dir.join("repos")
    }
    /// Host-qualified repo settings path: `repos/<forge>/<host>/<path>.toml`.
    pub fn repo_file_host(&self, repo: &crate::forge::RepoId) -> PathBuf {
        self.repos_dir().join(repo.forge.as_str()).join(&repo.host).join(format!("{}.toml", repo.path))
    }
    /// Legacy host-less repo settings path: `repos/<forge>/<path>.toml`.
    pub fn legacy_repo_file(&self, repo: &crate::forge::RepoId) -> PathBuf {
        self.repos_dir().join(repo.forge.as_str()).join(format!("{}.toml", repo.path))
    }
    /// The repo's settings file. Uses `repos/<forge>/<host>/<path>.toml` so multiple hosts of the
    /// same forge never collide, falling back to an existing legacy `repos/<forge>/<path>.toml`
    /// on the forge's default host.
    pub fn repo_file(&self, repo: &crate::forge::RepoId) -> PathBuf {
        let host_path = self.repo_file_host(repo);
        if !host_path.exists() && repo.host.eq_ignore_ascii_case(repo.forge.default_host()) {
            let legacy = self.legacy_repo_file(repo);
            if legacy.exists() {
                return legacy;
            }
        }
        host_path
    }
    /// A path from config: `~/` expanded, relative to the config folder.
    pub fn resolve(&self, p: &str) -> PathBuf {
        let p = expand_tilde(p);
        if p.is_relative() { self.config_dir.join(p) } else { p }
    }
    pub fn packs_dir(&self) -> PathBuf {
        self.data_dir.join("packs")
    }
    pub fn db(&self) -> PathBuf {
        self.data_dir.join("state.db")
    }
    pub fn lock(&self) -> PathBuf {
        self.data_dir.join("daemon.lock")
    }
    pub fn jobs_dir(&self) -> PathBuf {
        self.data_dir.join("jobs")
    }
    pub fn job_dir(&self, id: i64) -> PathBuf {
        self.jobs_dir().join(id.to_string())
    }
    pub fn worktrees_dir(&self) -> PathBuf {
        self.data_dir.join("worktrees")
    }
    /// The running daemon's process id (written after it takes the lock).
    pub fn pid_file(&self) -> PathBuf {
        self.data_dir.join("daemon.pid")
    }
    pub fn log_file(&self) -> PathBuf {
        self.data_dir.join("daemon.log")
    }
    pub fn tmp_dir(&self) -> PathBuf {
        self.data_dir.join("tmp")
    }

    /// Create a new owner-only temporary file inside [`Self::tmp_dir`] with `content`.
    pub fn create_private_temp(&self, prefix: &str, suffix: &str, content: &str) -> Result<PathBuf> {
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);

        let dir = self.tmp_dir();
        std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).with_context(|| format!("chmod {}", dir.display()))?;
        }
        let pid = std::process::id();
        let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        for _ in 0..32 {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!("{prefix}-{pid}-{ts}-{n}{suffix}"));
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&path) {
                Ok(mut f) => {
                    f.write_all(content.as_bytes()).with_context(|| format!("write {}", path.display()))?;
                    return Ok(path);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e).with_context(|| format!("create {}", path.display())),
            }
        }
        anyhow::bail!("could not create a unique temporary file in {}", dir.display())
    }

    /// The daemon holds an exclusive lock on its lock file while it runs.
    pub fn daemon_running(&self) -> bool {
        std::fs::OpenOptions::new().write(true).open(self.lock()).is_ok_and(|f| f.try_lock().is_err())
    }

    pub fn ensure(&self) -> Result<()> {
        for d in [&self.config_dir, &self.data_dir, &self.repos_dir(), &self.jobs_dir(), &self.worktrees_dir(), &self.tmp_dir()] {
            std::fs::create_dir_all(d).with_context(|| format!("create {}", d.display()))?;
        }
        // Private repo content lives here (prompts, diffs, logs, state): owner only.
        #[cfg(unix)]
        for d in [&self.config_dir, &self.data_dir, &self.tmp_dir()] {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700)).with_context(|| format!("chmod {}", d.display()))?;
        }
        Ok(())
    }
}

/// Expand a leading `~/`.
pub fn expand_tilde(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => std::env::home_dir().map_or_else(|| PathBuf::from(p), |h| h.join(rest)),
        None => PathBuf::from(p),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::{ForgeKind, RepoId};

    #[test]
    fn create_private_temp_uses_private_dir_and_unique_files() {
        let d = tempfile::tempdir().unwrap();
        let p = Paths::at(&d.path().join("cfg"), &d.path().join("data"));
        let a = p.create_private_temp("edit", ".toml", "secret = 1\n").unwrap();
        let b = p.create_private_temp("edit", ".toml", "secret = 2\n").unwrap();
        assert_ne!(a, b);
        assert!(a.starts_with(p.tmp_dir()));
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "secret = 1\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(p.tmp_dir()).unwrap().permissions().mode() & 0o777, 0o700);
            assert_eq!(std::fs::metadata(&a).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn repo_file_separates_hosts_and_keeps_default_host_legacy_fallback() {
        let d = tempfile::tempdir().unwrap();
        let p = Paths::at(&d.path().join("cfg"), &d.path().join("data"));
        let gl_default = RepoId::new(ForgeKind::GitLab, "gitlab.com", "acme/api");
        let gl_corp = RepoId::new(ForgeKind::GitLab, "gitlab.corp.com", "acme/api");
        assert_ne!(p.repo_file(&gl_default), p.repo_file(&gl_corp));
        assert_eq!(p.repo_file(&gl_corp), p.repos_dir().join("gitlab/gitlab.corp.com/acme/api.toml"));

        // Existing legacy file on the default host is still read/used, while another host never sees it.
        let legacy = p.legacy_repo_file(&gl_default);
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, "subscribed = true\n").unwrap();
        assert_eq!(p.repo_file(&gl_default), legacy);
        assert_eq!(p.repo_file(&gl_corp), p.repos_dir().join("gitlab/gitlab.corp.com/acme/api.toml"));
    }
}

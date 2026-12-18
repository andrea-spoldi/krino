//! Import and export of router.yaml through a Git repository.
//!
//! The app never handles credentials: it runs the user's own `git`, so SSH
//! keys, credential helpers and the Keychain work as they do in a terminal.
//! Git runs non-interactively (no prompts) and with a timeout; when it needs
//! credentials it does not have, the call fails with git's own message.
//!
//! Work happens in a clone owned by the app (one per repository URL, under
//! the app's data folder), never in a folder of the user: it is reset to the
//! remote branch before every operation, so local state there never matters.

use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use specta::Type;
use tokio::process::Command;

/// Where router.yaml lives in Git. An empty URL means "not configured".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(default)]
pub struct GitSource {
    /// Clone URL: `git@github.com:org/repo.git`, `https://…`, or a local path.
    pub url: String,
    pub branch: String,
    /// Path of the file inside the repository.
    pub path: String,
}

impl GitSource {
    pub fn is_configured(&self) -> bool {
        !self.url.trim().is_empty()
    }

    /// Rejects values that could be read as git options or escape the clone.
    pub fn validate(&self) -> Result<(), String> {
        if !self.is_configured() {
            return Ok(());
        }
        let url = self.url.trim();
        if url.starts_with('-') || url.chars().any(char::is_whitespace) {
            return Err(format!("'{url}' is not a valid repository URL"));
        }
        if url.starts_with("ext::") || url.starts_with("fd::") {
            return Err("this kind of repository URL is not allowed".into());
        }
        let branch = self.branch.trim();
        if branch.is_empty()
            || branch.starts_with('-')
            || branch.contains("..")
            || branch.ends_with('/')
            || branch.ends_with(".lock")
            || branch
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || "~^:?*[\\".contains(c))
        {
            return Err(format!("'{branch}' is not a valid branch name"));
        }
        let path = Path::new(self.path.trim());
        let inside = !self.path.trim().is_empty()
            && path
                .components()
                .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
        if !inside {
            return Err(format!(
                "'{}' must be a path inside the repository, such as router.yaml or krinolm/router.yaml",
                self.path
            ));
        }
        Ok(())
    }
}

/// The file as found in the repository.
#[derive(Debug, Clone, Serialize, Type)]
pub struct Imported {
    /// `None` when the branch exists but the file does not (yet).
    pub content: Option<String>,
    pub commit: GitCommit,
}

#[derive(Debug, Clone, Serialize, Type)]
pub struct GitCommit {
    pub sha: String,
    pub subject: String,
    pub author: String,
    /// Seconds since the epoch (f64: specta rejects i64).
    pub time: f64,
}

#[derive(Debug, Clone, Serialize, Type)]
pub struct Exported {
    /// `None` when the repository already had the same content.
    pub commit: Option<GitCommit>,
    pub message: String,
}

const TIMEOUT: Duration = Duration::from_secs(60);

/// Serializes git operations: two clicks must not race on the same clone.
static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Clone folder for a repository URL.
pub fn clone_dir(cache_root: &Path, url: &str) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    url.trim().hash(&mut h);
    cache_root.join(format!("{:016x}", h.finish()))
}

/// A GUI app on macOS starts with a minimal PATH; credential helpers
/// installed with Homebrew (`gh`, `git-credential-manager`) live elsewhere.
fn path_env() -> String {
    let current = std::env::var("PATH").unwrap_or_default();
    let mut parts: Vec<&str> = current.split(':').filter(|p| !p.is_empty()).collect();
    for extra in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"] {
        if !parts.contains(&extra) {
            parts.push(extra);
        }
    }
    parts.join(":")
}

async fn git(dir: Option<&Path>, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("git");
    if let Some(dir) = dir {
        cmd.arg("-C").arg(dir);
    }
    cmd.args(args)
        .env("PATH", path_env())
        // Never wait for a prompt nobody can see.
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if std::env::var_os("GIT_SSH_COMMAND").is_none() {
        cmd.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    }
    let child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            "git is not installed (on macOS: xcode-select --install)".to_string()
        } else {
            format!("cannot run git: {e}")
        }
    })?;
    let out = tokio::time::timeout(TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| {
            format!(
                "git {} did not finish within {}s",
                args[0],
                TIMEOUT.as_secs()
            )
        })?
        .map_err(|e| format!("git {} failed: {e}", args[0]))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        let err = err.trim();
        Err(if err.is_empty() {
            format!("git {} failed ({})", args[0], out.status)
        } else {
            format!("git {}: {err}", args[0])
        })
    }
}

/// Makes the app's clone match the remote branch, cloning it if needed.
async fn refresh(src: &GitSource, dir: &Path) -> Result<(), String> {
    let url = src.url.trim();
    let branch = src.branch.trim();
    if !dir.join(".git").exists() {
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
        let _ = std::fs::remove_dir_all(dir);
        let dir_s = dir.to_string_lossy();
        git(
            None,
            &["clone", "--quiet", "--no-checkout", "--", url, &dir_s],
        )
        .await?;
    }
    let remote_ref = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
    git(Some(dir), &["fetch", "--quiet", "origin", &remote_ref])
        .await
        .map_err(|e| {
            if e.contains("couldn't find remote ref") {
                format!("the branch '{branch}' does not exist in {url}")
            } else {
                e
            }
        })?;
    let target = format!("origin/{branch}");
    git(Some(dir), &["checkout", "--quiet", "-B", branch, &target]).await?;
    git(Some(dir), &["reset", "--quiet", "--hard", &target]).await?;
    git(Some(dir), &["clean", "--quiet", "-fdx"]).await?;
    Ok(())
}

async fn head_commit(dir: &Path) -> Result<GitCommit, String> {
    let out = git(Some(dir), &["log", "-1", "--format=%H%x1f%s%x1f%an%x1f%ct"]).await?;
    let mut f = out.split('\u{1f}');
    let mut next = || f.next().unwrap_or_default().to_string();
    let (sha, subject, author, time) = (next(), next(), next(), next());
    Ok(GitCommit {
        sha,
        subject,
        author,
        time: time.parse().unwrap_or(0.0),
    })
}

/// Reads the file from the remote branch.
pub async fn import(src: &GitSource, cache_root: &Path) -> Result<Imported, String> {
    src.validate()?;
    if !src.is_configured() {
        return Err("set a Git repository for the rules in Settings first".into());
    }
    let _guard = LOCK.lock().await;
    let dir = clone_dir(cache_root, &src.url);
    refresh(src, &dir).await?;
    let file = dir.join(src.path.trim());
    let content = match std::fs::read_to_string(&file) {
        Ok(c) => Some(c),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("cannot read {}: {e}", src.path)),
    };
    Ok(Imported {
        content,
        commit: head_commit(&dir).await?,
    })
}

/// Commits `content` to the remote branch and pushes it.
pub async fn export(
    src: &GitSource,
    cache_root: &Path,
    content: &str,
    message: &str,
) -> Result<Exported, String> {
    src.validate()?;
    if !src.is_configured() {
        return Err("set a Git repository for the rules in Settings first".into());
    }
    let message = message.trim();
    if message.is_empty() {
        return Err("the commit message cannot be empty".into());
    }
    let _guard = LOCK.lock().await;
    let dir = clone_dir(cache_root, &src.url);
    refresh(src, &dir).await?;
    let rel = src.path.trim();
    let file = dir.join(rel);
    if std::fs::read_to_string(&file).ok().as_deref() == Some(content) {
        return Ok(Exported {
            commit: None,
            message: format!(
                "{rel} in {} is already the same: nothing to commit.",
                src.branch.trim()
            ),
        });
    }
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    std::fs::write(&file, content).map_err(|e| format!("cannot write {rel}: {e}"))?;
    git(Some(&dir), &["add", "--", rel]).await?;
    git(Some(&dir), &["commit", "--quiet", "-m", message, "--", rel])
        .await
        .map_err(|e| {
            if e.contains("user.email") || e.contains("Author identity unknown") {
                "git does not know who you are: set user.name and user.email (git config --global)"
                    .to_string()
            } else {
                e
            }
        })?;
    let branch = src.branch.trim();
    let refspec = format!("HEAD:refs/heads/{branch}");
    if let Err(e) = git(Some(&dir), &["push", "--quiet", "origin", &refspec]).await {
        // Leave nothing half-done in the clone: the next refresh resets it anyway.
        let hint = if e.contains("non-fast-forward")
            || e.contains("fetch first")
            || e.contains("rejected")
        {
            " Someone pushed in the meantime: export again."
        } else {
            ""
        };
        return Err(format!("{e}{hint}"));
    }
    let commit = head_commit(&dir).await?;
    Ok(Exported {
        message: format!(
            "Pushed {} to {branch} ({}).",
            rel,
            &commit.sha[..commit.sha.len().min(7)]
        ),
        commit: Some(commit),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(url: &str) -> GitSource {
        GitSource {
            url: url.into(),
            branch: "main".into(),
            path: "krinolm/router.yaml".into(),
        }
    }

    #[test]
    fn rejects_option_like_or_escaping_values() {
        assert!(
            GitSource::default().validate().is_ok(),
            "not configured is fine"
        );
        assert!(src("git@github.com:org/repo.git").validate().is_ok());
        assert!(src("--upload-pack=touch /tmp/x").validate().is_err());
        assert!(src("ext::sh -c touch% /tmp/x").validate().is_err());
        for branch in ["-f", "a..b", "a b", "x:y", ""] {
            let s = GitSource {
                branch: branch.into(),
                ..src("https://x/y.git")
            };
            assert!(s.validate().is_err(), "branch {branch:?}");
        }
        for path in ["../etc/passwd", "/etc/passwd", "a/../../b", ""] {
            let s = GitSource {
                path: path.into(),
                ..src("https://x/y.git")
            };
            assert!(s.validate().is_err(), "path {path:?}");
        }
    }

    /// A bare repository with one commit on `main`, used as the remote.
    fn remote(tmp: &Path) -> String {
        let run = |dir: &Path, args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@x")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@x")
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        let bare = tmp.join("remote.git");
        let seed = tmp.join("seed");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&seed).unwrap();
        run(&bare, &["init", "--quiet", "--bare", "-b", "main"]);
        run(&seed, &["init", "--quiet", "-b", "main"]);
        std::fs::write(seed.join("README.md"), "team configs\n").unwrap();
        run(&seed, &["add", "."]);
        run(&seed, &["commit", "--quiet", "-m", "init"]);
        run(&seed, &["push", "--quiet", bare.to_str().unwrap(), "main"]);
        bare.to_string_lossy().into_owned()
    }

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("krinolm-git-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[tokio::test]
    async fn export_then_import_round_trip() {
        // Commits need an identity; tests must not depend on the machine's.
        std::env::set_var("GIT_AUTHOR_NAME", "KrinoLM test");
        std::env::set_var("GIT_AUTHOR_EMAIL", "test@krinolm");
        std::env::set_var("GIT_COMMITTER_NAME", "KrinoLM test");
        std::env::set_var("GIT_COMMITTER_EMAIL", "test@krinolm");

        let tmp = tmpdir("roundtrip");
        let s = src(&remote(&tmp));
        let cache = tmp.join("cache");

        // The file does not exist yet.
        let first = import(&s, &cache).await.unwrap();
        assert_eq!(first.content, None);
        assert_eq!(first.commit.subject, "init");

        let yaml = "# team rules\ndefault_profile: bilanciato\n";
        let out = export(&s, &cache, yaml, "Share rules").await.unwrap();
        assert!(out.commit.is_some(), "{}", out.message);

        // Same content again: no new commit.
        let again = export(&s, &cache, yaml, "Share rules").await.unwrap();
        assert!(again.commit.is_none());

        // Another machine (fresh cache) sees the pushed file.
        let other = import(&s, &tmp.join("cache-2")).await.unwrap();
        assert_eq!(other.content.as_deref(), Some(yaml));
        assert_eq!(other.commit.subject, "Share rules");

        // A push from the other machine, then the first one imports it.
        let edited = format!("{yaml}# tuned\n");
        export(&s, &tmp.join("cache-2"), &edited, "Tune")
            .await
            .unwrap();
        let back = import(&s, &cache).await.unwrap();
        assert_eq!(back.content.as_deref(), Some(edited.as_str()));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn reports_a_missing_branch_clearly() {
        let tmp = tmpdir("branch");
        let s = GitSource {
            branch: "nope".into(),
            ..src(&remote(&tmp))
        };
        let err = import(&s, &tmp.join("cache")).await.unwrap_err();
        assert!(err.contains("branch 'nope' does not exist"), "{err}");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

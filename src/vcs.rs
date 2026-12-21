use crate::Package;
use sha1::{Digest, Sha1};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug)]
pub struct UserPriv(pub u32, pub u32);

pub enum ResultState {
    Unchanged,
    Changed(String),
    Pinned,
    Unavailable(String),
    Uncheckable(String),
}

fn value<'a>(p: &'a Package, key: &str) -> &'a str {
    p.env.get(key).map(String::as_str).unwrap_or("")
}

fn required<'a>(p: &'a Package, key: &str) -> Result<&'a str, String> {
    let value = value(p, key);
    if value.is_empty() {
        Err(format!("missing {key}"))
    } else {
        Ok(value)
    }
}

fn words(text: &str) -> Result<Vec<String>, String> {
    shell_words::split(text).map_err(|e| format!("invalid command options: {e}"))
}

fn command(text: &str) -> Result<Command, String> {
    let mut args = words(text)?.into_iter();
    let executable = args.next().ok_or("missing VCS command")?;
    let mut cmd = Command::new(executable);
    cmd.args(args);
    Ok(cmd)
}

fn run(cmd: &mut Command, user: Option<UserPriv>) -> Result<String, String> {
    run_input(cmd, user, None)
}

fn run_input(
    cmd: &mut Command,
    user: Option<UserPriv>,
    input: Option<&[u8]>,
) -> Result<String, String> {
    let mut stdout = tempfile::tempfile().map_err(|e| e.to_string())?;
    let mut stderr = tempfile::tempfile().map_err(|e| e.to_string())?;
    cmd.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::from(stdout.try_clone().map_err(|e| e.to_string())?))
    .stderr(Stdio::from(stderr.try_clone().map_err(|e| e.to_string())?));
    // Keep VCS prompts away from the invoking terminal and drop all extra groups.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            if let Some(UserPriv(uid, gid)) = user
                && (libc::setgroups(0, std::ptr::null()) != 0
                    || libc::setgid(gid) != 0
                    || libc::setuid(uid) != 0)
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot start VCS command: {e}"))?;
    if let Some(input) = input {
        let write_result = child
            .stdin
            .take()
            .ok_or("missing VCS stdin")?
            .write_all(input);
        if let Err(e) = write_result {
            unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
            let _ = child.wait();
            return Err(format!("cannot provide VCS credentials: {e}"));
        }
    }
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() < TIMEOUT => thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                let result = unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                if result != 0 && io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
                    return Err(format!(
                        "cannot stop VCS command: {}",
                        io::Error::last_os_error()
                    ));
                }
                child
                    .wait()
                    .map_err(|e| format!("cannot reap VCS command: {e}"))?;
                return Err("VCS command timed out".into());
            }
            Err(e) => return Err(format!("cannot wait for VCS command: {e}")),
        }
    };
    stdout.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    stderr.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let mut out = String::new();
    let mut err = String::new();
    stdout.read_to_string(&mut out).map_err(|e| e.to_string())?;
    stderr.read_to_string(&mut err).map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!("VCS command failed ({status}): {}", err.trim()));
    }
    Ok(out)
}

fn valid_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|c| c.is_ascii_hexdigit())
}

fn github_page(uri: &str) -> Option<String> {
    let path = uri.strip_prefix("https://github.com/")?;
    let path = path.strip_suffix('/').unwrap_or(path);
    let path = path.strip_suffix(".git").unwrap_or(path);
    let parts: Vec<_> = path.split('/').collect();
    if parts.len() != 2
        || parts.iter().any(|part| {
            part.is_empty()
                || !part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        })
    {
        return None;
    }
    Some(format!("https://github.com/{path}"))
}

fn missing_git_remote(uri: &str, error: &str, user: Option<UserPriv>) -> Result<bool, String> {
    if error.contains("The requested URL returned error: 404")
        || error.contains("Repository not found.")
    {
        return Ok(true);
    }
    if !error.contains("terminal prompts disabled") {
        return Ok(false);
    }
    let Some(page) = github_page(uri) else {
        return Ok(false);
    };
    let mut cmd = Command::new("curl");
    cmd.args([
        "-q",
        "--silent",
        "--show-error",
        "--max-time",
        "10",
        "--proto",
        "=https",
        "--output",
        "/dev/null",
        "--write-out",
        "%{http_code}",
        "--",
        &page,
    ]);
    run(&mut cmd, user)
        .map(|code| code == "404")
        .map_err(|e| format!("cannot check GitHub repository page: {e}"))
}

fn git(p: &Package, user: Option<UserPriv>) -> Result<ResultState, String> {
    let old = required(p, "EGIT_VERSION")?;
    if !valid_oid(old) {
        return Err("invalid installed Git commit".into());
    }
    if !value(p, "EGIT_COMMIT_DATE").is_empty() {
        return Ok(ResultState::Pinned);
    }
    let commit = value(p, "EGIT_COMMIT");
    if valid_oid(commit)
        || commit.starts_with("refs/tags/")
        || (!commit.is_empty() && commit != "HEAD" && !commit.starts_with("refs/"))
    {
        return Ok(ResultState::Pinned);
    }
    let reference = if commit.is_empty() {
        let branch = value(p, "EGIT_BRANCH");
        if branch.is_empty() {
            "HEAD".into()
        } else {
            format!("refs/heads/{branch}")
        }
    } else {
        commit.to_string()
    };
    if reference.chars().any(char::is_whitespace) || reference.starts_with('-') {
        return Err("invalid Git ref".into());
    }
    if value(p, "EGIT_REPO_URI")
        .split_whitespace()
        .next()
        .is_none()
    {
        return Ok(ResultState::Uncheckable(
            "missing EGIT_REPO_URI; custom Git checkouts cannot be tracked".into(),
        ));
    }
    let uris: Vec<_> = required(p, "EGIT_REPO_URI")?.split_whitespace().collect();
    if uris.is_empty()
        || uris
            .iter()
            .any(|u| u.starts_with('(') || u.starts_with('-') || u.contains(['\\', '"', '\'']))
    {
        return Err("unsupported Git URI representation".into());
    }
    let mut errors = Vec::new();
    let mut all_unavailable = true;
    for uri in uris {
        let mut cmd = Command::new("git");
        cmd.args(["ls-remote", "--exit-code", "--", uri, &reference])
            .env("GIT_TERMINAL_PROMPT", "0")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .current_dir("/");
        if reference.starts_with("refs/tags/") {
            cmd.arg(format!("{reference}^{{}}"));
        }
        match run(&mut cmd, user).and_then(|output| {
            let mut plain = None;
            let mut peeled = None;
            for line in output.lines() {
                let (oid, name) = line.split_once('\t').ok_or("invalid git output")?;
                if !valid_oid(oid) {
                    return Err("invalid remote Git object ID".into());
                }
                if name == reference {
                    plain = Some(oid.to_owned());
                }
                if name == format!("{reference}^{{}}") {
                    peeled = Some(oid.to_owned());
                }
            }
            peeled
                .or(plain)
                .ok_or_else(|| format!("remote ref {reference} not found"))
        }) {
            Ok(remote) => {
                return Ok(if old.eq_ignore_ascii_case(&remote) {
                    ResultState::Unchanged
                } else {
                    ResultState::Changed(format!("{old} -> {remote}"))
                });
            }
            Err(e) => {
                match missing_git_remote(uri, &e, user) {
                    Ok(missing) => all_unavailable &= missing,
                    Err(probe_error) => {
                        all_unavailable = false;
                        errors.push(probe_error);
                    }
                }
                errors.push(e);
            }
        }
    }
    if all_unavailable {
        Ok(ResultState::Unavailable(errors.join("; ")))
    } else {
        Err(errors.join("; "))
    }
}

fn mercurial(p: &Package, user: Option<UserPriv>) -> Result<ResultState, String> {
    let old = required(p, "HG_REV_ID")?.trim_end_matches('+');
    let revision = required(p, "EHG_REVISION")?;
    let uri = required(p, "EHG_REPO_URI")?;
    let mut cmd = Command::new("hg");
    if !value(p, "EHG_CONFIG").is_empty() {
        cmd.args(["--config", value(p, "EHG_CONFIG")]);
    }
    cmd.args(["identify", "--id", "--rev", revision, "--", uri])
        .env("HGPLAIN", "1")
        .current_dir("/");
    let result = run(&mut cmd, user)?;
    let new = result.trim().trim_end_matches('+');
    if old.len() < 12
        || new.len() < 12
        || !old.bytes().all(|b| b.is_ascii_hexdigit())
        || !new.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err("invalid Mercurial revision".into());
    }
    Ok(if old.starts_with(new) || new.starts_with(old) {
        ResultState::Unchanged
    } else {
        ResultState::Changed(format!("{old} -> {new}"))
    })
}

fn subversion(p: &Package, user: Option<UserPriv>) -> Result<ResultState, String> {
    if !value(p, "ESVN_REVISION").is_empty() {
        return Ok(ResultState::Pinned);
    }
    if words(value(p, "ESVN_OPTIONS"))?.iter().any(|option| {
        option == "--revision" || option.starts_with("-r") || option.starts_with("--revision=")
    }) {
        return Err("SVN revision configured through ESVN_OPTIONS".into());
    }
    let old: u64 = required(p, "ESVN_WC_REVISION")?
        .parse()
        .map_err(|_| "invalid installed SVN revision")?;
    let uri = required(p, "ESVN_REPO_URI")?;
    if let Some((_, peg)) = uri.rsplit('/').next().unwrap_or(uri).rsplit_once('@')
        && !peg.is_empty()
        && peg != "HEAD"
    {
        return Ok(ResultState::Pinned);
    }
    let mut cmd = Command::new("svn");
    cmd.args([
        "info",
        "--no-auth-cache",
        "--show-item",
        "last-changed-revision",
    ]);
    let store = value(p, "ESVN_STORE_DIR");
    if !store.is_empty() {
        cmd.arg("--config-dir")
            .arg(Path::new(store).join(".subversion"));
    }
    let password = value(p, "ESVN_PASSWORD");
    if !value(p, "ESVN_USER").is_empty() {
        cmd.args(["--username", value(p, "ESVN_USER")]);
    }
    let credentials = if password.is_empty() {
        cmd.arg("--non-interactive");
        None
    } else {
        cmd.arg("--force-interactive");
        Some(format!("{password}\n"))
    };
    cmd.arg("--").arg(uri).env("LC_ALL", "C").current_dir("/");
    let result = run_input(&mut cmd, user, credentials.as_deref().map(str::as_bytes))?;
    let new: u64 = result
        .trim()
        .parse()
        .map_err(|_| "invalid remote SVN revision")?;
    Ok(if old >= new {
        ResultState::Unchanged
    } else {
        ResultState::Changed(format!("{old} -> {new}"))
    })
}

fn bzr(p: &Package, user: Option<UserPriv>) -> Result<ResultState, String> {
    if !value(p, "EBZR_REVISION").is_empty() {
        return Ok(ResultState::Pinned);
    }
    let old: u64 = required(p, "EBZR_REVNO")?
        .parse()
        .map_err(|_| "invalid installed Bazaar revision")?;
    let mut cmd = command(required(p, "EBZR_REVNO_CMD")?)?;
    cmd.arg(required(p, "EBZR_REPO_URI")?)
        .env("BZR_LOG", "/dev/null")
        .current_dir("/");
    let result = run(&mut cmd, user)?;
    let new: u64 = result
        .trim()
        .parse()
        .map_err(|_| "invalid remote Bazaar revision")?;
    Ok(if old == new {
        ResultState::Unchanged
    } else {
        ResultState::Changed(format!("{old} -> {new}"))
    })
}

fn checkout_path(p: &Package, top: &str, name: &str) -> Result<PathBuf, String> {
    let base = Path::new(required(p, top)?);
    let path = base.join(required(p, name)?);
    if !path.is_dir() {
        return Err(format!(
            "checkout directory {} is unavailable",
            path.display()
        ));
    }
    Ok(path)
}

fn copy_checkout(
    path: &Path,
    user: Option<UserPriv>,
) -> Result<(tempfile::TempDir, PathBuf), String> {
    let temp = tempfile::tempdir().map_err(|e| format!("cannot create temporary checkout: {e}"))?;
    if let Some(UserPriv(uid, gid)) = user {
        let dir = std::fs::File::open(temp.path()).map_err(|e| e.to_string())?;
        if unsafe { libc::fchown(dir.as_raw_fd(), uid, gid) } != 0 {
            return Err(format!(
                "cannot prepare temporary checkout: {}",
                io::Error::last_os_error()
            ));
        }
    }
    let dest = temp.path().join("checkout");
    let mut cmd = Command::new("cp");
    cmd.args(["-a", "--"]).arg(path).arg(&dest).current_dir("/");
    run(&mut cmd, user)?;
    Ok((temp, dest))
}

fn darcs(p: &Package, user: Option<UserPriv>) -> Result<ResultState, String> {
    let old: u64 = required(p, "EDARCS_PATCHCOUNT")?
        .parse()
        .map_err(|_| "invalid installed Darcs patch count")?;
    let source = checkout_path(p, "EDARCS_TOP_DIR", "EDARCS_LOCALREPO")?;
    let (_temp, workdir) = copy_checkout(&source, user)?;
    let mut cmd = command(required(p, "EDARCS_DARCS_CMD")?)?;
    cmd.args(words(required(p, "EDARCS_UPDATE_CMD")?)?)
        .arg("--all")
        .args(words(value(p, "EDARCS_OPTIONS"))?)
        .arg(required(p, "EDARCS_REPOSITORY")?)
        .current_dir(&workdir);
    run(&mut cmd, user)?;
    let mut cmd = command(required(p, "EDARCS_DARCS_CMD")?)?;
    cmd.args(["show", "repo"]).current_dir(&workdir);
    let output = run(&mut cmd, user)?;
    let new: u64 = output
        .lines()
        .find_map(|line| line.trim().strip_prefix("Num Patches:"))
        .ok_or("Darcs did not report a patch count")?
        .trim()
        .parse()
        .map_err(|_| "invalid Darcs patch count")?;
    Ok(if old == new {
        ResultState::Unchanged
    } else {
        ResultState::Changed(format!("{old} -> {new} patches"))
    })
}

fn cvs_digest(dir: &Path, user: Option<UserPriv>) -> Result<String, String> {
    let mut cmd = Command::new("find");
    cmd.arg(dir)
        .args(["-ipath", "*/CVS/Entries", "-exec", "cat", "{}", "+"]);
    let entries = run(&mut cmd, user)?;
    let mut lines: Vec<_> = entries.lines().collect();
    lines.sort_unstable();
    let mut hash = Sha1::new();
    for line in lines {
        hash.update(line.as_bytes());
        hash.update(b"\n");
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn cvs(p: &Package, user: Option<UserPriv>) -> Result<ResultState, String> {
    if !value(p, "ECVS_DATE").is_empty() {
        return Ok(ResultState::Pinned);
    }
    let old = required(p, "ECVS_VERSION")?;
    if !valid_oid(old) {
        return Err("invalid installed CVS digest".into());
    }
    if !value(p, "ECVS_RUNAS").is_empty() {
        return Err("ECVS_RUNAS cannot be safely applied".into());
    }
    let name = if value(p, "ECVS_LOCALNAME").is_empty() {
        "ECVS_MODULE"
    } else {
        "ECVS_LOCALNAME"
    };
    let source = checkout_path(p, "ECVS_TOP_DIR", name)?;
    let (_temp, workdir) = copy_checkout(&source, user)?;
    let auth = required(p, "ECVS_AUTH")?;
    let cvsuser = required(p, "ECVS_USER")?;
    let server = required(p, "ECVS_SERVER")?;
    let cvs_cmd = required(p, "ECVS_CVS_COMMAND")?;
    let passfile = tempfile::NamedTempFile::new().map_err(|e| e.to_string())?;
    if let Some(UserPriv(uid, gid)) = user
        && unsafe { libc::fchown(passfile.as_file().as_raw_fd(), uid, gid) } != 0
    {
        return Err(format!(
            "cannot prepare CVS authentication: {}",
            io::Error::last_os_error()
        ));
    }
    if !value(p, "ECVS_SSH_HOST_KEY").is_empty() || !value(p, "ECVS_SSH_EXTRA_OPTS").is_empty() {
        return Err("custom CVS SSH options require manual verification".into());
    }
    let mut connection = auth.to_string();
    if !value(p, "ECVS_PROXY").is_empty() {
        connection.push_str(&format!(";proxy={}", value(p, "ECVS_PROXY")));
    }
    if !value(p, "ECVS_PROXY_PORT").is_empty() {
        connection.push_str(&format!(";proxyport={}", value(p, "ECVS_PROXY_PORT")));
    }
    let root = match auth {
        "no" => format!("{cvsuser}@{server}"),
        "local" => format!(":local:{server}"),
        _ => format!(":{connection}:{cvsuser}@{server}"),
    };
    if auth == "pserver" {
        let mut cmd = command(cvs_cmd)?;
        cmd.args(["-f", "-d", &root, "login"])
            .env("CVS_PASSFILE", passfile.path())
            .current_dir(&workdir);
        let password = format!("{}\n", value(p, "ECVS_PASS"));
        run_input(&mut cmd, user, Some(password.as_bytes()))
            .map_err(|_| "CVS login failed".to_string())?;
    }
    let mut cmd = command(cvs_cmd)?;
    cmd.args(["-f", "-d", &root, "update"])
        .args(words(value(p, "ECVS_UP_OPTS"))?);
    if !value(p, "ECVS_LOCAL").is_empty() {
        cmd.arg("-l");
    }
    if !value(p, "ECVS_BRANCH").is_empty() {
        cmd.arg(format!("-r{}", value(p, "ECVS_BRANCH")));
    }
    if !value(p, "ECVS_CLEAN").is_empty() {
        cmd.arg("-C");
    }
    cmd.env("CVS_PASSFILE", passfile.path())
        .current_dir(&workdir);
    run(&mut cmd, user)?;
    let new = cvs_digest(&workdir, user)?;
    Ok(if old.eq_ignore_ascii_case(&new) {
        ResultState::Unchanged
    } else {
        ResultState::Changed(format!("{old} -> {new}"))
    })
}

pub fn check(p: &Package, vcs: &str, user: Option<UserPriv>) -> Result<ResultState, String> {
    match vcs {
        "git" | "git-2" | "git-r3" => git(p, user),
        "mercurial" => mercurial(p, user),
        "subversion" => subversion(p, user),
        "bzr" => bzr(p, user),
        "darcs" => darcs(p, user),
        "cvs" => cvs(p, user),
        _ => Err(format!("unsupported VCS: {vcs}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn available(tool: &str) -> bool {
        Command::new(tool).arg("--version").output().is_ok()
    }

    fn cmd(dir: &Path, name: &str, args: &[&str]) -> String {
        let out = Command::new(name)
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .env("BRZ_EMAIL", "Test <test@example.invalid>")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{name} {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    fn pkg(entries: &[(&str, &str)]) -> Package {
        Package {
            cpv: "app-test/foo-9999".into(),
            cp: "app-test/foo".into(),
            version_atom: "~app-test/foo-9999".into(),
            slot: "0".into(),
            repository: "test".into(),
            vcs: vec![],
            error: String::new(),
            rebuild_error: String::new(),
            env: entries
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<HashMap<_, _>>(),
        }
    }

    #[test]
    fn github_page_only_accepts_plain_repository_urls() {
        assert_eq!(
            github_page("https://github.com/owner/project.git"),
            Some("https://github.com/owner/project".into())
        );
        for uri in [
            "https://github.com@other.test/owner/project",
            "https://token@github.com/owner/project",
            "https://github.com/owner/project?x=1",
            "https://other.test/owner/project",
        ] {
            assert_eq!(github_page(uri), None);
        }
    }

    #[test]
    fn git_checkout_without_default_remote_is_uncheckable() {
        for uri in ["", "  "] {
            let p = pkg(&[("EGIT_VERSION", &"a".repeat(40)), ("EGIT_REPO_URI", uri)]);
            assert!(matches!(
                git(&p, None).unwrap(),
                ResultState::Uncheckable(_)
            ));
        }
    }

    #[test]
    fn git_fixed_revisions_are_pinned_even_when_installed_revision_differs() {
        for (installed, configured) in [
            ("a".repeat(40), "a".repeat(40)),
            ("a".repeat(40), "b".repeat(40)),
            ("a".repeat(64), "b".repeat(64)),
            ("a".repeat(40), "cachyos-11.0-20261204-native".into()),
            ("a".repeat(40), "refs/tags/v1".into()),
        ] {
            let p = pkg(&[
                ("EGIT_VERSION", &installed),
                ("EGIT_COMMIT", &configured),
                ("EGIT_REPO_URI", "/nonexistent"),
            ]);
            assert!(matches!(git(&p, None).unwrap(), ResultState::Pinned));
        }
    }

    #[test]
    fn git_checks_branches_and_annotated_tags() {
        if !available("git") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        cmd(path, "git", &["init", "-b", "main"]);
        cmd(path, "git", &["commit", "--allow-empty", "-m", "one"]);
        let old = cmd(path, "git", &["rev-parse", "HEAD"]);
        cmd(path, "git", &["tag", "-a", "v1", "-m", "tag"]);
        cmd(path, "git", &["commit", "--allow-empty", "-m", "two"]);
        let mut p = pkg(&[
            ("EGIT_VERSION", &old),
            ("EGIT_REPO_URI", path.to_str().unwrap()),
            ("EGIT_BRANCH", "main"),
        ]);
        assert!(matches!(git(&p, None).unwrap(), ResultState::Changed(_)));
        p.env.insert("EGIT_COMMIT".into(), "v1".into());
        assert!(matches!(git(&p, None).unwrap(), ResultState::Pinned));
        p.env.insert("EGIT_COMMIT".into(), "refs/heads/main".into());
        assert!(matches!(git(&p, None).unwrap(), ResultState::Changed(_)));
        p.env.insert("EGIT_COMMIT".into(), "HEAD".into());
        assert!(matches!(git(&p, None).unwrap(), ResultState::Changed(_)));
        p.env.insert("EGIT_COMMIT".into(), old.clone());
        assert!(matches!(git(&p, None).unwrap(), ResultState::Pinned));
    }

    #[test]
    fn mercurial_checks_actual_revision() {
        if !available("hg") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        cmd(path, "hg", &["init"]);
        std::fs::write(path.join("file"), "one").unwrap();
        cmd(path, "hg", &["add", "file"]);
        cmd(path, "hg", &["commit", "-u", "Test", "-m", "one"]);
        let old = cmd(path, "hg", &["id", "-i"]);
        let p = pkg(&[
            ("HG_REV_ID", &old),
            ("EHG_REPO_URI", path.to_str().unwrap()),
            ("EHG_REVISION", "default"),
        ]);
        assert!(matches!(
            mercurial(&p, None).unwrap(),
            ResultState::Unchanged
        ));
        std::fs::write(path.join("file"), "two").unwrap();
        cmd(path, "hg", &["commit", "-u", "Test", "-m", "two"]);
        assert!(matches!(
            mercurial(&p, None).unwrap(),
            ResultState::Changed(_)
        ));
    }

    #[test]
    fn svn_detects_new_path_revision() {
        if !available("svn") || !available("svnadmin") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        cmd(path, "svnadmin", &["create", "repo"]);
        let url = format!("file://{}/repo/project", path.display());
        cmd(path, "svn", &["mkdir", &url, "-m", "one"]);
        let p = pkg(&[("ESVN_WC_REVISION", "1"), ("ESVN_REPO_URI", &url)]);
        assert!(matches!(
            subversion(&p, None).unwrap(),
            ResultState::Unchanged
        ));
        cmd(
            path,
            "svn",
            &["mkdir", &format!("{url}/child"), "-m", "two"],
        );
        assert!(matches!(
            subversion(&p, None).unwrap(),
            ResultState::Changed(_)
        ));
        let pinned = pkg(&[
            ("ESVN_WC_REVISION", "1"),
            ("ESVN_REPO_URI", &format!("{url}@1")),
        ]);
        assert!(matches!(
            subversion(&pinned, None).unwrap(),
            ResultState::Pinned
        ));
    }

    #[test]
    fn svn_credentials_are_provided_over_stdin() {
        if !available("svn") || !available("svnadmin") || !available("svnserve") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        cmd(path, "svnadmin", &["create", "repo"]);
        let file_url = format!("file://{}/repo/project", path.display());
        cmd(path, "svn", &["mkdir", &file_url, "-m", "one"]);
        std::fs::write(
            path.join("repo/conf/svnserve.conf"),
            "[general]\nanon-access = none\nauth-access = write\npassword-db = passwd\n",
        )
        .unwrap();
        std::fs::write(
            path.join("repo/conf/passwd"),
            "[users]\ntest = test-password\n",
        )
        .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let child = Command::new("svnserve")
            .args(["--daemon", "--foreground", "-r"])
            .arg(path)
            .args([
                "--listen-host",
                "127.0.0.1",
                "--listen-port",
                &port.to_string(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        struct Server(std::process::Child);
        impl Drop for Server {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let _server = Server(child);
        for _ in 0..100 {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let url = format!("svn://127.0.0.1:{port}/repo/project");
        let p = pkg(&[
            ("ESVN_WC_REVISION", "1"),
            ("ESVN_REPO_URI", &url),
            ("ESVN_USER", "test"),
            ("ESVN_PASSWORD", "test-password"),
        ]);
        assert!(matches!(
            subversion(&p, None).unwrap(),
            ResultState::Unchanged
        ));
    }

    #[test]
    fn bazaar_checks_revision_number() {
        if !available("brz") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        cmd(path, "brz", &["init"]);
        std::fs::write(path.join("file"), "one").unwrap();
        cmd(path, "brz", &["add", "file"]);
        cmd(path, "brz", &["commit", "-m", "one"]);
        let p = pkg(&[
            ("EBZR_REPO_URI", path.to_str().unwrap()),
            ("EBZR_REVNO", "1"),
            ("EBZR_REVNO_CMD", "brz revno"),
        ]);
        assert!(matches!(bzr(&p, None).unwrap(), ResultState::Unchanged));
        std::fs::write(path.join("file"), "two").unwrap();
        cmd(path, "brz", &["commit", "-m", "two"]);
        assert!(matches!(bzr(&p, None).unwrap(), ResultState::Changed(_)));
    }

    #[test]
    fn darcs_checks_without_modifying_cached_checkout() {
        if !available("darcs") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        std::fs::create_dir(path.join("remote")).unwrap();
        let remote = path.join("remote");
        cmd(&remote, "darcs", &["init"]);
        std::fs::write(remote.join("file"), "one").unwrap();
        cmd(&remote, "darcs", &["add", "file"]);
        cmd(
            &remote,
            "darcs",
            &["record", "--all", "-m", "one", "--author", "Test"],
        );
        cmd(path, "darcs", &["clone", "remote", "cache"]);
        let p = pkg(&[
            ("EDARCS_PATCHCOUNT", "1"),
            ("EDARCS_TOP_DIR", path.to_str().unwrap()),
            ("EDARCS_LOCALREPO", "cache"),
            ("EDARCS_DARCS_CMD", "darcs"),
            ("EDARCS_UPDATE_CMD", "pull"),
            ("EDARCS_REPOSITORY", remote.to_str().unwrap()),
        ]);
        assert!(matches!(darcs(&p, None).unwrap(), ResultState::Unchanged));
        std::fs::write(remote.join("file"), "two").unwrap();
        cmd(
            &remote,
            "darcs",
            &["record", "--all", "-m", "two", "--author", "Test"],
        );
        assert!(matches!(darcs(&p, None).unwrap(), ResultState::Changed(_)));
        assert!(cmd(&path.join("cache"), "darcs", &["show", "repo"]).contains("Num Patches: 1"));
    }

    #[test]
    fn cvs_checks_without_modifying_cached_checkout() {
        if !available("cvs") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = path.join("repo");
        let root = format!(":local:{}", repo.display());
        cmd(path, "cvs", &["-d", &root, "init"]);
        std::fs::create_dir(path.join("source")).unwrap();
        std::fs::write(path.join("source/file"), "one").unwrap();
        cmd(
            &path.join("source"),
            "cvs",
            &[
                "-d", &root, "import", "-m", "one", "module", "vendor", "start",
            ],
        );
        cmd(
            path,
            "cvs",
            &["-d", &root, "checkout", "-d", "cache", "module"],
        );
        let old = cvs_digest(&path.join("cache"), None).unwrap();
        let p = pkg(&[
            ("ECVS_VERSION", &old),
            ("ECVS_TOP_DIR", path.to_str().unwrap()),
            ("ECVS_LOCALNAME", "cache"),
            ("ECVS_AUTH", "local"),
            ("ECVS_USER", "test"),
            ("ECVS_SERVER", repo.to_str().unwrap()),
            ("ECVS_CVS_COMMAND", "cvs"),
            ("ECVS_UP_OPTS", "-dP"),
        ]);
        assert!(matches!(cvs(&p, None).unwrap(), ResultState::Unchanged));
        cmd(
            path,
            "cvs",
            &["-d", &root, "checkout", "-d", "writer", "module"],
        );
        std::fs::write(path.join("writer/file"), "two").unwrap();
        cmd(
            &path.join("writer"),
            "cvs",
            &["commit", "-m", "two", "file"],
        );
        assert!(matches!(cvs(&p, None).unwrap(), ResultState::Changed(_)));
        assert_eq!(
            std::fs::read_to_string(path.join("cache/file")).unwrap(),
            "one"
        );
    }

    #[test]
    fn cvs_pserver_authenticates_with_stdin() {
        if !available("cvs") || !available("openssl") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let repo = path.join("repo");
        let local = format!(":local:{}", repo.display());
        cmd(path, "cvs", &["-d", &local, "init"]);
        std::fs::create_dir(path.join("source")).unwrap();
        std::fs::write(path.join("source/file"), "one").unwrap();
        cmd(
            &path.join("source"),
            "cvs",
            &[
                "-d", &local, "import", "-m", "one", "module", "vendor", "start",
            ],
        );
        let hash = cmd(
            path,
            "openssl",
            &["passwd", "-1", "-salt", "testing", "test-password"],
        );
        std::fs::write(repo.join("CVSROOT/passwd"), format!("test:{hash}:nobody\n")).unwrap();
        cmd(path, "chmod", &["a+rx", "."]);
        cmd(path, "chmod", &["-R", "a+rwX", "repo"]);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server_stop = stop.clone();
        let allowed = format!("--allow-root={}", repo.display());
        let server = thread::spawn(move || {
            while !server_stop.load(std::sync::atomic::Ordering::Relaxed) {
                match listener.accept() {
                    Ok((socket, _)) => {
                        let input = socket.try_clone().unwrap();
                        let _ = Command::new("cvs")
                            .args(["-f", &allowed, "pserver"])
                            .stdin(Stdio::from(std::os::fd::OwnedFd::from(input)))
                            .stdout(Stdio::from(std::os::fd::OwnedFd::from(socket)))
                            .stderr(Stdio::null())
                            .status();
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10))
                    }
                    Err(e) => panic!("CVS server accept failed: {e}"),
                }
            }
        });
        struct Server(
            std::sync::Arc<std::sync::atomic::AtomicBool>,
            Option<thread::JoinHandle<()>>,
        );
        impl Drop for Server {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::Relaxed);
                if let Some(handle) = self.1.take() {
                    let _ = handle.join();
                }
            }
        }
        let _server = Server(stop, Some(server));
        let server_path = format!("127.0.0.1:{}", repo.display());
        let remote = format!(":pserver:test@{server_path}");
        let passfile = path.join("passfile");
        let mut login = Command::new("cvs");
        login
            .args(["-f", "-d", &remote, "login"])
            .env("CVS_PASSFILE", &passfile)
            .env("CVS_CLIENT_PORT", port.to_string())
            .current_dir(path);
        run_input(&mut login, None, Some(b"test-password\n")).unwrap();
        let mut checkout = Command::new("cvs");
        checkout
            .args(["-f", "-d", &remote, "checkout", "-d", "cache", "module"])
            .env("CVS_PASSFILE", &passfile)
            .env("CVS_CLIENT_PORT", port.to_string())
            .current_dir(path);
        run(&mut checkout, None).unwrap();
        let old = cvs_digest(&path.join("cache"), None).unwrap();
        let wrapper = path.join("cvs-wrapper");
        std::fs::write(
            &wrapper,
            format!("#!/bin/sh\nexport CVS_CLIENT_PORT={port}\nexec cvs \"$@\"\n"),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let p = pkg(&[
            ("ECVS_VERSION", &old),
            ("ECVS_TOP_DIR", path.to_str().unwrap()),
            ("ECVS_LOCALNAME", "cache"),
            ("ECVS_AUTH", "pserver"),
            ("ECVS_USER", "test"),
            ("ECVS_SERVER", &server_path),
            ("ECVS_PASS", "test-password"),
            ("ECVS_CVS_COMMAND", wrapper.to_str().unwrap()),
            ("ECVS_UP_OPTS", "-dP"),
        ]);
        assert!(matches!(cvs(&p, None).unwrap(), ResultState::Unchanged));
    }
}

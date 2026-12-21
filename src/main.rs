mod vcs;

use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{self, IsTerminal, Write};
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

const DISCOVERY: &str = include_str!("discover.py");

#[derive(Debug, Deserialize)]
struct Discovery {
    packages: Vec<Package>,
    errors: Vec<String>,
    default_options: Vec<String>,
    userpriv: Option<(u32, u32)>,
}

#[derive(Debug, Deserialize)]
struct Package {
    cpv: String,
    cp: String,
    version_atom: String,
    slot: String,
    repository: String,
    vcs: Vec<String>,
    env: HashMap<String, String>,
    error: String,
    rebuild_error: String,
}

#[derive(Default, Debug, PartialEq)]
struct Roots(BTreeMap<&'static str, OsString>);

impl Roots {
    fn from_args(args: &[OsString]) -> Result<Self, String> {
        let names = [
            ("--root", "ROOT"),
            ("--config-root", "PORTAGE_CONFIGROOT"),
            ("--sysroot", "SYSROOT"),
            ("--prefix", "EPREFIX"),
        ];
        let mut roots = BTreeMap::new();
        let mut i = 0;
        while i < args.len() {
            if let Some(arg) = args[i].to_str() {
                for (option, key) in names {
                    if arg == option {
                        i += 1;
                        let value = args
                            .get(i)
                            .ok_or_else(|| format!("{option} requires a value"))?;
                        roots.insert(key, value.clone());
                        break;
                    }
                    if let Some(value) = arg.strip_prefix(&format!("{option}=")) {
                        roots.insert(key, value.into());
                        break;
                    }
                }
            }
            i += 1;
        }
        Ok(Self(roots))
    }

    fn emerge_args(&self) -> Vec<OsString> {
        self.0
            .iter()
            .flat_map(|(key, value)| {
                let flag = match *key {
                    "ROOT" => "--root",
                    "PORTAGE_CONFIGROOT" => "--config-root",
                    "SYSROOT" => "--sysroot",
                    "EPREFIX" => "--prefix",
                    _ => unreachable!(),
                };
                [OsString::from(flag), value.clone()]
            })
            .collect()
    }
}

fn discover(roots: &Roots) -> Result<Discovery, String> {
    let output = Command::new("/usr/bin/python3")
        .args(["-c", DISCOVERY])
        .envs(roots.0.iter().map(|(key, value)| (OsStr::new(key), value)))
        .output()
        .map_err(|e| format!("could not start Portage helper: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "Portage helper failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    if !output.stderr.is_empty() {
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("invalid output from Portage helper: {e}"))
}

fn atom(p: &Package) -> Result<String, String> {
    fn safe(s: &str) -> bool {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._+-/".contains(&b))
    }
    if !safe(&p.cp) || p.cp.matches('/').count() != 1 || !safe(&p.slot) || p.slot.contains('/') {
        return Err("invalid package identity or slot".into());
    }
    if !p.version_atom.starts_with('~') || !safe(&p.version_atom[1..]) {
        return Err("invalid package version atom".into());
    }
    if !p.repository.is_empty() && (!safe(&p.repository) || p.repository.contains('/')) {
        return Err("invalid repository name".into());
    }
    Ok(format!("{}:{}", p.cp, p.slot))
}

struct Checked {
    updates: Vec<String>,
    excludes: Vec<String>,
    incomplete: bool,
}

fn redact_error(p: &Package, error: &str) -> String {
    let mut error = error.to_string();
    for (key, value) in &p.env {
        if key.ends_with("PASS") || key.ends_with("PASSWORD") {
            if !value.is_empty() {
                error = error.replace(value, "[redacted]");
            }
        } else if key.ends_with("URI") || key == "EDARCS_REPOSITORY" {
            for uri in value.split_whitespace() {
                if let Some((_, rest)) = uri.split_once("://")
                    && let Some((userinfo, _)) = rest.split_once('@')
                    && !userinfo.contains('/')
                    && !userinfo.is_empty()
                {
                    error = error.replace(userinfo, "[redacted]");
                }
            }
        }
    }
    error
}

fn color(text: &str, code: &str, enabled: bool) -> String {
    if enabled {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

fn check_packages(discovery: &Discovery, jobs: usize, colors: bool) -> Checked {
    let mut incomplete = !discovery.errors.is_empty();
    for error in &discovery.errors {
        eprintln!("smart-live-rebuild-rs: unknown: {error}");
    }
    let user = discovery.userpriv.map(|(uid, gid)| vcs::UserPriv(uid, gid));
    let next = AtomicUsize::new(0);
    let (send, receive) = mpsc::channel();
    let mut results = Vec::new();
    std::thread::scope(|scope| {
        for _ in 0..jobs.min(discovery.packages.len()) {
            let send = send.clone();
            let next = &next;
            scope.spawn(move || {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(p) = discovery.packages.get(index) else {
                        break;
                    };
                    eprintln!(
                        "{} [{}:{}] checking {}",
                        color("->", "36", colors),
                        p.cp,
                        p.slot,
                        p.vcs.join(", ")
                    );
                    let checks = if !p.error.is_empty() {
                        vec![("metadata".to_string(), Err(p.error.clone()))]
                    } else {
                        p.vcs
                            .iter()
                            .map(|v| (v.clone(), vcs::check(p, v, user)))
                            .collect()
                    };
                    if send.send((index, checks)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(send);
        results.extend(receive);
    });
    results.sort_by_key(|(index, _)| *index);
    let mut updates = Vec::new();
    let mut excludes = Vec::new();
    for (index, checks) in results {
        let p = &discovery.packages[index];
        let mut needs_rebuild = false;
        for (backend, result) in checks {
            match result {
                Ok(vcs::ResultState::Unchanged) => {
                    eprintln!(
                        "{} [{}:{}] at installed revision (no changes)",
                        color("-->", "32", colors),
                        p.cp,
                        p.slot
                    );
                }
                Ok(vcs::ResultState::Pinned) => {}
                Ok(vcs::ResultState::Uncheckable(reason)) => {
                    eprintln!(
                        "{} {} [{backend}]: cannot check; skipping: {}",
                        color("!!!", "31", colors),
                        p.cpv,
                        redact_error(p, &reason)
                    );
                    incomplete = true;
                }
                Ok(vcs::ResultState::Unavailable(reason)) => {
                    eprintln!(
                        "{} {} [{backend}]: remote not found or inaccessible; skipping: {}",
                        color("!!!", "31", colors),
                        p.cpv,
                        redact_error(p, &reason)
                    );
                    incomplete = true;
                }
                Ok(vcs::ResultState::Changed(reason)) => {
                    eprintln!(
                        "{} [{}:{}] update {reason}",
                        color("-->", "32", colors),
                        p.cp,
                        p.slot
                    );
                    needs_rebuild = true;
                }
                Err(e) => {
                    eprintln!(
                        "{} {} [{backend}]: unknown: {}",
                        color("!!!", "31", colors),
                        p.cpv,
                        redact_error(p, &e)
                    );
                    needs_rebuild = true;
                }
            }
        }
        if needs_rebuild {
            if !p.rebuild_error.is_empty() {
                eprintln!(
                    "smart-live-rebuild-rs: {}: cannot offer rebuild: {}",
                    p.cpv, p.rebuild_error
                );
                incomplete = true;
                continue;
            }
            match atom(p) {
                Ok(atom) => {
                    updates.push(atom);
                    excludes.push(format!("{}:{}", p.cp, p.slot));
                }
                Err(e) => {
                    eprintln!(
                        "smart-live-rebuild-rs: {}: cannot offer rebuild: {e}",
                        p.cpv
                    );
                    incomplete = true;
                }
            }
        }
    }
    eprintln!(
        "{} Found {} packages to rebuild (out of {} live packages).",
        color("***", "32", colors),
        updates.len(),
        discovery.packages.len()
    );
    Checked {
        updates,
        excludes,
        incomplete,
    }
}

fn allows_rebuild(args: &[OsString]) -> bool {
    for arg in args {
        let arg = arg.to_string_lossy();
        if matches!(
            arg.as_ref(),
            "--pretend"
                | "--fetchonly"
                | "--fetch-all-uri"
                | "--buildpkgonly"
                | "--help"
                | "--version"
                | "--info"
                | "--search"
                | "--searchdesc"
                | "--sync"
                | "--metadata"
                | "--regen"
                | "--depclean"
                | "--unmerge"
                | "--clean"
                | "--prune"
                | "--deselect"
                | "--config"
                | "--list-sets"
                | "--status"
                | "--check-news"
                | "--moo"
                | "--rage-clean"
        ) || [
            "--pretend=y",
            "--fetchonly=y",
            "--fetch-all-uri=y",
            "--buildpkgonly=y",
        ]
        .contains(&arg.as_ref())
            || (arg.starts_with('-')
                && !arg.starts_with("--")
                && arg.chars().any(|c| "pfFBsShiVCcP".contains(c)))
        {
            return false;
        }
    }
    true
}

fn status_code(status: std::process::ExitStatus) -> u8 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(1))
        .clamp(0, 255) as u8
}

struct Standalone {
    jobs: usize,
    pretend: bool,
    color: bool,
    emerge_args: Vec<OsString>,
}

fn standalone_options(args: &[OsString]) -> Result<Standalone, String> {
    let mut opts = Standalone {
        jobs: std::thread::available_parallelism()
            .map_err(|e| format!("cannot determine available CPU threads: {e}"))?
            .get(),
        pretend: false,
        color: io::stderr().is_terminal() && env::var_os("NO_COLOR").is_none(),
        emerge_args: Vec::new(),
    };
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let s = arg.to_str().ok_or("options must be UTF-8")?;
        if s == "--" {
            opts.emerge_args.extend(iter.cloned());
            break;
        } else if s == "-p" || s == "--pretend" {
            opts.pretend = true;
        } else if s == "-C" || s == "--no-color" {
            opts.color = false;
        } else if s == "-j"
            || s == "--jobs"
            || s.starts_with("--jobs=")
            || (s.starts_with("-j") && s.len() > 2)
        {
            let value = if s == "-j" || s == "--jobs" {
                iter.next()
                    .and_then(|v| v.to_str())
                    .ok_or("missing value for --jobs")?
            } else if let Some(value) = s.strip_prefix("--jobs=") {
                value
            } else {
                &s[2..]
            };
            opts.jobs = value
                .parse()
                .map_err(|_| "--jobs must be a positive integer")?;
            if opts.jobs == 0 {
                return Err("--jobs must be a positive integer".into());
            }
        } else {
            return Err(format!(
                "unknown option {s}; use -- to pass options to emerge"
            ));
        }
    }
    Ok(opts)
}

fn run_standalone(args: &[OsString]) -> Result<u8, String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "Usage: smart-live-rebuild-rs [-j JOBS] [-p] [-C] [-- EMERGE_OPTIONS]\n  -j, --jobs N    parallel VCS checks (default: available CPU threads)\n  -p, --pretend   list packages without emerging\n  -C, --no-color  disable color"
        );
        return Ok(0);
    }
    let opts = standalone_options(args)?;
    let roots = Roots::from_args(&opts.emerge_args)?;
    let discovery = discover(&roots)?;
    eprintln!(
        "{} Updating repositories using {} parallel jobs...",
        color("***", "32", opts.color),
        opts.jobs
    );
    let checked = check_packages(&discovery, opts.jobs, opts.color);
    if opts.pretend {
        for atom in &checked.updates {
            println!("{atom}");
        }
        return Ok(u8::from(checked.incomplete));
    }
    if checked.updates.is_empty() {
        return Ok(u8::from(checked.incomplete));
    }
    eprintln!(
        "{} emerge --ignore-default-opts --ask --verbose --oneshot --getbinpkg=n --usepkg-exclude '{}' [additional options] {}",
        color("->", "36", opts.color),
        checked.excludes.join(" "),
        checked.updates.join(" ")
    );
    let status = Command::new("/usr/bin/emerge")
        .args([
            "--ignore-default-opts",
            "--ask",
            "--verbose",
            "--oneshot",
            "--getbinpkg=n",
            "--usepkg-exclude",
        ])
        .arg(checked.excludes.join(" "))
        .args(&opts.emerge_args)
        .args(&checked.updates)
        .status()
        .map_err(|e| format!("could not run emerge: {e}"))?;
    let code = status_code(status);
    Ok(if code == 0 && checked.incomplete {
        1
    } else {
        code
    })
}

fn run() -> Result<u8, String> {
    let mut arguments = env::args_os();
    let executable = arguments.next().unwrap_or_default();
    let args: Vec<OsString> = arguments.collect();
    if std::path::Path::new(&executable).file_name() != Some(OsStr::new("emerge")) {
        return run_standalone(&args);
    }
    let status = Command::new("/usr/bin/emerge")
        .args(&args)
        .status()
        .map_err(|e| format!("could not run /usr/bin/emerge: {e}"))?;
    let original_code = status_code(status);
    let initial_roots = Roots::from_args(&args)?;
    let mut discovery = match discover(&initial_roots) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("smart-live-rebuild-rs: {e}");
            return Ok(if original_code == 0 { 1 } else { original_code });
        }
    };
    let mut effective_args: Vec<OsString> = discovery
        .default_options
        .iter()
        .map(OsString::from)
        .collect();
    effective_args.extend(args.iter().cloned());
    let roots = Roots::from_args(&effective_args)?;
    if roots != initial_roots {
        discovery = discover(&roots)?;
    }
    let safe_to_rebuild = allows_rebuild(&effective_args);
    let checked = check_packages(
        &discovery,
        std::thread::available_parallelism()
            .map_err(|e| format!("cannot determine available CPU threads: {e}"))?
            .get(),
        io::stderr().is_terminal() && env::var_os("NO_COLOR").is_none(),
    );
    if checked.updates.is_empty()
        || !status.success()
        || !safe_to_rebuild
        || !io::stdin().is_terminal()
        || !io::stderr().is_terminal()
    {
        if !checked.updates.is_empty() {
            eprintln!("smart-live-rebuild-rs: rebuild not offered for this invocation");
        }
        return Ok(if original_code == 0 && checked.incomplete {
            1
        } else {
            original_code
        });
    }
    eprint!("Rebuild the changed or uncertain live packages from source? [y/N] ");
    io::stderr()
        .flush()
        .map_err(|e| format!("prompt failed: {e}"))?;
    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .map_err(|e| format!("could not read answer: {e}"))?;
    if !matches!(answer.trim(), "y" | "Y" | "yes" | "YES") {
        return Ok(if checked.incomplete { 1 } else { original_code });
    }
    let status = Command::new("/usr/bin/emerge")
        .args(roots.emerge_args())
        .args([
            "--ignore-default-opts",
            "--ask",
            "--verbose",
            "--oneshot",
            "--getbinpkg=n",
            "--usepkg-exclude",
        ])
        .arg(checked.excludes.join(" "))
        .args(&checked.updates)
        .status()
        .map_err(|e| format!("could not run rebuild: {e}"))?;
    let code = status_code(status);
    Ok(if code == 0 && checked.incomplete {
        1
    } else {
        code
    })
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("smart-live-rebuild-rs: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_root_options_with_command_line_precedence() {
        let args = ["--root=/one", "--sysroot", "/build", "--root", "/two"]
            .into_iter()
            .map(OsString::from)
            .collect::<Vec<_>>();
        let roots = Roots::from_args(&args).unwrap();
        assert_eq!(roots.0["ROOT"], "/two");
        assert_eq!(roots.0["SYSROOT"], "/build");
        assert!(Roots::from_args(&["--root".into()]).is_err());
    }

    #[test]
    fn no_rebuild_offer_for_read_only_commands() {
        for arg in [
            "--pretend",
            "-avp",
            "-f",
            "--fetchonly=y",
            "--sync",
            "--list-sets",
        ] {
            assert!(!allows_rebuild(&[arg.into()]), "{arg}");
        }
        assert!(allows_rebuild(&["--ask".into(), "app-test/foo".into()]));
    }

    #[test]
    fn failed_checks_and_multiple_backends_offer_one_rebuild() {
        let package = Package {
            cpv: "app-test/foo-9999".into(),
            cp: "app-test/foo".into(),
            version_atom: "~app-test/foo-9999".into(),
            slot: "0".into(),
            repository: "test".into(),
            vcs: vec!["git-r3".into(), "mercurial".into()],
            env: HashMap::new(),
            error: String::new(),
            rebuild_error: String::new(),
        };
        let discovery = Discovery {
            packages: vec![package],
            errors: vec![],
            default_options: vec![],
            userpriv: None,
        };
        let result = check_packages(&discovery, 1, false);
        assert_eq!(result.updates, ["app-test/foo:0"]);
        assert_eq!(result.excludes, ["app-test/foo:0"]);
        assert!(!result.incomplete);
    }

    #[test]
    fn standalone_options_accept_jobs_and_forward_emerge_args() {
        let options =
            standalone_options(&["-j16".into(), "-p".into(), "--".into(), "--ask".into()]).unwrap();
        assert_eq!(options.jobs, 16);
        assert!(options.pretend);
        assert_eq!(options.emerge_args, ["--ask"]);
        assert!(standalone_options(&["-j0".into()]).is_err());
    }

    #[test]
    fn unavailable_package_does_not_block_other_updates() {
        let package = |name: &str, rebuild_error: &str| Package {
            cpv: format!("app-test/{name}-9999"),
            cp: format!("app-test/{name}"),
            version_atom: format!("~app-test/{name}-9999"),
            slot: "0".into(),
            repository: "old-repo".into(),
            vcs: vec!["git-r3".into()],
            env: HashMap::new(),
            error: String::new(),
            rebuild_error: rebuild_error.into(),
        };
        let discovery = Discovery {
            packages: vec![
                package("missing", "no visible ebuild"),
                package("present", ""),
            ],
            errors: vec![],
            default_options: vec![],
            userpriv: None,
        };
        let checked = check_packages(&discovery, 1, false);
        assert_eq!(checked.updates, ["app-test/present:0"]);
        assert!(checked.incomplete);
    }

    #[test]
    fn standalone_defaults_to_available_parallelism() {
        assert_eq!(
            standalone_options(&[]).unwrap().jobs,
            std::thread::available_parallelism().unwrap().get()
        );
    }

    #[test]
    fn git_checkout_without_default_remote_is_not_offered() {
        let package = Package {
            cpv: "app-test/falcond-2.0.14".into(),
            cp: "app-test/falcond".into(),
            version_atom: "~app-test/falcond-2.0.14".into(),
            slot: "0".into(),
            repository: "test".into(),
            vcs: vec!["git-r3".into()],
            env: HashMap::from([
                ("EGIT_VERSION".into(), "a".repeat(40)),
                ("EGIT_REPO_URI".into(), String::new()),
            ]),
            error: String::new(),
            rebuild_error: String::new(),
        };
        let discovery = Discovery {
            packages: vec![package],
            errors: vec![],
            default_options: vec![],
            userpriv: None,
        };
        let checked = check_packages(&discovery, 1, false);
        assert!(checked.updates.is_empty());
        assert!(checked.incomplete);
    }
}

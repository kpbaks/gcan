//! Walk the gcroots tree and group the roots.

use clap::ValueEnum;
use std::collections::HashMap;
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Direnv,
    Single,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum SourceKind {
    Direnv,
    GitHooks,
    HomeManager,
    Tack,
    NixBuild,
    Unknown,
}

impl SourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SourceKind::Direnv => "direnv",
            SourceKind::GitHooks => "git-hooks",
            SourceKind::HomeManager => "home-manager",
            SourceKind::Tack => "tack",
            SourceKind::NixBuild => "nix-build",
            SourceKind::Unknown => "unknown",
        }
    }
}

/// One logical group of GC roots (a direnv project, or a single standalone root).
pub struct Group {
    /// Grouping identity (project dir for direnv, indirect path for single).
    pub key: String,
    /// Display location.
    pub loc: String,
    pub kind: Kind,
    /// Deduplicated, sorted `/nix/store/...` paths of the group's members.
    pub members: Vec<String>,
    /// Deduplicated, sorted indirect symlink paths (what `--delete`/`-p` act on).
    pub links: Vec<String>,
    /// Newest member mtime (epoch seconds).
    pub newest_mtime: u64,
    /// Number of raw roots collapsed into this group.
    pub count: usize,
    /// Every member sits in a user-writable directory.
    pub writable: bool,
    /// Any member must never be offered for deletion: a `current-*`/`booted-*`
    /// root, the active generation of a profile, or a regenerable nix pin.
    pub protected: bool,
}

impl Group {
    /// Removable by the current user: writable everywhere and not protected.
    pub fn deletable(&self) -> bool {
        self.writable && !self.protected
    }

    /// Cache key: the immutable member set determines the union closure size.
    pub fn member_key(&self) -> String {
        self.members.join("\n")
    }
}

/// Accumulator used while folding raw roots into groups.
struct Acc {
    loc: String,
    kind: Kind,
    members: Vec<String>,
    links: Vec<String>,
    newest_mtime: u64,
    count: usize,
    writable: bool,
    protected: bool,
}

/// Walk `gcroots` and return the grouped roots. Already-deleted (dangling)
/// roots awaiting GC are skipped.
pub fn scan(gcroots: &Path) -> Vec<Group> {
    let mut links = Vec::new();
    collect_symlinks(gcroots, &mut links);
    links.sort();

    let mut groups: HashMap<String, Acc> = HashMap::new();

    for link in &links {
        let Some(indirect) = read_indirect(link) else {
            continue;
        };

        // Skip roots whose indirect symlink entry is already gone (deleted,
        // awaiting `nix-collect-garbage`). lstat succeeds for a dangling symlink.
        if fs::symlink_metadata(&indirect).is_err() {
            continue;
        }

        let final_store = fs::canonicalize(link).ok().and_then(|p| store_path(&p));
        let mtime = mtime_secs(&indirect)
            .or_else(|| mtime_secs(link))
            .unwrap_or(0);
        let writable = indirect.parent().map(access_wx).unwrap_or(false);
        let protected = is_protected_root(&indirect);

        let indirect_str = indirect.to_string_lossy().into_owned();
        let (key, loc, kind) = classify(&indirect_str);

        let acc = groups.entry(key).or_insert_with(|| Acc {
            loc,
            kind,
            members: Vec::new(),
            links: Vec::new(),
            newest_mtime: 0,
            count: 0,
            writable: true,
            protected: false,
        });
        if let Some(f) = final_store {
            acc.members.push(f);
        }
        acc.links.push(indirect_str);
        acc.newest_mtime = acc.newest_mtime.max(mtime);
        acc.count += 1;
        acc.writable &= writable;
        acc.protected |= protected;
    }

    let mut out: Vec<Group> = groups
        .into_iter()
        .map(|(key, mut a)| {
            a.members.sort();
            a.members.dedup();
            a.links.sort();
            a.links.dedup();
            Group {
                key,
                loc: a.loc,
                kind: a.kind,
                members: a.members,
                links: a.links,
                newest_mtime: a.newest_mtime,
                count: a.count,
                writable: a.writable,
                protected: a.protected,
            }
        })
        .collect();
    out.sort_by(|x, y| x.key.cmp(&y.key));
    out
}

/// Recursively collect every symlink under `dir`, descending only into real
/// directories (never following a symlinked directory).
fn collect_symlinks(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(md) = fs::symlink_metadata(&path) else {
            continue;
        };
        let ft = md.file_type();
        if ft.is_symlink() {
            out.push(path);
        } else if ft.is_dir() {
            collect_symlinks(&path, out);
        }
    }
}

/// Read a symlink one level, resolving a relative target against its directory.
fn read_indirect(link: &Path) -> Option<PathBuf> {
    let raw = fs::read_link(link).ok()?;
    if raw.is_absolute() {
        Some(raw)
    } else {
        Some(link.parent()?.join(raw))
    }
}

/// Reduce a fully resolved path to its `/nix/store/<name>` root, or `None` if it
/// is not under the store.
fn store_path(canonical: &Path) -> Option<String> {
    let rest = canonical.to_str()?.strip_prefix("/nix/store/")?;
    let comp = rest.split('/').next()?;
    if comp.is_empty() {
        None
    } else {
        Some(format!("/nix/store/{comp}"))
    }
}

/// mtime (epoch seconds, truncated) of a path's own lstat.
fn mtime_secs(path: &Path) -> Option<u64> {
    let md = fs::symlink_metadata(path).ok()?;
    let t = md.modified().ok()?;
    Some(t.duration_since(UNIX_EPOCH).ok()?.as_secs())
}

/// Whether the current user can unlink entries in `dir` (write + execute).
fn access_wx(dir: &Path) -> bool {
    let Ok(c) = CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(c.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

/// Whether an indirect root must never be offered for deletion: a named
/// `current-*`/`booted-*` root, the live generation of any profile, or a
/// regenerable nix pin.
fn is_protected_root(indirect: &Path) -> bool {
    let name_protected = indirect
        .file_name()
        .and_then(|n| n.to_str())
        .map(is_protected)
        .unwrap_or(false);
    name_protected || is_active_profile_generation(indirect) || is_regenerable_pin(indirect)
}

/// A protected "current" root (by name) that must never be offered for deletion.
fn is_protected(name: &str) -> bool {
    name == "current"
        || name.starts_with("current-")
        || name.ends_with("-current")
        || name.starts_with("booted-")
}

/// Split a profile generation link name `"<name>-<N>-link"` into its profile
/// `<name>`, or `None` if it is not a generation link (`<N>` must be all digits).
fn profile_generation_name(file: &str) -> Option<&str> {
    let stem = file.strip_suffix("-link")?;
    let (name, generation) = stem.rsplit_once('-')?;
    if name.is_empty() || generation.is_empty() || !generation.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(name)
}

/// Whether `indirect` is the *live* generation of a profile — the one the bare
/// `<name>` sibling symlink currently points at (e.g. `profile` -> `profile-53-link`,
/// `system` -> `system-181-link`). Deleting it would unroot the in-use profile,
/// so it is protected just like `current-system`.
fn is_active_profile_generation(indirect: &Path) -> bool {
    let Some(file) = indirect.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let Some(name) = profile_generation_name(file) else {
        return false;
    };
    let Some(parent) = indirect.parent() else {
        return false;
    };
    // Read the bare `<name>` symlink one level; it points at the active link.
    match fs::read_link(parent.join(name)) {
        Ok(target) => target.file_name().and_then(|n| n.to_str()) == Some(file),
        Err(_) => false,
    }
}

/// Nix's global flake-registry cache. It is a real store root, but nix
/// re-creates it on demand, so deleting it reclaims nothing lasting and only
/// clutters the list — never offer it.
fn is_regenerable_pin(indirect: &Path) -> bool {
    indirect.file_name().and_then(|n| n.to_str()) == Some("flake-registry.json")
}

pub fn source_kind(kind: Kind, loc: &str, home: Option<&Path>) -> SourceKind {
    if kind == Kind::Direnv {
        return SourceKind::Direnv;
    }

    let path = Path::new(loc);
    let home = home.filter(|home| !home.as_os_str().is_empty());
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let parent = path.parent();
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let profiles = parent.is_some_and(|parent| {
        parent.file_name().is_some_and(|name| name == "profiles")
            || (parent
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|name| name == "per-user")
                && parent
                    .parent()
                    .and_then(Path::parent)
                    .and_then(Path::file_name)
                    .is_some_and(|name| name == "profiles"))
    });
    let home_manager = profiles
        && name
            .strip_prefix("home-manager-")
            .and_then(|s| s.strip_suffix("-link"))
            .is_some_and(digits);
    let tack_state = home
        .and_then(|home| path.strip_prefix(home.join(".local/state/tack")).ok())
        .is_some_and(|rest| {
            let mut parts = rest.components();
            matches!(parts.next(), Some(Component::Normal(_)))
                && matches!(parts.next(), Some(Component::Normal(s)) if s == "gcroots")
                && matches!(parts.next(), Some(Component::Normal(_)))
                && parts.all(|part| matches!(part, Component::Normal(_)))
        });
    let tack_project = name == "patched"
        && parent.and_then(Path::file_name).and_then(|s| s.to_str()) == Some(".tack");
    let result = name == "result"
        || name.strip_prefix("result-").is_some_and(|suffix| {
            let mut parts = suffix.splitn(2, '-');
            let first = parts.next().unwrap_or("");
            let output = |s: &str| {
                s.bytes()
                    .next()
                    .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
                    && s.bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'+')
                    })
            };
            if digits(first) {
                parts.next().is_none_or(output)
            } else {
                output(suffix)
            }
        });

    if name == ".pre-commit-config.yaml" {
        SourceKind::GitHooks
    } else if home_manager {
        SourceKind::HomeManager
    } else if tack_state || tack_project {
        SourceKind::Tack
    } else if result {
        SourceKind::NixBuild
    } else {
        SourceKind::Unknown
    }
}

/// Determine the group key, display location, and kind for an indirect path.
fn classify(indirect: &str) -> (String, String, Kind) {
    if let Some(idx) = indirect.find("/.direnv/") {
        let key = indirect[..idx].to_string();
        let loc = format!("{key}/.direnv/");
        (key, loc, Kind::Direnv)
    } else {
        (indirect.to_string(), indirect.to_string(), Kind::Single)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_patterns() {
        assert!(is_protected("current"));
        assert!(is_protected("current-system"));
        assert!(is_protected("current-home"));
        assert!(is_protected("booted-system"));
        assert!(is_protected("hm-current"));
        assert!(!is_protected("home-manager-17-link"));
        assert!(!is_protected("result-1"));
        assert!(!is_protected("flake-profile-abc"));
    }

    #[test]
    fn profile_generation_parsing() {
        assert_eq!(profile_generation_name("profile-53-link"), Some("profile"));
        assert_eq!(profile_generation_name("system-181-link"), Some("system"));
        assert_eq!(
            profile_generation_name("home-manager-17-link"),
            Some("home-manager")
        );
        // Not generation links: no `-link` suffix, or no numeric generation.
        assert_eq!(profile_generation_name("profile"), None);
        assert_eq!(profile_generation_name("profile-link"), None);
        assert_eq!(profile_generation_name("result-1"), None);
        assert_eq!(profile_generation_name("-1-link"), None);
        // Syntactically a generation link; protection still hinges on whether a
        // live sibling symlink points at it (here none does).
        assert_eq!(
            profile_generation_name("flake-tmp-profile.602839-1-link"),
            Some("flake-tmp-profile.602839")
        );
    }

    #[test]
    fn regenerable_pin() {
        assert!(is_regenerable_pin(Path::new(
            "/home/u/.cache/nix/flake-registry.json"
        )));
        assert!(is_regenerable_pin(Path::new(
            "/root/.cache/nix/flake-registry.json"
        )));
        assert!(!is_regenerable_pin(Path::new("/home/u/proj/result-1")));
    }

    #[test]
    fn classify_direnv_vs_single() {
        let (k, l, kind) = classify("/home/u/proj/.direnv/flake-inputs/xyz-source");
        assert_eq!(k, "/home/u/proj");
        assert_eq!(l, "/home/u/proj/.direnv/");
        assert!(kind == Kind::Direnv);

        let (k, l, kind) = classify("/home/u/proj/result-1");
        assert_eq!(k, "/home/u/proj/result-1");
        assert_eq!(l, "/home/u/proj/result-1");
        assert!(kind == Kind::Single);
    }

    #[test]
    fn source_kind_names_match_clap_values() {
        let cases = [
            (SourceKind::Direnv, "direnv"),
            (SourceKind::GitHooks, "git-hooks"),
            (SourceKind::HomeManager, "home-manager"),
            (SourceKind::Tack, "tack"),
            (SourceKind::NixBuild, "nix-build"),
            (SourceKind::Unknown, "unknown"),
        ];
        assert_eq!(SourceKind::value_variants().len(), cases.len());
        for (kind, name) in cases {
            assert_eq!(kind.as_str(), name);
            assert_eq!(kind.to_possible_value().unwrap().get_name(), name);
        }
    }

    #[test]
    fn source_kind_standalone_heuristics() {
        use SourceKind::{GitHooks, HomeManager, NixBuild, Tack, Unknown};

        let cases = [
            ("/project/.pre-commit-config.yaml", GitHooks),
            ("/project/.pre-commit-config.yaml.bak", Unknown),
            ("/project/.pre-commit-config.yml", Unknown),
            ("/project/.pre-commit-config.yaml/child", Unknown),
            ("/nix/var/nix/profiles/home-manager-42-link", HomeManager),
            ("/nix/var/nix/profiles/home-manager-0-link", HomeManager),
            (
                "/nix/var/nix/profiles/per-user/alice/home-manager-1-link",
                HomeManager,
            ),
            (
                "/nix/var/nix/notprofiles/per-user/alice/home-manager-1-link",
                Unknown,
            ),
            ("/nix/var/nix/profiles/home-manager--link", Unknown),
            ("/nix/var/nix/profiles/home-manager-1x-link", Unknown),
            ("/nix/var/nix/profiles/home-manager-١-link", Unknown),
            ("/nix/var/nix/profiles/home-manager-1-link-old", Unknown),
            ("/nix/var/nix/notprofiles/home-manager-1-link", Unknown),
            ("/nix/var/nix/profiles/other-home-manager-1-link", Unknown),
            ("/home/user/.local/state/tack/abc/gcroots/nixpkgs", Tack),
            (
                "/home/user/.local/state/tack/abc/gcroots/inputs/nixpkgs",
                Tack,
            ),
            ("/home/user/.local/state/tack/abc/gcroots", Unknown),
            ("/home/user/.local/state/tack/gcroots/nixpkgs", Unknown),
            (
                "/home/user/.local/state/tack/abc/not-gcroots/nixpkgs",
                Unknown,
            ),
            ("/home/other/.local/state/tack/abc/gcroots/nixpkgs", Unknown),
            (
                "/home/user/.local/state/tack/../abc/gcroots/nixpkgs",
                Unknown,
            ),
            ("/home/user/.local/state/tack/abc/gcroots/../root", Unknown),
            ("/project/.tack/patched", Tack),
            ("/project/.tack/patched/child", Unknown),
            ("/project/not.tack/patched", Unknown),
            ("/project/.tack/patched-old", Unknown),
            ("/project/result", NixBuild),
            ("/project/result-1", NixBuild),
            ("/project/result-dev", NixBuild),
            ("/project/result-2-dev", NixBuild),
            ("/project/result-12-lib_debug", NixBuild),
            ("/project/result-1dev", NixBuild),
            ("/project/result-2-3.lib+debug", NixBuild),
            ("/project/result-_dev", NixBuild),
            ("/project/results", Unknown),
            ("/project/my-result", Unknown),
            ("/project/result-", Unknown),
            ("/project/result-1-", Unknown),
            ("/project/result--dev", Unknown),
            ("/project/result-.dev", Unknown),
            ("/project/result-1-+dev", Unknown),
            ("/project/result-dev!", Unknown),
            ("/project/result-1/child", Unknown),
        ];
        for (loc, expected) in cases {
            assert_eq!(
                source_kind(Kind::Single, loc, Some(Path::new("/home/user"))),
                expected,
                "{loc}"
            );
        }
    }

    #[test]
    fn source_kind_home_and_precedence() {
        let tack = "/home/user/.local/state/tack/id/gcroots/root";
        assert_eq!(source_kind(Kind::Single, tack, None), SourceKind::Unknown);
        assert_eq!(
            source_kind(Kind::Single, tack, Some(Path::new(""))),
            SourceKind::Unknown
        );
        assert_eq!(
            source_kind(Kind::Single, tack, Some(Path::new("/home/user/"))),
            SourceKind::Tack
        );
        assert_eq!(
            source_kind(Kind::Single, "/project/.tack/patched", None),
            SourceKind::Tack
        );
        for (loc, expected) in [
            (
                "/home/user/.local/state/tack/id/gcroots/.pre-commit-config.yaml",
                SourceKind::GitHooks,
            ),
            (
                "/home/user/.local/state/tack/id/gcroots/profiles/home-manager-1-link",
                SourceKind::HomeManager,
            ),
            (
                "/home/user/.local/state/tack/id/gcroots/result",
                SourceKind::Tack,
            ),
        ] {
            assert_eq!(
                source_kind(Kind::Single, loc, Some(Path::new("/home/user"))),
                expected
            );
            assert_eq!(
                source_kind(Kind::Direnv, loc, Some(Path::new("/home/user"))),
                SourceKind::Direnv
            );
        }
        assert_eq!(
            source_kind(Kind::Direnv, "/unknown", None),
            SourceKind::Direnv
        );
    }

    #[test]
    fn direnv_scan_keeps_group_identity_and_deletion_links() {
        use std::os::unix::fs::symlink;

        let dir = std::env::temp_dir().join(format!("gcan-walk-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let roots = dir.join("gcroots");
        let project = dir.join("project");
        let indirect_dir = project.join(".direnv");
        fs::create_dir_all(&roots).unwrap();
        fs::create_dir_all(&indirect_dir).unwrap();
        let first = indirect_dir.join("current-system");
        let second = indirect_dir.join("result");
        symlink("/nonexistent/store-path", &first).unwrap();
        symlink("/nonexistent/store-path", &second).unwrap();
        symlink(&first, roots.join("a")).unwrap();
        symlink(&second, roots.join("b")).unwrap();

        let groups = scan(&roots);
        assert_eq!(groups.len(), 1);
        let group = &groups[0];
        assert_eq!(group.key, project.to_str().unwrap());
        assert_eq!(group.loc, format!("{}/.direnv/", project.display()));
        assert!(group.kind == Kind::Direnv);
        assert_eq!(
            source_kind(group.kind, &group.loc, None),
            SourceKind::Direnv
        );
        assert_eq!(
            group.links,
            vec![
                first.to_string_lossy().to_string(),
                second.to_string_lossy().to_string()
            ]
        );
        assert!(group.members.is_empty());
        assert_eq!(group.member_key(), "");
        assert_eq!(group.count, 2);
        assert!(group.protected);
        assert!(!group.deletable());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn store_path_trim() {
        assert_eq!(
            store_path(Path::new("/nix/store/abc-foo")).as_deref(),
            Some("/nix/store/abc-foo")
        );
        assert_eq!(
            store_path(Path::new("/nix/store/abc-foo/bin/bar")).as_deref(),
            Some("/nix/store/abc-foo")
        );
        assert_eq!(store_path(Path::new("/run/current-system")), None);
    }
}

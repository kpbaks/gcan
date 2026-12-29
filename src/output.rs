//! Output modes: table, JSON, print-links, delete.

use crate::format::{human_age, iec_size};
use clap::ValueEnum;
use serde::Serialize;
use std::cmp::Ordering;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Component, Path};

/// Column to sort the listing by. Shared by `list` and the TUI.
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SortKey {
    Size,
    Name,
    Age,
}

impl SortKey {
    /// Natural default direction: size/age descending (biggest/oldest first),
    /// name ascending (A–Z). `--reverse` (or pressing the key again) flips it.
    pub fn default_desc(self) -> bool {
        !matches!(self, SortKey::Name)
    }

    pub fn label(self) -> &'static str {
        match self {
            SortKey::Size => "size",
            SortKey::Name => "name",
            SortKey::Age => "age",
        }
    }
}

/// One displayed group, with its resolved size and age.
pub struct Row {
    pub size: u64,
    pub age: u64,
    pub newest_mtime: u64,
    pub count: usize,
    pub loc: String,
    pub kind: &'static str,
    pub links: Vec<String>,
    pub deletable: bool,
    pub protected: bool,
    pub key: String,
}

impl Row {
    /// Build a display row from a group and its resolved closure size.
    pub fn from_group(g: &crate::walk::Group, size: u64, now: u64) -> Row {
        Row {
            size,
            age: now.saturating_sub(g.newest_mtime),
            newest_mtime: g.newest_mtime,
            count: g.count,
            loc: g.loc.clone(),
            kind: g.kind.as_str(),
            links: g.links.clone(),
            deletable: g.deletable(),
            protected: g.protected,
            key: g.key.clone(),
        }
    }
}

/// Sort rows by `key`/`desc`, with a total order (location then group key as
/// tie-breakers) so cached and uncached runs are byte-identical.
pub fn sort_rows(rows: &mut [Row], key: SortKey, desc: bool) {
    rows.sort_by(|a, b| order(a, b, key, desc));
}

/// Ordering of two rows under the given sort key and direction.
pub fn order(a: &Row, b: &Row, key: SortKey, desc: bool) -> Ordering {
    let base = match key {
        SortKey::Size => a.size.cmp(&b.size),
        SortKey::Age => a.age.cmp(&b.age),
        SortKey::Name => a.loc.cmp(&b.loc),
    };
    let base = if desc { base.reverse() } else { base };
    base.then_with(|| a.loc.cmp(&b.loc))
        .then_with(|| a.key.cmp(&b.key))
}

pub fn display_location(row: &Row, home: Option<&Path>) -> String {
    let path = Path::new(&row.loc);
    let home = home.filter(|home| !home.as_os_str().is_empty());
    let mut loc = match home
        .and_then(|home| path.strip_prefix(home).ok())
        .filter(|rest| !rest.components().any(|part| part == Component::ParentDir))
    {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => {
            let mut short = format!("~/{}", rest.display());
            if row.loc.ends_with('/') && !short.ends_with('/') {
                short.push('/');
            }
            short
        }
        None => row.loc.clone(),
    };
    if row.kind != "single" {
        return loc;
    }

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

    let label = if name == ".pre-commit-config.yaml" {
        Some("github:cachix/git-hooks.nix")
    } else if home_manager {
        Some("home-manager")
    } else if tack_state || tack_project {
        Some("github:manic-systems/tack")
    } else if result {
        Some("nix build")
    } else {
        None
    };

    if let Some(label) = label {
        loc.push_str(&format!("  ({label})"));
    }
    loc
}

pub fn render_list_table(
    rows: &[Row],
    all: bool,
    home: Option<&Path>,
    palette: Option<crate::color::Palette>,
) -> String {
    table(rows, all, Some((home, palette)))
}

/// Render the human table. Reclaimable total counts deletable rows only.
pub fn render_table(rows: &[Row], all: bool) -> String {
    table(rows, all, None)
}

fn table(
    rows: &[Row],
    all: bool,
    presentation: Option<(Option<&Path>, Option<crate::color::Palette>)>,
) -> String {
    let mut s = String::new();
    let line = |s: &mut String, a: &str, b: &str, c: &str, d: &str| {
        s.push_str(&format!("{a:>10}  {b:>6}  {c:>5}  {d}\n"));
    };
    line(&mut s, "SIZE", "AGE", "ROOTS", "LOCATION");
    line(&mut s, "----", "---", "-----", "--------");

    let max_size = rows.iter().map(|r| r.size).max().unwrap_or(0);
    let mut total = 0u64;
    for r in rows {
        if r.deletable {
            total += r.size;
        }
        let mut loc = match presentation {
            Some((home, _)) => display_location(r, home),
            None => r.loc.clone(),
        };
        if all && !r.deletable {
            loc.push_str(if r.protected {
                "  [protected]"
            } else {
                "  [root-owned]"
            });
        }
        let mut size = format!("{:>10}", iec_size(r.size));
        let mut age = format!("{:>6}", human_age(r.age));
        if let Some(palette) = presentation.and_then(|(_, palette)| palette) {
            let (red, green, blue) = crate::color::size_rgb(r.size, max_size, palette);
            size = format!("\x1b[38;2;{red};{green};{blue}m{size}\x1b[0m");
            let (red, green, blue) = crate::color::age_rgb(r.age, palette);
            age = format!("\x1b[38;2;{red};{green};{blue}m{age}\x1b[0m");
        }
        s.push_str(&format!("{}  {}  {:>5}  {}\n", size, age, r.count, loc));
    }
    line(&mut s, "----", "", "", "");
    line(
        &mut s,
        &iec_size(total),
        "",
        "",
        "TOTAL reclaimable (sum of closures; paths shared across groups counted per-group)",
    );
    s
}

#[derive(Serialize)]
struct GroupJson<'a> {
    location: &'a str,
    kind: &'a str,
    roots: usize,
    size_bytes: u64,
    size_human: String,
    newest_mtime: u64,
    age_seconds: u64,
    age_human: String,
    deletable: bool,
    protected: bool,
    links: &'a [String],
}

#[derive(Serialize)]
struct TopJson<'a> {
    gcroots_dir: String,
    now: u64,
    groups: Vec<GroupJson<'a>>,
    total_reclaimable_bytes: u64,
}

/// Render the structured JSON object (deterministic field/array order).
pub fn render_json(rows: &[Row], gcroots_dir: &str, now: u64) -> String {
    let groups: Vec<GroupJson> = rows
        .iter()
        .map(|r| GroupJson {
            location: &r.loc,
            kind: r.kind,
            roots: r.count,
            size_bytes: r.size,
            size_human: iec_size(r.size),
            newest_mtime: r.newest_mtime,
            age_seconds: r.age,
            age_human: human_age(r.age),
            deletable: r.deletable,
            protected: r.protected,
            links: &r.links,
        })
        .collect();
    let total = rows.iter().filter(|r| r.deletable).map(|r| r.size).sum();
    let top = TopJson {
        gcroots_dir: gcroots_dir.to_string(),
        now,
        groups,
        total_reclaimable_bytes: total,
    };
    serde_json::to_string_pretty(&top).expect("serialize json")
}

/// Print the indirect symlink paths of every row, group by group.
pub fn print_links(rows: &[Row]) {
    let stdout = io::stdout();
    let mut w = stdout.lock();
    for r in rows {
        for l in &r.links {
            let _ = writeln!(w, "{l}");
        }
    }
}

/// What `delete` did, so the caller can decide the exit code and whether to run
/// garbage collection.
pub enum DeleteOutcome {
    /// No rows matched the filters.
    Nothing,
    /// The user declined at the confirmation prompt (or there was no terminal).
    Aborted,
    /// Unlinking happened: `removed` succeeded, `failed` did not.
    Done { removed: usize, failed: usize },
}

/// Delete the indirect symlinks of `rows` (already the deletable shortlist).
pub fn delete(rows: &[Row], yes: bool) -> DeleteOutcome {
    let links: Vec<&String> = rows.iter().flat_map(|r| r.links.iter()).collect();
    if links.is_empty() {
        eprintln!("Nothing to delete for the given filters.");
        return DeleteOutcome::Nothing;
    }

    eprint!("{}", render_table(rows, false));
    eprintln!();

    if !yes && !confirm(links.len()) {
        return DeleteOutcome::Aborted;
    }

    let mut failed = 0usize;
    let stdout = io::stdout();
    let mut out = stdout.lock();
    for l in &links {
        match fs::remove_file(l) {
            Ok(()) => {
                let _ = writeln!(out, "removed {l}");
            }
            Err(_) => {
                eprintln!("FAILED  {l}");
                failed += 1;
            }
        }
    }
    let _ = out.flush();

    let removed = links.len() - failed;
    eprintln!();
    eprintln!("Removed {removed}/{} root symlink(s).", links.len());
    DeleteOutcome::Done { removed, failed }
}

/// Three-way confirmation: stdin if it is a tty, else /dev/tty, else refuse.
/// Returns true only on an explicit yes; prints "Aborted." on a no.
fn confirm(n: usize) -> bool {
    let prompt = format!("Delete the {n} indirect symlink(s) for the roots above? [y/N] ");

    let answer = if unsafe { libc::isatty(0) } == 1 {
        eprint!("{prompt}");
        let _ = io::stderr().flush();
        read_line(&mut io::stdin().lock())
    } else if let Ok(tty) = fs::OpenOptions::new().read(true).open("/dev/tty") {
        eprint!("{prompt}");
        let _ = io::stderr().flush();
        read_line(&mut BufReader::new(tty))
    } else {
        eprintln!("error: refusing to delete without a terminal; pass -y to confirm.");
        return false;
    };

    match answer.trim() {
        "y" | "Y" | "yes" | "YES" => true,
        _ => {
            eprintln!("Aborted.");
            false
        }
    }
}

fn read_line(r: &mut impl BufRead) -> String {
    let mut buf = String::new();
    let _ = r.read_line(&mut buf);
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(loc: &str) -> Row {
        Row {
            size: 1024,
            age: 3600,
            newest_mtime: 123,
            count: 1,
            loc: loc.to_string(),
            kind: "single",
            links: vec![loc.to_string()],
            deletable: true,
            protected: false,
            key: loc.to_string(),
        }
    }

    #[test]
    fn home_shortening_uses_components() {
        let cases = [
            ("/home/user", Some("/home/user"), "~"),
            ("/home/user/", Some("/home/user/"), "~"),
            ("/home/user/project", Some("/home/user/"), "~/project"),
            ("/home/user/project/", Some("/home/user"), "~/project/"),
            (
                "/home/username/project",
                Some("/home/user"),
                "/home/username/project",
            ),
            ("/other/path", Some("/home/user"), "/other/path"),
            (
                "/home/user/../other",
                Some("/home/user"),
                "/home/user/../other",
            ),
            ("/home/user/project", None, "/home/user/project"),
            ("/home/user/project", Some(""), "/home/user/project"),
            ("/", Some("/"), "~"),
            ("/home/user", Some("/"), "~/home/user"),
            ("relative/path", Some("/"), "relative/path"),
        ];
        for (loc, home, expected) in cases {
            assert_eq!(
                display_location(&row(loc), home.map(Path::new)),
                expected,
                "{loc:?}, {home:?}"
            );
        }
    }

    #[test]
    fn standalone_location_heuristics() {
        let cases = [
            (
                "/project/.pre-commit-config.yaml",
                "github:cachix/git-hooks.nix",
            ),
            ("/project/.pre-commit-config.yaml.bak", ""),
            ("/project/.pre-commit-config.yml", ""),
            ("/project/.pre-commit-config.yaml/child", ""),
            ("/nix/var/nix/profiles/home-manager-42-link", "home-manager"),
            ("/nix/var/nix/profiles/home-manager-0-link", "home-manager"),
            (
                "/nix/var/nix/profiles/per-user/alice/home-manager-1-link",
                "home-manager",
            ),
            (
                "/nix/var/nix/notprofiles/per-user/alice/home-manager-1-link",
                "",
            ),
            ("/nix/var/nix/profiles/home-manager--link", ""),
            ("/nix/var/nix/profiles/home-manager-1x-link", ""),
            ("/nix/var/nix/profiles/home-manager-١-link", ""),
            ("/nix/var/nix/profiles/home-manager-1-link-old", ""),
            ("/nix/var/nix/notprofiles/home-manager-1-link", ""),
            ("/nix/var/nix/profiles/other-home-manager-1-link", ""),
            ("/home/user/.local/state/tack/abc/gcroots/nixpkgs", "tack"),
            (
                "/home/user/.local/state/tack/abc/gcroots/inputs/nixpkgs",
                "tack",
            ),
            ("/home/user/.local/state/tack/abc/gcroots", ""),
            ("/home/user/.local/state/tack/gcroots/nixpkgs", ""),
            ("/home/user/.local/state/tack/abc/not-gcroots/nixpkgs", ""),
            ("/home/other/.local/state/tack/abc/gcroots/nixpkgs", ""),
            ("/home/user/.local/state/tack/../abc/gcroots/nixpkgs", ""),
            ("/project/.tack/patched", "tack"),
            ("/project/.tack/patched/child", ""),
            ("/project/not.tack/patched", ""),
            ("/project/.tack/patched-old", ""),
            ("/project/result", "nix build"),
            ("/project/result-1", "nix build"),
            ("/project/result-dev", "nix build"),
            ("/project/result-2-dev", "nix build"),
            ("/project/result-12-lib_debug", "nix build"),
            ("/project/results", ""),
            ("/project/my-result", ""),
            ("/project/result-", ""),
            ("/project/result-1-", ""),
            ("/project/result--dev", ""),
            ("/project/result-1dev", "nix build"),
            ("/project/result-2-3.lib+debug", "nix build"),
            ("/project/result-1/child", ""),
        ];
        for (loc, label) in cases {
            let short = if loc.contains("/../") {
                loc.to_string()
            } else {
                loc.strip_prefix("/home/user/")
                    .map_or_else(|| loc.to_string(), |s| format!("~/{s}"))
            };
            let expected = if label.is_empty() {
                short
            } else {
                format!("{short}  ({label})")
            };
            assert_eq!(
                display_location(&row(loc), Some(Path::new("/home/user"))),
                expected,
                "{loc}"
            );
        }
        let tack = row("/home/user/.local/state/tack/id/gcroots/root");
        assert_eq!(display_location(&tack, None), tack.loc);
        assert_eq!(display_location(&tack, Some(Path::new(""))), tack.loc);
    }

    #[test]
    fn direnv_labels_and_markers_are_preserved() {
        let mut r = row("/home/user/project/.direnv/  (direnv)");
        r.kind = "direnv";
        r.deletable = false;
        r.protected = true;
        assert_eq!(
            display_location(&r, Some(Path::new("/home/user"))),
            "~/project/.direnv/  (direnv)"
        );
        assert_eq!(
            display_location(&r, Some(Path::new("/home/user/project"))),
            "~/.direnv/  (direnv)"
        );
        assert_eq!(
            display_location(&r, Some(Path::new("/"))),
            "~/home/user/project/.direnv/  (direnv)"
        );
        let table = render_list_table(&[r], true, Some(Path::new("/home/user")), None);
        assert!(table.contains("~/project/.direnv/  (direnv)  [protected]"));
        assert!(table.contains("0B"));
        for loc in [
            "/home/user/result",
            "/home/user/.pre-commit-config.yaml",
            "/project/.tack/patched",
        ] {
            let mut r = row(loc);
            r.kind = "direnv";
            assert!(!display_location(&r, Some(Path::new("/home/user"))).contains("  ("));
        }
    }

    #[test]
    fn list_table_plain_alignment_markers_and_totals() {
        let first = row("/home/user/result");
        let mut second = row("/home/user/other");
        second.size = 9;
        second.age = 90 * 86_400;
        second.count = 20;
        second.deletable = false;
        let table = render_list_table(&[first, second], true, Some(Path::new("/home/user")), None);
        let lines: Vec<_> = table.lines().collect();
        assert_eq!(lines[2], "     1.0KB      1h      1  ~/result  (nix build)");
        assert_eq!(lines[3], "        9B     90d     20  ~/other  [root-owned]");
        assert!(lines[5].starts_with("     1.0KB"));
        assert!(!table.contains('\x1b'));
        let mut protected = row("/x");
        protected.protected = true;
        protected.deletable = false;
        assert!(!render_list_table(&[protected], false, None, None).contains("[protected]"));
    }

    #[test]
    fn list_table_color_wraps_only_padded_size_and_age() {
        let palette = crate::color::Palette::default();
        let first = row("/home/user/result");
        let mut second = row("/home/user/other");
        second.size = 9;
        second.age = 90 * 86_400;
        second.deletable = false;
        second.protected = true;
        let rows = [first, second];
        let plain = render_list_table(&rows, true, Some(Path::new("/home/user")), None);
        let colored = render_list_table(&rows, true, Some(Path::new("/home/user")), Some(palette));
        let mut expected = plain.clone();
        for r in &rows {
            let size = format!("{:>10}", iec_size(r.size));
            let (red, green, blue) = crate::color::size_rgb(r.size, 1024, palette);
            let replacement = format!("\x1b[38;2;{red};{green};{blue}m{size}\x1b[0m");
            assert!(expected.contains(&size));
            expected = expected.replacen(&size, &replacement, 1);
            let age = format!("{:>6}", human_age(r.age));
            let (red, green, blue) = crate::color::age_rgb(r.age, palette);
            let needle = format!("  {age}  ");
            let replacement = format!("  \x1b[38;2;{red};{green};{blue}m{age}\x1b[0m  ");
            assert!(expected.contains(&needle));
            expected = expected.replacen(&needle, &replacement, 1);
        }
        assert_eq!(colored, expected);
        assert_eq!(colored.matches("\x1b[0m").count(), 4);
        assert!(!plain.contains('\x1b'));
        assert!(colored.contains("[protected]"));
    }

    #[test]
    fn json_sort_and_delete_preview_keep_original_identity() {
        let mut r = row("/home/user/result-1");
        r.links = vec!["/raw/indirect-root".to_string()];
        r.key = "original-group-key".to_string();
        let original_json = render_json(std::slice::from_ref(&r), "/gcroots", 500);
        let preview = render_table(std::slice::from_ref(&r), true);
        let _ = render_list_table(
            std::slice::from_ref(&r),
            true,
            Some(Path::new("/home/user")),
            None,
        );
        let json: serde_json::Value = serde_json::from_str(&original_json).unwrap();
        assert_eq!(json["groups"][0]["location"], "/home/user/result-1");
        assert_eq!(json["groups"][0]["links"][0], "/raw/indirect-root");
        assert_eq!(r.links, ["/raw/indirect-root"]);
        assert_eq!(r.key, "original-group-key");
        assert_eq!(
            render_json(std::slice::from_ref(&r), "/gcroots", 500),
            original_json
        );
        assert!(preview.contains("/home/user/result-1"));
        assert!(!preview.contains("nix build"));
        assert_eq!(render_table(std::slice::from_ref(&r), true), preview);
        let mut rows = [r, row("/home/user/alpha")];
        sort_rows(&mut rows, SortKey::Name, false);
        assert_eq!(rows[0].loc, "/home/user/alpha");
        assert_eq!(rows[1].key, "original-group-key");
    }

    #[test]
    fn delete_uses_original_links() {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().join(format!("gcan-output-test-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let target = dir.join("target");
        let selected = dir.join("result");
        let untouched = dir.join("other");
        fs::write(&target, b"target").unwrap();
        symlink(&target, &selected).unwrap();
        symlink(&target, &untouched).unwrap();
        let selected_str = selected.to_str().unwrap();
        let r = row(selected_str);
        assert!(display_location(&r, Some(&dir)).contains("nix build"));
        assert!(matches!(
            delete(&[r], true),
            DeleteOutcome::Done {
                removed: 1,
                failed: 0
            }
        ));
        assert!(!selected.exists());
        assert!(untouched.exists());
        assert_eq!(fs::read(&target).unwrap(), b"target");
        fs::remove_dir_all(dir).unwrap();
    }
}

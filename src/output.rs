//! Output modes: table, JSON, print-links, delete.

use crate::format::{human_age, iec_size};
use crate::walk::{SourceKind, source_kind};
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
    Kind,
}

impl SortKey {
    /// Natural default direction: size/age descending (biggest/oldest first),
    /// name/kind ascending (A–Z). `--reverse` (or pressing the key again) flips it.
    pub fn default_desc(self) -> bool {
        !matches!(self, SortKey::Name | SortKey::Kind)
    }

    pub fn label(self) -> &'static str {
        match self {
            SortKey::Size => "size",
            SortKey::Name => "name",
            SortKey::Age => "age",
            SortKey::Kind => "kind",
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
    pub kind: SourceKind,
    pub links: Vec<String>,
    pub deletable: bool,
    pub protected: bool,
    pub key: String,
}

impl Row {
    /// Build a display row from a group and its resolved closure size.
    pub fn from_group(g: &crate::walk::Group, size: u64, now: u64, home: Option<&Path>) -> Row {
        Row {
            size,
            age: now.saturating_sub(g.newest_mtime),
            newest_mtime: g.newest_mtime,
            count: g.count,
            loc: g.loc.clone(),
            kind: source_kind(g.kind, &g.loc, home),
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
        SortKey::Kind => a.kind.as_str().cmp(b.kind.as_str()),
    };
    let base = if desc { base.reverse() } else { base };
    base.then_with(|| a.loc.cmp(&b.loc))
        .then_with(|| a.key.cmp(&b.key))
}

pub fn display_location(row: &Row, home: Option<&Path>) -> String {
    let path = Path::new(&row.loc);
    let home = home.filter(|home| !home.as_os_str().is_empty());
    match home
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
    }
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
    const KIND_WIDTH: usize = "home-manager".len();
    let mut s = String::new();
    let line = |s: &mut String, a: &str, b: &str, c: &str, d: &str, e: &str| {
        s.push_str(&format!("{a:>10}  {b:>6}  {c:>5}  {d:<KIND_WIDTH$}  {e}\n"));
    };
    line(&mut s, "SIZE", "AGE", "ROOTS", "KIND", "LOCATION");
    line(&mut s, "----", "---", "-----", "----", "--------");

    let max_size = rows.iter().map(|r| r.size).max().unwrap_or(0);
    let max_count = rows.iter().map(|r| r.count).max().unwrap_or(0);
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
        let mut roots = format!("{:>5}", r.count);
        let mut kind = format!("{:<KIND_WIDTH$}", r.kind.as_str());
        if let Some(palette) = presentation.and_then(|(_, palette)| palette) {
            let (red, green, blue) = crate::color::size_rgb(r.size, max_size, palette);
            size = format!("\x1b[38;2;{red};{green};{blue}m{size}\x1b[0m");
            let (red, green, blue) = crate::color::age_rgb(r.age, palette);
            age = format!("\x1b[38;2;{red};{green};{blue}m{age}\x1b[0m");
            let (red, green, blue) = crate::color::roots_rgb(r.count, max_count, palette);
            roots = format!("\x1b[38;2;{red};{green};{blue}m{roots}\x1b[0m");
            let (red, green, blue) = crate::color::kind_rgb(r.kind, palette);
            kind = format!("\x1b[38;2;{red};{green};{blue}m{kind}\x1b[0m");
        }
        s.push_str(&format!(
            "{}  {}  {}  {}  {}\n",
            size, age, roots, kind, loc
        ));
    }
    line(&mut s, "----", "", "", "", "");
    line(
        &mut s,
        &iec_size(total),
        "",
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
            kind: r.kind.as_str(),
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
            kind: source_kind(crate::walk::Kind::Single, loc, None),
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
    fn row_from_group_classifies_with_home_and_preserves_identity() {
        let mut group = crate::walk::Group {
            key: "group-key".to_string(),
            loc: "/home/user/.local/state/tack/id/gcroots/root".to_string(),
            kind: crate::walk::Kind::Single,
            members: vec!["/nix/store/member".to_string()],
            links: vec!["/raw/indirect-root".to_string()],
            newest_mtime: 123,
            count: 2,
            writable: true,
            protected: false,
        };
        let r = Row::from_group(&group, 1024, 500, Some(Path::new("/home/user")));
        assert_eq!(r.kind.as_str(), "tack");
        assert_eq!(r.loc, group.loc);
        assert_eq!(r.links, group.links);
        assert_eq!(r.key, group.key);
        assert_eq!(
            (r.size, r.age, r.newest_mtime, r.count),
            (1024, 377, 123, 2)
        );
        assert!(r.deletable);
        assert_eq!(
            Row::from_group(&group, 0, 100, None).kind.as_str(),
            "unknown"
        );
        assert_eq!(Row::from_group(&group, 0, 100, None).age, 0);

        group.loc = "/home/user/project/.direnv/".to_string();
        group.kind = crate::walk::Kind::Direnv;
        group.protected = true;
        let r = Row::from_group(&group, 0, 500, Some(Path::new("/home/user")));
        assert_eq!(r.kind.as_str(), "direnv");
        assert_eq!(
            display_location(&r, Some(Path::new("/home/user"))),
            "~/project/.direnv/"
        );
        assert!(!r.deletable);
        assert!(r.protected);
        let table = render_list_table(&[r], true, Some(Path::new("/home/user")), None);
        assert!(table.contains("direnv        ~/project/.direnv/  [protected]"));
        assert!(table.contains("0B"));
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
        assert_eq!(
            lines[0],
            "      SIZE     AGE  ROOTS  KIND          LOCATION"
        );
        assert_eq!(
            lines[2],
            "     1.0KB      1h      1  nix-build     ~/result"
        );
        assert_eq!(
            lines[3],
            "        9B     90d     20  unknown       ~/other  [root-owned]"
        );
        assert!(lines[5].starts_with("     1.0KB"));
        assert!(!table.contains('\x1b'));
        let mut protected = row("/x");
        protected.protected = true;
        protected.deletable = false;
        assert!(!render_list_table(&[protected], false, None, None).contains("[protected]"));
    }

    #[test]
    fn list_table_colors_padded_columns_and_resets_before_location() {
        let kinds = [
            SourceKind::Direnv,
            SourceKind::GitHooks,
            SourceKind::HomeManager,
            SourceKind::Tack,
            SourceKind::NixBuild,
            SourceKind::Unknown,
        ];
        let rows: Vec<_> = kinds
            .iter()
            .enumerate()
            .map(|(i, &kind)| {
                let mut r = row(&format!("/home/user/{i}"));
                r.kind = kind;
                r.size = (i as u64 + 1) * 1024;
                r.age += i as u64;
                r.count = [0, 1, 2, 6, 20, 123456][i];
                r
            })
            .collect();
        let plain = render_list_table(&rows, true, Some(Path::new("/home/user")), None);
        assert!(!plain.contains('\x1b'));
        let palettes = [
            crate::color::Palette::default(),
            crate::color::Palette {
                dark: false,
                background: (255, 255, 255),
            },
        ];
        for palette in palettes {
            let colored =
                render_list_table(&rows, true, Some(Path::new("/home/user")), Some(palette));
            let mut expected = plain.clone();
            let max_size = rows.iter().map(|r| r.size).max().unwrap();
            let max_count = rows.iter().map(|r| r.count).max().unwrap();
            for (i, r) in rows.iter().enumerate() {
                let size = format!("{:>10}", iec_size(r.size));
                let (red, green, blue) = crate::color::size_rgb(r.size, max_size, palette);
                let replacement = format!("\x1b[38;2;{red};{green};{blue}m{size}\x1b[0m");
                expected = expected.replacen(&size, &replacement, 1);
                let age = format!("{:>6}", human_age(r.age));
                let needle = format!("  {age}  ");
                let (red, green, blue) = crate::color::age_rgb(r.age, palette);
                let replacement = format!("  \x1b[38;2;{red};{green};{blue}m{age}\x1b[0m  ");
                expected = expected.replacen(&needle, &replacement, 1);
                let kind = format!("{:<12}", r.kind.as_str());
                let roots = format!("{:>5}", r.count);
                let needle = format!("  {roots}  {kind}  ~/{i}");
                let (red, green, blue) = crate::color::roots_rgb(r.count, max_count, palette);
                let replacement =
                    format!("  \x1b[38;2;{red};{green};{blue}m{roots}\x1b[0m  {kind}  ~/{i}");
                assert!(expected.contains(&needle));
                expected = expected.replacen(&needle, &replacement, 1);
                let needle = format!("{kind}  ~/{i}");
                let (red, green, blue) = crate::color::kind_rgb(r.kind, palette);
                let replacement = format!("\x1b[38;2;{red};{green};{blue}m{kind}\x1b[0m  ~/{i}");
                assert!(expected.contains(&needle));
                expected = expected.replacen(&needle, &replacement, 1);
            }
            assert_eq!(colored, expected);
            assert_eq!(colored.matches("\x1b[0m").count(), rows.len() * 4);
        }
    }

    #[test]
    fn list_roots_use_displayed_max_and_muted_baseline() {
        let palettes = [
            crate::color::Palette::default(),
            crate::color::Palette {
                dark: false,
                background: (255, 255, 255),
            },
        ];
        for palette in palettes {
            let empty = render_list_table(&[], false, None, Some(palette));
            assert_eq!(empty, render_table(&[], false));
            assert!(!empty.contains('\x1b'));

            let colored_roots = |count: usize, rgb: (u8, u8, u8)| {
                let (red, green, blue) = rgb;
                format!("\x1b[38;2;{red};{green};{blue}m{count:>5}\x1b[0m")
            };
            let muted = crate::color::size_rgb(0, 1, palette);
            let strongest = crate::color::size_rgb(1, 1, palette);
            let mut rows = [row("/a"), row("/b"), row("/c")];
            for count in [0, 1] {
                for r in &mut rows {
                    r.count = count;
                }
                let output = render_list_table(&rows, false, None, Some(palette));
                assert_eq!(
                    output.matches(&colored_roots(count, muted)).count(),
                    rows.len()
                );
            }

            rows[0].count = 1;
            rows[1].count = 2;
            rows[2].count = 5;
            let output = render_list_table(&rows, false, None, Some(palette));
            assert!(output.contains(&colored_roots(1, muted)));
            assert!(output.contains(&colored_roots(2, crate::color::size_rgb(1, 4, palette))));
            assert!(output.contains(&colored_roots(5, strongest)));
            let subset = render_list_table(&rows[..2], false, None, Some(palette));
            assert!(subset.contains(&colored_roots(2, strongest)));
            assert_ne!(crate::color::size_rgb(1, 4, palette), strongest);

            rows[2].count = usize::MAX;
            let output = render_list_table(&rows, false, None, Some(palette));
            assert!(output.contains(&colored_roots(usize::MAX, strongest)));
            assert!(!render_list_table(&rows, false, None, None).contains('\x1b'));
        }
    }

    #[test]
    fn kind_sort_defaults_ascending_and_preserves_tie_breakers() {
        let mut rows = [
            (SourceKind::Unknown, "/z", "unknown"),
            (SourceKind::Tack, "/z", "tack"),
            (SourceKind::NixBuild, "/z", "nix-build"),
            (SourceKind::HomeManager, "/z", "home-manager"),
            (SourceKind::GitHooks, "/z", "git-hooks"),
            (SourceKind::Direnv, "/z", "z-key"),
            (SourceKind::Direnv, "/a", "b-key"),
            (SourceKind::Direnv, "/a", "a-key"),
        ]
        .map(|(kind, loc, key)| {
            let mut r = row(loc);
            r.kind = kind;
            r.key = key.to_string();
            r
        });
        assert!(!SortKey::Kind.default_desc());
        assert_eq!(SortKey::Kind.label(), "kind");
        sort_rows(&mut rows, SortKey::Kind, SortKey::Kind.default_desc());
        let keys = || rows.iter().map(|r| r.key.as_str()).collect::<Vec<_>>();
        assert_eq!(
            keys(),
            [
                "a-key",
                "b-key",
                "z-key",
                "git-hooks",
                "home-manager",
                "nix-build",
                "tack",
                "unknown"
            ]
        );
        sort_rows(&mut rows, SortKey::Kind, true);
        let keys: Vec<_> = rows.iter().map(|r| r.key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "unknown",
                "tack",
                "nix-build",
                "home-manager",
                "git-hooks",
                "a-key",
                "b-key",
                "z-key"
            ]
        );
    }

    #[test]
    fn json_uses_source_kinds_and_raw_direnv_location() {
        let cases = [
            (SourceKind::Direnv, "/home/user/project/.direnv/", "direnv"),
            (
                SourceKind::GitHooks,
                "/project/.pre-commit-config.yaml",
                "git-hooks",
            ),
            (
                SourceKind::HomeManager,
                "/nix/var/nix/profiles/home-manager-1-link",
                "home-manager",
            ),
            (SourceKind::Tack, "/project/.tack/patched", "tack"),
            (SourceKind::NixBuild, "/project/result", "nix-build"),
            (SourceKind::Unknown, "/project/other", "unknown"),
        ];
        let rows: Vec<_> = cases
            .iter()
            .map(|&(kind, loc, _)| {
                let mut r = row(loc);
                r.kind = kind;
                r
            })
            .collect();
        let json: serde_json::Value =
            serde_json::from_str(&render_json(&rows, "/gcroots", 500)).unwrap();
        for (i, &(_, loc, kind)) in cases.iter().enumerate() {
            assert_eq!(json["groups"][i]["location"], loc);
            assert_eq!(json["groups"][i]["kind"], kind);
        }
        assert_eq!(json["total_reclaimable_bytes"], 6 * 1024);
    }

    #[test]
    fn json_sort_and_delete_preview_keep_original_identity() {
        let mut r = row("/home/user/result-1");
        r.count = 20;
        r.links = vec!["/raw/indirect-root".to_string()];
        r.key = "original-group-key".to_string();
        let original_json = render_json(std::slice::from_ref(&r), "/gcroots", 500);
        let preview = render_table(std::slice::from_ref(&r), true);
        let _ = render_list_table(
            std::slice::from_ref(&r),
            true,
            Some(Path::new("/home/user")),
            Some(crate::color::Palette::default()),
        );
        let json: serde_json::Value = serde_json::from_str(&original_json).unwrap();
        assert_eq!(json["groups"][0]["location"], "/home/user/result-1");
        assert_eq!(json["groups"][0]["kind"], "nix-build");
        assert_eq!(json["groups"][0]["links"][0], "/raw/indirect-root");
        assert_eq!(r.links, ["/raw/indirect-root"]);
        assert_eq!(r.key, "original-group-key");
        assert_eq!(
            render_json(std::slice::from_ref(&r), "/gcroots", 500),
            original_json
        );
        assert_eq!(
            preview.lines().nth(2).unwrap(),
            "     1.0KB      1h     20  nix-build     /home/user/result-1"
        );
        assert!(!preview.contains('\x1b'));
        assert!(!preview.contains("~/"));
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
        assert_eq!(display_location(&r, Some(&dir)), "~/result");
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

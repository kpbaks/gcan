//! Interactive terminal UI: browse, sort, toggle, and delete GC roots.

use crate::cache::{self, Cache};
use crate::color::{self, Palette};
use crate::format::{human_age, iec_size};
use crate::output::{Row, SortKey, display_location, order};
use crate::{size, walk};
use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Clear, Paragraph, Row as TRow, Table, TableState};
use std::io;
use std::path::{Path, PathBuf};

struct App {
    dir: PathBuf,
    cache: Cache,
    use_cache: bool,
    now: u64,
    home: Option<PathBuf>,
    palette: Option<Palette>,
    rows: Vec<Row>,
    /// Indices into `rows`, filtered and sorted — the visible order.
    view: Vec<usize>,
    selected: usize,
    sort: SortKey,
    desc: bool,
    show_all: bool,
    kind: Option<walk::SourceKind>,
    /// Persistent predicate floor for the session.
    min_size: u64,
    min_age: u64,
    /// Index into `rows` of a delete awaiting confirmation.
    confirm: Option<usize>,
    status: String,
}

impl App {
    #[allow(clippy::too_many_arguments)]
    fn new(
        groups: Vec<walk::Group>,
        mut cache: Cache,
        now: u64,
        dir: &Path,
        use_cache: bool,
        show_all: bool,
        min_size: u64,
        min_age: u64,
        sort: SortKey,
        kind: Option<walk::SourceKind>,
        home: Option<PathBuf>,
        palette: Option<Palette>,
    ) -> App {
        let rows = resolve_rows(&groups, &mut cache, now, home.as_deref());
        let mut app = App {
            dir: dir.to_path_buf(),
            cache,
            use_cache,
            now,
            home,
            palette,
            rows,
            view: Vec::new(),
            selected: 0,
            sort,
            desc: sort.default_desc(),
            show_all,
            kind,
            min_size,
            min_age,
            confirm: None,
            status: String::from(
                "↑/↓ move · s/n/a/K sort · r reverse · t toggle · D delete · q quit",
            ),
        };
        app.rebuild_view();
        app
    }

    /// Re-walk the gcroots tree and recompute sizes (after a deletion).
    fn rescan(&mut self) {
        let groups = walk::scan(&self.dir);
        self.rows = resolve_rows(&groups, &mut self.cache, self.now, self.home.as_deref());
        if self.use_cache {
            let _ = self.cache.save(&cache::default_path());
        }
        self.rebuild_view();
    }

    /// Recompute the filtered, sorted view and clamp the selection.
    fn rebuild_view(&mut self) {
        let (sort, desc, show_all) = (self.sort, self.desc, self.show_all);
        let (min_size, min_age) = (self.min_size, self.min_age);
        let rows = &self.rows;
        let mut view: Vec<usize> = (0..rows.len())
            .filter(|&i| {
                let r = &rows[i];
                (show_all || r.deletable)
                    && r.size >= min_size
                    && r.age >= min_age
                    && self.kind.is_none_or(|kind| r.kind == kind)
            })
            .collect();
        view.sort_by(|&a, &b| order(&rows[a], &rows[b], sort, desc));
        self.view = view;
        if self.selected >= self.view.len() {
            self.selected = self.view.len().saturating_sub(1);
        }
    }

    fn total_reclaimable(&self) -> u64 {
        self.rows
            .iter()
            .filter(|r| r.deletable)
            .map(|r| r.size)
            .sum()
    }

    fn set_sort(&mut self, sort: SortKey) {
        if self.sort == sort {
            self.desc = !self.desc;
        } else {
            self.sort = sort;
            self.desc = sort.default_desc();
        }
        self.rebuild_view();
    }

    fn selected_row(&self) -> Option<usize> {
        self.view.get(self.selected).copied()
    }

    /// Perform the confirmed deletion of `rows[idx]`'s symlinks.
    fn do_delete(&mut self, idx: usize) {
        let links = self.rows[idx].links.clone();
        let mut removed = 0usize;
        for l in &links {
            if std::fs::remove_file(l).is_ok() {
                removed += 1;
            }
        }
        self.rescan();
        self.status = format!(
            "Removed {removed}/{} symlink(s). Run nix-collect-garbage to reclaim the space.",
            links.len()
        );
    }
}

/// Compute a display row for every group (deletable or not), using the cache.
fn resolve_rows(
    groups: &[walk::Group],
    cache: &mut Cache,
    now: u64,
    home: Option<&Path>,
) -> Vec<Row> {
    let refs: Vec<&walk::Group> = groups.iter().collect();
    let sizes = size::group_sizes(&refs, cache);
    refs.iter()
        .zip(&sizes)
        .map(|(g, &sz)| Row::from_group(g, sz, now, home))
        .collect()
}

/// Entry point: own the data, run the event loop, restore the terminal.
#[allow(clippy::too_many_arguments)]
pub fn run(
    groups: Vec<walk::Group>,
    cache: Cache,
    now: u64,
    dir: &Path,
    use_cache: bool,
    show_all: bool,
    min_size: u64,
    min_age: u64,
    sort: SortKey,
    kind: Option<walk::SourceKind>,
    home: Option<PathBuf>,
) -> io::Result<()> {
    let palette = color::detect();
    eprintln!("scanning GC roots…");
    let mut app = App::new(
        groups, cache, now, dir, use_cache, show_all, min_size, min_age, sort, kind, home, palette,
    );

    let mut terminal = ratatui::init();
    let result = event_loop(&mut terminal, &mut app);
    ratatui::restore();

    if app.use_cache {
        let _ = app.cache.save(&cache::default_path());
    }
    result
}

fn event_loop(terminal: &mut ratatui::DefaultTerminal, app: &mut App) -> io::Result<()> {
    loop {
        terminal.draw(|frame| ui(frame, app))?;
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }

        // Modal: only y / n / esc are live while confirming a delete.
        if let Some(idx) = app.confirm {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    app.confirm = None;
                    app.do_delete(idx);
                }
                _ => {
                    app.confirm = None;
                    app.status = String::from("cancelled");
                }
            }
            continue;
        }

        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
            KeyCode::Down | KeyCode::Char('j') => move_sel(app, 1),
            KeyCode::Up | KeyCode::Char('k') => move_sel(app, -1),
            KeyCode::Home => app.selected = 0,
            KeyCode::End => app.selected = app.view.len().saturating_sub(1),
            KeyCode::Char('s') => app.set_sort(SortKey::Size),
            KeyCode::Char('n') => app.set_sort(SortKey::Name),
            KeyCode::Char('a') => app.set_sort(SortKey::Age),
            KeyCode::Char('K') => app.set_sort(SortKey::Kind),
            KeyCode::Char('r') => {
                app.desc = !app.desc;
                app.rebuild_view();
            }
            KeyCode::Char('t') => {
                app.show_all = !app.show_all;
                app.rebuild_view();
            }
            KeyCode::Char('d') | KeyCode::Char('D') => request_delete(app),
            _ => {}
        }
    }
}

fn move_sel(app: &mut App, delta: isize) {
    if app.view.is_empty() {
        return;
    }
    let last = app.view.len() - 1;
    let cur = app.selected as isize;
    app.selected = cur.saturating_add(delta).clamp(0, last as isize) as usize;
}

fn request_delete(app: &mut App) {
    match app.selected_row() {
        None => app.status = String::from("nothing to delete"),
        Some(idx) if !app.rows[idx].deletable => {
            app.status = if app.rows[idx].protected {
                String::from("cannot delete: protected (current/booted) root")
            } else {
                String::from("cannot delete: not owned by you (root-owned)")
            };
        }
        Some(idx) => app.confirm = Some(idx),
    }
}

fn ui(frame: &mut Frame, app: &App) {
    let chunks = Layout::vertical([
        Constraint::Length(1), // title
        Constraint::Min(0),    // table
        Constraint::Length(1), // status
        Constraint::Length(1), // footer
    ])
    .split(frame.area());

    title(frame, chunks[0], app);
    table(frame, chunks[1], app);
    frame.render_widget(
        Paragraph::new(app.status.as_str()).style(Style::new().fg(Color::Yellow)),
        chunks[2],
    );
    frame.render_widget(
        Paragraph::new(
            "↑/↓ move   s size   n name   a age   K kind   r reverse   t toggle all   D delete   q quit",
        )
        .style(Style::new().fg(Color::DarkGray)),
        chunks[3],
    );

    if app.confirm.is_some() {
        confirm_modal(frame, app);
    }
}

fn title(frame: &mut Frame, area: Rect, app: &App) {
    let arrow = if app.desc { "↓" } else { "↑" };
    let showing = if app.show_all { "all" } else { "deletable" };
    let line = Line::from(vec![
        Span::styled("gcan", Style::new().fg(Color::Cyan).bold()),
        Span::raw(format!(
            "  ·  {} shown / {} roots  ·  {} reclaimable  ·  sort: {}{}  ·  showing: {}",
            app.view.len(),
            app.rows.len(),
            iec_size(app.total_reclaimable()),
            app.sort.label(),
            arrow,
            showing,
        )),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn table(frame: &mut Frame, area: Rect, app: &App) {
    let header = TRow::new([
        cell_r("SIZE"),
        cell_r("AGE"),
        cell_r("ROOTS"),
        Cell::from("KIND"),
        Cell::from("LOCATION"),
    ])
    .style(Style::new().add_modifier(Modifier::BOLD | Modifier::UNDERLINED));

    let max_size = app
        .view
        .iter()
        .map(|&i| app.rows[i].size)
        .max()
        .unwrap_or(0);
    let max_count = app
        .view
        .iter()
        .map(|&i| app.rows[i].count)
        .max()
        .unwrap_or(0);
    let rows = app.view.iter().map(|&i| {
        let r = &app.rows[i];
        let mut loc = display_location(r, app.home.as_deref());
        if !r.deletable {
            loc.push_str(if r.protected {
                "  [protected]"
            } else {
                "  [root-owned]"
            });
        }
        let style = if r.deletable {
            Style::new()
        } else {
            Style::new().fg(Color::DarkGray)
        };
        let size_style = app.palette.map(|palette| {
            let (r, g, b) = color::size_rgb(r.size, max_size, palette);
            Style::new().fg(Color::Rgb(r, g, b))
        });
        let size = cell_r(&iec_size(r.size)).style(size_style.unwrap_or_default());
        let age_style = app.palette.map(|palette| {
            let (r, g, b) = color::age_rgb(r.age, palette);
            Style::new().fg(Color::Rgb(r, g, b))
        });
        let age = cell_r(&human_age(r.age)).style(age_style.unwrap_or_default());
        let roots_style = app.palette.map(|palette| {
            let (r, g, b) = color::roots_rgb(r.count, max_count, palette);
            Style::new().fg(Color::Rgb(r, g, b))
        });
        let roots = cell_r(&r.count.to_string()).style(roots_style.unwrap_or_default());
        let kind_style = app.palette.map(|palette| {
            let (r, g, b) = color::kind_rgb(r.kind, palette);
            Style::new().fg(Color::Rgb(r, g, b))
        });
        let kind = Cell::from(r.kind.as_str()).style(kind_style.unwrap_or_default());
        TRow::new([size, age, roots, kind, Cell::from(loc)]).style(style)
    });

    let widths = [
        Constraint::Length(10),
        Constraint::Length(6),
        Constraint::Length(6),
        Constraint::Length(12),
        Constraint::Min(20),
    ];
    let table = Table::new(rows, widths)
        .header(header)
        .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED))
        .highlight_symbol("» ");

    let mut state = TableState::default();
    if !app.view.is_empty() {
        state.select(Some(app.selected));
    }
    frame.render_stateful_widget(table, area, &mut state);
}

fn cell_r(s: &str) -> Cell<'static> {
    Cell::from(Line::from(s.to_string()).alignment(Alignment::Right))
}

fn confirm_modal(frame: &mut Frame, app: &App) {
    let Some(idx) = app.confirm else { return };
    let r = &app.rows[idx];
    let area = centered(frame.area(), 64, 7);
    frame.render_widget(Clear, area);

    let block = Block::default()
        .borders(Borders::ALL)
        .title(" confirm delete ")
        .border_style(Style::new().fg(Color::Red));
    let text = vec![
        Line::from(format!("Delete {} symlink(s) for:", r.links.len())),
        Line::from(Span::styled(r.loc.clone(), Style::new().bold())),
        Line::from(format!("({} reclaimable)", iec_size(r.size))),
        Line::from(""),
        Line::from(Span::styled(
            "y = delete    any other key = cancel",
            Style::new().fg(Color::Yellow),
        )),
    ];
    frame.render_widget(Paragraph::new(text).block(block), area);
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};

    fn row(loc: &str, age: u64, deletable: bool, protected: bool) -> Row {
        Row {
            size: 2048,
            age,
            newest_mtime: 0,
            count: 1,
            loc: loc.to_string(),
            kind: walk::SourceKind::Unknown,
            links: vec![loc.to_string()],
            deletable,
            protected,
            key: loc.to_string(),
        }
    }

    fn app(rows: Vec<Row>, palette: Option<Palette>, home: Option<&str>) -> App {
        let mut app = App::new(
            Vec::new(),
            Cache::empty(),
            0,
            Path::new("/"),
            false,
            true,
            0,
            0,
            SortKey::Name,
            None,
            home.map(PathBuf::from),
            palette,
        );
        app.rows = rows;
        app.rebuild_view();
        app
    }

    fn render(app: &App) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(120, 18)).unwrap();
        terminal.draw(|frame| ui(frame, app)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn line(buffer: &Buffer, y: u16) -> String {
        (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect()
    }

    fn column(buffer: &Buffer, y: u16, text: &str) -> u16 {
        let symbols: Vec<_> = (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect();
        let needle: Vec<_> = text.chars().map(|c| c.to_string()).collect();
        symbols
            .windows(needle.len())
            .position(|window| window.iter().zip(&needle).all(|(a, b)| *a == b))
            .unwrap() as u16
    }

    #[test]
    fn table_uses_home_for_locations() {
        let app = app(
            vec![
                row("/home/test/project/result", 7200, true, false),
                row("/home/tester/result", 3600, true, false),
            ],
            None,
            Some("/home/test"),
        );
        let buffer = render(&app);
        assert!(line(&buffer, 2).contains("~/project/result"));
        assert!(line(&buffer, 3).contains("/home/tester/result"));

        let mut no_home = app;
        no_home.home = None;
        assert!(line(&render(&no_home), 2).contains("/home/test/project/result"));
    }

    #[test]
    fn reverse_keeps_selection_and_highlight() {
        let mut app = app(
            vec![row("/a", 7200, true, false), row("/b", 3600, true, false)],
            None,
            None,
        );
        app.desc = !app.desc;
        app.rebuild_view();
        let buffer = render(&app);
        assert!(line(&buffer, 2).contains("/b"));
        assert!(line(&buffer, 3).contains("/a"));
        assert_eq!(app.rows[app.selected_row().unwrap()].loc, "/b");
        let selected = &buffer[(column(&buffer, 2, "/b"), 2)];
        let other = &buffer[(column(&buffer, 3, "/a"), 3)];
        assert!(selected.modifier.contains(Modifier::REVERSED));
        assert!(!other.modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn protected_and_root_owned_markers_and_delete_guards() {
        let mut app = app(
            vec![row("/a", 7200, false, true), row("/b", 3600, false, false)],
            None,
            None,
        );
        let buffer = render(&app);
        assert!(line(&buffer, 2).contains("/a  [protected]"));
        assert!(line(&buffer, 3).contains("/b  [root-owned]"));
        assert_eq!(buffer[(column(&buffer, 2, "/a"), 2)].fg, Color::DarkGray);
        assert_eq!(buffer[(column(&buffer, 3, "/b"), 3)].fg, Color::DarkGray);
        request_delete(&mut app);
        assert!(app.confirm.is_none());
        assert!(app.status.contains("protected"));
        move_sel(&mut app, 1);
        request_delete(&mut app);
        assert!(app.confirm.is_none());
        assert!(app.status.contains("root-owned"));
    }

    #[test]
    fn size_and_age_cells_use_palette_without_coloring_other_cells() {
        let palette = Palette::default();
        let mut smaller = row("/a", 7200, true, false);
        smaller.size = 1024;
        let mut app = app(
            vec![smaller, row("/b", 3600, false, true)],
            Some(palette),
            None,
        );
        let buffer = render(&app);
        for (y, age, text) in [(2, 7200, "2h"), (3, 3600, "1h")] {
            let (r, g, b) = color::age_rgb(age, palette);
            let cell = &buffer[(column(&buffer, y, text), y)];
            assert_eq!(cell.fg, Color::Rgb(r, g, b));
            assert_eq!(cell.modifier.contains(Modifier::REVERSED), y == 2);
        }
        for (y, size, text) in [(2, 1024, "1.0KB"), (3, 2048, "2.0KB")] {
            let (r, g, b) = color::size_rgb(size, 2048, palette);
            let cell = &buffer[(column(&buffer, y, text), y)];
            assert_eq!(cell.fg, Color::Rgb(r, g, b));
            assert_eq!(cell.modifier.contains(Modifier::REVERSED), y == 2);
        }
        assert_eq!(buffer[(column(&buffer, 2, "/a"), 2)].fg, Color::Reset);
        assert_eq!(buffer[(column(&buffer, 3, "/b"), 3)].fg, Color::DarkGray);

        app.show_all = false;
        app.rebuild_view();
        let buffer = render(&app);
        let (r, g, b) = color::size_rgb(1024, 1024, palette);
        assert_eq!(
            buffer[(column(&buffer, 2, "1.0KB"), 2)].fg,
            Color::Rgb(r, g, b)
        );
    }

    #[test]
    fn no_palette_leaves_size_age_roots_and_kind_uncolored() {
        let app = app(
            vec![row("/a", 7200, true, false), row("/b", 3600, false, true)],
            None,
            None,
        );
        let buffer = render(&app);
        assert_eq!(buffer[(column(&buffer, 2, "2h"), 2)].fg, Color::Reset);
        assert_eq!(buffer[(column(&buffer, 3, "1h"), 3)].fg, Color::DarkGray);
        assert_eq!(buffer[(column(&buffer, 2, "2.0KB"), 2)].fg, Color::Reset);
        assert_eq!(buffer[(column(&buffer, 3, "2.0KB"), 3)].fg, Color::DarkGray);
        let roots_x = column(&buffer, 1, "ROOTS") + 4;
        assert_eq!(buffer[(roots_x, 2)].fg, Color::Reset);
        assert_eq!(buffer[(roots_x, 3)].fg, Color::DarkGray);
        assert!(buffer[(roots_x, 2)].modifier.contains(Modifier::REVERSED));
        assert!(!buffer[(roots_x, 3)].modifier.contains(Modifier::REVERSED));
        assert_eq!(buffer[(column(&buffer, 2, "unknown"), 2)].fg, Color::Reset);
        assert_eq!(
            buffer[(column(&buffer, 3, "unknown"), 3)].fg,
            Color::DarkGray
        );
        assert!(
            buffer[(column(&buffer, 2, "unknown"), 2)]
                .modifier
                .contains(Modifier::REVERSED)
        );
    }

    #[test]
    fn roots_cells_use_visible_scale_and_preserve_row_styles() {
        for palette in [
            Palette::default(),
            Palette {
                dark: false,
                background: (255, 255, 255),
            },
        ] {
            let mut rows = vec![
                row("/a", 3600, true, false),
                row("/b", 3600, false, true),
                row("/c", 3600, true, false),
            ];
            rows[1].count = 6;
            rows[2].count = 11;
            let mut app = app(rows, Some(palette), None);
            let buffer = render(&app);
            let roots_x = column(&buffer, 1, "ROOTS") + 4;
            for (y, count) in [(2, 1), (3, 6), (4, 11)] {
                let (r, g, b) = color::roots_rgb(count, 11, palette);
                let cell = &buffer[(roots_x, y)];
                assert_eq!(
                    cell.symbol(),
                    count.to_string().chars().last().unwrap().to_string()
                );
                assert_eq!(cell.fg, Color::Rgb(r, g, b));
                assert_eq!(cell.modifier.contains(Modifier::REVERSED), y == 2);
            }
            assert_eq!(buffer[(column(&buffer, 3, "/b"), 3)].fg, Color::DarkGray);
            assert!(line(&buffer, 3).contains("[protected]"));
            app.selected = 1;
            let buffer = render(&app);
            assert!(buffer[(roots_x, 3)].modifier.contains(Modifier::REVERSED));
            assert_eq!(buffer[(column(&buffer, 3, "/b"), 3)].fg, Color::DarkGray);
        }
    }

    #[test]
    fn roots_scale_tracks_filtered_view() {
        let palette = Palette::default();
        let mut rows = vec![
            row("/a", 3600, true, false),
            row("/b", 3600, true, false),
            row("/c", 3600, false, true),
        ];
        rows[1].count = 6;
        rows[2].count = 11;
        rows[0].kind = walk::SourceKind::Direnv;
        rows[1].kind = walk::SourceKind::Direnv;
        let mut app = app(rows, Some(palette), None);
        let buffer = render(&app);
        let roots_x = column(&buffer, 1, "ROOTS") + 4;
        let (r, g, b) = color::roots_rgb(6, 11, palette);
        assert_eq!(buffer[(roots_x, 3)].fg, Color::Rgb(r, g, b));

        app.show_all = false;
        app.rebuild_view();
        let buffer = render(&app);
        let (r, g, b) = color::roots_rgb(6, 6, palette);
        assert_eq!(buffer[(roots_x, 3)].fg, Color::Rgb(r, g, b));
        assert_ne!(
            color::roots_rgb(6, 11, palette),
            color::roots_rgb(6, 6, palette)
        );

        app.show_all = true;
        app.kind = Some(walk::SourceKind::Direnv);
        app.rebuild_view();
        let buffer = render(&app);
        assert_eq!(buffer[(roots_x, 3)].fg, Color::Rgb(r, g, b));
    }

    #[test]
    fn roots_empty_and_all_one_views_are_muted() {
        for palette in [
            Palette::default(),
            Palette {
                dark: false,
                background: (255, 255, 255),
            },
        ] {
            let empty = render(&app(Vec::new(), Some(palette), None));
            assert!(line(&empty, 1).contains("ROOTS"));
            assert!(!empty[(0, 2)].modifier.contains(Modifier::REVERSED));

            let buffer = render(&app(
                vec![row("/a", 3600, true, false), row("/b", 3600, true, false)],
                Some(palette),
                None,
            ));
            let roots_x = column(&buffer, 1, "ROOTS") + 4;
            let (r, g, b) = color::size_rgb(0, 0, palette);
            for y in [2, 3] {
                assert_eq!(buffer[(roots_x, y)].fg, Color::Rgb(r, g, b));
            }

            let mut zero = row("/zero", 3600, true, false);
            zero.count = 0;
            let buffer = render(&app(vec![zero], Some(palette), None));
            assert_eq!(buffer[(roots_x, 2)].fg, Color::Rgb(r, g, b));
        }
    }

    #[test]
    fn kind_column_alignment_colors_and_highlight() {
        use walk::SourceKind::*;

        let kinds = [Direnv, GitHooks, HomeManager, Tack, NixBuild, Unknown];
        for palette in [
            Palette::default(),
            Palette {
                dark: false,
                background: (255, 255, 255),
            },
        ] {
            let rows = kinds
                .iter()
                .enumerate()
                .map(|(i, &kind)| {
                    let mut r = row(&format!("/item{i}"), 3600, i != 1, i == 1);
                    r.kind = kind;
                    r
                })
                .collect();
            let buffer = render(&app(rows, Some(palette), None));
            let kind_x = column(&buffer, 1, "KIND");
            let location_x = column(&buffer, 1, "LOCATION");
            assert_eq!(location_x - kind_x, 13);
            for (i, &kind) in kinds.iter().enumerate() {
                let y = i as u16 + 2;
                assert_eq!(column(&buffer, y, kind.as_str()), kind_x);
                assert_eq!(column(&buffer, y, &format!("/item{i}")), location_x);
                let (r, g, b) = color::kind_rgb(kind, palette);
                let cell = &buffer[(kind_x, y)];
                assert_eq!(cell.fg, Color::Rgb(r, g, b));
                assert_eq!(cell.modifier.contains(Modifier::REVERSED), i == 0);
            }
            assert!(line(&buffer, 3).contains("[protected]"));
            assert_eq!(buffer[(location_x, 3)].fg, Color::DarkGray);
            assert!(line(&buffer, 17).contains("K kind"));
        }
    }

    #[test]
    fn kind_sort_reverses_and_preserves_filter() {
        use walk::SourceKind::*;

        let mut rows = vec![
            row("/z", 30, true, false),
            row("/b", 30, true, false),
            row("/a", 30, true, false),
            row("/protected", 30, false, true),
            row("/young", 10, true, false),
            row("/small", 30, true, false),
        ];
        rows[0].kind = Tack;
        rows[1].kind = Direnv;
        rows[2].kind = Direnv;
        rows[3].kind = Direnv;
        rows[4].kind = Direnv;
        rows[5].kind = Direnv;
        rows[5].size = 1;
        let mut app = app(rows, None, None);
        app.min_size = 100;
        app.min_age = 20;
        app.show_all = false;
        app.set_sort(SortKey::Kind);
        assert!(!app.desc);
        assert_eq!(
            app.view
                .iter()
                .map(|&i| app.rows[i].loc.as_str())
                .collect::<Vec<_>>(),
            ["/a", "/b", "/z"]
        );
        app.set_sort(SortKey::Kind);
        assert!(app.desc);
        assert_eq!(
            app.view
                .iter()
                .map(|&i| app.rows[i].loc.as_str())
                .collect::<Vec<_>>(),
            ["/z", "/a", "/b"]
        );
        app.kind = Some(Direnv);
        app.selected = 2;
        app.rebuild_view();
        assert_eq!(
            app.view
                .iter()
                .map(|&i| app.rows[i].loc.as_str())
                .collect::<Vec<_>>(),
            ["/a", "/b"]
        );
        assert_eq!(app.selected, 1);
        app.show_all = true;
        app.rebuild_view();
        assert_eq!(
            app.view
                .iter()
                .map(|&i| app.rows[i].loc.as_str())
                .collect::<Vec<_>>(),
            ["/a", "/b", "/protected"]
        );
        assert_eq!(app.total_reclaimable(), 2048 * 4 + 1);
        app.set_sort(SortKey::Name);
        assert!(app.view.iter().all(|&i| app.rows[i].kind == Direnv));
    }

    #[test]
    fn rescan_preserves_kind_filter_and_captured_home() {
        use std::os::unix::fs::symlink;

        let dir = std::env::temp_dir().join(format!("gcan-tui-test-{}", std::process::id()));
        let home = dir.join("home");
        let roots = dir.join("gcroots");
        let tack = home.join(".local/state/tack/project/gcroots/pin");
        let result = home.join("result");
        std::fs::create_dir_all(tack.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&roots).unwrap();
        symlink("/nonexistent-gcan-target", &tack).unwrap();
        symlink("/nonexistent-gcan-target", &result).unwrap();
        symlink(&tack, roots.join("tack")).unwrap();
        symlink(&result, roots.join("result")).unwrap();

        let mut app = App::new(
            walk::scan(&roots),
            Cache::empty(),
            0,
            &roots,
            false,
            true,
            0,
            0,
            SortKey::Name,
            Some(walk::SourceKind::Tack),
            Some(home.clone()),
            None,
        );
        assert_eq!(app.rows.len(), 2);
        assert_eq!(app.view.len(), 1);
        assert!(app.rows[app.view[0]].kind == walk::SourceKind::Tack);
        assert!(line(&render(&app), 2).contains("~/.local/state/tack/project/gcroots/pin"));
        app.show_all = false;
        app.rebuild_view();
        app.show_all = true;
        app.rescan();
        assert_eq!(app.view.len(), 1);
        assert!(app.rows[app.view[0]].kind == walk::SourceKind::Tack);
        assert!(line(&render(&app), 2).contains("~/.local/state/tack/project/gcroots/pin"));
        app.home = None;
        app.rescan();
        assert!(app.view.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn confirmation_keeps_raw_location_and_style() {
        let mut app = app(
            vec![row("/home/test/project/result", 7200, true, false)],
            Some(Palette::default()),
            Some("/home/test"),
        );
        request_delete(&mut app);
        let buffer = render(&app);
        assert!(line(&buffer, 2).contains("~/project/result"));
        let y = 7;
        assert!(line(&buffer, y).contains("/home/test/project/result"));
        let cell = &buffer[(column(&buffer, y, "/home/test/project/result"), y)];
        assert_eq!(cell.fg, Color::Reset);
        assert!(cell.modifier.contains(Modifier::BOLD));
        assert!(!cell.modifier.contains(Modifier::REVERSED));
    }
}

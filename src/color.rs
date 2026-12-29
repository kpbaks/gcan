use std::{ffi::OsStr, io::IsTerminal, time::Duration};

type Rgb = (u8, u8, u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub dark: bool,
    pub background: Rgb,
}

impl Default for Palette {
    fn default() -> Self {
        Self {
            dark: true,
            background: (13, 17, 23),
        }
    }
}

/// Refined GitHub's file-age-color feature and heat-map, adapted for terminals.
/// <https://github.com/refined-github/refined-github/blob/main/source/features/file-age-color.tsx>
/// <https://github.com/refined-github/refined-github/blob/main/source/helpers/math.ts>
/// <https://github.com/refined-github/refined-github/blob/main/source/github-helpers/heat-map.css>
pub fn age_rgb(age: u64, palette: Palette) -> Rgb {
    let muted = muted(palette);
    const DAY: u64 = 24 * 60 * 60;
    if age > 360 * DAY {
        mix(muted, palette.background, 6)
    } else if age > 120 * DAY {
        mix(muted, palette.background, 8)
    } else {
        let heat = 1 + (age.saturating_sub(1) / 200_000).min(9) as u32;
        heat_rgb(heat, palette)
    }
}

pub fn size_rgb(size: u64, max_size: u64, palette: Palette) -> Rgb {
    let heat = if max_size == 0 {
        10
    } else {
        10 - ((u128::from(size.min(max_size)) * 10 / u128::from(max_size)) as u32).min(9)
    };
    heat_rgb(heat, palette)
}

pub fn roots_rgb(count: usize, max_count: usize, palette: Palette) -> Rgb {
    size_rgb(
        u64::try_from(count.saturating_sub(1)).unwrap_or(u64::MAX),
        u64::try_from(max_count.saturating_sub(1)).unwrap_or(u64::MAX),
        palette,
    )
}

pub fn kind_rgb(kind: crate::walk::SourceKind, palette: Palette) -> (u8, u8, u8) {
    use crate::walk::SourceKind;

    match (kind, palette.dark) {
        (SourceKind::Direnv, true) => (63, 185, 80),
        (SourceKind::Direnv, false) => (26, 127, 55),
        (SourceKind::GitHooks, true) => (88, 166, 255),
        (SourceKind::GitHooks, false) => (9, 105, 218),
        (SourceKind::HomeManager, true) => (188, 140, 255),
        (SourceKind::HomeManager, false) => (130, 80, 223),
        (SourceKind::Tack, true) => (240, 136, 62),
        (SourceKind::Tack, false) => (154, 70, 0),
        (SourceKind::NixBuild, true) => (57, 197, 207),
        (SourceKind::NixBuild, false) => (5, 100, 110),
        (SourceKind::Unknown, true) => (145, 152, 161),
        (SourceKind::Unknown, false) => (89, 99, 110),
    }
}

fn muted(palette: Palette) -> Rgb {
    if palette.dark {
        (145, 152, 161)
    } else {
        (89, 99, 110)
    }
}

fn heat_rgb(heat: u32, palette: Palette) -> Rgb {
    let orange = if heat == 10 { 0 } else { 11 - heat };
    mix((194, 78, 0), muted(palette), orange)
}

fn mix(first: Rgb, second: Rgb, weight: u32) -> Rgb {
    let channel =
        |a: u8, b: u8| ((u32::from(a) * weight + u32::from(b) * (10 - weight) + 5) / 10) as u8;
    (
        channel(first.0, second.0),
        channel(first.1, second.1),
        channel(first.2, second.2),
    )
}

pub fn detect() -> Option<Palette> {
    detect_with(
        std::io::stdin().is_terminal(),
        std::io::stdout().is_terminal(),
        std::env::var_os("NO_COLOR").as_deref(),
        std::env::var_os("TERM").as_deref(),
        || {
            let mut options = terminal_colorsaurus::QueryOptions::default();
            options.timeout = Duration::from_millis(100);
            let colors = terminal_colorsaurus::color_palette(options).ok()?;
            Some(Palette {
                dark: colors.theme_mode() == terminal_colorsaurus::ThemeMode::Dark,
                background: colors.background.scale_to_8bit(),
            })
        },
    )
}

fn detect_with(
    stdin_tty: bool,
    stdout_tty: bool,
    no_color: Option<&OsStr>,
    term: Option<&OsStr>,
    query: impl FnOnce() -> Option<Palette>,
) -> Option<Palette> {
    if !stdin_tty
        || !stdout_tty
        || no_color.is_some_and(|value| !value.is_empty())
        || term == Some(OsStr::new("dumb"))
    {
        return None;
    }
    Some(query().unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 24 * 60 * 60;
    const DARK: Palette = Palette {
        dark: true,
        background: (13, 17, 23),
    };
    const LIGHT: Palette = Palette {
        dark: false,
        background: (255, 255, 255),
    };

    #[test]
    fn kind_colors_are_distinct_deterministic_and_legible() {
        use crate::walk::SourceKind;

        fn kinds() -> [SourceKind; 6] {
            [
                SourceKind::Direnv,
                SourceKind::GitHooks,
                SourceKind::HomeManager,
                SourceKind::Tack,
                SourceKind::NixBuild,
                SourceKind::Unknown,
            ]
        }

        fn luminance((r, g, b): Rgb) -> f64 {
            fn linear(channel: u8) -> f64 {
                let value = f64::from(channel) / 255.0;
                if value <= 0.04045 {
                    value / 12.92
                } else {
                    ((value + 0.055) / 1.055).powf(2.4)
                }
            }
            0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
        }

        for palette in [DARK, LIGHT] {
            let colors = kinds().map(|kind| kind_rgb(kind, palette));
            assert_eq!(colors, kinds().map(|kind| kind_rgb(kind, palette)));
            for (index, color) in colors.iter().enumerate() {
                assert!(
                    !colors[..index].contains(color),
                    "duplicate color: {color:?}"
                );
                let foreground = luminance(*color);
                let background = luminance(palette.background);
                let contrast =
                    (foreground.max(background) + 0.05) / (foreground.min(background) + 0.05);
                assert!(contrast >= 4.5, "low contrast for {color:?}: {contrast}");
            }
        }
    }

    #[test]
    fn heat_band_boundaries_and_mixes() {
        let cases = [
            (
                DARK,
                [
                    (194, 78, 0),
                    (189, 85, 16),
                    (184, 93, 32),
                    (179, 100, 48),
                    (174, 108, 64),
                    (170, 115, 81),
                    (165, 122, 97),
                    (160, 130, 113),
                    (155, 137, 129),
                    (145, 152, 161),
                ],
            ),
            (
                LIGHT,
                [
                    (194, 78, 0),
                    (184, 80, 11),
                    (173, 82, 22),
                    (163, 84, 33),
                    (152, 86, 44),
                    (142, 89, 55),
                    (131, 91, 66),
                    (121, 93, 77),
                    (110, 95, 88),
                    (89, 99, 110),
                ],
            ),
        ];
        for (palette, colors) in cases {
            assert_eq!(age_rgb(0, palette), colors[0]);
            for boundary in 1..=10 {
                let age = boundary as u64 * 200_000;
                let before_and_at = colors[(boundary - 1).min(9)];
                let after = colors[boundary.min(9)];
                assert_eq!(age_rgb(age - 1, palette), before_and_at, "age {}", age - 1);
                assert_eq!(age_rgb(age, palette), before_and_at, "age {age}");
                assert_eq!(age_rgb(age + 1, palette), after, "age {}", age + 1);
            }
            assert_eq!(age_rgb(120 * DAY, palette), colors[9]);
        }
    }

    #[test]
    fn size_heat_uses_relative_size() {
        for (palette, muted) in [(DARK, (145, 152, 161)), (LIGHT, (89, 99, 110))] {
            assert_eq!(size_rgb(0, 0, palette), muted);
            assert_eq!(size_rgb(0, 100, palette), muted);
            assert_eq!(size_rgb(9, 100, palette), muted);
            for boundary in 1..=9 {
                let size = boundary * 10;
                assert_eq!(
                    size_rgb(size - 1, 100, palette),
                    heat_rgb(11 - boundary as u32, palette)
                );
                assert_eq!(
                    size_rgb(size, 100, palette),
                    heat_rgb(10 - boundary as u32, palette)
                );
                assert_eq!(
                    size_rgb(size + 1, 100, palette),
                    heat_rgb(10 - boundary as u32, palette)
                );
            }
            assert_eq!(size_rgb(100, 100, palette), (194, 78, 0));
            assert_eq!(size_rgb(u64::MAX, u64::MAX, palette), (194, 78, 0));
            assert_eq!(size_rgb(u64::MAX, 1, palette), (194, 78, 0));
        }
    }

    #[test]
    fn roots_heat_uses_relative_count_above_one() {
        for (palette, muted, intermediate) in [
            (DARK, (145, 152, 161), (174, 108, 64)),
            (LIGHT, (89, 99, 110), (152, 86, 44)),
        ] {
            assert_eq!(roots_rgb(0, 0, palette), muted);
            assert_eq!(roots_rgb(0, 1, palette), muted);
            assert_eq!(roots_rgb(1, 1, palette), muted);
            assert_eq!(roots_rgb(0, 2, palette), muted);
            assert_eq!(roots_rgb(1, 2, palette), muted);
            assert_eq!(roots_rgb(2, 2, palette), (194, 78, 0));
            assert_eq!(roots_rgb(1, 11, palette), muted);
            assert_eq!(roots_rgb(2, 11, palette), size_rgb(1, 10, palette));
            assert_eq!(roots_rgb(6, 11, palette), intermediate);
            assert_eq!(roots_rgb(11, 11, palette), (194, 78, 0));
            assert_eq!(roots_rgb(12, 11, palette), (194, 78, 0));
        }
    }

    #[test]
    fn roots_heat_handles_large_counts() {
        for (palette, muted) in [(DARK, (145, 152, 161)), (LIGHT, (89, 99, 110))] {
            let step = (usize::MAX - 1) / 10;
            assert_eq!(roots_rgb(step, usize::MAX, palette), muted);
            assert_eq!(
                roots_rgb(step + 2, usize::MAX, palette),
                size_rgb(1, 10, palette)
            );
            assert_eq!(
                roots_rgb(usize::MAX / 2 + 1, usize::MAX, palette),
                size_rgb(1, 2, palette)
            );
            assert_eq!(roots_rgb(usize::MAX, usize::MAX, palette), (194, 78, 0));
            assert_eq!(roots_rgb(usize::MAX, 2, palette), (194, 78, 0));
        }
    }

    #[test]
    fn opacity_boundaries_and_compositing() {
        for (palette, muted, dim, dimmer) in [
            (DARK, (145, 152, 161), (119, 125, 133), (92, 98, 106)),
            (LIGHT, (89, 99, 110), (122, 130, 139), (155, 161, 168)),
            (
                Palette {
                    dark: true,
                    background: (10, 100, 200),
                },
                (145, 152, 161),
                (118, 142, 169),
                (91, 131, 177),
            ),
        ] {
            assert_eq!(age_rgb(120 * DAY - 1, palette), muted);
            assert_eq!(age_rgb(120 * DAY, palette), muted);
            assert_eq!(age_rgb(120 * DAY + 1, palette), dim);
            assert_eq!(age_rgb(360 * DAY - 1, palette), dim);
            assert_eq!(age_rgb(360 * DAY, palette), dim);
            assert_eq!(age_rgb(360 * DAY + 1, palette), dimmer);
            assert_eq!(age_rgb(u64::MAX, palette), dimmer);
        }
    }

    #[test]
    fn detection_gates_query() {
        let no_query = || -> Option<Palette> { panic!("query should not run") };
        assert_eq!(detect_with(false, true, None, None, no_query), None);
        assert_eq!(detect_with(true, false, None, None, no_query), None);
        assert_eq!(
            detect_with(true, true, Some(OsStr::new("1")), None, no_query),
            None
        );
        assert_eq!(
            detect_with(true, true, None, Some(OsStr::new("dumb")), no_query),
            None
        );
    }

    #[test]
    fn detection_uses_query_or_dark_fallback() {
        assert_eq!(detect_with(true, true, None, None, || None), Some(DARK));
        assert_eq!(
            detect_with(
                true,
                true,
                Some(OsStr::new("")),
                Some(OsStr::new("xterm")),
                || Some(LIGHT)
            ),
            Some(LIGHT)
        );
        let custom = Palette {
            dark: false,
            background: (5, 6, 7),
        };
        assert_eq!(
            detect_with(true, true, None, None, || Some(custom)),
            Some(custom)
        );
    }
}

//! Every picture and pixel check here goes through the real `qe-render`, with fonts named
//! directly and fixed text settings.
use qe_api::{
    Bitmap, Color, Dip, DisplayList, DrawCommand, InputEvent, InputKind, Point, Rect, Renderer,
    Theme, ThemeKind, View, ViewContext, WidgetId,
};
use qe_render::{BitmapRenderer, TextSettings};
use qe_shell::{CaptionHit, ContrastColors, Tab, TabStrip};
use qe_ui::MenuBar;
use std::path::PathBuf;

mod support;
use support::*;

const WIDTH: f32 = 700.0;
const HEIGHT: f32 = 48.0;

fn contrast() -> ContrastColors {
    ContrastColors {
        window: Color::rgb(0, 0, 0),
        window_text: Color::rgb(255, 255, 255),
        highlight: Color::rgb(26, 235, 255),
        highlight_text: Color::rgb(0, 0, 0),
        gray_text: Color::rgb(63, 242, 63),
    }
}
fn theme_for(name: &str) -> Theme {
    match name {
        "light" => Theme::new(ThemeKind::Light),
        "dark" => Theme::new(ThemeKind::Dark),
        _ => {
            let c = contrast();
            let mut theme = Theme::new(ThemeKind::Dark);
            theme.text_background = c.window;
            theme.tab_background = c.window;
            theme.tab_selected = c.highlight;
            theme.map_box_fill = c.highlight_text;
            theme.text = c.window_text;
            theme.dim_text = c.window_text;
            theme.border = c.window_text;
            theme
        }
    }
}
fn sample(name: &str, maximized: bool) -> TabStrip {
    let mut s = TabStrip::new(vec![
        Tab::new("Untitled"),
        Tab::new("Example.rs"),
        Tab::new("A longer tab name"),
    ]);
    s.tabs_mut()[1].dirty = true;
    if name == "contrast" {
        s.set_high_contrast(Some(contrast()));
    }
    s.set_maximized(maximized);
    s.layout(rect(0.0, 0.0, WIDTH, s.row_height()), &RealMeasurer);
    s
}
fn background(c: Color) -> [u8; 3] {
    [c.r, c.g, c.b]
}
fn device(b: Rect, scale: f32) -> (u32, u32, u32, u32) {
    (
        (b.x.0 * scale).round() as u32,
        (b.y.0 * scale).round() as u32,
        ((b.x.0 + b.width.0) * scale).round() as u32,
        ((b.y.0 + b.height.0) * scale).round() as u32,
    )
}
/// The ink's center must be within one device pixel of the box's center, on each axis.
fn assert_centered(image: &Bitmap, b: Rect, bg: [u8; 3], scale: f32, what: &str) {
    let area = device(b, scale);
    let ink = ink_box(image, area, bg, 40).unwrap_or_else(|| panic!("{what}: no ink"));
    assert!(
        ink.0 >= area.0 && ink.1 >= area.1 && ink.2 <= area.2 && ink.3 <= area.3,
        "{what}: ink {ink:?} leaves its box {area:?}"
    );
    let (cx, cy) = ((ink.0 + ink.2) as f32 / 2.0, (ink.1 + ink.3) as f32 / 2.0);
    let (bx, by) = (
        (area.0 + area.2) as f32 / 2.0,
        (area.1 + area.3) as f32 / 2.0,
    );
    let limit = 1.0;
    assert!(
        (cx - bx).abs() <= limit && (cy - by).abs() <= limit,
        "{what}: ink center ({cx}, {cy}) is off box center ({bx}, {by}); ink {ink:?}, box {area:?}"
    );
}

#[test]
fn saved_images_in_three_themes_at_three_scales() {
    for name in ["light", "dark", "contrast"] {
        for dpi in [96, 144, 192] {
            let image = render_strip(&sample(name, false), &theme_for(name), dpi, WIDTH, HEIGHT);
            let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/images")
                .join(format!("top-row-{name}-{dpi}.png"));
            if std::env::var_os("QE_SHELL_UPDATE_IMAGES").is_some() {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, encode_png(&image)).unwrap();
            }
            let saved = decode_own_png(&std::fs::read(&path).unwrap());
            let current = raw_pixels(&image);
            assert_eq!(saved.len(), current.len(), "{}", path.display());
            // The same 3 pixels of one glyph sometimes draw differently: 9 values of
            // 302,400 at 150%, the most by 59. The M5 builder proved with
            // `crates/qe-render/examples/repeat_stress.rs` that this comes from DirectWrite,
            // so no code here can fix it. So the count is what decides: 1 in 10,000 may
            // differ. A real change moves far more values than this, and fails.
            let far: Vec<(usize, u8)> = saved
                .iter()
                .zip(&current)
                .enumerate()
                .map(|(i, (a, b))| (i, a.abs_diff(*b)))
                .filter(|(_, d)| *d > 3)
                .collect();
            let worst = far.iter().map(|(_, d)| *d).max().unwrap_or(0);
            if !far.is_empty() {
                println!(
                    "{}: {} values differ by more than 3, the most by {worst}: {far:?}",
                    path.display(),
                    far.len()
                );
            }
            let allowed = saved.len() / 10_000;
            assert!(
                far.len() <= allowed,
                "{} differs in {} channels (allowed {allowed}), the most by {worst}, first at byte {:?}",
                path.display(),
                far.len(),
                far.first()
            );
        }
    }
}

#[test]
fn the_real_renderer_draws_every_token_and_family_without_error() {
    // `render_strip` unwraps `draw`, which fails on a family it does not know.
    for name in ["light", "dark", "contrast"] {
        for maximized in [false, true] {
            render_strip(
                &sample(name, maximized),
                &theme_for(name),
                96,
                WIDTH,
                HEIGHT,
            );
        }
    }
}

#[test]
fn icons_and_text_sit_in_the_center_of_their_boxes() {
    for name in ["light", "dark"] {
        let theme = theme_for(name);
        let row = background(theme.tab_background);
        let active = background(theme.tab_selected);
        for maximized in [false, true] {
            for dpi in [96, 120, 144, 192] {
                let scale = dpi as f32 / 96.0;
                let s = sample(name, maximized);
                let image = render_strip(&s, &theme, dpi, WIDTH, HEIGHT);
                let tree = s.widgets().unwrap();
                let find = |label: &str| {
                    tree.children
                        .iter()
                        .find(|w| w.name == label)
                        .unwrap_or_else(|| panic!("{label}"))
                        .bounds
                };
                for label in ["Minimize", "Maximize or restore", "Close window"] {
                    assert_centered(
                        &image,
                        find(label),
                        row,
                        scale,
                        &format!("{name} {dpi} {maximized} {label}"),
                    );
                }
                // The tab's X in its 16 circle, which Chrome centers 20 below the row's
                // top, on the active tab and on another.
                let close = |i: usize| {
                    let b = tree.children[i].children[0].bounds;
                    rect(b.x.0 + 6.0, b.y.0 + 6.0, 16.0, 16.0)
                };
                assert_centered(&image, close(0), active, scale, "active tab X");
                assert_centered(&image, close(2), row, scale, "tab X");
                // Tab text sits on the center of Chrome's 41-high strip.
                let b = s.tab_rects()[0];
                let text = rect(b.x.0 + 11.0, 0.0, 100.0, 41.0);
                let area = device(text, scale);
                let ink = ink_box(&image, area, active, 60).expect("tab text");
                let center = (ink.1 + ink.3) as f32 / 2.0;
                let tab_center = (area.1 + area.3) as f32 / 2.0;
                assert!(
                    (center - tab_center).abs() <= 1.5 + scale,
                    "{name} {dpi}: text center {center} is off tab center {tab_center}"
                );
            }
        }
    }
}

#[test]
fn plus_stays_inside_its_box() {
    for name in ["light", "dark", "contrast"] {
        let theme = theme_for(name);
        // Chrome's + is a 28 circle 6 below the window's top: 5 into a restored row,
        // which starts below the border, and 6 into a maximized one.
        for (maximized, y) in [(false, 5.0), (true, 6.0)] {
            let s = sample(name, maximized);
            assert_eq!(s.plus_rect().y.0, y);
            for dpi in [96, 144, 192] {
                let scale = dpi as f32 / 96.0;
                let image = render_strip(&s, &theme, dpi, WIDTH, HEIGHT);
                let plus = s.plus_rect();
                let bg = background(theme.tab_background);
                let area = device(plus, scale);
                let ink = ink_box(&image, area, bg, 40).expect("plus");
                // Clear of the box's edges on all four sides.
                let margin = (3.0 * scale) as u32;
                assert!(
                    ink.0 >= area.0 + margin
                        && ink.2 + margin <= area.2
                        && ink.1 >= area.1 + margin
                        && ink.3 + margin <= area.3,
                    "{name} {dpi}: ink {ink:?} in {area:?}"
                );
            }
        }
    }
}

#[test]
fn active_tab_joins_the_menu_bar_with_no_rule() {
    for name in ["light", "dark"] {
        let theme = theme_for(name);
        let s = sample(name, false);
        for dpi in [96, 144, 192] {
            let scale = dpi as f32 / 96.0;
            let image = render_strip(&s, &theme, dpi, WIDTH, HEIGHT);
            let x = (150.0 * scale) as u32;
            let bar = background(theme.tab_selected);
            for y in [38.0, 39.0, 41.0, 47.0] {
                assert_eq!(
                    pixel(&image, x, (y * scale) as u32),
                    bar,
                    "{name} {dpi} y={y}"
                );
            }
            // The row color stops at the row: the next tab's bottom meets the bar.
            let other = (300.0 * scale) as u32;
            assert_eq!(
                pixel(&image, other, (38.5 * scale) as u32),
                background(theme.tab_background)
            );
            assert_eq!(pixel(&image, other, (39.5 * scale) as u32), bar);
            // Top corners are round, and the bottom corners curve out into the row, as
            // Chrome's do: 12 wide, so the row shows above the curve and not at its foot.
            assert_eq!(
                pixel(&image, (12.0 * scale) as u32, (7.0 * scale) as u32),
                background(theme.tab_background),
                "round top corner"
            );
            assert_eq!(
                pixel(&image, (6.0 * scale) as u32, (38.5 * scale) as u32),
                bar,
                "the curve's foot"
            );
            assert_eq!(
                pixel(&image, (6.0 * scale) as u32, (29.0 * scale) as u32),
                background(theme.tab_background),
                "above the curve"
            );
        }
    }
}

#[test]
fn tab_close_x_is_chromes_8_by_8() {
    // Chrome 158's X at 100% is ink 8 pixels wide and 8 high.
    let theme = theme_for("light");
    let mut s = sample("light", false);
    s.set_focused(None);
    let image = render_strip(&s, &theme, 96, WIDTH, HEIGHT);
    let tree = s.widgets().unwrap();
    let tab = tree.children[2].children[0].bounds;
    let bg = background(theme.tab_background);
    let b = ink_box(&image, device(tab, 1.0), bg, 40).unwrap();
    assert_eq!((b.2 - b.0, b.3 - b.1), (8, 8), "{b:?}");
}

#[test]
fn focus_outline_shows_in_pixels() {
    let theme = theme_for("light");
    let mut s = sample("light", false);
    let before = render_strip(&s, &theme, 96, WIDTH, HEIGHT);
    s.set_focused(Some(CaptionHit::NewTab));
    let after = render_strip(&s, &theme, 96, WIDTH, HEIGHT);
    // The ring follows the + circle: its top is at the circle's top.
    let plus = s.plus_rect();
    let (x, y) = ((plus.x.0 + 14.0) as u32, plus.y.0 as u32);
    assert_ne!(pixel(&before, x, y), pixel(&after, x, y));
}

#[test]
fn hover_shows_in_pixels() {
    let theme = theme_for("dark");
    let mut s = sample("dark", false);
    let before = render_strip(&s, &theme, 96, WIDTH, HEIGHT);
    let plus = s.plus_rect();
    let at = Point {
        x: Dip(plus.x.0 + 4.0),
        y: Dip(20.0),
    };
    s.handle(
        &InputEvent {
            time_us: 0,
            kind: InputKind::MouseMove { at },
        },
        &mut qe_api::ViewContext::default(),
    );
    let after = render_strip(&s, &theme, 96, WIDTH, HEIGHT);
    let (x, y) = (plus.x.0 as u32 + 4, 20);
    assert_ne!(pixel(&before, x, y), pixel(&after, x, y));
}

#[test]
fn plus_is_square_and_centered() {
    for name in ["light", "dark"] {
        let theme = theme_for(name);
        let bg = background(theme.tab_background);
        for dpi in [96, 144, 192] {
            let scale = dpi as f32 / 96.0;
            let s = sample(name, false);
            let image = render_strip(&s, &theme, dpi, WIDTH, HEIGHT);
            let plus = s.plus_rect();
            let part = rect(plus.x.0, plus.y.0, 28.0, 28.0);
            let area = device(part, scale);
            // ClearType smears ink sideways into red and blue, which is not the glyph's
            // shape, so this reads green alone, the middle of each pixel.
            let green = |x: u32, y: u32| pixel(&image, x, y)[1].abs_diff(bg[1]) > 20;
            let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0, 0);
            for y in area.1..area.3 {
                for x in area.0..area.2 {
                    if green(x, y) {
                        x0 = x0.min(x);
                        y0 = y0.min(y);
                        x1 = x1.max(x + 1);
                        y1 = y1.max(y + 1);
                    }
                }
            }
            let (w, h) = (x1 - x0, y1 - y0);
            println!("measured {name} {dpi}: plus ink {w} x {h} px");
            assert!(w.abs_diff(h) <= 1, "{name} {dpi}: {w} x {h}");
            assert_centered(&image, part, bg, scale, &format!("{name} {dpi} plus"));
        }
    }
}

#[test]
fn plus_hover_pixels_fill_its_box_with_round_corners() {
    let theme = theme_for("dark");
    let mut s = sample("dark", false);
    let plus = s.plus_rect();
    let at = Point {
        x: Dip(plus.x.0 + 4.0),
        y: Dip(20.0),
    };
    s.handle(
        &InputEvent {
            time_us: 0,
            kind: InputKind::MouseMove { at },
        },
        &mut qe_api::ViewContext::default(),
    );
    let image = render_strip(&s, &theme, 96, WIDTH, HEIGHT);
    let (x, top) = (plus.x.0.round() as u32, 12);
    let row = background(theme.tab_background);
    assert_ne!(pixel(&image, x + 20, 14), row, "filled");
    assert_eq!(pixel(&image, x + 32, top + 8), row, "nothing past the box");
    assert_eq!(pixel(&image, x, top), row, "the left corner is round");
    assert_eq!(pixel(&image, x + 30, top), row, "the right corner is round");
}

/// Terminal needs this: the frame reaches under the top of the window, and any pixel
/// with alpha below 255 would let the frame's title bar show through.
#[test]
fn every_pixel_is_opaque_so_that_the_extended_frame_stays_hidden() {
    for name in ["light", "dark", "contrast"] {
        let image = render_strip(&sample(name, false), &theme_for(name), 144, WIDTH, HEIGHT);
        let clear = image
            .bgra
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[3] != 255)
            .count();
        assert_eq!(clear, 0, "{name}");
    }
}

/// The real row and the real bar together, as the window paints them. Each image shows the
/// active tab running down into the bar, with the bar's first label focused.
#[test]
fn saved_images_of_the_active_tab_joining_the_bar() {
    const BAR_IMAGE_HEIGHT: f32 = 100.0;
    for name in ["light", "dark", "contrast"] {
        let theme = theme_for(name);
        for dpi in [96u32, 144, 192] {
            let scale = dpi as f32 / 96.0;
            let strip = sample(name, false);
            let row = strip.row_rect();
            let mut bar = MenuBar::new(WidgetId(700));
            let top = row.y.0 + row.height.0;
            bar.layout(
                rect(0.0, top, WIDTH, theme.menu_bar_height.0),
                &RealMeasurer,
            );
            bar.focus_first(&mut ViewContext::default());
            let mut list = DisplayList::default();
            list.push(DrawCommand::FillRect {
                rect: rect(0.0, 0.0, WIDTH, BAR_IMAGE_HEIGHT),
                color: theme.text_background,
            });
            strip.set_scale(scale);
            strip.draw(&mut list, &theme, &RealMeasurer);
            bar.draw(&mut list, &theme, &RealMeasurer);
            let (w, h) = (
                (WIDTH * scale).round() as u32,
                (BAR_IMAGE_HEIGHT * scale).round() as u32,
            );
            let mut renderer = BitmapRenderer::new(w, h).unwrap();
            renderer.set_dpi(dpi).unwrap();
            renderer
                .set_text_settings(TextSettings::reference())
                .unwrap();
            renderer.begin_frame().unwrap();
            renderer.draw(&list).unwrap();
            renderer.end_frame().unwrap();
            let image = renderer.bitmap().unwrap();

            // Far from any label, the bar has one color, with no line above it.
            let x = ((WIDTH - 40.0) * scale) as u32;
            let (first, last) = (
                (top * scale).ceil() as u32,
                ((top + theme.menu_bar_height.0) * scale).floor() as u32 - 1,
            );
            let flat = background(qe_ui::menu_bar_background(&theme));
            assert_eq!(
                pixel(&image, x, first),
                flat,
                "{name} {dpi}: the bar's first row"
            );
            assert_eq!(
                pixel(&image, x, last),
                flat,
                "{name} {dpi}: the bar's last row"
            );
            if name != "contrast" {
                // High contrast fills the active tab with the highlight color instead.
                let tab = strip.tab_rects()[strip.active()];
                let tab_x = ((tab.x.0 + tab.width.0 - 8.0) * scale) as u32;
                let tab_last = ((tab.y.0 + tab.height.0) * scale).ceil() as u32 - 1;
                assert_eq!(
                    pixel(&image, tab_x, tab_last),
                    flat,
                    "{name} {dpi}: the tab joins"
                );
            }

            let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/images")
                .join(format!("tab-and-bar-{name}-{dpi}.png"));
            if std::env::var_os("QE_SHELL_UPDATE_IMAGES").is_some() {
                std::fs::write(&path, encode_png(&image)).unwrap();
            }
            let saved = decode_own_png(&std::fs::read(&path).unwrap());
            let current = raw_pixels(&image);
            assert_eq!(saved.len(), current.len(), "{}", path.display());
            let far = saved
                .iter()
                .zip(&current)
                .filter(|(a, b)| a.abs_diff(**b) > 3)
                .count();
            // The same 1-in-10,000 allowance as the other saved images, for the same reason.
            assert!(far <= saved.len() / 10_000, "{}: {far}", path.display());
        }
    }
}

/// The tab hover card: Chrome's title over its folder line, 256 wide.
fn render_card(text: &qe_shell::CardText, name: &str, dpi: u32) -> Bitmap {
    let scale = dpi as f32 / 96.0;
    let theme = theme_for(name);
    let contrast = (name == "contrast").then(contrast);
    let (w, h) = qe_shell::card_size(text, &RealMeasurer);
    let mut list = DisplayList::default();
    qe_shell::draw_card(&mut list, text, &theme, contrast, &RealMeasurer, scale);
    let mut renderer =
        BitmapRenderer::new((w * scale).round() as u32, (h * scale).round() as u32).unwrap();
    renderer.set_dpi(dpi).unwrap();
    renderer
        .set_text_settings(TextSettings::reference())
        .unwrap();
    renderer.begin_frame().unwrap();
    renderer.draw(&list).unwrap();
    renderer.end_frame().unwrap();
    renderer.bitmap().unwrap()
}

#[test]
fn saved_images_of_the_hover_card() {
    let short = qe_shell::CardText {
        title: "notes.txt".into(),
        detail: "C:\\Users\\me\\Documents".into(),
    };
    let long = qe_shell::CardText {
        title: "A very long file name that goes on past the edge of the card.txt".into(),
        detail: "Not saved".into(),
    };
    for name in ["light", "dark", "contrast"] {
        for dpi in [96, 192] {
            for (kind, text) in [("short", &short), ("long", &long)] {
                let image = render_card(text, name, dpi);
                let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/images")
                    .join(format!("hover-card-{kind}-{name}-{dpi}.png"));
                if std::env::var_os("QE_SHELL_UPDATE_IMAGES").is_some() {
                    std::fs::write(&path, encode_png(&image)).unwrap();
                }
                let saved = decode_own_png(&std::fs::read(&path).unwrap());
                let current = raw_pixels(&image);
                assert_eq!(saved.len(), current.len(), "{}", path.display());
                // Same allowance as the row's pictures: DirectWrite moves a few glyph values.
                let far = saved
                    .iter()
                    .zip(&current)
                    .filter(|(a, b)| a.abs_diff(**b) > 3)
                    .count();
                assert!(
                    far <= saved.len() / 10_000,
                    "{} differs in {far} channels",
                    path.display()
                );
            }
        }
    }
}

#[test]
fn the_active_tabs_curve_leaves_its_neighbors_hover_shape_whole() {
    for name in ["light", "dark"] {
        let theme = theme_for(name);
        let mut s = sample(name, false);
        // The tab right of the active one, under the pointer.
        let b = s.tab_rects()[1];
        s.handle(
            &InputEvent {
                time_us: 0,
                kind: InputKind::MouseMove {
                    at: Point {
                        x: Dip(b.x.0 + b.width.0 / 2.0),
                        y: Dip(b.y.0 + 10.0),
                    },
                },
            },
            &mut qe_api::ViewContext::default(),
        );
        let image = render_strip(&s, &theme, 96, WIDTH, HEIGHT);
        // The hover shape starts 3 into the slot and ends 28 below the tab's top. Its
        // lower left corner is round, but this pixel is inside it, and inside the
        // active tab's right curve too.
        let body = b.x.0 + 3.0;
        let bottom = b.y.0 + 28.0;
        let inside = pixel(&image, (body + 5.0) as u32, (bottom - 4.0) as u32);
        let middle = pixel(&image, (body + 20.0) as u32, (bottom - 4.0) as u32);
        assert_eq!(inside, middle, "{name}: the curve cut the hover shape");
    }
}

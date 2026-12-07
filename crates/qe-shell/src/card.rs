//! The hover card under a tab, as plain data: its size and what it draws. Chrome 158's
//! `TabHoverCardBubbleView`: 256 wide, 12 inside each edge, the title at 13 and the site
//! under it at 12, 4 apart. Here the second line says where the file is.
use crate::ContrastColors;
use qe_api::{Color, Dip, DisplayList, DrawCommand, Point, Rect, TextMeasurer, Theme, ThemeKind};

pub const CARD_WIDTH: f32 = 256.0;
const PADDING: f32 = 12.0;
const GAP: f32 = 4.0;
const FONT: &str = "Segoe UI";
const TITLE_SIZE: f32 = 13.0;
const TITLE_TOKEN: &str = "Segoe UI 9.75";
const DETAIL_SIZE: f32 = 12.0;
const DETAIL_TOKEN: &str = "Segoe UI 9";
const FADE: f32 = 20.0;

/// What a card says. An empty detail leaves one line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CardText {
    pub title: String,
    pub detail: String,
}

struct CardColors {
    fill: Color,
    title: Color,
    detail: Color,
}
fn colors(theme: &Theme, contrast: Option<ContrastColors>) -> CardColors {
    if let Some(c) = contrast {
        return CardColors {
            fill: c.window,
            title: c.window_text,
            detail: c.window_text,
        };
    }
    // Chrome's SysSurface, SysOnSurface and SysOnSurfaceSubtle.
    if theme.kind == ThemeKind::Dark {
        CardColors {
            fill: Color::rgb(0x1f, 0x1f, 0x1f),
            title: Color::rgb(0xe3, 0xe3, 0xe3),
            detail: Color::rgb(0xc7, 0xc7, 0xc7),
        }
    } else {
        CardColors {
            fill: Color::rgb(0xff, 0xff, 0xff),
            title: Color::rgb(0x1f, 0x1f, 0x1f),
            detail: Color::rgb(0x47, 0x47, 0x47),
        }
    }
}

/// The card's size in dips.
pub fn card_size(text: &CardText, measure: &dyn TextMeasurer) -> (f32, f32) {
    let title = measure.measure(&text.title, TITLE_TOKEN).height.0;
    let detail = if text.detail.is_empty() {
        0.0
    } else {
        GAP + measure.measure(&text.detail, DETAIL_TOKEN).height.0
    };
    (CARD_WIDTH, (PADDING * 2.0 + title + detail).ceil())
}

/// Draws the card at the origin. `scale` sets the fade's steps to device pixels.
pub fn draw_card(
    list: &mut DisplayList,
    text: &CardText,
    theme: &Theme,
    contrast: Option<ContrastColors>,
    measure: &dyn TextMeasurer,
    scale: f32,
) {
    let c = colors(theme, contrast);
    let (width, height) = card_size(text, measure);
    list.push(DrawCommand::FillRect {
        rect: rect(0.0, 0.0, width, height),
        color: c.fill,
    });
    if let Some(contrast) = contrast {
        // Black on a black editor needs an edge to be seen.
        list.push(DrawCommand::StrokeRect {
            rect: rect(0.0, 0.0, width, height),
            radius: Dip(0.0),
            width: Dip(1.0),
            color: contrast.window_text,
        });
    }
    let room = width - 2.0 * PADDING;
    let mut top = PADDING;
    let lines = [
        (&text.title, TITLE_TOKEN, TITLE_SIZE, c.title),
        (&text.detail, DETAIL_TOKEN, DETAIL_SIZE, c.detail),
    ];
    for (line, token, size, ink) in lines {
        if line.is_empty() {
            continue;
        }
        let metrics = measure.measure(line, token);
        let run = DrawCommand::TextRun {
            at: Point {
                x: Dip(PADDING),
                y: Dip(top + metrics.baseline.0),
            },
            text: line.clone(),
            font: FONT.into(),
            font_size: Dip(size),
            color: ink,
        };
        if metrics.width.0 <= room {
            list.push(run);
        } else {
            // A line that does not fit fades out, as a tab's title does.
            list.push(DrawCommand::PushClip(rect(
                PADDING,
                top,
                room,
                metrics.height.0,
            )));
            list.push(run);
            let steps = (FADE * scale.max(1.0)).ceil() as usize;
            let step = FADE / steps as f32;
            for k in 0..steps {
                let part = (k as f32 + 0.5) / steps as f32;
                list.push(DrawCommand::FillRect {
                    rect: rect(
                        PADDING + room - FADE + k as f32 * step,
                        top,
                        step,
                        metrics.height.0,
                    ),
                    color: Color {
                        a: (255.0 * part).round() as u8,
                        ..c.fill
                    },
                });
            }
            list.push(DrawCommand::PopClip);
        }
        top += metrics.height.0 + GAP;
    }
}

fn rect(x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect {
        x: Dip(x),
        y: Dip(y),
        width: Dip(w),
        height: Dip(h),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use qe_api::testing::FixedTextMeasurer;

    fn fixed() -> FixedTextMeasurer {
        FixedTextMeasurer {
            char_width: Dip(7.0),
            height: Dip(14.0),
            baseline: Dip(11.0),
        }
    }

    fn text(title: &str, detail: &str) -> CardText {
        CardText {
            title: title.into(),
            detail: detail.into(),
        }
    }

    #[test]
    fn the_card_is_chromes_256_wide_with_12_inside_each_edge() {
        let m = fixed();
        let (w, h) = card_size(&text("Notes.txt", "C:\\Users\\Me"), &m);
        assert_eq!(w, 256.0);
        let title = m.measure("Notes.txt", TITLE_TOKEN).height.0;
        let detail = m.measure("C:\\Users\\Me", DETAIL_TOKEN).height.0;
        assert_eq!(h, (24.0 + title + 4.0 + detail).ceil());
        let mut list = DisplayList::default();
        draw_card(
            &mut list,
            &text("Notes.txt", "C:\\Users\\Me"),
            &Theme::new(ThemeKind::Light),
            None,
            &m,
            1.0,
        );
        let runs: Vec<(f32, String)> = list
            .commands
            .iter()
            .filter_map(|c| match c {
                DrawCommand::TextRun { at, text, .. } => Some((at.x.0, text.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            runs,
            vec![
                (12.0, "Notes.txt".to_string()),
                (12.0, "C:\\Users\\Me".to_string())
            ]
        );
    }

    #[test]
    fn a_card_with_no_detail_has_one_line() {
        let m = fixed();
        let (_, h) = card_size(&text("Untitled", ""), &m);
        assert_eq!(
            h,
            (24.0 + m.measure("Untitled", TITLE_TOKEN).height.0).ceil()
        );
    }

    #[test]
    fn a_long_line_fades_inside_the_card() {
        let m = fixed();
        let long = "x".repeat(200);
        let mut list = DisplayList::default();
        draw_card(
            &mut list,
            &text(&long, ""),
            &Theme::new(ThemeKind::Dark),
            None,
            &m,
            1.0,
        );
        let clip = list.commands.iter().find_map(|c| match c {
            DrawCommand::PushClip(r) => Some(*r),
            _ => None,
        });
        assert_eq!(clip.map(|r| (r.x.0, r.width.0)), Some((12.0, 232.0)));
        let fades = list
            .commands
            .iter()
            .filter(|c| matches!(c, DrawCommand::FillRect { color, .. } if color.a < 255))
            .count();
        assert_eq!(fades, 20);
    }
}

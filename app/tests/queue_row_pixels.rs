//! What the queue rows really draw. The other tests only see where the text is laid out.
//!
//! The window is rendered in software with a font made here, so nothing depends on the fonts or the
//! display of the machine.
use any_player::{MainWindow, TrackRow};
use i_slint_backend_testing::{AccessibleRole, ElementHandle};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter};
use slint::{ComponentHandle, PhysicalSize, PlatformError, Rgb8Pixel, SharedPixelBuffer, VecModel};
use std::{process::Command, rc::Rc};

/// A font whose lines reach `ascent` (of 1000) above the baseline and in which `characters` are
/// filled boxes, `advance` wide with their gap, apart from the space and the flat ellipsis.
fn box_font(name: &str, characters: &[(i32, i32)], ascent: i32, advance: i32) -> Vec<u8> {
    fn words(values: &[i32]) -> Vec<u8> {
        let words = values.iter().map(|v| (v & 0xffff).to_be_bytes());
        words.flat_map(|b| [b[2], b[3]]).collect()
    }
    let length = |values: &[i32]| i32::try_from(values.len() * 2).unwrap();
    // Family (1), style (2) and full name (4), all with the same text.
    let mut names = vec![0, 3, 6 + 3 * 12];
    for id in [1, 2, 4] {
        names.extend([1, 0, 0, id, i32::try_from(name.len()).unwrap(), 0]);
    }
    let mut names = words(&names);
    names.extend(name.as_bytes());
    // Glyphs: 0 missing, 1 box, 2 blank, 3 ellipsis. The character map has one segment for each range, whose
    // glyphs are listed at the end, and a closing segment.
    let (mut ends, mut starts, mut offsets) = (vec![], vec![], vec![]);
    let mut glyphs = vec![];
    for (index, (first, last)) in characters.iter().enumerate() {
        starts.push(*first);
        ends.push(*last);
        // From this entry to the first glyph of the range, in bytes.
        let entries = i32::try_from(characters.len() + 1 - index).unwrap();
        offsets.push(entries * 2 + length(&glyphs));
        glyphs.extend((*first..=*last).map(|c| match c {
            0x20 => 2,
            0x2026 => 3,
            _ => 1,
        }));
    }
    let mut segments = ends;
    segments.extend([0xffff, 0]);
    segments.extend(starts);
    segments.push(0xffff);
    segments.extend(characters.iter().map(|_| 0));
    segments.push(1);
    segments.extend(offsets);
    segments.push(0);
    segments.extend(glyphs);
    let count = i32::try_from(characters.len() + 1).unwrap();
    let mut map = vec![0, 1, 3, 1, 0, 12];
    map.extend([4, 14 + length(&segments), 0, count * 2, 0, 0, 0]);
    map.extend(segments);
    // A box from (50, 0) to near the next letter and `height`, in an em of 1000.
    let filled = |height: i32| {
        let width = advance - 100;
        let mut glyph = words(&[1, 50, 0, 50 + width, height, 3, 0]);
        glyph.extend([1, 1, 1, 1]);
        glyph.extend(words(&[50, width, 0, -width, 0, 0, height, 0]));
        glyph
    };
    let mut glyph = filled(600);
    let glyph_words = i32::try_from(glyph.len() / 2).unwrap();
    glyph.extend(filled(150));
    let mut head = words(&[1, 0, 1, 0, 0, 0, 0x5f0f, 0x3cf5, 0, 1000]);
    head.extend([0; 16]);
    head.extend(words(&[0, 0, 500, 1000, 0, 8, 2, 0, 0]));
    let tables: [(&[u8; 4], Vec<u8>); 9] = [
        (b"cmap", words(&map)),
        (b"glyf", glyph),
        (b"head", head),
        (
            b"hhea",
            words(&[
                1, 0, ascent, -200, 0, advance, 0, 0, advance, 1, 0, 0, 0, 0, 0, 0, 0, 4,
            ]),
        ),
        (
            b"hmtx",
            words(&[advance, 0, advance, 50, advance, 0, advance, 50]),
        ),
        (
            b"loca",
            words(&[0, 0, glyph_words, glyph_words, 2 * glyph_words]),
        ),
        (
            b"maxp",
            words(&[1, 0, 4, 4, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0]),
        ),
        (b"name", names),
        (
            b"post",
            words(&[3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
        ),
    ];
    let mut font = words(&[1, 0, 9, 128, 3, 16]);
    let mut body = Vec::new();
    for (tag, data) in &tables {
        font.extend(*tag);
        font.extend([0; 4]);
        let offset = 12 + tables.len() * 16 + body.len();
        font.extend(u32::try_from(offset).unwrap().to_be_bytes());
        font.extend(u32::try_from(data.len()).unwrap().to_be_bytes());
        body.extend(data);
        body.resize(body.len().next_multiple_of(4), 0);
    }
    font.extend(body);
    font
}

struct Software(Rc<MinimalSoftwareWindow>);
impl Platform for Software {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

/// Pixels for each logical one, so that letters are apart and their edges do not matter.
const SCALE: f32 = 4.0;
const WIDTH: usize = 1100 * 4;
const HEIGHT: usize = 1200 * 4;

#[derive(Debug, PartialEq, Clone, Copy)]
enum Mark {
    Letter,
    Ellipsis,
}
/// What is drawn on each line of a row.
#[derive(Debug)]
struct Row {
    lines: Vec<Vec<Mark>>,
    height: f32,
}
/// The spans of `true` in `marks`.
fn spans(marks: &[bool]) -> Vec<std::ops::Range<usize>> {
    let mut spans = vec![];
    let mut start = None;
    for (i, mark) in marks.iter().chain([&false]).enumerate() {
        match (start, mark) {
            (None, true) => start = Some(i),
            (Some(from), false) => {
                spans.push(from..i);
                start = None;
            }
            _ => {}
        }
    }
    spans
}
/// Reads the texts of the row that shows `title`. Fails when a letter is cut off or reaches out of
/// the row or into the next column.
fn drawn_row(ui: &MainWindow, all: &[Rgb8Pixel], title: &str) -> Row {
    let text = ElementHandle::find_by_accessible_label(ui, title)
        .find(|e| e.accessible_role() == Some(AccessibleRole::Text))
        .unwrap();
    let row = ElementHandle::find_by_accessible_label(ui, &format!("Jump to {title}"))
        .next()
        .unwrap();
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let pixel = |v: f32| (v * SCALE).round() as usize;
    let left = pixel(text.absolute_position().x);
    // The next column starts 8 pixels further on.
    let right = left + pixel(text.size().width + 8.0);
    let top = pixel(row.absolute_position().y);
    let bottom = top + pixel(row.size().height);
    let ink = |x: usize, y: usize| all[y * WIDTH + x] != all[y * WIDTH + left - 8];
    let inked: Vec<bool> = (top..bottom)
        .map(|y| (left..right).any(|x| ink(x, y)))
        .collect();
    assert!(
        !inked[0] && !inked[inked.len() - 1],
        "{title} leaves its row"
    );
    let lines = spans(&inked).into_iter().map(|line| {
        let rows = top + line.start..top + line.end;
        let height = rows.len();
        let columns: Vec<bool> = (left..right)
            .map(|x| rows.clone().any(|y| ink(x, y)))
            .collect();
        assert!(!columns[columns.len() - 1], "{title} reaches the duration");
        let letters = spans(&columns);
        let widest = letters.iter().map(ExactSizeIterator::len).max().unwrap();
        let marks = letters.into_iter().map(|letter| {
            // The ends of the boxes are blended, so they are not exactly equal.
            assert!(letter.len() + 3 > widest, "{title}: a letter is cut");
            let middle = left + letter.start + letter.len() / 2;
            let tall = rows.clone().filter(|y| ink(middle, *y)).count();
            if tall + 3 > height {
                Mark::Letter
            } else {
                assert!(tall * 2 < height, "{title}: a letter is cut");
                Mark::Ellipsis
            }
        });
        marks.collect()
    });
    Row {
        lines: lines.collect(),
        height: row.size().height,
    }
}

/// How the fonts differ: the ascent of the letters and of the arrow, which comes from a font of its
/// own as it does on common systems, and how wide the letters are.
const FONTS: [(&str, i32, i32, i32); 4] = [
    ("usual", 1000, 1300, 500),
    ("tall arrow", 1000, 2200, 500),
    ("tall", 2200, 2200, 500),
    ("wide", 1000, 1300, 1000),
];

#[test]
fn block_titles_are_drawn_on_two_whole_lines_with_an_ellipsis() {
    let Ok(font) = std::env::var("ANY_PLAYER_BOX_FONTS") else {
        // Slint reads its fonts once from the environment, so run this test again with ours.
        for (font, ascent, arrow_ascent, advance) in FONTS {
            let directory = tempfile::tempdir().unwrap();
            let write = |name: &str, characters: &[(i32, i32)], ascent| {
                let path = directory.path().join(name).with_extension("ttf");
                std::fs::write(&path, box_font(name, characters, ascent, advance)).unwrap();
                path
            };
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST])
                .env(
                    "SLINT_DEFAULT_FONT",
                    write("Boxes", &[(0x20, 0x7e), (0x2026, 0x2026)], ascent),
                )
                .env(
                    "SLINT_FONT_PATH",
                    write("Arrow", &[(0x2192, 0x2192)], arrow_ascent),
                )
                .env("ANY_PLAYER_BOX_FONTS", font)
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{font}: {text}");
            assert!(text.contains("1 passed"), "{font}: {text}");
        }
        return;
    };
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Software(window.clone()))).unwrap();
    let ui = MainWindow::new().unwrap();
    window.dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged {
        scale_factor: SCALE,
    });
    window.set_size(PhysicalSize::new(
        u32::try_from(WIDTH).unwrap(),
        u32::try_from(HEIGHT).unwrap(),
    ));
    let long = "Northern Lights over the Bay";
    // The two lines, or a single song.
    let titles = [
        ("Night", "→ Day"),
        ("Night", "→ Day → Midnight Drive → Light"),
        (long, "→ Day"),
        (long, "→ Midnight Drive → First Light"),
        ("then:", long),
        (long, ""),
    ];
    let title = |(first, rest): (&str, &str)| match rest {
        "" => first.to_owned(),
        rest => format!("{first} {rest}"),
    };
    let rows: Vec<_> = titles
        .into_iter()
        .enumerate()
        .map(|(index, (first, rest))| TrackRow {
            key: index.to_string().into(),
            title: title((first, rest)).into(),
            title_start: first.into(),
            title_rest: rest.into(),
            artist: "Me".into(),
            duration: "3:00".into(),
            block: !rest.is_empty(),
            ..TrackRow::default()
        })
        .collect();
    ui.set_queue(Rc::new(VecModel::from(rows)).into());
    ui.show().unwrap();
    slint::platform::update_timers_and_animations();
    let mut pixels = SharedPixelBuffer::<Rgb8Pixel>::new(
        u32::try_from(WIDTH).unwrap(),
        u32::try_from(HEIGHT).unwrap(),
    );
    window.request_redraw();
    window.draw_if_needed(|renderer| {
        renderer.render(pixels.make_mut_slice(), WIDTH);
    });
    let drawn = titles.map(|texts| drawn_row(&ui, pixels.as_slice(), &title(texts)));
    for ((first, rest), row) in titles.into_iter().zip(&drawn) {
        let texts: &[&str] = if rest.is_empty() {
            &[first, "Me"]
        } else {
            &[first, rest, "Me"]
        };
        assert_eq!(row.lines.len(), texts.len(), "{font}: {first} {rest}");
        for (text, line) in texts.iter().zip(&row.lines) {
            let letters = text.chars().filter(|c| *c != ' ').count();
            if line.contains(&Mark::Ellipsis) {
                // Only at the end, and only when something is missing.
                assert!(line.len() <= letters, "{font}: {text}: {line:?}");
                let dots = line.iter().position(|m| *m == Mark::Ellipsis);
                assert_eq!(dots, Some(line.len() - 1), "{font}: {text}: {line:?}");
                assert!(text.len() > 5, "{font}: {text} fits");
            } else {
                assert_eq!(line.len(), letters, "{font}: {text} is shortened silently");
            }
        }
    }
    // Every row has the height that the tallest pair needs, and usual fonts need no more than before.
    let height = ui.get_queue_row_height();
    assert!(drawn.iter().all(|row| (row.height - height).abs() < 0.01));
    assert_eq!(height > 64.0, font == "tall", "{font}: {height}");
}
const TEST: &str = "block_titles_are_drawn_on_two_whole_lines_with_an_ellipsis";

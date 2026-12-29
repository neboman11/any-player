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
/// filled boxes, apart from the space.
fn box_font(name: &str, characters: &[(i32, i32)], ascent: i32) -> Vec<u8> {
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
    // Glyphs: 0 missing, 1 box, 2 blank. The character map has one segment for each range, whose
    // glyphs are listed at the end, and a closing segment.
    let (mut ends, mut starts, mut offsets) = (vec![], vec![], vec![]);
    let mut glyphs = vec![];
    for (index, (first, last)) in characters.iter().enumerate() {
        starts.push(*first);
        ends.push(*last);
        // From this entry to the first glyph of the range, in bytes.
        let entries = i32::try_from(characters.len() + 1 - index).unwrap();
        offsets.push(entries * 2 + length(&glyphs));
        glyphs.extend((*first..=*last).map(|c| if c == 0x20 { 2 } else { 1 }));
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
    // A square from (50, 0) to (450, 600) in an em of 1000.
    let mut glyph = words(&[1, 50, 0, 450, 600, 3, 0]);
    glyph.extend([1, 1, 1, 1]);
    glyph.extend(words(&[50, 400, 0, -400, 0, 0, 600, 0]));
    let glyph_words = i32::try_from(glyph.len() / 2).unwrap();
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
                1, 0, ascent, -200, 0, 500, 0, 0, 500, 1, 0, 0, 0, 0, 0, 0, 0, 3,
            ]),
        ),
        (b"hmtx", words(&[500, 0, 500, 50, 500, 0])),
        (b"loca", words(&[0, 0, glyph_words, glyph_words])),
        (
            b"maxp",
            words(&[1, 0, 3, 4, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0]),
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

/// How many lines of text are drawn in the row that shows `title`.
fn drawn_lines(ui: &MainWindow, window: &MinimalSoftwareWindow, title: &str) -> usize {
    const WIDTH: u32 = 1100;
    let mut pixels = SharedPixelBuffer::<Rgb8Pixel>::new(WIDTH, 720);
    window.request_redraw();
    window.draw_if_needed(|renderer| {
        renderer.render(pixels.make_mut_slice(), WIDTH as usize);
    });
    let text = ElementHandle::find_by_accessible_label(ui, title)
        .find(|e| e.accessible_role() == Some(AccessibleRole::Text))
        .unwrap();
    let row = ElementHandle::find_by_accessible_label(ui, &format!("Jump to {title}"))
        .next()
        .unwrap();
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let pixel = |v: f32| v.round() as usize;
    let left = pixel(text.absolute_position().x);
    let right = left + pixel(text.size().width);
    let top = pixel(row.absolute_position().y);
    let lines = pixels.as_slice().chunks(WIDTH as usize);
    let inked: Vec<_> = lines
        .skip(top)
        .take(64)
        .map(|line| line[left..right].iter().any(|p| *p != line[left - 4]))
        .collect();
    let starts = inked.windows(2).filter(|pair| !pair[0] && pair[1]);
    starts.count()
}

#[test]
fn both_lines_of_a_block_title_are_drawn() {
    if std::env::var_os("ANY_PLAYER_BOX_FONTS").is_none() {
        // Slint reads its fonts once from the environment, so run this test again with ours. The
        // arrow comes from another font with taller lines, as it does with common system fonts.
        let directory = tempfile::tempdir().unwrap();
        let write = |name: &str, characters: &[(i32, i32)], ascent| {
            let path = directory.path().join(name).with_extension("ttf");
            std::fs::write(&path, box_font(name, characters, ascent)).unwrap();
            path
        };
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "both_lines_of_a_block_title_are_drawn"])
            .env(
                "SLINT_DEFAULT_FONT",
                write("Boxes", &[(0x20, 0x7e), (0x2026, 0x2026)], 1000),
            )
            .env("SLINT_FONT_PATH", write("Arrow", &[(0x2192, 0x2192)], 1300))
            .env("ANY_PLAYER_BOX_FONTS", "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{text}");
        assert!(text.contains("1 passed"), "{text}");
        return;
    }
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Software(window.clone()))).unwrap();
    let ui = MainWindow::new().unwrap();
    window.set_size(PhysicalSize::new(1100, 720));
    let titles = [
        ("Northern Lights → Midnight", true),
        ("Northern Lights → Midnight Drive → First Light", true),
        ("Night → Day", true),
        ("Northern Lights and Midnight Drive", false),
    ];
    let rows: Vec<_> = titles
        .iter()
        .enumerate()
        .map(|(index, (title, block))| TrackRow {
            key: index.to_string().into(),
            title: (*title).into(),
            artist: "Artist".into(),
            duration: "3:00".into(),
            block: *block,
            ..TrackRow::default()
        })
        .collect();
    ui.set_queue(Rc::new(VecModel::from(rows)).into());
    ui.show().unwrap();
    // The title and the artist. A single song keeps its one line.
    let lines = titles.map(|(title, _)| drawn_lines(&ui, &window, title));
    assert_eq!(lines, [3, 3, 2, 2]);
}

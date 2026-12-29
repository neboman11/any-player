//! Pointer, accessibility and layout behavior of the queue rows in the real window.
use any_player::{MainWindow, TrackRow};
use i_slint_backend_testing::{AccessibleRole, ElementHandle};
use slint::{ComponentHandle, VecModel, platform::PointerEventButton};
use std::{cell::RefCell, rc::Rc};

fn row(key: &str, title: &str, block: bool) -> TrackRow {
    // The songs after the first one are on a line of their own.
    let split = title.find('→').or(title.find(": ").map(|i| i + 2));
    let split = split.or(block.then_some(title.len() / 2));
    let (start, rest) = title.split_at(split.unwrap_or(title.len()));
    TrackRow {
        key: key.into(),
        title: title.into(),
        artist: format!("Artist of {key}").into(),
        duration: "3:00".into(),
        block,
        title_start: start.into(),
        title_rest: rest.into(),
        ..TrackRow::default()
    }
}

type Actions = Rc<RefCell<Vec<(String, String)>>>;

fn window(rows: Vec<TrackRow>) -> (MainWindow, Actions) {
    i_slint_backend_testing::init_no_event_loop();
    let ui = MainWindow::new().unwrap();
    ui.window().set_size(slint::LogicalSize::new(1100.0, 720.0));
    ui.set_queue(Rc::new(VecModel::from(rows)).into());
    let actions = Actions::default();
    let sent = actions.clone();
    ui.on_action(move |action, key, _| {
        // Switching the list is not a playback command.
        if action != "queue" {
            sent.borrow_mut().push((action.into(), key.into()));
        }
    });
    ui.show().unwrap();
    (ui, actions)
}

fn button(ui: &MainWindow, label: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(ui, label)
        .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
        .unwrap_or_else(|| panic!("no button {label}"))
}

#[test]
fn disabled_play_next_does_not_start_its_block() {
    let (ui, actions) = window(vec![
        row("then", "then: B", true),
        row("2", "C → D", true),
        row("4", "E", false),
    ]);
    let click = |label: &str| {
        button(&ui, label).mock_single_click(PointerEventButton::Left);
        // Keeps the next click from counting as a double click.
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_secs(1));
        actions.take()
    };
    let sent = |action: &str, key: &str| vec![(action.to_string(), key.to_string())];
    for list in ["Up Next", "History"] {
        click(list);
        assert_eq!(click("Play next C → D"), [], "{list}");
        assert_eq!(click("Play next then: B"), [], "{list}");
        assert_eq!(click("then: B"), [], "{list}");
        assert_eq!(click("Play next E"), sent("queue-next", "4"), "{list}");
        assert_eq!(click("Jump to C → D"), sent("jump", "2"), "{list}");
        assert_eq!(click("Jump to E"), sent("jump", "4"), "{list}");
    }
}

#[test]
fn rows_that_cannot_be_tapped_are_not_announced_as_enabled() {
    let (ui, _) = window(vec![
        row("then", "then: B", true),
        row("dj", "AnyPlayer DJ", false),
        row("2", "C → D", true),
        row("4", "E", false),
    ]);
    for (label, enabled) in [
        ("then: B", false),
        ("Jump to AnyPlayer DJ", false),
        ("Jump to C → D", true),
        ("Jump to E", true),
    ] {
        let state = button(&ui, label).accessible_enabled();
        assert_eq!(state, Some(enabled), "{label}");
    }
}

#[test]
fn long_block_titles_use_two_lines_inside_the_row() {
    let words = "A long song title that goes on → another long song title that goes on and on";
    let no_spaces = "Averylongsongtitlewithoutanyspaces".repeat(4);
    let (ui, _) = window(vec![
        row("1", words, true),
        row("2", &no_spaces, true),
        row("3", &format!("{words} again"), false),
    ]);
    let text = |label: &str| {
        let text = ElementHandle::find_by_accessible_label(&ui, label)
            .find(|e| e.accessible_role() == Some(AccessibleRole::Text))
            .unwrap();
        let top = text.absolute_position().y;
        (top, top + text.size().height)
    };
    let single = {
        let (top, bottom) = text(&format!("{words} again"));
        bottom - top
    };
    for (key, title) in [("1", words), ("2", no_spaces.as_str())] {
        let area = button(&ui, &format!("Jump to {title}"));
        let row_top = area.absolute_position().y;
        assert!((area.size().height - 64.0).abs() < 0.01);
        let (title_top, title_bottom) = text(title);
        let (artist_top, artist_bottom) = text(&format!("Artist of {key}"));
        // Heights are rounded, so this is not exactly 2.
        let lines = (title_bottom - title_top) / single;
        assert!((1.5..2.5).contains(&lines), "{key} has {lines} lines");
        assert!(row_top <= title_top && title_bottom <= artist_top + 0.01);
        assert!(artist_bottom <= row_top + 64.0);
    }
}

#[test]
fn chosen_output_stays_selected_when_the_device_list_arrives_late() {
    let (ui, actions) = window(vec![]);
    ui.set_page(3);
    ui.set_output_device("Headphones".into());
    let selected = || {
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(100));
        let mut list = ElementHandle::find_by_accessible_label(&ui, "Output device");
        list.next().map(|e| e.accessible_value().unwrap())
    };
    selected();
    let devices = ["Speakers", "Headphones"].map(slint::SharedString::from);
    ui.set_outputs(Rc::new(VecModel::from(devices.to_vec())).into());
    assert_eq!(selected().unwrap(), "Headphones");
    assert_eq!(actions.take(), []);
}

#[test]
fn artwork_is_requested_for_the_rows_that_are_visible_whatever_their_height() {
    use slint::platform::WindowEvent;
    let titles: Vec<_> = (0..200).map(|i| format!("Song {i:03}")).collect();
    let rows = titles.iter().map(|title| row("1", title, false)).collect();
    let (ui, _) = window(rows);
    for height in [64.0, 100.0] {
        ui.set_queue_row_height(height);
        // To the top, then down.
        for scrolled in [-100_000.0, 1000.0, 4000.0] {
            let position = slint::LogicalPosition::new(950.0, 300.0);
            ui.window().dispatch_event(WindowEvent::PointerScrolled {
                position,
                delta_x: 0.0,
                delta_y: -scrolled,
            });
            i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_secs(1));
            let visible: Vec<_> = titles
                .iter()
                .enumerate()
                .filter(|(_, title)| {
                    ElementHandle::find_by_accessible_label(&ui, &format!("Jump to {title}"))
                        .any(|e| (100.0..600.0).contains(&e.absolute_position().y))
                })
                .map(|(index, _)| i32::try_from(index).unwrap())
                .collect();
            let (first, last) = (ui.get_queue_first(), ui.get_queue_last());
            let case = format!("{height} px, {scrolled}: {visible:?}, asked {first}..{last}");
            assert!(visible.len() > 3, "{case}");
            assert!(first <= visible[0], "{case}");
            assert!(last > visible[visible.len() - 1], "{case}");
            assert!(
                first + 4 >= visible[0] && last <= visible[visible.len() - 1] + 5,
                "{case}"
            );
            assert_eq!(scrolled > 0.0, first > 0, "{case}");
        }
    }
}

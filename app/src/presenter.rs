use crate::{
    CardRow, ColumnRow, MainWindow, TrackRow,
    vm::{
        DjCommand, DjSnapshot, LibraryCommand, PlaybackCommand, PlaylistCard, ProviderForm,
        ProvidersCommand, ProvidersSnapshot, Result, SearchRequest, Services, SettingsCommand,
        SyncChoice, SyncCommand, SyncSnapshot, TrackTable, TransferKind, TransferRequest,
    },
};
use ap_model::{QueueState, RepeatMode, SourceType, Track};
use ap_playback::ItemKey;
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};

fn milliseconds(value: i64) -> Duration {
    Duration::from_millis(u64::try_from(value).unwrap_or_default())
}
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Slider values are rounded and clamped to the u8 range"
)]
fn volume_value(value: f32) -> u8 {
    value.round().clamp(0.0, 100.0) as u8
}

#[derive(Clone, Default)]
struct Context {
    selected: String,
    catalog_tab: i32,
    source_filter: i32,
    table: TrackTable,
    pending: Option<Track>,
    generation: u64,
    library_render: u64,
    playback_render: u64,
    search_task: Option<tokio::task::AbortHandle>,
}
/// What the position slider is about: the item and its length.
#[derive(Default)]
struct PositionSlider {
    /// What it shows, which can have ended since.
    shown: (Option<ItemKey>, i64),
    /// What it showed when the user took hold of it. It stands still for the user until released.
    held: Option<(Option<ItemKey>, i64)>,
}
#[derive(Clone)]
struct Bridge {
    ports: Arc<Services>,
    context: Arc<Mutex<Context>>,
    ui: slint::Weak<MainWindow>,
}
fn source(index: i32) -> SourceType {
    match index {
        1 => SourceType::Spotify,
        2 => SourceType::Jellyfin,
        3 => SourceType::Plex,
        4 => SourceType::Custom,
        _ => SourceType::All,
    }
}
/// Shows the open question. One that is on the screen stays until it was answered, even when another
/// one has replaced it, so that nobody answers a question that they have not seen.
fn show_question(ui: &MainWindow, state: &SyncSnapshot) {
    let open = ui.get_sync_conflict() || ui.get_sync_overwrite();
    let shown = ui.get_sync_question();
    let question: slint::SharedString = state.question.to_string().into();
    let replaced = open && (state.conflict || state.overwrite) && shown != question;
    if replaced && ui.get_sync_answered() != shown {
        return;
    }
    if replaced || !open {
        ui.set_sync_question_changed(replaced);
        ui.set_sync_question_new(replaced);
    }
    ui.set_sync_question(question);
    ui.set_sync_conflict(state.conflict);
    ui.set_sync_overwrite(state.overwrite);
}

fn duration(ms: i64) -> String {
    let seconds = ms.max(0) / 1000;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}
/// User-facing provider name ("Spotify"), not the Kotlin constant name used on the wire.
pub(crate) fn source_label(source: SourceType) -> &'static str {
    match source {
        SourceType::Spotify => "Spotify",
        SourceType::Jellyfin => "Jellyfin",
        SourceType::Plex => "Plex",
        SourceType::Custom => "Custom",
        SourceType::All => "All",
    }
}

/// Legacy quality label: `"<n> kbps"` and/or `"<khz> kHz"` joined by `" • "`; `None` when the
/// provider exposes neither (Spotify never does). Zero values count as unknown.
pub(crate) fn quality_label(track: &Track) -> Option<String> {
    let bitrate = track
        .bitrate_kbps
        .filter(|b| *b > 0)
        .map(|b| format!("{b} kbps"));
    let rate = track.sample_rate_hz.filter(|r| *r > 0).map(|hz| {
        if hz % 1000 == 0 {
            format!("{} kHz", hz / 1000)
        } else {
            format!("{:.1} kHz", f64::from(hz) / 1000.0)
        }
    });
    match (bitrate, rate) {
        (None, None) => None,
        (Some(b), None) => Some(b),
        (None, Some(r)) => Some(r),
        (Some(b), Some(r)) => Some(format!("{b} • {r}")),
    }
}

fn row(track: &Track, key: String, index: usize) -> TrackRow {
    TrackRow {
        key: key.into(),
        title: track.title.clone().into(),
        artist: track.artist.clone().into(),
        album: track.album.clone().unwrap_or_else(|| "—".into()).into(),
        duration: track
            .duration_ms
            .map_or_else(|| "--:--".into(), duration)
            .into(),
        source: source_label(track.source).into(),
        quality: quality_label(track).unwrap_or_default().into(),
        image_url: track.image_url.clone().unwrap_or_default().into(),
        index: i32::try_from(index).unwrap_or(i32::MAX),
        block: false,
        ..TrackRow::default()
    }
}
/// The row for the linked songs at play-order `positions`, which must not be empty.
fn block_row(
    queue: &QueueState,
    positions: std::ops::Range<usize>,
    key: String,
    index: usize,
) -> TrackRow {
    let first = &queue.entry_at(positions.start).track;
    let mut titles = Vec::with_capacity(positions.len());
    let mut artists = Vec::new();
    let mut total = None;
    let mut same_source = true;
    for track in positions.map(|pos| &queue.entry_at(pos).track) {
        titles.push(track.title.as_str());
        if !artists.contains(&track.artist.as_str()) {
            artists.push(track.artist.as_str());
        }
        if let Some(ms) = track.duration_ms {
            total = Some(total.unwrap_or(0) + ms.max(0));
        }
        same_source &= track.source == first.source;
    }
    let mut result = row(first, key, index);
    result.title = titles.join(" → ").into();
    result.title_start = titles[0].into();
    if titles.len() > 1 {
        result.title_rest = format!("→ {}", titles[1..].join(" → ")).into();
    }
    result.artist = artists.join(", ").into();
    result.duration = total.map_or_else(|| "--:--".into(), duration).into();
    result.quality = "".into();
    result.block = true;
    if !same_source {
        result.source = "".into();
    }
    result
}
/// Adds one row for each block in play-order `positions`, which must not cut a block.
fn push_block_rows(
    rows: &mut Vec<TrackRow>,
    queue: &QueueState,
    positions: std::ops::Range<usize>,
) {
    let mut start = positions.start;
    while start < positions.end {
        let end = queue.block_end(start) + 1;
        let first = queue.entry_at(start);
        let (key, index) = (first.uid.to_string(), rows.len());
        rows.push(if end - start == 1 {
            row(&first.track, key, index)
        } else {
            block_row(queue, start..end, key, index)
        });
        start = end;
    }
}
/// Upcoming rows, history rows, and whether the first upcoming row is the rest of the current
/// block. That row has the key `then`; every other key is the uid of the row's first song.
fn queue_rows(queue: &QueueState) -> (Vec<TrackRow>, Vec<TrackRow>, bool) {
    let (mut next, mut history) = (Vec::new(), Vec::new());
    let Some(cursor) = queue.cursor_pos() else {
        push_block_rows(&mut next, queue, 0..queue.order.len());
        return (next, history, false);
    };
    push_block_rows(&mut history, queue, 0..queue.block_start(cursor));
    let after_block = queue.block_end(cursor) + 1;
    let rest = cursor + 1..after_block;
    let has_rest = !rest.is_empty();
    if has_rest {
        let mut then = block_row(queue, rest, "then".into(), 0);
        then.title = format!("then: {}", then.title).into();
        if then.title_rest.is_empty() {
            then.title_rest = std::mem::replace(&mut then.title_start, "then:".into());
        } else {
            then.title_start = format!("then: {}", then.title_start).into();
        }
        next.push(then);
    }
    push_block_rows(&mut next, queue, after_block..queue.order.len());
    (next, history, has_rest)
}
/// Adds the DJ row. The DJ counts blocks after the current one, so the rest of the current block
/// moves the row down by one.
fn insert_dj_row(rows: &mut Vec<TrackRow>, dj: DjSnapshot, has_rest: bool) {
    let index = (dj.songs_away + usize::from(has_rest)).min(rows.len());
    rows.insert(
        index,
        TrackRow {
            key: "dj".into(),
            title: "AnyPlayer DJ".into(),
            artist: dj.status.into(),
            ..TrackRow::default()
        },
    );
}
fn card(p: &PlaylistCard) -> CardRow {
    CardRow {
        id: p.id.clone().into(),
        name: p.name.clone().into(),
        detail: format!("{} · {} tracks · {:?}", p.owner, p.count, p.source).into(),
    }
}
fn swap<T: Clone + 'static>(model: ModelRc<T>, rows: Vec<T>) -> ModelRc<T> {
    if let Some(existing) = model.as_any().downcast_ref::<VecModel<T>>() {
        existing.set_vec(rows);
        model
    } else {
        Rc::new(VecModel::from(rows)).into()
    }
}
impl Bridge {
    fn toast(&self, text: String) {
        let _ = self
            .ui
            .upgrade_in_event_loop(move |ui| ui.set_toast(text.into()));
    }
    fn launch<F>(&self, future: F)
    where
        F: Future<Output = Result> + Send + 'static,
    {
        let bridge = self.clone();
        tokio::spawn(async move {
            if let Err(error) = future.await {
                bridge.toast(error.to_string());
            }
        });
    }
    fn refresh_library(&self) {
        let bridge = self.clone();
        let (generation, context) = {
            let mut context = self.context.lock().expect("UI context");
            context.library_render += 1;
            (context.library_render, context.clone())
        };
        let sort = context.table.sort.clone();
        tokio::spawn(async move {
            let receiver = bridge.ports.library.subscribe();
            let prepared = tokio::task::spawn_blocking(move || {
                let state = receiver.borrow().clone();
                let selected = state
                    .catalog
                    .iter()
                    .find(|p| p.id == context.selected)
                    .cloned();
                let selected_id = context.selected.clone();
                let all_rows = state.materialize(&selected_id);
                let rows = context.table.rows(&all_rows);
                let mut seen = std::collections::HashSet::new();
                let duplicates = all_rows
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| {
                        !seen.insert(ap_model::dedupe::key(&r.track.title, &r.track.artist))
                    })
                    .map(|(i, r)| row(&r.track, r.key.clone(), i))
                    .collect::<Vec<_>>();
                let rows = rows
                    .iter()
                    .enumerate()
                    .map(|(i, r)| row(&r.track, r.key.clone(), i))
                    .collect::<Vec<_>>();
                let tab_source = match context.catalog_tab {
                    1 => SourceType::Custom,
                    2 => SourceType::Spotify,
                    3 => SourceType::Jellyfin,
                    4 => SourceType::Plex,
                    _ => SourceType::All,
                };
                let cards = state
                    .catalog
                    .iter()
                    .filter(|p| tab_source == SourceType::All || p.source == tab_source)
                    .map(card)
                    .collect::<Vec<_>>();
                let standard = state
                    .catalog
                    .iter()
                    .filter(|p| p.source == SourceType::Custom && !p.union)
                    .map(card)
                    .collect::<Vec<_>>();
                let candidates = state
                    .union_candidates(&selected_id)
                    .into_iter()
                    .filter(|p| {
                        context.source_filter == 0 || p.source == source(context.source_filter)
                    })
                    .map(card)
                    .collect::<Vec<_>>();
                let sources = state
                    .sources
                    .get(&selected_id)
                    .into_iter()
                    .flatten()
                    .filter_map(|id| state.catalog.iter().find(|p| &p.id == id))
                    .map(card)
                    .collect::<Vec<_>>();
                (
                    selected,
                    rows,
                    duplicates,
                    cards,
                    standard,
                    candidates,
                    sources,
                    context.table.can_reorder(),
                )
            })
            .await;
            if let Ok((selected, rows, duplicates, cards, standard, candidates, sources, reorder)) =
                prepared
            {
                let context = bridge.context.clone();
                let _ = bridge.ui.upgrade_in_event_loop(move |ui| {
                    if context.lock().expect("UI context").library_render != generation {
                        return;
                    }
                    if let Some(p) = selected {
                        ui.set_selected_id(p.id.into());
                        ui.set_selected_name(p.name.into());
                        ui.set_selected_description(p.description.into());
                        ui.set_selected_custom(p.source == SourceType::Custom);
                        ui.set_selected_union(p.union);
                        ui.set_distinct(p.distinct);
                    }
                    ui.set_tracks(swap(ui.get_tracks(), rows));
                    ui.set_duplicates(swap(ui.get_duplicates(), duplicates));
                    ui.set_cards(swap(ui.get_cards(), cards));
                    ui.set_standard_playlists(swap(ui.get_standard_playlists(), standard));
                    ui.set_candidates(swap(ui.get_candidates(), candidates));
                    ui.set_union_sources(swap(ui.get_union_sources(), sources));
                    ui.set_reorder_enabled(reorder);
                    ui.set_sort_column(sort.column.into());
                    ui.set_sort_descending(sort.descending);
                });
            }
        });
    }
    fn refresh_playback(&self) {
        let bridge = self.clone();
        let generation = {
            let mut context = self.context.lock().expect("UI context");
            context.playback_render += 1;
            context.playback_render
        };
        let state = self.ports.playback.subscribe().borrow().clone();
        let dj = self.ports.dj.subscribe().borrow().clone();
        tokio::spawn(async move {
            let (next, history, has_rest) = queue_rows(&state.queue);
            let context = bridge.context.clone();
            let _ = bridge.ui.upgrade_in_event_loop(move |ui| {
                if context.lock().expect("UI context").playback_render != generation {
                    return;
                }
                let current = state.queue.current();
                let url = current
                    .and_then(|e| e.track.image_url.as_deref())
                    .unwrap_or_default();
                if ui.get_artwork_url().as_str() != url {
                    ui.set_artwork(slint::Image::default());
                    ui.set_thumbnail(slint::Image::default());
                    ui.set_thumbnail_present(false);
                    ui.set_artwork_present(false);
                    ui.set_artwork_url(url.into());
                    if !url.is_empty() {
                        ui.invoke_thumbnail_requested(url.into());
                        ui.invoke_artwork_requested(url.into());
                    }
                }
                ui.set_now_title(
                    current
                        .map_or("No track playing", |e| e.track.title.as_str())
                        .into(),
                );
                ui.set_now_artist(
                    current
                        .map_or("Select a track to play", |e| e.track.artist.as_str())
                        .into(),
                );
                ui.set_now_album(
                    current
                        .and_then(|e| e.track.album.as_deref())
                        .unwrap_or_default()
                        .into(),
                );
                ui.set_now_source(
                    current
                        .map_or_else(String::new, |e| source_label(e.track.source).to_owned())
                        .into(),
                );
                ui.set_quality(
                    current
                        .and_then(|e| quality_label(&e.track))
                        .unwrap_or_else(|| "Unknown".into())
                        .into(),
                );
                ui.set_playing(state.playing);
                ui.set_shuffle(state.queue.shuffle);
                ui.set_repeat_label(
                    match state.queue.repeat {
                        RepeatMode::Off => "Repeat off",
                        RepeatMode::All => "Repeat all",
                        RepeatMode::One => "Repeat one",
                    }
                    .into(),
                );
                ui.set_volume(f32::from(state.volume));
                ui.set_device(state.device.into());
                ui.set_buffering(state.buffering);
                ui.set_playback_error(state.error.into());
                ui.set_disabled_reason(state.disabled_reason.into());
                let mut rows = if ui.get_history() { history } else { next };
                if !ui.get_history() && dj.enabled && dj.show_queue {
                    insert_dj_row(&mut rows, dj, has_rest);
                }
                ui.set_queue_art(
                    Rc::new(VecModel::from(vec![
                        crate::generated::QueueArt::default();
                        rows.len()
                    ]))
                    .into(),
                );
                if !rows.iter().any(|row| row.block) {
                    ui.set_queue_row_height(64.0);
                }
                ui.set_queue(swap(ui.get_queue(), rows));
                if ui.get_page() == 0 {
                    ui.invoke_queue_window(ui.get_queue_first(), ui.get_queue_last());
                }
            });
        });
    }
    fn search(&self, query: String, page: i32, playlists: bool, source_index: i32) {
        let generation = {
            let mut context = self.context.lock().expect("context");
            context.generation += 1;
            if let Some(task) = context.search_task.take() {
                task.abort();
            }
            context.generation
        };
        let bridge = self.clone();
        let task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(180)).await;
            if bridge.context.lock().expect("context").generation != generation {
                return;
            }
            let request = SearchRequest {
                query,
                source: source(source_index),
                playlists,
                page: usize::try_from(page).unwrap_or_default(),
                generation,
            };
            if let Err(error) = bridge.ports.search.search(request).await {
                bridge.toast(error.to_string());
            }
        });
        self.context.lock().expect("context").search_task = Some(task.abort_handle());
    }
    fn track_action(&self, action: &str, key: String, position: i32, search: bool) {
        let state = self.ports.library.subscribe().borrow().clone();
        let context = self.context.lock().expect("context");
        let selected = context.selected.clone();
        let rows = state.materialize(&selected);
        let track = if search {
            self.ports
                .search
                .subscribe()
                .borrow()
                .tracks
                .iter()
                .find(|t| format!("{:?}:{}", t.source, t.id) == key)
                .cloned()
        } else {
            rows.iter().find(|r| r.key == key).map(|r| r.track.clone())
        };
        let can_reorder = context.table.can_reorder();
        drop(context);
        let Some(track) = track else { return };
        let ports = self.ports.clone();
        match action {
            "play" => {
                self.launch(async move {
                    if search {
                        ports
                            .playback
                            .playback(PlaybackCommand::SetQueue {
                                tracks: vec![track],
                                start: 0,
                            })
                            .await
                    } else {
                        ports
                            .library
                            .library(LibraryCommand::Play {
                                id: selected,
                                key: Some(key),
                            })
                            .await
                    }
                });
            }
            "next" => self.launch(async move {
                ports
                    .playback
                    .playback(PlaybackCommand::PlayNext(track))
                    .await
            }),
            "add" => {
                self.context.lock().expect("context").pending = Some(track);
                let _ = self
                    .ui
                    .upgrade_in_event_loop(|ui| ui.set_dialog("add".into()));
            }
            "remove" => self.launch(async move {
                ports
                    .library
                    .library(LibraryCommand::Remove { id: selected, key })
                    .await
            }),
            "move" | "drag" if can_reorder => self.launch(async move {
                ports
                    .library
                    .library(LibraryCommand::Move {
                        id: selected,
                        key,
                        position: usize::try_from(position).unwrap_or_default(),
                    })
                    .await
            }),
            _ => {}
        }
    }
    fn action(&self, ui: &MainWindow, action: &str, key: String, number: i32) {
        let ports = self.ports.clone();
        let selected = self.context.lock().expect("context").selected.clone();
        let playback = match action {
            "dismiss-playback-error" => Some(PlaybackCommand::DismissError),
            "toggle" => Some(PlaybackCommand::Toggle),
            "next" => Some(PlaybackCommand::Next),
            "previous" => Some(PlaybackCommand::Previous),
            "shuffle" => Some(PlaybackCommand::Shuffle),
            "repeat" => Some(PlaybackCommand::Repeat),
            "jump" => key.parse().ok().map(PlaybackCommand::Jump),
            "queue-next" => key.parse::<u64>().ok().and_then(|uid| {
                ports
                    .playback
                    .subscribe()
                    .borrow()
                    .queue
                    .entries
                    .iter()
                    .find(|e| e.uid == uid)
                    .map(|e| PlaybackCommand::PlayNext(e.track.clone()))
            }),
            _ => None,
        };
        if let Some(command) = playback {
            self.launch(async move { ports.playback.playback(command).await });
            return;
        }
        let library = match action {
            "refresh" => Some(LibraryCommand::Refresh),
            "clear-cache" => Some(LibraryCommand::ClearCache),
            "create" => Some(LibraryCommand::Create {
                name: key.clone(),
                union: number == 1,
            }),
            "edit" => Some(LibraryCommand::Update {
                id: selected.clone(),
                name: key.clone(),
                description: ui.get_draft_description().to_string(),
            }),
            "delete" => Some(LibraryCommand::Delete(selected.clone())),
            "distinct" => Some(LibraryCommand::Distinct {
                id: selected.clone(),
                enabled: number == 1,
            }),
            "source-add" => Some(LibraryCommand::AddSource {
                id: selected.clone(),
                source: key.clone(),
            }),
            "source-remove" => Some(LibraryCommand::RemoveSource {
                id: selected.clone(),
                source: key.clone(),
            }),
            "source-move" => Some(LibraryCommand::MoveSource {
                id: selected.clone(),
                source: key.clone(),
                position: usize::try_from(number).unwrap_or_default(),
            }),
            "add-to" => self
                .context
                .lock()
                .expect("context")
                .pending
                .clone()
                .map(|track| LibraryCommand::Add {
                    id: key.clone(),
                    track,
                }),
            _ => None,
        };
        if let Some(command) = library {
            let bridge = self.clone();
            let close = matches!(action, "create" | "edit" | "delete" | "add-to");
            let delete = action == "delete";
            self.launch(async move {
                ports.library.library(command).await?;
                if close {
                    let _ = bridge.ui.upgrade_in_event_loop(move |ui| {
                        ui.set_dialog("".into());
                        if delete {
                            ui.set_selected_id("".into());
                        }
                    });
                }
                Ok(())
            });
            return;
        }
        match action {
            "open" => {
                let open = key.clone();
                let service = ports.library.clone();
                self.launch(async move { service.library(LibraryCommand::Open(open)).await });
                let mut context = self.context.lock().expect("context");
                context.selected = key;
                context.table = TrackTable::default();
                context.table.sort = ports
                    .settings
                    .subscribe()
                    .borrow()
                    .sorts
                    .get(&context.selected)
                    .cloned()
                    .unwrap_or_default();
                drop(context);
                ui.set_filter("".into());
                ui.set_page(1);
                self.refresh_library();
            }
            "back" => {
                self.context.lock().expect("context").selected.clear();
                ui.set_selected_id("".into());
                self.refresh_library();
            }
            "catalog" => {
                self.context.lock().expect("context").catalog_tab = number;
                self.refresh_library();
            }
            "candidates" => {
                self.context.lock().expect("context").source_filter = number;
                self.refresh_library();
            }
            "filter" => {
                self.context.lock().expect("context").table.filter = key;
                self.refresh_library();
            }
            "queue" => self.refresh_playback(),
            "search" => self.search(
                key,
                number,
                ui.get_search_tab() == 1,
                ui.get_search_source(),
            ),
            "play-all" => {
                self.launch(async move {
                    ports
                        .library
                        .library(LibraryCommand::Play {
                            id: selected,
                            key: None,
                        })
                        .await
                });
            }
            "normalize" => self.launch(async move {
                ports
                    .settings
                    .settings(SettingsCommand::Normalize(number == 1))
                    .await
            }),
            "output" => self
                .launch(async move { ports.settings.settings(SettingsCommand::Output(key)).await }),
            "close-tray" => self.launch(async move {
                ports
                    .settings
                    .settings(SettingsCommand::CloseToTray(number == 1))
                    .await
            }),
            "column" => {
                let mut columns = ports.settings.subscribe().borrow().columns.clone();
                if let Some(column) = columns.iter_mut().find(|c| c.key == key) {
                    column.visible = number == 1;
                }
                self.launch(async move {
                    ports
                        .settings
                        .settings(SettingsCommand::Columns(columns))
                        .await
                });
            }
            "sync-connect" => {
                let url = ui.get_sync_url().to_string();
                let token = ui.get_sync_token().to_string();
                self.launch(async move {
                    ports.sync.sync(SyncCommand::Commit { url, token }).await?;
                    ports.sync.sync(SyncCommand::Connect).await
                });
            }
            "sync-pull" => self.launch(async move { ports.sync.sync(SyncCommand::Pull).await }),
            "sync-resolve" => {
                let question = key.parse().unwrap_or_default();
                show_question(ui, &ports.sync.subscribe().borrow());
                self.launch(async move {
                    let choice = match number {
                        0 => SyncChoice::Server,
                        1 => SyncChoice::Device,
                        _ => SyncChoice::Cancel,
                    };
                    let answer = SyncCommand::Resolve { question, choice };
                    ports.sync.sync(answer).await
                });
            }
            "domain" => self.launch(async move {
                ports
                    .sync
                    .sync(SyncCommand::Domain {
                        index: usize::try_from(number / 2).unwrap_or_default(),
                        enabled: number % 2 == 1,
                    })
                    .await
            }),
            "dj-enable" => {
                self.launch(async move { ports.dj.dj(DjCommand::Enable(number == 1)).await });
            }
            "dj-queue" => {
                self.launch(async move { ports.dj.dj(DjCommand::ShowQueue(number == 1)).await });
            }
            "dj-debug" => {
                self.launch(async move { ports.dj.dj(DjCommand::Debug(number == 1)).await });
            }
            "dj-level" => self.launch(async move {
                ports
                    .dj
                    .dj(DjCommand::Level(
                        f32::from(i16::try_from(number.clamp(50, 200)).unwrap_or(100)) / 100.0,
                    ))
                    .await
            }),
            "dj-voice" => self.launch(async move { ports.dj.dj(DjCommand::Voice(key)).await }),
            "dj-clear" => self.launch(async move { ports.dj.dj(DjCommand::ClearLogs).await }),
            "device" => self.launch(async move {
                ports
                    .providers
                    .providers(ProvidersCommand::Preferred(key))
                    .await
            }),
            "cancel-login" => self.launch(async move {
                ports
                    .providers
                    .providers(ProvidersCommand::CancelLogin)
                    .await
            }),
            "provider-tab" => apply_provider(ui, &ports.providers.subscribe().borrow()),
            "provider-connect" => {
                let source = source(ui.get_provider_tab() + 1);
                let command = if ui.get_provider_connected() {
                    ProvidersCommand::Disconnect(source)
                } else {
                    ProvidersCommand::Connect(ProviderForm {
                        source,
                        url: ui.get_provider_url().to_string(),
                        secret: ui.get_provider_secret().to_string(),
                        page_size: ui
                            .get_provider_page_size()
                            .parse::<u16>()
                            .unwrap_or(300)
                            .clamp(1, 1000),
                        self_signed: ui.get_self_signed(),
                    })
                };
                self.launch(async move { ports.providers.providers(command).await });
            }
            "transfer" => {
                let bridge = self.clone();
                let private = ui.get_transfer_private();
                let passphrase = ui.get_transfer_passphrase().to_string();
                let replace = ui.get_transfer_replace();
                let dry_run = ui.get_transfer_dry_run();
                tokio::spawn(async move {
                    let export = number == 0 || number == 2;
                    let dialog = rfd::AsyncFileDialog::new()
                        .add_filter("JSON", &["json"])
                        .set_file_name(if number < 2 {
                            "any-player-state.json"
                        } else {
                            "any-player-config.json"
                        });
                    let file = if export {
                        dialog.save_file().await
                    } else {
                        dialog.pick_file().await
                    };
                    if let Some(file) = file {
                        let kind = match number {
                            0 => TransferKind::ExportState,
                            1 => TransferKind::ImportState,
                            2 => TransferKind::ExportConfig,
                            _ => TransferKind::ImportConfig,
                        };
                        match ports
                            .settings
                            .transfer(TransferRequest {
                                kind,
                                path: file.path().to_path_buf(),
                                private,
                                passphrase,
                                replace,
                                dry_run,
                            })
                            .await
                        {
                            Ok(message) => bridge.toast(message),
                            Err(error) => bridge.toast(error.to_string()),
                        }
                    }
                });
            }
            _ => {}
        }
    }
}
fn apply_provider(ui: &MainWindow, state: &ProvidersSnapshot) {
    let selected = source(ui.get_provider_tab() + 1);
    if let Some(profile) = state.profiles.iter().find(|p| p.source == selected) {
        ui.set_provider_connected(profile.connected);
        ui.set_provider_url(profile.server_url.clone().unwrap_or_default().into());
        ui.set_provider_status(
            profile
                .last_error
                .clone()
                .unwrap_or_else(|| {
                    if profile.connected {
                        "✓ Connected".into()
                    } else {
                        "✗ Not connected".into()
                    }
                })
                .into(),
        );
    }
    ui.set_provider_secret("".into());
    ui.set_login_url(state.login_url.clone().into());
    ui.set_preferred_device(state.preferred.clone().into());
    ui.set_devices(swap(
        ui.get_devices(),
        state
            .devices
            .iter()
            .map(|d| CardRow {
                id: d.id.clone().into(),
                name: d.name.clone().into(),
                detail: "".into(),
            })
            .collect(),
    ));
}

/// Attach a service graph after creating Tokio and before entering Slint's event loop.
/// All callbacks post typed commands; background tasks only upgrade handles inside Slint.
pub fn attach(ui: &MainWindow, services: Services) {
    let bridge = Bridge {
        ports: Arc::new(services),
        context: Arc::new(Mutex::new(Context::default())),
        ui: ui.as_weak(),
    };
    crate::images::attach(ui);
    {
        let b = bridge.clone();
        let weak = ui.as_weak();
        ui.on_action(move |action, key, n| {
            if let Some(ui) = weak.upgrade() {
                b.action(&ui, &action, key.to_string(), n);
            }
        });
    }
    {
        let b = bridge.clone();
        ui.on_track_action(move |a, k, n| b.track_action(&a, k.to_string(), n, false));
    }
    {
        let b = bridge.clone();
        ui.on_search_action(move |a, k, n| b.track_action(&a, k.to_string(), n, true));
    }
    {
        let b = bridge.clone();
        ui.on_sort(move |key| {
            let (id, preference) = {
                let mut context = b.context.lock().expect("context");
                context.table.cycle_sort(&key);
                (context.selected.clone(), context.table.sort.clone())
            };
            let ports = b.ports.clone();
            b.launch(async move {
                ports
                    .settings
                    .settings(SettingsCommand::Sort {
                        key: id,
                        preference,
                    })
                    .await
            });
            b.refresh_library();
        });
    }
    {
        let b = bridge.clone();
        ui.on_sync_commit(move |url, token| {
            let ports = b.ports.clone();
            b.launch(async move {
                ports
                    .sync
                    .sync(SyncCommand::Commit {
                        url: url.to_string(),
                        token: token.to_string(),
                    })
                    .await
            });
        });
    }
    {
        let b = bridge.clone();
        let weak = ui.as_weak();
        ui.on_query_change(move |query| {
            if let Some(ui) = weak.upgrade() {
                b.search(
                    query.to_string(),
                    0,
                    ui.get_search_tab() == 1,
                    ui.get_search_source(),
                );
            }
        });
    }
    let slider = Rc::new(RefCell::new(PositionSlider::default()));
    {
        let slider = slider.clone();
        ui.on_seek_start(move || {
            let mut slider = slider.borrow_mut();
            slider.held = Some(slider.shown.clone());
        });
    }
    {
        let slider = slider.clone();
        ui.on_seek_cancel(move || slider.borrow_mut().held = None);
    }
    {
        let b = bridge.clone();
        let slider = slider.clone();
        ui.on_seek(move |percent| {
            let (item, duration) = {
                let mut slider = slider.borrow_mut();
                slider.held.take().unwrap_or_else(|| slider.shown.clone())
            };
            let Some(item) = item else {
                return;
            };
            let position = i64::try_from(
                milliseconds(duration)
                    .mul_f64(f64::from(percent.clamp(0.0, 100.0)) / 100.0)
                    .as_millis(),
            )
            .unwrap_or(i64::MAX);
            let ports = b.ports.clone();
            b.launch(async move {
                ports
                    .playback
                    .playback(PlaybackCommand::Seek(item, position))
                    .await
            });
        });
    }
    let volume_timer = Rc::new(slint::Timer::default());
    {
        let b = bridge.clone();
        let timer = volume_timer.clone();
        ui.on_volume_change(move |value| {
            let b = b.clone();
            timer.start(
                slint::TimerMode::SingleShot,
                Duration::from_millis(50),
                move || {
                    let ports = b.ports.clone();
                    b.launch(async move {
                        ports
                            .playback
                            .playback(PlaybackCommand::Volume(volume_value(value)))
                            .await
                    });
                },
            );
        });
    }
    {
        let b = bridge.clone();
        // Linux clipboard ownership must outlive the copy callback.
        let clipboard = RefCell::new(arboard::Clipboard::new());
        ui.on_copy(move |text| match clipboard.borrow_mut().as_mut() {
            Ok(clipboard) => {
                if let Err(error) = clipboard.set_text(text.to_string()) {
                    b.toast(error.to_string());
                }
            }
            Err(error) => b.toast(error.to_string()),
        });
    }
    let position_timer = Rc::new(slint::Timer::default());
    {
        let weak = ui.as_weak();
        let receiver = bridge.ports.playback.subscribe();
        let show = move || {
            if let Some(ui) = weak.upgrade() {
                let state = receiver.borrow();
                let position = state.position();
                let total = state.duration().unwrap_or_default();
                let mut slider = slider.borrow_mut();
                if slider.held.is_none() {
                    ui.set_progress(if total > 0 {
                        milliseconds(position).as_secs_f32() / milliseconds(total).as_secs_f32()
                            * 100.0
                    } else {
                        0.0
                    });
                    slider.shown = (state.item(), total);
                }
                ui.set_position_text(
                    format!("{} / {}", duration(position), duration(total)).into(),
                );
            }
        };
        show();
        position_timer.start(slint::TimerMode::Repeated, Duration::from_millis(250), show);
    }
    // Keep timers alive through a callback owned by the component, not a leaked global.
    ui.on_navigate(move |_| {
        let _ = (&position_timer, &volume_timer);
    });
    bridge.refresh_library();
    bridge.refresh_playback();
    {
        let b = bridge.clone();
        let mut rx = b.ports.library.subscribe();
        tokio::spawn(async move {
            while rx.changed().await.is_ok() {
                b.refresh_library();
            }
        });
    }
    {
        let b = bridge.clone();
        let mut rx = b.ports.playback.subscribe();
        tokio::spawn(async move {
            while rx.changed().await.is_ok() {
                b.refresh_playback();
            }
        });
    }
    {
        let b = bridge.clone();
        let mut errors = b.ports.playback.errors();
        tokio::spawn(async move {
            loop {
                match errors.recv().await {
                    Ok(message) => b.toast(message),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }
    {
        let b = bridge.clone();
        let mut rx = b.ports.settings.subscribe();
        tokio::spawn(async move {
            loop {
                let state = rx.borrow_and_update().clone();
                let _ = b.ui.upgrade_in_event_loop(move |ui| {
                    ui.set_normalize(state.normalize);
                    ui.set_output_device(state.output_device.into());
                    ui.set_outputs(
                        Rc::new(VecModel::from(
                            state
                                .output_devices
                                .into_iter()
                                .map(Into::into)
                                .collect::<Vec<_>>(),
                        ))
                        .into(),
                    );
                    ui.set_close_to_tray(state.close_to_tray);
                    ui.set_tray_available(state.tray_available);
                    let mut columns = state.columns;
                    columns.sort_by_key(|c| c.position);
                    for column in &columns {
                        match column.key.as_str() {
                            "title" => ui.set_column_title(column.visible),
                            "artist" => ui.set_column_artist(column.visible),
                            "album" => ui.set_column_album(column.visible),
                            "duration" | "duration_ms" => ui.set_column_duration(column.visible),
                            "source" => ui.set_column_source(column.visible),
                            _ => {}
                        }
                    }
                    ui.set_columns(swap(
                        ui.get_columns(),
                        columns
                            .into_iter()
                            .filter(|c| c.visible)
                            .map(|c| {
                                let key = if c.key == "duration_ms" {
                                    "duration".into()
                                } else {
                                    c.key
                                };
                                ColumnRow {
                                    label: match key.as_str() {
                                        "title" => "Title",
                                        "artist" => "Artist",
                                        "album" => "Album",
                                        "duration" => "Duration",
                                        "source" => "Source",
                                        _ => &key,
                                    }
                                    .into(),
                                    width: state
                                        .column_widths
                                        .get(&key)
                                        .or_else(|| {
                                            if key == "duration" {
                                                state.column_widths.get("duration_ms")
                                            } else {
                                                None
                                            }
                                        })
                                        .copied()
                                        .unwrap_or(if key == "title" {
                                            150.0
                                        } else if key == "duration" || key == "source" {
                                            68.0
                                        } else {
                                            110.0
                                        })
                                        .clamp(40.0, 600.0),
                                    key: key.into(),
                                }
                            })
                            .collect(),
                    ));
                });
                if rx.changed().await.is_err() {
                    break;
                }
            }
        });
    }
    {
        let b = bridge.clone();
        let mut rx = b.ports.sync.subscribe();
        let initial = rx.borrow().clone();
        ui.set_sync_url(initial.url.into());
        ui.set_sync_token(initial.token.into());
        tokio::spawn(async move {
            loop {
                let state = rx.borrow_and_update().clone();
                let _ = b.ui.upgrade_in_event_loop(move |ui| {
                    ui.set_sync_status(state.status.as_str().into());
                    show_question(&ui, &state);
                    ui.set_sync_app(state.domains[0]);
                    ui.set_sync_playlists(state.domains[1]);
                    ui.set_sync_providers(state.domains[2]);
                    ui.set_sync_settings(state.domains[3]);
                    ui.set_transfer_status(state.import_status.into());
                });
                if rx.changed().await.is_err() {
                    break;
                }
            }
        });
    }
    {
        let b = bridge.clone();
        let mut rx = b.ports.dj.subscribe();
        tokio::spawn(async move {
            loop {
                let state = rx.borrow_and_update().clone();
                b.refresh_playback();
                let _ = b.ui.upgrade_in_event_loop(move |ui| {
                    ui.set_dj_enabled(state.enabled);
                    ui.set_dj_show_queue(state.show_queue);
                    ui.set_dj_debug(state.debug);
                    ui.set_dj_level(state.level);
                    ui.set_dj_status(state.status.into());
                    ui.set_voice(state.voice.into());
                    ui.set_voices(
                        Rc::new(VecModel::from(
                            state.voices.into_iter().map(Into::into).collect::<Vec<_>>(),
                        ))
                        .into(),
                    );
                    ui.set_dj_logs(state.logs.join("\n").into());
                });
                if rx.changed().await.is_err() {
                    break;
                }
            }
        });
    }
    {
        let b = bridge.clone();
        let mut rx = b.ports.providers.subscribe();
        tokio::spawn(async move {
            loop {
                let state = rx.borrow_and_update().clone();
                let _ =
                    b.ui.upgrade_in_event_loop(move |ui| apply_provider(&ui, &state));
                if rx.changed().await.is_err() {
                    break;
                }
            }
        });
    }
    {
        let b = bridge;
        let mut rx = b.ports.search.subscribe();
        tokio::spawn(async move {
            while rx.changed().await.is_ok() {
                let state = rx.borrow_and_update().clone();
                if state.generation != b.context.lock().expect("context").generation {
                    continue;
                }
                let rows = state
                    .tracks
                    .iter()
                    .enumerate()
                    .map(|(i, t)| row(t, format!("{:?}:{}", t.source, t.id), i))
                    .collect();
                let cards = state.playlists.iter().map(card).collect();
                let _ = b.ui.upgrade_in_event_loop(move |ui| {
                    ui.set_search_tracks(swap(ui.get_search_tracks(), rows));
                    ui.set_search_playlists(swap(ui.get_search_playlists(), cards));
                    ui.set_search_page(i32::try_from(state.page).unwrap_or_default());
                    ui.set_search_has_next((state.page + 1) * 20 < state.total);
                    ui.set_search_status(
                        if state.error.is_empty() {
                            format!(
                                "{} results{}",
                                state.total,
                                if state.warnings.is_empty() {
                                    String::new()
                                } else {
                                    format!(" · {}", state.warnings.join(", "))
                                }
                            )
                        } else {
                            state.error
                        }
                        .into(),
                    );
                });
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ap_model::{QueueOps, Start};
    use std::collections::BTreeSet;

    fn song(title: &str, artist: &str, seconds: Option<i64>) -> Track {
        Track {
            album: Some(format!("{title} album")),
            duration_ms: seconds.map(|s| s * 1000),
            url: Some(format!("https://music.test/{title}")),
            image_url: Some(format!("art-{title}")),
            bitrate_kbps: Some(980),
            sample_rate_hz: Some(44_100),
            ..Track::new(title, title, artist, SourceType::Jellyfin)
        }
    }
    /// Songs with these titles, each by its own artist and one minute long.
    fn songs(titles: &[&str]) -> Vec<Track> {
        titles
            .iter()
            .map(|title| song(title, &format!("{title} artist"), Some(60)))
            .collect()
    }
    /// A queue without shuffle that plays the song at `current`. Uids start at 1.
    fn queue(tracks: Vec<Track>, links: &[usize], current: isize) -> QueueState {
        let start = Start {
            index: current,
            random: false,
            at_block_head: false,
        };
        QueueOps::replace_linked(
            &QueueState::default(),
            tracks,
            &links.iter().copied().collect::<BTreeSet<_>>(),
            start,
            &mut rand::rng(),
        )
    }
    fn dj(songs_away: usize) -> DjSnapshot {
        DjSnapshot {
            enabled: true,
            show_queue: true,
            level: 1.0,
            voices: vec![],
            voice: String::new(),
            status: "Ready".into(),
            songs_away,
            debug: false,
            logs: vec![],
        }
    }
    fn summary(rows: &[TrackRow]) -> Vec<(&str, &str, bool)> {
        rows.iter()
            .map(|r| (r.key.as_str(), r.title.as_str(), r.block))
            .collect()
    }
    /// The two lines on which the title of a block is shown.
    fn title_lines(row: &TrackRow) -> (&str, &str) {
        (row.title_start.as_str(), row.title_rest.as_str())
    }

    #[test]
    fn block_is_one_row() {
        let tracks = vec![
            song("X", "Solo", Some(60)),
            song("A", "Mira", Some(190)),
            song("B", "Nils", Some(130)),
            song("C", "Mira", Some(65)),
            song("Y", "Solo", Some(60)),
        ];
        let (next, history, has_rest) = queue_rows(&queue(tracks.clone(), &[1, 2], 0));
        assert!(!has_rest);
        assert_eq!(history, []);
        assert_eq!(
            summary(&next),
            [("2", "A → B → C", true), ("5", "Y", false)]
        );
        assert_eq!(title_lines(&next[0]), ("A", "→ B → C"));
        assert_eq!(title_lines(&next[1]), ("", ""));
        assert_eq!(next[0].artist, "Mira, Nils");
        assert_eq!(next[0].duration, "6:25");
        assert_eq!(next[0].image_url, "art-A");
        assert_eq!(next[0].source, "Jellyfin");
        assert_eq!(next[0].quality, "");
        assert_eq!((next[0].index, next[1].index), (0, 1));

        // The same row once it has played.
        let (_, history, _) = queue_rows(&queue(tracks, &[1, 2], 4));
        assert_eq!(
            summary(&history),
            [("1", "X", false), ("2", "A → B → C", true)]
        );
        assert_eq!((history[0].index, history[1].index), (0, 1));
    }

    #[test]
    fn block_row_with_mixed_sources_and_unknown_durations() {
        let mut tracks = songs(&["X", "A", "B", "C", "D"]);
        tracks[2].source = SourceType::Plex;
        tracks[2].duration_ms = None;
        tracks[3].duration_ms = None;
        tracks[4].duration_ms = None;
        let (next, _, _) = queue_rows(&queue(tracks, &[1, 3], 0));
        assert_eq!(summary(&next), [("2", "A → B", true), ("4", "C → D", true)]);
        assert_eq!(
            (next[0].source.as_str(), next[0].duration.as_str()),
            ("", "1:00")
        );
        assert_eq!(
            (next[1].source.as_str(), next[1].duration.as_str()),
            ("Jellyfin", "--:--")
        );
    }

    #[test]
    fn rest_of_block_is_first_row() {
        let tracks = songs(&["A", "B", "C", "X"]);
        let (next, _, has_rest) = queue_rows(&queue(tracks.clone(), &[0, 1], 0));
        assert!(has_rest);
        assert_eq!(
            summary(&next),
            [("then", "then: B → C", true), ("4", "X", false)]
        );
        assert_eq!(title_lines(&next[0]), ("then: B", "→ C"));
        assert_eq!(next[0].artist, "B artist, C artist");
        assert_eq!(next[0].duration, "2:00");
        assert_eq!(next[0].image_url, "art-B");
        assert_eq!((next[0].index, next[1].index), (0, 1));

        let (next, _, has_rest) = queue_rows(&queue(tracks.clone(), &[0, 1], 1));
        assert!(has_rest);
        assert_eq!(
            summary(&next),
            [("then", "then: C", true), ("4", "X", false)]
        );
        assert_eq!(title_lines(&next[0]), ("then:", "C"));
        assert_eq!(next[0].quality, "");

        let (next, _, has_rest) = queue_rows(&queue(tracks, &[0, 1], 2));
        assert!(!has_rest);
        assert_eq!(summary(&next), [("4", "X", false)]);
    }

    #[test]
    fn played_part_of_block_is_not_history() {
        let tracks = songs(&["X", "A", "B", "C"]);
        for current in 1..=3 {
            let (_, history, _) = queue_rows(&queue(tracks.clone(), &[1, 2], current));
            assert_eq!(summary(&history), [("1", "X", false)], "at {current}");
        }
    }

    /// Notes the commands it gets.
    struct Playing(
        tokio::sync::watch::Sender<crate::vm::PlaybackSnapshot>,
        Mutex<Vec<PlaybackCommand>>,
    );
    #[async_trait::async_trait]
    impl crate::vm::PlaybackPort for Playing {
        fn subscribe(&self) -> tokio::sync::watch::Receiver<crate::vm::PlaybackSnapshot> {
            self.0.subscribe()
        }
        fn errors(&self) -> tokio::sync::broadcast::Receiver<String> {
            tokio::sync::broadcast::channel(1).1
        }
        async fn playback(&self, command: PlaybackCommand) -> Result {
            self.1.lock().unwrap().push(command);
            Ok(())
        }
    }
    fn window() -> MainWindow {
        i_slint_backend_testing::init_no_event_loop();
        let ui = MainWindow::new().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1100.0, 720.0));
        ui.show().unwrap();
        ui
    }

    /// The window while song A (uid 1, 3 min) plays, followed by B (uid 2, 2 min).
    struct SeekRig {
        ui: MainWindow,
        playing: Arc<Playing>,
        runtime: tokio::runtime::Runtime,
    }
    impl SeekRig {
        fn new(page: i32) -> Self {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let demo = Arc::new(crate::fake::DemoServices::new());
            let mut state = demo.ports().playback.subscribe().borrow().clone();
            state.queue = queue(
                vec![song("A", "x", Some(180)), song("B", "x", Some(120))],
                &[],
                0,
            );
            state.playing = false;
            state.position_ms = 0;
            let playing = Arc::new(Playing(
                tokio::sync::watch::channel(state).0,
                Mutex::default(),
            ));
            let ui = window();
            ui.set_page(page);
            {
                let _guard = runtime.enter();
                attach(
                    &ui,
                    Services {
                        playback: playing.clone(),
                        ..demo.ports()
                    },
                );
            }
            Self {
                ui,
                playing,
                runtime,
            }
        }
        /// The DJ speaks for 15 s, of which `position_ms` are over.
        fn dj_speaks(&self, position_ms: i64) {
            self.playing.0.send_modify(|s| {
                s.active_break = Some(ap_playback::state::ActiveBreak {
                    break_id: "dj".into(),
                    duration_ms: 15_000,
                });
                s.position_ms = position_ms;
            });
        }
        fn song_starts(&self, cursor: isize) {
            self.playing.0.send_modify(|s| {
                s.active_break = None;
                s.queue.cursor = cursor;
                s.position_ms = 0;
            });
        }
        fn nothing_sent(&self) -> bool {
            std::thread::sleep(Duration::from_millis(50));
            self.playing.1.lock().unwrap().is_empty()
        }
        /// The next command to the engine.
        fn sent(&self) -> Option<(ItemKey, i64)> {
            // Every command is sent by a task of its own.
            for _ in 0..1_000 {
                if !self.playing.1.lock().unwrap().is_empty() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let command = self.playing.1.lock().unwrap().pop()?;
            let PlaybackCommand::Seek(item, position) = command else {
                panic!("{command:?}");
            };
            Some((item, position))
        }
        fn pointer(&self, percent: f32) -> slint::LogicalPosition {
            let mut sliders = i_slint_backend_testing::ElementHandle::find_by_accessible_label(
                &self.ui,
                "Playback position",
            );
            let slider = sliders.next().unwrap();
            let (at, size) = (slider.absolute_position(), slider.size());
            slint::LogicalPosition::new(
                at.x + size.width * percent / 100.0,
                at.y + size.height / 2.0,
            )
        }
        fn press(&self, percent: f32) {
            use slint::platform::{PointerEventButton, WindowEvent};
            let position = self.pointer(percent);
            let button = PointerEventButton::Left;
            let window = self.ui.window();
            window.dispatch_event(WindowEvent::PointerMoved { position });
            window.dispatch_event(WindowEvent::PointerPressed { position, button });
        }
        fn drag(&self, percent: f32) {
            let position = self.pointer(percent);
            let event = slint::platform::WindowEvent::PointerMoved { position };
            self.ui.window().dispatch_event(event);
        }
        fn release(&self, percent: f32) {
            use slint::platform::{PointerEventButton, WindowEvent};
            let position = self.pointer(percent);
            let button = PointerEventButton::Left;
            let event = WindowEvent::PointerReleased { position, button };
            self.ui.window().dispatch_event(event);
        }
        /// The system repeats a key that is held.
        fn repeat(&self, key: slint::platform::Key) {
            let text = slint::SharedString::from(key);
            let event = slint::platform::WindowEvent::KeyPressRepeated { text };
            self.ui.window().dispatch_event(event);
        }
        fn key(&self, key: slint::platform::Key, down: bool) {
            use slint::platform::WindowEvent;
            let text = slint::SharedString::from(key);
            self.ui.window().dispatch_event(if down {
                WindowEvent::KeyPressed { text }
            } else {
                WindowEvent::KeyReleased { text }
            });
        }
    }
    /// The window shows the present state.
    fn draw() {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(250));
    }
    fn near(sent: Option<(ItemKey, i64)>, item: &ItemKey, ms: i64) {
        let (key, position) = sent.expect("a seek");
        assert_eq!(&key, item);
        assert!((position - ms).abs() <= ms / 20, "{position} for {ms}");
    }

    #[test]
    fn seeking_uses_the_length_and_the_name_of_what_the_slider_shows() {
        let r = SeekRig::new(0);
        let _guard = r.runtime.enter();
        let seek = |percent| {
            r.ui.invoke_seek(percent);
            r.sent()
        };
        assert_eq!(seek(50.0), Some((ItemKey::Song(1), 90_000)));
        r.dj_speaks(20_000);
        draw();
        assert_eq!(seek(50.0), Some((ItemKey::Break("dj".into()), 7_500)));
        assert_eq!(r.playing.0.borrow().position(), 15_000);
        // The song has begun, but the window does not show it yet.
        r.song_starts(1);
        assert_eq!(seek(50.0), Some((ItemKey::Break("dj".into()), 7_500)));
        draw();
        assert_eq!(seek(50.0), Some((ItemKey::Song(2), 60_000)));
    }

    #[test]
    fn a_drag_belongs_to_what_was_shown_when_it_began() {
        check_drags(0);
    }
    #[test]
    fn a_drag_in_the_bar_belongs_to_what_was_shown_when_it_began() {
        check_drags(1);
    }
    fn check_drags(page: i32) {
        let dj = ItemKey::Break("dj".into());
        let r = SeekRig::new(page);
        let _guard = r.runtime.enter();
        // Within one song and one break; the slider follows playback again afterwards.
        for _ in 0..2 {
            r.press(50.0);
            draw();
            r.drag(25.0);
            draw();
            r.release(25.0);
            near(r.sent(), &ItemKey::Song(1), 45_000);
            draw();
            assert!(r.ui.get_progress() < 0.1, "{}", r.ui.get_progress());
        }
        r.dj_speaks(0);
        draw();
        r.press(80.0);
        r.release(80.0);
        near(r.sent(), &dj, 12_000);
        // The break ends while the slider is held, moved or not, before or after the end.
        for (before, after) in [(false, false), (true, false), (false, true), (true, true)] {
            r.dj_speaks(12_000);
            draw();
            r.press(80.0);
            if before {
                r.drag(60.0);
            }
            r.song_starts(1);
            draw();
            draw();
            if after {
                r.drag(60.0);
            }
            r.release(60.0);
            let percent = if before || after { 60 } else { 80 };
            near(r.sent(), &dj, 150 * percent);
            draw();
            r.press(50.0);
            r.release(50.0);
            near(r.sent(), &ItemKey::Song(2), 60_000);
        }
        // The other way round: the DJ begins to speak.
        r.song_starts(0);
        draw();
        r.press(50.0);
        r.dj_speaks(0);
        draw();
        r.release(50.0);
        near(r.sent(), &ItemKey::Song(1), 90_000);
        assert!(r.nothing_sent());
    }

    #[test]
    fn a_held_key_belongs_to_what_was_shown_when_it_was_pressed() {
        use slint::platform::Key;
        let r = SeekRig::new(0);
        let _guard = r.runtime.enter();
        r.press(50.0);
        r.release(50.0);
        near(r.sent(), &ItemKey::Song(1), 90_000);
        r.dj_speaks(7_500);
        draw();
        r.key(Key::RightArrow, true);
        r.song_starts(1);
        draw();
        r.key(Key::RightArrow, true);
        r.key(Key::RightArrow, false);
        near(r.sent(), &ItemKey::Break("dj".into()), 7_800);
        draw();
        r.key(Key::End, true);
        r.key(Key::End, false);
        near(r.sent(), &ItemKey::Song(2), 120_000);
        // Leaving the page or the slider gives up what is held.
        draw();
        r.press(50.0);
        r.ui.set_page(1);
        draw();
        draw();
        assert!(r.ui.get_progress() < 0.1);
        assert!(r.nothing_sent());
    }

    #[test]
    fn a_drag_or_held_key_ends_when_the_window_loses_the_focus() {
        check_focus_loss(0);
    }
    #[test]
    fn a_drag_or_held_key_in_the_bar_ends_when_the_window_loses_the_focus() {
        check_focus_loss(1);
    }
    fn check_focus_loss(page: i32) {
        use slint::platform::{Key, WindowEvent};
        let r = SeekRig::new(page);
        let _guard = r.runtime.enter();
        let active = |active| {
            let event = WindowEvent::WindowActiveChanged(active);
            r.ui.window().dispatch_event(event);
        };
        active(true);
        for _ in 0..2 {
            for (back, drawn, moved) in [
                (false, true, false),
                (true, true, false),
                (true, true, true),
                (false, false, false),
            ] {
                r.press(50.0);
                r.drag(70.0);
                active(false);
                if drawn {
                    // Once for the loss, once for the position.
                    draw();
                    draw();
                    assert!(r.ui.get_progress() < 0.1, "{}", r.ui.get_progress());
                }
                if back {
                    active(true);
                }
                if moved {
                    r.drag(60.0);
                    draw();
                    assert!(r.ui.get_progress() < 0.1, "{}", r.ui.get_progress());
                }
                r.release(70.0);
                assert!(r.nothing_sent(), "{back} {drawn} {moved}");
                draw();
                assert!(r.ui.get_progress() < 0.1);
                active(true);
                // The next one counts again.
                r.press(50.0);
                r.release(50.0);
                near(r.sent(), &ItemKey::Song(1), 90_000);
                draw();
            }
            // A held key, released while another window has the focus or after that.
            for back in [false, true] {
                r.key(Key::End, true);
                active(false);
                draw();
                draw();
                assert!(r.ui.get_progress() < 0.1);
                if back {
                    active(true);
                    r.repeat(Key::End);
                    draw();
                    assert!(r.ui.get_progress() < 0.1);
                    r.key(Key::End, false);
                    assert!(r.nothing_sent());
                }
                active(true);
                r.key(Key::End, true);
                r.key(Key::End, false);
                near(r.sent(), &ItemKey::Song(1), 180_000);
                draw();
            }
        }
        assert!(r.nothing_sent());
    }

    #[test]
    fn overlapping_keys_are_one_gesture() {
        use slint::platform::Key::{End, Home, LeftArrow, RightArrow};
        let dj = ItemKey::Break("dj".into());
        let r = SeekRig::new(0);
        let _guard = r.runtime.enter();
        r.press(50.0);
        r.release(50.0);
        near(r.sent(), &ItemKey::Song(1), 90_000);
        for (first, second) in [
            (RightArrow, LeftArrow),
            (LeftArrow, RightArrow),
            (End, Home),
        ] {
            for first_up_first in [true, false] {
                for ends in 0..3 {
                    let case = format!("{first_up_first} {ends}");
                    r.dj_speaks(7_500);
                    draw();
                    let next = |at| {
                        if ends == at {
                            r.song_starts(1);
                            draw();
                        }
                    };
                    r.key(first, true);
                    next(0);
                    r.key(second, true);
                    next(1);
                    let (up, last) = if first_up_first {
                        (first, second)
                    } else {
                        (second, first)
                    };
                    r.key(up, false);
                    next(2);
                    r.repeat(last);
                    r.key(last, false);
                    // Whatever is released, it is about the break, and the engine drops it.
                    let sent = r.sent().map(|(item, _)| item);
                    assert_eq!(sent.as_ref(), Some(&dj), "{case}");
                    r.repeat(last);
                    r.key(last, false);
                    assert!(r.nothing_sent(), "{case}");
                    draw();
                }
            }
        }
        r.song_starts(1);
        draw();
        assert!(r.ui.get_progress() < 0.1);
        r.key(End, true);
        r.key(End, false);
        near(r.sent(), &ItemKey::Song(2), 120_000);
    }

    #[test]
    fn a_drag_and_a_key_together_are_one_gesture() {
        use slint::platform::Key;
        let dj = ItemKey::Break("dj".into());
        let r = SeekRig::new(0);
        let _guard = r.runtime.enter();
        for key_first in [true, false] {
            for key_up_first in [true, false] {
                let case = format!("{key_first} {key_up_first}");
                r.dj_speaks(7_500);
                draw();
                r.press(50.0);
                r.release(50.0);
                near(r.sent(), &dj, 7_500);
                draw();
                if key_first {
                    r.key(Key::RightArrow, true);
                    r.press(80.0);
                } else {
                    r.press(80.0);
                    r.key(Key::RightArrow, true);
                }
                r.song_starts(1);
                draw();
                if key_up_first {
                    r.key(Key::RightArrow, false);
                    r.release(80.0);
                } else {
                    r.release(80.0);
                    r.repeat(Key::RightArrow);
                    r.key(Key::RightArrow, false);
                }
                near(r.sent(), &dj, 12_000);
                assert!(r.nothing_sent(), "{case}");
                draw();
                assert!(r.ui.get_progress() < 0.1);
            }
        }
    }

    #[test]
    fn a_drag_ends_when_another_page_opens() {
        let r = SeekRig::new(1);
        let _guard = r.runtime.enter();
        for page in [2, 1] {
            r.press(50.0);
            r.ui.set_page(page);
            r.song_starts(1);
            draw();
            draw();
            assert!(r.ui.get_progress() < 0.1);
            r.release(50.0);
            assert!(r.nothing_sent(), "{page}");
            r.press(50.0);
            r.release(50.0);
            near(r.sent(), &ItemKey::Song(2), 60_000);
            r.song_starts(0);
            draw();
        }
    }

    #[test]
    fn a_replaced_question_is_shown_before_it_can_be_answered() {
        use i_slint_backend_testing::ElementHandle;
        use slint::platform::PointerEventButton;
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _guard = runtime.enter();
        let demo = Arc::new(crate::fake::DemoServices::new());
        let ui = window();
        let bridge = Bridge {
            ports: Arc::new(demo.ports()),
            context: Arc::default(),
            ui: ui.as_weak(),
        };
        let sent = Rc::new(RefCell::new(vec![]));
        let (answers, handler) = (sent.clone(), bridge.clone());
        let weak = ui.as_weak();
        ui.on_action(move |action, key, number| {
            answers.borrow_mut().push((key.to_string(), number));
            handler.action(&weak.unwrap(), &action, key.to_string(), number);
        });
        let sync = bridge.ports.sync.clone();
        let ask = || {
            runtime.block_on(sync.sync(SyncCommand::Connect)).unwrap();
            show_question(&ui, &sync.subscribe().borrow());
        };
        let labels = |label: &str| ElementHandle::find_by_accessible_label(&ui, label).count();
        let changed = "The data has changed since you were asked. Please choose again.";
        let click = || {
            let mut button =
                ElementHandle::find_by_accessible_label(&ui, "Keep this device's playlists");
            let button = button.next().unwrap();
            button.mock_single_click(PointerEventButton::Left);
            sent.take()
        };
        ask();
        assert_eq!(labels(changed), 0);
        // Another question replaces it while it is on the screen.
        ask();
        assert_eq!(labels(changed), 0);
        assert_eq!(click(), [("1".to_owned(), 1)], "about what was shown");
        assert_eq!(labels(changed), 1);
        assert_eq!(click(), [], "the second click of a double click");
        i_slint_backend_testing::mock_elapsed_time(Duration::from_secs(1));
        assert!(sync.subscribe().borrow().conflict, "nothing was answered");
        assert_eq!(click(), [("2".to_owned(), 1)]);
        let mut state = sync.subscribe();
        let answered = state.wait_for(|s| !s.conflict);
        show_question(&ui, &runtime.block_on(answered).unwrap());
        assert_eq!(labels("Keep this device's playlists"), 0);
    }

    /// However it came up, and at the smallest size of the window.
    #[test]
    fn a_question_about_playlists_can_be_answered_on_every_page() {
        use i_slint_backend_testing::ElementHandle;
        use slint::platform::PointerEventButton;
        let ui = window();
        ui.window().set_size(slint::LogicalSize::new(800.0, 560.0));
        let sent = Rc::new(RefCell::new(vec![]));
        let answers = sent.clone();
        ui.on_action(move |action, key, number| {
            answers
                .borrow_mut()
                .push((action.to_string(), key.to_string(), number));
        });
        let buttons = [
            "Keep server playlists",
            "Keep this device's playlists",
            "Cancel",
        ];
        let mut question = 0;
        for page in 0..4 {
            for (number, label) in (0..).zip(buttons) {
                question += 1;
                ui.set_page(page);
                show_question(
                    &ui,
                    &SyncSnapshot {
                        overwrite: true,
                        question,
                        ..SyncSnapshot::default()
                    },
                );
                // The next page is opened while it is on the screen.
                ui.set_page((page + 1) % 4);
                let find = |label| ElementHandle::find_by_accessible_label(&ui, label).next();
                assert!(
                    find("Which playlists do you want to keep?").is_some(),
                    "{page}"
                );
                let button = find(label).expect(label);
                let bottom = button.absolute_position().y + button.size().height;
                assert!(bottom <= 560.0, "{page} {label}");
                button.mock_single_click(PointerEventButton::Left);
                let answer = ("sync-resolve".to_owned(), question.to_string(), number);
                assert_eq!(sent.take(), [answer], "{page} {label}");
                show_question(&ui, &SyncSnapshot::default());
                assert_eq!(
                    ElementHandle::find_by_accessible_label(&ui, label).count(),
                    0,
                    "{page} {label}"
                );
            }
        }
    }

    #[test]
    fn dj_row_follows_then_row() {
        let tracks = songs(&["A", "B", "C", "D", "X"]);
        let keys = |current, songs_away| {
            let (mut next, _, has_rest) = queue_rows(&queue(tracks.clone(), &[0, 2], current));
            insert_dj_row(&mut next, dj(songs_away), has_rest);
            next.iter().map(|r| r.key.to_string()).collect::<Vec<_>>()
        };
        assert_eq!(keys(0, 0), ["then", "dj", "3", "5"]);
        assert_eq!(keys(0, 1), ["then", "3", "dj", "5"]);
        assert_eq!(keys(0, 9), ["then", "3", "5", "dj"]);
        assert_eq!(keys(1, 0), ["dj", "3", "5"]);
        assert_eq!(keys(1, 1), ["3", "dj", "5"]);
    }

    #[test]
    fn dj_row_stands_before_the_song_the_break_announces() {
        use ap_model::break_schedule::{BreakSchedule, ScheduleEvent, reduce_with};
        let tracks = songs(&["A", "B", "C", "D", "X", "E", "F", "Y"]);
        for current in 0..5 {
            for interval in 0..3 {
                let queue = queue(tracks.clone(), &[0, 2, 5], current);
                let on = ScheduleEvent::Enabled(true);
                let schedule = reduce_with(&BreakSchedule::default(), on, &queue, || interval);
                let away = usize::try_from(schedule.songs_away(&queue).unwrap()).unwrap();
                let (mut next, _, has_rest) = queue_rows(&queue);
                insert_dj_row(&mut next, dj(away), has_rest);
                let index = next.iter().position(|r| r.key == "dj").unwrap();
                let announced = next.get(index + 1).map(|r| r.key.to_string());
                let target = schedule.target_uid.map(|uid| uid.to_string());
                assert_eq!(announced, target, "at {current} with interval {interval}");
            }
        }
    }

    #[test]
    fn unpaired_rows_are_unchanged() {
        let today =
            |entry: &ap_model::QueueEntry, index| row(&entry.track, entry.uid.to_string(), index);
        let mut tracks = songs(&["A", "B", "A", "C", "D"]);
        tracks[1].duration_ms = None;
        let ordered = queue(tracks, &[], 2);
        let mut shuffled = QueueOps::set_shuffle(&ordered, true, &mut rand::rng());
        shuffled = QueueOps::skip(&shuffled, false).unwrap();
        for state in [QueueState::default(), ordered, shuffled] {
            let (next, history, has_rest) = queue_rows(&state);
            let expect = |entries: Vec<&ap_model::QueueEntry>| {
                (0..)
                    .zip(entries)
                    .map(|(i, e)| today(e, i))
                    .collect::<Vec<_>>()
            };
            assert_eq!(next, expect(state.upcoming().collect()));
            assert_eq!(history, expect(state.history().collect()));
            assert!(!has_rest);
        }
        let row = today(&queue(songs(&["A"]), &[], 0).entries[0], 3);
        assert_eq!(
            row,
            TrackRow {
                key: "1".into(),
                title: "A".into(),
                artist: "A artist".into(),
                album: "A album".into(),
                duration: "1:00".into(),
                source: "Jellyfin".into(),
                quality: "980 kbps • 44.1 kHz".into(),
                index: 3,
                image_url: "art-A".into(),
                block: false,
                title_start: "".into(),
                title_rest: "".into(),
            }
        );
    }

    #[test]
    fn copies_of_a_song_keep_their_own_rows() {
        // The first copy of A is paired, the second plays alone.
        let state = queue(songs(&["X", "A", "B", "A", "Y"]), &[1], 0);
        let (next, _, _) = queue_rows(&state);
        assert_eq!(
            summary(&next),
            [("2", "A → B", true), ("4", "A", false), ("5", "Y", false)]
        );
        let state = QueueOps::start_at_uid(&state, 4);
        let (next, history, has_rest) = queue_rows(&state);
        assert!(!has_rest);
        assert_eq!(summary(&next), [("5", "Y", false)]);
        assert_eq!(summary(&history), [("1", "X", false), ("2", "A → B", true)]);
    }

    #[test]
    fn row_keys_start_the_block_and_then_rows_start_nothing() {
        let state = queue(songs(&["A", "B", "X", "C", "D"]), &[0, 3], 2);
        let (next, history, _) = queue_rows(&state);
        for (row, title) in [(&next[0], "C"), (&history[0], "A")] {
            let started = QueueOps::start_at_uid(&state, row.key.parse().unwrap());
            assert_eq!(started.current().unwrap().track.title, title);
        }
        let (next, _, _) = queue_rows(&queue(songs(&["A", "B"]), &[0], 0));
        assert!(next[0].key.parse::<u64>().is_err());
    }
}

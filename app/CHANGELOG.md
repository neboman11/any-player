# App changelog

## Unreleased

- Play paired songs and chains from your Android playlists together, in order, including when shuffling or repeating. Pairs sync between devices and appear together in the queue. **Update all your synced devices before you pair songs**: an older version can remove pairs from your account.
- When playlists were changed both here and on another device since the last sync, Any Player now always asks which version to keep instead of overwriting the other one. Your answer counts once and only for the versions it asked about: if one of them changes while the question is open, Any Player asks again, and after Cancel a second click changes nothing. Until you have chosen, and after Cancel, changes from another device do not replace your playlists here without asking again. Your choice is carried out once the server can be reached, and "Keep server playlists" replaces only playlists.
- Tokens and passwords in the addresses of songs and pictures are no longer part of synced data, listening history and exported files. A picture that cannot be loaded without one is left out there, and so is an address that Any Player cannot read reliably. Older exports and synced data can still hold your Plex token: to be safe, sign out the device in your Plex account and connect Plex again.
- A song that is in the queue more than once resumes at the right place on your other devices.
- Jellyfin and Plex songs from synced or imported playlists play when their server is connected.
- The last song of a list on Spotify plays to its end before the next one starts, also after a short loss of connection, and pausing near its end is a pause. Up to the last 0.4 seconds of a song can be missing in one case: the queue, shuffle or repeat has changed or an AI DJ break was added since Any Player sent its list to Spotify, and that list would go on with a song that must not play now. When Spotify was already playing the song before Any Player took over, nothing is cut, but you can hear the beginning of such a song. A song you pick on the Spotify device keeps playing.
- A song added while the AI DJ speaks plays after the song the DJ announces, also when you switch shuffle on or off then, and a song added just before a break is no longer skipped.
- Seeking or switching the output device just as a song changes no longer brings back the old song or moves the next one. This also holds for seeking and Repeat One on Spotify, also when the same song is in the queue twice in a row. If Spotify does not tell which of the two plays, Repeat One waits for the next song.
- Dragging the position while the AI DJ speaks moves within what the DJ says. If the song or the DJ ends while you hold the slider, letting go changes nothing. Switching to another window while you hold it gives up the move.
- Songs of another library or account on the same server address no longer come from the wrong audio cache. Cached songs are loaded again once.
- Synced and imported playlists and synced queues keep the addresses of pictures and songs that work on this device, for each copy of a song its own, also when the queue or playlist was changed on another device.
- Connecting to a sync account that holds the same playlists and settings asks nothing.
- A slow audio device or list of devices no longer delays the window, pause, seek or stop. If the sound system does not answer at all, playback stops with an error after 15 seconds instead of staying silent.
- Pairs of a server that is not connected wait for it with a message instead of being skipped.
- Settings and playlists changed on another device at the same moment now both arrive.
- Importing a file that holds two versions of a playlist with "keep local" no longer fails.
- Pairs in the queue show their first song and the following songs on a line each, shortened with "…" when needed.

- Normal launch now assembles the real SQLite, keyring, provider, local/Spotify playback, library, transfer, DJ and sync services. `--demo` remains an independent offline mode.
- Startup migrates legacy state in place, restores playback paused, bounds provider restoration, and offers per-step Retry and Continue without services. Logs rotate daily with seven retained files; fatal startup errors use a native dialog.
- Artwork loads through a 100 MiB on-disk LRU; Jellyfin/Plex auth headers are attached per request and never stored in cache keys. Streams from servers marked self-signed accept invalid certificates in the local HTTP source.
- Queue artwork loads only around the visible rows, with off-thread thumbnail decoding; the compact player shows current artwork. Demo artwork is available offline.
- DJ, catalog refresh and sync start only after the window is first shown or playback is requested.
- The Now Playing album/source/quality line is hidden when nothing is playing.
- Added tray controls, close-to-tray with an initial notice and unavailable-host fallback, single-instance focus, `--minimized`, and User-origin OS media controls with track metadata and saved state on Quit.
- Library playback now delegates occurrence selection and distinct handling to the repository instead of rebuilding a separate UI queue.
- Refined native light/dark music-player layout, accessible SVG transport controls, keyboard focus rings, active navigation, rounded embedded artwork, uniform queue rows with quality and duration, playlist card grid, responsive track tables, and compact persistent playback bar.
- Kept service ports and action callbacks unchanged. Track presentation rows now include a display-only quality string.
- Added demo screenshot routes: `--demo --demo-page now-playing|playlists|playlist|union|search|settings|providers|dj`. Add `--demo-small` for the 800×560 viewport. These switches only operate in offline demo mode.
- UI smoke coverage exercises accessible icon labels and navigation at the minimum window size.
- The "sync settings didn't carry over" banner appears only after an upgrade from the legacy desktop (an unmigrated legacy database or a migrated `playback_state.json`) while no sync target is set, and stays dismissed once dismissed. Fresh installs never show it.
- Playback failures now appear as dismissible messages and notifications; Spotify startup shows a Starting indicator. Use `--demo --demo-playback-error` to preview the error presentation.
- Configuring a sync target immediately hides and permanently dismisses the legacy sync reminder.
- Track tables share one column-width model between header and rows (lead #/drag and actions columns included); headers are plain sortable column titles with a ▲/▼ indicator. Narrow tables hide Album, then Via, and fold row actions into a single "More actions" menu.
- Playlist detail: compact Back button beside the title, compact action row with Play All as the primary action, compact union source rows; banner and notification dismiss buttons are compact and right-aligned.

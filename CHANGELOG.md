# Changelog

## 0.8.7 — 2026-12-22

Built with the Spoolframe SDK crates 0.22.0, for the server's 0.22.
Older servers keep working.

- **Server restarts:** a video stopped because the server was away
  long enough to run out of what it had loaded now starts again from
  where it stopped. With 0.8.6 it started again from the beginning.
  **Try Again** after an error also starts from where it stopped.
  While a 0.22 server restarts, the app says that it is restarting,
  not that the connection was lost.
- **Albums of several discs** show each disc under its own heading, and
  play in that order. Until now their tracks were one list whose numbers
  started again with nothing to say why.
- **Settings › About** names the SDK version beside the app's, and Copy
  takes both.
- **Scrubbing:** the frames over the seek bar show again. Since 0.6.2
  the app asked for them in a way that never reached the server.

## 0.8.6 — 2026-12-14

Built with the Spoolframe SDK crates 0.21.3, for the server's 0.21.

- **Server restarts:** a video or song stopped because the server went
  away, for an update say, now starts again by itself from where it
  was once the server is back. Until now it stayed on an error until
  you started it again.
- **Player errors** say what happened in a sentence, with **Try
  Again**, which starts the item again from where it stopped. The
  technical text is folded under Details. "Buffering… 0%" no longer
  shows through the error.
- **Playlists:** a playlist opens at once, with a spinner while its
  entries load. A long playlist's first open can take the server a few
  seconds. If it cannot load, the page says so and offers Try again.

## 0.8.5 — 2026-12-14

Built with the Spoolframe SDK crates 0.21.3, for the server's 0.21.

- **Downloads played offline** resume where you left them. With the
  Clapper engine they started from the beginning.
- **Offline PIN:** turning on a profile's PIN for this device locks it
  offline at once. A locked profile's video or music does not start, and
  the player says to enter the profile's PIN.
- **Downloads:** deleting or cancelling a download always finishes, even
  if the app moves on before it is done.
- Smaller playback fixes from the SDK.

## 0.8.4 — 2026-12-13

Built with the Spoolframe SDK crates 0.21.2, for the server's 0.21.

- **Seeking:** a jump in a video that plays as it is, without
  conversion, starts playing again sooner: about 1.5 to 2 times faster
  in our tests.
- **Where you stopped:** the place you stop is kept to the second, so
  the next start resumes there. With a server before 0.21.2, a stop
  could keep an earlier place, as far back as where you started. The
  fix is on the server, so update the server too.
- **Automatic quality:** a change of quality while you watch no longer
  moves the kept place back.
- The SDK no longer writes credentials into the logs.

## 0.8.3 — 2026-12-10

Built with the Spoolframe SDK crates 0.21.1, for the server's 0.21.

- **Sound level:** the player remembers how loud you set it, with its
  volume slider or your desktop's media controls. The next video or
  song, and the next start of Spoolframe, play at that level. Before,
  every video and song started at full volume.
- **Library:** a sorted or filtered library page follows changes on the
  server, as an unsorted page does. It stayed as it was until the
  library was opened again.
- **Connections:** the post-quantum key exchange (X25519MLKEM768) comes
  with the SDK.
- Security: dependency updates from the SDK (p521/ecdsa, a yanked
  serde), iroh 1.6, rustls 0.23.48.

## 0.8.2 — 2026-12-07

Built with the Spoolframe SDK crates 0.20.2, for the server's 0.20.

- Picture subtitles (PGS, VobSub, DVB):
  - **Settings › Playback › Picture subtitles** offers the server's four
    choices: Server default; Pictures where the device draws them, else
    text; Read as text; and Show as pictures. The line under it says
    what the choice does now.
  - A 0.20 server sends picture subtitles to this app as they are, in
    the stream, where it read them as text before: no wait for OCR. All
    three engines draw them.
- Audio:
  - The audio menu lists every audio track the server has for the item,
    also while a conversion carries only one.
  - A track picked during playback is remembered for the series or the
    movie. A conversion is planned again with it where you are. A server
    before 0.20 starts the playback again with it.
- Adding a server:
  - **Add a server** takes a domain, such as `sf.example.org`, in place
    of a key and an address. It shows the server's code before it
    connects. A domain with no Spoolframe record says so.
  - When a domain names another key than the server saved from it, the
    "Server identity changed" alert shows both codes. Only Trust New
    Identity accepts the new one.
- Security: serde_json 1.0.157 (RUSTSEC-2026-0649 and -0650), which the
  SDK now requires.

## 0.8.1 — 2026-12-05

Built with the Spoolframe SDK crates 0.19.0, for the server's 0.19.

- Playback engines:
  - **Clapper** is now the engine when Settings names none. Anyone who
    chose an engine keeps it.
  - **mpv** is a third choice, beside Clapper and SpoolframeGst (the
    GStreamer engine of earlier releases). It opens a resume where it
    left off and draws a subtitle from the first frame.
  - **Settings › Playback › Playback engine** chooses one. The choice
    applies when Spoolframe next starts. The diagnostics panel names the
    engine that plays.
  - All three engines are in every build: the Flatpak, the Nix package
    and the default Cargo features.
- Starting playback:
  - **Waiting for subtitles:** after 20 s the player offers "Play without
    subtitles". After 2 minutes it plays without them by itself and says
    so. It waited without end before.
  - **Stalled starts:** a film or song whose start stops moving is
    started again once. A slow start that is still loading is left to
    load.
  - **A resume with an external subtitle** plays from where it was, and
    reads its subtitle from there.
- NVIDIA hardware decoding (NVDEC) through mpv, in the Nix package and
  the Flatpak. On Intel and AMD, mpv hands VA-API's frames to the screen
  as they are.
- NixOS: `programs.spoolframe.engines.clapper.enable` and
  `.mpv.enable` choose the engines the package builds.
- Libraries: a **Server** filter in Federated and All picks every source
  of a Spoolframe server at once.
- Fixes:
  - **Subtitles:** a subtitle switch no longer sends an episode back to
    its start; the external subtitle shows beside a file's own
    subtitles; a reload or the next film opens with its subtitle.
  - **Hangs:** picking a subtitle or a track no longer freezes the app
    or stalls the start.
  - **Diagnostics:** the audio row names the track that plays; the
    decoders listed are those of what plays.
  - **Muted after Next:** leaving a resume while it waits for its
    subtitle gives the sound back.
  - **Track menu:** it goes with its item, so a pick never lands on a
    track of the next one.
  - **Nix:** the app loads only the GStreamer plugins it was built with,
    not a second copy from the session.
  - **Telemetry:** performance spans are exported with logs off, and
    each export names the computer.

## 0.8.0 — 2026-12-03

Built with the Spoolframe SDK crates 0.19.0, for the server's 0.19.

- Libraries are faster:
  - **A scope, sort or filter change:** about 130 ms to the new content
    (it was about a second), and 25–80 ms for one seen before. A library
    opens in about 190 ms.
  - **Posters:** decoded off the main thread and kept decoded (192 MiB by
    default), and asked for only for cards near the screen. A grid builds
    only the cards its width fits, and keeps them across changes.
  - **Scopes:** a scope's first page is asked for with its filters, not
    after them. A scope seen before keeps its menus.
  - **Changes in a row:** a change overtaken by a later one, or taken back,
    is never shown, and its fetch is stopped (the server stops too).
- Seen to be loading:
  - **A change on its way:** the grid dims and a spinner turns by the count
    until it comes.
  - **Home:** rows of blank posters while it loads, not an empty page.
- Navigation:
  - **Beside the sidebar:** items, people and playlists open beside the
    sidebar; only the player and Now Playing cover the window.
  - **Breadcrumbs:** a page's header shows where it is ("Movies › Alien ›
    Sigourney Weaver"); a crumb goes back to its page.
- Settings › Connection › Library: items loaded at once (100) and artwork
  kept in memory (192 MiB), from the next start.
- Settings › This computer › Telemetry: the app's traces, metrics and, if
  asked, its log, sent over OTLP to a collector of your own. Off by
  default; the OTEL_EXPORTER_OTLP_* variables are offered, never used
  unasked.
- Fixes:
  - **Idle:** a long title in the mini player pans twice, then rests; it
    panned forever and kept the app drawing.
  - **Offline database:** the sandboxed app keeps its temporary files in
    its own cache, so the offline database opens.
  - **Leaving a library mid-change:** the next page is no longer left
    dimmed.

## 0.7.0 — 2026-11-30

Built with the Spoolframe SDK crates 0.18.2, for the server's 0.18.

- Meta libraries:
  - **The sidebar:** it lists Movies, Shows and Music, gathered from this
    server's sources. A paired server's libraries stay in their own
    group.
  - **Source filter:** Source is the first section of the Filters pane,
    one row per source with its server. Each source chosen has its own
    chip.
  - **Home | Federated | All:** the header bar picks what a library
    shows, this server's or the paired servers' too. The choice is kept
    for each library. Past Home, a paired server's posters carry its
    badge. A banner names sources that are offline.
  - **Sharing changes:** the open library follows them. A source that is
    no longer shared leaves the filters. If the whole library goes, the
    window goes to Home.
  - **Search:** it offers a scope only for the kinds of library you can
    see.
- Shows by type:
  - **Periodic (a daily or weekly show):** it lists its episodes by year,
    newest first, by the day each aired. The four newest years are tabs,
    with "Earlier…" for the rest, and "Mark year as watched" marks a
    whole year.
  - **Anime:** it switches between Seasons and Absolute order. The order
    is kept on the server for each person.
  - **Everywhere:** an episode is named as its show's type says: by date
    for a periodic show, by its number for an anime in absolute order.
    This applies on Continue watching, Next up, Resume and the episode's
    page.
- The log:
  - **Started from the desktop:** it goes to the journal, with no unit
    needed (`journalctl --user -t spoolframe-linux`). Panics and GTK and
    GStreamer warnings go there too.
  - **`SPOOLFRAME_LINUX_LOG_FILE`:** it sends the log to a file instead.
    The README lists the environment variables.
- Subtitles the server reads from the video (a Blu-ray track, with OCR):
  - **The wait:** playback waits for them, however long the server
    takes, and says "Waiting for subtitles…" meanwhile. They are on from
    the first frame.
  - **Fixed:** with hardware decoding, starting could fail, or the next
    episode could start where the last one was. "Subtitles not shown"
    came several times for subtitles that showed.
  - **"Starting playback…":** it goes when the picture comes, and the
    spinner sits above it.
- Dependencies are updated, among them qrcode 0.15.

## 0.6.4 — 2026-11-27

Built with the Spoolframe SDK crates 0.18.1, for the server's 0.18.

- Home's Recently played row comes from the server: the films, shows,
  episodes, albums, tracks and playlists played lately, newest first.
  A server older than 0.17.5 still gets "Recently played music".
- Settings, on a server's page, sets what the row shows, kept on the
  server for all your devices: music by where it was played from, each
  track, albums, or hidden; shows by show, season or episode, or
  hidden; films, or hidden.
- Each play tells the server where it was started (a playlist, an album
  or the queue), so the row shows a playlist played from as the
  playlist. The first track of a playlist says so too.
- An item page names the source of each rating: "Rotten Tomatoes 87%",
  "Rotten Tomatoes audience 85%", "IMDb 7.9".
- Pairing by QR: once the phone approves, this computer shows the
  phone's name and the fingerprint to compare, and waits for Accept or
  Not mine. If the phone leaves, or nobody answers in 2 minutes, the
  page closes and says why. Not mine tells the phone no.
- SIGTERM or Ctrl+C (a logout, `kill`) quits as closing the window does:
  the server hears that the playback stopped, and the queue is saved.
  Before, the playback stayed open on the server for 10 minutes.

## 0.6.3 — 2026-11-03

Built with the Spoolframe SDK crates 0.17.4, for the server's 0.17.

- The player's link line and Now playing's chip say LAN or internet as
  the server counts the play. They went by the address, so a WireGuard
  address, private to this computer, said LAN while the server counted
  the play as away. With a server older than 0.17.1 the address
  decides, as before.

## 0.6.2 — 2026-10-28

Built with the Spoolframe SDK crates 0.17.0, for the server's 0.17.

- A film the server converts no longer stalls into buffering over and
  over: after running dry, playback waits for 10 seconds of the stream
  (it was 4, and at 4K bitrates less than 2), and reads up to 256 MB
  ahead (it was 128).
- Devices that run the Android and Xbox apps are named and shown as
  such, among a profile's devices and on an invite's origin.
- Paired servers (federation), on a server that has the experimental
  feature on: the sidebar groups libraries by server, each with its
  name and a fold, an offline one last and greyed. A paired server's
  library pages, Home row ("New on <server>"), search results and
  posters say whose they are; an item page says who shares it, where it
  plays from and where the place is kept, and a title on both servers
  lists its copies to play from. A paired item plays straight from its
  server, or through this one when it cannot be reached directly, and
  its place is kept on this server. A portable account sees no paired
  servers. Not yet: downloading a paired item, pairing and sharing as
  an admin.
- The app's id is app.spoolframe.relm4 (it was casa.coldsteel.Spoolframe):
  the desktop file, icons, MPRIS and the Flatpak use it, and software
  centres show it as the same app. Its sign-in secrets move to the new
  id in the keyring by themselves, without a prompt.
- The SDK crates come from crates.io.
- The player's subtitle menu also lists the item's tracks that the
  stream has none of, a subtitle downloaded before among them: picking
  one starts the item again with it, as searching for it did.
- A subtitle downloaded or chosen while a converted film plays shows,
  where it said "Couldn't turn on subtitles".
- The bar's volume, Audio and subtitles, Queue and Stop are no longer
  dimmed: the volume's knob looked disabled.
- Settings › Playback has Preferred quality in place of Quality limit:
  the quality playback starts at (Auto, a bitrate, or Original, the
  default), from the next item played, with no restart. An item page's
  Quality picker starts at it, and the player's Quality menu still
  changes the one playing. The bitrate limit is gone: the server is told
  no limit, and a limit set before is forgotten.
- A library can be sorted and filtered, by what its server offers for
  it: Sort, in the library's header, orders it by title, release date,
  date added, last played, rating, audience rating, duration or size,
  either way; Filter keeps what is unwatched, in progress or watched, of
  some genres, from and until a year, of some content ratings,
  resolutions or dynamic ranges, applied as they are ticked. An active
  filter shows as chips under the library's name, each removable, with
  Clear all and how many it keeps of all ("37 of 412"); one that keeps
  nothing says so, with Clear filters. Each library keeps its choice,
  after Spoolframe restarts too: the first time it opens, a toast says
  the choice was kept, with Clear all.
- Downloads, on a server that has them: a film's or an episode's page
  gets Download, which asks for the version (Original or one of the
  server's profiles) and the tracks (all, or a choice), and shows the
  free room. Its state then shows on the page: waiting or converting on
  the server, downloading with Pause, paused with Resume, failed with
  Try again where another try can help, or downloaded with Play and
  Delete download. Downloads, in the sidebar, lists the profile's
  downloads on this computer, with the room all of them take; Settings
  › This computer › Downloads shows the profile's by server and deletes
  them. A film two profiles download is one file, kept until both delete
  it. A downloaded film or episode plays from its file, and its page's
  Play and Resume play it too, with no server needed: when none can be
  reached, Choose a server opens Downloads for the profile used last,
  with a choice of the others that have downloads here, they play, and
  what was watched is sent when the server is back. A profile whose PIN
  is asked for on this computer shows the PIN pad in place of its
  downloads; with no server the PIN is checked here, and the same PIN
  unlocks the profile once the server is back, without asking again.
  Closing the window while downloads run asks first: Keep in background
  finishes them with the window hidden, and opening Spoolframe again
  shows it; Quit stops them, and they go on from where they got to at
  the next start.
- The SDK crates are 0.14.4. A failed download offers Try again by why
  it failed: no room (its line says how much: "Needs 3.4 GB more free
  space"), a broken-off or damaged transfer, or a conversion the server
  stopped; a media file gone from the server offers only Dismiss. A
  download the server is preparing shows about how large it will be
  ("Mobile · about 2.8 GB"), and counts against that until the real
  size is known. The download picker shows each version's
  size ("38.4 GB" for Original, "about 3.6 GB" for a profile) and
  whether it is ready on the server or the server converts it first,
  and with All tracks on, the footer shows the chosen version's size. The
  server now offers only the profiles this computer plays. The app also
  lists playlist covers, subtitle sync, subtitle search and what comes up in a playlist to each
  server; a server without them shows nothing new. On an item's page, a
  playlist shared with you says whose it is ("Alice’s"), as its card
  does, where the server names the owner.
- Settings › Playback › Subtitles gets Forced subtitles (no preference,
  prefer, avoid, only) for subtitle search results, and Only SDH beside
  the other SDH choices; both are kept on the server with the rest. A
  forced result in a subtitle search says "Forced" on its line.
- Add a server looks an invite's code up before you join, on a server
  that can say: "Invite from Andrey · consumer account · expires Oct
  14", or that it expired, was used or revoked, or matches no invite,
  and then Continue stays off (Save server only is still there for a
  link). A server on this network says what it is on its row: the name
  it answers with, its release, and "Invite only" with Use invite,
  which takes the invite's code typed in as well as its link.
- Up next shows the songs a playlist plays next, in the order they play,
  on a server that says what comes up (0.13): shuffled, the shuffled
  order; with Repeat All, round to the top; with Repeat One, the song
  playing. It changes as songs play, as modes change and as the playlist
  is edited. An older server's playlist shows as before: its own order,
  or "Songs play in a shuffled order".
- Shuffle keeps its order until it is turned off: turning it on shuffles
  the whole playlist from the song playing, Repeat All plays the same
  order again, and changing Repeat or Skip watched keeps it. Turning
  shuffle on again shuffles anew, and picking a song while shuffled
  shuffles anew from that song. On a 0.13 server, changing a mode no
  longer moves past a song heard to its end.
- Playlist covers, on a server that has them: the server's picture (a
  cover someone chose, its mosaic, Liked's and All's tiles) shows on the
  Playlists cards, Pinned in the sidebar, a playlist's page, the
  playlist rows and tabs on item and show pages, and Add to playlist.
  In the editor, whoever may edit a playlist chooses a picture (JPEG,
  PNG, WebP or HEIC, up to 20 MB) through the desktop's file chooser, or
  removes the one chosen; a picture past the limits is refused before it
  is sent.
- Search for subtitles, on a server that has subtitle search: the last
  row of a film's or an episode's subtitle picker, and the player's
  subtitle menu, open a panel of what OpenSubtitles and SubDL have, in
  a language you pick: files made for this one first, each with its
  site, HI, machine-translated or AI-made, rating and downloads; ones
  removed before as bad last. It says when a site can't be reached,
  when today's downloads are used up (naming the site, and the
  time in your local clock when they come back, as the server tells it),
  and when search is off. A result
  chosen downloads as a track for everyone on the server: on the item's
  page it is then picked, and in the player it plays from where you
  are. A downloaded track says where it came from, who downloaded it
  and when, with Remove for whoever may.
- Subtitle timing, on a server that syncs subtitles: for an external
  text subtitle that plays, the player's subtitle menu shows how it is
  timed (original, syncing, synced and by how much, uncertain, or why a
  sync failed), an offset with − and + in 0.1 s steps and Reset, who set
  it and when, and Sync to this file or Sync again and Use original
  timing. The timing is the server's, for everyone: when anyone changes
  it, the subtitle is read again and shows the new timing at once,
  without restarting the film.
- Scrub-preview frames are kept in memory only, not in the artwork cache
  on disk.
- Home, the libraries, library pages, item pages and playlists show at
  once from what was read before, and are read again behind when old: a
  page changes in place when the server's answer differs. Marking
  watched, hiding, playing, liking or changing a playlist reads the
  server again, so the change shows at once.
- Movie, show and episode pages show the cast: the first six actors, each
  a round portrait (or their initials) with the part they play; a click
  opens their items. Cast comes with the server's 0.9.0.
- A show's page says when it ran: "2022", "2022–" while it is still
  airing (an episode in the last twelve months), or "2022–2025".
- An episode's page says the day it aired, or its year where the server
  does not know the day.
- The SDK crates are 0.11.0. The app now lists the features it handles
  (playlists, Liked, last viewed, sharing by name, play history) to each
  server, as the SDK no longer turns any on by itself.
- A saved server keeps only the addresses it says it answers on, and the
  path it was last reached by: an old address that another server now
  answers on is forgotten, so it no longer stops this one being reached.
- Invites are copied as https links (PX-45): Copy link and Copy invite
  text in Preferences › Invites, and the link that only finds the server,
  give `https://spoolframe.app/i#…`; the QR code keeps the spoolframe://
  one. "Add a server" says it takes either.
- Playlists (PX-40), on a server that has them; a server without them
  shows none of what follows. A Playlists item in the sidebar opens My
  playlists, Shared with me and Server-wide, with New playlist (a name,
  the kinds it holds and, for an admin, Server-wide). Changes made on
  other devices show as they happen.
- A playlist's page lists its entries with their notes (up next, watched,
  unavailable), with Continue, Play from start, Shuffle, Repeat and Skip
  watched; an entry's menu plays from it.
- Pinned playlists show in the sidebar under Pinned, in your order: pin
  one from its menu or its page, drag to reorder, right-click to unpin.
  A pin that left because the playlist was unshared or deleted says so
  once.
- Add to playlist… is on the menus of films, shows, seasons (the
  season's own More), episodes, albums, tracks and artists, and of the
  cards that have menus. Only playlists that take the item are listed;
  read-only ones and others' server-wide ones are greyed, saying why.
  New playlist… makes one with the item's kind ticked and adds the item.
  A toast says where it went, with Undo, which takes out exactly what the
  add put in (a whole season too).
- Edit, for a playlist's owner, an editor, or an admin on a server-wide
  one: drag entries to reorder and remove them. The owner also renames
  it, adds kinds it holds, lets someone it is shared with edit or stops
  sharing with them, makes it personal (or, for an admin, server-wide),
  and deletes it. Each change is sent as it is made; the name goes with
  Done. When someone else changed the same entries, it asks to reload.
- Playing a playlist goes on through it: as each entry ends, or on Next,
  the server's next entry plays (with its shuffle, repeat and skip
  watched), from where you stopped in it. At the end it says "End of
  <playlist>", and Continue starts from the top. The player, the bar and
  Now Playing say "Playing from <playlist>", and the button over the
  credits says "Next in <playlist>". Music queued by hand plays first,
  then the playlist goes on.
- Movie, episode, album and artist pages list the playlists that hold
  them: choosing one opens the playlist, and right-click plays it. On a
  show's page each playlist holding any of its episodes is a tab after
  the seasons, past a thin divider, marked with a teal playlist icon;
  choosing it opens the playlist's page over the show's, and Back
  returns to the show on the season you were on. The tabs scroll
  sideways when they do not fit. Which playlists hold an item is read
  with the page, so a change shows the next time it opens.
- Sharing by name, on a server that has it: the editor's Add someone
  opens a picker of the people the playlist can go to, searched by name
  or username, a page at a time, each with their @username (or, for a
  portable user, that they are one) and a Local or Portable badge; a
  Can edit switch picks their access. Those it is shared with show by
  name, and playlists shared with you say whose they are ("Alice’s ·
  read only") in place of "Shared with you".
- Liked and All (PX-43), on a server that has them: hearts on an
  album's track rows, on a playlist's track entries and beside the title
  in the bar while a track plays; a tap likes or un-likes at once, and
  puts it back with a word if the server refuses. An album's page has a
  heart by Play, full when every track is liked, half when some are: a
  tap on a full one un-likes the album, on any other likes the rest.
  Playlists lists Liked and All first, under Music, with their own
  tiles, and Pinned can hold them. Neither is renamed, shared or
  deleted; Liked's Edit reorders and removes; All is read-only. Add to
  playlist shows them greyed: Liked takes tracks by their hearts, and
  All has every track already.
- Play history (PX-52), on a server that keeps it: Home has a
  "Recently played music" row, the albums of the tracks played lately on
  any device, newest first. Movie and episode pages say how often they
  were played and when last ("Played 3 times · last 2 days ago"), and an
  album's track rows say it on hover. An item viewed but never played
  through says when it was last viewed, on a server that says so.
- Tracks now report where they are as they play, every 10 s as films
  and episodes do, so their plays are counted; a track still has no
  resume point and never shows in Continue watching.
- Settings › About › Open source licenses: the 471 components the client
  is built from (the Spoolframe SDK and what it pulls in, this app's own
  crates and the rest it links, the Catppuccin palette, the Lucide icons
  and the four fonts, and the Flatpak's libfido2 and libcbor),
  searched and filtered by license, each with its license text to read
  and copy. The list is made from Cargo.lock and the Flatpak manifest by
  `scripts/gen-licenses.py`; CI fails when it is out of date.

### Also in this build

- Playback, profiles, playlists and the catalog now run on the SDK's
  own logic, so the Linux app behaves as the other clients do: track
  and quality choices, the play queue, a playlist's next item, "Who's
  watching", likes and the catalog's cache are the SDK's.
- A paired server's items play through the SDK's route, and the player
  shows its link meter and uplink shares.
- A converted stream that starts late in the film, on a resume or a
  seek, shows its picture at once, and its position and resume point
  are right. It used to show no picture for minutes.
- A converted stream no longer shows -0:00 as its length.
- Settings lists saved servers at once and fills in each as it answers.
  A dead server used to hold the list for a minute.
- Library choices move into the profile's SDK store on first run, and
  the old queue file is deleted.
- The system's language is sent to the server, and Settings names it in
  track preferences.
- A feature the server lacks now shows as unavailable: the app has no
  fallbacks for older servers.
- The subtitle menu names each stream by the server's track and turns
  on the one picked; a subtitle from search used to show as "SubRip",
  and picking it could turn on another. A retimed subtitle shows from
  where playback is, and the menu no longer shifts sideways.
- An item page lists a subtitle downloaded while its player was open.
- Next shows near an episode's end when it has no credits marker: such
  an episode used to go on to the next with no Next offered.
- A wide hero keeps the faces in its backdrop, and an item page's hero
  is taller.
- Widening the window no longer opens an empty Filters pane.
- Quitting no longer panics, so the SDK and the artwork cache close
  cleanly.
- A cancelled confirmation or passkey sign-in does nothing when the
  server answers late; it used to go on and remove the passkey or
  approve the device.
- Closing the window counts every profile's downloads before it asks
  whether to stop them, and Keep in background no longer keeps the app
  open after the last download ends.
- A switched profile's download rows go at once.
- The keyring keeps a secret it has just saved; it used to remove it
  with the older copies.

## 0.6.1 — 2026-10-10

Released with the server's 0.6.1 (wire revision 14).

- Admins make, list and revoke invites in Preferences › Invites (PX-44),
  and copy a link that only finds the server.
- A Flatpak of the client, built as a bundle (`flatpak/`).
- Mocha is the default theme until another is picked.
- In a Flatpak, the app's confinement lets oo7 keep its keyring file, and
  a system gst-plugin-gtk4 (GNOME's runtime has one) is used in place of
  the linked-in one.

- The project skeleton, made with `foundry-make` from `__templates/rust`.

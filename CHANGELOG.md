# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.7] - 2026-12-21

### Added

- Every artist, album and track the server sees is one row with one id: a search hit, a discography entry, a tracklist row, a discovery suggestion, a download and a scanned file all resolve to the same entity, and every provider's identifier for it is stored in `external_ids`. Two rows that turn out to be one item are merged into the older one, and the merged-away id keeps resolving, so a client that holds it is never answered with an error.
- The server stores what the providers say: `entity_sources` keeps each instance's answer per entity and operation, and the entity's fields, credits and list relations are recomputed from the file tags and those answers. `metadata.precedence` (`tags` by default, or `plugins`) decides which side wins, and `PUT /admin/layers` reorders the providers the recomputation reads.
- Every image is the server's own: local covers and the images providers name are stored under `<data>/artwork/blobs` and scaled on demand, so a page and its pictures render with no provider request and no network at all.
- A recursive entity index: library tracks, their albums and their primary artists are indexed deeply (an artist's discography with tracklists and covers, top tracks, similar artists); other entities are indexed when someone first looks at one. `GET /api/v1/admin/index` and the `index.progress` event report it; `POST /api/v1/admin/entities/{id}/refresh` and the admin UI's "Refresh Metadata" queue one entity.
- MusicBrainz is a required plugin: the server installs it from its own binary on startup, assigns it to the catalog, metadata and artwork layers, and refuses to remove, disable or unhook it. Deezer and ListenBrainz are bundled and preselected.
- The native API gains the entity pages: `GET /artists/{id}`, `GET /artists/{id}/top-tracks`, `GET /albums/{id}`, `GET /tracks/{id}`, `GET /search`, `GET /images/{id}` and `GET /admin/index`.
- Plugin manifests may give one host its own `rateLimit`, so a service that allows one request per second can sit beside an API that tolerates more.
- An album carries an edition label, derived from the release's MusicBrainz disambiguation tag or, when that is absent, from the album's folder (`Solar Power (Deluxe Edition)` under the title `Solar Power` is `Deluxe Edition`); the scanner keeps it current and the OpenSubsonic `album` carries it as `version`, empty when the release states none.

- Music an account saves can be written into a scanned folder that account owns: `library.save_folder` is the per-account save location (empty keeps the managed library), `GET /api/v1/me/folders` lists the folders it may name, and a directory with no owner never receives a file. A like, a save, or an addition to a permanent playlist moves a file the library already holds into the folder, and a download a save triggers is imported straight there under `library.naming_template` as a `folder` media file with no managed copy kept. A track whose only file is in another account's folder is copied into the saver's folder; unsaving leaves the folder file in place, and folder files are outside eviction, demotion and delete. An unavailable folder keeps the setting, falls back to the managed library for that save, and raises a `save-folder-unavailable` notice. There is no backfill: music saved before this stays in managed storage. `AGENTS.md` invariant 2 and the matching rules in the design documents are replaced: the server now writes exactly one kind of file into a scanned folder, the one a user saves there.

- `search3` (and `search2`) order an empty-query song listing by a vendor `sort` - `title`, `added`, `played`, `artist`, `album` or `year` - and narrow it by `genre`; `getArtists` orders its index by `sort` - `name`, `added` or `played`; `GET /api/v1/library/queue` takes `sort` for its `songs` source. Each is read only with `hearthsound=1`, so a standard client's response is byte-identical to before.
- `POST /api/v1/setup/check` reports whether a setup link is still the live one
  without spending it, so the setup wizard can refuse a stale link before it
  draws its form. A wrong token answers `403 invalid-setup-token`, a server that
  already has an account answers `409 conflict`, and the check is charged to the
  caller's address exactly like a setup attempt.
- Liking, unliking, saving and unsaving publish `library.changed` to the account whose library changed (and to administrators), carrying the entity's client id and whether it was added or removed. A repeated like or a dislike of something that was never liked publishes nothing.
- An acquisition that cannot be attempted waits for a source instead of failing:
  when the acquisition layer serves no instance, or the instance it chose does
  not answer, the job returns to `queued` with `parkReason` `no-source` or
  `source-unavailable` (on the SSE event, in `/api/v1/admin/acquisitions` and in
  the vendor acquisition rows as `awaitingSource`). Nothing is written to the
  track's cooldown. The job retries by itself - at once when an instance is
  added, enabled or removed, otherwise a minute later, doubling up to an hour -
  so a like made while no downloader is configured is acquired as soon as one
  is, without a restart.
- `acquisition.attempt_timeout_secs` (default 21600, `0` disables it) bounds one
  candidate download from the moment its transfer starts. A transfer past it is
  abandoned, its backend transfer cancelled, and the next candidate tried; a
  song whose every candidate trickles fails with `timeout` and cools down as
  before.
- A download whose backend reports it failed, or no longer knows its token, has
  that candidate's transfer cancelled at the backend before the acquisition
  moves on.

- `POST /api/v1/me/password` lets a signed-in user change their own password
  with the current one; the change ends every other session and revokes all of
  the account's API keys and app passwords, while the session that made it keeps
  working. A wrong current password is 403 `wrong-password`, charged to the
  address's login budget.
- `GET /api/v1/admin/folders` answers `lastScanError`, the reason a folder's last
  scan failed or ended with a warning.
- Provider instance health is checked when an instance is created or enabled and
  periodically on the new `plugins.health_check_minutes` interval (default 15,
  `0` disables the periodic checks), through the new `plugin.health` job, which
  records exactly what the manual Check Health route records.

- `index.workers` (default 8, `1`-`16`) sets how many index walks run at once: the queue claims a row under a ten-minute lease, so several workers drain it without walking one entity twice, and the pool overlaps the provider calls a walk waits on - a MusicBrainz request, a cover download, a TheAudioDB lookup - instead of paying them one after another. `index.progress` is published at most once a second whatever the pool size, and an `index progressed` line reports the rate about once a minute.
- An album's walk answers the tracks it lists: a catalog or metadata release carries its tracklist with recordings, ISRCs and credits, so the album stores each track's own answer and the track rows only queue the artists they credit. A library scan queues an album ahead of its tracks for that reason, and a track whose album is already queued is not asked for separately. On a library of a few thousand albums this removes one provider request per track.

- Hearthsound is packaged: a `.deb` and an `.rpm` install the `hearthsound` binary with a systemd unit, a service account and a default `/etc/hearthsound/hearthsound.toml`, and `packaging/compose.yml` runs the server beside slskd as a container stack.

### Changed

- Databases created by v0.1.6 or earlier cannot be upgraded: the server refuses them at startup and asks for a fresh data directory (move the old one aside). From v0.1.7 on, every release upgrades the previous one in place.
- `search.catalog.timeout_ms` defaults to 10000 ms (was 2500), so a catalog layer with only MusicBrainz has time to answer when the MusicBrainz API is slow.
- The official plugin index is served at `https://plugins.hearthsound.app/v1/index.json`; the old `hearthsound.github.io/plugins` URL redirects there.
- The `hearthsound` binary uses mimalloc as its global allocator: release builds link musl, whose allocator is slow, and mimalloc is faster and kinder to the process's memory map.
- A page read never waits for the indexer: a view and a cover answer with what is stored, queue the walk at the front of the queue, and are re-read when `entity.updated` lands. `index.view_timeout_ms` is gone with the inline walk it bounded, and an image request no longer walks a provider on the request path.
- A page read costs no provider request while the indexer runs: the reader pool is eight connections, the writer commits with `synchronous = NORMAL` (WAL keeps a commit consistent; a power loss can lose the last few), and a walk writes its discography, its top-tracks resolution and its album tracklist in one transaction each instead of one autocommit per statement.
- An artwork walk stops at the first instance that names an image: the layer order is the preference order, so asking the instances behind it spent their rate-limit budget on a fallback no page would draw.
- A discovery instance that refuses the similar-artist question is recorded as missing instead of leaving the question open, so an artist's page completes and stops queueing itself on every read.
- Release builds embed web client 0.3.2 and bundle MusicBrainz 0.5.4 and ListenBrainz 0.2.1, the plugins whose top-track questions are now gated on a token.
- The Home page re-reads only the Discovery shelves when the indexer stores an artist or an album, and the whole page only when the library changes: Random Albums and Random Songs no longer draw a new list on every indexed item.
- The web client's Similar Artists shelf lines up with the album grid.
- An artist's top songs come from an instance that can answer: the MusicBrainz plugin asks ListenBrainz only when `listenbrainzToken` is configured, and the ListenBrainz plugin only for a linked account, so a `401` no longer appears as a warning for a question no instance was set up for.

- The plugin API is `hearthsound:plugin@0.5.0`; the host loads 0.5.0 and 0.4.0 and no longer loads 0.3.0. A catalog provider gains `lookup-album`, and album references carry their type, edition, track count and identifiers.
- A plugin manifest no longer declares an image cache policy: the server stores every image it serves.
- The web client's artist and album pages are addressed by id (`/artist/<id>`, `/album/<id>`) and read one native call each instead of resolving readable names through Subsonic.
- A search answers with stored rows only: the library first, then the first catalog instance, whose hits are resolved into rows. A catalog hit the library already holds is not repeated.
- Discovery suggestions resolve to rows and their answers are stored, so the Home shelf is served from the database.
- Subsonic `getArtist`, `getAlbum`, `getMusicDirectory`, `getSong`, `getTopSongs`, `getArtistInfo2` and `getAlbumInfo2` answer from the stored rows; a third-party client sees only its own scopes, and artist images are served by the server.

- A scanned folder that an account owns and uses as its save location is mounted read-write, so the documentation, the development compose file and the `/music` example volume now say "read-only, or read-write when owned and used for saves" instead of "read-only".

- The personal library holds the tracks of an album the account saved or liked, so saving or liking an album puts its songs in Songs and its artist in Artists; one scope helper now feeds the listings, the counts, the search and every queue.
- `log.level` covers Hearthsound's own records only; a new `log.dependencies` level (default `error`) covers every other crate, so a scan no longer drowns the log in a tag reader's warnings and `log.level = "debug"` no longer turns on third-party debug output.
- `admin update-user` validates the password and every limit before its first write, so a refused value no longer leaves the account disabled or renamed by a command that then failed.
- `admin add-folder` queues the folder's first scan, so a folder full of files is indexed without running `hearthsound scan` afterwards; with no server running the job waits in the queue for the next one.
- A refused write to a runtime setting names why: a file-pinned key says the configuration file pins it, and an environment-overridden one says the environment variable sets it.
- An environment value for a runtime setting is read as that setting's declared type, so `HEARTHSOUND__SUBSONIC__CATALOG_TITLE_SUFFIX=2` is the string `2` and a decimal or boolean verbatim instead of failing startup with "expected a string".
- A decode check during an import gives up after two minutes and fails the verification instead of holding the import (and a blocking thread) for ever.
- A scheduled job keeps its local-time rule and the DST effect is written down: a spring-forward gap means one missed run and a repeated hour means one run, and `TZ` decides the zone in a container.
- A reload after an external write is retried for up to thirty-six seconds before it is left to the next write, so a busy database no longer leaves the process serving the previous settings and provider registry until something else commits.
- The serving process holds `<data>/server.lock` for its lifetime: a command that would migrate the database refuses while a server runs, a command that needs no migration runs normally beside one, and a database migrated by a newer binary is refused instead of served.
- A host name that resolves to several addresses - `localhost` on a dual-stack host - is served on all of them, and an address that cannot be bound no longer stops the server.
- The startup scan retries the library folder listing five times over eight seconds and logs that the scan was skipped, instead of treating a failed listing as "no folders".
- Dropping a transcode kills ffmpeg at once even when it has produced no output yet, so a client that disconnects from a stalled source no longer holds a transcode slot.
- The ffmpeg concurrency cap is one explicit counter: a cap lowered while children run is reached as they finish instead of being silently exceeded, a later raise adds only the difference, and a dropped process returns its slot only after it has exited.
- A job handler that panics fails its own job permanently and leaves its worker claiming, instead of taking the worker down and holding the job until its lock expires.
- A job whose worker keeps dying is failed once its attempts are used up, instead of being reclaimed for the life of the process.
- A job's attempt count is its claim token: a worker whose lock expired can no longer complete, fail or permanently fail the attempt another worker has since reclaimed.
- Shutdown ends the event stream, cuts a response still in flight after ten seconds and reports a worker that panicked, so a client cannot hold the process open and `hearthsound serve` exits non-zero when a worker failed.
- A scrobble row a service rejected permanently is shown for a week and then swept away, so a queue nobody reads stops growing.
- A play that nothing scrobbled yet - one whose enqueue failed, or one recorded before the listener linked a service - is offered to the linked services by the next delivery pass, as long as it is less than an hour old.
- A queue whose service limits cannot be read waits five minutes instead of spending one attempt per row on a call that never happened.
- A playback session whose client went quiet for longer than its own track records the play it earned instead of dropping it, exactly as the startup recovery does.
- Liking or saving a track that has no row is refused (Subsonic error 70 for `star`) instead of storing a personal row that refers to nothing.
- A generated playlist the listener made permanent keeps its lifetime across the daily sync: the sync rewrites its contents, never its expiry, so the expiry sweep no longer deletes a playlist the listener kept.
- A scrobble a service rejects permanently - an unknown listen, a rejected token or configuration, or a plugin that failed internally - is parked at once instead of being retried for a week; the account's provider link shows it. An unavailable service or a rate limit is still retried on the backoff schedule. One unreadable queued row no longer blocks the rows behind it, and a service that refuses a whole batch has it re-submitted row by row, so only the rows it rejects are parked.
- Queuing a like, dislike or clear for the linked services runs off the request path, and each service's limits are reused for ten minutes, so a slow plugin no longer delays a like.
- One reported play suppresses one scrobble: a second submission of the same track is recorded, so a repeat or a second client is not swallowed.
- Playing a track again after the current listen already counted - repeat-one included - is a new play instead of part of the first session; a restart before the threshold continues the same session.
- The open playback session of every client is stored, so a server restart mid-track keeps the listen: a session still inside its track continues, and one whose client went quiet records the play it earned at startup.
- A generated playlist whose track suggestions the catalog cannot resolve, or cannot store, is left as it was instead of being rewritten short: a transient provider failure no longer deletes its tracks.

- Catalog artist results carry the provider's album count and a `coverArt` id for the artist picture; a library album and an online album are kept apart when their release years differ by more than one; editing a provider instance drops its cached answers; an empty chart is remembered for an hour.
- Pairing a stored album costs one title search, and the metadata and artwork layers are asked in parallel under one deadline.
- `hsAcquire` takes `retry=1` (or `true`/`yes`) and passes it to the acquisition layer, so a client's retry of a cooling-down track starts a fresh attempt instead of answering the cooled row, for a track and for an album.
- The acquisition listing names its target: `targetKind` is `track` or `album`, and an album target carries `albumTitle` and `albumArtist`, so an album acquisition is no longer drawn as an unknown track.
- `GET /api/v1/library/queue?source=songs&genre=` narrows the songs queue to one genre, compared to the stored folded name exactly as the song listing and `getSongsByGenre` compare it; every other source ignores the parameter.
- Search results promote their artists and album references into the cache, so opening a result costs no catalog call.
- A cover the catalog layers already cached is served without asking the provider again: the reference a search or a discography promoted carries the album's own image URLs, so a grid of cards spends no lookup per cover on the instance's rate limit and no longer queues the page's reads behind them. A refused cover request logs the id the client asked for and the instance separately.
- A library artist no catalog instance knows still gets its biography and portraits, and a stored artist's page lists the discography a cached listing already holds before its own catalog record was read.
- A song row's cover is served from the record the cached chart promoted, so a chart spends no provider lookup per row, and a rate-limited cover refusal is logged as a warning naming the id and the instance instead of a bare 503.
- `playlist.changed` is delivered to the playlist's owner and to administrators only, instead of every connected account.
- `hsSave`, `hsUnsave` and `hsSetFeedback` answer `bulkResult` with `{applied: [id], failed: [{id, reason}]}`: every id is applied in a transaction of its own, so one id that does not resolve (or fails to write) is reported instead of failing the whole action. A repeated like or save is applied and listed as applied, and a client that ignores the member sees the same successful answer as before.
- `reportPlayback` stores an unnamed client under `unknown`, the same name `scrobble` uses, so one client is one now-playing row instead of two.
- `savePlayQueue` and `savePlayQueueByIndex` store only the ids that resolve - an id naming a deleted track, an entity that is not a track, or a catalog track no instance answers is dropped - and the current entry follows them, so a saved queue always reads back whole. A negative `position` is refused with an error instead of being clamped to zero.
- A `scrobble` time more than thirty days in the past is refused, and one a few minutes in the future is clamped to now; a now-playing row can no longer start in the future and stay visible for decades.
- A playback rate above eight times normal speed is refused by `reportPlayback` and clamped by the session, so a wrong rate can no longer earn a play in milliseconds.
- A `playing` or `paused` report for a track other than the open session's closes that session and starts one for the reported track, so now playing and the play both name the right track.
- A generated playlist that cannot be written no longer stops the rest of that listener's playlists or the next listener's sync; the failure is logged and the listener's other playlists still refresh.
- Removing a discovery instance, or the plugin that provided it, deletes the generated playlists it produced that are still temporary, and tells each owner with `playlist.changed` `deleted`; a playlist the listener made permanent or edited is kept.
- The first edit of a generated playlist - a rename, a reorder, an added or a removed track - makes it the listener's own: it stops being temporary, loses its expiry, and is never refreshed again. Its service slot is remembered so the daily sync recognises it instead of creating a copy; a not-yet-edited playlist still reads with `hearthsound.generatedBy` and `hearthsound.expiresAt`.
- A playlist another account cannot see is reported as missing by every edit as well as by the read: `updatePlaylist`, `deletePlaylist`, `createPlaylist?playlistId=`, `hsSetPlaylistLifetime` and the native edit routes answer the same 70/404 a missing id does, and only a public playlist they can see is reported as another account's.

- Fingerprint verification now follows the verification layer: any instance in
  it verifies every download and an empty layer verifies none. The
  `acquisition.verify.fingerprint` setting was removed.
- Disabling a plugin, or removing or reordering its instances, abandons the
  download attempts those instances were serving and re-searches; with no
  source left the acquisition waits for one.
- A failed candidate's files are removed from the acquisition's staging
  directory before the next candidate starts.
- Each in-flight download is preempted at most once per attempt, so two
  concurrent play requests preempt two bulk downloads instead of the same one
  twice, and an instance's `maxConcurrent` change takes effect without swapping
  its slot pool.
- A pin now protects a `play`-imported file: when the post-import fingerprint
  check mismatches a pinned track, the file is kept, the source is quarantined
  and no background re-acquisition starts.
- An item a prefetch started and another client raised to `play` is never
  dropped when it leaves the queue.
- Fingerprint verification now follows the verification layer: any instance in
  it verifies every download and an empty layer verifies none. The
  `acquisition.verify.fingerprint` setting was removed.
- Disabling a plugin, or removing or reordering its instances, abandons the
  download attempts those instances were serving and re-searches; with no
  source left the acquisition waits for one.
- A failed candidate's files are removed from the acquisition's staging
  directory before the next candidate starts.
- Each in-flight download is preempted at most once per attempt, so two
  concurrent play requests preempt two bulk downloads instead of the same one
  twice, and an instance's `maxConcurrent` change takes effect without swapping
  its slot pool.
- A pin now protects a `play`-imported file: when the post-import fingerprint
  check mismatches a pinned track, the file is kept, the source is quarantined
  and no background re-acquisition starts.
- An item a prefetch started and another client raised to `play` is never
  dropped when it leaves the queue.
- A password is at least 8 characters long wherever it is set - setup, admin
  create, admin reset, the CLI and the self-service change - and the refusal
  names the rule. An existing shorter password keeps working until it is changed,
  because verification never applies the rule.
- Any password change revokes the account's credentials: an admin reset and a CLI
  change end every session and revoke every API key and app password, while a
  self-service change keeps the session that made it.
- Disabling or demoting the last active administrator is refused, from the API
  and from the CLI, so a server cannot lose its last way in.
- The login rate limit counts the pair of address and username instead of the
  username alone, so no stranger can lock a member out of signing in; failed API
  key checks are charged per address on `/rest` as well as on the native surface,
  and a 429 reports the real wait in `Retry-After`.
- The event stream re-checks its credential at connect and at most every five
  seconds, so a logout, a revocation, a disable or a role change ends it; an
  account holds at most 8 outstanding stream tickets.
- An unknown account or a disabled one costs the same password verification as a
  wrong password, so the timing does not reveal which usernames exist.
- The first-run setup limit counts failures against the caller's address only,
  and a setup that fails before the administrator exists gives the link back.
- The server logs one warning at startup when the secret key file resolves inside
  the data directory and `HEARTHSOUND_SECRET_KEY` is unset, and the operations
  guide states what a copy of that directory exposes.
- A `host-kv` read failure reaches a 0.4.0 plugin as an error string instead of
  a silent miss.
- A plugin whose component disagrees with its manifest's `api` is refused with
  the component's version named.
- A plugin's artist results may carry the provider's album count.
- A scan no longer removes a folder's tracks when the folder root holds nothing:
  an unmounted disk looks like an empty directory, so the scan keeps every row
  and names the reason on the folder until a scan sees content again.
- One unreadable directory, vanished entry or unresolvable link no longer fails a
  whole folder's scan; it is counted, logged and skipped, and every other folder
  is scanned whatever one folder does.
- A scan of a folder that was deleted while its job was queued ends quietly
  instead of being retried, and a malformed scan payload releases the scanner's
  status counter.
- A folder's last scan always ends with one terminal `scan.progress` event:
  `done` when it finished, with `error` when it finished with a problem, and
  `failed` when it did not finish.
- A library folder can no longer be `/`, the server's data or storage directory,
  the database file, a directory that contains one of them, or a directory inside
  them; the refusal names the protected path, from the API and from `hearthsound
  admin add-folder` alike.
- A managed file that cannot be removed now keeps its database row, so the next
  eviction retries instead of leaving a file nothing knows about.
- A folder removal and a scan's prune commit in batches of 256 files instead of
  holding the single writer connection for the whole folder, so a like or a save
  made while a large folder disappears waits for one batch.
- The external-write watcher polls `PRAGMA data_version` on its own read-only
  connection, so a poll no longer queues behind a long write transaction (and no
  write behind a poll). The server's own commits are still attributed and never
  reload it.
- The startup scan now covers every library folder, watched or not: the `watch`
  switch controls live change detection, not whether a folder is ever indexed,
  and the scan is incremental. A start that runs the identity pass skips it.
- `GET /api/v1/admin/folders/{id}/removal-impact` reports the tracks a folder
  removal would delete and, among them, the likes and playlist entries it takes
  with them, so an interface can show the loss before confirming.
- A new `library.confirm_folder_removal` setting (default `true`) says whether
  removing a music folder asks first.
- An artist is identified by its MusicBrainz id or a provider alias, and a name
  identifies an artist only when it is unambiguous: two identified acts sharing a
  name no longer absorb an untagged file, and two untagged rows of one name are
  one artist.
- An album without a release id is identified by its title, primary artist and
  year, so two years of one title are two albums; a release id is adopted by the
  id-less row of the same title, and the year and release date are written once.
- Deleting a track now also deletes its provider aliases, saves, likes and
  ratings: a schema trigger does it for every delete path, so none of them is
  left pointing at an id that no longer exists.
- A cover that cannot be scaled no longer leaves a scratch copy and a
  half-written encode in the thumbnail directory: a failed encode cleans up after
  itself, and a new cache sweeps what an earlier run left.
- A watched folder arms one watch per directory instead of one recursive watch,
  so a directory the server may not read no longer leaves the whole folder
  unwatched, and a directory created later is watched from its creation event.
- Library folders may overlap. Each file now belongs to the deepest folder that
  contains it: an outer folder's scan skips the folders inside it, and the
  duplicates an earlier scan left are pruned by that folder's next scan.
- Scans follow symlinks inside a folder, including links out of it, and skip a
  directory the walk already visited so a link cycle cannot loop. A file whose
  name is not valid UTF-8 is skipped instead of being stored lossily.
- A provider configuration `PATCH` merges instead of replacing: a field the
  request omits keeps its stored value, secrets included, `[sealed]` keeps it,
  and an explicit empty string removes a write-only field.
- A redirect to another origin no longer carries a plugin's credential headers
  (`authorization`, `proxy-authorization`, `cookie`) or its body, and a 301, 302
  or 303 rewrites the method to GET without the body.
- An IPv6 literal host is pinned as the address it names instead of failing DNS
  resolution, and the address policy also rejects IPv4-compatible, NAT64, 6to4
  and site-local IPv6 ranges.
- A busy plugin instance is no longer auto-disabled: waiting for a free store and
  a failed instantiation answer `unavailable` without counting as a trap, and the
  guest call keeps its full budget from the moment it starts.
- An instance the host auto-disables leaves its layers within one event instead
  of at the next admin write.
- A failed registry rebuild after a committed write answers `503 unavailable`
  and is retried on its own instead of leaving the registry stale.

- A denied `hsAcquire` request carries its stored reason in the Hearthsound-only
  `hearthsoundReason` error member (`quota-exceeded` or `permission-denied`) for a
  client that sent `hearthsound=1`; without the opt-in the answer is byte-identical
  to the standard refusal.
- A linked service reports its stored configuration with `[sealed]` in place of
  every write-only field, and a write that echoes the placeholder keeps the stored
  secret instead of overwriting it.
- A transcode declares no `Content-Length` and `estimateContentLength` changes
  nothing, because an encoded body's size is only known once the encoder exits; an
  encoder that fails to start is answered `500` instead of an empty `200`.
- A multi-id `scrobble` resolves every id before it records any play, so an id it
  cannot resolve leaves no play behind.
- A reported playback position past the end of its track is applied as the track's
  length, so a client that overshoots cannot inflate the play it earns.
- A known `/api/v1` path asked with a method it does not support answers `405`
  `method-not-allowed` as a problem document, instead of an empty 405 with no body.
- The provider link callback answers a sign-in page when it is opened without a
  session, so a browser is never shown a problem document for it.
- A failed provider link words the listener's problem - a rejected token, an
  incomplete configuration, a rate limit, or an unreachable service - instead of
  repeating the plugin's protocol word.
- A live event subscriber receives ids in the order they were assigned, so the
  `Last-Event-ID` it reports never skips an event.

- An artist row is identified by its MusicBrainz id, not by any identifier: a
  provider's own id says which row that provider's answer belongs to, so a row
  that holds only one is still adopted when the MusicBrainz id for its name
  arrives. Names are compared through a new `artists.match_key`, which folds the
  case, the whitespace and the hyphen and quote characters providers spell
  differently, so `alt-J` and the same name with a non-breaking hyphen are one
  name. One artist holds one MusicBrainz id, enforced by
  `external_ids_one_mb_artist` and by the library, and two artists that each hold
  a different one are never merged.
- A held entity's page is served from stored data only: the row is queued for the
  indexer at the front of the queue and answered with what is stored, and the
  page re-reads when `entity.updated` arrives. Only a remote entity - one the
  library neither stores nor lists - is walked while it is being viewed. Page
  composition and image serving read on the reader connections, and the view
  timestamp is written without the response waiting for the writer.
- The indexer walks one entity once at a time whatever asked for it: the queue's
  worker joins a viewer's walk and every caller is told how it ended. Every walk
  publishes `entity.updated`, so a failed pass renders what is stored instead of
  leaving a page on placeholders. A provider's rate limit is waited out inside
  the pass instead of abandoning it, up to three times.
- Indexing makes fewer requests: an album lookup is asked with one identifier, a
  discography listing stops on its first short page, an album queues only the
  artists that have never been indexed, an artist queues only the albums that
  have, and an album's `head` is its artwork alone. A track's credited artists
  are queued with it, because they are the artists a held page shows.
- The remote cards a held page shows are prefetched after the held work, at a
  priority below library changes: a similar artist, a remote album of a
  discography and the album of a top track are walked to their head, and every
  walk stores the bytes of the image it names. An image a provider named costs no
  request to show, and the server keeps one HTTP client per provider instance
  across reloads, so an instance's rate limiter is no longer rebuilt every time
  the registry is.
- The server's own commits no longer trigger a reload: a change seen while the
  writer is busy is held and attributed on a later poll instead of being reported
  as another connection's. A long import or index run no longer rebuilds the
  provider registry every few seconds.
- The metadata index card on the admin overview is a card like the others: the
  number of items left, a bar only while indexing runs, `N of M indexed` (or `Up
  to date`), and the failed count as a pill. Its `total` is the processed plus
  the pending items, which is what the bar is drawn against.
- The artist page lists the whole discography the server stored instead of the
  first twelve by year, and a library album of any type is listed beside the
  albums, EPs and singles rather than filtered out by its type.
- The container image points its data and storage paths at its two volumes:
  `HEARTHSOUND__PATHS__DATA=/data` and `HEARTHSOUND__PATHS__STORAGE=/storage`
  are baked into the environment, so a bare `docker run` with those volumes
  mounted persists to them. An operator moves the paths with `-e` flags rather
  than a mounted config file, because the environment outranks the file.

### Removed

- `catalog.imageCachePolicy`, and the Subsonic vendor `path`, `artistPath` and `albumPath` members.

### Fixed

- An imported file whose track number is unknown no longer starts with ` - `: the default `library.naming_template` puts the track prefix in an optional group, so a catalog hit with no track number imports as `<Artist>/<Album>/<Title>.<ext>`.
- The server no longer holds about 500 MB more memory after installing or
  upgrading a plugin. Compiling a plugin component now runs on one thread: the
  compiler's thread pool kept that memory reserved for as long as the server
  ran. An install takes a fraction of a second longer, and an installed plugin
  still loads from its precompiled artifact.
- A scan no longer fails with `UNIQUE constraint failed:
  index_queue.entity_kind, index_queue.entity_id` when it merges two entities
  that are both queued: the survivor's queue row keeps the deeper depth and the
  higher urgency, and the merge itself is one transaction, so a statement that
  fails leaves both rows as they were.
- An artist row no longer holds two MusicBrainz ids. ListenBrainz reports a
  collaboration as one entry crediting every artist, and attaching both gave one
  row another artist's biography and portrait while the albums stayed split
  between the two; a credit now names its first MusicBrainz artist only, an
  artist-info answer that names another artist is stored as missing, and the
  second id is refused with a warning.
- The Similar Artists shelf no longer waits on placeholders forever: an
  instance that failed no longer records "no similar artists" as the answer, a
  failed pass publishes `entity.updated`, and the page reads itself again when
  the stream lost events.

- The Home discovery shelves work on stored rows: Recommended Albums is the
  distinct albums of the tracks the discovery service recommends, Because You
  Listen To is the discs of the artists it calls similar, and an artist that a
  discovery service names only by a shared identifier such as its MusicBrainz id
  is given the catalog's own id when the catalog's answer names the same
  identifier, so its albums are listed.
- An artist's similar artists and stored top tracks are attached to the artist
  again: both lists were written with the rows they resolved to and read back as
  if they were provider ids, so a page indexed with a discovery or catalog
  instance kept neither.
- An artist's discography lists that artist's albums, EPs and singles, as
  decided, not the compilations, live recordings and remixes its songs also
  appear on.
- A provider that throttles a walk (MusicBrainz answers 429 or 503 when its
  average is exceeded) no longer leaves the page marked fetched with nothing
  stored: the pass stops, its queue row waits the delay the provider asked for
  and is walked again, and the page fills in when it lands.
- A file that two overlapping folders hold is indexed once, by the deepest
  folder that contains it: a folder added inside another one takes over the rows
  the outer folder indexed, so the track keeps its id, its likes, its ratings,
  its playlist entries and its plays, and the outer folder no longer removes a
  row a nested folder owns.
- A file a database already indexed twice - once per folder - keeps the older
  track, and the nested folder's next scan removes the duplicate.
- A stored provider secret is never printed by a validation error: the message
  names the field and the keyword, never the restored value or, for a plugin's
  own complaint, the secret it quoted.
- A plugin that starts marking a field `writeOnly` has the stored plaintext
  sealed on the next registry rebuild, so a plugin upgrade needs no operator
  step.
- A plugin repository with an unusable URL or minisign key is refused with
  `400 invalid-request` when it is created or changed, instead of failing at the
  next fetch.
- The reserved import-root id `staging` is refused, so a root the guest can never
  reach is not accepted.
- A stream for a track no acquisition source can serve is answered `503` with
  `Retry-After` at once, instead of holding the client's request until
  `stream.pending.max_wait_secs` runs out.
- A held stream whose acquisition parks for a source while the request is
  already waiting is answered `503` with `Retry-After` at once: a backend that
  stops answering no longer leaves the client's connection open for the rest of
  `stream.pending.max_wait_secs`.
- A tool's stdout file is created without following a symlink, and no directory
  is created outside the staging directory.
- A plugin archive may only resolve to addresses as public as the index that
  named it, so an unsigned public index cannot point a download at the server's
  own network; a local mirror keeps working.
- A plugin instance that hits the live-process cap is refused before any file is
  created, and concurrent spawns can no longer pass the cap together.

- A database created by v0.1.7 takes every later migration in place: the
  pre-baseline check reads the name of the first migration only, so a migration
  added after v0.1.7 no longer makes the server refuse the database it just
  migrated on the next start.
- The request log no longer carries the query string: the request span records
  the method and the path only, so the credentials `/rest` takes from its query
  (`p`, `apiKey`, `t`, `s`) and the SSE ticket stay out of the logs. A test
  sends every credential shape and holds the server to that.

## [0.1.6] - 2026-10-24

### Added

- An artist and an album each answer to one readable path. `hsResolve` takes
  `artist`, or `artist` and `album`, path segments and answers the entity the
  path names, or takes an entity `id` and answers its canonical path; the
  segments come from names only, so the path is the same whatever plugin
  instances the server runs and never carries a stored id or a plugin slug. Two
  acts of the same name are told apart by an ordinal suffix (`nirvana`,
  `nirvana--2`), the bare name belonging to the artist in the caller's library
  and the rest following catalog rank, and the same rule applies to albums of
  one artist. Every `hearthsound` member carries the path of its object as
  `path`, `artistPath` and `albumPath`, so a client builds a link without asking
  the server.
- An acquired file is fingerprinted with Chromaprint and checked against the
  verification layer when `acquisition.verify.fingerprint` is on. A file the
  service judges a different recording is quarantined: its source and file name
  are written to `source_blocklist` with the reason and an expiry of
  `acquisition.verify.quarantine_days` (default 30), its staged copy is removed,
  and the next candidate is tried; a plan spent entirely on such rejections gets
  one fresh search, which skips the quarantined files, before the acquisition
  fails with `verification-failed`. A `play` acquisition imports and streams the
  file first and checks it afterwards, removing a mismatching import through the
  eviction removal path, publishing the track's availability and starting a
  background acquisition. An `unknown` verdict or a provider error lets the file
  through and is logged. The storage maintenance pass deletes lapsed quarantine
  rows. Album acquisitions check every mapped file against its own track.
- The playlists a discovery service generated for a listener are imported as
  the listener's temporary playlists. The `discovery.sync` job runs every
  morning for every account linked to a discovery instance, and immediately
  when an account links one, resolves each suggested track through the catalog,
  stores the entities, and writes the playlist into the slot its owner,
  instance and service reference name, so a refresh keeps the playlist id and
  replaces its tracks. A generated playlist pins nothing and expires eight days
  after the sync unless the service names its own expiry, and
  `getPlaylists`/`getPlaylist` report the generating instance's display name as
  `hearthsound.generatedBy`.

- `hsGetRecommendedAlbums` lists the distinct albums of the account's
  recommended tracks in recommendation order, and `hsGetSimilarArtistAlbums`
  names the artist of the account's most recent play and lists the albums of
  the artists similar to it, an artist's personal-library albums before its
  catalog ones, interleaved by artist and capped by `size`. Both answer
  `AlbumID3` entries and are answered only with `hearthsound=1`.

- The Subsonic suggestion endpoints answer from the discovery layer.
  `getSimilarSongs` and `getSimilarSongs2` seed similar tracks from a song id and
  similar artists, whose popular tracks are interleaved, from an album or artist
  id; every suggestion is resolved through the catalog and rendered through the
  same local-then-catalog merge as `search3`, so a suggestion the server stores
  is served as the stored song. `getArtistInfo` and `getArtistInfo2` list
  similar artists, stored ones first and catalog ones only with
  `includeNotPresent=true`, and fill the three portrait URLs from the artwork
  layer. `getTopSongs` prefers the discovery layer and otherwise ranks a stored
  artist's songs by the server's play count, then by how many users liked the
  song, then by album order. Answers are cached for an hour per instance,
  operation, arguments and listener, an instance that cannot answer is skipped,
  and a listener's linked configuration is passed through a source the account
  linking service supplies.

- The plugin host drives plugins that report listening history, suggest music,
  verify downloads and link listener accounts. A `scrobble` plugin answers its
  batch and pacing limits and receives now-playing reports, finished listens and
  love, hate or clear feedback. A `discovery` plugin answers similar tracks and
  artists, an artist's popular tracks, a listener's recommendations and the
  playlists it generated for them. A `verification` plugin decides from a
  fingerprint whether a downloaded file is the recording the server asked for.
  Scrobble and discovery plugins may also export `account-link`, which names its
  link method, checks the configuration a listener entered, or starts and
  finishes a browser flow; it is a capability rather than a layer, so it does
  not appear in `provides`. The provider registry serves every one of these
  instances with the accessor its layer uses.
- An album request is acquired as one job when an acquisition instance can
  download the whole release. The search asks the album layer for every track
  of the release at once, carrying the MusicBrainz release group, the release
  and the UPC the library knows; a candidate folder is judged by mapping its
  files one-to-one onto the album's tracks, so a complete folder wins over a
  partial one that claims a better tier. Every mapped file is verified and
  imported against its own track, the job completes with the tracks it
  imported, and the tracks it could not import - or none at all, when no folder
  is accepted - are handed to one acquisition per track as before.

- A verified download from an import root in `link` mode is hardlinked straight
  to its managed destination instead of being copied and re-tagged, so the
  source keeps its bytes, inode and modification time and the server stores no
  second copy. A filesystem that refuses the link - the destination on another
  device, no hardlink support, a missing permission - falls back to the tagged
  copy, and the source and its directory are never modified or removed either
  way.

- An acquisition plugin can run a tool the administrator configured: the
  `host-process` import starts `yt-dlp` (or another tool the manifest lists
  under `permissions.process.tools`) inside the job's staging directory, with a
  cleared environment limited to the tool's allowlist, captured output capped at
  one mebibyte per stream, at most four processes per instance and a wall-clock
  limit of up to one hour. `tools.yt-dlp.path` names the executable and
  `tools.yt-dlp.env_allowlist` the server variables it inherits. Every process an
  acquisition started is killed when the acquisition ends.

- An image variant carries the tool: `docker build --target runtime-ytdlp .`
  adds a pinned yt-dlp, with the Deno JavaScript runtime its extractors need, to
  the runtime image and links the executable at `/usr/local/bin/yt-dlp` as well
  as `/opt/yt-dlp/bin/yt-dlp`. A plain `docker build .` still builds the runtime
  image without it, and an administrator points `tools.yt-dlp.path` at either
  path to let a yt-dlp acquisition plugin run.

- `getCoverArt` serves a local cover at the requested size. `size` selects the
  smallest of 96, 300 and 600 pixels that covers it; ffmpeg scales the stored
  image once and the result is kept under `<data>/artwork/thumbs`, so a track
  row no longer downloads a thousand-pixel picture and the second client to ask
  for a size reads a file. A request without a size, or above 600 pixels, still
  receives the bytes on disk, and an image that cannot be scaled is served
  unscaled.

- `hsGetLibraryCounts` reports how many artists, albums, songs, playlists,
  liked artists, liked albums, liked songs and uploads the library holds for the
  requesting scope and account, so a client can size the placeholders of a view
  before it has read the view. The counts apply the same membership rules as the
  listings, honour `musicFolderId`, and are emitted in both encodings under the
  `hearthsound=1` vendor flag.

- `PUT /api/v1/playlists/{id}/order` rewrites a playlist's order in one request:
  `order` lists the current zero-based positions in their new order and the
  server writes them in a single transaction, so a playlist is never read
  half-reordered. A list that is not a permutation of the playlist's positions
  is a 400 `invalid-order`, and a playlist owned by another account answers 404
  `not-found`, exactly as an edit through `updatePlaylist` does.

- `POST /api/v1/playlists/{id}/tracks` appends a whole album, playlist or
  artist to a playlist in one request. `{"source": "album:<id>"}`,
  `"playlist:<id>"` and `"artist:<id>"` are resolved through the caller's
  personal library exactly as the queue endpoint resolves them, a catalog album
  id is stored with its whole tracklist first, and the tracks are appended in
  the collection's own order. The answer reports `added` and `trackCount`, and
  `library.acquire_on_playlist_add` applies as it does to an edit through
  `updatePlaylist`.

- `search2` and `search3` attach `hearthsound.score` to every song, album and
  artist entry when the request carries `hearthsound=1`: a number from 0 to 1,
  rounded to three decimals, that says how well the result matches the query.
  An exact name scores 1, the query spelling out the artist and the name in
  either order scores 0.98, a name that continues the query after a word
  boundary scores 0.9, and a partial match stays below 0.89. The order of the
  results does not change.

- A listener can link their accounts on scrobble and discovery services:
  `GET /api/v1/me/providers` lists every service that exports `account-link`
  with the layers it serves, its link method, the form a configuration is
  entered through and the account the caller linked. `PUT
  /api/v1/me/providers/{slug}/config` validates the form against the plugin's
  user schema and stores the link after the plugin names the account, while
  `POST /api/v1/me/providers/{slug}/link` starts a browser flow whose callback
  carries a single-use, ten-minute state and lands on the account menu with
  `linked` or `linkError`. `DELETE /api/v1/me/providers/{slug}/link` removes
  the link. The stored configuration and account name are one envelope sealed
  with the server's secret key, and the plugin is handed the opened
  configuration with the listener's lowercase hyphenated id on every call.

- Plays, now-playing reports and likes, dislikes and clears are scrobbled to
  the services a listener linked. Every scrobble is written to a durable outbox
  first and delivered by a worker and a `scrobble.deliver` job that runs every
  minute, so a service that is down, slow or rate limiting loses nothing:
  listens are batched up to the service's maximum, calls to one service keep
  its minimum interval, a failed attempt is retried after one, five and thirty
  minutes, two hours and then twelve, a rate-limited answer waits for the delay
  the service asked for without counting an attempt, and a row that keeps
  failing is given up on after seven days. A now-playing report is replaced by
  the next one and dropped once it is ten minutes old.

### Changed

- Plugins build against `hearthsound:plugin@0.3.0`: the host loads that API
  version and refuses a component built for an earlier one, and a manifest may
  now name up to eight process tools under `permissions.process.tools`, each a
  lowercase name resolved through a `tools.<name>.path` setting.

- The server bundles Deezer 0.3.1, MusicBrainz 0.3.0 and slskd 0.2.0, the
  releases built for that API. slskd 0.2.0 also offers whole album folders to
  album acquisitions, and Deezer 0.3.1 stays within Deezer's request quota.

- Release builds embed web client 0.2.1: Connected Services in the account
  menu, Home shelves for recommendations and generated playlists that each
  appear as soon as their own data arrives, playlist reordering, adding a whole
  album to a playlist, relevance-ranked top search results, album and artist
  links on every queued song, covers that show at once when already loaded,
  and a broken cover that keeps its placeholder instead of being retried.

- A plugin that an earlier release left waiting for approval is granted the
  permissions its stored manifest requests and enabled when the database
  upgrades.

- Installing a plugin grants the permissions its manifest requests and enables
  it: `POST /api/v1/admin/plugins`, `POST /api/v1/admin/plugins/upload` and
  `hearthsound plugins install` no longer leave it pending approval, and the
  plugin list reports `disabled`, `enabled` or `upgrade-pending-approval` as
  its state. `POST /api/v1/admin/plugins/{id}/approve` and
  `hearthsound plugins approve` now only apply an upgrade that requests new
  permissions, and answer a conflict when none is staged.

- The installed plugin view no longer carries the `approved` flag: every
  installed plugin is granted its permissions, so the flag no longer told an
  administrator anything they could act on.

- An upgrade of an installed plugin is held for review only when it widens
  what the installed version may do: a new host, a higher body or key-value
  quota, import roots it did not have, a new process tool, or a raised
  resource limit. A version that drops or reorders hosts, lowers a quota or
  removes a tool switches in immediately, and the CLI prints the permissions
  that need review.

- `plugins.confirm_install` is a new registered setting, on by default, that
  says whether the client asks an administrator to confirm a plugin install
  with its permissions first.

- An installed plugin's view carries `upgrade`: the version staged for review
  with everything it asks for and the permissions it adds.

- The provider registry is rebuilt after an automatic plugin update installs
  something, so the running server serves the updated plugin without a
  restart.

- The available-plugin listing carries `permissions`: what the offered version
  asks for, with risk labels, so an administrator can see it before installing.

- `POST /api/v1/admin/plugins/inspect` reads an uploaded `.hsplugin` and
  answers its id, name, version, API, layers and requested permissions without
  installing it, so a client can show what an archive asks for before an
  administrator commits to it. It is gated by `plugins.allow_sideload` like the
  upload route.

- `plugins.auto_update` is on by default: a new install applies the plugin
  updates its checks find, and an update that widens the installed permission
  set is still held for review.

- An image URL whose host refused it is not asked again for ten minutes. An
  image host that throttles a burst of cover requests refuses the rest of the
  burst too, so a grid of a hundred cards now costs one refusal per image
  instead of one per visit. A network error or a timeout is not remembered:
  this server's own rate limiter produces those.

- `getArtist`, `getAlbumList2` and `getAlbumList` read an album's tracks
  without their preferred files, which none of those listings projected, and
  read a few albums at a time instead of one after another. An album also reads
  its own row once for its whole tracklist instead of once per track, so an
  artist with twenty albums answers with a fraction of the reads it used to
  make.

- The server-wide browse view belongs to administrators. `getMusicFolders`
  lists folder 2, and `getUser` and `getUsers` report it, only for an
  administrator; everyone else reads an empty server view from `getArtists`,
  `getAlbumList2` and a search naming `musicFolderId=2`, and their search and
  default scope stay on their personal library. An administrator's server view
  holds every stored track, including evictable cache.

- `GET /api/v1/system/info` reports `features.serverBrowse` as a boolean that
  says whether the caller may browse the server view, instead of the name of
  a setting's value.

- `GET /api/v1/library/queue` items carry `albumId` and `artistId`, so a client
  can open the album or the primary artist of any queued song from every
  source, not only from a library listing.

- `GET /api/v1/me/providers` reports the scrobbles waiting for each linked
  service (`pendingScrobbles`), the ones the outbox gave up on
  (`failedScrobbles`) and the most recent delivery error (`lastError`), and
  `DELETE /api/v1/me/providers/{slug}/link` also deletes the listens and
  feedback still queued for the listener on that service.

### Removed

- `privacy.server_browse` is gone, because the view it decided is an
  administrator's now. A configuration file that still pins the key fails to
  start with `unknown setting`, and the upgrade deletes the stored value.

### Fixed

- A search lists a stored artist or album once. A catalog result whose name is
  the stored row's name - an artist of the same folded name, or an album of the
  same title credited to the same artist - is left out of `search3` unless an
  alias already says the two are one entity, so a server with a catalog layer
  shows one Radiohead instead of two.
- A catalog album or song view shows a recording the server already stores as
  the stored track. A scanned file without an ISRC now matches by MusicBrainz
  recording id or by the same normalized title, display artist and album within
  three seconds, and materializing a catalog id, streaming it or adding it to a
  playlist reuses that row instead of creating a duplicate and acquiring a
  second file.

- A browse id any response handed out opens. `getArtist`, `getAlbum`, `getSong`
  and `getMusicDirectory` resolve a stored entity through the scopes a search
  uses for the caller, and an entity outside every scope is answered from the
  catalog view of its provider alias instead of failing with error 70.

- The recommendation shelves spend far less catalog quota. Only as many
  suggestions are resolved as the requested number of distinct albums needs,
  a resolved suggestion is remembered for an hour, an album reference that
  already carries its artist no longer triggers a second catalog lookup, and
  the similar-artist list stops once its shelf is full.

- `getCoverArt` treats an image host's `403`, `404` and `410` as a missing
  picture instead of a transient failure, so a provider that describes an image
  it cannot deliver no longer answers `503` and the next source is tried. A
  catalog track without an album image no longer hands out a `coverArt` id that
  cannot resolve.

- An artist page lists the albums whose tracks credit the artist. A provider
  can name a track's album with an empty artist list, which left the album row
  uncredited even though its track credited the artist; an artist's album list
  now also follows the credits of the album's tracks, the album takes the
  track's credits when its reference carries none, and an album already stored
  without credits gains them the next time it is materialized.

- The recommended-albums shelf resolves at most as many suggestions as albums
  it was asked for, remembers each resolved suggestion for a day instead of an
  hour, and is warmed by the discovery sync that already runs when an account
  links a service, so the first Home read of a throttled catalog no longer
  waits on an unbounded search fallthrough.

### Security

- Updated tokio to 1.54.1 and ctutils to 0.4.5, fixing RUSTSEC-2026-0386 and
  RUSTSEC-2026-0385.

## [0.1.5] - 2026-10-22

### Added

- `GET /api/v1/library/queue` answers a whole collection for the player:
  `source=songs`, `liked`, `uploads`, `playlist:<id>`, `album:<id>`,
  `artist:<id>` or `artist-top:<id>`, every item in the collection's own order
  and in the library row's shape. `from=<track id>` names the start and comes
  back as `startIndex`; an unknown source is a 400 `unknown-source` problem, a
  missing playlist, album or artist a 404 `not-found`, and a `from` outside the
  source a 404 `not-in-source`. The read is scoped to the caller's personal
  library, so another account's private playlist or folder content never
  appears.

- The server serves a web client out of `web.root` when it is set. The server
  root answers the client's entry document to a request that accepts HTML and
  keeps answering the JSON status object to every other request; a path the
  client's own router owns falls back to the entry document, and a hashed asset
  below `_app/immutable/` is served with its content type and a one-year cache
  life. A `web.root` that does not name a directory is a startup error.

- Release builds embed the first-party web client. `web-client.lock` pins the
  client release (version, download URL and SHA-256), and
  `cargo xtask fetch-web-client` downloads it, verifies the digest, refuses an
  archive entry that is absolute or climbs out with `..`, and extracts it into
  `target/web-client/`, which the server crate embeds at compile time. Without
  `web.root` the server serves the embedded client; its files carry an `ETag`
  and a matching `If-None-Match` is answered with 304. A build without a
  fetched client serves none, as before. The container image fetches the
  pinned client before it builds.

- Playlist objects carry a `hearthsound` member when `hearthsound=1` is sent:
  whether the playlist is temporary and, for a temporary one, when it expires.
  The member is on the playlist objects of `getPlaylists`, `getPlaylist` and
  `createPlaylist`; without the flag those responses are unchanged.

- `GET /api/v1/uploads` lists the audio files the caller uploaded, newest
  first, one cursor page at a time. Every entry names the track and its album
  by the client ids the Subsonic endpoints accept, with the artist, the album
  title, the length and when the upload was added.

- The plugin views report a plugin's own name, the configuration form its
  manifest declares for the server scope, and whether it is one of the plugins
  the server ships with. The available listing marks the same pinned plugins,
  so a client can preselect them.

- A server whose users table is empty logs the URL of a one-time setup link at
  startup. `GET /api/v1/setup` reports whether the setup is still open, and
  `POST /api/v1/setup` accepts the link's token once, creates the first
  administrator, and answers the same sign-in the sign-in route answers. The
  token is compared in constant time, a failed attempt counts against the login
  rate limit, and the link stops working as soon as it is used.

- The session cookie carries `Secure` only when the request arrived over
  HTTPS, which is when `server.base_url` is an `https://` URL or when a
  trusted proxy reports `https` in `X-Forwarded-Proto`. A LAN deployment over
  plain HTTP can sign in, and signing out clears the cookie with the same
  attributes it was stored with.

- The `/rest` surface accepts the web session cookie in place of a credential
  parameter. An envelope call must echo the session's CSRF token in
  `X-Hearthsound-CSRF`; a media endpoint is accepted without one, unless the
  browser marks the request cross-site. A credential parameter still wins when
  both arrive.

- The native API's OpenAPI document is committed at
  `crates/api-native/openapi.json` and regenerated with `cargo xtask openapi`.
  A test fails when the committed document no longer matches the routes the
  crate describes.

- The admin settings listing reports a setting's unit. `unit` is `bytes` on
  `storage.cache.max_bytes`, `storage.cache.min_free_bytes` and
  `uploads.max_file_bytes`, and null on every setting whose value carries no
  unit.

- The admin settings listing reports the values a string or string-list
  setting accepts in `allowed`, in the registry's order, and an empty list
  when any text is accepted.

- Administrators can delete accounts and music folders.
  `DELETE /api/v1/admin/users/{id}` removes an account with its sessions, keys,
  feedback, ratings, playlists and quota; a folder it owned becomes generic and
  the files it uploaded keep their rows without an uploader. An administrator
  cannot delete their own account. `DELETE /api/v1/admin/folders/{id}` removes
  a folder's file records and the tracks only it held, exactly as a scan prunes
  a file the folder lost, and stops its watcher; nothing inside the folder on
  disk is touched.

- New usernames follow one rule: 3 to 32 characters of ASCII letters, digits,
  `.`, `_` and `-`, starting and ending with a letter or a digit. A refused
  name is an `invalid-request` problem that names the broken rule.

### Changed

- The descriptions of `storage.cache.max_bytes`,
  `storage.cache.min_free_bytes` and `uploads.max_file_bytes` no longer end in
  `in bytes`; the unit travels in the listing's `unit` member instead.

- The storage report's `filesystem` member is replaced by `filesystems`: one
  entry per distinct filesystem behind the storage root and each scanned
  folder, so the space of a music library on its own disk is counted.

- `getAlbumList2` with `highest`, `frequent`, `recent` or `starred` lists only
  the albums that carry the activity: the ones the account rated, played or
  liked.

### Fixed

- Creating the first administrator with a username that breaks the name rule
  is refused with `invalid-request` before the one-time setup link is spent,
  instead of answering `internal` after the link is gone.

- A watched library folder no longer rescans itself forever. The watcher acted
  on every event its engine reported, including the opens a scan produces:
  inotify subscribes to `IN_OPEN`, so walking a folder and probing its files
  looked like changes. Every finished scan requested the next one, so
  `library_folders.last_scan_at` kept moving, a `library.scan` job was always
  queued or running, and the admin folder row never settled on a finished
  scan. The watcher now acts only on events that create, modify or remove an
  entry.

- Scanning a large watched folder no longer wedges the database writer. The job
  runner extended a running job's claim inside the same loop that drove the
  handler, so an extension that waited for the single write connection stopped
  the handler that held it from being polled: its transaction stayed open, every
  other write queued behind it, and scans, sign-ins and admin writes failed with
  the pool's acquire timeout. The claim is now extended from a task of its own,
  which leaves the handler running while the extension waits.

- The acquisition scheduler no longer burns a core while the queue is empty. A
  sweep that found nothing to claim released its worker slot with a wake-up,
  which left `Notify` holding a permit, so the loop woke itself and swept again
  without ever sleeping. An empty sweep now releases the slot silently; the wake
  that follows a finished acquisition is unchanged.

- A request carries the address of the connection it arrived on, so the login
  rate limit is keyed on the client's address and `server.trusted_proxies`
  decides whether an `X-Forwarded-For` header names the client. Previously
  every request looked like it came from an unknown address.

### Security

- Updated wasmtime, wasmtime-wasi and wasmtime-wasi-io to 49.0.4,
  rustls-webpki to 0.103.16, and webpki-root-certs and webpki-roots to 1.0.10,
  fixing RUSTSEC-2026-0378, RUSTSEC-2026-0379, RUSTSEC-2026-0381,
  RUSTSEC-2026-0382 and RUSTSEC-2026-0383.

## [0.1.4] - 2026-10-18

### Added

- A server event stream at `GET /api/v1/events` that replays missed events from
  `Last-Event-ID`. It accepts a bearer key, a session cookie, or a single-use
  ticket from `POST /api/v1/events/ticket` for clients that cannot set headers.
  A client whose missed events have left the replay window is told to refetch
  its state over REST with a `system.notice` frame instead of silently missing
  them.

- The Subsonic `getOpenSubsonicExtensions` response advertises the `hearthsound`
  vendor extension at version 1.

- Subsonic responses carry a `hearthsound` member on tracks, albums and artists
  when `hearthsound=1` is sent, reporting availability, library membership,
  dislike state, origin and, for tracks, the active acquisition and file quality.
  Without the flag a response is byte-identical to the standard one.

- Freshly installed plugins wait for approval before they can be enabled:
  approving records the requested permissions and enables the plugin, and
  enabling a pending plugin is refused. Approval, enabling, disabling and
  removal publish a plugin status event to administrators.

- A newer version of an installed plugin that requests a permission the
  installed version does not hold waits for approval: the installed version
  keeps serving until the upgrade is approved, approving it prunes the old
  version's files, and declining it discards the staged version. A plugin can
  hold one staged upgrade at a time, and removing the plugin removes whatever is
  staged for it.

- `hsGetAvailability` answers what the server knows about the tracks and albums a
  client names over the `hearthsound` vendor extension: each entity's
  availability state, whether the requesting account's personal library holds it,
  and the acquisition in flight for a track.

- `hsAcquire` asks the acquisition layer for the tracks and albums a client names
  over the `hearthsound` vendor extension, at the priority the request carries,
  and answers the acquisition each request produced or attached to.

- `hsGetAcquisitions` lists the acquisitions a client's account requested over the
  `hearthsound` vendor extension - every account's for an administrator - and
  `hsCancelAcquisition` ends one, idempotently.

- `hsSetQueue` takes the queue a client is playing over the `hearthsound` vendor
  extension and prefetches its next items, so the look-ahead follows the client's
  own order instead of an inferred one.

- `hsSave` and `hsUnsave` add tracks, albums and artists to a personal library
  or remove them over the `hearthsound` vendor extension, keeping the
  personal-library pin in step: a saved album pins its member tracks, and
  removing a save releases them unless a like, a playlist or an upload still
  holds them. `hsSetFeedback` records a like, which is the `star` operation
  including the acquisition a save performs, a dislike, which replaces a like
  and pins nothing, or neither.

- Playlists carry a lifetime. `hsSetPlaylistLifetime` converts an owned playlist
  between temporary and permanent: a temporary playlist pins none of its tracks,
  so they stay evictable, and converting it to permanent pins them. A temporary
  playlist whose expiry has passed is deleted, with its entries, by a sweep every
  fifteen minutes.

- `hsGetServerInfo` reports what the server can do over the `hearthsound` vendor
  extension: the pending mode of a stream, whether catalog search is on, whether
  an acquisition provider is enabled, the enabled provider instances of every
  layer, and the vendor features the server implements.

- The `plugins` command manages the whole plugin lifecycle. `install` records an
  archive as pending approval and prints the permissions it requests with their
  risk labels and the command that approves it; `approve` grants them or applies
  a staged upgrade; `enable` and `disable` switch an approved plugin;
  `decline-upgrade` discards a staged upgrade; `remove` deletes a plugin with the
  rows and files that went with it; and `list` reports each plugin's state, its
  requested permissions, and the version waiting for approval.

- The `plugins` command installs from indexes as well as from files, and
  administers the repositories it installs from. `plugins install --source index
  <PLUGIN-ID>` installs the official index's version and falls back to the
  repositories an administrator registered when that index does not offer the
  plugin, and `plugins install --source url <PLUGIN-ID> --url <INDEX-URL>`
  registers a third-party index on the way in, which
  `plugins.allow_third_party_repositories` gates; both install the plugin as
  pending approval and print what the file install prints. `plugins available`
  reports each plugin the reachable indexes offer with its version, its layers
  and whether it is installed, and prints the sources it could not read instead
  of failing. `plugins repositories add`, `list` and `remove` administer the
  repository rows from the command line.

- The server reads plugin indexes. It downloads an index document and its
  minisign signature, verifies the signature against the key the repository is
  known by, and rejects the official index when its signature is missing or does
  not verify; a third-party repository without a configured key is accepted
  unsigned and its plugins are reported as unverified. The official index URL
  and public key are built into the server, and the version offered for a plugin
  is the newest one that targets the plugin API this server hosts; an entry with
  no compatible version is listed with the reason it cannot be installed here.

- The plugin repositories an administrator adds are stored, listed, changed and
  removed: each keeps its index URL, the name to show for it, the minisign
  public key its index is signed with, whether it is queried, and the time and
  error of its last fetch. A URL identifies one repository, and client ids gain
  the `pr_` prefix for repositories.

- Plugins install from an index: the installer resolves the official index, a
  repository an administrator registered, or a repository URL it registers on
  the way in (which `plugins.allow_third_party_repositories` gates), picks the
  requested or newest compatible version, and verifies the archive's size and
  SHA-256 against the index entry before recording the plugin as pending
  approval. A download that fails or does not match the index leaves no row and
  no file behind, and listing the available plugins reports the sources that
  could not be read rather than failing.

- The server checks for plugin updates in the background. An hourly job looks
  for a newer version of every installed plugin in the index it came from - the
  official index for official and bundled plugins, their own repository for
  plugins installed from one, and nothing for a sideloaded file - reads each
  index once per check, and skips the check until `plugins.update_check_hours`
  have passed since the last completed one, which a value of zero turns off
  entirely. With `plugins.auto_update` on it installs every update it finds; an
  upgrade that requests a permission the installed version does not hold is
  staged for approval instead, and what the last check found stays available to
  the administrative views.

- The native admin API administers the plugin platform. `GET`/`POST
  /api/v1/admin/plugins` list the installed plugins and install one from the
  official index, a registered repository or a repository URL that is registered
  on the way in; `POST /api/v1/admin/plugins/upload` takes a `.hsplugin` file when
  `plugins.allow_sideload` is on; `GET /api/v1/admin/plugins/available` lists what
  the reachable indexes offer and reports the sources that could not be read.
  `GET`/`DELETE /api/v1/admin/plugins/{id}` read and remove a plugin, and
  approve, enable, disable and decline-upgrade steer its lifecycle, rebuilding
  the provider registry before the answer is sent. Each plugin is reported with
  its state, source, requested permissions and their risk labels, whether it is
  approved, and the version the last update check found; the plugin problems
  answer `signature-invalid`, `integrity-failed`, `index-unavailable`,
  `invalid-plugin`, `sideload-disabled` and `repositories-disabled`.

- The native admin API manages the plugin repositories an administrator trusts.
  `GET`/`POST /api/v1/admin/plugin-repositories` list them and register one,
  which `plugins.allow_third_party_repositories` gates and which refuses a URL
  that is registered already with a `conflict`;
  `PATCH`/`DELETE /api/v1/admin/plugin-repositories/{id}` change the name, the
  minisign public key and whether the repository is queried, or remove it. Each
  repository reports whether its index is verified against a configured public
  key, and the time and error of its last fetch.

- The native admin API administers the provider instances and the layers they
  serve. `GET`/`POST /api/v1/admin/providers` list them and configure one from an
  installed plugin; `GET`/`PATCH`/`DELETE /api/v1/admin/providers/{slug}` read,
  change and remove one; `GET /api/v1/admin/providers/{slug}/health` runs the
  plugin's own health probe, records its outcome on the instance and reports it.
  `GET /api/v1/admin/layers` lists every layer this server drives with the
  instances assigned to it, and `PUT /api/v1/admin/layers/{layer}` replaces one
  layer's ordered instances. Every write rebuilds the provider registry before
  it answers, so a change is in service by the time the response is sent, and a
  plugin or a configuration the server cannot use answers the new
  `invalid-provider` and `invalid-layer` problems.

### Changed

- Server events are addressed to an audience: acquisition progress and upload
  updates reach only the user they belong to, scan and plugin status reach
  administrators, and everything else stays visible to every connection. The
  wire shape of each event is unchanged.
- Acquisition progress is announced on a steady heartbeat: a running download
  publishes its latest progress at least every two seconds, state, priority,
  instance and failure changes are published at once, and percentage-only
  changes are published at most once per two-second window.
- An instance configuration round-trips through the view it is read from: a
  write-only field that echoes the sealed placeholder back keeps the secret the
  instance stores - which the plugin is handed in the clear - instead of storing
  the placeholder as the secret, and a placeholder nothing is stored for is
  refused.

## [0.1.3] - 2026-10-17

### Added

- Managed files follow their pins: a file of a pinned track is moved into
  `<storage>/library` and a file of an unpinned track into `<storage>/cache`, or
  removed with its row when `storage.unpin_action` is `delete`. The path inside
  the root is kept and a name something else holds moves to the next collision
  suffix, the directories a move emptied are removed, and the `track.availability`
  change the move implies is published.
- The schema gains the `sessions` and `user_quotas` tables: opaque web session
  tokens stored as their hash, and the per-user daily acquisition quotas.
- Accounts can be created with an explicit permission set instead of the
  `users.default_permissions` copy, and changed afterwards: display name, admin
  flag and permissions, password, and the disabled state.
- Each account can carry a daily acquisition quota, a number of acquisitions
  and a number of bytes, stored as one `user_quotas` row and unlimited when the
  row or a column is absent.
- Web sessions are issued and resolved: a client is handed an opaque token
  stored only as its hash plus a CSRF token, and the session carries a fixed
  lifetime, survives nothing after its account is disabled, and is revoked one
  at a time or all at once. Signing in with an account password is rate limited
  per address and username, and an API key is accepted as a bearer credential.
- `admin create-user` takes `--permissions`, `--acquisitions-per-day` and
  `--acquisition-bytes-per-day`, and `admin list-users` and `admin update-user`
  list and change an account's name, permissions, quota, password and enabled
  state.
- Acquisition admission refuses a request over the requester's daily quota: the
  rolling 24 hours of acquisitions the user started and the bytes of the files
  they produced are counted before anything is written, while attaching to an
  acquisition that is already running stays free. A denied request says whether
  the permission or the quota was the reason, and a stream answers 403 for
  either.
- `getUsers` lists every account for an administrator, and the four Subsonic
  calls that write an account answer error 50 with a link to how accounts are
  managed here.
- Unpinned cache files are evicted under pressure: in `storage.cache.eviction`
  order (`lru`, `lfu` or `fifo`) while the cache is over
  `storage.cache.max_bytes` or its filesystem has less than
  `storage.cache.min_free_bytes` free, and regardless of pressure once older
  than `storage.cache.max_age_days`. Library files, folder files and pinned
  tracks are never touched, an evicted track becomes `remote`, and a usage
  report counts the files and bytes of each storage class.
- `storage.autopin.play_count` pins a track once its recorded plays over every
  user reach the threshold, with the `policy` pin reason, and releases that pin
  again when the threshold rises above the plays or is set to zero.
- Storage maintenance runs in the background: a like, an unlike, a playlist
  edit, a recorded play, an imported file, a settings change or a write from
  the command line wakes it within a second, and a `storage.maintain` job runs
  it every 15 minutes besides, so a pin change reaches the filesystem without
  a manual step.
- Liking a track or an album that is not stored acquires it
  (`library.acquire_on_save`): its tracks are requested at priority `queue`
  under the user's permission and quota, and because the like pins them they
  are imported into `<storage>/library`. A user who may not acquire still
  records the like.
- Adding a track that is not stored to a playlist acquires it
  (`library.acquire_on_playlist_add`) the same way, through `createPlaylist`
  and `updatePlaylist`.
- `subsonic.rating_one_is_dislike` makes `setRating` with a rating of 1 record
  a dislike as well, unless the user likes the entity, and any other rating
  clears that dislike again.
- Uploaded files are ingested into the uploader's library: each audio file is
  indexed from its own tags like a scanned file, stored under
  `<storage>/library` by `library.naming_template`, recorded with the uploader
  and pinned through their personal library, so it is permanent and streamable
  by everyone while only the uploader's library gains it. Client ids gain the
  `ak`, `ap`, `lf` and `up` prefixes for API keys, app passwords, library
  folders and uploads.
- The native JSON API under `/api/v1`, described by an OpenAPI document at
  `/api/v1/openapi.json`: requests authenticate with an API key as
  `Authorization: Bearer` or with a web session cookie plus the
  `X-Hearthsound-CSRF` header on unsafe methods, every error is an RFC 9457
  problem document with a stable `code`, lists page by cursor, and
  `GET /api/v1/system/info` reports the version, the enabled features and the
  instances of every layer.
- Web sessions over the native API: `POST /api/v1/auth/login` checks the
  account password and sets an `HttpOnly`, `Secure`, `SameSite=Lax` session
  cookie that lives `auth.session_ttl_days`, `GET /api/v1/auth/session` answers
  who a request is with its CSRF token, and `POST /api/v1/auth/logout` ends the
  session.
- `/api/v1/me/api-keys` and `/api/v1/me/app-passwords` list, create and revoke
  the caller's API keys and app passwords; a secret is answered once, at
  creation, and a key created here works as `apiKey=` on `/rest` too.
- `/api/v1/me/settings` lists the settings a user may override with the
  caller's value and where it comes from, and changes or clears overrides in a
  batch that is checked as a whole before anything is written.
- `/api/v1/admin/users` pages through the accounts by username and creates,
  reads and changes them: display name, password, administrator flag,
  permissions, daily acquisition quota, and the disabled state, which also
  ends the account's web sessions. Administrators cannot remove their own
  administrator flag or disable themselves.
- `/api/v1/admin/folders` lists, adds and changes the scanned library folders
  and queues a scan of one: adding a folder requires exactly one of an
  `owner`, whose library the folder's content joins, or `generic: true`, and
  the association, the name and the watch flag can be changed later.
- `/api/v1/admin/settings` lists every registered server setting with its value,
  default, the layer that supplies it and whether a file or environment variable
  pins it, and changes a batch of settings, `null` removing a stored value. A
  batch that names a pinned key is refused with a `conflict` problem naming the
  keys, and nothing in it is written.
- `/api/v1/admin/acquisitions` lists the acquisition ledger across every user,
  with `state=active`, `recent` or `all`, and `POST .../{id}/cancel` and
  `POST .../{id}/retry` steer one: a retry starts a new attempt for the same
  track, admitted like any request and charged to the administrator who asked,
  and an attempt that already ended cannot be cancelled again.
- `/api/v1/admin/storage` reports the files and bytes under the library, cache
  and folder roots, the pinned tracks, the free space under the cache root and
  the storage policy, and `POST /api/v1/admin/storage/evict` runs one
  maintenance pass now (autopin, relocation, then eviction) and answers what
  it changed.
- `POST /api/v1/uploads` accepts one or more audio files as `multipart/form-data`
  from an account with the upload permission while `uploads.enabled` is on. Each
  file is staged, then moved into the library as a track of the uploader's
  library; a file the library cannot index fails its own entry with
  `unsupported-media` and the others still land. Progress is published as
  `upload.updated` events, and a file over `uploads.max_file_bytes` ends the
  request with `too-large`.

### Changed

- `search2` and `search3` without a `musicFolderId` search the personal library
  first and then the rest of the server, as far as `privacy.server_browse`
  shows it, so stored content a user has not adopted is still found by
  searching; a `musicFolderId` keeps a search to that folder.
- The trusted proxy list that decides a request's client address lives in
  `hearthsound-auth`, so every HTTP surface attributes a request, and charges
  its login rate limit, the same way.

## [0.1.2] - 2026-10-16

### Changed

- The plugin host provides `hearthsound:plugin@0.2.0`, the release that adds the
  artwork provider and artist info to the plugin interface.
- Metadata plugins can be asked for an artist's biography and links through
  `MetadataProvider::artist_info`.
- Artwork plugins are hosted: an instance whose plugin provides `artwork` gets
  an `ArtworkProvider` that answers the images it knows for an album or an
  artist, and the test support ships an artwork fixture.
- Cover art is looked for in the artwork layer first, under
  `artwork.timeout_ms`, with the answers and the fetched images cached, and an
  entity no artwork instance knows still falls back to the instance that issued
  it.
- A stored entity with no local art is served from the artwork layer, and a
  stored artist is asked of the layer before its own albums are walked.
- Artist information is looked for in the metadata layer, in the order the
  administrator set, under `metadata.artist_info.timeout_ms`, with both answers
  and misses cached.
- `getArtistInfo` and `getArtistInfo2` answer an artist's biography, links, and
  identifiers, and `getAlbumInfo` and `getAlbumInfo2` answer an album's.

### Added

- A full-stack checklist test drives a real server through the client
  checklist: both logins, browsing, playback with a range and a transcode, the
  personal data a user changes, the reports a player sends, and the
  administration endpoints.
- The bundled plugins are pinned to deezer 0.2.0, musicbrainz 0.2.0, and slskd
  0.1.1, which are the releases built against the plugin interface 0.2.0.

- Project license, contributing guide, security policy, and changelog.
- Cargo workspace with the `hearthsound-core` crate: layer and entity kind enums,
  the shared provider error, and provider instance slugs.
- Catalog provider records and the lifecycle and catalog provider traits.
- Settings registry with environment, config file, and default precedence.
- SQLite database layer with a writer pool, a reader pool, and pre-migration
  backups.
- `hearthsound` binary that reports its version.
- `xtask` maintenance binary with a `sync-wit` command that copies the
  WebAssembly interface files from the plugin SDK and verifies them.
- The `hearthsound:plugin@0.1.0` WebAssembly interface files, synced from the
  plugin SDK.
- Fixture plugins and the `xtask fixtures` command that packs them into
  `.hsplugin` archives.
- Plugin manifest parsing and validation.
- Installation and validation of `.hsplugin` archives, keeping a precompiled
  component for fast loading.
- Plugin instance state with a sandboxed WASI context, deny-by-default host
  imports, and a rate limited log sink.
- Catalog plugins callable through the `CatalogProvider` trait, using pooled
  stores with per-call deadlines and automatic disabling after repeated traps.
- Initial database schema covering accounts, settings, library folders, the
  music catalog, media files and retention, playlists, acquisitions, plugins,
  jobs, caches, and a shared full-text search index kept in step by triggers.
- `PRAGMA data_version` watching, notifying the running server when another
  connection such as a CLI command writes to the database.
- The client id codec: UUIDv7 generation, materialized `<prefix>_<26 character
  Crockford base32>` ids for entities, and `x_<slug>_<kind>_<payload>` ids for
  catalog entities, both parsed by one entry point that dispatches on the form.
- Availability, acquisition state with its transition table, acquisition
  priority, failure reason, pin reason, granularity, quality tier, import mode,
  and storage class literals, each serialized as its exact wire string.
- Metadata and acquisition provider records mirroring the plugin interfaces,
  the `MetadataProvider` and `AcquisitionProvider` traits, and the per-job
  staging context acquisition calls carry.
- The server event vocabulary covering every event type of the API, serialized
  with its exact type string and camelCase payload, and the event bus that
  sequences events, broadcasts them, and replays the last thousand to a
  reconnecting subscriber.
- Bootstrap configuration: typed server, path, database, log, secret, and web
  keys loaded from an optional TOML file and `HEARTHSOUND__` environment
  variables, with `<data>` substitution, the XDG data directory default, and
  the derived data and storage directories.
- The runtime settings reference: every library, storage, acquisition, prefetch,
  stream, search, Subsonic, privacy, plugin, upload, user, and auth setting with
  its default, its constraint, a typed key, and a flag marking the two settings
  a user may override.
- Runtime settings stored in the `settings` table, resolved as environment,
  config file, database, then default, with a shared service that rejects
  file-pinned and environment-overridden keys and notifies subscribers when the
  resolved snapshot changes.
- The AES-256-GCM secret box and the secret key file, read from
  `HEARTHSOUND_SECRET_KEY` or created on first use with 32 random bytes and
  owner-only permissions.
- The `hearthsound-acquire` crate with candidate normalization, the file name
  and parent directory heuristics that recover Soulseek tags, and the weighted
  match score with its duration reject window and its alternate-version
  qualifier penalty.
- Quality tier assignment from a candidate file's format, bitrate, bit depth
  and sample rate, including the V0 boundary for VBR MP3, and the
  `lossless-preferred` and `compact` quality profiles with their preference
  order, minimum tier and cutoff tier.
- ETA-based candidate selection: the download estimate from size, source speed
  and queue length, the interactive and background ordering rules, the attempt
  list cap, and the `no-candidates` and `no-acceptable-quality` outcomes.
- The persistent job queue on the `jobs` table: enqueue, a single-statement
  claim of the most urgent due job that also reclaims jobs whose worker died,
  lock heartbeats, completion, retry with a fixed backoff schedule, a dead
  state that keeps the last error, cancellation, and listing by state.
- The job runner: per-kind async handlers, concurrent workers that wake on a
  local enqueue and poll otherwise, a heartbeat that extends a long handler's
  claim, retries driven by the queue's policy, an immediate failure for a kind
  with no handler, and a shutdown that waits for in-flight handlers.
- The cron scheduler on the `schedules` table: system and per-user schedules
  with a cron expression, a payload, and a persisted next fire time; an
  idempotent upsert keyed by owner and kind; fire times computed in server-local
  time; and a tick loop that enqueues the schedules that are due, advances them
  in the same transaction, and skips the runs missed during downtime.
- User accounts: Argon2id password hashing on the blocking pool, case-insensitive
  unique usernames, display names, the admin flag, permission flags defaulted
  from `users.default_permissions`, lookup by id or username, disabling, and
  listing, plus per-user setting overrides that reject unknown, server-only, or
  badly typed keys.
- API keys: `hs_` plus the lowercase base32 encoding of 32 random bytes, stored
  as their SHA-256 hash with a short prefix, resolved to their owner with
  malformed, unknown, revoked, and disabled-account keys failing alike, and
  revocable per key.
- App passwords: 20 characters drawn from a 32-symbol typeable alphabet, sealed
  at rest with the AES-256-GCM secret box, listed and revoked per app password,
  and opened for Subsonic credential verification.
- Subsonic credential resolution: API keys, plain and `enc:` hex app passwords,
  and `u`/`t`/`s` token authentication resolved into a principal that names the
  user, the permissions, and the credential used, with the account password
  accepted only when `subsonic.allow_account_password` enables it, the typed
  Subsonic error codes 10, 40, 41, 42, 43, and 44, the app-password help URL,
  and a login rate limit keyed by address and username.
- Generated audio fixtures: the test-support crate synthesizes FLAC, MP3 (CBR and
  VBR), Ogg Vorbis, Opus, M4A AAC, WAV, and WavPack files of a chosen duration,
  sample rate, bit depth, and channel count with ffmpeg, tags them with lofty
  including multi-valued artists and an embedded generated cover, and exposes
  them through a builder that writes into a directory or a temporary directory.
- The `hearthsound-media` crate with file probing: container, codec, losslessly
  encoded or not, bitrate, sample rate, bit depth, channel count, duration, the
  full tag set, and whether the file carries embedded art, plus embedded picture
  extraction and a full-decode verification that uses symphonia and falls back
  to an ffmpeg decode for the codecs symphonia lacks.
- Writing the import tag set into audio files: title, artists, album, album
  artist, track and disc numbers with totals, date, genres, ISRC, the Picard
  MusicBrainz identifiers, the ReplayGain values, and the
  `HEARTHSOUND_ACQUIRED_VIA` marker, each into the key its container uses
  (Vorbis comments, ID3v2 `TXXX`, MP4 freeform atoms, or APE items), with
  optional cover embedding and a sidecar cover writer.
- An ffmpeg process runner: one shared concurrency budget that can be resized
  when `stream.max_concurrent_transcodes` changes, argument vectors passed
  straight to `tokio::process` without a shell, standard error forwarded to the
  debug log, and children killed when their handle is dropped. Verification
  decodes now run through the same budget.
- Streaming transcodes: mp3 through `libmp3lame`, Opus in Ogg through
  `libopus`, and AAC as ADTS, with a `maxBitRate` cap, a start offset, packet
  flushing so the first bytes arrive immediately, an encoded-length estimate for
  `estimateContentLength`, a bounded queue so a stalled client cannot grow a
  buffer, and a failure reported on the stream rather than as a truncated body.
- The `host-http` import: outbound requests through an instance's approved host
  allowlist with literal, wildcard and `$config:` entries, a public-address
  policy enforced on the addresses the connection uses, request timeouts
  clamped to the call deadline, re-checked redirects, a streaming response body
  cap, a default User-Agent, and a per-instance rate limiter.
- The `host-kv` import backed by the `plugin_kv` table: per-instance reads and
  writes with a 256 KiB per-value cap, an approved total quota that fails a
  write instead of evicting, read-time TTL expiry, and a sweep the server
  schedules to reclaim expired rows.
- The `host-files` import for acquisition plugins: reads and directory listings
  under the import roots an instance grants plus the call's staging root, with
  absolute paths, `..` components and symlinks escaping a root refused by
  canonicalizing the path and checking containment.
- Fixture plugins for the metadata and acquisition provider worlds, and one
  whose catalog search performs an outbound `host-http` request, all built from
  plugin SDK 0.1.1 by `cargo xtask fixtures`; the metadata fixture resolves
  recordings from a configured table and the acquisition fixture simulates a
  downloader through `host-kv` and `host-files`, with scenarios for empty
  searches, download failures, stalled progress and unknown tokens.
- Metadata and acquisition plugins callable through the `MetadataProvider` and
  `AcquisitionProvider` traits, with host bindings for every provider world
  sharing one linker and one instance state, one store pool generic over the
  world it drives, and each acquisition call carrying its job's staging root.
- The `hearthsound-activity` crate: play recording in the `plays` table and a
  scrobble entry point that discards a now-playing report and records a
  submission unless the latest stream session for that user and track delivered
  no song audio. A bounded in-memory stream-session registry keeps the latest
  session per user and track, taking its answer either from a flag a served
  stream sets as it writes bytes or from a probe.
- `bundled-plugins.lock`, pinning the released first-party plugin archives, and
  the `xtask fetch-plugins` command that downloads each pinned archive and
  verifies its SHA-256 before writing it.
- Multi-stage `Dockerfile` for the server image: the binary built with the
  pinned toolchain against the offline query data, then a `debian:trixie-slim`
  runtime image carrying ffmpeg, ca-certificates, curl, the fetched plugin
  archives, and a non-root `hearthsound` user with `/data` and `/storage`.
- Development compose stack under `dev/`: the server image built from this
  repository, a config file with the container bootstrap paths, and the
  gitignored runtime directories the stack mounts, including an imports folder
  an acquisition backend run alongside it can download into.
- The `hearthsound-api-subsonic` crate with the Subsonic response envelope: one
  ordered value model rendered to both JSON and XML, the fixed envelope fields,
  the error member with its optional `helpUrl`, and format selection with XML
  as the protocol default.
- Authentication for the `/rest` surface: query string and form post
  parameters, credentials resolved into a principal with the errors the base
  protocol defines, a trusted-proxy list deciding which client address a
  forwarding header is believed from, and two extractors so a binary endpoint
  answers a failed check with an HTTP status code instead of an error envelope.
  Endpoints are registered at both `/rest/<name>` and `/rest/<name>.view`, and
  an endpoint this server does not implement answers error 70.
- The first Subsonic endpoints: `ping`, `getLicense`,
  `getOpenSubsonicExtensions` with the `apiKeyAuthentication` and `formPost`
  extensions, `tokenInfo`, and `getMusicFolders` with the personal library and
  the server browse folder, each snapshot tested in both encodings.
- The plugin, provider instance and layer assignment repositories, and the
  provider registry built from them: each layer holds the enabled instances in
  the order the administrator assigned, exposes the plugin id and version, the
  manifest, the import roots and the matching provider trait object, and reuses
  one compiled component per plugin version across rebuilds.
- Configuring a provider instance: the slug is validated and must be free, the
  plugin must be enabled, the server-scoped configuration is validated against
  the plugin's JSON Schema with its defaults applied and its `writeOnly` fields
  sealed with the secret box, the import roots must be existing directories, and
  the plugin's `lifecycle.validate-config` decides whether the configuration is
  stored at all; installing a plugin records its manifest, hash and permissions
  as approved and returns the requested permissions with their risk labels.
- Instances are disabled in the database and reported through a `plugin.status`
  event when a plugin traps five times in ten minutes, and every plugin host
  publishes on one `EventBus` a composition root can replace.
- Catalog artwork fetched on behalf of an instance: the host performs the
  request through the same client, and therefore the same allowlist, address
  policy, redirect re-checks, timeout and body cap, that `host-http` enforces
  for the plugin, and returns the status, content type and bytes together with
  the instance's `catalog.imageCachePolicy` so the caller decides whether to
  store them.
- The `hearthsound-library` crate with the repository for the tables it owns:
  artists deduped by MusicBrainz id and otherwise by case-insensitive name,
  albums deduped by MusicBrainz release id and otherwise by folded title with
  their primary artist, ordered album and track credits, case-folded genres,
  tracks with their credits and genres, media files with the one preferred file
  per track chosen by storage class (permanent managed, then folder, then
  evictable cache), and library folders added by their canonical path with an
  optional owner. Every write takes a connection or transaction so a caller can
  keep several writes atomic, and the pool-level facade offers the same
  operations one short transaction each.
- The library scanner: a walk that recognises audio extensions and never
  follows a symbolic link, probes each file with the media crate outside any
  write transaction, and indexes its tags into artists, albums, tracks, and
  folder media files in short write transactions. A rescan skips files whose
  size and modification time match, refreshes a file whose probe columns
  changed, removes the rows of files that vanished (deleting a locally created
  track that lost its last file, demoting a catalog track to remote), records
  the scan time, pins the tracks of an owned folder with the `folder` reason in
  the same transaction, and publishes `scan.progress` and `library.changed`
  events. A `library.scan` job handler runs a folder or the whole scan set, and
  a cover art lookup reads a track's preferred file for an embedded picture or
  a sidecar image beside it.
- The import path template: parsing and rendering `library.naming_template` with
  the `album_artist`, `album`, `year`, `disc_prefix`, `track`, `title`, and
  `ext` tokens, `:NN` zero padding, `[...]` optional groups dropped when any
  token inside them is empty, and a `disc_prefix` that only appears on a
  multi-disc release. Every rendered component is sanitized for the filesystem
  (reserved and control characters become `_`, trailing dots and spaces are
  trimmed, the component is capped at 200 bytes without splitting a UTF-8
  sequence, Windows device names are prefixed with `_`), empty components are
  dropped, and a component that would be `..` is rejected.
- Track retention kept in step with pin changes: adding and removing a pin
  reason on a track inside the caller's transaction, maintaining `pinned`, the
  `pin_reasons` JSON array and `updated_at`, and moving the availability of a
  managed file between `local` and `cached` while a folder or managed permanent
  file stays `local` and an acquiring track is left alone. Changing a library
  folder's owner re-pins or unpins every track of the folder in one transaction,
  and a helper answers whether a track is pinned so an import lands under
  `<storage>/library` when it is and under `<storage>/cache` when it is not.
- The browse and search queries over the personal and server scopes: the
  personal library as the union of saved and uploaded tracks, likes, permanent
  playlists, and folder-owned content, with albums and artists following by
  containment; the server scope as everything stored, permanent content only,
  or nothing per `privacy.server_browse`. The queries return an artist index
  with album counts, artist and album details, album lists ordered newest,
  alphabetically, or at random with a size and offset, a local full-text search
  over the shared index with a sanitized prefix query per entity kind, a track
  view ready for the Subsonic projection (album, artists, genres, and the
  preferred file's suffix, content type, size, bitrate, duration, and relative
  path), the preferred file's absolute path, and a last-accessed touch.
- The browse endpoints of the Subsonic surface: `getArtists`, an artist index
  grouped by the first letter of the article-stripped sort name and reporting
  the `The El La Los Las Le Les` ignored articles; `getArtist`, one artist with
  its albums; `getAlbum`, one album with its songs; `getSong`, one song; and
  `getAlbumList2`, the albums in scope ordered `newest`, `alphabeticalByName`,
  or `random` with a size capped at 500 and an offset. An explicit
  `musicFolderId` selects the personal library (`1`) or the server-wide view
  (`2`, empty while `privacy.server_browse` is disabled), and a request without
  one follows the user's `subsonic.default_scope` override. The projections
  emit every base protocol field plus the OpenSubsonic additions with an empty
  or default value when the server has none, name the album as `coverArt` when
  the track's file carries embedded art and the track itself otherwise, and a
  malformed, unknown, out-of-scope, or catalog id is answered with error 70.
- The server composition root: a `hearthsound-server` crate that creates the
  data and storage directory trees, opens and migrates the database, loads the
  runtime settings and the secret key, and builds the event bus, the credential
  resolver, the plugin host and provider registry, the ffmpeg runner capped by
  `stream.max_concurrent_transcodes`, the library scanner, the job queue with
  the scan and plugin key-value sweep handlers, the scheduler with an hourly
  sweep schedule, and the activity service.
- The surfaces the composition root mounts itself: `/healthz`, `/readyz`
  reported against the schema version the bundled migrations bring a database
  to, and the JSON status object `GET /` answers while there is no web client,
  with request tracing and a graceful shutdown that stops the listener, the job
  runner, and the scheduler on `SIGINT` or `SIGTERM`.
- The schema version accessor on the database layer, reporting the migration
  version a database file is actually at.
- The external-change worker of the running server: it polls `PRAGMA
  data_version`, and a commit made by another connection reloads the runtime
  settings, rebuilds the provider registry from the plugin tables, and
  reapplies the settings the services cache, so a command-line change such as a
  new layer assignment takes effect within about a second without a restart.
- The `serve`, `migrate`, and `scan` commands of the `hearthsound` binary: a
  global `--config <file>` with the rest of the bootstrap keys from the
  environment, logging at `log.level` in text or JSON per `log.format`, a
  migration report naming the version the database started at, moved to, and,
  when one was needed, the backup it wrote, and a scan that indexes one folder
  (by id or by path) or every folder and prints the counts per folder.
- The `admin` commands: `create-user` with a password prompted twice on the
  terminal or read from standard input and the login name defaulting to `admin`
  for `--admin`, `create-api-key` and `create-app-password` printing the new
  secret exactly once with a warning that it cannot be shown again, and
  `add-folder` with exactly one of `--owner <user>` and `--generic`, applying the
  association through the library layer so the folder's tracks are pinned to its
  owner in the same transaction as the ownership column.
- The `plugins`, `providers`, and `layers` commands: `plugins install <file>
  [--bundled]` installs an archive, records the manifest's requested permissions
  as the approved set, enables the plugin, and prints its id, version, api,
  provided layers, and each permission with its risk label, `plugins list` lists
  what is installed, `providers add --plugin <id> --slug <s> --plugin-config
  <json> [--display-name <n>] [--import-root <id>=<path>:<mode>]` validates,
  seals, and stores an instance (printing the plugin's own problems when it
  rejects the configuration) and `providers list` lists the instances, and
  `layers set <layer> <slug>...` replaces a layer's ordered instances while
  `layers list` shows every layer.
- The `settings` commands: `settings get <key>` and `settings list` print each
  setting's effective value, the layer it came from, its built-in default, and
  whether the config file pins it, `settings set <key> <value>` parses the value
  as the registry declares the key's kind and refuses a key the config file pins
  or an environment variable overrides with the reason it cannot take a stored
  value, and `settings unset <key>` removes the stored value and reports what the
  key falls back to.
- The `hearthsound-catalog` crate with the catalog service: lookup by catalog id
  routed to the instance that issued it, artist albums and top tracks, ISRC
  lookup, and search that asks the primary catalog instance under
  `search.catalog.timeout_ms`, falls back to a later instance only when it errors
  or times out, never merges two instances' results, caps results at
  `search.catalog.max_results`, and returns nothing when
  `search.catalog.enabled` is false. Every result carries its
  `x_<slug>_<kind>_<payload>` id, and provider failures map to typed not-found,
  unavailable, rate-limited (with the retry delay), unauthorized, invalid
  configuration, and internal errors.
- A two-level cache of catalog provider responses: an in-memory tier and the
  `catalog_cache` table, both keyed by provider instance and a canonical request
  key so two instances never share an answer. Search answers are cached for five
  minutes (`SEARCH_CACHE_TTL`) and entity lookups for six hours
  (`ENTITY_CACHE_TTL`), a stale row is ignored rather than served, failures are
  never cached, a row whose stored JSON no longer decodes is a miss, and
  `sweep_expired_cache` deletes rows whose lifetime ran out.
- Deduplication of catalog results against local ones: a catalog track is
  dropped and reported with the stored track's id when it matches a local hit by
  ISRC, when an alias in `external_ids` already resolves it (the provider's
  `p:<slug>` id or a stored `isrc`), or when its normalized title and artist
  match a local track within three seconds of duration
  (`DURATION_TOLERANCE_MS`). Albums and artists are reported when they are
  already materialized but never dropped, and the alias lookups run once per
  instance and entity kind through the `external_ids` table.
- `search3` on the Subsonic surface: the local full-text matches first, then
  the catalog layer's matches appended when `search.catalog.enabled` and the
  local count of a kind is below its requested `artistCount`, `albumCount`, or
  `songCount` (each with its offset, and each search bounded by
  `search.catalog.timeout_ms` and capped by `search.catalog.max_results`).
  Catalog results are deduplicated against the local hits, so a catalog entity
  the server already stores is represented by its stored row. A catalog artist,
  album, or song is projected with its `x_<slug>_<kind>_<payload>` id, the
  pending stream format, the `subsonic.catalog_title_suffix` title, and a
  synthetic `catalog/<slug>/<id>` path; an empty query lists the local library
  instead, and a catalog failure or timeout never fails the search. The `/rest`
  state carries the catalog layer and the activity service, and
  `hearthsound-library` gains a scope-filtered track listing for the empty
  query.
- Browsing a catalog entity by its `x_` id through `getSong`, `getAlbum`, and
  `getArtist`: the entity is answered from the catalog layer without storing
  anything, projected with the same catalog rules as a `search3` result, with an
  album carrying its `x_`-id songs and an artist its `x_`-id albums. An id the
  catalog does not have, or one of another kind, is Subsonic error 70, and an
  instance that cannot answer is a generic error naming it.
- `scrobble` on the Subsonic surface: each `id` is recorded as a play through
  the activity service, honoring its "no song audio delivered" guard, while a
  `submission=false` now-playing report is accepted and discarded. Only a
  stored track is recorded; an `x_` catalog id is accepted and discarded.
- Materialization of catalog entities through the `external_ids` aliases: a
  catalog track, album or artist that no row describes is fetched from its
  issuing instance and stored through the library crate's own writers with
  origin `catalog` and availability `remote`, recording the provider id
  (`p:<slug>`) and every canonical identifier the entity carries (ISRC, UPC,
  MusicBrainz ids) in the same transaction, so the original `x_` id keeps
  resolving and two providers that know one recording agree on one row. A
  recording the server already stores is reused by its ISRC, an album is stored
  with all of its tracks in track order or not at all, and `provider_aliases`
  and `entity_by_alias` read the alias table back, so a caller can reach the
  instance that issued an entity and the row an identifier names. `ArtistInput`
  gained an `origin` so a catalog artist is not written as a local one.
- Identity resolution through the metadata layer: a track's recording is resolved
  by ISRC or by a recording hint, following the layer policy (the first instance
  whose best match scores at least `IDENTITY_MATCH_THRESHOLD`, otherwise the
  best score across instances, never a merge of two instances' answers), cached
  in `catalog_cache` per metadata instance and request for `ENTITY_CACHE_TTL`.
  `resolve_track_identity` applies the answer in one short transaction: the
  track's `mb_recording_id` through the library's `set_track_mb_recording_id`,
  and the `mb-recording`, `mb-release`, `mb-release-group` and `mb-artist`
  aliases of the canonical identifiers it learned.
- Catalog cover art served through the issuing instance: a catalog id, or a
  stored entity whose `p:<slug>` alias names the instance that issued it,
  resolves to the images its provider describes, the smallest one at least as
  large as the requested size is fetched through the instance's HTTP grant
  (`ProviderRegistry::fetch_image`), and an instance whose manifest declares
  `catalog.imageCachePolicy: cache` has the bytes written under `<data>/artwork/`
  and indexed in `artwork_cache` while one that declares `no-store` is proxied
  without writing anything. A row whose file is gone is a miss rather than a
  failure, and the result carries the image's MIME type and bytes.
- `/rest/stream`: a stored track's preferred file is served with the HTTP
  semantics a seeking client needs - `Accept-Ranges`, a single `Range` answered
  with `206` and `Content-Range`, an unsatisfiable range answered with `416`, a
  strong `ETag` and `Last-Modified`, `If-None-Match`, `If-Modified-Since` and
  `If-Range`, `HEAD`, and the container's content type - and never a Subsonic
  envelope. Serving bytes registers a stream session whose audio-delivered flag
  the first body frame sets and records the file's last access on a detached
  write; an id that names no track, a catalog id, or a track with no file yet is
  answered with `404` through the documented pending extension point.
- `/rest/stream` transcodes: `format=mp3`, `format=opus`, and `format=aac`
  encode the stored file through ffmpeg, a `maxBitRate` below the file's own
  bitrate caps the output (mp3 when no format is named), `timeOffset` starts the
  stream that far in, and `estimateContentLength` answers with an estimated
  `Content-Length` instead of a chunked body. A transcode carries no validators
  and no ranges (`Accept-Ranges: none`), an unknown format is a bad request, and
  a request the stored file already satisfies - no format, `format=raw`, a cap
  the file fits, or the file's own format - is served straight from disk.
- The `getCoverArt` endpoint, answering with image bytes instead of an envelope:
  a stored track is served the embedded picture of its preferred file or a
  sidecar image beside it, a stored album and artist the first of their tracks
  that has one, and an entity with no image of its own but a `p:<slug>` alias,
  or a plain `x_` catalog id, the image its issuing instance describes, proxied
  under that instance's HTTP grant and image cache policy, so a `no-store`
  instance's bytes are never written to the artwork cache. Every image carries
  its content type, its length, a strong `ETag` and a `Cache-Control` (`no-store`
  for an instance that forbids caching), an `If-None-Match` naming the tag is
  answered with 304, `size` is handed to the catalog image choice while local
  images are served unscaled, and a refusal is a real HTTP status - 400, 401,
  404, 500, or 503 with `Retry-After` - never a failure envelope.
- `scrobble` resolving a catalog track id through the provider aliases: an `x_`
  id whose entity the catalog layer materialized records the play of the stored
  row it resolves to, while an entity that was never materialized is still
  accepted and discarded.
- Acquisition request intake and the acquisition ledger: `hearthsound-acquire`
  owns the `acquisitions` and `acquisition_log` tables and gains an
  `AcquisitionOrchestrator` that admits one active acquisition per track,
  raises an existing job's priority when a more urgent request joins it,
  refuses a track that is cooling down and a requester without the permission,
  fans an album request out into one request per album track, creates the
  acquisition's staging directory, marks the track `acquiring`, and publishes
  `acquisition.updated` and `track.availability`. A waiter follows a job
  through a `tokio::sync::watch` channel, and the scheduler claims the most
  urgent queued acquisition within `acquisition.max_concurrent`, logging every
  state change in the same transaction as the row it changes.
- The acquisition search stage: the orchestrator builds an `AcquisitionQuery`
  from the library track (title, credits, track and disc numbers, duration,
  ISRC, the MusicBrainz recording id, and the album with its artist and year)
  plus the preferred formats of the quality profile, walks the acquisition
  layer in assignment order, skips instances that cannot search a track, and
  honors each instance's `maxConcurrentSearches` semaphore and its
  `searchesPerHour` token bucket (burst 10), the latter for `queue`,
  `background` and `upgrade` work only. It polls a search every second until it
  completes, the plugin's call deadline passes, or an interactive request
  already has a usable candidate; scores and orders the candidates with
  `acquisition.min_match_score`, `interactive_eta_target_secs`,
  `max_candidates` and `acquisition.quality_profile`; and fails an acquisition
  as `no-candidates`, `no-acceptable-quality` or `backend-unavailable`, marking
  the track `unavailable` for `acquisition.unavailable_cooldown_hours`.
- The acquisition download stage: each candidate is downloaded under its
  instance's `maxConcurrent` slot budget, polled every 2 seconds for `play` and
  `next` and every 10 seconds otherwise, with the instance, candidate, plugin
  token, progress and attempt count persisted in the ledger and
  `acquisition.updated` carrying the percentage and ETA as bytes advance. A
  candidate that makes no progress for `acquisition.stall_timeout_secs`, or
  that stays queued past `acquisition.queue_timeout_secs.interactive` or
  `.background`, is cancelled and the next candidate is tried; a download token
  the backend no longer knows restarts the acquisition's search; a `play`
  request that finds an instance's download slots busy preempts its least
  urgent `background` or `upgrade` download, which resumes afterwards. A
  completed download waits for each reported file's size to hold across two
  checks, resolves the paths through the instance's import roots, moves the
  acquisition to `verifying`, and hands the stable files to the verification and
  import entry point.
- The acquisition verification stage: every file of a completed candidate is
  decoded, its duration must be within five seconds of the wanted track's
  catalog duration when that is known, and a candidate that claimed a lossless
  tier must have produced a file that decodes losslessly. A rejected candidate
  is recorded in the acquisition log, its staged copies are removed, and the
  download stage tries the next one; when no candidate is left the acquisition
  fails as `verification-failed`. The pipeline's `resolving` stage resolves the
  track's recording identity through the catalog's metadata layer - by ISRC when
  the track has one and otherwise by a title, artist, album and duration hint -
  spawning the resolution for `play` requests so it never delays audio and
  awaiting it under the metadata instances' call deadline for every other
  priority, and never failing an acquisition because the resolution failed.
- The acquisition import stage: a verified file is copied into the acquisition's
  staging directory, tagged there with the track's title, artists, album, album
  artist, track and disc numbers and totals, date, genres, ISRC and MusicBrainz
  ids, plus `HEARTHSOUND_ACQUIRED_VIA`, and installed atomically - a rename on
  one filesystem, otherwise a copy, an fsync and a rename - under
  `<storage>/library` for a pinned track or `<storage>/cache` for an unpinned
  one, named by `library.naming_template` with a deterministic ` (2)` collision
  suffix that never overwrites another track's file. A sidecar cover named by
  `library.cover_filename` is written only when the catalog instance that issued
  the track permits its images to be stored, and `library.tags.embed_cover`
  decides whether the picture is also embedded. A `move` import root loses the
  file and its emptied parent directories, `copy` and `link` roots keep the
  original, and a read-only root is never modified. One short transaction writes
  the `media_files` row, ensures the track's `track_retention` row, sets the
  track `local` or `cached`, and completes the acquisition with its
  `media_file_id`; `track.availability`, `acquisition.updated` and
  `library.changed` are published after it commits, and the acquisition's
  progress carries the final managed path only then.
- The pending-stream path of `/rest/stream`: a request for a track the server
  has not stored resolves an `x_` catalog id through the catalog layer, checks
  the requester's acquire permission, and asks the acquisition layer for the
  track at priority `play`. `stream.pending.mode` then decides the answer: `hold`
  (the default) sends nothing until the file is ready, answers `404` when the
  acquisition fails, and answers `503` with `Retry-After` when
  `stream.pending.max_wait_secs` elapses first; `fail` answers `503` with
  `Retry-After` at once while the acquisition continues. A cooling-down or
  denied track is answered `404` or `403` without starting anything.
- The acquisition orchestrator in the composition root: `Services::build` builds
  it over the catalog layer, the provider registry, the ffmpeg runner, the event
  bus, and the staging root, starts its scheduler, and shares it with the
  `/rest` surface, so `/rest/stream` of a track the server has not stored is
  answered by the same pipeline that runs the server's acquisition workers.
- The provider id of a credited artist, read the same way by every layer that
  needs it: `hearthsound_core::providers::credit_provider_id` returns a credit's
  first identifier outside the canonical namespaces, `artistId` of a catalog
  track or album is built from it, and materialization records it as the
  credited artist's `p:<slug>` alias in the same transaction as the rows, so a
  later `x_<slug>_r_<id>` resolves to the stored artist.
- Bundled Deezer catalog plugin 0.1.1, whose artist credits carry the Deezer
  artist ids that catalog artist links resolve through.
- Acquisition cancellation and the end of a failed one: every failure reason
  takes one terminal path that writes the exact `failure_reason` literal with
  the backend's `error_detail`, marks the track `unavailable` until
  `acquisition.unavailable_cooldown_hours` elapses, cancels the download the
  acquisition still has in flight, removes its staging directory, and tells the
  waiters and the event bus, while a `force` request ignores the cooldown and
  starts a fresh search. `cancel` ends an acquisition as `cancelled` the same
  way, returning a track without a file to catalog-only availability and freeing
  the slots it held, and `reconcile` notices a row another process such as the
  CLI wrote - the server calls it after `PRAGMA data_version` changes - by
  waking the worker that is still serving that acquisition and undoing its
  side effects. `list` renders the ledger for an administrative view with the
  track's title and artist, the instance, the percentage and the failure reason,
  filtered by state or by whether the acquisition still holds work.
- Restart safety for the acquisition pipeline: `start` resumes the acquisitions a
  previous process left unfinished instead of stranding them, in the order the
  ledger holds them and within `acquisition.max_concurrent`. A `queued` row is
  claimed by the scheduler like any other, a `resolving` or `searching` row runs
  the search again, a `downloading` row keeps polling the instance, candidate and
  download token the ledger recorded - and restarts the search when the backend
  no longer knows that token - and a `verifying` or `importing` row redoes the
  completion check and then verification and the import from the files that
  download resolved, which are stored in the candidate column for exactly this
  reason. A server that stops after a download or during an import therefore
  finishes the acquisition without downloading the file again.
- The `acquisitions` command line: `acquisitions list [--state <s>] [--all]`
  prints one acquisition per line - its `ac_` client id, state, priority, track
  artist and title, the instance serving it, the download percentage, the failure
  reason and the creation time, with a `-` for a field the ledger does not hold -
  showing only the acquisitions that still hold work unless `--all` is given, and
  `acquisitions cancel <ac_id>` writes the cancellation through the acquisition
  crate's repository. The command opens the database directly rather than talking
  to a server, so the running server's `reconcile` is what stops the worker and
  returns the track to catalog-only availability.
- Materializing a catalog track links the track to its album in the same
  transaction. The album reference a provider returns either resolves to the
  album row an earlier materialization stored, through the album's `p:<slug>`
  alias, or creates the row from the reference with its title, its credits as
  album artists with their provider-id aliases and its year, with origin
  `catalog`, so a track streamed from a search result is stored with an album
  artist, an album title and a release year. A later materialization of the
  album itself reports that row instead of creating a second one. Imported
  tracks therefore carry the album, albumartist and date tags and are named
  `<album artist>/<album> (<year>)/<track> - <title>.<ext>` instead of landing
  beside the storage root with only a title.
- Prefetching the tracks a client is about to play: `PrefetchScheduler` infers
  the implied queue from the listing the client last read - the most recent
  `getAlbum` of the same user and client instance, kept in memory for 30 minutes
  and bounded to one entry per user and client - and when a streamed track is in
  that listing it requests the next `prefetch.lookahead` items, the first at
  priority `next` and the rest at `queue`, with reason `prefetch` and the user as
  the requester, skipping the items that already have a file or are cooling down.
  A later stream that moves the upcoming set cancels the prefetch acquisitions
  that left it, unless their track is pinned or their download is past half done,
  and every start and drop is published as a `queue.prefetch` event.
  `prefetch.enabled` off disables the whole scheduler, and an `x_` catalog item
  is materialized only when it is actually prefetched.
- Listing and stream recording for the prefetch scheduler: `getAlbum` records the
  ordered track ids it answers with as the implied queue of the requesting user
  and `c` client instance - for a stored album as stored track ids and for an
  `x_` catalog album as catalog ids - and `/rest/stream` notes the track it
  served off the request path, so the scheduler can prefetch what the client is
  about to reach. The server builds the scheduler in `Services::build` and hands
  it to the `/rest` state, and the reload path reconciles the acquisition ledger
  after an external write, so a cancellation written by a command line stops the
  worker that is still serving that acquisition. A new `album-catalog` fixture
  plugin answers a five-track album, which is what the full-stack test of the
  prefetch needs.
- Importing a catalog track derives its album totals and its album artist from
  the album the issuing instance lists instead of from the stored rows alone: a
  lone streamed track of a fourteen-track album is tagged `TRACKTOTAL=14` rather
  than `1`, and a track of a multi-disc album is tagged with the track count of
  its own disc, gets the disc prefix its release needs and carries the release's
  disc count. An album whose materialized row names no artist - the album
  reference a provider embeds in a track may omit it, as Deezer's does - is named
  and tagged with the artist the catalog album credits or, when it credits none,
  with the track's own artist, so the file lands under an artist directory with
  an `albumartist` tag instead of directly in the storage root. A catalog album
  that cannot be read leaves the totals empty rather than failing an import whose
  file verified.
- Read-then-write transactions through the command line start as writes
  (`BEGIN IMMEDIATE`), so a commit a running server makes between the read and
  the write cannot fail them with `SQLITE_BUSY`: cancelling, moving, failing and
  completing an acquisition, adding a library folder, and a scan's write batches
  now take the writer lock up front, where the five second busy timeout applies,
  rather than upgrading a read snapshot the server's commit has already
  invalidated. The reload test no longer retries the cancellation it writes
  through a second connection.
- Atomic import destinations, and a terminal failure for an import that fails:
  the import stage reserves the absolute destination path it is about to write
  in a process-wide set that is held until the import's transaction commits or
  it gives up, and it still counts the filesystem's own answer, so two imports
  of different tracks that render the same relative path can no longer both pick
  it and no import writes to the file the other is about to place. Installing a
  file hardlinks the tagged copy into place instead of renaming it over the
  destination, so a name that turns out to be taken is left untouched; a
  destination that a stored `media_files` row already holds is retried under the
  next ` (n)` suffix, and the source file is still removed from a `move` import
  root. An import that fails for any other reason now ends its acquisition
  through the normal failure path - `failed` with `all-candidates-failed` and
  the import error as the detail, and the track in cooldown - so no worker is
  left holding a row in `importing`.
- Full-stack tests of on-demand playback in
  `crates/server/tests/integration/on_demand.rs`,
  which start the real server over a temporary data directory and drive it over
  HTTP with the album catalog and acquisition fixtures: `search3` answers the
  requester's own library first and the catalog after it; a stream of an
  unmaterialized catalog id sends nothing while the acquisition runs and then
  serves the imported file as any stored file is served, which lands in the cache
  under the template's name with the track's own tags and leaves the `move`
  import root empty; a replay of that id serves the stored file and answers a
  `Range` request with `206`; a track no backend can find ends its stream with
  `404` and cools down, and a replay inside the cooldown answers `404` without
  starting a second acquisition; `stream.pending.mode`
  switches between `hold`, the default, and `fail`, which answers `503` with
  `Retry-After`; and a server stopped in the middle of a download resumes it in a
  new process on the same data directory, imports the file and empties the import
  root. The shared fixture grows the helpers a restart needs: the data directory
  it runs over, a stop that hands that directory back, and a reopen that builds a
  new process over it.
- Verification with `ffmpeg` for the files `symphonia` cannot read now fails
  when the decode reports an error, so a truncated WavPack or Opus file is
  rejected instead of accepted.
- Verification now hands a file to `ffmpeg` when the `symphonia` probe latches
  onto a container marker that runs out of stream, so a WavPack file whose audio
  data happens to contain such a marker is no longer rejected.
- The library scan skips hidden files and directories, such as the `._` metadata
  files macOS writes, and reports files it cannot read as audio instead of
  stopping at the first one.
- The Subsonic login rate limit counts only failed logins, so a client that
  authenticates every request with a username and app password is no longer
  lock out after ten requests a minute. A username or address that has spent
  its budget is refused before its secret is checked.
- `server.cors_origins` now takes effect: the listed origins, or every origin
  for `*`, may read any response, which browser-engine clients such as the
  Feishin desktop app need. The development stack allows every origin.
- Settings for how often the acquisition orchestrator polls its backends:
  `acquisition.poll_interval_ms.interactive` (2000) and `.background` (10000)
  for downloads, `acquisition.search_poll_interval_ms` (1000) for searches, and
  `acquisition.completion_check_interval_ms` (1000) for the size checks before
  an import. They were fixed intervals before.
- The tag reader collects every MusicBrainz artist id a file carries and reads
  the compilation flag, so a track credited to several artists keeps each
  artist's id and a compilation can be recognised.
- A scan stores the ReplayGain values a file carries and gives every credited
  artist its own MusicBrainz id, both of which the Subsonic projection reports.
- A single-valued artist tag is split into its credited artists on the
  separators in the new `library.scan.artist_separators` setting, so `AC/DC`
  stays one artist while `A feat. B` becomes two.
- An album whose compilation flag is set, or whose album artist is named
  `Various Artists`, is stored as a compilation, credited to `Various Artists`
  when the file names no album artist, and reported with `isCompilation`.
- A scan reads a folder's stored rows in one query and probes the changed files
  several at a time, with the new `library.scan.concurrency` setting (8 by
  default) bounding how many run at once.
- A scan job carries the directories to scan and `hearthsound scan` gained
  `--full`, which probes every file instead of trusting the stored size and
  modification time; scans of one folder never overlap.
- The scanner reports what it is doing: a queued job counts as scanning from the
  moment it is requested, and the files a running scan processed are counted
  too.
- A library folder whose `watch` flag is set is watched for filesystem changes:
  after the quiet period in `library.watch.debounce_ms` (2 seconds by default)
  the changed directories are scanned, never the whole library.
- The watcher starts with the server, so a watched folder is scanned once at
  startup and a folder added while the server runs is picked up by the reload
  that follows the write.
- `admin add-folder --no-watch` adds a folder without watching it, and
  `admin set-folder-watch` turns watching on or off for a folder named by path
  or id.
- An ignored benchmark scans a generated 20,000-file library and rescans it,
  which is how the scan timings are measured.
- The database gained the per-user activity tables: bookmarks, the current
  playback entry per client, the saved play queue per client, and ratings.
- The media probe searches much further for a file's first frame, so a file
  whose tagger left a second ID3v2 tag in place is read instead of being
  reported as an unknown container.
- Liking a track or an album records the like and pins the tracks it covers in
  the user's personal library, in one transaction; unliking releases a pin the
  user's saved rows no longer hold.
- A client can rate tracks, albums, and artists from 1 to 5, and a rating of 0
  clears the rating.
- Playlists can be created, renamed, made public, added to, edited by entry
  index, replaced, and deleted; every track whose membership changes has its
  playlist pin updated in the same transaction.
- A client can save the play queue it is playing per client, and the most
  recently saved queue is the one the queue endpoints answer.
- A track can be bookmarked at a position with an optional note, and bookmarks
  are listed newest first.
- A `scrobble` with `submission=false` is stored as now playing instead of being
  discarded, with a stale row left out after the track plus a grace period.
- The OpenSubsonic `reportPlayback` reports are applied: they keep now playing
  current, accumulate the listening time each client reports, record the play a
  stopped session earned, and suppress the scrobble that repeats it.
- Listing endpoints can read a user's stars, ratings, play counts, and last-play
  instants for a whole page of tracks, albums, or artists in a bounded number of
  statements.
- Album listings are ordered by an artist-aware name, the user's rating, play
  count or last play, their likes, a release-year range, or a genre, and one
  query serves every order instead of one query text per order.
- The stored genres of a scope can be listed with their song and album counts,
  the songs of one genre can be paged, and a random sample of songs can be
  narrowed by genre and release year.
- The most played songs of an artist can be listed from the server's own play
  counts, and an artist can be found by name.
- The entities a user liked can be listed newest first whatever their
  availability, and the instant the browse index last changed is readable.
- Responses can carry text as a child element or as the element's own content,
  which JSON writes as a string member and the `value` member.
- Stored artists, albums, and songs report the user's own stars, rating, play
  count, and last play, and every stored entity names itself as its cover art so
  a client can ask for the image and be told when there is none.
- `getAlbumList2` answers every album list type the protocol defines, and
  `getAlbumList` answers the same albums as folders a client browses into.
- `getIndexes` answers the artist index with the instant it last changed and
  skips an index a client already has, and `getMusicDirectory` browses an
  artist's albums, an album's songs, and a catalog artist or album.
- `getGenres` counts the genres in scope, and `getSongsByGenre` and
  `getRandomSongs` list the songs of a genre or a random sample of the scope,
  narrowed by genre and release year.
- `search2` answers the same local and catalog matches as `search3` in the
  older response shape: bare artist references, album folders, and songs.
- `star` and `unstar` record and remove a user's like of the artists, albums,
  and songs a request names, materializing a catalog id first, and
  `getStarred` and `getStarred2` list what the user liked however it is stored.
- `setRating` records the user's rating of a track, album, or artist, and `0`
  clears it.
- `getPlaylists`, `getPlaylist`, `createPlaylist`, `updatePlaylist`, and
  `deletePlaylist` read and change playlists, which only their owner may edit
  and only their owner and an administrator may list; a playlist answers
  `getCoverArt` with the art of its first entry.
- The prefetch scheduler prefers the play queue a client saved over the listing
  it last read, so look-ahead follows the queue a client reports.
- `savePlayQueue`, `getPlayQueue`, `savePlayQueueByIndex`, and
  `getPlayQueueByIndex` store and report the queue each client of an account is
  playing, and the index-based queue extension is advertised.
- `createBookmark`, `deleteBookmark`, and `getBookmarks` record and report where
  a user left off in a track, with their note about the position.
- `getNowPlaying` reports what every account the caller may see is playing, with
  `privacy.now_playing_visible` deciding whose rows are shown.
- `reportPlayback` applies the OpenSubsonic playback report, which follows a
  client's session and advertises the playback-report extension.
- `getScanStatus` reports what the library scanner is doing, and `startScan`
  lets an administrator enqueue a scan of every library folder.
- `getUser` reports an account's roles and the music folders it may browse, with
  another account readable only by an administrator.
- `download` serves the stored file of one track as an attachment to an account
  that may download, with no stream session and no acquisition behind it.
- `getTopSongs` ranks an artist's songs by how often the server recorded them
  being played, by stored or catalog artist id or by name, and the
  `topSongsByArtistId` extension is advertised.
- `getSimilarSongs` and `getSimilarSongs2` answer an empty listing, because this
  server has no similarity model to answer with.
- `getTranscodeDecision` answers what the server would do with one file for one
  client's description, and `getTranscodeStream` serves the bytes those
  parameters ask for, with a transcode's channel count reaching ffmpeg; the
  `transcoding` and `transcodeOffset` extensions are advertised.

### Fixed

- An artwork instance whose image host fails no longer ends a cover art
  request: the next artwork instance and then the instance that issued the
  entity are still asked, and the request answers `503` only when none of them
  delivers a picture.
- An artist whose files are tagged with a MusicBrainz artist id in some albums
  and without one in others is indexed as one artist, whichever files are
  scanned first.
- `jukeboxControl` answers the generic error 0 instead of error 70, so a client
  that probes it after logging in no longer reports a failure.
- `getScanStatus` no longer reports an idle scanner while a requested scan is
  starting or moving between folders, and a scan claimed the moment it was
  queued no longer leaves the status busy forever.

### Security

- Updated wasmtime to 49.0.3 and rustls to 0.23.46, fixing the plugin runtime
  panics, the WASI sandbox escape and the TLS advisories published in
  RUSTSEC-2026-0346 through RUSTSEC-2026-0364.

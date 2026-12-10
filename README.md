# Karaoke File Manager

Free, open-source tool for organising a karaoke library (MP3+G pairs, ZIPs and MP4s) on a Mac: scan your folders, find duplicates, fix names, and move, rename, zip or unzip files safely, with every change previewed first and undoable from History. From the maker of [SingWS](https://singws.com).

## Download

**[Download for Mac (DMG)](https://github.com/datkinson82/karaoke-file-manager/releases/latest/download/KaraokeFileManager-mac.dmg)**: one app for Apple Silicon and Intel, macOS 11 or later, signed and notarized by Apple. Open the DMG and drag the app to Applications. Playing tracks needs [mpv](https://mpv.io) (`brew install mpv`). All versions: [Releases](https://github.com/datkinson82/karaoke-file-manager/releases).

Back up your library before bulk changes. The app never overwrites or deletes files, but it's your music.

## About

Mac-first rebuild of an earlier Python app. It uses SingWS 2's look: the same colours, 110% zoom, list text sizes, 26-point rows and search box. Scanning and inspection do not modify media. Every file change is previewed, never overwrites, and is recorded in History. Moves (same and cross-drive), renames and field edits, MP3/CDG casing repair, zip/unzip, and a duplicate finder are ported from the Python app. KaraFun and other company-specific renames, and online integrations (MusicBrainz, Deezer, OpenKJ) are not included yet.

**Play:** right-click a track → **Play** opens it in a new mpv window, using the mpv installed on this Mac (Homebrew `/opt/homebrew/bin/mpv` or `/usr/local/bin/mpv`, `mpv.app`, or PATH; install with `brew install mpv`). A CDG plays with its same-name MP3; a ZIP plays in place through mpv's `archive://` (nothing is extracted); MP4 plays directly. Files are only read. Bundling mpv is planned.

## Run from source

Install [Rust](https://rustup.rs), then `cargo run` in this folder. Run `cargo test` for the safety and CSV checks.

## Included

- Multiple library folders with independent naming layouts, including all eight SingWS layouts and plain Artist - Title / Title - Artist.
- Background recursive scan for ZIP, MP4, and CDG tracks; CDG represents an MP3+G pair.
- Nested folders use the deepest configured layout; overlapping roots index each path once.
- Compact single-row folder list with per-folder layout selectors and a missing artist/title filter. Layout changes reparse indexed names without changing files.
- Multiword search across disc, artist, title, and path; sortable, virtualized table.
- **Missing artist/title** filter: tracks whose filename couldn't be split into an artist and title with the folder's layout.
- Save/load JSON library snapshots, including folder layouts. Load adds to the current list and avoids duplicate paths; existing folder settings take precedence on conflicts. The original track-array snapshots are still accepted.
- Same-drive move review, no-overwrite execution, and persistent undo/recovery history.
- **Export CSV…**: the Artist,Title songbook singws.com accepts: unique songs ignoring case, sorted ignoring case, UTF-8 without BOM, CRLF, quotes only where needed. Checked byte-for-byte against a songbook.csv exported by SingWS (54,764 songs).

Snapshots and CSV files require new filenames. Existing files, including symlinks, are never overwritten by these saves. A failed write may leave an incomplete new output; choose a different name to retry. Snapshots do not back up audio or graphics. Saved paths can become stale when files move outside the app.

The scanner skips symlink entries and AppleDouble files. Unreadable paths appear as warnings. Scanned media is not opened or validated; indexing an extension is not a playback or archive-integrity check. Filename parsing follows the selected folder layout. A title containing a separator can be ambiguous in some layouts; inspect the parsed fields in the table or track details to check how it is read.

## Safety boundary

There is no media delete action and no format conversion. Only cross-drive moves, zip and unzip send originals to the Trash, and only after a verified copy exists; nothing is ever unlinked. No changes are made to the Python app's stored library/settings. Each launch starts empty: add a folder and scan. The song list, added folders and their layouts are not kept between runs (what earlier builds saved is cleared on exit). Use **Save library…** / **Load library…** to keep a list by hand. Undo/recovery history is still kept. Rescans update/add entries. Files moved or deleted outside the app drop off the list on their own (checked at startup, after each scan, and when you switch back to the app), but only when their folder is still reachable: an unplugged drive or unreachable share keeps its entries. The list only shows files inside your added folders: entries outside them (left from a removed folder or an old snapshot, or moved to a folder you haven't added, such as a "Dupe Moved" folder) are dropped at the same times. Files themselves are never touched. Removing a configured folder drops its index entries unless another configured folder covers them; it never deletes media.

Further organization tools must meet these requirements before being enabled:

- No delete command and no silent overwrites.
- Explicit review of each planned change and conflicts before execution.
- CDG/MP3 pairs checked and handled together.
- Persistent operation records and recovery from interrupted changes.
- Cross-volume moves copy and verify before committing source cleanup.
- ZIP conversion preserves originals in a recoverable backup by default, verifies output, and rejects ambiguous pairs or preserves every archive entry.
- Source cleanup failures never remove the only remaining good copy.

Safety depends on explicit checks and fault-injection tests, not on Rust alone. Moves use the OS no-replace primitive; paired renames are not a single atomic filesystem transaction. Interruption can leave a pair split until recovery succeeds. Windows support remains a later milestone.

## Building the Mac app

- `./build-mac.sh` (or `./build-mac.sh --release`) makes `dist/Karaoke File Manager Rust.app` for this Mac's chip, ad-hoc signed: for testing on this Mac only.
- `./release-mac.sh` makes the downloadable build: Apple Silicon and Intel in one app, signed with a Developer ID, notarized and stapled, in a DMG. It needs a Developer ID certificate and a `notarytool` keychain profile (set `IDENTITY` and `NOTARY_PROFILE` for your own). `NOTARIZE=0` signs without notarizing.


## Scan progress and cancellation

The status area shows the current folder, folders visited, files examined, and karaoke files found. Directory scanning has no percentage because the total is unknown until traversal finishes. Click **Cancel** to stop; the app discards staged results and keeps the existing library unchanged, including when cancellation is requested just after the worker finishes. A blocked filesystem call (for example on a disconnected/network drive) must return before the worker can acknowledge cancellation. Closing the app also signals cancellation.

## Read-only library health

Click **Check library health**. The background check examines the entire indexed library, independent of table filters, and discovers loose MP3/CDG files under configured folders. The report includes:

- Unavailable indexed paths (including disconnected drives or paths no longer pointing to regular files).
- CDGs without a same-name MP3, ignoring filename and extension case.
- Loose MP3s without a same-name CDG. These may be ordinary audio and are not automatically considered damaged karaoke.
- Multiple possible case-insensitive partners on filesystems that allow such names.
- Paths/folders that could not be inspected, distinguished from confirmed missing partners.

Report findings can be searched and filtered by category. File pairs are inspected once per containing directory to avoid rescanning large directories for every song. The check does not change files, remove index entries, repair pairs, read ZIP contents, or verify playback/media integrity. A clean report only means no issue was found within that scope; review any inspection warnings. Reports are snapshots and are invalidated by library/configuration changes. Canceling a check discards its partial report and preserves the previous report. Reports are not persisted between launches.

Development continues with `cargo run`; the `.app` bundle is not rebuilt for each change.

## Inspect tracks and health findings

Click a library row to select it. Double-click a track or health finding to inspect it, or right-click either list for Details, Reveal, and Copy path. Details show the full path/filename, parsed fields, configured layout, availability, size, and loose MP3/CDG partners. Partner paths can also be copied or revealed. For unavailable paths, Reveal selects the nearest existing containing folder.

File inspection and Finder/Explorer launch run outside the UI thread. Paths are passed to launchers as arguments, never interpolated into shell commands. Windows reveal code is present but has not been tested on Windows.

Playback is deferred until bundled mpv integration, following SingWS. There is no VLC dependency or playback control in this build. Inspection does not modify media files.

## Multiple selection and move preview

Click a row to select one track. Command-click on Mac (Control-click on Windows) toggles a track; Shift-click selects a range in the current sort order, and Command/Control-Shift-click adds a range. Right-clicking within the selected group preserves it; right-clicking an unselected row selects that row. The context menu includes Select all shown and Clear selection. Command/Control-A also selects all shown when a text field does not have focus. The status line shows the selected count. Filtering clears any now-hidden selections to prevent unintentionally including hidden tracks; sorting preserves selection by path.

Right-click and choose **Move…**, then choose a destination folder. Planning runs in the background. The resulting window lists source, destination, status and notes for each physical file, including loose MP3/CDG partners. Previewing alone changes neither files nor index entries. When every track is clear, click **Confirm move**. A blocked track stops the whole batch; already-there files are skipped. To go ahead with the rest, click **Skip N blocked** in any preview (move, rename, zip, unzip). It previews the same change again without the blocked tracks, and nothing changes until you confirm. A track usually blocks because its new name is already taken, which often means it's a duplicate: check it in **Find duplicates**.

The planner blocks missing/nonregular/symlink sources, missing or ambiguous partners, existing target names (including case variants), collisions among selected tracks, overlapping ownership of pair files, and incomplete destination inspection. A problem affecting either member blocks the whole pair. Same-file destinations are explicitly skipped. ZIP and MP4 tracks are planned as single files; ZIP contents are not rewritten or inspected by the move planner.

## Same-drive move execution, undo and recovery

Moves are enabled on macOS (and exercised using the same engine on supported Linux filesystems). Windows execution is deliberately not enabled. On drives without the OS no-replace rename (exFAT, FAT, some network drives), the app first claims the new name with an exclusive create, which fails if any file already has that name (on exFAT, in any capitalization), then renames onto that empty placeholder; only its own placeholder can be replaced. If the app is killed between those two steps, an empty file with the new name can be left behind. A change that stops shows a popup with the reason. Same-drive moves are plain no-replace renames. Cross-drive moves are described under *Cross-drive moves, zip and unzip* below.

Before the first rename, execution re-plans the batch and compares source paths, partner membership, destination and file identity against the displayed preview. The recorded identity uses device/inode, length and modification time; it is not a content checksum. Every rename is preceded by a saved, flushed intent record and followed by verification and saved completion. Source and destination directories are flushed. An app-level OS lock serializes operations across app instances. macOS uses `renamex_np(RENAME_EXCL)` so the exact target cannot be overwritten even if it appears between checking and renaming. Case variants are also conservatively rejected during checks.

Locked files (the Finder's Get Info "Locked", or read-only from Windows) can't be renamed, moved or trashed, so previews block them up front with a note instead of failing halfway. The preview then offers **Unlock N files**, which clears just that lock on those files (contents, dates and other flags untouched) and previews the change again. Files locked by the system need an administrator and are reported instead.

If a rename fails, the engine attempts to return all already-moved files in the batch to their original folders. A failed rollback leaves a **Needs recovery** record; new moves are blocked until it is resolved. Files are kept at the recorded locations rather than removed. The app checks actual file identities when recovering; it does not trust the last journal event alone to prove a rename occurred. If a file cannot be identified, its drive is offline, a return path is occupied or a file has changed, automatic restoration refuses to proceed. Reconnect the drive or resolve the conflict, then retry. Journals are not backups of media contents and cannot recover files deleted by other software or failed storage.

Open **History…** and choose **Undo…** for a completed move, or **Recover…** for an interrupted operation. Review the recorded paths and confirm restoration to the original folders. Undo runs the same no-overwrite checks, and if a mid-undo failure occurs it attempts to return the batch to its pre-undo destination state. If the same files were moved multiple times, undo the newest move first. Do not edit/move files externally during an operation. Device identifiers can change on remount/reboot; if identities no longer match, automatic recovery safely refuses rather than guessing.

Journals are stored on Mac in `~/Library/Application Support/KaraokeFileManagerRust/move-journals`, separate from SingWS and Python settings. They persist across launches. Startup opens history for incomplete operations and reconciles missing indexed paths against verified file locations across recorded move chains. It does not redirect an old indexed path if an unrelated file now occupies it. Metadata fields are retained when paths change; a later rescan uses the destination folder's naming layout. Moves keep filenames; renames reparse the new name with the folder's layout.

An interrupted last journal write is preserved in a separate `.backup` file before an explicitly requested recovery repairs the incomplete tail. Incomplete headers or corrupt complete records require manual review and block new operations. Journal write/flush failures stop forward changes. Keep the app open until operations finish; closing through the window is deferred while an operation runs. Forced termination is handled through recovery records on the next launch, but journals/flushes cannot promise recovery from every hardware or filesystem failure.

For disposable-file testing: move an MP3/CDG pair, verify both contents at the destination, then Undo and verify both return. Also try an existing target filename, a same-folder destination, and a file changed after preview; these must not cause overwrites. No `.app` rebuild is needed—use `cargo run`.

## Renaming and editing

Double-click a row, or right-click a selection, to rename or edit fields. Available edits (right-click menu): **Rename…** one track with a live filename preview; **Change artist…** / **Change title…** across a selection; **Find/Replace…** scoped to artist, title, disc or all; **Bulk rename…** with find/replace, optional regex (`\1` or `$1` groups), case-insensitive matching and space normalising, applied to any of disc ID, artist and title; **Add/Remove 'The'** on the artist; **Add filename prefix…**. A single **Rename** asks once in its own dialog ("Rename X to Y?") and then applies; it only opens the list if something blocks it, such as a name already taken. Edits to several tracks open the same list as a move, and nothing changes until you click Confirm.

- A rename always renames the MP3 and CDG of a pair together. If either new name is taken, the whole pair is blocked.
- Case-only renames (e.g. `QUEEN` → `Queen`) go through a temporary name so they work on case-insensitive APFS.
- Two selected files cannot swap names in one batch; do it in two steps.
- Renaming a ZIP also renames the MP3 and CDG inside it, as the Python app did: the pair named like the ZIP, or else the ZIP's only MP3+CDG pair. The ZIP is rebuilt under its new name with entries copied exactly as stored (no recompression; dates and checksums unchanged), every entry is checked against the original, then the old ZIP goes to the Trash. Undo in History rebuilds it with the old names. Other files in the ZIP are kept as they are. If the names inside already match, the ZIP is simply renamed.
- In file-metadata folders only the filename changes; ID3/MP4 tags are not written.
- Renames are journalled and can be undone from History, like moves.

**Repair MP3 pair casing…** renames a loose MP3 to match the exact spelling of its CDG (e.g. `.mp3` vs `.MP3` or a differently cased artist). Pairs with no partner or more than one candidate are listed and skipped.

## Cross-drive moves, zip and unzip

These write a temporary copy at the destination, verify it byte-for-byte (including the ZIP CRC), commit it with a no-replace rename, then move the originals to the Trash. If anything fails before the commit, the temporary copy is removed and the originals stay put. If the Trash step fails, both copies are kept and the History entry says so. They have **no Undo**: restore originals from the Trash if needed. An interrupted operation shows in History as **Recover…**, which either rolls back or finishes depending on how far it got.

- **Zip** packs an MP3/CDG pair into `<same name>.zip`.
- **Unzip** accepts only a ZIP holding exactly one MP3 and one CDG (no extra files, no folders). The extracted files are named after the ZIP, not after the entries inside it.

## Duplicates

**Find duplicates** groups tracks whose artist and title match after normalising case, accents, punctuation, "feat." credits, parenthetical notes and a leading "The", plus near matches (similarity ≥ 0.88, as in the Python app). The groups show in the main table (no separate window), with a **Library / Duplicates** switch beside the search box. In the Duplicates view, as in the Python app: **Show only needs-fixing groups** hides groups that are exact copies only, or that differ only by a version tag on an otherwise identically spelled title ("(Live)", "[Acoustic Version]", "(… Remix)", "(Unplugged)", "(Duet)", "(Remastered)", " - Live" and similar; other brackets such as "(A Star Is Born)" still count); **Ignore capitals** (with it) also hides groups whose only difference is capitals, such as "Alice in Chains" / "Alice In Chains"; **Similar artists only** and **Similar song titles only** (one at a time) show groups whose artist or title spellings differ, sorted by that column. Search keeps whole groups. The right-click menu and double-click rename work the same as in the library; **Show in library** jumps to a track. When you move or rename a song in a group, the songs left behind stay in the group until you run Find duplicates again.

## License

MIT: see [LICENSE](LICENSE).

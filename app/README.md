# Atlas — the app for iPhone, iPad and Mac

One app for the whole server: the photo library, the drive, and the machine
itself. SwiftUI, English UI, one Xcode target with two destinations:

- **iPhone and iPad** (iOS 26.1): the tabs below.
- **Mac** (macOS 26): a native Mac app, not Mac Catalyst and not the iPad
  app in a window. It shares the model, cache and network layer with the
  iPhone app and has its own interface, see [The Mac app](#the-mac-app).

| Tab | |
|---|---|
| **Library** | the timeline as one grid, newest at the bottom, with pinch zoom, a month scrubber, the system context menu, multi-select and the full-screen viewer (zoom, swipe, video, info sheet with map, people and EXIF); Settings opens from its toolbar |
| **Albums** | laid out like the Albums tab of Photos: your albums, people as round faces, a map of your places, then Media Types (favorites, videos) and Utilities (archive, locked with Face ID, recently deleted) |
| **Files** | the drive: folders, upload, previews, move, rename, trash |
| **Search** | from Files it searches files; from every other tab people, places, years and countries, everything else by what is in the picture |

**Settings** (the gear in Library): backup status, what Atlas keeps on the
phone, the grid size, and the server: live status, services, containers,
activity, network, power, a terminal (Face ID).

## Build

```bash
brew install xcodegen
cd app && xcodegen                      # regenerates Atlas.xcodeproj from project.yml
open Atlas.xcodeproj                    # pick your team under Signing, then run
```

Pick the run destination: an iPhone (or simulator), or **My Mac**. From the
command line:

```bash
xcodebuild -project app/Atlas.xcodeproj -scheme Atlas -destination 'platform=macOS' \
  -derivedDataPath build-mac -configuration Release \
  DEVELOPMENT_TEAM=<team> -allowProvisioningUpdates build
# build-mac/Build/Products/Release/Atlas.app
```

A debug build on the Mac connects from the environment, like the simulator:
`ATLAS_URL=… ATLAS_TOKEN=… build-mac/Build/Products/Debug/Atlas.app/Contents/MacOS/Atlas`.

The app embeds a widget extension (`AtlasWidget`) and shares the App Group
`group.com.lukaloehr.atlas.ios` with it, so signing needs a team that can
register the group: sign in under Xcode > Settings > Accounts, then build
with `DEVELOPMENT_TEAM=<team> -allowProvisioningUpdates`. A wildcard
profile cannot carry an App Group.

No server address or token is compiled in. On first launch the app asks for
both; `atlas connect` on the Mac prints an `atlas://connect?…` link that fills
them in. The address lives in the app's preferences, the token in the
keychain. First-time users and App Store reviewers can also tap **Try Demo**
from onboarding (or toggle Demo Mode in Settings) to explore sample photos,
albums, semantic search, Drive files, S3 buckets, and live simulated telemetry
completely offline without modifying any saved server credentials.

## Packaging & Updates

The Mac app ships as a compressed `.dmg` (with an `Applications` symlink and
SHA-256 checksum) alongside a Sparkle `.zip` and `appcast.xml` for automatic
updates. Once a day [Sparkle](https://sparkle-project.org) checks `appcast.xml`
from the latest GitHub release and installs newer versions when the app quits
(Atlas › Check for Updates… checks immediately). Development builds never
update themselves. Every release is signed with Developer ID, notarized by
Apple, and signed with the Sparkle EdDSA key whose public half is
`SUPublicEDKey` in `Mac/Info.plist`.

[`scripts/release-mac.sh`](../scripts/release-mac.sh) builds and publishes both
`universal` (`arm64` + `x86_64`, default) and `arm64` packages:

```bash
# Signed, notarized universal .dmg + Sparkle .zip + SHA-256 + GitHub upload
DEVELOPMENT_TEAM=<team> scripts/release-mac.sh v0.6.0

# Local arm64 .dmg without notarization or upload
DEVELOPMENT_TEAM=<team> scripts/release-mac.sh --arch arm64 --skip-notarize --skip-upload v0.6.0

# Unsigned ad-hoc local .dmg smoke build
scripts/release-mac.sh --adhoc --arch arm64 v0.6.0-local
```

## Layout

`Atlas/` compiles for both platforms, `Atlas/iOS/` for iPhone and iPad only,
`Mac/` for the Mac only (`destinationFilters` in `project.yml`).

| Path | |
|---|---|
| `Atlas/iOS/AtlasApp.swift` | iOS entry point and background tasks; `RootView` (tabs, `atlas://photo|album` links), `ConnectScreen` |
| `Atlas/iOS/Photos/Views/` | the iPhone interface, a folder per area: `Library/` (the timeline, its scrubber), `Grid/` (the `UICollectionView` grid, `AssetGrid`), `Viewer/` (pager, filmstrip, photo and video pages), `Albums/`, `Drive/`, then search, people, settings |
| `Atlas/iOS/Photos/Model/` | `BackupService` (and its PhotoKit helpers), `WidgetShelf` (stages the Album widgets' photos in the App Group), `SyncStatus` |
| `Atlas/Core/` | `Session` (server address + token), `API` (JSON and WebSocket client), formatting, collection helpers, `Platform` (UIKit/AppKit differences: images, colors, pasteboard, haptics, memory pressure) |
| `Atlas/Photos/Model/` | `Library` (timeline state and its on-disk cache), `PhotoClient` and `DriveClient` |
| `Atlas/Photos/Model/Cache/` | the media cache: `MediaStore` (disk), `MediaFetch` (download queue), `MediaCache` (RAM, decoding, viewer look-ahead), `VideoCache` (streaming through the cache), `GridTiles`, `ThumbFill`, `CacheWarmer` |
| `Atlas/Photos/Model/ShareFiles.swift` | what Share hands the share sheet: originals named by date and people |
| `Shared/` | compiled into app and widget: `WidgetData` (the App Group layout), the widget's configuration intent and album entity |
| `AtlasWidget/` | the Album widget (WidgetKit extension) |
| `Atlas/Photos/Views/` | shared views: `Thumb`, info sheet (the Mac's inspector), share links, add to album, face avatars, search chips |
| `Atlas/Settings/` | server status (`Machine`, the screen, live charts), storage bar, the terminal bridge (SwiftTerm on both platforms) |
| `Mac/` | the Mac app: `AtlasMacApp` (scenes), `AtlasCommands` (menu bar), `Window/` (root view, sidebar, window state, connect), `Grid/` (the photo grid), `Photos/` (browser, viewer, people, search), `Files/`, `MacSettings` (Settings and Terminal windows) |

## The Mac app

Built to the macOS Human Interface Guidelines:

- **One window per ⌘N**. Each window remembers its sidebar selection.
  Files sits below Library. Open the inspector (⌘I) for photo details.
- **People** keeps the list alongside the Library grid. Select a person
  to search only their photos. Named people can match locally as you type
  once the index loads. The server supplies additional results.
- **Screenshots** groups likely captures. Turn off View > Show Screenshots
  in Library to hide those items from the timeline. They stay in the
  Screenshots album. Detection can miss renamed or cropped images.
- **The menu bar has every command**, with shortcuts: File (New Album ⌥⌘N,
  New Folder ⇧⌘N, Upload Files ⇧⌘I, Export Originals ⇧⌘E), Image (Favorite,
  Add to Album ⌃⌘A, Share as Link ⇧⌘L, Archive, Lock ⌃⌘L, Delete ⌘⌫), View
  (Show Info, Zoom In/Out ⌘+ ⌘−, Refresh ⌘R, sidebar and toolbar), Go
  (Library ⌘1 … Server ⌘7), Window (Terminal ⌥⌘T). Toolbars and context
  menus repeat them; unavailable items are disabled, not hidden.
- **The photo grid** is one view drawing a recycled pool of Core Animation
  layers (no view per cell). From the pinned
  WebP thumbnails (5 ms to decode) the Mac makes its own **grid tiles**
  once, in the background (`Photos/Model/Cache/GridTiles.swift`, shared
  with the iPhone, ~1 GB for 26,000 photos): a 64 px mini of every photo in one memory-mapped file, shown the
  instant a cell appears, and a 256 px square JPEG (0.5 ms to decode) that
  replaces it a frame later and stays in RAM. A thumbnail made again on the
  server drops its tiles; the two largest zooms decode the 512 WebP.
  A click opens a photo; holding it for 300 ms selects it (the photo
  darkens over the hold); ⌘-click and ⇧-click select as everywhere on the
  Mac, a rectangle drawn from below the photos selects many, arrow keys (⇧
  extends), ⌘A, Return or Space open, `.` favorites. Pinching on the
  trackpad (or ⌘+ ⌘−) changes the size.
- **Drag and drop**: photos drag out as their originals (Finder, Mail, …)
  and onto an album in the sidebar; files drop into Files from the Finder to
  upload and drag out to download.
- **The viewer** zooms like Preview (pinch, double-click, scroll to pan),
  steps with ← → or a two-finger swipe, plays videos in the system player
  (Picture in Picture, full screen); Esc returns to the grid.
- **Files** is the Finder's list view: sortable columns, Finder icons, Quick
  Look with Space, Move to…, Deleted Files.
- **Settings** (⌘,) has panes for the server and storage; the **Terminal**
  opens in its own window after Touch ID or the login password, as does the
  Locked album.
- Sandboxed with the hardened runtime: network client, files the user
  picks or drops, Downloads (`Mac/Atlas.entitlements`). The backup of the
  photo library and the widget are iPhone features.

## Notes

- **The grid is laid out from an index.** The server sends month keys and
  counts first; the app computes the whole scroll height from that, opens at
  the bottom, and loads only the months on screen, from disk when it has them.
- **The grid is a `UICollectionView`** with recycled cells, off-main decoding
  at cell size and prefetching in the scroll direction.
- **Backup is a background service** with no button: it runs on launch, on
  return to the foreground, on photo-library changes and in background tasks.
  Originals are exported to files and uploaded through a background
  `URLSession`, so iOS finishes them after the app is closed. The server
  skips what it already has by content hash.
- **One media cache.** Every on-device copy of server media goes through
  `Photos/Model/Cache/`:
  - *Grid tiles* (`GridTiles`): the iPhone grid draws square 384 px JPEG
    tiles the server makes per photo (`/assets/{id}/tile`, decoded in
    hardware) and a 40 px mini of each in one memory-mapped file, shown the
    instant a cell appears; `ThumbFill` downloads every tile once in the
    background (Wi-Fi, not in Low Power Mode) and then deletes the 512 WebP
    thumbnails the grid used before. On the Mac the 512 thumbnails stay
    pinned and the tiles are made from them.
  - *Disk* (`MediaStore`): 512 thumbnails other screens ask for (and on the
    Mac all of them, pinned). Everything else (2048 previews,
    originals, video bytes, face crops, drive thumbnails) shares one
    budget in Caches: a tenth of the device's free space (2 to 100 GB on
    the iPhone, 5 to 100 GB on the Mac), or a size chosen in Settings. Eviction ranks by idle time × kind (faces age
    slowest, originals fastest), keeps photos of the last two months
    longest, never touches what is playing or was on screen in the last
    minute, and shrinks below the budget when the device runs short of
    space. Settings shows what Atlas stores, by kind.
  - *Downloads* (`MediaFetch`): one queue, visible > near > background,
    one shared job per file, cancelled when nobody wants it any more.
    Background work never uses cellular and waits while the user scrolls
    or swipes.
  - *RAM* (`MediaCache`): decoded bitmaps; all decoding off the main
    thread. The viewer keeps the previews of the 10 pages on either side
    (14 ahead) downloaded and decoded, the originals of ±2 downloaded and
    the first seconds of nearby videos fetched.
  - *Video* (`VideoCache`): the player reads through an
    `AVAssetResourceLoader` that serves cached byte ranges and fetches the
    rest with HTTP Range requests into a sparse file, so a prefetched head
    starts instantly and a watched video replays offline. Should that path
    fail, the player streams directly as before.
  - *Warming* (`CacheWarmer`): when idle on Wi-Fi, face crops of all
    people, the last three months' previews and the last month's video
    heads, while the cache has room.
- **Share never waits for what is on screen.** The viewer downloads the
  original of the page on screen (a video's too) at the highest priority as
  soon as it appears, and asks the server who is on it; the grid's context
  menu does the same while it is open. Share then hands over the local file
  at once and shows progress only when something really is missing. Files
  are named `Atlas 2026-09-28 20.56.heic`, or `Atlas – Mia 2026-09-28
  20.56.heic` with named people (up to three), plus ` 2`, ` 3` for several
  from one minute.
- **The Album widget** (small, medium, large) shows one album the user
  picks, or Recent Photos, a different photo every 45 minutes; a tap opens
  the photo in the viewer among the album's photos. It never touches the
  network or the token: `WidgetShelf` writes the album list (for the
  picker), a cover per album and up to 30 photos of every album a widget
  shows (~1000 px JPEGs from the cache's previews) into the App Group with a
  small manifest. It runs at launch, in the background processing task, and
  on return to the foreground (every half hour, or at once when a widget was
  set to an album it does not hold yet). Until then the widget shows the
  album's cover or asks to open Atlas. The widget decodes each photo at the
  size it fills, never larger.
- **Networking** allows plain HTTP only to local addresses and `*.ts.net`
  (the tailnet is already encrypted); see `project.yml`.
- The UI follows [docs/apple-design-guidelines.md](../docs/apple-design-guidelines.md).

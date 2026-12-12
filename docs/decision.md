# blurwall — Decisions

Each entry: what was decided, who decided (you = the user, Claude = my call), and why.

## Product

| # | Decision | By | Why |
|---|---|---|---|
| P1 | Tray app; menu: Enabled, Blur mode ▸, Blur intensity ▸, Exit | you (modes/intensity added in conversation) | Lets you pick behaviour without a settings window |
| P2 | Four blur modes: Always, When an app is focused, When any app window is open, Only when maximized | you asked for "all blur" + "focused" options; spec had AnyWindow/MaximizedOnly | — |
| P3 | Default mode = When any app window is open | Claude | It's the original rule in your spec |
| P4 | Intensity as 5 presets (Super light / Light / Medium / Strong / Extra strong), default Medium (Super light added later at your request) | you asked for intensity; presets are Claude's call | Tray menus can't host a slider; a settings window is overkill for one value |
| P5 | Taskbar / Start / Alt-Tab focus never changes blur state (Focused mode) | Claude | Avoids a flash to sharp every time you reach for the taskbar |
| P6 | Mode / intensity changes fade (~200 ms), intensity crossfades old→new blur | Claude | No visible jumps |
| P7 | Settings persisted to `blurwall.ini` next to the exe, falling back to `%APPDATA%\blurwall\blurwall.ini` if that folder isn't writable | Claude | Survives restarts; no registry |
| P8 | If desktop icons are hidden, the blur still sits on top of the wallpaper | Claude | Robustness. (An early probe claiming Progman had no children was a PowerShell `$null`→`""` marshalling bug; the real tree is Progman → SHELLDLL_DefView, WorkerW. The icon list `SysListView32` is hidden on this machine, i.e. "Show desktop icons" is off.) |
| P9 | Progressive "blur builds up" animation (Smooth, default), with Animation ▸ Smooth / Fade only / Off | you picked option 1; submenu + defaults are Claude's call | Phone-launcher feel; extra levels only built in Smooth mode |

## Technical

| # | Decision | By | Why |
|---|---|---|---|
| T1 | Approach 1: WorkerW/Progman attach + `WS_CHILD\|WS_EX_LAYERED` window + GDI + background blur thread | you ("first approach") | Matches your spec. Alternatives (a top-most click-through overlay; replacing the wallpaper file with a blurred copy) either cover the icons or can't fade, and rewriting the user's wallpaper setting is invasive |
| T2 | Crates: `windows` 0.101, `image` 0.25, `embed-resource` 3 | you (versions checked 2026-12-12) | MSRV 1.85 ≤ installed 1.89 |
| T3 | Layout detection is structural (does Progman have a WorkerW child?), not version-based | you | — |
| T4 | Overlay is **created** as a child of the target (not created top-level then `SetParent`ed) and z-placed with `SetWindowPos(insert_after)` | Claude | Same result, avoids a style-flip from POPUP→CHILD |
| T5 | Overlay recreated on `TaskbarCreated` | Claude | It dies with Explorer because its parent is Explorer's |
| T6 | Frames tagged with a generation counter; stale ones dropped | Claude | Rapid wallpaper/intensity changes |
| T7 | Blur worker = fresh thread per request (no pool) | Claude | Rare events; simplest |
| T8 | Non-Fill wallpaper positions (Fit, Stretch, Tile, Center, Span) are treated as Fill for now — TODO | you allowed TODOs | — |
| T9 | Settings file is a hand-parsed `key=value` ini (no serde) | Claude | Three values; avoids deps |
| T10 | Tray icon uses the stock application icon for now (TODO: custom .ico) | Claude | No art asset yet |
| T11 | `EVENT_OBJECT_LOCATIONCHANGE` is also hooked (OBJID_WINDOW only) | Claude | Needed so MaximizedOnly reacts to maximize/restore; the 100 ms debounce absorbs drag noise |
| T12 | Logging: `log!` macro → stderr in debug builds (console present), no-op in release | Claude | Spec: console only in debug |
| T13 | Single instance via mutex `Local\blurwall-single-instance` | you | — |

## Build process

| # | Decision | By |
|---|---|---|
| B1 | Opus orchestrates (docs, scaffold + interfaces, review, integration); Sonnet workers write the Win32 modules; Haiku writes config, unit tests and README | you |
| B2 | Opus writes the shared skeleton first so workers code against fixed signatures in parallel | Claude |

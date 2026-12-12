# blurwall — Architecture

blurwall is a Windows 10/11 tray utility that fades a blurred copy of the wallpaper in
between the wallpaper and the desktop icons whenever app windows are open (according to the
selected *blur mode*), and fades it back out when the desktop is clear.

## Process / threads

```
┌──────────────────────────── UI thread (main) ─────────────────────────────┐
│  message loop (GetMessageW)                                                │
│                                                                            │
│  Controller window (hidden top-level, class "blurwall_controller")         │
│    • tray icon + context menu                                              │
│    • WM_SETTINGCHANGE(SPI_SETDESKWALLPAPER) → rebuild frame                │
│    • WM_DISPLAYCHANGE / WM_DPICHANGED       → reattach + rebuild frame      │
│    • "TaskbarCreated"                        → re-add tray, reattach        │
│    • TIMER_DEBOUNCE (100 ms)                 → detect::evaluate()           │
│    • WM_APP_FRAME_READY                      → overlay::set_frame()         │
│                                                                            │
│  WinEvent hooks (out-of-context; callbacks run on this thread)             │
│    → (re)start TIMER_DEBOUNCE on the controller                            │
│                                                                            │
│  Overlay window (WS_CHILD | WS_EX_LAYERED, child of Explorer's desktop)    │
│    • WM_PAINT: BitBlt the DIB (AlphaBlend for crossfade)                   │
│    • TIMER_FADE (16 ms): steps progress p toward target, hides at 0        │
└────────────────────────────────────────────────────────────────────────────┘
        ▲ PostMessageW(controller, WM_APP_FRAME_READY, generation, Box<Frame>)
┌───────┴──────── blur worker thread (one per rebuild request) ─────────────┐
│  CoInitializeEx(MTA) → IDesktopWallpaper → per monitor: load, position→canvas,   │
│  per-level downscale, Gaussian blur, upscale → one virtual-screen buffer/level │
└────────────────────────────────────────────────────────────────────────────┘
```

Every request carries a monotonically increasing `generation`. The controller ignores (and
frees) frames whose generation is older than the latest request, so quick successive
wallpaper or intensity changes never paint stale images.

## Desktop window layouts (desktop.rs)

After sending `0x052C` to `Progman` (via `SendMessageTimeoutW`), one of two layouts exists.
Detection is structural, never by OS version.

**Legacy (pre-24H2)**
```
Desktop
 ├─ WorkerW            ← contains SHELLDLL_DefView (icons)
 │    └─ SHELLDLL_DefView
 ├─ WorkerW            ← next sibling: draws wallpaper   → our parent
 └─ Progman
```
Target: `parent = that next WorkerW`, `insert_after = None (HWND_TOP inside it)`.

**Modern (24H2+ / 26H2 on this machine)**
```
Progman
 ├─ SHELLDLL_DefView   ← icons (may be absent if "Show desktop icons" is off)
 └─ WorkerW            ← wallpaper
```
Target: `parent = Progman`, `insert_after = SHELLDLL_DefView` (we sit directly beneath the
icons and above the WorkerW). If `SHELLDLL_DefView` is absent, we are placed at `HWND_TOP`
within Progman. If it appears later (user re-enables icons), Explorer creates it above us.

If neither layout is found, `desktop::dump_tree()` logs the class names and hierarchy of
`Progman`, its children, and every top-level `WorkerW` sibling, and the app keeps running
with the overlay detached (it retries on the next display/Explorer event).

**Explorer restart:** our overlay is a child of an Explorer-owned window, so it is destroyed
when Explorer dies. On `TaskbarCreated` the controller re-adds the tray icon, recreates the
overlay against a fresh target, and re-sends the current frame.

## Coordinates and DPI

The process is Per-Monitor-V2 DPI aware (manifest), so all coordinates are physical pixels.
The frame covers the virtual screen: origin `(SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN)`, size
`(SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN)`. Monitor rects from `IDesktopWallpaper::GetMonitorRECT`
are offset by the virtual origin when composed. The overlay is positioned by converting the
virtual-screen origin with `ScreenToClient(parent)`.

## Modules and their public interfaces

| Module | Owns | Public API (contract — see source doc comments) |
|---|---|---|
| `main.rs` | message loop, controller window, tray, app state, logging macro | `log!` macro, `WM_APP_FRAME_READY`, timer IDs |
| `config.rs` | settings + persistence | `Config` (enabled, mode, animation, blur 0–100, dim 0–100), `BlurMode`, `Animation`, `blur_sigma()`, `Config::load()`, `Config::save()` |
| `desktop.rs` | finding where to attach | `Target`, `Layout`, `find_target()`, `dump_tree()`, `virtual_screen_rect()` |
| `wallpaper.rs` | load, position, blur, dim, compose | `Frame`, `BuildParams { blur, levels, dim }`, `spawn_build(notify, generation, params)`, `build_frame(params)` |
| `settings.rs` | themed Settings window (custom-painted, GDI+ AA shapes) | `open()`, `close()`, `is_open()`, `refresh()` |
| `autostart.rs` | Start with Windows (HKCU Run key) | `is_enabled()`, `set_enabled()` |
| `overlay.rs` | the blur window, paint, fades | `create()`, `destroy()`, `is_alive()`, `hwnd()`, `set_frame()`, `set_visible()`, `set_animation()`, `reposition()` |
| `detect.rs` | event hooks + window filtering, ignored apps, fullscreen detection | `Hooks` (unhooks on Drop), `install()`, `evaluate(mode, own, ignore)`, `is_real_app_window()`, `open_app_names()`, `fullscreen_app_active()` |

## Blur modes

| Mode | Blurred when… |
|---|---|
| `Always` | always (while enabled) |
| `Focused` | the foreground window is a real app window. Desktop focused → sharp. Taskbar / Start / Alt-Tab / tray focused → **no change** |
| `AnyWindow` (default) | at least one real app window is visible and not minimized |
| `MaximizedOnly` | at least one real app window is maximized (`IsZoomed`) or covers its whole monitor |

"Real app window" = top-level, visible, not `IsIconic`, not DWM-cloaked, no `WS_EX_TOOLWINDOW`,
non-zero size, root owner is itself (or has `WS_EX_APPWINDOW`), and class not in
{`Progman`, `WorkerW`, `Shell_TrayWnd`, `Shell_SecondaryTrayWnd`, `Windows.UI.Core.CoreWindow`,
our own classes}.

## Blur strength and animation

Blur is a percentage 0–100 (Settings ▸ Blur, ini `blur=`, default 30). `blur_sigma(blur) = 14 × blur/100`
is the Gaussian sigma on the **8× downscaled** image, so the strongest level's full-resolution sigma is
`S = 8 × blur_sigma` (30% ≈ 34 px, 100% ≈ 112 px). 0% skips blurring entirely (levels are the
positioned canvas, still dimmed). Dim is 0–100% (ini `dim=`); level k of n is darkened by dim·k/n %,
so 100% dim reaches black at the strongest level. Slider changes rebuild 150 ms after the last change.
Legacy `intensity=` values migrate: super_light 7, light 14, medium 29, strong 50, extra_strong 79.

### Animation modes (`Animation`, Settings ▸ Animation, ini `animation=`)

| Mode | Behaviour | Levels built |
|---|---|---|
| `Smooth` (default) | the wallpaper gets progressively blurrier ("blur builds up", like phone launchers), 250 ms | 5 (`SMOOTH_LEVELS`) |
| `Fade` | blurred copy fades in via window opacity, 200 ms (`FADE_MS`) | 1 |
| `Off` | instant, no timer | 1 |

**Levels.** A `Frame` holds `levels: Vec<Vec<u8>>` (top-down BGRA, lightest → strongest; the last
is the full intensity). For level k of n the target full-resolution sigma is `s_k = S × k / n`.
Each level picks a downscale `d = clamp(round(s_k / 2), 1, 8)` and blurs the 1/d image with sigma
`s_k / d` (so light levels stay sharp-detailed and cheap levels use bigger shrinks); the result is
upscaled to the monitor size. Decode and fill-crop happen once per monitor and are shared by all
levels. With n = 1, Medium gives d = 8, sigma 4 as before. Memory is ≈ 8 MB per level at 1080p
(×2 while an intensity crossfade holds the previous strongest level), so Smooth ≈ 40 MB.

**Rendering rule.** The overlay keeps a progress `p` (0 sharp … 1 blurred), moved time-based and
eased toward its target. With n levels:
- Fade, or n = 1: window alpha = p, paint the strongest level.
- Smooth: `x = p × n`. If x ≤ 1: window alpha = x, paint level 0 (so it fades in as the lightest
  blur). Otherwise window alpha = 1, `seg = x − 1`, `lo = min(floor(seg), n − 2)`, `f = seg − lo`;
  BitBlt level[lo], then AlphaBlend level[lo+1] with SourceConstantAlpha = f × 255. The window is
  invalidated each tick while p changes; the window is hidden when p reaches 0.

Changing intensity (or animation) rebuilds the frame. If the overlay is fully shown (p = 1, not
Off), the previous *strongest* level is kept and the new strongest is crossfaded over it for ~200 ms.
Otherwise the new frame just replaces the old one.

## Re-entrancy rule

State lives in `thread_local! RefCell`s. **Never hold a `borrow_mut()` across a Win32 call that
can synchronously send messages to our own windows** (`SetWindowPos`, `ShowWindow`,
`DestroyWindow`, `SetParent`, `TrackPopupMenu`, `UpdateWindow`, `CreateWindowExW`). Copy what you
need out of the borrow, drop it, then call Win32.

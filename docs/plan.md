# blurwall — Build Plan

Roles: **Opus** = orchestrator (plan, interfaces, review, integration, final verification).
**Sonnet** = implementation workers for the Win32-heavy modules. **Haiku** = small/mechanical
work (config, unit tests, README).

Rules for all workers
- Only edit the files you own. Other modules may be mid-edit; ignore compile errors whose
  path isn't one of your files.
- Don't change public signatures defined in the skeleton. If one is wrong, stop and report.
- Verify every `windows` 0.101 signature against the crate source in
  `~/.cargo/registry/src/*/windows-0.101.0/` (or docs.rs) instead of guessing; add any Cargo
  features you need to `Cargo.toml` and report which.
- Keep `unsafe` blocks small, each with a `// SAFETY:` comment.
- Follow the re-entrancy rule in architecture.md.
- Finish with `cargo check` showing no errors or warnings in your files.

## Phase 0 — Orchestrator (Opus)
1. Docs: plan.md, architecture.md, decision.md. ✅
2. Scaffold: `Cargo.toml`, `build.rs`, `blurwall.rc`, `blurwall.exe.manifest`, and every
   module as a stub with the final public signatures + doc comments (`todo!()` bodies).
3. `cargo check` passes on the skeleton (warnings about unused items allowed).

## Phase 1 — Parallel workers
| Task | Owner | File(s) |
|---|---|---|
| 1a config: load/save ini, defaults, sigma table | Haiku | `src/config.rs` |
| 1b desktop: 0x052C, layout detection, Target, dump_tree | Sonnet | `src/desktop.rs` |
| 1c wallpaper: IDesktopWallpaper, Fill crop, blur, compose, worker thread | Sonnet | `src/wallpaper.rs` |
| 1d overlay: window class, DIBs, paint, fade + crossfade timers | Sonnet | `src/overlay.rs` |
| 1e detect: WinEvent hooks, debounce trigger, window filter, mode evaluation | Sonnet | `src/detect.rs` |
| 1f main: controller window, tray + menu, mutex, app state, wiring | Sonnet | `src/main.rs` |

## Phase 2 — Integration (Opus)
1. `cargo build` → fix all errors and warnings (dispatch a Sonnet fixer for module-local issues).
2. Review each module against architecture.md (re-entrancy, cleanup, unsafe comments).

## Phase 3 — Tests + docs (Haiku, parallel)
1. Unit tests: config round-trip/parse, Fill-crop math in wallpaper (pure function),
   class-name exclusion in detect (pure function). `cargo test`.
2. README: build, run, add-to-startup.

## Phase 4 — Verification (Opus)
1. `cargo build` and `cargo build --release` clean, `cargo test` green.
2. Run the debug build; read the log (attach layout found, frame built, state transitions).
3. Hand the user the manual checklist: blur in/out, icons above blur, wallpaper change,
   Explorer restart, multi-monitor (not testable on this single-monitor machine), each mode,
   each intensity.

## Round 2 (2026-12-12)
| Task | Owner | File(s) |
|---|---|---|
| All wallpaper positions + dim pipeline (`BuildParams`) | Sonnet | `src/wallpaper.rs` |
| Icon generator + .ico assets + resource script | Haiku | `examples/gen_icon.rs`, `assets/`, `blurwall.rc` |
| Start with Windows, Dim menu, tray icon loading | Sonnet | `src/autostart.rs`, `src/main.rs`, `src/config.rs` |
| Integration, docs, verification | Opus | — |

## Round 3 (2026-12-12)
| Task | Owner | File(s) |
|---|---|---|
| Icon recolour to palette | Haiku | `examples/gen_icon.rs`, `assets/` |
| Blur/Dim 0–100% + migration | Sonnet | `src/config.rs`, `src/wallpaper.rs` |
| Themed Settings window, slim tray menu | Sonnet | `src/settings.rs`, `src/main.rs` |
| Integration, preview review, docs | Opus | — |

## Round 4 (2026-12-12)
| Task | Owner | File(s) |
|---|---|---|
| Ignored apps + fullscreen pause logic | Sonnet | `src/config.rs`, `src/detect.rs`, `src/main.rs` |
| Settings UI: pause switch, ignored-apps list | Sonnet | `src/settings.rs` |
| CI workflow + badge | Haiku | `.github/workflows/ci.yml`, `README.md` |
| fmt/clippy clean-up, integration, docs | Opus | — |

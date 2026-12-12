# blurwall

<img src="assets/blurwall-256.png" width="96" alt="blurwall icon">

blurwall is a small Windows 10/11 tray utility that blurs the wallpaper behind your desktop icons while app windows are open. When the desktop is clear again, the sharp wallpaper fades back in. Transitions take about 250 ms (see Animation), and the blur sits between the wallpaper and the icons, so the icons stay sharp.

## Download (no Rust needed)

Grab the latest `blurwall-<version>-windows-x64.exe` (or the `.zip`) from the
[Releases page](https://github.com/Manavsharma7017/blurwall/releases/latest) and run it. There's
nothing to install, and it needs only Windows 10 or 11 (64-bit). The exe isn't code-signed, so
SmartScreen may warn the first time: click **More info → Run anyway**. `SHA256SUMS.txt` on the
release lets you verify the download.

## Making a release (maintainers)

Bump `version` in `Cargo.toml`, commit, then tag and push:

```
git tag v0.1.0
git push origin v0.1.0
```

GitHub Actions (`.github/workflows/release.yml`) runs the tests, builds the exe with a statically
linked C runtime, and publishes the release with the exe, a zip, and checksums.

## Building from source

### Requirements

- Windows 10 or 11
- Rust stable with the MSVC toolchain (`x86_64-pc-windows-msvc`). Install with `rustup default stable-x86_64-pc-windows-msvc`.
- Visual Studio Build Tools with the "Desktop development with C++" workload (provides the MSVC linker and the Windows SDK).

### Build

```
cargo build            # debug build; shows a log console
cargo build --release  # release build; no console
```

The release binary is `target\release\blurwall.exe`.

## Run

Double-click `blurwall.exe` or run it from a terminal. A tray icon appears. Right-click it for the menu:

- **Enabled**: turns blurring on or off.
- **Blur mode ▸**
  - Always
  - When an app is focused
  - When any app window is open (default)
  - Only when a window is maximized
- **Start with Windows**: adds/removes blurwall from your startup apps (registry Run key for the current exe; re-tick it if you move the exe).
- **Blur intensity ▸**: Super light, Light, Medium (default), Strong, Extra strong.
- **Animation ▸**: Smooth (default; the wallpaper visibly gets blurrier, like phone launchers), Fade only, Off (instant). Smooth keeps 5 pre-blurred levels in memory (~40 MB at 1080p).
- **Dim ▸**: Off (default), 10%, 20%, 30%, 40%. Darkens the blur so icon labels stand out; in Smooth mode it deepens along with the blur.
- **Exit**

Double-clicking the tray icon toggles Enabled.

Settings are saved to `blurwall.ini` next to the exe. If that folder is not writable, they are saved to `%APPDATA%\blurwall\blurwall.ini`. Only one instance runs at a time.

## Add to startup

**a. Startup folder (simplest)**
Press Win+R, type `shell:startup`, and place a shortcut to `blurwall.exe` in the folder that opens.

**b. PowerShell one-liner**
Replace the path in `$exe` with the real location of the exe:

```powershell
$exe = "C:\path\to\blurwall.exe"; $s = (New-Object -ComObject WScript.Shell).CreateShortcut("$([Environment]::GetFolderPath('Startup'))\blurwall.lnk"); $s.TargetPath = $exe; $s.WorkingDirectory = Split-Path $exe; $s.Save()
```

**c. Registry Run key**

```
reg add HKCU\Software\Microsoft\Windows\CurrentVersion\Run /v blurwall /t REG_SZ /d "C:\path\to\blurwall.exe" /f
```

To remove it:

```
reg delete HKCU\Software\Microsoft\Windows\CurrentVersion\Run /v blurwall /f
```

## Troubleshooting

- Run the debug build (`cargo run`) to see the log in the console.
- If the blur does not appear, the log prints the desktop window tree: `Progman`, its children, and the top-level `WorkerW` windows, with `SHELLDLL_DefView` (the icon host) where present. Include this tree when reporting a problem.
- If Explorer has been restarted or the desktop was rebuilt, run `taskkill /f /im explorer.exe && start explorer`. blurwall re-attaches automatically after that.

## Known limitations

- All wallpaper positions (Fill, Fit, Stretch, Tile, Center, Span) are supported. Slideshow/Spotlight use the cached TranscodedWallpaper.
- The exe is not code-signed (SmartScreen may warn once).
- Spotlight and slideshow wallpapers are read from the TranscodedWallpaper cache, so the blurred image follows whatever Windows has cached.

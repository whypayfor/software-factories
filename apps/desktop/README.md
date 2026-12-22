# Factories desktop app

This is the Tauri 2 shell for Windows. It starts the local loopback proxy from
`crates/sf-desktop-core`, serves the built `web/dist` files through that
proxy, and opens one window at the proxy's one-time launch URL. There is no
local node yet, no Tauri commands and no capabilities for the page.

## Prerequisites on Windows

- Windows 10 or 11 x64 with Microsoft Edge WebView2 (included in Windows 10
  from version 1803 and in Windows 11).
- Rust 1.99.1 with the MSVC toolchain and Microsoft C++ Build Tools with the
  "Desktop development with C++" workload.
- Node.js 22 and pnpm 12.
- Tauri CLI 2.13.1: `cargo install tauri-cli --version 2.13.1 --locked`.

## Build and run

From the repository root, build the web UI first:

```powershell
cd web
pnpm install --frozen-lockfile
pnpm build
```

Then build the desktop app and installer:

```powershell
cd apps\desktop\src-tauri
cargo tauri build
```

The NSIS installer is written to
`apps\desktop\src-tauri\target\release\bundle\nsis\`. For a development run
after building `web/dist`, use `cargo tauri dev` from the same directory.

The crate is not a member of the root Cargo workspace because Tauri needs
system WebView libraries the Linux workspace build does not use. It has its
own `Cargo.lock`.

## Releases

Publishing a GitHub release with a tag such as `v1.2.3` builds the installer
with that version and attaches it as `factories-desktop-windows-x64.exe`, with
its SHA-256 next to it. The newest one is always at
<https://github.com/whypayfor/software-factories/releases/latest/download/factories-desktop-windows-x64.exe>.
The app does not update itself: run the newer installer over the old one.

The installer is unsigned for now, so Windows SmartScreen will warn when it
is first run. Code signing will be added later.

## What it stores and where

- `instances.json` in the app data directory,
  `%APPDATA%\dev.whypayfor.factories\instances.json`. It holds saved instance
  URLs, labels, account emails and the active instance, never tokens.
- `zoom.json` in the app data directory,
  `%APPDATA%\dev.whypayfor.factories\zoom.json`. It holds the chosen text size
  as `{"percent":125}`, and defaults to 100 when missing or invalid.
- Instance bearer tokens in the Windows Credential Manager under the service
  `sf-desktop`, with the normalised instance URL as the account name.
- `desktop.log` in the app log directory,
  `%LOCALAPPDATA%\dev.whypayfor.factories\logs\desktop.log`. The file is
  truncated on each start and never contains tokens, the launch secret or
  URLs with query strings.
- The built web UI is bundled as the Tauri resource directory `web` and served
  by the loopback proxy. The page origin is limited to
  `http://127.0.0.1:<port>`; other links open in the system browser.

- Theme choices and the downloaded speech model in the webview's own storage,
  which is kept per origin. The proxy therefore listens on port 27653, or
  27654 or 27655 when that is taken, and only then on a random port.

Uninstalling the app removes the installed files. Credential Manager entries
and the app data and log directories are left in place.

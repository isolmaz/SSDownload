<p align="center">
  <img src="assets/app-icon.svg" width="88" alt="SSDownload icon">
</p>

<h1 align="center">SSDownload</h1>

<p align="center">
  A Windows download manager for files, video and audio. A browser extension adds a download button to videos and sends the media to the app.
</p>

<p align="center">
  <a href="https://github.com/isolmaz/SSDownload/releases/latest"><img src="https://img.shields.io/github/v/release/isolmaz/SSDownload?label=download" alt="Latest release"></a>
  <img src="https://img.shields.io/badge/Windows-10%20%7C%2011%20x64-0078d4" alt="Windows 10 and 11, 64-bit">
  <a href="https://github.com/isolmaz/SSDownload/actions/workflows/ci.yml"><img src="https://github.com/isolmaz/SSDownload/actions/workflows/ci.yml/badge.svg?branch=main" alt="CI status"></a>
  <a href="LICENSE.txt"><img src="https://img.shields.io/badge/license-MIT-green" alt="MIT license"></a>
</p>

<p align="center">
  <img src="docs/media/video.gif" width="860" alt="In the Classic theme, the SSDownload button on a video is dragged to another spot on the player and its menu is opened and closed without a choice. Clicking the button opens the quality picker, 720p is chosen, Download turns the picker into the download's window, and the download then runs in the queue beside other jobs and ends with a completion card.">
</p>

## Features

- **Downloads** over up to 16 connections per file (8 by default). A download resumes only when the server proves the file is unchanged, and it never overwrites an existing file. A file downloaded over HTTP(S) is checked against the SHA-256 its source publishes, when there is one.
- **Video and audio** from the page you are watching: choose the quality, container, audio and subtitle tracks, or save as MP3. If you like, the file gets its title, cover and chapters. Every result is checked with ffprobe and FFmpeg before it is published. Live streams are recorded, from their beginning where the site keeps it, and a live recording can be finished early with what was recorded so far.
- **Browser extension** for Chrome and Edge (130 or later) and Firefox (153 or later): a download button on videos, right-click entries and optional download takeover.
- **Queue:** drag to reorder, pause and resume, speed limits, a mini panel, completion cards and tray controls.
- **Themes:** Classic (the default) and Modern, each in light and dark or following Windows' light or dark mode.
- **For larger jobs:** named queues with time windows, folder rules, batch ranges, a site explorer, a command line and signed updates that install after you accept them.
- **Privacy:** no account, no telemetry and no SSDownload server. The app connects only to the sources you download from and to GitHub, for updates and media support. See [PRIVACY.md](PRIVACY.md).

<p align="center">
  <img src="docs/media/light-dark.gif" width="860" alt="Setting the color mode to Dark in Settings turns the Classic window dark at once. In the dark window, a waiting download is dragged to the top of the queue, one running download is paused with the Pause / Resume button and resumed from the mini panel, and the tray menu sets a speed limit of 1 MB/s.">
</p>

<p align="center">
  <img src="docs/media/themes.gif" width="860" alt="In the Modern theme, Settings sets Theme to Classic, which applies after a restart, and the window then changes to Classic in place.">
</p>

## Install

1. Download **`SSDownload-<version>-Setup.exe`** (or the portable ZIP) from the [latest release](https://github.com/isolmaz/SSDownload/releases/latest) and run it. No administrator rights are needed. Package managers work too: `winget install isolmaz.SSDownload` runs the same Setup (a release reaches winget a few days later, after Microsoft's review), and `scoop bucket add isolmaz https://github.com/isolmaz/scoop-bucket` followed by `scoop install isolmaz/ssdownload` installs the portable copy.
2. The installer adds the browser extension to Chrome and Edge. The next time you open the browser, click **Enable extension** on its "New extension added" notice. No notice? Add it from the [Chrome Web Store](https://chromewebstore.google.com/detail/hgndggnlfpnflkmnbddmcnfniamckham), or use **Tools → Browser setup** to load the bundled copy without the store. In Firefox, add it from [Firefox Add-ons](https://addons.mozilla.org/firefox/addon/ssdownload/); the app registers the connection to Firefox.
3. On its first start the app downloads media support (yt-dlp, FFmpeg, Deno), each file verified against its published SHA-256. The setup wizard shows the progress, and you can go on while it runs.

The builds are not code-signed yet, so SmartScreen may warn on first run. The release page lists the SHA-256 of every file. Installed copies update themselves after you accept the signed update.

The app speaks **Turkish, English, Arabic, Spanish, Portuguese (Brazil), French, German, Indonesian, Romanian, Simplified Chinese, Polish and Ukrainian**. It starts in your Windows display language (English when Windows uses another one), and **Settings → General** switches it. In Arabic the windows are laid out right to left. The browser extension, the command line and the installer speak the same languages. The extension and the command line follow the app's choice; the extension's name and summary in the store and on the browser's extensions page follow the browser's language.

## Documentation

| | |
|---|---|
| [User guide](docs/GUIDE.md) | Menus, settings, shortcuts, recovery and the command line |
| [Privacy](PRIVACY.md) | What is stored, and the only connections the app makes |
| [Security](SECURITY.md) | Security model and how to report a vulnerability privately |
| [Contributing](CONTRIBUTING.md) | Building from source, local checks and code layout |

## Build from source

Requires Windows 10/11 x64, the Visual Studio C++ Build Tools and [rustup](https://rustup.rs).

```powershell
cargo build --release --locked
```

Checks run locally with `scripts\check.ps1` and on every pull request in GitHub Actions. See [CONTRIBUTING.md](CONTRIBUTING.md) for details.

The Firefox add-on in `browser\firefox` is generated from the Chrome and Edge sources in `browser\chromium`: edit that folder and run `python scripts\sync-firefox-extension.py`, which writes the Firefox copy (add `--check` to verify the two agree). Only `browser\firefox\manifest.json` is kept by hand; the extension tests fail when it differs from the Chromium manifest in anything but the browser-specific keys. No extra build tool is needed for it.

## License

[MIT](LICENSE.txt). yt-dlp, FFmpeg and Deno are not bundled; the app downloads them from their GitHub releases (FFmpeg from [FFmpeg-Builds](https://github.com/FFmpeg-Builds/FFmpeg-Builds)). The Setup and the ZIP contain the licenses of the linked libraries in [THIRD-PARTY-NOTICES.txt](https://github.com/isolmaz/SSDownload/blob/main/THIRD-PARTY-NOTICES.txt); **Help → About → Licenses** opens them.

Download only content you have the right to download. DRM-protected streams are not supported.

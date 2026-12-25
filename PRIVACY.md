# Privacy

SSDownload is a local Windows application. It has **no account, no sign-in, no cloud service, no telemetry, no analytics and no advertising**. There is no SSDownload server that receives your data. This page describes what the app and its browser extension actually do.

## What stays on your computer

- Your profile lives in `%LOCALAPPDATA%\SSDownload`: the download queue, settings, logs and the media tools.
- The queue, completion journals, site logins and the proxy password are encrypted with Windows DPAPI, so only your Windows account can open them. The other settings are stored in the same folder unencrypted: among them the hosts and user names of site logins, the proxy's address, the addresses in **Sync manager** with their query strings, the hosts and folders of **Folder rules**, the sites left to the browser and the quality you last chose for a site.
- When a download completes, its cookies, request headers and page markup are removed from the stored record.
- With **Write title, cover and chapters into media files** (off by default) the finished file itself holds the address of its page, without a user name and password but with its query string. Whoever you give the file to can read it.
- Logs record addresses without credentials, query string or fragment. Their level, and whether site names are kept, are set in Settings. A line from the browser extension about a page you only opened is kept without its site name, also when an older extension sends one. A **Report problem** or **Diagnostics** package leaves out the extension's lines about sites that none of the downloads in the list is from, and writes your Windows user folder, which carries the name of your account, as `%USERPROFILE%`.
- **Report problem** and **Tools → Diagnostics** write a folder and ZIP to your disk only when you ask. They are never uploaded; review them before sharing. A **Report problem** folder can hold the failing page's markup (`sayfa.html`), unredacted except that your Windows user folder is written as `%USERPROFILE%`, as in every file of the package: the copy the browser handed over or, without one, the page read once by the app from its address without query or fragment, with no cookies, credentials or referer. The markup is stored as inert escaped text in a script-free document, not as executable HTML.

## Network connections

SSDownload connects only to:

- **The sources you download from**, and the address the media analysis names for the preview picture in the picker and, if you have it written into the file, the cover (asked for without cookies), through your proxy if you set one (FTP only through a SOCKS5 proxy; if the proxy cannot be used at start, the app warns and connects directly). Site credentials and headers never go to another origin after a redirect, except the browser-neutral `Accept`, `Accept-Language` and `User-Agent`.
- **Digest files next to a download:** when you gave no SHA-256 and the source states no `Repr-Digest` for a file of at least 1 MiB, the app asks the server of the address you gave for two small files, `<file>.sha256` and `SHA256SUMS` in the file's folder, to verify the finished file. That takes at most two requests and 15 seconds for each download of the file, so at most four requests when a file that did not match is downloaded again. The requests go only to that server, never to another host a redirect led to. They carry the download's own request headers and your allowed session cookies for it, and nothing else about you. An answer over 64 KiB is discarded.
- **GitHub, for updates:** at most once a day it reads the signed `version.json` of the latest [release](https://github.com/isolmaz/SSDownload/releases) over HTTPS. Turn this off in **Settings → General**. An update is downloaded and installed only after you accept it.
- **GitHub, for media support:** to install the media tools, and to refresh an installed set that is a week old or older while the app runs, from their GitHub releases over HTTPS: [yt-dlp](https://github.com/yt-dlp/yt-dlp), [Deno](https://github.com/denoland/deno) and the [FFmpeg builds](https://github.com/FFmpeg-Builds/FFmpeg-Builds). Each file must match the SHA-256 checksum published with that release.

GitHub, like any web server, sees the IP address of the computer that requests a file.

The installer also registers the extension with Chrome and Edge (`HKCU\Software\Google\Chrome\Extensions` and `HKCU\Software\Microsoft\Edge\Extensions`). The browser itself then downloads and updates the extension from the [Chrome Web Store](https://chromewebstore.google.com/detail/hgndggnlfpnflkmnbddmcnfniamckham), as it does for any store extension; SSDownload makes no connection for this. For Firefox, it writes the native messaging host manifest `com.ssdownload.desktop.firefox.json` and its `HKCU\Software\Mozilla\NativeMessagingHosts\com.ssdownload.desktop` key for your Windows user, which lets a Firefox add-on on this computer reach the app. Uninstalling removes these entries: Chrome and Edge then remove their store extension, while a Firefox add-on you loaded yourself stays until you remove it in Firefox.

## Browser extension

- The extension sends data **only to the SSDownload app on the same computer**, through the browser's native messaging channel.
- **Browsing alone sends no address, no title and no site name.** Without an action of yours the app receives:
  - the question which features it offers, at most once a minute while it answers (when the extension starts, when you open, load or switch tabs, and for three hours after a handover);
  - the extension's version, for the app's log (in Firefox only with your permission, see the table below);
  - for a page whose players gave no usable source, a log line with counts and browser capabilities. It does not name the page, and none is sent while **Detection** is off or for an incognito tab, in Firefox also not without that permission.
- **What the extension learns from the app:** the answer to that question holds the usage modes, the settings for site entries and for taking over downloads, the interface language and the number of completed downloads. For each download that waits for a new source address, it also holds the ID, the name and the address of its page without credentials, query string and fragment, so that its right-click menu can offer to renew the source.
- **When you hand something over** (a link, the picker, a page or a taken-over browser download), the app receives:
  - the address of the file, stream or page, and the address of the page or frame it is on;
  - a suggested file name, from the title of the video or page or from the browser's download;
  - the addresses, languages and labels of the player's subtitle files;
  - the request headers the browser used (Referer, Origin, Accept, Accept-Language, User-Agent), only when it made the request in the last two minutes;
  - the browser's numbers for the frame, the document and the player;
  - for the picker, the page's markup (at most 192 KiB), used only for a local error report.
- **Download all links of this page** reads the links of the page only after you choose it. The app then receives the addresses of the page's HTTP, HTTPS and FTP links (at most 2,000), the text of each (at most 200 characters) and the address of the page or frame they are on. No cookie, request header or page markup goes with them.
- For a video in a frame, and only when no other frame of the tab holds a player, an embed or a sign of a player, a handover also carries the address of the tab that holds the frame. The app uses it only when its media component cannot use the frame's own address.
- A taken-over browser download carries the address the file comes from, the address it was redirected from, the address of the page it came from (its referrer) and the browser's file name.
- A handover, also one that fails, adds lines with the site names of its addresses to the app's log. The extension sends no picture.
- When a page loads an HLS playlist and does not show the extension what it holds, the extension requests that playlist once more from the same address, without a click, without cookies and up to 512 KiB, to tell a video's qualities from separate videos. It never does so for an incognito tab or while **Detection** is off.
- No `Cookie` or `Authorization` header is copied from network observation. A site's cookies are read **only after you allow it for that site** (**Allow session cookies for this site**, or the entry that names the site of an embedded player) and are sent with the downloads from that site. Only cookies the browser would send with the same request are taken: for a host of another site none that its site keeps to itself (the `SameSite` attribute), and none for what a sandboxed frame loads. Known limit: the extension cannot see whether your browser blocks third-party cookies, so in Chrome and Edge a host of another site may get one of its own cookies that the browser would have held back. The permission can be withdrawn at any time. What you allow in an incognito tab counts only in incognito tabs and is forgotten when the browser closes.
- Taking over browser downloads is off by default, and incognito downloads always stay in the browser. Allowing session cookies for a site covers the downloads from that site, taken-over browser downloads included, until you remove it.
- A download the extension takes over carries no cookie unless the page it came from (its referrer) is a site you allowed; a download without a referrer carries none. For an allowed site it sends the ordinary (never partitioned) cookies of the browser's regular profile, in Firefox those of the download's container, that apply to the download address and, when it has the same origin, to the address it was redirected from. A download from another site than its page's carries no `SameSite=Strict` cookie. The download stays in the browser when that cookie store or the cookies cannot be verified. Known limits: a download started from an allowed site's frame embedded in another page counts as that site, because its referrer is the frame's address; and the browser does not tell whether a page loaded a download in a hidden frame, so it counts as a clicked link.
- To keep the browser's copy of a taken-over download until the app's job has received file bytes, the extension asks the app about all the downloads that still wait in one question, by the random IDs it made up for them (at most 100). For each ID the app answers whether it knows the download, the state of its job, whether file bytes have arrived and an error code if it failed. It sends no address, name or path back.
- To offer a player's subtitles, the extension notes the address of a subtitle file (WebVTT or SRT) the page's player has already loaded; it does not fetch or keep the file's text. A subtitle address on this computer or in your own network goes to the app only when the page itself is there. Known limit: this is judged by the address, not by where a public name leads.
- The extension contains no remote code. In the browser's storage it keeps only its on/off state, the interface language the app reported (one of its eleven languages), the app's lists of the file types and sites for taking over downloads, the sites where you hid the button in regular tabs, where you dragged the button on the player, the sites where you allowed session cookies in regular tabs (each with the ID of its cookie store and the time of the grant) and, for each taken-over download that still waits for the app's answer or for its job (at most 100 of each), the browser's download number and start time, the random ID, the host name of its address and whether the app is still asking you about it.
- In the browser's short-lived session storage it keeps per-tab discovery state: the addresses, titles and subtitle track addresses of the media a page loads, the addresses and titles of its frames and embeds, the host name of the tab they are in and the site names those documents declare, whether the page gave a sign of DRM, and the addresses, redirects and request headers (Referer, Origin, Accept, Accept-Language and User-Agent) of the page's media, XHR/fetch and other background requests, and the last 100 page addresses that answered a form, whose files stay in the browser.
- Also in session storage: the sites where you hid the button or allowed session cookies in incognito tabs, the random ID and tab of each right-click link download (with its time and two SHA-256 hashes: one of its address, file name and whether session cookies were sent with it, and one of the same together with those cookies; the cookies themselves are not kept) and of each picker launch (with the media address) it started, the count of completed downloads with the time of the last handover, and for each running browser transfer the app's request for it without cookies, request headers, page markup or destination folder, its authorization token and the tab, frame and document it runs in. No address in that request holds a user name or password, and its subtitle requests keep only the headers User-Agent, Accept, Accept-Language and Origin.

### What the Firefox add-on declares

Firefox tells you before the installation which data leaves an add-on, and Mozilla counts data for a program on the same computer as well. All of it goes **only to the SSDownload app on your computer**. There is no SSDownload server that could receive it.

| Data type in Firefox | What it is here | Why | Required or optional |
|---|---|---|---|
| Browsing activity (`browsingActivity`) | The address of the page or frame you hand something over from, of the tab that holds it, and of the page a taken-over download came from. | The app asks for the file as that page does, and finds the page again when an address has expired. | Required |
| Website content (`websiteContent`) | Addresses of files, streams, subtitles and links; titles and link texts; the request headers listed above; for the picker the page's markup; for downloads from a site you allowed, the cookies the browser would send with them; the media data of a browser transfer. | To download what you chose, under its name and with the access the page has. | Required |
| Website activity (`websiteActivity`) | That you chose a download, opened the picker or the app or, with the takeover on, started a browser download, and the questions about how those downloads go. | To start and follow the download. | Required |
| Technical and interaction data (`technicalAndInteraction`) | The extension's version and lines for the app's log: which step worked or failed, and for a handover the site names of its addresses. | To find the cause of a problem in the app's log or a **Report problem** folder. | Optional: Firefox asks when you install the add-on, and you can change it in the add-on's settings under **Permissions and data** at any time. When an installed version without this choice (1.12.1 or older) is updated, Firefox asks only about the required types, and this one stays off until you turn it on there. Without it only these lines are missing. |

The extension reads no passwords, and cookies only for downloads from a site you allowed: those of the server the file comes from, which can be another site's. Chrome and Edge have no such switch; there the app always gets the log lines.

### Extension permissions

| Permission | Why |
|---|---|
| `nativeMessaging` | The only connection to the SSDownload desktop app (`com.ssdownload.desktop`); every download runs there. |
| `contextMenus` | The right-click entries for links, media and pages. |
| `downloads` | Optional takeover of ordinary browser downloads (off by default). Chrome and Edge pause the download, Firefox goes on with it; it is removed from the browser when the first file bytes have arrived in the app or its job completed, and a handover that fails leaves it to the browser. |
| `tabs`, `webNavigation` | Read a tab's address and title and identify the tab, frame and document a video belongs to, so the picker opens for the player you used: the address decides the site for hiding the button and for session cookies, and the title names a video. When the page of a taken-over download is a site you allowed, the list of open tabs (only their IDs and whether they are incognito are used) finds the cookie store of the browser's regular tabs in Chrome and Edge. When a site sends a cookie only within itself (`SameSite=Strict`), the sites of the open tabs also tell those browsers' extension whether the page and the file are on one site; that stays in the browser. A download handed back to the browser is announced in the active tab. |
| `webRequest` | Notice the media files and manifests (HLS/DASH) a page loads, with the request headers listed above, and which addresses a form was sent to, so that their downloads stay in the browser. For a file that answers a tab's navigation, notice also whether a page or the browser itself opened its address (the header `Sec-Fetch-Site`, which stays in the browser): that decides which site's permission for session cookies counts. Nothing is blocked or modified. |
| `storage` | The data listed above: the settings and the waiting taken-over downloads in the browser's storage, and the per-tab discovery state, the IDs of started downloads and picker launches, the completed-downloads count and the running browser transfers in its short-lived session storage. |
| `alarms` | Resume an interrupted browser transfer, refresh the completed-downloads badge for a while after a handover and ask the app whether a taken-over download has arrived. |
| `cookies` (optional) | Requested only when you allow session cookies for one site. |
| Access to `http://*/*` and `https://*/*` | Media discovery must run on the page you choose. Page data goes nowhere except the local app. |

## Website

The project site [ssdownload.isolmaz.com](https://ssdownload.isolmaz.com) counts anonymous visits with cookie-free Cloudflare Web Analytics and keeps your language and light/dark choice in your browser (`localStorage`).

## Deleting your data

- Uninstalling keeps your downloaded files and your profile.
- Deleting `%LOCALAPPDATA%\SSDownload` removes the queue, settings, logs and media tools.
- A `.ssdownload-work` folder inside a download folder holds unfinished jobs and can be deleted when you no longer need them.

Questions: open an [issue](https://github.com/isolmaz/SSDownload/issues). Security problems: see [SECURITY.md](SECURITY.md).

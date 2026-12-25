# Security

## Reporting a vulnerability

Please report security problems **privately** through GitHub: **Security → Report a vulnerability** in this repository. Do not open a public issue, and do not include cookies, signed addresses or private files in a report. You will get an answer as soon as possible; fixes ship as a new release that installed copies offer as an update.

Supported version: the latest [release](https://github.com/isolmaz/SSDownload/releases/latest).

## Security model

**Local only.** The app, its command line and the browser extension talk through a per-profile named pipe that only the current Windows user can open. Clients open it at the identification level and write nothing until the process serving it is confirmed to run as the same user, so a pipe another user created under that name receives nothing. When another process already holds the name at startup, the app runs without the browser and command-line connection for that session and says so in an error message; restart the app once the name is free. Nothing listens on the network. The media tools reach the internet only through an authenticated loopback proxy owned by the app.

**Browser bridge.**

- The native messaging host accepts only the fixed extension ID `hgndggnlfpnflkmnbddmcnfniamckham`, length-limited JSON (1 MiB) and an allowlist of actions: ask what the app offers, add a download, analyze media, read the state of an analysis and open the picker, list a page's links, renew a source address, relay a browser transfer, show the window, add lines to the app's log, and ask for the state of up to 100 jobs in one question.
- The answer to what the app offers holds the usage modes, the settings for site entries and for taking over downloads (with its file types and sites), the interface language, the number of completed downloads and, for each job that waits for a new source address, its ID, its name and the address of its page without credentials, query string and fragment.
- A page's links only fill a window of the app, which checks them again. Nothing is downloaded before you choose links there. Log lines are limited in number, length and content, and are added only to the log.
- The question for the state of jobs names each job by the request ID the extension chose for its own add, or by the job ID of a job added without one. The answer holds, per ID, only whether the job exists, its state, whether file bytes have arrived and its error code, never an address, name or path. Asking never starts a closed app.
- To relay a browser transfer or renew a source address, the app hands back the job's request without its cookies, request headers, page markup and destination folder. What remains is the address, the address it was redirected from, referer, file name, page and frame identity, quality and track choices and subtitle requests. A subtitle request keeps its own headers, which a browser handoff limits to User-Agent, Accept, Accept-Language and Origin.
- The browser can never choose an output path, delete files, change settings or quit the app.
- The extension reads a site's cookies only after you allowed that site, from one verified cookie store. A download it takes over from the browser follows the same rule, with the download's referrer as the site (no referrer, no cookies), and stays in the browser when that store cannot be verified. A download started from an allowed site's frame embedded in another page counts as that site, because its referrer is the frame's address.

**Secrets at rest.** Queue records, completion journals, site logins and the proxy password are sealed with Windows DPAPI for the current user. Cookies, headers and page markup are removed from a job once it completes. Logs and error reports strip credentials, query strings and fragments from addresses. The page markup a **Report problem** folder may hold (`sayfa.html`) is kept as inert escaped text in a script-free document, so it cannot execute when opened; review it before sharing.

**Transfers.**

- HTTPS never downgrades on a redirect. Site headers and credentials never cross to another origin; only `Accept`, `Accept-Language` and `User-Agent` do.
- A file download whose answer is a web page that the server does not send as an attachment fails instead of saving the page. This holds when a redirect led to the page (a sign-in page, for example) or the page opens like one and the file's name, the one the server suggests included, has the extension of another file type (`report.pdf`), unless the file's name is a page's. The browser transfer refuses such a page the same way and never writes a web page for a video or audio job.
- When an address that a redirect led to expires (it answers 401, 403 or 410), the download asks the original address once more. It continues on the address the redirects lead to at that moment only if that address proves the same file (an equal strong ETag, or the same Last-Modified and size, checked with `If-Range`), is not a web page and does not downgrade HTTPS. Headers and credentials follow the same origin rules as the first request. The download asks again only after a byte came from the fresh address. Any other outcome ends it with the original refusal and keeps the part file.
- A download resumes only when the source proves it is unchanged, and only from bytes its resume record lists as flushed to disk. A one-connection record without a flushed length resumes from the length of the part file.
- A file name that comes from the server, a redirect, the address or the title of a media source is cut to its last path part. The characters Windows does not allow, control characters and invisible format characters (the bidirectional overrides that make a name ending in `.exe` read as `exe.txt`, for one) are replaced by `_`.
- Files are published atomically and are never run automatically; a program you set for finished files receives their path. A download never replaces an existing file. Only a synchronization does, and only when you turn on **Replace the old file** for it. Downloaded files carry the Windows "downloaded from the internet" mark.

**Published digests.**

- When you gave no SHA-256, a finished HTTP file is checked against the SHA-256 its source publishes. That is the `Repr-Digest` header of the response that delivered it (or of a probe request made before it) or, when neither states one and the file is at least 1 MiB, a `.sha256` or `SHA256SUMS` file next to the address you gave.
- The site that serves the file publishes the digest, so this detects damage in transit and a truncated body, not a malicious or compromised server, which can publish the digest of whatever it serves. Where that matters, give the SHA-256 you obtained from a separate trusted channel: it always takes precedence and nothing extra is requested.
- When the download is redirected, the bytes may come from another server, such as a mirror, while the two small files always come from the address you gave. A copy that is damaged or altered where it is stored, a mirror's included, is not refused when both downloads deliver the same bytes: it is kept with the note described below.
- The two small files are read from the origin of the address you gave (same scheme, host and port, even when the download was redirected elsewhere) with the download's own request headers, which never go to another origin. Redirects to another origin are not followed. Each download of the file uses at most two requests and 15 seconds (four requests when it is downloaded again, as below). A lookup that finds no free connection of the host in that time is skipped. A body over 64 KiB, a web page or an unclean line is ignored.
- A file that does not match is deleted and downloaded once more. If the second copy has the very bytes of the first, transfer damage is ruled out. The digest is then stale, describes another file, or the server's own copy is damaged, which the app cannot tell apart. The file is kept, as it would be with no digest, and the job carries a note naming the source of the digest. If the second copy differs from the first and does not match the digest either, the download fails with `SSD-TRF-003` and the file is never published.
- The re-download that was used is recorded in the job's work folder with the SHA-256 of the first copy, so closing the app does not grant another.

**Processes.** Helper programs are started with argument arrays, never through a shell, inside Windows job objects owned by the app, and they run only while a job needs them. A program you set for finished files is started the same way, without a shell, but on its own: it gets the file's path as one argument and the app neither waits for it nor ends it. Only you can set it, in Settings or with the command line; the browser extension cannot.

**Media tools.** yt-dlp, Deno and FFmpeg are downloaded over HTTPS from their GitHub releases, checked against the SHA-256 published with each release, installed atomically and checked again before each use. A new set becomes the active one only after an offline self-test of yt-dlp, FFmpeg and ffprobe on a generated clip passes; a failed refresh or self-test keeps the working set. yt-dlp runs with `--ignore-config` and `--no-plugin-dirs`, so neither the user's yt-dlp configuration nor a plugin from its default folders loads. The one plugin folder added back with `--plugin-dirs` belongs to that run: the app creates it new, writes its own plugin into it from the copy built into the executable, keeps the file open against changes and deletion while the run lasts, and removes the folder afterwards. When the folder cannot be made, holds anything else or the file's bytes differ, the app logs it and that run of yt-dlp goes without any plugin. yt-dlp may open `file:` addresses only in the manifests the app pinned itself. A site's media description that names a `file:` address, such as a network share, is refused.

## Updates

- At most once a day the app reads `https://github.com/isolmaz/SSDownload/releases/latest/download/version.json` and its `version.json.sig`.
- The signature is Ed25519 over the exact bytes of `version.json`, verified against the public key embedded in the app (`FEED_PUBLIC_KEY` in [`src/update.rs`](src/update.rs)). The private key never enters this repository.
- The downloaded Setup must match the SHA-256 in the signed feed before it runs. Only newer `major.minor.patch` versions are offered, and nothing installs without your consent.
- The update flow never deletes files: superseded or rejected downloads move to `<profile>\update-quarantine\`.
- The browser extension is distributed through the Chrome Web Store; Chrome and Edge install and update it from there. Its ID is fixed by the `key` in `browser/chromium/manifest.json`, and the store item keeps that ID.

The Windows binaries are not Authenticode-signed yet, so SmartScreen may warn when you run a downloaded copy. Compare its SHA-256 with the value on the release page.

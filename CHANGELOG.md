# Changelog

Release notes, one section per version. `ngit release publish` takes the
section matching the tag it publishes, so every release needs one here before
it is tagged.

## [Unreleased]

- A relay reachable over only one of IPv4 and IPv6 is connected to. Its
  addresses were tried in order with one ten-second timeout between them,
  so on a network where the first family's connections hang, the timeout
  ran out on it every time: shakespeare.wtf never once reached
  relay.nsite.lol. Address families now alternate, each address getting
  three seconds.

- New deploys no longer wait for the next resync after a relay stops
  delivering them. A relay that closed the live subscription — after a
  reconnect resent everything at once, say, past its limit on subscriptions
  per connection — had it dropped for good, and a connection that went
  silent without closing was waited on forever; on shakespeare.wtf, new
  versions arrived up to ten minutes late, and once four hours. A closed
  subscription is now asked for again, logged as `relay_subscription_closed`
  with the relay's reason, and a quiet connection is pinged and replaced
  when it doesn't answer.

- A site just published no longer waits behind sites that keep failing to
  deploy. Deploys take turns, and a version whose blobs are gone could hold
  the queue for half an hour an attempt; new versions now go first, and a
  version that has spent its attempts is left out of the resync for longer
  each time it fails, up to six hours. A new manifest, *Check for a new
  version*, or new fallback servers still try it at once.
- The resync asks for an author's sites a hundred at a time rather than one by
  one, and the live subscription splits many authors across several filters
  and watches at most `max_subscription_relays` relays (32 unless changed),
  keeping the configured relays and the ones the most authors list. A gateway
  with thousands of sites finishes a pass in a few dozen queries.
- The dashboard's list of sites comes a page at a time, searched on the
  server: `GET /api/hosts` takes `limit`, `offset` and `q`, and says how many
  there are in `total`. Without `limit` it still returns every host.
- A signed request that changes something can't be replayed: the same
  NIP-98 event a second time gets `401`, unless the first was refused.
- Adding or retargeting a host fetches its site at once, and the subscription
  is rebuilt a few seconds later for every change that arrived together,
  rather than after each one with a full resync behind it.

- `npanel import-plausible` brings a site's history over from a Plausible
  server, visit for visit, from two files exported from its ClickHouse with
  the queries in the deployment guide. Only what happened before npanel began
  counting the site is imported, only on the site's own hostnames unless more
  are named, and importing again changes nothing.

## [0.7.3]

- A page whose name has a dot in it, like `/release-v0.2.html`, can be
  reached at `/release-v0.2`. The dot was taken for an extension, so neither
  the `.html` file nor a `/release-v0.2/index.html` was looked for, and the
  sitemap and canonical links named that clean URL all the same.
- A site's address can be pasted as an `nsite://` URL, as `Nsite-Location`
  and Din name one, or as the address of an https page that isn't on a
  gateway: npanel asks the page, with a HEAD request, which nsite its
  `Nsite-Location` header names. The dashboard shows the answer before the
  site is added, from the new `GET /api/address`.
- A tunnel no longer stalls behind visitors who stop reading. Video players
  stop once they have buffered ahead, and a few of them used up a tunnel
  connection's whole flow-control window: every other request on it, images
  and videos alike, waited until they read on. A connection's window is now as
  large as HTTP/2 allows, and each download is held back only by its own,
  2 MiB rather than 4. Each end sets the windows for what it is sent, so
  upgrading the server fixes downloads, and upgrading an agent fixes uploads
  to its origin.
- Deploys use far less memory. Compressing a file with brotli set aside a
  16 MiB window whatever the file's size, and at the slowest setting that
  came to about 180 MB for each file, even a small script; several at once
  took the gateway to nearly a gigabyte for moments. The window now fits the
  file: the same bytes come out, for 25 MB on a 500 KB script.
- The gateway's memory no longer creeps up for as long as it runs. The
  binary's allocator, musl's, gave little of what it freed back: a gateway
  holding about 230 MB of data used 2.3 GB after four days. It is jemalloc
  now.
- Onion addresses stay reachable for as long as npanel runs. Every new
  consensus and change of introduction points started another descriptor
  upload to directory relays that a failing upload was still retrying, each
  retry on a circuit of its own; a day or so after a restart that came to
  about 90 circuits a second, which left Tor too busy to finish uploads, and
  the onions went unreachable until npanel restarted. Each directory relay
  now gets one upload at a time. Fixed in Soapbox's fork of Arti.
- One slow visitor to an onion address no longer holds up the rest. Each
  connection is now answered in a task of its own; before, while one reply
  waited on a slow circuit, every other visitor's connection to that onion
  stalled partway.
- A site page on the dashboard whose share image doesn't load no longer draws
  its title over the "Sites" link above it.
- Dependencies updated past their security advisories: SQLite (bundled, now
  3.54, for CVE-2026-119375), rustls, webpki, tokio, rustix, ammonia, lru and
  maxminddb.

## [0.7.2]

- The `naddr` in `Nsite-Location`, and a host's `naddr` in the API, name
  relays to find the site on: the first two of its author's write relays, or
  of npanel's own when the author lists none. Every host is rebuilt once at
  startup to pick them up.
- Link previews go to AI assistants and coding agents fetching a page for
  someone, as they do to crawlers: Claude and Claude Code, OpenCode, ChatGPT,
  Perplexity and Mistral read the page a site's preview script renders rather
  than an empty app shell. A deployment still on the old default
  `link_preview_crawler_pattern` gets the new one; an edited pattern is kept.

## [0.7.1]

- `npanel tunnel` raises its open-file limit to the most the system allows,
  as the server already did. Each request or WebSocket it passes on is a
  connection to the origin, and with the 1024 most shells allow, a busy
  tunnel answered 502 past about a thousand of them.
- 0.7.0 was tagged but never published: its release failed a test of the
  same limit. Its notes below are part of this release.

## [0.7.0]

- Tunnels: `npanel tunnel npanel.example.com 8080`, run on any machine that
  can reach the server, serves a domain from a web server on that machine,
  WebSockets included, much as `cloudflared` does. The first run prints a
  link and a code for an admin to approve in the dashboard's new **Tunnels**
  page, where tunnels can be turned off, moved to another domain, or removed.
  The agent dials out over HTTPS, so its machine needs no public address. The
  origin gets the public domain in `Host`, as behind any reverse proxy. See
  [Tunnels](docs/deployment.md#tunnels).
  For a busy origin, `--connections` opens more than the default two, and
  several agents can share one tunnel's key; together they may hold
  `tunnel_max_connections`, 100 by default, set under **Settings → Tunnels**.
- Behind nginx, pass on upgraded connections (`Upgrade` and `Connection`) so
  tunnel agents can connect, and set `X-Forwarded-For` to `$remote_addr` so a
  visitor can't put an address of their choosing in front of their own. Caddy
  already does both. See [Other proxies](docs/deployment.md#other-proxies).
- Onion services publish their descriptors for every time period on time. A
  descriptor is published for several time periods at once, and when one of
  them had nothing new to upload Arti skipped the rest: they waited up to two
  hours for the next scheduled upload, after a restart too, and the service
  reported itself unreachable meanwhile. Fixed in Soapbox's fork of Arti.
- Site responses name the page they serve on Nostr with `Nsite-Location:
  nsite://naddr1…/path`, path and query included, in place of the
  `X-Nsite-Addr` header, which is gone. See [Site responses](docs/api.md#site-responses).

## [0.6.2]

- Onion addresses stay reachable. Arti, the Tor built into npanel, now comes
  from Soapbox's fork with two fixes. Choosing a relay compared every member
  of the network's large relay families in constant time, ~0.4 s of CPU per
  relay picked; with a dozen sites that kept Tor's threads busy until its
  connections and circuits timed out, and the onions were unreachable most of
  the time. And each descriptor upload now waits at least 120 seconds: Arti
  gave up on slow directory relays after 30 and never published to them, so
  sites whose descriptors belonged on several of those stayed unreachable.

## [0.6.1]

- A preview script can name the page's canonical URL with `canonical`, for
  sites where several paths show one thing — `/npub1…`, `/nprofile1…` and
  `/name@domain` for one profile. It's written as `<link rel="canonical">`
  and `og:url`, and must be on the same site.
- Links in a preview's article to the site's own pages are no longer
  `nofollow`, so a crawler can follow them to the rest of the site. Links
  elsewhere still are.

## [0.6.0]

- **Breaking:** npanel reads its configuration from a TOML file instead of
  `.env` and the environment. It uses the file `--config` names, or else
  `~/.config/npanel/npanel.toml` or `/etc/npanel/npanel.toml`, and refuses to
  start with none. The settings are the same seven, named in lowercase:
  `DASHBOARD_HOST="panel.example.com"` becomes
  `dashboard_host = "panel.example.com"`, and ports are numbers. A key npanel
  doesn't know is refused. `npanel.example.toml` replaces `.env.example`, and
  "From `.env` to `npanel.toml`" in docs/deployment.md says how to move an
  install across. The sample unit names the file with `--config` and no
  longer sets a working directory, so `sudo -u npanel npanel make-admin`
  works from anywhere.
- **Breaking:** with no `data_dir`, data goes in `/var/lib/npanel` as root
  and `~/.local/share/npanel` otherwise, rather than `./data`. A relative
  `data_dir` is relative to the config file.
- On Docker, `compose.yaml` writes npanel's config file, from `DASHBOARD_HOST`
  and `LOG_LEVEL` in compose's `.env` as before; the image sets no environment
  variables, and the health check moved from the image to `compose.yaml`.
- Each release publishes `.deb` and `.rpm` packages for x86_64 and aarch64,
  which install the binary, the systemd unit and `/etc/npanel/npanel.toml`,
  and create the `npanel` user and `/var/lib/npanel`. `SHA256SUMS` and the
  sample unit are no longer published as assets: the release's asset events
  carry each file's SHA-256, and the unit is `contrib/npanel.service`.
- `npanel --help` and `npanel --version`, and help for each command.
- Tor's warnings about onion services are debug lines: each was one failure
  Tor retries on its own, and a gateway with a dozen sites logged hundreds an
  hour while every one stayed reachable. In their place, npanel warns with
  `tor_onion_unreachable` when a site's onion has been unreachable for ten
  minutes, saying why, and logs `tor_onion_reachable` when it is back.
- The Docker image runs the same static binary a release publishes, built by
  the same script, `contrib/release/build.sh`, with the dashboard compiled in.
  That script, with `contrib/release/tools.sh` for its pinned tools, is how to
  build npanel for a server by hand too.

## [0.5.0]

- Analytics can be counted on the server instead of by a script. Turn off
  **Tracking script** under a site's Analytics switch, and its pages go out as
  published, with nothing added: npanel counts each page a browser opens as it
  serves it, under the same cookieless, daily-salted visitor hash. Visits,
  sources, locations and devices are counted as before; moves within a
  single-page app, time on page and scroll depth can't be, and only requests a
  browser marks as opening a page (`Sec-Fetch-Mode: navigate`,
  `Sec-Fetch-Dest: document`, not a prefetch) count. Each site is counted one
  way or the other, never both.

## [0.4.2]

- Files of 64 KiB and up are sent with `sendfile(2)` on Linux, straight from
  the page cache to the socket, when npanel serves plain HTTP behind a proxy:
  30–55% more requests a second for files of 128 KiB and up. The socket is
  corked while a file goes out, as nginx's `tcp_nopush` does, so the head and
  the file share whole segments. Smaller files, and connections over TLS or
  Tor, are sent as before.
- npanel raises its soft limit on open files to the hard limit at startup,
  since large files being served are now kept open.

## [0.4.1]

- The error reporter scrubs Nostr secret keys and secret URL parameters in the
  browser, before a report is sent, as well as on arrival. A page's fragment
  and its state reach npanel only in a report, so a key in either no longer
  crosses the network at all.

## [0.4.0]

- Error tracking, built in. Turn on **Error reporting** in a site's Privacy &
  Security settings, and its pages load a small reporter, from the site's own
  origin, that sends what they throw to npanel. Reports are grouped into
  issues, listed under the site's **Errors** with how often each happens and
  to how many visitors, and opened one event at a time: the stack trace, what
  the visitor clicked, fetched and logged before it, the page, the browser and
  the version. Issues can be resolved and ignored.
- Stack traces are mapped through the source maps the site deployed beside its
  scripts — there is nothing to upload — so they show the original files,
  functions and lines, and one bug stays one issue across deploys.
- The endpoint speaks Sentry's envelope format, so a site already using a
  Sentry SDK can point its DSN at `https://<key>@<site>/_npanel/0` instead.
- Nostr secret keys, and URL parameters named like secrets (`secret=`,
  `access_token=`, `api_key=`…), are scrubbed from every report, and visitors
  are counted under the same daily salts as analytics. A site may send 60
  reports a minute; reports are kept for `errors_retention_days`, 90 by
  default.
- The `dist` build profile is gone: `--release` now builds what releases
  publish, with full LTO. Build from source with `cargo build --release`, and
  install `target/release/npanel`.

## [0.3.1]

- A preview script can change a `URL`: its `href`, `pathname`, `search` and
  the rest set as they do in a browser, and `url.searchParams.set`, `append`,
  `delete` and `sort` change the URL they came from. Both threw before.
  `URLSearchParams` also writes a space as `+` and reads a stray `%` as it is,
  as a browser does.

## [0.3.0]

- Link previews drawn by the site. A site whose pages a crawler can't read by
  itself — a Nostr client showing `/npub1…` or `/nevent1…` from relays in the
  browser, say — publishes one self-contained script at
  `/.well-known/npanel/preview.js` and turns on **Link previews from the site's
  script**. The script lists the pages it previews as URLPattern `routes`, or
  previews every page. Crawlers then get whatever it makes of a page: its
  title, description and image as Open Graph, Twitter and schema.org tags, and
  an article a search engine can index. Everyone else gets the page as
  published. This replaces routing crawlers to a separate server from the
  proxy.
- The script is handed the crawler's request and a read-only Nostr relay,
  shaped like Nostrify's, and can draw its image on an `OffscreenCanvas`, which
  npanel serves at `/_npanel/preview/…`. The page never waits for its image.
  Each run is metered and given a deadline, in a process of its own that on
  Linux can't open a file, make a socket or start a program (Landlock and
  seccomp), and that is killed if it overruns: a preview that can't be had
  within a couple of seconds sends the page as published, never an error. A
  script runs only on a site with link previews on, deploy checks included. A deploy's log says whether the script
  loads. See "Link previews" in `docs/architecture.md`.
- Previews draw text in the fonts installed on the system, emoji included. The
  Docker image comes with DejaVu and Noto Color Emoji; a systemd install
  should `apt install fonts-dejavu-core fonts-noto-color-emoji`.
  `docs/deployment.md` says how to add others.
- Previews and their images are cached in `DATA_DIR/previews.sqlite3` and
  `DATA_DIR/preview-images/`, scripts' queries are batched into one
  subscription per relay, and runs are capped per minute.
- **Settings → Link Previews** shows what is cached and how lookups have gone,
  runs one page's script again from its URL, clears the cache, and sets which
  User-Agents count as crawlers.
- A single-page app now gets its shell for a path like `/@bob@example.com`,
  which was a `404` because `.com` read as a file extension.

- npanel can serve HTTPS itself, no proxy needed. Set `HTTPS_PORT=443` and
  `PORT=80`, and it gets a certificate from Let's Encrypt for the dashboard and
  every site it serves, `www` redirects included, the moment each is added, and
  renews them on its own. Plain HTTP answers challenges and redirects to HTTPS.
  The Caddy setup is unchanged and still the default.
- With it, HTTP/2, certificates and the ACME account kept in the database, a
  backoff per name that keeps a misconfigured domain inside Let's Encrypt's
  limits across restarts, and **Settings → Certificates** for the CA (with a
  switch for Let's Encrypt's staging CA), a contact email, and every name that
  is failing and why. Each site's page shows its certificates.
- `/api/status` has a `tls` field and each host a `certificates` field, both
  `null` behind a proxy.

- Files under `/.well-known/` are served with the content type their spec
  requires, so `apple-app-site-association` is JSON and Universal Links work.
  WebFinger, `host-meta`, NodeInfo, Matrix, OpenID/OAuth discovery, `lnurlp`
  and others are covered too. A `/.well-known/` path the site has no file for
  is now a plain `404`, never its `404.html` or SPA shell.

- npanel cleans up after itself. Once a day it keeps the newest 20 ready
  versions of each site, forgets the versions of sites no host points at, and
  deletes every stored file nothing uses. **Settings → Deploys → Versions kept
  per site** sets how many; 0 keeps them all. It is safe beside deploys in
  progress, so there is no `prune-blobs` timer to set up.
- `prune-blobs` now runs that same prune on demand. It applies the setting
  unless given `--keep N`, and `N` counts ready versions only: failed and
  superseded ones no longer take up places meant for versions you can roll
  back to.
- The dashboard shows each version's size and what a site stores, and
  **Settings** shows what is waiting to be cleaned up and what the last cleanup
  freed. Disk used now counts compressed copies too.

- Tor is built in. npanel runs Arti, the Tor Project's Rust implementation of
  Tor, on a thread of its own, so onion addresses need no Tor daemon, no control
  port and no `tor` container. Turning on **Settings → Tor** is the whole setup.
  Every site keeps the onion address it had.
- The `tor_control_url` and `tor_control_password` settings are gone. On Docker,
  `docker compose up -d --remove-orphans` takes down the old `tor` container,
  and the `npanel_tor-data` volume can be deleted. Tor's state now lives in
  `DATA_DIR/tor`.
- An onion only answers for its own address. A request arriving at one site's
  onion whose `Host` header names another site's onion now gets a 404 rather
  than that site.
- `/api/status` reports `tor.progress` while npanel joins the Tor network.
- The gateway's default Content Security Policy now allows WebAssembly
  (`'wasm-unsafe-eval'`), fonts from `blob:` and `data:`, and media from `blob:`
  and `data:`, as Isolated Web Apps' policy does. Sites that declare their own
  policy are unaffected.
- Building from source uses the Rust named in `rust-toolchain.toml`, which
  rustup installs on its own. Production builds use `--profile dist`; plain
  `--release` now rebuilds in seconds rather than minutes.
- The release binary is stripped and built with full LTO: 29 MB, down from 42.
- Releases include a static `aarch64` Linux binary as well as the `x86_64` one,
  and a `SHA256SUMS` for both.
- The dashboard loads in a fraction of the bytes. npanel serves its files
  brotli- or gzip-compressed itself, with `ETag`s so a reload revalidates
  rather than downloads, and each page is its own chunk: opening the site list
  fetches 900 KB of scripts and styles, 235 KB with brotli, where the whole
  1.75 MB bundle used to come first, uncompressed unless a proxy did it.

## [0.2.0]

The first release.

- A static `x86_64-unknown-linux-musl` binary that runs on any Linux
  distribution, with the dashboard compiled in, so a release is one file. Other
  architectures still build from source.
- The dashboard is published as an nsite too, and can manage any npanel server
  from there: it asks which one, and talks to it across origins.
- `/api/instance` reports the server's version, so a dashboard served from
  elsewhere can say when the server is behind it.

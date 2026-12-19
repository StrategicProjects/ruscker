# Troubleshooting

## `/admin` returns 503 "RUSCKER_ADMIN_TOKEN is not set"
No admin token is configured. Set `RUSCKER_ADMIN_TOKEN` (the `.deb`
generates one — `sudo grep RUSCKER_ADMIN_TOKEN /etc/ruscker/ruscker.env`)
and restart. The admin pages also need `serve --db <file>`; without it
or `--config-db-url <postgres-url>` the editor/list screens return 503.

## Card logos don't show up
The images aren't being served at `/assets/img/`. Either pass
`--images-dir <dir>` pointing at the folder with the image files, or
keep the config next to its `template-path`'s `assets/img/` so Ruscker
auto-discovers it. Check: `curl -I http://localhost:8080/assets/img/<file>`.
With `--db`, you can also upload logos in **Media** and pick them in
the spec form.

## Apps don't start (proxy returns 503 / 502)
- `503 no container backend` — you started without `--docker`. Add it
  (and give the service Docker access).
- `502` — the container failed to start or pull. Check
  `docker logs` for the spawned `ruscker-<spec>-<id>` container, and
  verify registry credentials. Private images can use a named credential
  from **Credentials**, or `docker-registry-username` plus an env-backed
  `docker-registry-password: ${DOCKER_REGISTRY_PASSWORD}`.

## I removed or restarted a container with the Docker CLI

Ruscker self-heals. If you `docker rm -f` a managed container, or
`docker restart` it directly, Ruscker notices and reconciles on its own:

- a **removed** container is pruned from the registry, its stale sticky
  binding dropped, and a replacement is brought up (a browser visit lands on
  the "Starting…" splash instead of a persistent `upstream error`);
- a **restarted** container is re-adopted into the pool once it's serving
  again, without a duplicate being spawned.

A Docker events watcher makes this happen within about a second; the periodic
reconcile (~10 s) is the fallback. You may still see a brief `502` in the
window between the container going away and Ruscker reacting — retry and it
recovers. If it *doesn't* recover, the container is genuinely unreachable
(check `docker ps` and its logs). Recovery only acts on an authoritative
"gone" signal, so an app returning its own `5xx` or a momentary Docker daemon
hiccup never causes Ruscker to drop a healthy replica.

## 2FA enrolment returns `503`

`RUSCKER_MASTER_KEY` is missing (or an existing MFA secret cannot be
decrypted with the configured key). Set one stable 32-byte key, restart
Ruscker, and try **Account → 2FA** again:

```sh
openssl rand -hex 32
```

Put the result in the service environment, such as
`/etc/ruscker/ruscker.env`; do not regenerate it on each start. The `.deb`
generates it automatically when missing. MFA deliberately fails closed,
and the same key is also needed for encrypted registry credentials.

## My app no longer receives the logged-in user

Identity forwarding is off by default. Enable it on that spec:

```yaml
add-default-http-headers: true
identity-claims: [email, setor] # optional
```

The app then receives `X-SP-UserId` / `X-SP-UserGroups` and the selected
`X-Ruscker-User-*` claims for signed-in users, over HTTP and WebSocket. A
blank profile claim is omitted. Ruscker strips client-supplied reserved
identity headers, so test through Ruscker rather than by calling the
container directly.

## My app cannot set a cookie with a Ruscker-looking name

Apps share the portal origin, so response cookies using Ruscker's reserved
names are dropped to protect login, preference, sticky-session and MFA
state. The reserved set includes `ruscker_admin_session`, `ruscker_theme`,
`ruscker_locale`, `__ruscker_session*` and `__ruscker_mfa_*`; app-owned
cookie names are preserved. Rename the conflicting app cookie.

Ruscker also removes the cookie-clearing `Clear-Site-Data` directives
`"cookies"` and `"*"` from app responses, while preserving safe non-cookie
directives. An app must not try to clear all cookies on the shared origin.

## An app keeps failing with an old or broken image

You pushed a fixed image to the registry under the **same tag**, but
the app keeps crashing with the old error. That's not a Docker bug and
doesn't need a daemon restart — it's the pull-if-missing design: once
a tag is on the host, spawns use the local copy and never re-contact
the registry (a flaky network must not stop an app whose image is
already local).

The fix is one click: **Apps → the app's "Update image" button**. It
forces a pull, the daemon fetches the new manifest for the tag, and
the next start uses the fixed image — verified end to end, no
`systemctl restart docker` involved.

If a forced pull *doesn't* help and the registry digest is identical
to the local one (Docker answers "Image is up to date"), you may be
looking at genuine local-cache corruption — rare, and daemon-side. In
that order: `docker rmi <image>` then Update image again; a daemon
restart is the last resort, not the routine.

## A Shiny app loads but the page is broken / no live updates
Shiny needs WebSockets. Make sure your reverse proxy forwards the
upgrade headers (`Upgrade` / `Connection "upgrade"`) — see the nginx
snippet in [Deploying](./deploying.md).

## The admin shows the wrong / old features after an upgrade
Templates are compiled into the binary, so changes need a **rebuild +
reinstall**, not just editing files on the server:
`sudo apt-get install -y --no-install-recommends
./ruscker_<version>-1_amd64.deb && sudo systemctl restart ruscker`.
Confirm both `ruscker --version` and the local `/readyz` endpoint before
putting the node back into rotation.

## `413 Payload Too Large` on a Media upload
There are two independent size limits in the upload path; the **nginx
limit fires first** and is the more common culprit.

**nginx (most common).** nginx's default `client_max_body_size` is 1 MB.
Any upload larger than that is rejected by nginx before Ruscker even sees
the request — the admin shows a generic "upload doesn't work" failure with
no obvious error. Ruscker accepts images up to 10 MB (the request
limit is 12 MB, allowing multipart overhead).
Set a higher limit in your nginx server block:

```nginx
client_max_body_size 16m;
```

See the full nginx snippet in [Deploying](./deploying.md).

**Ruscker `proxy.max-body-size`.** A separate cap applies to requests
forwarded to app containers. If a specific API spec rejects large POSTs
with 413, raise `proxy.max-body-size` globally or as a per-spec override.

## "Too many attempts" on the sign-in page

The sign-in page refuses to check another password for a while (HTTP
`429`, with the wait in the `Retry-After` header). It is the throttle
that stops password guessing, and it has four layers; which one fired
tells you what is happening.

| Who sees it | What it means | What to do |
|---|---|---|
| One person, after mistyping | Three or more wrong passwords in a row for that account from that address. The wait doubles each time, up to five minutes, and is forgotten after an hour without attempts. | Wait it out, then sign in — a correct password halves the count. If the password is forgotten, an Admin resets it under **Users → Edit**. |
| One person who did nothing wrong, from a place they have not signed in from before | Someone else is failing against their account (30 attempts per 10 minutes, from anywhere). | Sign in from a usual address, where the account is exempt. Look at **Activity** for refused sign-ins on that account and where they come from. |
| Everybody behind one network address | 30 failed attempts a minute from that address — one password tried on many accounts, or a misbehaving script. | Find the source in **Activity** (refused sign-ins, by address). People who signed in from there before are not affected. |
| Everybody, from everywhere | Either a large attack (300 attempts a minute), or — far more often — the portal is behind a reverse proxy **without** `server.useForwardHeaders: true`, so every request looks like it comes from the proxy and shares one allowance. | Set `useForwardHeaders: true` (see [Deploying](./deploying.md)). |

The break-glass **token** form has its own, separate allowance (10
attempts a minute for all addresses together): a flood on the password
form does not close it, and an address the token was used correctly
from is not shut out by strangers.

Restarting the service clears the counters. It does not make people
strangers again: where each account signed in correctly is rebuilt
from the audit log, and — with `RUSCKER_COOKIE_KEY` set — from the
throttle's own memory, which also covers the token form.

## The test e-mail fails, or is "accepted" and never arrives

Save the settings first, then **System → Send test e-mail**. The page says
whether the server accepted the message; when the test fails, the reason the
mail library reported is shown under the message (and in the process log —
the **Logs** tab of the instance that tried to send).

| What you see | What it means | What to do |
|---|---|---|
| The settings are refused when saving | Enabling needs the public portal URL, the server and the sender. The URL must be `https://` (plain `http://` only for the machine itself), match the portal's base path, and carry no user, query or fragment; the port must be 1–65535; storing a password needs `RUSCKER_MASTER_KEY`. | Fix the field the message names; the sender is a plain address or `Name <address>`. |
| `invalid peer certificate` | The server's certificate cannot be verified: expired, self-signed, or issued for another name than the one you typed. | Use the name the certificate was issued for. If the relay is inside your own network and cannot be fixed, tick **Accept an invalid server certificate** — the connection stays encrypted, the server is no longer authenticated. |
| A timeout | The machine running Ruscker cannot reach that server and port. | Test from that machine (`nc -vz host 587`); relays often accept connections only from certain networks. |
| The server refuses the sign-in | Wrong user or password. | Type them again and save. |
| The test fails before reaching the server | The stored password can no longer be decrypted: `RUSCKER_MASTER_KEY` is missing or is not the one it was saved with. | Restore the key, or type the password again and save. |
| "Unencrypted" with a user or password is refused | Ruscker sends credentials without TLS only to `localhost`, `127.0.0.1` or `::1`. | Choose STARTTLS or TLS. |
| Accepted, but nothing arrives | The relay took the message and it was dropped later: the sender's domain does not authorize that relay (SPF/DMARC), or the recipient's provider held it. | Use a sender the relay may send for; look in the spam folder; ask the relay's administrator. Several near-identical messages in a few seconds are often held back — one test at a time. |

## "Forgot password" sends nothing

For a submission it accepts, the page shows the same confirmation whether or
not the account exists. No message is sent when: the account has no e-mail
address, or shares its address with another account; or a link was already
issued for that account in the last three minutes, even if it never arrived.
(With e-mail disabled the page does not exist at all, and too many
submissions get "too many attempts".) Check the address under **Users**, and
the process log for a failed delivery. A link works once and for 30 minutes;
a password or role change cancels it, and so does a change of the account's
e-mail address (putting the old address back does not bring the link back).
Messages are spaced out: a second message to the same address leaves at
least a minute after the first was delivered, and a send that failed for a
passing reason is tried twice more, about 30 seconds and then two minutes
later.

## "Your first password has expired"

The password is right, but it was assigned by someone else and its deadline —
72 hours after it was assigned, unless configured otherwise — passed without
the account replacing it. (The same message appears if Ruscker could not read
the deadline from the database: it refuses rather than guess.) Assign a new
one under **Users → Edit user → Password reset**, which starts a new period,
or let the person use **Forgot password** if e-mail is enabled and the account
has an e-mail address of its own. `server.initial-password-validity-hours`
changes the period (`0` = no expiry) for passwords assigned after the restart;
deadlines already set stay as they are. See
[First passwords](./authentication.md#first-passwords).

## `429 Too Many Requests` from an API
The spec's `api.rate-limit` is throttling the caller. The `Retry-After`
header says when to retry. Behind a proxy, set
`server.useForwardHeaders: true` so the limiter keys on the real client
IP (`X-Forwarded-For`) instead of the proxy's.

## Building the `.deb` fails on a locked-down host
If the host can't reach crates.io / static.rust-lang.org (only Docker
Hub + GitHub), build the `.deb` off-box — e.g. in a `rust:<ver>`
container on a machine with full internet, or in CI — and copy the
artifact over. Docker pulls and the `build.rs` Tailwind download (from
GitHub) still work from a connected builder.

If crates and the Rust toolchain are already cached but GitHub is unavailable,
the admin build script cannot download its pinned standalone Tailwind CLI.
Choose one of these explicit offline modes:

```bash
# Production/UI build: supply a previously downloaded Tailwind executable.
TAILWIND_BIN=/opt/tailwindcss cargo build --release

# Backend-only development/tests: compile with placeholder, unstyled CSS.
TAILWIND_SKIP=1 cargo test --locked
```

`TAILWIND_SKIP` is not suitable for a production admin UI. Without either
setting, a missing download now fails with a concise error explaining these
options instead of a Rust panic.

## `perl: warning: Setting locale failed` during `apt`/`dpkg`
Cosmetic — the install still succeeds. It means a locale your SSH
session forwards (commonly `LC_CTYPE=UTF-8` from a macOS client via
`SendEnv LC_*`) isn't a valid locale name on the Linux host (which has
`C.UTF-8` / `en_US.UTF-8`, not bare `UTF-8`), so perl-based maintainer
scripts fall back to `C.UTF-8`. It comes from `apt`'s own machinery,
not Ruscker's package scripts. To silence it, either fix the host
locale and stop forwarding the bogus one:
```bash
sudo locale-gen en_US.UTF-8 && sudo update-locale LANG=en_US.UTF-8
# optionally drop `AcceptEnv LC_*` from the host's sshd_config,
# or remove `SendEnv LC_*` for that host in your local ~/.ssh/config
```
or just prefix the install in your deploy/auto-update script:
```bash
export LC_ALL=C.UTF-8 LANGUAGE=
sudo apt-get install -y ./ruscker_<version>-1_amd64.deb
```

## Cookies don't carry `Secure` behind my TLS proxy

Ruscker only honours `X-Forwarded-Proto` when
`server.useForwardHeaders: true` is set (otherwise any client could
spoof it). Behind a TLS-terminating reverse proxy you need **both**:
the proxy sending `proxy_set_header X-Forwarded-Proto https;` (or
`$scheme`) *and* the YAML flag. Check with
`curl -sI -H "Accept: text/html" https://your-host/app/<id>/ | grep -i set-cookie`
— the sticky cookie should list `Secure`.

## A Streamlit / Dash / Voilà app is unreachable (connection refused upstream)

The current defaults are 8501 / 8050 / 8866 for
`type: streamlit|dash|voila`. If the image listens elsewhere, set
`container-port` explicitly and confirm the process binds to `0.0.0.0`
inside the container rather than loopback.

## Users bounce between replicas / lose their session after a restart
The sticky-session cookie is signed with `RUSCKER_COOKIE_KEY`. If you
don't set it, Ruscker generates a random key on each start — so every
restart invalidates existing session cookies and can scatter users
across replicas. Set a stable `RUSCKER_COOKIE_KEY` (e.g.
`openssl rand -hex 32`) in `ruscker.env` and keep it constant.

## The dashboard doesn't update live (or lags badly)
The Containers dashboard polls `GET /admin/dashboard/snapshot`; it does not
use SSE. In browser developer tools, check that this request returns `200`
every few seconds. Authentication redirects, a wrong base-path mapping or a
slow/unreachable Docker daemon will stop or delay updates. nginx buffering
does not affect the dashboard poll; it matters only for the explicitly
enabled per-replica live log stream described in [Deploying](./deploying.md).

## Admin dates or scheduled-job times look wrong

These use two intentionally different clocks:

- Activity, audit, Apps, Credentials and Users table dates render in the
  viewer's browser timezone. Process Logs also show the viewer-local clock.
  Check the operating system/browser timezone if they are wrong. Hover a
  table date for the full localized timestamp and zone; process-log hover
  keeps the original UTC token for correlation with downloaded logs.
- The scheduler evaluates cron in `server.timezone`, and the Schedules page
  labels next/last runs in that zone. With no setting, it uses UTC. Use an
  IANA name such as `America/Recife`, not an abbreviation such as `BRT`.

Run `ruscker validate <config>` after changing the setting. An invalid name
produces a warning and falls back to UTC without blocking boot. The startup
banner's `timezone` field shows the effective scheduler zone.

## An Editor cannot find an app or user

This is normally the group scope working as designed. An Editor sees and
administers:

- apps with no `access-groups` or `access-users`, plus restricted apps whose
  `access-groups` overlap the Editor's groups;
- non-Admin users who share at least one of those groups, and memberships in
  the Editor's own groups;
- the shared Media library.

An app restricted only by `access-users` has no group boundary and is
Admin-only. Direct requests for an out-of-scope app or user return `404`,
not `403`, so a guessed id cannot reveal another team's resource. Editors
may create Viewer/Editor accounts in their groups and reset their passwords,
but deleting accounts, importing users by CSV, resetting MFA, and
creating/renaming/deleting groups require Admin or break-glass access.

## Admin navigation hangs after visiting Logs

Upgrade to a current release. Older builds automatically opened
`/admin/logs/stream` as an infinite SSE response. On a deployment with an
HTTP/1.1 load-balancer or reverse-proxy hop, an intermediary could retain
that response after browser navigation and then reuse the same backend
connection for another request behind it, causing head-of-line blocking.

Current releases use finite cursor polling. In browser developer tools,
`GET /admin/logs/poll?cursor=…` should return JSON promptly and repeat while
the page is visible. `/admin/logs/stream` should return `204` and must not be
configured in nginx as a persistent stream. The per-replica log viewer still
uses SSE only after an operator clicks **Live**; that endpoint is unrelated
to ordinary admin navigation.

## The favicon doesn't appear in Safari (or shows a stale icon)
Safari caches favicons aggressively and sometimes keeps serving a stale
or broken icon long after you upgrade Ruscker. To force a refresh:

1. In Safari, go to **Settings → Advanced** and enable the **Develop**
   menu.
2. Open **Develop → Empty Caches**, then reload the page.
3. If that isn't enough, close all tabs pointing at the site and reopen
   them.

For iOS Safari, a full Safari data clear (**Settings → Safari → Clear
History and Website Data**) removes the icon cache.

This is a browser-side caching behaviour, not a Ruscker bug. Ruscker's
favicon markup avoids the `sizes="any"` attribute that can confuse Safari's
icon selection.

## `docker pull ghcr.io/strategicprojects/ruscker` is denied
A freshly-published image package starts **private**. Either make the
package public (Packages → the package → *Package settings* →
visibility), or authenticate: `docker login ghcr.io` with a token that
has `read:packages`.

## Jupyter or Voilà loads a blank page / 404s on assets
Ruscker uses a **strip model**: `/app/{id}` is stripped from the request
path before forwarding, so the container always sees a root-relative path.
The proxy injects a `<base href>`, rewrites static URLs in HTML responses,
and patches runtime JavaScript via a shim — most apps (Shiny, Streamlit,
Dash, Voilà) need no special configuration.

**Voilà** — no special setup is required; the generalized runtime shim
handles Voilà's RequireJS bootstrap.

**JupyterLab / Jupyter Notebook** — the proxy also rewrites the
`jupyter-config-data` JSON block (where Lab stores `baseUrl`,
`fullStaticUrl`, and related paths) so the browser loads its chunks from
under the mount. Because Ruscker strips the mount prefix before
forwarding, the container should serve at **root** (`base_url=/`) and let
the proxy do the prefixing. Configure the spec like this:

```yaml
- id: jupyter
  container-image: quay.io/jupyter/minimal-notebook:latest
  container-port: 8888
  container-cmd:
    - start-notebook.py
    - --IdentityProvider.token=
    - --ServerApp.allow_origin=*
    - --ServerApp.base_url=/
```

`--IdentityProvider.token=` disables the login token so the proxy can
forward requests without authentication, and `--ServerApp.allow_origin=*`
lets the kernel WebSocket connect. Do **not** set
`--ServerApp.base_url=#{publicPath}`: under Ruscker's strip model the
container never sees the mount prefix, so a non-root `base_url` makes
Jupyter 404 every path. See
[Sub-path handling (the strip model)](./alternatives.md#sub-path-handling-the-strip-model)
for why.

**Do not set `SHINYPROXY_PUBLIC_PATH`** in `container-env` either. That
variable is a ShinyProxy convention; Ruscker does not use it, and if a
container reads it to self-prefix URLs it will 404 on every request.

If assets still 404 after configuring the above, check
`docker logs <ruscker-container-id>` for startup errors and verify the
image's server is listening on the port you set in `container-port`
(Jupyter uses 8888; the Ruscker default is 3838, the Shiny Server port).

## Inspecting what's running
```sh
systemctl status ruscker
journalctl -u ruscker -f
curl -s localhost:8080/readyz
docker ps --filter label=ruscker.replica_id
```

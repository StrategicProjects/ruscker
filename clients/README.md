# Client packages for Ruscker sign-in

Thin packages that let another system sign people in through a Ruscker
portal ("Sign in with …"), one per language. They wrap an established
OpenID Connect / JWT library — none of them implements cryptography —
and are pre-set for the provider's profile, so an integration is a
handful of lines instead of a reading of the specification.

| Directory | Language | For |
|---|---|---|
| [`js/`](js/) | TypeScript | the browser half (start the sign-in, read the return) and a Node backend |
| [`python/`](python/) | Python | a backend (FastAPI, Flask, Django, anything) |
| [`rust/`](rust/) | Rust | a backend (axum, or anything with `reqwest`) |
| [`go/`](go/) | Go | a backend (`net/http`) |
| [`r/`](r/) | R | Shiny and plumber2 apps outside the portal, and reading the identity headers inside it |

The provider itself is described in the
[authentication guide](../book/src/authentication.md).

## The contract every package follows

The names change with each language's conventions; the behaviour does
not.

### Configuration

| Setting | Meaning |
|---|---|
| `issuer` | the portal's address, e.g. `https://portal.example.org` — exactly as its discovery document states it |
| `client_id` | the system's id, as registered on the portal |
| `client_secret` | the secret shown once at registration. Backend only — never in a browser |
| `redirect_uri` | the system's callback, exactly as registered |
| `scopes` | default `openid profile email groups roles setor` |

Endpoints are read from `{issuer}/.well-known/openid-configuration`,
once, and cached. The `issuer` in that document must equal the
configured one.

### Starting a sign-in

Produces the authorization URL plus the three values to keep until the
person comes back — `state`, `nonce` and the PKCE `code_verifier` —
each from the platform's cryptographic random source (at least 32 bytes
of entropy). Always: `response_type=code`, `code_challenge_method=S256`.
The provider accepts nothing else.

Where the three values are kept is the application's choice (a
server-side session, or a short-lived `HttpOnly` cookie); the package
hands them over as one value that can be stored and given back.

### Finishing a sign-in

Given the callback's query and the stored values:

1. An `error` parameter is reported as a failed sign-in, with its code.
2. `state` must equal the stored one (constant-time comparison where
   the language offers it).
3. `iss` must be present and equal the issuer (the portal always
   sends it).
4. The code is exchanged at the token endpoint with the client secret
   (HTTP Basic), the `redirect_uri` and the `code_verifier`.
5. The ID token is verified: signature against the provider's JWKS,
   algorithm **ES256 only**, `iss`, `aud` = `client_id`, `exp` (with 60
   seconds of clock tolerance, the same in every package), and `nonce`
   = the stored one. A key id not in the cached JWKS triggers
   one refresh (the provider can rotate keys).
6. The result is the **identity**.

A code can be redeemed once; a failed exchange is never retried with
the same code.

Also, in every package: a callback that repeats `error`, `state`, `iss`
or `code` is refused; an empty stored `state` or `nonce` never matches;
HTTP requests give up after about ten seconds and do not follow
redirects; the client secret and the pending values stay out of debug
output.

The `error` of step 1 arrives in a callback nobody has verified yet
(anyone can craft such a link). Use its code to choose the
application's own message; do not show its text to the person as is.

### The identity

| Field | Claim | Notes |
|---|---|---|
| `sub` | `sub` | the person's permanent id on the portal. **The key to store.** A username can change hands; this cannot |
| `username` | `preferred_username` | |
| `name` | `name` | full name, or the username when the portal has none |
| `email` | `email` | may be absent |
| `setor` | `setor` | department; may be absent |
| `groups` | `groups` | list; only the groups that give access to this system when it is restricted |
| `group_roles` | `group_roles` | map of group → list of roles; `{}` when none |

Helpers: `has_group(g)`, `has_role(group, role)`, and `roles(group)`.
The raw claims stay available.

### Signing out everywhere (since 0.2.0)

A function that builds the address of the portal's sign-out page
(OpenID Connect RP-Initiated Logout). The application ends its OWN
session first, then sends the browser there.

* Endpoint: the discovery document's `end_session_endpoint`. A portal
  that does not announce one is older than this feature: report it as an
  error. Do not guess the path. Exception: the browser half of the
  TypeScript package, which never reads discovery, uses
  `{issuer}/oauth/logout`.
* Query, in this order, each only when present:
  * `client_id`: always, from the configuration;
  * `id_token_hint`: optional, the raw ID token if the application kept
    it;
  * `post_logout_redirect_uri`: optional, must be one of the client's
    *Return addresses after sign-out* on the portal, exactly, or the
    portal refuses the request;
  * `state`: optional, at most 512 characters; anything longer is an
    error raised by the package.
* Values are percent-encoded with the language's standard form encoder.
  No network call besides the (cached) discovery read.
* The portal asks the person before ending its session. Someone not
  signed in to the portal goes straight back. The browser returns with
  `state` when one was sent.

### Changing the password (since 0.2.0)

A function that returns `{issuer}/admin/account/password?client_id=<client_id>`.
It is a fixed path, not in discovery, and makes no network call. The
portal signs the person in if needed, and its page links back to the
client's registered *System address*.

### Password recovery and access requests (since 0.3.0)

Two functions, each returning a fixed path with no query and no network
call:

* password recovery: `{issuer}/admin/forgot-password`;
* access request: `{issuer}/request-access`.

`{issuer}` loses a trailing `/` first, as everywhere else. Neither is in
discovery, and the portal serves each only while the feature is on
(outgoing e-mail for the first, access requests for the second); otherwise
it answers 404. The packages do not probe: the application shows the link
when its operator knows the portal has the page. Neither page returns the
person to the application.

| | recovery | access request |
|---|---|---|
| TypeScript | `passwordRecoveryUrl` | `accessRequestUrl` |
| Python, Rust | `password_recovery_url` | `access_request_url` |
| Go | `PasswordRecoveryURL` | `AccessRequestURL` |
| R | `sso_recovery_url` | `sso_access_request_url` |

### What the packages do not do

* Sessions. After a sign-in the application issues its own session, as
  it does today; the portal's tokens live five minutes and there is no
  refresh. To notice that the portal session ended, re-run a sign-in
  with `prompt=none` when the application's own session expires.
* Back-channel logout. The portal does not notify applications.
* Deciding permissions. They report groups and roles; what those mean
  is the application's business.

## Status

| Package | Where | Install |
|---|---|---|
| TypeScript | [npm](https://www.npmjs.com/package/ruscker-sso) | `npm install ruscker-sso` |
| Python | [PyPI](https://pypi.org/project/ruscker-sso/) | `pip install ruscker-sso` |
| Rust | [crates.io](https://crates.io/crates/ruscker-sso) | `ruscker-sso = "0.2"` |
| Go | [pkg.go.dev](https://pkg.go.dev/github.com/StrategicProjects/ruscker/clients/go) | `go get github.com/StrategicProjects/ruscker/clients/go` |
| R | [CRAN](https://cran.r-project.org/package=rusckersso) | `install.packages("rusckersso")` |

`0.2.0` added sign-out, the password page and `prompt=none`; `0.3.0` adds
the recovery and access-request addresses. The R package went from `0.1.0`
straight to `0.3.0`: until that version is on CRAN, the functions added
after `0.1.0` come from the repository
(`remotes::install_github("StrategicProjects/ruscker", subdir = "clients/r")`).
The contract above is what stays stable.

## Testing against a real provider

`testing/provider.sh` starts a throwaway portal with the provider on,
one person and one registered system; `testing/authorize.sh` plays that
person's browser. Each package's end-to-end test uses them:

```sh
cargo build                                    # the ruscker binary
clients/testing/provider.sh target/debug/ruscker /tmp/sso-dev &
source /tmp/sso-dev/env
clients/testing/authorize.sh "<authorization URL>"   # → the callback URL
```

The environment file gives `RUSCKER_ISSUER`, `RUSCKER_CLIENT_ID`,
`RUSCKER_CLIENT_SECRET`, `RUSCKER_REDIRECT_URI` and, for the sign-out
address, `RUSCKER_POST_LOGOUT_URI`. End-to-end tests
are skipped when `RUSCKER_ISSUER` is not set, so each package's unit
tests run anywhere.

# rusckersso <img src="man/figures/logo.svg" align="right" height="138" alt="" />

Know who is using your R web app, through a Ruscker portal. Two halves:

* **Inside the portal** (an app served under `/app/<id>/` or `/api/<id>/`):
  read the identity the portal's proxy adds to every request. No sign-in
  code, no network.
* **Outside the portal** (a Shiny or plumber2 app on its own host):
  sign people in with the portal's OpenID Connect provider — the
  authorization code flow with PKCE, an ES256-signed ID token verified with
  [jose](https://cran.r-project.org/package=jose), HTTP via
  [httr2](https://cran.r-project.org/package=httr2).

Both return the same **identity** object.

## Install

```r
# from CRAN
install.packages("rusckersso")

# the development version, straight from GitHub
remotes::install_github("StrategicProjects/ruscker", subdir = "clients/r")
```

Reference for every function: <https://ruscker.com/r/>.

## Inside the portal

The app's spec must opt in — nothing is sent by default:

```yaml
add-default-http-headers: true          # X-SP-UserId, X-SP-UserGroups
identity-claims: [email, setor, roles]  # optional extras
```

```r
# Shiny, in server():
id <- rusckersso::hosted_identity(session)

# plumber2, in a handler:
id <- rusckersso::hosted_identity_plumber(request)
```

`NULL` means an anonymous visitor (or headers not enabled). A value can be
trusted because the proxy removes these headers from any request that comes
from outside — provided the app is reachable only through the portal.
Read it per request, never from an environment variable: one container
serves many people. The headers carry no permanent id, so `sub` is `NULL`
here; key on `username`.

## Outside the portal: a Shiny app

Register the app on the portal (**SSO → Clients**) with the app's own URL as
redirect URI, then:

```r
library(shiny)
library(rusckersso)

client <- sso_client(
  issuer        = "https://portal.example.org",
  client_id     = "my-app",
  client_secret = Sys.getenv("MY_APP_CLIENT_SECRET"),
  redirect_uri  = "https://app.example.org/"
)

# Sign-ins in progress, kept on the server. Each is keyed by a random
# value that lives in the browser tab that started it (sessionStorage),
# NOT by `state`: a callback opened in any other browser finds nothing
# here, so nobody can be signed in with someone else's callback link.
pending_store <- new.env()

ui <- fluidPage(
  tags$script(HTML("
    $(document).on('shiny:connected', function () {
      var k = sessionStorage.getItem('sso_key');
      if (!k) { k = crypto.randomUUID(); sessionStorage.setItem('sso_key', k); }
      Shiny.setInputValue('sso_key', k);
    });")),
  uiOutput("body")
)

server <- function(input, output, session) {
  observeEvent(input$sso_key, once = TRUE, {
    key <- input$sso_key
    if (!grepl("^[0-9a-f-]{36}$", key)) return()
    query <- parseQueryString(session$clientData$url_search)

    if (is.null(query$code) && is.null(query$error)) {
      # No callback: offer to sign in.
      start <- sso_start(client)
      start$pending$started <- Sys.time()
      assign(key, start$pending, envir = pending_store)
      output$body <- renderUI(a(href = start$url, "Sign in"))
      return()
    }

    # The callback: take this browser's pending values, once.
    pending <- get0(key, envir = pending_store, inherits = FALSE)
    if (is.null(pending)) pending <- list() else rm(list = key, envir = pending_store)
    id <- tryCatch(
      sso_finish(client, session$clientData$url_search, pending),
      rusckersso_error = function(e) NULL
    )
    updateQueryString("?", mode = "replace") # drop code/state from the address bar
    if (is.null(id)) {
      output$body <- renderUI(p("Sign-in failed. ", a(href = "?", "Try again")))
      return()
    }
    session$userData$identity <- id # the app's own session from here on
    output$body <- renderUI(p("Hello, ", id$name, if (has_role(id, "fiscal", "gestor")) " (manager)"))
  })
}

# Forget sign-ins nobody finished (run it from a reactiveTimer or similar).
prune_pending <- function(max_age = 600) {
  for (k in ls(pending_store)) {
    if (difftime(Sys.time(), pending_store[[k]]$started, units = "secs") > max_age) {
      rm(list = k, envir = pending_store)
    }
  }
}

shinyApp(ui, server)
```

The pending values never leave the server; the browser only holds the
random key that finds them. A Shiny session ends on reload, so a
long-lived login needs the app's own cookie as well, set in front of
Shiny (a reverse proxy or a plumber2 route).

## Signing out and changing the password

Sign-out ends the app's own session first, then sends the browser to the
portal, which asks the person before ending its session there too:

```r
# 1. forget the app's own session (Shiny: session$userData$identity <- NULL,
#    or clear your own cookie)
# 2. then redirect the browser:
url <- sso_sign_out_url(
  client,
  post_logout_redirect_uri = "https://app.example.org/signed-out", # registered on the portal
  state = "optional, at most 512 characters"
)
```

`post_logout_redirect_uri` must be one of the client's *Return addresses
after sign-out* on the portal, exactly. A portal older than this feature
announces no `end_session_endpoint`, and the call fails with
`rusckersso_http_error`.

A link to the portal's own password page (no network call):

```r
sso_password_url(client)
#> "https://portal.example.org/admin/account/password?client_id=my-app"
```

Two more links, both fixed paths with no network call (since 0.3.0):
`sso_recovery_url(client)` returns `{issuer}/admin/forgot-password` and `sso_access_request_url(client)` returns
`{issuer}/request-access`. The portal serves the first only while outgoing
e-mail is enabled there and the second only while access requests are
enabled; otherwise it answers 404, so show each link only when you know
your portal has the page.

To notice that the portal session ended without showing a page, start a
sign-in with `sso_start(client, prompt = "none")` when the app's own
session expires: a person still signed in comes straight back with a code,
anyone else comes back with `error=login_required`.

## The identity

| Field | Notes |
|---|---|
| `sub` | the person's permanent id — **the key to store** (`NULL` inside the portal) |
| `username` | |
| `name` | full name, or the username when the portal has none (`NULL` inside the portal) |
| `email`, `setor` | `NULL` when absent |
| `groups` | character vector; only the groups that give access to this app when it is restricted |
| `group_roles` | named list: group → character vector of roles |
| `claims` | the raw ID token claims (or, inside the portal, the raw headers) |

Helpers: `has_group(id, g)`, `has_role(id, g, r)`, `roles(id, g)`.

## Errors

Every error has class `rusckersso_error` plus one of:

| Class | When | Fields |
|---|---|---|
| `rusckersso_provider_error` | the portal sent back `error=…` (e.g. `access_denied`) | `error`, `error_description` |
| `rusckersso_state_mismatch` | the callback's `state` is not the stored one; nothing was sent | |
| `rusckersso_issuer_mismatch` | `iss`, or the discovery document's issuer, is not the configured issuer | `actual` |
| `rusckersso_invalid_callback` | no `code`, or a repeated one | |
| `rusckersso_token_refused` | the token endpoint refused the code (`invalid_grant`, `invalid_client`, …) | `error`, `error_description`, `status` |
| `rusckersso_invalid_id_token` | the ID token failed verification | `reason` |
| `rusckersso_http_error` | the portal could not be reached | |

A code works once; do not retry `sso_finish()` with the same callback.

## Tests

```sh
cd clients/r
Rscript -e 'testthat::test_local()'          # unit tests, offline

# end to end, against a throwaway portal (see clients/README.md)
source /tmp/sso-dev/env
Rscript -e 'testthat::test_local()'          # the e2e tests now run too
```

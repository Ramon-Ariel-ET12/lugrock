# Credentials

How a provider gets an account, where the secret lives, and why the binary never
refuses to start without one.

## The short version

```bash
own-harness            # opens whether or not a credential exists
/login                 # provider picker → that provider's methods → sign in
/logout                # forget the stored credential
```

A missing credential is a **state**, not an error. The provider still registers,
the catalog reports why it is empty, the status line says
`Command Code (not signed in — /login)`, and `/login` is the fix. The binary used
to refuse to start instead, which left the user with no interface in which to
sign in.

## Where a credential comes from

Four sources, in this order:

1. **The environment.** `CMD_API_KEY` / `COMMAND_CODE_API_KEY`, or whatever the
   composition's `.env` file provides (the user's `<config dir>/.env` or an
   explicit `--dotenv PATH`; never a file from the working directory).
2. **The credential store** — `<config dir>/credentials.json`, written by
   `/login`, mode `0600` in a `0700` directory.
3. **The vendor CLI's own auth file.** For Command Code that is
   `~/.commandcode/auth.json`, which `cmd login` (a browser flow) writes. A
   machine that is already signed in there needs no login here.
4. **Nothing.** The catalog is public, so the free models are listed and one is
   selected anyway; the request waits, and says so.

`/login` writes source 2. It never writes the environment and never rewrites the
vendor's file.

**A packaged provider does not inherit the environment.** A provider that runs as
an extension package is a separate process with a constructed environment (see
[extensions.md](extensions.md#8-packages-an-extension-that-is-not-compiled-into-the-binary)),
so an environment-only key serves the linked-in provider of a development
checkout. For a package, source 2 (`/login`, which sends the stored credential to
a package that declares the `credentials` permission) and source 3 (the vendor's
own auth file) are the paths. That is deliberate: an unrelated variable in the
user's shell is not something a package should be able to read.

## What `/login` actually does

`/login` is provider-agnostic. The command is registered by the composition
layer, but it names no provider and no variable:

1. It lists the registered providers (`FrontendApi::providers()`) and asks which
   one. The picker is shown even when there is one, because it is where the user
   sees what exists.
2. It asks that provider for its methods (`Provider::auth_methods()`) and asks
   which to use. A provider with one method skips the question.
3. It hands over: the provider runs the flow, asking for anything it needs
   through the interaction contract (`AuthInteraction::ask`), so the same
   dialogs — picker, text, confirm — serve every provider.
4. The runtime calls `Provider::verify_credential()` **before** storing anything,
   so a rejected key is reported inside the flow rather than on the next request.
5. It stores the `Credential`, calls `Provider::set_credential()` so the live
   provider uses it immediately, refreshes that provider's catalog, and picks a
   default model if none is selected yet.

Nothing secret reaches the transcript: `Credential`'s `Debug` is redacted, the
progress messages are logged rather than published as messages, and a secret text
field is rendered as `•` so a pasted key cannot be read off the screen.

## What Command Code offers

| Method | Kind | What happens |
|---|---|---|
| Sign in with a browser | `Browser` | Starts the vendor CLI's own login (`command-code login`, `cmd login`, `cmdc login`), which opens the browser and writes the key to `~/.commandcode/auth.json`; the flow waits up to two minutes for the file and then reports either the key or exactly what to install. |
| Sign in with an API key | `ApiKey` | Asks for one concealed value — a key from the Studio, or the one `cmd login` stored — and verifies it against the catalog before saving. |

The browser method delegates to the vendor CLI on purpose: Command Code's
authorization endpoint is not public, so inventing one here would produce a flow
that cannot work. When the CLI is absent, the method says so and the pasted key
still works.

## What is stored

`<config dir>/credentials.json`:

```json
{
  "command-code": {
    "method": "api-key",
    "secret": "…",
    "label": "pasted API key"
  }
}
```

One entry per provider id; signing in again replaces it. The file is written
atomically and with owner-only permissions, and its name is on the guardrails
sensitive floor, so a tool call cannot read it back into the transcript. `/logout`
deletes the entry.

## Writing a provider that needs an account

See [`extensions.md`](extensions.md#signing-in). The short version:

* `auth_methods()` — what the user can do, with the flow attached.
* `verify_credential()` — refuse a bad credential before it is stored.
* `set_credential()` — adopt it; startup calls this for a stored credential too.
* `readiness()` — why the provider cannot serve yet, phrased for the status line.
* Never read or write the store itself; where credentials live is the
  composition layer's decision.

## Limits

* One credential per provider. A second account means signing in again.
* No refresh hook: a credential is stored verbatim and handed back verbatim, so a
  short-lived OAuth access token would need the provider to refresh it (or to
  store a refresh token) inside `set_credential`/`stream`. Command Code's keys do
  not expire, so nothing here needs it yet.
* `/login` runs one flow at a time, and refuses while a run is active.

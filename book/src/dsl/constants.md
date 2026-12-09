# Constants

Substitute values from `constants.ini` at DSL parse time using
`[#KEY]` or `#{KEY}`. Both syntaxes are accepted and produce
identical output — pick whichever reads better in context.

## File format

```ini
# comments start with '#'; blank lines ignored
[DSL]                     # section headers accepted but IGNORED — keys are flat
DOMAIN_URL=https://api.example.com
API_TOKEN=abc123

[other]                   # this section header is decorative only
FEED_KEY=xyz
```

Keys resolved by either syntax:

```yaml
call:
  args:
    # Legacy Java-Ruuter syntax (indefinite backward compat):
    url: "[#DOMAIN_URL]/v1/orders"
    # Alternate syntax — visually mirrors `${...}` runtime variables:
    headers:
      Authorization: "Bearer #{API_TOKEN}"
```

## Which syntax to pick

- **`#{KEY}`** — preferred for new DSLs. Visually pairs with
  `${runtime}` so at a glance you can tell which interpolations are
  compile-time (`#{}`) and which are per-request (`${}`).
- `[#KEY]` — original Java-Ruuter form. Retained for backward
  compatibility so existing DSLs keep parsing, but **may be
  deprecated in a future major release**. New DSLs should prefer
  `#{KEY}`.

Both resolve against the same `constants.ini`. Mixing forms in one
file works today; if you're touching an existing DSL, migrating its
`[#KEY]` references to `#{KEY}` is a low-risk change (identical
substitution, same tests pass).

## Substitution rules

- Happens **before** JS evaluation. `[#KEY]` and `#{KEY}` become
  literal text in the parsed DSL, then `${...}` runs against that
  text.
- **Missing key in a DSL body**: substituted as the literal string
  (`[#KEY]` or `#{KEY}` — whichever the author wrote) and visible at
  runtime. The `dsl-lint` tool surfaces every unresolved reference
  with its exact form.
- **Missing key in a WS source config** (`url:` or `headers:`):
  load-time error, source refuses to start.
- Section headers (`[DSL]`, etc.) are accepted for Java-Ruuter
  compatibility and silently dropped — keys are always flat.

## Runnable example

`constants.ini` (shipped with the repo):

```ini
[DSL]
DOMAIN_URL=https://example.com
LOCAL_RUUTER=http://localhost:8080
PORT=8080
```

`DSL/samples/GET/constants/demo.yml`:

```yaml
respond:
  return:
    domain: "[#DOMAIN_URL]"
    also_domain: "#{DOMAIN_URL}"
    port: "#{PORT}"
    note: "Both bracket and brace forms are equivalent — pick whichever reads better."
  next: end
```

Request:

```bash
curl -s http://localhost:8080/samples/constants/demo | jq .
```

Response — the constants were baked in at DSL parse time (no runtime
lookup):

```json
{
  "also_domain": "https://example.com",
  "domain": "https://example.com",
  "note": "Both bracket and brace forms are equivalent — pick whichever reads better.",
  "port": "8080"
}
```

## File location

Read from `./constants.ini` at Ruuter's working directory. In Docker:
mount as `/app/constants.ini:ro`.

## Secrets

Ruuter does not fetch secrets from Vault / KMS / Docker secrets / any
external store. Mount the fully-resolved file. Rotation is the deploy
pipeline's job.

### Constants stay symbolic in DSL-authored step logs

A DSL that references a `[#CONST]` / `#{CONST}` in a
field that gets emitted to a step log — a `switch` condition, a
`log:` message, a `return:` body, an `http.*` URL, or a `state.*`
key or value — renders the author's symbolic form in the per-step
INFO log, not the resolved value. So a guard like

```yaml
check_present:
  switch:
    - condition: "${incoming.headers['x-auth'] == '[#MY_TOKEN]'}"
      next: ok
  next: deny
```

logs `expr="${incoming.headers['x-auth'] == '[#MY_TOKEN]'}"` on both
match and no-match branches, regardless of what `MY_TOKEN` resolves to
in `constants.ini`. The engine still evaluates against the substituted
value — DSL semantics are unchanged — but no registered constant value
ever reaches a log sink through the step execution trail.

This is engine-level: it applies uniformly to every constant, there is
no `secret: true` marker to forget to set, and it's the right default
because even non-secret constants are more useful in logs as their
symbolic names than as their resolved values (an operator can trace
`[#MY_TOKEN]` back to the authoritative `constants.ini` entry in one
step).

What this covers:

- **Switch conditions.** `[#NAME]` / `#{NAME}` anywhere in a
  condition. Mixed runtime + constant expressions
  (`${incoming.headers.x == '[#TOKEN]'}`): the `${...}` half
  evaluates as usual; the `[#TOKEN]` half stays symbolic in the
  log.
- **`log:` step payloads.** A `log: "[#MY_TOKEN]"` logs `msg=[#MY_TOKEN]`.
  A mixed `log: "user=${incoming.headers['x-user']} token=[#MY_TOKEN]"`
  logs with `${runtime}` evaluated and the constant kept symbolic.
  Mapping-form payloads (`log: { user: "${...}", token: "[#MY_TOKEN]" }`)
  walk recursively — every string leaf runs the same rule.
- **`return:` body previews.** A `return: { note: "[#MY_TOKEN]" }`
  logs `return.body={"note":"[#MY_TOKEN]"}` in the per-step line.
  The WIRE response still carries the resolved form — the DSL
  author chose to return it, so it leaves the engine as asked;
  the log preview is Ruuter's choice and defaults to symbols.
  Fields in [`logging.redact_body_fields`](../logging/redaction.md#body-field-redaction)
  (`password`, `token`, `secret`, `api_key`, `authorization`,
  etc.) render as `[REDACTED]` on top of the symbolic layer, so
  a badly-named key still doesn't leak.
- **Switch JS errors.** If a condition's JS fails to parse or
  evaluate, the propagated error message is sanitised: the
  resolved value is substituted back to the `[#NAME]` form
  before the error reaches the 500-response path.
- **`http.*` step URLs.** A `call: http.get` whose
  `args.url: "[#API_URL]/items/${item_id}"` logs
  `url="[#API_URL]/items/42"` on the per-step INFO line. The
  actual HTTP dispatch hits the resolved URL — Ruuter has to, or
  the request wouldn't connect — but the log carries the author's
  template, with `${runtime}` interpolations evaluated and
  constants kept symbolic. The same scrubbing applies to the
  transport-failure WARN emitted by the HTTP client when a
  connect / DNS / TLS / timeout breaks: that log line never
  carries the request URL (reqwest's `without_url()` strips it
  from the error and all nested causes), so a failed
  callback-URL constant doesn't leak via the error path either.
- **`state.*` key + value.** A `state.set: { key: "[#KEY_CONST]",
  value: "[#MY_TOKEN]" }` logs `key=[#KEY_CONST] value=[#MY_TOKEN]`.
  The underlying write still stores the resolved key + value —
  DSL semantics unchanged. `state.get` / `state.delete` keys
  that reference a constant render symbolically too. The value
  preview continues to layer `redact_body_fields` on top, so a
  non-constant payload with a known-sensitive field name
  (`token`, `authorization`, etc.) still renders `[REDACTED]`.

JS evaluation quirk — the symbolic form is what the log executor
hands to the JS engine for `log:` messages. JS treats `[#NAME]` /
`#{NAME}` as plain character sequences (no special meaning), so
`${runtime}` interpolations still work. The ONE case this breaks:
a DSL author who puts `[#NAME]` in a JS-identifier position
(`log: "${some_func([#NAME])}"`) — JS can't parse `[#NAME]` as
an identifier. In that case the executor silently falls back to
evaluating the resolved form, so the DSL still works, but the
operator gets the substituted value in the log for that one step.
Rewrite as `${some_func('[#NAME]')}` (string literal) to keep the
symbol.

What this does NOT cover:

- Outbound `http.*` request body / headers / query rendered from
  `[#CONST]`. Those surface only at DEBUG (the
  `display_request_content` / `display_response_content` knobs)
  and are masked by
  [`logging.redact_headers`](../logging/redaction.md#header-redaction)
  / [`logging.redact_body_fields`](../logging/redaction.md#body-field-redaction).
  The URL itself and the step's INFO summary are both symbolic.
- Request-side headers echoed via `${incoming.headers.authorization}`
  into `log:` or `assign:` — the value here is the caller's
  bearer, not a Ruuter constant, so there's no symbolic form to
  show. `logging.redact_headers` is the mitigation.
- Values bound into context via `assign:` and later logged through
  a different step. Taint propagation across variable bindings
  would need a different machinery; out of scope.
- `template:` calls' guard-response body previews — the body is
  the callee's HTTP response, a runtime value with no DSL-authored
  symbol to swap in. `redact_body_fields` covers the common field
  names; for stricter contracts, strip the body from the
  response-shape the callee returns.

See also: [Redaction & log-injection defence](../logging/redaction.md).

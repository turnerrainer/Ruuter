# Ruuter-on-Rust

Rust implementation of Ruuter — a declarative REST/WebSocket router
driven by YAML DSLs on disk.

**Version:** 0.13.0-rc (pre-release; v1.0.0 is the next stable target) · **License:** Apache-2.0 · **Author:** Rainer Türner

> **Upgrading from v0.12.1-rc?** Minor RC — new OTLP export surface
> (PR #155, supersedes #151). All opt-in; with
> `OTEL_EXPORTER_OTLP_ENDPOINT` unset, nothing changes.
>
> - **W3C trace continuity.** With OTLP export on, the exported
>   `http_request` span is now a child of the inbound `traceparent`
>   (new root when absent/invalid). Pre-fix it always started a new
>   unrelated trace. The propagated/echoed `traceparent` is the
>   request span's own context: `X-Trace-Id` = log `trace_id` =
>   exported trace id. Downstream services nest under Ruuter.
> - **Proper SERVER span.** Kind SERVER, `http.response.status_code`
>   attribute, 5xx → Error status (4xx stays unset per OTel HTTP
>   semantic conventions).
> - **Richer resource.** SDK defaults + `OTEL_RESOURCE_ATTRIBUTES`
>   merged; `service.name` (`OTEL_SERVICE_NAME`) and `service.version`
>   from Ruuter take precedence.
> - **Transport choice + auth.** `OTEL_EXPORTER_OTLP_PROTOCOL` picks
>   `grpc` (default, port 4317) or `http/protobuf` (port 4318, POST
>   `<endpoint>/v1/traces`). TLS (`https://`) over OTLP/HTTP via
>   reqwest's default native-TLS; gRPC stays plaintext (`https://` +
>   gRPC logs a boot warning). `OTEL_EXPORTER_OTLP_HEADERS=k=v,...`
>   sent on every export, values never logged.
>
> **No API breaks.** New public symbols in `observability`
> (`otel_active`, `otlp_transport_from_env`, `OtlpTransport`,
> `otel_resource`, `build_span_exporter`, `set_parent_from_traceparent`,
> `traceparent_of`) are additive. The export-off path is unchanged.
>
> Full detail in [CHANGELOG.md § 0.13.0-rc](CHANGELOG.md#0130-rc---2026-12-03).

## Try it in one command

Multi-arch image (linux/amd64 + linux/arm64) on Docker Hub and GHCR:

```bash
docker run -d --name ruuter -p 8080:8080 \
    turnerrainer/ruuter:0.13.0-rc
```

- Health check: `curl http://localhost:8080/health` → `{"status":"ok"}`.
- Sample route: `curl http://localhost:8080/samples/ping` → `"pong"`.
- OpenAPI spec (auto-generated from every DSL): `curl http://localhost:8080/_/openapi.json` — admin-gated, requires `RUUTER_ADMIN_ENABLED=true`.

The image bakes in `DSL/samples/` so every endpoint under `/samples/*`
works out of the box. Mount your own tree to override:

```bash
docker run -d --name ruuter -p 8080:8080 \
    -v $(pwd)/DSL:/app/DSL:ro \
    -v $(pwd)/constants.ini:/app/constants.ini:ro \
    turnerrainer/ruuter:0.13.0-rc
```

Prefer a shorter pull recipe? While we're on release candidates,
`:rc` always points at the latest RC — it moves each time a new
`-rc.N` publishes, and it never touches `:latest`:

```bash
docker pull turnerrainer/ruuter:rc
```

Every published digest is signed keyless via cosign — verify with the
recipe in [book/src/ops/docker.md](book/src/ops/docker.md#verify-the-image-cosign).

## Lint / test your DSL tree in CI (issue #83)

`dsl-lint` (static analysis) and `dsl-test` (runtime scenarios) ship
inside the same image as the runtime binary, at exactly the engine
version they'll be validating against:

```bash
# Lint every DSL under ./DSL against constants.ini.
docker run --rm -v "$PWD:/w" -w /w \
    turnerrainer/ruuter:0.13.0-rc \
    dsl-lint --dsl DSL --constants constants.ini

# Run every DSL-test scenario under ./DSL-tests.
docker run --rm -v "$PWD:/w" -w /w \
    turnerrainer/ruuter:0.13.0-rc \
    dsl-test --dsl DSL --tests DSL-tests --constants constants.ini
```

`:rc` for tracking the latest RC in CI; pin to `:0.9.13-rc` in a
release-branch CI so a downstream job doesn't silently upgrade
tooling mid-flight.

## Build from source

For hacking on Ruuter itself:

```bash
git clone -b dev https://github.com/turnerrainer/Ruuter.git ruuter-on-rust
cd ruuter-on-rust
docker compose up -d --build
```

To wipe and rebuild after code changes:

```bash
docker compose down
docker compose up -d --build --force-recreate
```

## How it works

A DSL file at `DSL/<project>/<METHOD>/<path>.yml` becomes the route
`<METHOD> /<project>/<path>`. Example:

```yaml
# DSL/samples/GET/ping.yml
response:
  status: 202
  return: pong
```

Reachable at `GET /samples/ping`.

### Step types

`assign`, `return`, `http` (`http.get`/`post`/`put`/`patch`/`delete`),
`switch`, `log`, `state`, `iterate`, `ws_send`, `template`.
See `DSL/samples/README.md` for worked examples of each.

### Guards

`<stem>.guard.yml` next to a directory protects every DSL under it.
A guard returning `status >= 400` short-circuits the request.

### WebSocket server

Drop `DSL/<project>/WS/<path>.yml` and clients connect at
`ws://localhost:8080/<project>/<path>`. The DSL runs once per inbound
frame with `incoming.body`, `incoming.connection_id`, `incoming.headers`,
`incoming.params`. Reply via `ws_send`.

### WebSocket sources (consume upstream)

Configure at `DSL/<project>/sources/<name>.yml`; each inbound frame
dispatches to `DSL/<project>/triggers/<channel>/<key>.yml` (with
`_default.yml` as fallback). See
`DSL/samples/sources/stock-feed.yml.disabled`.

## Configuration

Layout:

- `DSL/` — routes/guards/triggers/sources/WS DSLs (mounted read-only).
- `constants.ini` — `[#KEY]` values referenced from DSLs (mounted RO).
- `ruuter.yaml` — operator config file (optional, see below).
- `docker-compose.yml` — deployment; container is hardened
  (`read_only`, `no-new-privileges`, `cap_drop: ALL`, mem/cpu limits).
- Environment: `RUST_LOG=info|debug|warn|error`.

### Constants and secrets

DSLs reference `[#KEY]` values from a `constants.ini` file mounted
into the container (read-only). Section headers (`[DSL]`, etc.) are
accepted for Java-Ruuter compatibility but do not scope keys — every
`KEY=value` line is flat. Comments start with `#`. Missing keys
referenced from a WS source config error at load time; missing keys
in a DSL body are substituted as literal `[#KEY]` (visible at runtime).

**Secrets management is out of scope.** Ruuter reads constants from a
file — it does NOT fetch from Vault, KMS, Docker secrets, or any
external store. Mount the resolved secrets file at
`/app/constants.ini` (or bind a Vault-agent-rendered file over it).
Rotation, sourcing, and access control are the deployment pipeline's
job, not the framework's.

### Config file resolution

At boot Ruuter looks for a YAML config file in this priority:

1. `--config <path>` CLI flag.
2. `RUUTER_CONFIG=<path>` env var.
3. `./ruuter.yaml` or `./ruuter.yml` in the working directory.
4. Built-in defaults if none of the above exists.

A worked example with every top-level knob lives at
`DSL/samples/ruuter.yaml.example` — copy to `./ruuter.yaml` and edit.

The full config surface (CORS, CSRF Origin allow-list, Idempotency-Key
cache, SSRF allow-list, response-size cap, method allow-list, Boa
runtime limits, etc.) is documented in `src/config/mod.rs`. Every
setting has a safe default; only override what you need.

## Observability

OpenTelemetry OTLP export is opt-in:

```bash
OTEL_EXPORTER_OTLP_ENDPOINT=http://otel-collector:4317 \
OTEL_SERVICE_NAME=ruuter-on-rust \
docker compose up -d --build
```

W3C traceparent is adopted or generated on every request and echoed
back with `X-Trace-Id`; outbound HTTP calls forward it automatically.

## Admin endpoint

`GET /_/sources` reports the source supervisor's health.
`GET /_/unguarded` reports which routes are guarded vs unguarded
(HTTP + WS; issue #45).
`GET /_/openapi.json` returns the auto-generated OpenAPI 3.1 spec.
All three off by default; enable with `RUUTER_ADMIN_ENABLED=true`.

## Buerostack integration

Ruuter owns HTTP routing, WebSocket endpoints, event-trigger dispatch,
ephemeral in-process state, and pre-execution guards. It does **not**
own: scheduled work (CronManager), persistent storage (Resql),
identity/JWT (TIM), inter-service payload shaping (DataMapper).

For CronManager → Ruuter scheduled jobs, define the endpoint in Ruuter
(`DSL/<project>/POST/scheduled/<job>.yml`) and a matching HTTP job in
CronManager. Protect production endpoints with a guard verifying a
shared secret. Worked sample:
`DSL/samples/POST/scheduled/heartbeat.yml` +
`DSL/samples/cronmanager-jobs/heartbeat.yaml`.

## Documentation

- **[Book (mdBook)](./book/src/SUMMARY.md)** — full LLM-oriented reference. Build locally with `mdbook serve book`; browses at http://localhost:3000. Auto-deployed to GitHub Pages on push to `main` (see `.github/workflows/docs.yml`).
- [DSL reference (single page)](docs/DSL_REFERENCE.md) — same content, single Markdown file.
- [CHANGELOG.md](CHANGELOG.md)
- [CLAUDE.md](CLAUDE.md) — brief for coding agents: release-gate commands, breaking-change surface, best-practice config matrix, grep recipes for finding risky settings.
- [Development TODO](docs/todo.md)
- Original Java Ruuter: https://github.com/buerokratt/Ruuter

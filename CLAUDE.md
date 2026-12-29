# CLAUDE.md

Entry-point brief for coding agents (Claude Code, Cursor, etc.) working
on this repository. Human contributors: start with `README.md`, then
skim this file for the release gate and the v0.10.1-rc / v0.10.0-rc
behaviour-change surfaces.

Agents shipping a breaking change: read the [Handling a breaking
change](#handling-a-breaking-change-mandatory-for-coding-agents)
section BEFORE opening a PR. Version bumps and releases are
NOT yours to approve — a user confirmation of what version WOULD
be correct is not the same as "cut it."

## What this repo is

Rust re-implementation of [buerokratt/Ruuter](https://github.com/buerokratt/Ruuter)
— a declarative REST/WebSocket router driven by YAML DSLs on disk. A
DSL at `DSL/<project>/<METHOD>/<path>.yml` becomes the route
`<METHOD> /<project>/<path>`. `<stem>.guard.yml` next to a directory
protects every DSL under it.

Public. Apache-2.0. `main` is a stub pointing at active development on
`dev`. All PRs target `dev`.

## Release gate (run before every PR)

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo clippy --all-targets --no-default-features --features scripting-quickjs -- -D warnings
cargo test --no-fail-fast
cargo audit --deny warnings
./target/debug/dsl-lint --dsl DSL/samples --constants constants.ini
./target/debug/dsl-test --dsl DSL --tests DSL-tests --constants constants.ini
( cd book && mdbook build )
```

Expected on a clean `dev` (verified 2026-12-29 on `a58baa5`):

| Check | Baseline |
|---|---|
| `cargo fmt --check` | clean |
| clippy (default features) | clean under `-D warnings` |
| clippy (`--features scripting-quickjs` only) | clean under `-D warnings` |
| `cargo test --no-fail-fast` | 960 passed / 0 failed / 4 ignored across 105 test binaries |
| `cargo audit --deny warnings` | 0 vulnerabilities, 0 warnings (advisory DB from RustSec) |
| `dsl-lint DSL/samples` | 67 files, 0 errors, 3 warnings (unresolved `[#…]` for webhook keys intentionally omitted from `constants.ini`) |
| `dsl-test DSL/DSL-tests` | 107 scenarios, 107 passed |
| `mdbook build` | html backend, no warnings |

`scripting-boa` and `scripting-quickjs` are mutually exclusive features;
`--all-features` will not compile. Check each set separately.

`.github/workflows/security.yml` runs `cargo audit --deny warnings` on
push, PR, and a daily 06:00 UTC cron. Exceptions live in
`.cargo/audit.toml` — currently RUSTSEC-2024-0384 (`instant`) and
RUSTSEC-2024-0436 (`paste`), both transitive-only, review date
2026-10-01.

## Handling a breaking change (mandatory for coding agents)

Something is a **breaking change** if a downstream caller must
adapt to it. On this repo that means one or more of:

- **Rust public-API surface.** Signature change (added positional
  arg, changed return type), removed / renamed pub item, moved
  pub item between modules, changed trait bounds. See T-4
  (`StepEngine::new` gained positional args) and T-5
  (`StateStore::set` → `Result<()>`) in `[CHANGELOG.md]` for the
  reference shape.
- **DSL runtime semantics.** Default value flip that alters
  behaviour, error surface widened (was OK, now Err), value shape
  change, YAML-key rename, response body / header shape. See T-10
  (multipart map-key: filename → field name) and issue #98
  (Content-Type-driven body decode).
- **HTTP wire behaviour.** Status code, response body shape,
  response header semantics. Adding a header is non-breaking;
  removing / renaming / changing meaning is breaking. See T-15
  (wrong-method-on-known-path: 404 → 405 + `Allow:`).
- **Config surface.** Renamed field, removed field, or changed
  default that flips runtime behaviour. See T-1
  (`http_response_size_limit` absent-YAML default flip).
- **Env-var behaviour.** A variable that was no-op is now
  behaviourally meaningful, or vice versa. See T-6
  (`RUUTER_HTTP_REWRITE` compiled out of release without
  `dev-http-rewrite` feature).

Non-breaking (still document, but no version-bump urgency): new
optional config field with a safe default, new boot WARN, new
pub fn/struct, bug fix restoring behaviour that was documented
as intended.

### What to do (in order)

1. **Classify against semver.**
   - **Patch RC** (`0.9.16-rc` → `0.9.17-rc`) — bug fix that
     restores documented-as-intended behaviour with no API /
     config / wire change.
   - **Minor RC** (`0.9.16-rc` → `0.10.0-rc`) — any Rust API
     signature change, any documented-behaviour change, any new
     feature. This is the common case for anything caller-visible.
   - **Major** — reserved for after v1.0.0. Do not propose.
   State the classification in the PR body.

2. **Write the CHANGELOG entry** under the top-of-file
   `[Unreleased]` heading. Use the appropriate `###` section:
   - `### Fixed` — bug fix restoring documented behaviour.
   - `### Changed (breaking)` — Rust public-API breaking change.
   - `### Changed (behavior)` — client-facing behaviour change
     (DSL, HTTP wire, env-var).
   - `### Added` — new feature (usually the trigger for a
     minor bump).

   Body MUST include: pre-fix behaviour, post-fix behaviour, a
   migration snippet with a before/after diff block, and a
   pointer to the regression-test file. The v0.9.15-rc /
   v0.9.16-rc entries are the tone reference — verbose,
   name every seam, cite issue and PR numbers.

3. **Add a regression-test file.** One dedicated
   `tests/issue_XXX_short_name.rs` (or `tests/issue_TN_...`)
   per fix. Cover the happy path AND every input that would have
   caught the pre-fix bug ("write tests that try to BREAK the
   fix"). See the `[Unreleased]` batch (T-1..T-16) for shapes:
   subscriber-captured WARNs, subprocess-spawned binaries, in-
   process axum + mockito, hand-rolled UDS listeners.

4. **Update every internal caller in the SAME PR.** For a Rust
   API change, that means every internal test fixture too. T-4
   updated ~50 test files in one PR — don't leave "will fix in
   follow-up." Post-merge cleanup PRs are a smell.

5. **PR title + body**
   - `fix(#N): ...` for bug fixes, `feat(#N): ...` for features,
     `chore(...)` for internal / infrastructure.
   - Add ` (BREAKING)` suffix on titles when the change is
     Rust-API-breaking.
   - PR body includes: the migration snippet, the semver
     classification, and the release-gate checklist.

6. **Merge conflicts on sequential PRs.** `CHANGELOG.md` and
   often `src/config/mod.rs`, `src/router/mod.rs`,
   `src/http_client/mod.rs`, `src/main.rs` will conflict when
   several PRs stack on `dev`. Force-push is blocked, so use
   `git merge origin/dev` on the feature branch (not rebase):
   ```bash
   git checkout fix/N && git merge origin/dev --no-edit
   # CHANGELOG.md: keep both entries side-by-side, origin/dev
   # first (older merges), HEAD second (newest). If both add
   # unrelated blocks inside the same function, keep both.
   # A `resolve_changelog.py` helper lives in prior release
   # branches — one-liner regex replacement of the conflict
   # markers.
   cargo build   # smoke check
   git commit --no-edit && git push
   ```

### Version bumps and releases: NEVER approve these yourself

The user reserves release authority. A confirmation of what
version WOULD be correct ("So v0.10.0-rc would be correct?") is
validation of the semver reasoning — it is NOT authorization to
execute the bump. Wait for an explicit imperative: "bump it",
"cut the release", "tag v0.X.Y", "publish now".

**Do not touch, until the user says "cut it":**

- `Cargo.toml` version field.
- `Cargo.lock` package pin for `ruuter-on-rust`.
- `README.md` version badge + `> Upgrading from vX-rc?` callout
  + docker pull recipes (there are 4 recipes in the README).
- `book/src/introduction.md` version badge.
- `CHANGELOG.md` release header (do NOT rename `[Unreleased]`
  → `[X.Y.Z-rc] - YYYY-MM-DD`).
- `CLAUDE.md` "verified YYYY-MM-DD on `<sha>`" line and the
  test-count baseline row — those are release-carrying doc.
- `CLAUDE.md` "Behaviour-change surface as of vX-rc" section —
  add a new one only at release cut.
- Git tags.
- `.github/workflows/publish.yml` (dispatch via `gh workflow
  run publish.yml` is release authority).

**When the user says "cut it":** bump every file above in
lockstep. Miss one and the container tag / docs / crate
metadata will lie about the version. RC tags on this repo use
bare `-rc` (not `-rc.N`); see
`memory/project_rc_version_convention.md` if that memory is
loaded.

**Tagging is now automatic on release-bump merge.** As of
v0.10.1-rc, `.github/workflows/auto-tag.yml` watches `dev` and
creates + pushes `v<version>` when a `chore(release): bump to v…`
commit lands. Publish.yml then triggers on the tag push and
handles the multi-arch GHCR + Docker Hub build. Practical
consequence: the "cut it" imperative is now spent on the
release-bump PR itself — once the PR merges, the tag +
deployment run without further intervention. If a downstream
hotfix needs a retag against an existing tag, use `gh workflow
run publish.yml -f tag=v…` (the workflow's manual dispatch is
still gated by release authority).

### Verifying the fix before opening the PR

Run the full release gate at the top of this file. Every check
must pass on your branch:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo clippy --all-targets --no-default-features --features scripting-quickjs -- -D warnings
cargo test --no-fail-fast
cargo audit --deny warnings -n     # -n skips the flaky remote fetch
$CARGO_TARGET_DIR/debug/dsl-lint --dsl DSL/samples --constants constants.ini
$CARGO_TARGET_DIR/debug/dsl-test --dsl DSL --tests DSL-tests --constants constants.ini
( cd book && mdbook build )
```

If `dsl-test` fails on `http_rewrite:` scenarios in release
mode, you're missing `--features dev-http-rewrite` — see T-6.

If a Rust API change breaks other feature branches on merge,
the fix belongs in the LAST PR before that batch merges, not
in a follow-up. See `chore/post-merge-t4-signature-updates` for
the recovery shape if it slips.

### Worked examples in the release history

| Change | Kind | Where to read |
|---|---|---|
| `StepEngine::new` gained `guards` + `guards_mode` args | Rust API | `[Unreleased]` T-4; PR #104 |
| `StateStore::set`/`update` → `Result` | Rust API | `[Unreleased]` T-5; PR #105 |
| Multipart map-key: filename → field name | DSL semantic | `[Unreleased]` T-10; PR #110 |
| Wrong method on known path: 404 → 405 + `Allow:` | HTTP wire | `[Unreleased]` T-15; PR #115 |
| `RUUTER_HTTP_REWRITE` behind `dev-http-rewrite` feature | Env-var + build | `[Unreleased]` T-6; PR #106 |
| `http_response_size_limit` absent-YAML default | Config surface | `[Unreleased]` T-1; PR #101 |
| `stop_in_case_of_exception` absent-YAML default | Config surface | § 0.9.15-rc; PR #95 |
| `http.*` transport failures now DSL-catchable | DSL semantic | § 0.9.15-rc; PR #94 |
| `template:` step runs target-DSL guards | HTTP + DSL wire | § 0.9.11-rc; commit `ecbfe1b` |
| `#98` Content-Type-driven body decode | DSL semantic | § 0.9.16-rc; PR #99 |

For a new breaking change, copy the shape of the closest analog
above — same CHANGELOG structure, same test-file naming, same
PR-body template.

## Behaviour-change surface as of v0.15.0-rc (outbound-URL hardening: T-33, T-34 — PR #167)

Two outbound-URL security fixes shipped as PR #167 — region-aware
`${…}` interpolation for `http.*` / `parallel_http` `args.url`, and
UDS-path enforcement of `internal_requests.allowed_urls`. **Zero
migration for the common case**; only operators who had set a
non-empty `allowed_urls` while also relying on the `unix://` scheme
or `host_alias_map` path need to add an explicit prefix entry.
Co-ships with the v0.14.0-rc → v0.15.0-rc window's other merges:
#164 (OTel CLIENT span per outbound DSL call), #165
(`http.response.status_code` as int), #166 (GHSA-w9wp-h8wv-79jx
dependency bump). Full detail in
[CHANGELOG.md § 0.15.0-rc](CHANGELOG.md#0150-rc---2026-12-29).

### 1. URL-template `${…}` substitutions are percent-encoded by region (T-33, PR #167)

**DSL / wire behaviour change on `http.*` + `parallel_http` outbound
`args.url`.** Pre-fix, `${…}` placeholders inside `args.url` were a
raw text splice. `url::Url::parse` (used by both `check_ssrf` and
reqwest) normalises dot-segments after percent-decoding and after
`\` → `/` canonicalisation for special schemes, so a template
`https://api/users/${incoming.params.id}` with attacker input
`id=../../../admin` ended up on the wire as `https://api/admin` —
escaping the author-intended `/users/` prefix. Seven variants
confirmed empirically: plain `..`, `%2e%2e` (any case), mixed
`.%2e`, `\` (WHATWG special-scheme quirk), `?` smuggling (query
hijack), `#` truncation (silent URL truncation).

Post-fix: new module `src/steps/url_interp.rs` walks the template
left-to-right, tracks URL region (path / query / fragment), and
percent-encodes each `${…}` substitution with a region-tuned set:

- **Path**: `/ \ ? # %` + WHATWG path extras — prevents segment
  formation, backslash traversal, `?` / `#` smuggling, and
  percent-encoded dot decoding (by encoding `%` itself).
- **Query**: `& = + # %` — prevents pair injection + fragment
  smuggling.
- **Fragment**: `# %` — prevents fragment-close-and-regraft
  smuggling.
- **Scheme / authority**: left raw (T-34 governs scheme safety).

Wired into both `src/steps/http.rs` and `src/steps/parallel_http.rs`.
Percent-encoding only touches the substituted bytes — literal
portions of the template (including the #160 `[#CONST]` markers in
the raw-url path) pass through verbatim.

**Migration:** DSL authors whose substituted values don't contain
`/ \ ? # %` see verbatim output. Anyone who intentionally embedded
URL-structural bytes in a substituted value needs to review — the
bytes are now encoded. New `percent-encoding = "2.3"` direct dep
(was transitive of `url` 2.5).

Regression: 21 new tests (9 integ in
`tests/security_t33_url_interp.rs` covering V1..V7 + boundary +
`parallel_http` parity; 12 unit in `src/steps/url_interp.rs`).

### 2. UDS short-circuits honour `internal_requests.allowed_urls` (T-34, PR #167)

**Behaviour change on the allowlist-enforced path only.** Pre-fix,
the `unix://` scheme dispatch and the `host_alias_map` host-rewrite
in `HttpClient::request_with_ct` both ran BEFORE `check_ssrf`. A DSL
with `url: "${incoming.body.target}"` could submit
`unix:///var/run/sensitive.sock` and bypass the operator's
allowlist entirely. Same gap for a `http://<alias>` URL matching
`host_alias_map`.

Post-fix: new `HttpClient::enforce_allowlist_for_non_http` runs at
the head of both UDS branches. Policy:

- **Empty `allowed_url_prefixes`** → no-op (back-compat for existing
  deployments + `uds_transport.rs` / `issue_T2_uds_body_cap.rs`
  tests).
- **Non-empty allowlist** → every outbound URL must match an entry.
  `http` / `https` URLs use the existing structured
  `allow_entry_matches`; `unix://` URLs use literal URL-string prefix
  match (operator who intends a specific UDS writes
  `allowed_urls: ["unix:///run/resql.sock"]`).

**Migration:** operators with no `allowed_urls` set see no change.
Operators who HAD set an allowlist that was being silently bypassed
now get it enforced — if a current deployment intentionally used
`unix://` or an aliased host under a non-empty allowlist, add the
explicit `unix:///...` or `http://alias/...` prefix entry. Rejection
shape: `url not in internal_requests.allowed_urls: <url>` —
`RuuterError::HttpRequest`, DSL-catchable via an `error:` branch.

Regression: 4 integ tests in `tests/security_t34_uds_ssrf.rs`
(attack-blocked, path-scoped-allowlist unknown-host rejection,
empty-allowlist back-compat, opt-in `unix://` admit).

### 3. New Rust public API (additive only)

T-33:
- `pub fn steps::url_interp::interpolate_url_template(&str, &ScriptEngine, &ExecutionContext) -> Result<String>`
- `pub fn steps::url_interp::interpolate_url_template_value(&str, &ScriptEngine, &ExecutionContext) -> Result<Value>`

T-34:
- `fn HttpClient::enforce_allowlist_for_non_http(&self, url: &str) -> Result<()>` (private — called from the two UDS branches of `request_with_ct`).

No existing signature changed.

### 4. Co-shipped merges in the v0.15.0-rc window

Other PRs that landed between v0.14.0-rc (2026-12-09) and this bump:
- **#164** — one OTel CLIENT span per outbound `http.*` / `parallel_http`
  peer call (export-on path only). Service maps now draw Ruuter →
  callee edges. With export OFF nothing changes.
- **#165** — exported SERVER span's `http.response.status_code` is an
  `i64` instead of the string `"200"`. Backend queries matching the
  string form must flip to the number.
- **#166** — `opentelemetry` 0.32 + `rquickjs` 0.15 security bumps
  (GHSA-w9wp-h8wv-79jx, RUSTSEC-2026-0709). `tower util` feature now
  enabled explicitly; `https://` OTLP/gRPC endpoint rejected at
  exporter-build time (fall-through to local logging).

## Behaviour-change surface as of v0.14.0-rc (symbolic logging of DSL constants: #160)

DSL constants (`[#NAME]` / `#{NAME}`) stay symbolic in step logs
instead of being substituted-and-leaked. Shipped as PR #161, closes
issue #160. **Zero DSL migration** — existing YAML files run
identically; `constants.ini` files round-trip unchanged. Full detail
in [CHANGELOG.md § 0.14.0-rc](CHANGELOG.md#0140-rc---2026-12-09).

### 1. Symbolic logging of constants (issue #160, PR #161)

**Behaviour-change on the per-step INFO log line and HTTP transport
WARN.** Pre-fix: the parser substituted `[#NAME]` / `#{NAME}` into
the raw YAML blob before parsing, so by the time an executor
emitted its step log line the resolved value was already baked in.
Any constant whose value was a bearer / API-key / signed-callback
token leaked into log aggregation, SIEM ingests, and backup storage.
Post-fix: the parser runs a second unsubstituted parse and overlays
the raw forms onto each leak-sensitive field; executors emit the
raw symbolic form in step-log attributes. DSL semantics are
unchanged — the engine still evaluates the resolved form for
anything that leaves the engine.

Covered surfaces:
- `switch` condition expressions (`expr=`).
- `log:` step payloads — scalar / mixed `${runtime}` + `[#CONST]`
  / mapping / array shapes (`msg=`).
- `return:` body previews (`return.body=`). Wire response body
  still carries the resolved value — DSL author chose to return
  it, so it goes out — the log just doesn't repeat it.
- Switch JS parse / eval error path — `RuuterError::ScriptEvaluation`
  messages are sanitised before reaching the 500-response path.
- `call: http.*` URLs (`url=`), including the HTTP transport-failure
  WARN which strips the full URL from the reqwest error chain via
  `Error::without_url()`.
- `state.*` key + `state.set` value previews (`key=` / `value=`).
  Store op uses the resolved values; `redact_body_fields` continues
  to layer on top.

NOT covered (DSL-author responsibility or mitigated by existing
machinery): outbound `http.*` body / headers / query (DEBUG-only,
masked by `logging.redact_headers` / `redact_body_fields`),
request-side `${incoming.headers.authorization}` echoes (not a
constant), `assign:` → later `log:` taint propagation,
`template:` call guard-response body previews (runtime response
data, no DSL symbol to swap in — `redact_body_fields` is the
mitigation).

Fail-soft: if the raw parse itself fails (fringe case where a
substituted constant value coincidentally makes YAML parseable
where the raw form is not), the overlay is skipped and the DSL
loads with pre-fix log output; the engine does not refuse to load.

### 2. Rust public-API additions (#161)

Affects Rust embedders only (no downstream library consumer known
— Ruuter ships as a binary). YAML in, YAML out, `/_/sources`,
serialisation all work unchanged.

- New public type `crate::dsl::interpolate::InterpolatedExpr
  { raw, resolved }` with `::new(raw, resolved)` and
  `::from_literal(s)`.
- `crate::steps::Condition.condition` changes from `String` to
  `InterpolatedExpr` (the one field-type change).
- `crate::steps::LogStep` gains `log_resolved: Option<Value>`
  (`#[serde(skip)]`).
- `crate::steps::ReturnStep` gains `return_value_resolved:
  Option<Value>` (`#[serde(skip)]`).
- `crate::steps::HttpArgs` gains `url_resolved: Option<String>`
  (`#[serde(skip, default)]`).
- `crate::steps::StateOp::{Get,Delete}` gain `key_resolved:
  Option<String>`; `StateOp::Set` gains both `key_resolved` and
  `value_resolved: Option<Value>` (all `#[serde(skip, default)]`).

`/_/sources` + any direct serialiser callers now carry the author's
raw symbolic form for `return:`, `log:`, `http.*` URL, and
`state.*` key/value — operator intent preserved, no secret round-
trips through disk.

### 3. Test-harness consolidation (#161)

Pre-existing boilerplate — `SharedBuf` / `MakeWriter` / `capture`
— was copy-pasted across 8 subscriber-capturing test files. Moved
to `tests/common/mod.rs` so new test files import rather than
duplicate. The common `capture()` is now parameterised on
`tracing::Level` (INFO for step-log tests, WARN for config-boot
tests). `tests/issue_T5_statestore_bounded.rs` keeps its own
mutex-wrapped `CaptureGuard` because it deliberately serialises
parallel test threads; it still shares `SharedBuf` with common.

## Behaviour-change surface as of v0.13.0-rc (OTLP continuity: #155 supersedes #151)

W3C trace-context continuity + SERVER span fields + OTLP transport
choice + resource-env + headers for the OTel export path. Shipped
as PR #155, superseding external contributor PR #151. Opt-in via
the standard OpenTelemetry env vars; with `OTEL_EXPORTER_OTLP_ENDPOINT`
unset nothing changes. No Rust public-API breaks, no DSL semantic
change, no HTTP wire change on the export-off path. Full detail in
[CHANGELOG.md § 0.13.0-rc](CHANGELOG.md#0130-rc---2026-12-03).

### 1. Exported `http_request` span is a SERVER child of the inbound `traceparent` (#155)

**Behaviour change on the export-on path only.** Pre-fix the
exported span always started a NEW trace: `handle_request` adopted
the inbound `traceparent` into the DSL context but never set it as
the OTel parent, so exported trace ids matched neither `X-Trace-Id`,
the log `trace_id` nor the services Ruuter called. Post-fix:

- Span is kind SERVER, child of the inbound `traceparent`;
  absent / invalid → new root.
- The propagated/echoed `traceparent` (DSL context, `http.*` steps,
  response header) is the request span's own context: same trace
  id as inbound, Ruuter's span id. `X-Trace-Id` = log `trace_id` =
  exported trace id. Downstream services nest under Ruuter's span.
- `http.response.status_code` recorded on the span; `otel.status_code`
  = `ERROR` for 5xx, unset for 4xx (per OTel HTTP semantic conventions).
- OTel-only fields (`otel.kind`, `otel.status_code`,
  `http.response.status_code`) are created `Empty` on the span and
  recorded only when export is active, so log output on the export-off
  path is byte-identical to pre-fix.

### 2. Resource + transport + headers follow the standard env vars (#155)

**Additive env-var surface.** All opt-in; read only when
`OTEL_EXPORTER_OTLP_ENDPOINT` is set.

- `OTEL_RESOURCE_ATTRIBUTES` is now honoured and merged with
  Ruuter's `service.name` (`OTEL_SERVICE_NAME`, default
  `ruuter-on-rust`) and `service.version` (from `CARGO_PKG_VERSION`),
  which take precedence. Pre-fix the resource carried `service.name`
  only.
- `OTEL_EXPORTER_OTLP_PROTOCOL` / `OTEL_EXPORTER_OTLP_TRACES_PROTOCOL`
  = `grpc` (default, 4317) | `http/protobuf` (POST
  `<endpoint>/v1/traces`, 4318). Unknown values warn on stderr and
  fall back to gRPC. Pre-fix the exporter spoke plaintext gRPC only.
- TLS (`https://`) is supported over OTLP/HTTP via the existing
  `reqwest` client (system roots via reqwest's default native-tls).
  gRPC stays plaintext (tonic is built without TLS); an `https://`
  endpoint with gRPC logs a startup warning on stderr.
- `OTEL_EXPORTER_OTLP_HEADERS=k=v,k2=v2` (values URL-encoded) is sent
  on every export, e.g. `authorization=Bearer%20<token>`. Parsed by
  opentelemetry-otlp; values are never logged by Ruuter.

### 3. New Rust public API (#155)

Additive only — nothing in `observability` changed signature.

- `observability::otel_active() -> bool`
- `observability::otlp_transport_from_env() -> OtlpTransport`
- `pub enum OtlpTransport { Grpc, HttpProtobuf }`
- `observability::otel_resource(service_name: &str) -> Resource`
- `observability::build_span_exporter(endpoint: &str) -> Result<SpanExporter, String>`
- `observability::set_parent_from_traceparent(&tracing::Span, &str)`
- `observability::traceparent_of(&tracing::Span) -> Option<String>`
- `#[doc(hidden)] observability::set_otel_active_for_tests(bool)`

### 4. Dependencies

`opentelemetry-otlp` gains `http-proto` + `reqwest-client` features;
lockfile adds `opentelemetry-http 0.27`. No new direct dependencies.
Also lockfile-bumps `pin-project-lite` to `0.2.19` (the `0.2.17`
yank started failing audit/deny on every branch — see
[CHANGELOG § 0.13.0-rc Fixed](CHANGELOG.md#0130-rc---2026-12-03)).

## Behaviour-change surface as of v0.12.1-rc (self-audit: #146)

Self-audit of DSL production-readiness gaps. Admin-gated runtime
endpoint + build-time CLI counterpart + two parse-time error
promotions. Shipped as PR #147 (issue #146). No wire-level
behaviour change on upgrade for any DSL that was actually working.
Full detail in
[CHANGELOG.md § 0.12.1-rc](CHANGELOG.md#0121-rc---2026-10-07).

### 1. `GET /_/audit/dsl` admin endpoint (issue #146, PR #147)

**Additive admin endpoint.** Admin-gated (same posture as
`/_/unguarded`, `/_/openapi.json`, `/_/sources`, `/_/state-stats`
— requires `RUUTER_ADMIN_ENABLED=true`). Returns a flat findings
list sorted by `(project, dsl, code)` so dashboards get stable
diffs across polls. Severity split: `error` (unambiguously
broken), `warning` (drift / posture gap), `info` (soft signal).

Response shape:

```json
{
  "totals": { "projects": 3, "dsls": 42, "errors": 0, "warnings": 11, "info": 7 },
  "findings": [
    { "project": "ljvis", "dsl": "POST/users",
      "severity": "warning",
      "code": "declaration.body.over_declared",
      "message": "...",
      "fields": ["note"] }
  ]
}
```

Hot-reload-aware: the endpoint reflects the LIVE loaded tree, so
findings surface regressions that passed CI but were introduced
by a filesystem edit after boot.

### 2. `dsl-lint --audit` CLI flag (issue #146, PR #147)

**Additive CLI flag.** Build-time surface for the same engine —
runs against the filesystem instead of the loaded tree. Pairs
with the existing `--require-guard` (#45) and
`--require-internal-explicit` (#143) strict modes; orthogonal
check modes, any combination works. Errors in the audit flip the
process exit code; warnings and info findings print but don't
fail the build.

### 3. V1 check catalogue (`src/dsl/audit.rs`)

Grouped by category from issue #146. Codes are stable string keys
— adding one is minor-bump surface, renaming one is breaking.

**Category A — Declaration completeness (OpenAPI quality)**:
`declaration.missing` (warning), `declaration.description_missing`
(info), `declaration.returns_missing` (info),
`declaration.legacy_flat_allowlist` (info),
`declaration.body.type_missing` (info).

**Category B — Allowlist drift (declared vs actually used)**:
`declaration.{body,params,headers}.{over,under}_declared`
(warning). Framework-level headers (`authorization`,
`traceparent`, `content-type`, `x-trace-id`) excluded from
over/under checks.

**Category C — Security posture (v1 subset)**:
`declaration.required_but_unused` (warning).

**Category E — Internal + reachability (ties to issue #143)**:
`declaration.internal_missing` (info; same signal as
`dsl-lint --require-internal-explicit`).

**Deferred to v2 follow-up**: Category C's `unchecked_dereference`
and `untyped_arithmetic` (need expression AST walking), Category
D (cross-DSL guard contract), Category F (OpenAPI `returns:` vs
DSL `return:` status mismatch). Tracked in issue #146 thread.

### 4. Two parse-time error promotions

**DSL load fails; hot-reload keeps previous good version.** Each
of these is unambiguously broken; a DSL that trips one was never
functional at the wire.

- `declaration.strict: true` without any allowlist (`allowlist.*`
  or legacy `allowed_*`). The "strict reject unknown keys"
  posture has no referent — every request trivially passed. Now
  rejected at parse time.
- `declaration.allowlist.required_one_of` referencing a field not
  in THIS DSL's own allowlist. Resolution is purely local;
  guards' declarations do not contribute. A reference to a non-
  existent field means the OR-group can never match, so requests
  on the "wrong" branch silently 400'd.

Deliberately NOT promoted: `allowed_body_on_bodyless_method`
(body allowlist on `GET` / `DELETE`). Issue #75 documents a
legitimate Java-parity pattern where body allowlist on GET
enforces presence of the same field name in the query string.
Downgraded to a soft audit finding only.

### 5. New Rust public API

- `src/dsl/audit.rs::audit_tree(http: &HttpDsls) -> Vec<Finding>`
  — top-level entry point for both surfaces.
- `pub struct Finding { project, dsl, severity, code, message, fields }`.
- `pub enum Severity { Error, Warning, Info }`.

Minor-API surface addition; no existing signature changed.

## Behaviour-change surface as of v0.12.0-rc (ljvis-2 batch: #143)

One new DSL field + one new config block + one new `dsl-lint` flag
shipped as PR #144. Motivated by `kemit-ee/ljvis-2#515` — 36
`ruuter-internal` DSLs externally reachable without authentication.
No Rust public-API breaks, no wire-level behaviour change on
upgrade. Full detail in
[CHANGELOG.md § 0.12.0-rc](CHANGELOG.md#0120-rc---2026-10-07).

### 1. `declaration.internal` + `declarations:` config (issue #143, PR #144)

**Additive DSL field + additive config block. Zero wire change on
upgrade.** A DSL whose effective `internal` is `true` returns 404
(not 403 — avoids leaking that the route exists) for external HTTP.
`template:` sub-calls and self-call-shortcircuited `http.*` reach
the DSL via `DslRouter::execute_dsl` directly and bypass the gate.

Three-level fallback for an absent `declaration.internal`:
1. Per-DSL `declaration.internal` if set.
2. Else `AppConfig.declarations.default_internal` if set in `ruuter.yaml`.
3. Else framework-default `false` (public). Hard-coded fallback so
   an upgrade without touching `ruuter.yaml` or any DSL keeps every
   route public — the feature is strictly opt-in.

New top-level config block in `AppConfig`:
- `declarations.default_internal` (default `false`) — the fallback
  value when `declaration.internal` is absent on a DSL. Flip to
  `true` on `ruuter-internal`-shaped instances where every DSL
  should be private unless explicitly opted out with
  `declaration.internal: false`.
- `declarations.missing_internal_policy` (default `Silent`) —
  boot-time diagnostic policy when a DSL has no `declaration.internal`.
  `Silent` keeps upgrade logs quiet; `Warn` emits one WARN per
  DSL naming the file path; `Error` refuses to boot. The default
  was chosen as `Silent` so pre-feature deployments see zero new
  WARN output on upgrade.

New Rust public API:
- `pub struct DeclarationStep { ..., pub internal: Option<bool> }`
  (serde `skip_serializing_if = "Option::is_none"`).
- `pub struct DeclarationsConfig { default_internal: bool,
  missing_internal_policy: MissingInternalPolicy }` with
  `DeclarationsConfig::default()` matching pre-feature behaviour.
- `pub enum MissingInternalPolicy { Silent, Warn, Error }` with
  `Default = Silent`.
- `impl Dsl { pub fn effective_internal(&self, default_internal: bool) -> bool }`
  — resolves the three-level fallback.

Observability surface:
- `/_/openapi.json` emits `x-internal: true` on operations where
  the DSL explicitly declares `internal: true`. Operator-level
  fallback does NOT synthesize the extension — only explicit
  per-DSL `true` is marked, so flipping `default_internal: true`
  on an instance doesn't silently relabel every route.
- `/_/unguarded` adds an `internal: bool` field alongside `guards`
  on every audited route. Operators can distinguish "externally
  reachable without a guard" (the actual risk surface) from
  "internal and not reachable at all" (declared private). Filter
  on `.internal == false` for the audit that matters.

CI enforcement:
- `dsl-lint --require-internal-explicit` — new strict mode that
  errors on any HTTP DSL omitting `declaration.internal`. Opt-in;
  default `dsl-lint` runs are unchanged. Pairs with
  `missing_internal_policy: silent` at runtime so adopters can
  catch the gap at build time without any boot WARN noise.

Dispatch wiring:
- Gate lives in `DslRouter::handle_request_inner` AFTER the
  pass-through proxy early-dispatch (issue #134) but BEFORE the
  16 MiB inbound Content-Length preflight. A flood of oversized
  requests to an internal route never reads a byte off the socket.
- `template:` and self-call-shortcircuit paths bypass the handler
  entirely and reach `execute_dsl` directly, so internal DSLs
  stay reachable in-process (the point of the feature).
- Guards still run on internal DSLs reached via `template:` /
  self-call — internal is reachability, not authorization.

Known limitation shipped (documented in
`book/src/dsl/internal-dsls.md`):
- A `declaration.proxy:` route is NOT consulted by the internal
  gate — the proxy early-dispatch happens first. Operators who
  need a proxy route to be internal-only use a parent guard on
  headers / mTLS DN instead. Tracked as a follow-up if real-world
  usage demands it.

## Behaviour-change surface as of v0.11.0-rc (eFTI batch: #134, #135, #136, #137)

Three new DSL primitives shipped in one minor-bump batch (PRs
#138–#140), driven by the Estonian eFTI Gate retiring its Klite
multiplexer and adopting Ruuter as the mandatory AS4 entry point.
No Rust public-API breaks; one wire-level behaviour change (proxy
routes bypass the global 16 MiB preflight). Full detail in
[CHANGELOG.md § 0.11.0-rc](CHANGELOG.md#0110-rc---2026-10-07).

### 1. `parallel_http` step (issues #135 + #136, PR #139)

**Additive DSL primitive, no breaking change.** Bounded concurrent
fan-out to N peer services with three aggregation modes
(`collect_ok`, `collect_all`, `first_n`). Uses
`tokio::task::JoinSet` + `Arc<tokio::sync::Semaphore>` for a
bounded in-flight count. Each peer dispatches through the engine's
shared `HttpClient` so SSRF, pinned-DNS, and the #89 transport-
error contract (`status: 0`, `error: "..."`) apply identically.
Result array is ordered by input position (completion order is
deliberately lost). Composes with `detach` for the eFTI K4 pattern:
fan out to peer gates in a detached task, write the result array to
Postgres, caller polls back.

New Rust API: `StepEngine::http_client() -> &HttpClient` (new
accessor; no existing signature changed). New `DslStep::ParallelHttp`
variant on the untagged step enum (parse-dispatched on
`parallel_http:` discriminator, no caller breakage).

### 2. `detach` step (issue #137, PR #138)

**Additive DSL primitive + new config block, no breaking change.**
Continue DSL work after the HTTP response is sent. Parent continues
immediately to `next:`; sub-steps inside `do:` run sequentially in
source order on a snapshotted `ExecutionContext` (fresh variables
map; readonly fields shared). New top-level config:

- `detach.max_inflight` (default `256`) — process-wide
  `tokio::sync::Semaphore` cap on concurrent detached tasks.
  Overflow fails the step with `RuuterError::DslExecution` so the
  DSL can route to `error:` or fall through. `null` disables the
  cap; boot WARN fires when `null` + non-loopback listener.
- `detach.shutdown_grace_secs` (default `15`) — SIGTERM-drain
  window. The registry drains AFTER axum / UDS listeners stop
  accepting (same ordering as T-30), so inbound requests that fire
  detach as their last step don't lose work on a rolling deploy.

New Rust API: `ExecutionContext::snapshot(&self) -> Self`,
`StepEngine::with_detach_registry(DetachRegistry) -> Self`,
`StepEngine::detach_registry() -> Option<&DetachRegistry>`.
Boot WARN helper `config::warn_on_detach_defaults`.

### 3. Pass-through binary proxy routes (issue #134, PR #140)

**Additive new declaration shape + one wire behaviour change.**
`declaration.proxy: { upstream, max_body_bytes, ... }` turns a DSL
into a streaming byte-identical HTTP proxy for AS4 / eDelivery
traffic. The request body is forwarded to the upstream unchanged
(no buffering, no parsing, no Content-Type reinterpretation); the
upstream's status, headers, and body are returned unchanged. DSL
body is intentionally empty — the router dispatches to the proxy
handler before StepEngine runs.

- **Streaming end-to-end** (hyper inbound → `futures::Stream<Bytes>`
  → `reqwest::Body::wrap_stream`). No decompression on the proxy
  client (`.no_gzip().no_brotli().no_deflate()`).
- **Hop-by-hop stripping on both legs** (RFC 7230 §6.1) including
  dynamic hop-by-hop headers named in the client's `Connection:`
  list. `traceparent` is forwarded (not hop-by-hop).
- **Guards still run** against a header-only `ExecutionContext`
  (empty `incoming.body`). Guards that read `incoming.body` on a
  proxy route see `{}` — use headers / params.
- **Security floor preserved**: SSRF, DNS pinning, Content-Length
  preflight, mid-stream size cap on both legs, Content-Encoding
  allowlist, per-route in-flight Semaphore, inbound idle-frame
  timeout, overall request-timeout.
- **Dedicated reqwest client pool** sized by new top-level
  `pass_through_proxy:` config
  (`pool_max_idle_per_host` 32, `pool_idle_timeout_ms` 90000,
  `connect_timeout_ms` 10000). Separate from `http.*`'s pool so a
  saturated proxy workload cannot starve normal outbound traffic.
- **Transport errors** mapped via `classify_transport_error` → `502
  + {error: "proxy_transport_error", kind: "..."}` (same `kind`
  strings as #89 stubs).

**Wire behaviour change:** proxy routes bypass the framework-wide
16 MiB inbound Content-Length preflight (`MAX_INBOUND_BODY_BYTES`
in `src/router/mod.rs`). Their own `declaration.proxy.max_body_bytes`
cap applies instead. Non-proxy routes unchanged. Operators who need
the previous cap on a proxy route set `max_body_bytes: 16777216`
explicitly.

Parse-time errors (rejected at DSL load time):
- `declaration.proxy:` + any body allowlist (`allowlist.body:` or
  the legacy flat `allowed_body:`) — mutually exclusive;
  byte-identical proxying would be defeated by body parsing.
- `declaration.proxy:` + any action step in the DSL body — error.
- `declaration.proxy.upstream` empty / `max_body_bytes: 0` /
  unknown entries in `allowed_encodings` (known: `identity`, `gzip`,
  `deflate`, `br`, `zstd`) — errors.

Known caveats shipped (documented in `book/src/dsl/proxy.md`):
- `Expect: 100-continue` is auto-ack'd by hyper on inbound (no
  forward-and-relay path yet).
- HTTP/1.1 trailers are not forwarded (reqwest and axum body
  streams carry data frames only).

Both tracked as follow-up work.

## Behaviour-change surface as of v0.10.1-rc (h2ck.me v1 batch-2: T-23, T-24, T-28, T-30, T-31, T-32)

Six items shipped in one round, PRs #126–#131. One client-facing
wire change (T-28), one concurrency correctness fix (T-24), one
operator-facing surface addition (T-30 graceful shutdown), and
three additive test/docs/scaffolding items (T-23 fuzz, T-31 JSON
depth pin, T-32 query-param docs). Full detail in
[CHANGELOG.md § 0.10.1-rc](CHANGELOG.md#0101-rc---2026-09-18).

### 1. Multipart part-count + per-part-size caps (T-28, PR #129)

**DSL / wire behaviour change.** `IncomingRequestsConfig` gains
two Optional caps: `multipart_max_parts` (default `Some(100)`)
and `multipart_max_part_size` (default `Some(4 * 1024 * 1024)`).
Either cap breached surfaces as `413 Payload Too Large` with a
structured JSON body naming the violated limit
(`multipart_too_many_parts` / `multipart_part_too_large`, with
the `limit` value). Parse-level errors still map to `400` with
the existing `multipart parse:` prefix.

Per-part size enforced mid-stream — a 500 MB single part aborts
at 4 MiB + 1 byte, not after buffering the full 500 MB.

**Migration:**

- Client hard-coded to "400 = any multipart problem" → add a
  413 branch, or set both caps to `null` in ruuter.yaml to
  preserve pre-fix unbounded behaviour.
- Existing DSLs unchanged; caps operate at the parser boundary.

### 2. `StateStore::set` TOCTOU on same-key contention (T-24, PR #126)

**Concurrency correctness fix, no API change.** Pre-fix, the
update-vs-new-key branch split `contains_key(&key)` from a
subsequent `inner.insert(key, value)` across two DashMap
operations. Two threads racing on the SAME new key could both
pass the "vacant" observation and both bump the per-project
counter before either committed the insert. With T-5's
per-project entry cap enabled, that over-count caused premature
"cap reached" rejections under load.

Post-fix, the branch is decided under the DashMap shard lock via
the `Entry` API. The `Occupied` arm handles updates without a
count change; the `Vacant` arm sees "new key" exactly once per
real insert. `StateStore::update` keeps its existing soft-cap
posture (comment at `src/state/mod.rs`) — its closure may be
user-supplied and must not run under a shard lock.

### 3. Graceful shutdown on SIGTERM / SIGINT (T-30, PR #128)

**Operator-facing surface + observable behaviour change.**
Pre-fix, `src/main.rs` awaited `axum::serve(...)` (and each
multi-listener spawned task) without a shutdown-signal hook.
Kubernetes rolling deploys / `docker stop` / `systemctl stop`
delivered SIGTERM to a process with no handler installed —
either it kept accepting until the k8s SIGKILL, or tokio dropped
tasks partway through a DSL run, tearing the in-flight HTTP
response the caller was waiting on.

Post-fix, a single `tokio::sync::watch` shutdown signal is
flipped by a dedicated watcher task when SIGINT or SIGTERM
arrives. Each `axum::serve` call consumes it via
`with_graceful_shutdown` (stops accepting, waits for in-flight
requests to complete). UDS accept loops `tokio::select` on the
same signal, then drain a `JoinSet` of in-flight per-connection
tasks with a bounded grace window (`SHUTDOWN_GRACE_SECS = 15`;
connections still active past the wall are `abort_all`'d with a
WARN naming the leak).

SIGTERM handling is `#[cfg(unix)]`-gated so the crate remains
buildable on Windows for developer dev-loop purposes; on
non-Unix only Ctrl+C fires the signal.

`SHUTDOWN_GRACE_SECS` is currently a compile-time constant; add
a config knob when a downstream deployment reports needing a
different value.

### 4. `incoming.params` last-wins docs + stale-alias fix (T-32, PR #130)

**Docs only.** `book/src/dsl/context.md` now documents duplicate
query-key resolution: `?x=a&x=b` → `${incoming.params.x}` is
`"b"` (last wins, HashMap iteration order over
`url::form_urlencoded::parse`). Two footgun cases named
(attacker-picked value, silent drop) and the framework's
non-position on multi-value keys documented (no built-in array
primitive; encode multiplicity into the value shape).

Companion small doc fix: the pre-existing table entry for
`incoming.query` was inaccurate — the JS runtime only binds
`incoming.params`. Table entry updated.

Regression pin in `tests/issue_T32_query_param_last_wins.rs`
fails loudly if the collision policy ever changes.

### 5. cargo-fuzz scaffolding + JSON depth pin + rustls bump (T-23, T-31, chore)

**No production code change.** New `fuzz/` crate (own workspace)
with two initial targets: DSL YAML loader (`DslParser::parse_content`
no-panic invariant) and JSON body deserialiser (round-trip
invariant `parse(serialize(v)) == v`). CI workflow
`.github/workflows/fuzz.yml` runs both nightly at 03:00 UTC for
10 minutes each on nightly-toolchain runners. Requires
`cargo install cargo-fuzz` and a nightly toolchain for local runs.

`tests/security_json_depth.rs` pins `serde_json`'s implicit
~128-layer recursion cap — depth-100 admits, depth-200 rejects.
If a future `serde_json` bump raises or removes the limit, the
"depth 200 rejected" assertion starts returning 2xx and the
release gate fails loudly.

Transitive `rustls` 0.23.40 → 0.23.45 for RUSTSEC-2026-0285
(TLS 1.3 handshake messages accepted across encryption
boundaries). Ruuter uses rustls only via `reqwest` → `hyper-rustls`
and the `dsl-test` HTTPS harness; no direct source touch.

## Behaviour-change surface as of v0.10.0-rc (h2ck.me v1 T-1..T-16)

Sixteen backlog items shipped in one minor-bump batch, PRs #101–#116.
Two Rust-API breaks, two client-facing behaviour changes, six new
operator surfaces, three P0 security fixes, five boot WARNs. Full
detail in [CHANGELOG.md § 0.10.0-rc](CHANGELOG.md#0100-rc---2026-09-12).

### 1. `StepEngine::new` requires `guards` + `guards_mode` (T-4, PR #104)

**Rust API breaking.** Pre-fix, `guards: Option<SharedGuards>` was
populated via a `with_guards()` builder — any embedder that forgot
the builder call silently reopened the v0.9.11-rc H1 template-bypass.
Post-fix: `pub fn new(http_client: HttpClient, guards: SharedGuards,
guards_mode: GuardMode) -> Self`. The `with_guards` builder is gone.
Callers with legitimately no guards pass a new module-level helper
`empty_shared_guards()` — an explicit call reviewers can spot. Any
future call site that forgets guards fails to compile.

**Migration:**
```rust
// Before:
let engine = StepEngine::new(http_client)
    .with_guards(shared_guards, cfg.guards.mode);

// After:
let engine = StepEngine::new(http_client, shared_guards, cfg.guards.mode);

// No-guards case (test fixtures, dsl-test harness):
let engine = StepEngine::new(
    http_client,
    ruuter_on_rust::steps::engine::empty_shared_guards(),
    cfg.guards.mode,
);
```

Internal callers (main.rs, testkit, dsl-test, ~50 tests) updated in
PR #104. External embedders must follow the same shape.

### 2. `StateStore::set` / `update` return `Result` (T-5, PR #105)

**Rust API breaking + new config surface.** Pre-fix, `StateStore`
was an unbounded `DashMap<StateKey, Value>` — a DSL keying state on
request data (`state.set(key = ${incoming.body.foo})`) could OOM the
process. Post-fix:

- New config `state.max_entries_per_project` (default `100_000`,
  `null` = unbounded).
- `StateStore::set(...)` returns `Result<()>`. A new-key insert
  past the cap fails with `RuuterError::InvalidStep("state.set
  rejected for project 'X': entry count N reached the cap
  max_entries_per_project=M …")`. Existing-key updates are always
  allowed.
- `StateStore::update(...)` returns `Result<Value>` with the same
  cap contract on new-key inserts.
- `StateStore::delete` decrements the per-project count.
- 80%-of-cap boot WARN fires once per project.
- New admin endpoint `GET /_/state-stats` under `admin_router`.

**Migration for direct callers:** `store.set(...)?` on the DSL path
(the framework's own step executor already does this). External
callers must `?` or `.expect()` on both `set` and `update`.

### 3. Multipart uploads key on field name, not filename (T-10, PR #110)

**DSL behaviour breaking.** Pre-fix, `filename.or(name)` in
`parse_multipart_body` meant an attacker-controlled filename (path
traversal, homoglyph) became the `incoming.body.<key>` a DSL read
downstream. Post-fix: `name.or(filename)`. Field name wins;
filename is used ONLY when the field has no `name=`. Anonymous
fields still fall back to `"part"`.

**DSL-author migration:** `${incoming.body['note.txt']}` from a
multipart upload → `${incoming.body.file}` (the stable form-field
name). Standard form contracts already do this.

### 4. Wrong method on known path → 405 + `Allow:` (T-15, PR #115)

**HTTP wire behaviour.** RFC 7231 §7.4.1 compliance. Pre-fix,
`PUT /svc/things` when only `GET /svc/things` was routed returned
`404`. Post-fix: `405 Method Not Allowed` with `Allow: GET, POST,
PUT` (sorted alphabetically) + body
`{"error":"Method Not Allowed","allow":["GET","POST","PUT"]}`.
Paths that don't resolve for ANY method still `404`. Unknown
projects still `404`. Path-param resolvers work correctly:
`PATCH /svc/things/42` when only `GET /svc/things.yml` matches via
suffix-stripping → `405 + Allow: GET`.

**Client migration:** clients hard-coded to `404 == unknown` on
existing-path/wrong-method may want to also branch on 405. Non-
existent paths still return 404 — the semantic that has always
held.

### 5. `RUUTER_HTTP_REWRITE` behind `dev-http-rewrite` Cargo feature (T-6, PR #106)

**Env-var behaviour + build shape.** Pre-fix, the rewriter code
shipped in every release binary; an operator who accidentally set
`RUUTER_HTTP_REWRITE` in prod silently disabled SSRF for the
rewritten origin (only a boot WARN as mitigation). Post-fix:
`rewrite_url_for_tests` and `rewrite_env_is_active_in_release` are
compiled ONLY when `debug_assertions` is on OR the
`dev-http-rewrite` Cargo feature is enabled.

**Operator posture:**
- Stock `cargo build --release` → rewriter compiled out. Setting
  the env in prod is a no-op.
- CI builds `--features dev-http-rewrite` so `dsl-test` scenarios'
  `http_rewrite:` blocks keep working (see `.github/workflows/tests.yml`).
- Downstream integration harnesses that want the rewriter in a
  release binary must enable the feature explicitly.

### 6. Everything else — configuration surface

Non-breaking additions worth knowing:

- **T-1 (PR #101)**: `http_response_size_limit` absent-YAML default
  is now `Some(16 * 1024 * 1024)`. Pre-fix it silently fell back to
  `None`; the AppConfig-default `Some(16 MiB)` only applied on
  no-ruuter.yaml boots. Set to `null` explicitly to opt out; a boot
  WARN names the field when you do.
- **T-2 (PR #102)**: UDS transports cap the response body mid-
  stream via `http_body_util::Limited` + Content-Length preflight.
  Post-hoc `enforce_status_and_size` removed as dead code.
- **T-3 (PR #103)**: DNS-rebinding TOCTOU on `check_ssrf` closed
  by pinning reqwest via `ClientBuilder::resolve(host, addr)` to
  the exact IP the check saw.
- **T-7 (PR #107)**: New config `incoming_requests.request_timeout_ms`
  (default `30_000`, `null` = disabled) wired via
  `tower_http::timeout::TimeoutLayer`. Breaches surface as
  `408 Request Timeout`.
- **T-8 (PR #108)**: Content-Length preflight in `handle_request`
  returns `413 Payload Too Large` before body read when declared
  CL > 16 MiB.
- **T-9 (PR #109)**: Boot WARN when any listener binds non-loopback
  AND `response_default_headers` doesn't include the OWASP baseline
  (`X-Content-Type-Options`, `X-Frame-Options`, `Strict-Transport-
  Security`, `Referrer-Policy`).
- **T-11 (PR #111)**: New `ruuter-doctor` binary — pre-boot config
  sanity checker. Exit 0 clean / 1 warnings would fire / 2
  unparseable / 3 bad args. Ships in the container alongside
  `dsl-lint` and `dsl-test`.
- **T-12 (PR #112)**: 54 shipped DSL samples got `declaration:`
  blocks demonstrating the feature.
- **T-13 (PR #113)**: Boot WARN when `csrf.allowed_origins` is
  empty (CSRF check silently off).
- **T-14 (PR #114)**: `RUUTER_OFFLINE=true` env short-circuits
  every outbound HTTP call to the #89 transport-error stub
  (`status: 0, error: "offline"`). Boot WARN when set.
- **T-16 (PR #116)**: Unknown-project 404s no longer echo the
  client's raw first URL segment as `dsl.project` in the trace
  span / access log. Renders as `<unknown>`.

## Behaviour-change surface as of v0.9.15-rc (issues #89 / #90 / #91 / #92)

One catchability contract change, one config-default flip, and a
docs/tooling round. Landed as three separate PRs on top of v0.9.14-rc.
Full detail in [CHANGELOG.md § 0.9.15-rc](CHANGELOG.md#0915-rc---2026-09-10).

- **`http.*` transport failures are catchable by the DSL (#89, PR #94).**
  Pre-fix, connection-refused / DNS failure / TLS-handshake error /
  read-or-write timeout on an `http.get` / `http.post` step
  propagated as `RuuterError::Http`, aborting the run and producing
  the framework's generic 500. Post-fix, the transport error is
  surfaced in-band as a stub `HttpResponse { status: 0,
  error: Some(kind), body: {error, message}, headers: {} }` bound
  to the DSL's `result:`. Author options:
    - Branch in a subsequent `check_*` switch on
      `${result.response.status == 0}` (the reporter's pattern for
      gateway/adapter DSLs emitting semantic 502s).
    - Inspect the specific kind via `${result.response.error}` —
      stable short strings: `timeout`, `connect`, `request`, `body`,
      `decode`, `unknown`. Mapping helper is public:
      `http_client::classify_transport_error`.
    - Wire an `error:` handler on the step.
    - Fall through to `next:` if neither `error:` nor an inspection
      is set.
  Policy-level pre-flight rejections (SSRF blocked, host-allowlist
  denial, malformed URL, response-size cap) still raise — those are
  ops decisions, not availability events. The allow-list-miss path
  (upstream returns a real status outside `http_codes_allow_list`)
  is unchanged: still raises when no `error:` handler is set. New
  field on `HttpResponse`: `error: Option<String>`. Pre-existing
  tests that asserted `res.is_err()` on transport failure paths
  were updated to assert on the stub shape instead.
- **`stop_in_case_of_exception` default is now `true` (#92, PR #95).**
  Rust's `bool` Default is `false`, so `#[serde(default)]` on the
  field deserialised an absent value as `false`, tripping
  `warn_on_stale_config_fields` on every boot for operators who
  never set the field. Fix: `#[serde(default =
  "default_stop_in_case_of_exception")]` returning `true`, matching
  the engine's actual behaviour (always halts on step error).
  Explicit `false` in `ruuter.yaml` still WARNs — that's the
  intended surface for "you set a value we can't honour."
- **Supported JS subset documented and empirically verified (#90,
  PR #96).** `book/src/dsl/expressions.md` rewritten with a 26-row
  support matrix pinned by `tests/issue_90_js_subset.rs` — every row
  runs against BOTH Boa (default) and QuickJS
  (`--no-default-features --features scripting-quickjs`) on every
  release-gate cycle. New "Deliberately unsupported" section names
  `console.*`, `fetch`, `require`, `eval`, `new Function`, async /
  Promise, `setTimeout`, filesystem / process — each with a
  DSL-shaped alternative. Not runtime-visible; docs + test-pin only.
- **`dsl-lint` scalar-quoting warnings across five classes (#91,
  PR #96).** New `book/src/dsl/yaml-gotchas.md`. `dsl-lint` now
  emits WARNs (never errors) for: `: ` inside an unquoted `${…}`,
  ` #` inside one, `,` inside one in flow context, values starting
  with reserved YAML metasyntax (`!`, `&`, `*`, `%`, `@`, backtick),
  and Unicode homoglyphs in structural YAML (fullwidth colon, en
  dash, em dash, hyphen). Homoglyph check is scoped to
  pre-`#`-comment structural region and skips quoted regions, so
  em dashes in doc comments / quoted prose don't false-positive.
  `dsl-lint DSL/samples` baseline unchanged (64 files, 0 errors,
  3 warnings — all pre-existing unresolved-constant refs).

## Behaviour-change surface as of v0.9.14-rc (issues #82 / #83 / #85)

Three small fixes on top of v0.9.13-rc. Landed in commit `6c699b7`
(PR #86). Full detail in
[CHANGELOG.md § 0.9.14-rc](CHANGELOG.md#0914-rc---2026-09-09).

- **Tools ship in the image (#83).** `dsl-lint` and `dsl-test` are
  under `/usr/local/bin/` in the published image; downstream CI can
  `docker run … turnerrainer/ruuter:<tag> dsl-lint --dsl DSL` with
  no full path and no separate build. `publish.yml` smoke test
  invokes `--help` on both arches before cosign signs.
- **Template header nulls dropped (#85).** A `template:` step whose
  `headers:` value evaluates to `undefined` no longer forwards
  `header: "null"` (the four-byte string) to the child DSL. Matches
  the pre-existing null-drop at `http_client` (#57) and
  `return_step`. DSLs that intentionally sent the string `"null"`
  as a header value must send it explicitly.
- **Step-key list unified (#82).** `src/steps/mod.rs::{STEP_KEYS,
  ACTION_STEP_KEYS}` are the single source of truth consumed by
  both `src/dsl/parser.rs` and `src/bin/dsl_lint.rs`. Pinned by a
  unit test + a `tests/issue_82_dsl_lint_step_recognition.rs`
  integration test that would have caught PR #80 the day it landed.
  New `DSL/samples/WS/inbound/roles.yml` closes the coverage gap
  where `dsl-lint DSL/samples` had no shipped `ws_tag:` DSL.

## Behaviour-change surface as of v0.9.13-rc (issue #79 + PR #80)

Issue #79 (sviljus): a `template:` step inside a guard whose target
is under the same guard used to stack-overflow the tokio worker
(fatal-abort regression from v0.9.11-rc H1). Landed in commit `688a4a2`
(PR #81). PR #80 (also sviljus): `dsl-lint` now accepts `ws_tag:`
steps. Full detail in
[CHANGELOG.md § 0.9.13-rc](CHANGELOG.md#0913-rc---2026-09-09).

- **Guard `template:` recursion is broken by a per-request stack.**
  `ExecutionContext::guard_stack` holds keys of guards currently
  mid-execution. All three guard-loop call sites (HTTP entry, WS
  upgrade, template step) push before running and pop via RAII
  drop-guard. Template step filters `applicable_guards_for(target)`
  against the stack, so same-key cycles are skipped. Not a breaking
  change for any correctly-shaped DSL — the pre-fix crash made
  shipping the bad shape impossible.
- **`MAX_GUARD_DEPTH = 32`** — belt-and-braces for exotic
  mutual-recursion (three-guard cycle) patterns. Breach surfaces as
  `RuuterError::DslExecution { step: "guard", … }` with a diagnostic
  listing every key on the stack.
- **`dsl-lint` now accepts `ws_tag:`.** Two-year drift between the
  parser's `ACTION_KEYS` and the linter's `KNOWN_STEP_KEYS` closed.
  Follow-up work (single source of truth + regression test + sample
  DSL) tracked in issue #82.

## Behaviour-change surface as of v0.9.12-rc (issue #75)

Issue #75 landed in commit `223f2a1` (PR #76) — `declaration.allowlist`
contract fixes. None of these are breaking for a correctly-shaped
DSL, but they change observable behaviour on the buggy paths the
reporter identified. Full detail in
[CHANGELOG.md § 0.9.12-rc](CHANGELOG.md#0912-rc---2026-09-08).

- **Guards run BEFORE `allowlist:` stripping.** A route's
  `allowlist.headers` no longer strips headers the parent guard
  reads. If a route had unexplained 401/400 from its parent guard
  after adding `allowlist.headers`, retest — the workaround (drop
  the allowlist) is no longer needed.
- **`required: false` is honoured.** Structured `allowlist.body:`
  entries no longer force presence unless `required: true` is
  explicit. Legacy flat `allowed_body: [...]` unchanged.
- **Missing required → `400`, not `500`.** Client-side tests that
  asserted `status == 500` on this path must flip to `400`. Body
  shape unchanged.
- **Body `type:` mismatch → `400`.** Declared `type: string` /
  `integer` / etc. is now enforced at the wire. If any DSL declared
  a type for OpenAPI purposes while accepting the wrong type at the
  wire, callers now see `400`.
- **New posture: `additive: true`.** Third choice alongside `strict:`
  — allowlist is documentation-only, undeclared fields pass through.
  Mutually exclusive with `strict:` (parse-time error if both set).
- **Guards can declare their own contract.** `required:`,
  `required_one_of`, and body `type:` are enforced against the raw
  request before a guard's steps run. Guards with only
  `override_ancestors: true` are unaffected.
- **New: `allowlist.required_one_of`.** Per-section OR-of-alternatives
  groups. Motivating case: "X-Api-Key OR X-Internal-Service-Token".

## Breaking-change surface as of v0.9.11-rc (h2ck.me audit fixes)

Five hardening changes landed in commit `ecbfe1b` (PR #72). Any DSL
or operator config from ≤ v0.9.10-rc must be reviewed against these
four contract changes before upgrading. Full detail lives in
[CHANGELOG.md § 0.9.11-rc](CHANGELOG.md#0911-rc---2026-09-04).

### 1. `template:` calls now run the target DSL's guards (H1)

A public DSL that says `template: admin/things` used to bypass
`POST/admin/.guard.yml`. It no longer does. The template step runs
every applicable guard against the CHILD context; a guard returning
`>= 400` short-circuits and the caller's `${result}` binds the guard's
response.

**Grep for callers to review:**

```bash
grep -rE "^\s*template:\s*" DSL/
```

Any hit whose target path is under a guarded directory needs one of:

- Forward the required auth explicitly:
  ```yaml
  - template:
      dsl: admin/things
      headers:
        authorization: "${incoming.headers.authorization}"
  ```
- Or restructure so the shared logic lives in a non-guarded
  `templates/shared/…` DSL that both the guarded and public callers
  reach.

### 2. WebSocket upgrades now run guards (H2)

Any WS DSL under a project with a `.guard.yml` now runs that guard on
connect. Pre-fix, `handle_ws_upgrade` skipped guards entirely.

**Grep for WS DSLs whose project has a guard:**

```bash
for ws in $(find DSL -path '*/WS/*.yml'); do
    proj=$(echo "$ws" | cut -d/ -f2)
    ls DSL/$proj/*.guard.yml DSL/$proj/**/*.guard.yml 2>/dev/null | \
        head -1 | xargs -I{} echo "$ws  ->  {}"
done
```

The guard runs against a synthesized context whose `incoming.headers`
and `incoming.params` carry the WS handshake. There is no body. Guards
that dereferenced `incoming.body` will now fail; rewrite them against
headers/params.

### 3. `/_/openapi.json` is admin-gated (M1)

Previously mounted on the public router. Now mounted on
`admin_router()` alongside `/_/sources` and `/_/unguarded`. Any client
scraping `curl http://…/_/openapi.json` unauthenticated will now get a
404 unless `RUUTER_ADMIN_ENABLED=true` is set (and paired with
reverse-proxy auth in front of `/_/*`).

**Best-practice env for a public deployment:**

```bash
# admin endpoints OFF on the public listener
# (RUUTER_ADMIN_ENABLED unset or 'false')
```

**Best-practice env for an admin-only listener (behind proxy auth):**

```bash
RUUTER_ADMIN_ENABLED=true
```

Never expose the admin listener directly; put mTLS or OIDC in front.

### 4. `RUUTER_HTTP_REWRITE` warns loudly in release builds (M2)

The env var is documented test-only but the code path was compiled
into every release binary. Setting it silently disabled `check_ssrf`
allowlists and `block_private_networks` for the rewritten origin. It
now logs a `WARN` at boot in release builds, right after the "Loaded
config from …" line, so a misconfiguration is visible before the first
outbound request.

**Grep your Docker Compose / K8s manifests / systemd units:**

```bash
grep -rE "RUUTER_HTTP_REWRITE" .
```

**Best practice:** never set `RUUTER_HTTP_REWRITE` in prod. It exists
purely for `dsl-test` and integration harnesses. If you see it in a
release manifest, remove it.

### 5. WS outbound writer channels bounded, default 256 (M3)

Every WS registration used to allocate `mpsc::unbounded_channel`. Slow
or dead readers combined with `broadcast_where` fan-out could grow the
process memory without limit. Senders are now bounded
`mpsc::Sender<Outbound>` at `DEFAULT_OUTBOUND_QUEUE_CAPACITY = 256`.

**Behavioural change:** `WsRegistry::send` returns `Err` when a peer's
queue is full. `broadcast` / `broadcast_where` skip full peers so a
single slow subscriber can't stall fan-out to fast ones.

**DSL authors:** if a step assumed `ws_send` always succeeded, wire an
`error:` branch or accept "the framework logs and continues" as the
fallback.

## Config surface (best-practice defaults)

The full config is in `src/config/mod.rs` and every knob has a safe
default. Only override what you need.

| Setting | Default | When to change |
|---|---|---|
| `RUUTER_ADMIN_ENABLED` | unset (off) | Set to `true` ONLY on a listener you have your own auth in front of |
| `RUUTER_HTTP_REWRITE` | unset | Never set in prod — see M2 above |
| `internal_requests.disabled` | `false` | Set `true` in a locked-down deployment that never needs to reach internal services |
| `block_private_networks` (per outbound origin) | `true` | Only `false` for a test harness binding on `127.0.0.1`; production always `true` |
| `proxy.trusted` | `[]` | Populate with your load balancer's IPs; XFF / X-Real-IP are only promoted to `incoming.origin` when the direct TCP peer is in this list |
| WS outbound queue capacity | `256` | Only raise if you have a legitimate slow-writer burst pattern; document in a comment when you do |

## Config file resolution

At boot Ruuter looks for a YAML config file in this priority:

1. `--config <path>` CLI flag
2. `RUUTER_CONFIG=<path>` env
3. `./ruuter.yaml` or `./ruuter.yml` in the working directory
4. Built-in defaults if none of the above exists

Worked example with every top-level knob:
`DSL/samples/ruuter.yaml.example`. Copy to `./ruuter.yaml` and edit.

## Repo conventions worth knowing

- **`cargo fmt` and `cargo clippy -D warnings` are hard gates.** Land
  fmt fixes and lint fixes in the same commit as the code that
  breaks them; do not ship a PR that fails the release gate.
- **`Cargo.lock` is tracked.** Binary crate — needed for reproducible
  Docker builds and locked CI runs.
- **DSL YAML samples in `book/`** must be pure block style. No
  flow-style `{ … }` maps, no inline arrays. A reader must be able to
  copy any snippet straight into a DSL file.
- **`state.*` is a per-process cache**, not a KV store. No TTL, no
  eviction, no persistence. Container restart wipes it. Anything
  durable belongs upstream (typically Resql).
- **RC tags use bare `-rc`, not `-rc.N`**. Every version-carrying
  file must match on release day: `Cargo.toml`, `Cargo.lock`, `README.md`
  badge + docker pull recipes, `book/src/introduction.md` badge,
  `CHANGELOG.md` entry heading.
- **Container is hardened by default** in `docker-compose.yml`:
  `read_only`, `no-new-privileges`, `cap_drop: ALL`, memory and CPU
  limits. Do not remove any of these when adding a service.

## Where to look for more detail

| Topic | File |
|---|---|
| Full CHANGELOG | `CHANGELOG.md` (top-of-file `[Unreleased]` + `[0.9.11-rc]`) |
| SSRF match rules + blocklist | `book/src/framework/ssrf.md` |
| `state` step semantics + samples | `book/src/dsl/steps/state.md` |
| Idempotency (DSL-side) | `book/src/dsl/idempotency-pattern.md` |
| CI security gate config | `.github/workflows/security.yml`, `.cargo/audit.toml` |
| Test map (h2ck.me v0.9.10-rc regressions) | `tests/security_h2ck_v0_9_10_rc.rs`, `tests/security_hardening.rs`, `tests/security.rs` |
| DSL reference | `book/src/SUMMARY.md` (rendered) or `docs/DSL_REFERENCE.md` (single page) |

# Server reference — environment variables and HTTP API

`xazz-server` powers the REST API and the browser Visual IDE. This page is the
canonical reference for the environment variables the server process reads and
for the HTTP API route table. Container-specific defaults (ports, volumes, image
paths) live in [Docker](DOCKER.md); the security gate rules and payloads live in
[Security guardrail](SECURITY_GUARDRAIL.md).

Unset variables fall back to the defaults below. The server binds loopback by
default and only enforces authentication when at least one credential variable
is set.

## Authentication

| Variable | Default | Meaning |
|---|---|---|
| `XAZZ_SERVER_TOKEN` | unset | If set, every request needs `Authorization: Bearer <token>`. `X-Xazz-Tenant` is ignored and the tenant is empty. |
| `XAZZ_TENANT_TOKENS` | unset | `tenant=token,tenant=token` multi-tenant map. A request must send `X-Xazz-Tenant: <tenant>` plus `Authorization: Bearer <token>` matching that tenant. |
| `XAZZ_ADMIN_TOKEN` | unset | Admin Bearer token, or a comma-separated list for rotation. An admin may target any `X-Xazz-Tenant` namespace and is recorded under `X-Xazz-Actor` (default `admin`). |
| `XAZZ_ADMIN_ACTORS` | unset | `token:actor,token:actor` admin credentials with a **pinned** audit actor. A bound token ignores `X-Xazz-Actor`, so the credential cannot impersonate another actor. |

Resolution order for a request: admin credentials first, then the tenant map,
then the single token. When **none** of the four variables is set, every request
is allowed (default local-only behavior). `XAZZ_ADMIN_ACTORS` entries split on
the **last** `:` so a credential may itself contain colons; `XAZZ_ADMIN_TOKEN`
entries are comma-separated.

## Bind, paths, and execution

| Variable | Default | Meaning |
|---|---|---|
| `XAZZ_BIND` | `127.0.0.1:8005` | Listen address. Set `0.0.0.0:8005` in a container to reach the service from outside. |
| `XAZZ_WEB_DIR` | `web/` next to the executable | Directory served as the static Visual IDE (must contain `index.html`). |
| `XAZZ_EXEC_PATH` | `xazz` next to the server | Absolute path to the `xazz` CLI the server spawns to run pipelines. 이 서버 전용 경로 설정은 자식 프로세스 환경에서 제거된다. 러너가 같은 디렉터리의 `xazz-exec`를 찾으므로 CLI·러너·엔진을 함께 배치해야 한다. Pinning it is the deployment-hardening path (see [Security model](design/security-model.md)). |
| `XAZZ_EXEC_TIMEOUT_SECS` | runner default (`300`, or `3600` when the CLI detects `train(...)`) | Hard timeout for one run, passed through to the runner. Values `<= 0` are ignored. The CLI raises the default for long `train`/sweep pipelines (`--train-hint`, #103); set this to override. |

## Differential-privacy budget

Per-tenant ε/δ envelopes are enforced by the server and injected into each run.

| Variable | Default | Meaning |
|---|---|---|
| `XAZZ_TENANT_DP_BUDGET` | `10.0` | Per-tenant total ε envelope. Non-finite or `<= 0` falls back to the default. |
| `XAZZ_TENANT_DP_DELTA_BUDGET` | `1e-4` | Per-tenant total δ envelope. Values outside `[0, 1)` fall back to the default. |
| `XAZZ_TENANT_DP_WINDOW_SECS` | `0` | Rolling budget window in seconds; `0` means cumulative (no window). Clamped to ~10 years. Overridable per tenant via `PUT /dp/budget/window`. |
| `XAZZ_DP_RESERVATION_TTL_SECS` | `3600` | How long a cross-instance DP reservation stays valid before another instance may reclaim it. Values `<= 0` fall back to the default. |
| `XAZZ_DP_MAX_EPSILON` | unset | Opt-in **per-query** ε cap (issue #118), independent of the policy pack's `max_epsilon`. `/execute` rejects with `422` before reserving budget when any `withDp` ε exceeds it (the error names the step and ε); the runner inherits the variable and re-checks it in `apply_dp`. Invalid or `<= 0` disables the cap. |
| `XAZZ_TENANT_DP_WINDOW_HISTORY_MAX` | `1000` | Per-tenant cap on retained DP-window override change-history rows. Invalid or `0` falls back to the default. |

The remaining ε/δ handed to a run is emitted as `XAZZ_DP_BUDGET` /
`XAZZ_DP_DELTA_BUDGET` in the child's environment; these are internal and not
meant to be set by operators.

## Policy-history retention

Policy-pack and retention-override histories are append-only audit trails with
per-tenant count caps and an optional time-based expiry.

| Variable | Default | Meaning |
|---|---|---|
| `XAZZ_TENANT_POLICY_HISTORY_MAX` | `1000` | Per-tenant cap on retained policy-pack change-history rows. Invalid or `0` falls back to the default. |
| `XAZZ_TENANT_POLICY_HISTORY_TTL_SECS` | `0` | Per-tenant policy-history expiry window in seconds; unset or `0` disables time-based expiry (count cap only). Overridable per tenant via `PUT /security/policy/history/ttl`. |
| `XAZZ_TENANT_POLICY_TTL_HISTORY_MAX` | `1000` | Per-tenant cap on retained retention-window override change-history rows. Independent of the policy-history cap. |
| `XAZZ_POLICY_HISTORY_SWEEP_SECS` | `3600` | Interval between periodic retention sweeps (seconds); `0` disables the sweep. Invalid values fall back to the default. |

## Execution engine (inherited)

The server passes its environment to the spawned CLI/runner, so execution-engine
variables also apply to server-initiated runs. See
[GPU & ONNX backends](GPU_BACKENDS.md) for `XAZZ_BACKEND`, `XAZZ_DEVICE`, and
`XAZZ_LOG`, [Security guardrail](SECURITY_GUARDRAIL.md) for `XAZZ_POLICY_PATH`
and the `XAZZ_SLM_*` hook, and [Data source connectors](CONNECTORS.md) for
`XAZZ_STREAMING`. The server itself sets `XAZZ_RESOURCE_TELEMETRY=1` on each run
so the CLI relays `[xazz:resources]` telemetry (issue #128); it is not meant to
be set by operators.

## HTTP API

The route reference for `xazz-server`. Authentication, the `X-Xazz-Tenant` /
`X-Xazz-Actor` headers, the single-token mode, and CORS behavior are described in
[Authentication](#authentication) above; every tenant-scoped route resolves the
tenant from the request and only ever returns that tenant's data. The security
gate endpoints' rules and payloads are detailed in
[Security guardrail](SECURITY_GUARDRAIL.md).

| Method | Path | Description |
|---|---|---|
| `POST` | `/execute` | Execute a `.xzz` program — **422** + report on violation; **429** + `Retry-After` when at capacity or another instance holds the tenant's DP reservation (transient contention is retried briefly before failing closed) |
| `POST` | `/schema` | Multipart CSV upload (`file` field); infers and returns a schema (**413** above the size cap) |
| `GET` | `/health` | Liveness probe: `{ status, version, timestamp }` |
| `POST` | `/catalog` | Compile the code and return the pipeline catalog + column lineage (**422** on compile error) |
| `GET` | `/security/policy` | Active policy + sLM config |
| `PUT` / `DELETE` | `/security/policy` | Install / remove the authenticated tenant's policy pack |
| `POST` | `/security/policy/check` | Inspect only, no execution (200 even on violation) |
| `GET` | `/security/policy/history` | Tenant policy-pack change history (`?cursor=` / `?limit=`) |
| `GET` / `PUT` / `DELETE` | `/security/policy/history/ttl` | Effective policy-history retention window (`PUT` sets a tenant override, `DELETE` clears it) |
| `GET` | `/security/policy/history/ttl/history` | Retention-window override change history |
| `GET` | `/security/policy/history/sweep` | Periodic retention-sweep observability: `{ enabled, interval_secs, runs, last_sweep_epoch, last_removed }` (process-global; in-memory, resets on restart) |
| `POST` | `/security/remediate` | Remediated code + violation report |
| `POST` | `/security/audit` | Hash a code string and append it to the audit log (`{ hash, algorithm, timestamp, code_length, index, record_hash }`) |
| `POST` | `/security/verify` | Check `sha256(code) == hash` and whether that hash is in the log (proof of audit, not of execution) |
| `GET` | `/security/audit/log` | Entire audit log (`{ count, records }`) |
| `GET` | `/security/audit/log/{hash}` | Records matching a code hash (**404** when none) |
| `GET` | `/security/audit/chain` | Verify the hash-chain (`{ intact, records }`) |
| `POST` | `/security/inference/check` | Runtime output gate: scan a generated response and record the prompt/response hashes as audit evidence |
| `GET` | `/runs` | The tenant's recent runs, newest first (default cap 50) |
| `GET` | `/runs/{id}` | One run by id, tenant-scoped (**404** when absent) |
| `GET` | `/runs/{id}/resources` | Persisted resource telemetry; `{ available, resources }` or `{ available: false, reason }` |
| `GET` | `/runs/{id}/prediction` | Persisted predict (embedding) diagnostics; `{ available, prediction }` or `{ available: false, reason }` |
| `GET` | `/runs/{id}/training` | Persisted training report; `{ available, training }` or `{ available: false, reason }` |
| `GET` | `/dp/budget` | Tenant ε/δ budget status: spent/remaining, in-flight reservations, effective window (`window_source: "tenant" \| "global"`) |
| `POST` | `/dp/budget/reset` | Zero the tenant's accrued DP spend (audited; admins may delegate via `X-Xazz-Actor`) |
| `GET` | `/dp/budget/history` | DP budget reset history (`?limit=` / `?offset=` / `?cursor=`) |
| `GET` | `/dp/budget/stale-settle/history` | Stale reservation-settle history: tokens billed after their reservation was reclaimed (`?limit=` / `?offset=` / `?cursor=`) |
| `PUT` / `DELETE` | `/dp/budget/window` | Set / clear a per-tenant rolling budget window (`window_secs`; `0` disables) |
| `GET` | `/dp/budget/window/history` | Window-override change history (`?limit=` / `?offset=` / `?cursor=`) |

> `/actor` and `/tenant` are test-only probes that assert the request extensions
> (`Actor`, tenant) are populated; they are not registered on the production
> router and are not part of the public API.

History endpoints — `/security/policy/history`, `/security/policy/history/ttl/history`,
`/dp/budget/history`, `/dp/budget/window/history`, and
`/dp/budget/stale-settle/history` — share one pagination contract.
`?limit=` (default 100, clamped to 500) and `?offset=` page the newest-first list;
`?cursor=<id>` pages by id instead (returns rows with `id < cursor`) and ignores
`offset`, avoiding a deep `OFFSET` scan on large histories. Each response echoes
`limit`, `offset`, `cursor`, and `next_cursor` (the last row's id, or `null` on the
final page) so the next call can pass `next_cursor` as `?cursor=`.
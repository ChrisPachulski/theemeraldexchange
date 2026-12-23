# API contract

`openapi.json` is an OpenAPI 3.1 document generated from the Rust routers and
handlers, covering every route a client can reach through the gateway. It is
not written from `docs/API.md`; nothing in this directory except this file
and `BASELINE.md` is edited by hand.

| file | what |
|---|---|
| `openapi.json` | The contract: 231 client-reachable operations under `paths`, the sidecars' private routes under `x-eex-internal`, the gateway's proxy routes under `x-eex-proxies`. |
| `tv-client-subset.json` | The operations a TV/phone client implements, grouped by feature, self-contained (own `schemas`). |
| `summary.json` | Counts: operations by typing / auth class / service, in-process conformance totals. |
| `parts/<service>.json` | Each service's walked route table, operations and schemas. Written by that crate's `contract` test module. |
| `parts/gateway-probes.json` | What an anonymous caller, a member, an admin, a section-restricted member and a rating-capped member got from each operation, and the auth class that implies. |
| `conformance/<service>.json` | In-process conformance: real handler responses validated against the schemas. |
| `reports/server-http.json` | The same check over HTTP against a booted gateway. |
| `reports/client-*.json` | A client's conformance pass rate from its recorded requests. |
| `drift.json` | `docs/API.md` versus the contract. |
| `baseline.json`, `BASELINE.md`, `baseline/` | The Step 1 measurement taken before the contract existed. |

## How it is generated

Each service crate (`auth`, `gateway`, `media-core`, `iptv`, `transcoder`,
`recommender`) has a test-only `contract` module that

1. builds the crate's real axum `Router` and walks it (`api_contract::walk`),
2. registers one operation per method+path. Schemas are schemars-derived from
   the serde types the handlers use (`#[cfg_attr(test, derive(JsonSchema))]`
   beside the existing `Serialize`/`Deserialize`); bodies a handler builds
   with `json!` are declared in the module,
3. fails if a registered route has no operation or an operation names no
   route (`contract_part_is_current`),
4. replays `tests/vectors/api-<service>.json` against the router and validates
   every real response against the schemas (`real_responses_conform_to_the_contract`).

The gateway additionally sends every client-reachable operation through its
real gates as five actors and derives the auth class from the answers
(`auth_classes_are_what_the_gates_enforce`). `eex-contract` then joins the
parts: a sidecar operation becomes client-reachable when a gateway `forward`
route covers it, with the probe-derived class.

`x-eex-typing` on each operation: `typed` (schema derived or declared, and
checkable), `untyped` (opaque upstream JSON relayed as-is: Radarr, Sonarr,
SABnzbd), `unspecified` (handler-built JSON the contract does not type yet),
`non-json` (bytes, playlists, images, redirects, empty).

No handler's runtime behaviour changes: the derives are `cfg(test)`, the
tooling crate (`crates/api-contract`) is a dev-dependency, and the only
non-test edit is `gateway::app::api_routes`, which names the route table
`router()` already built.

## Commands

```
scripts/contract.sh check     # CI gate: stale file or route without an entry fails
scripts/contract.sh update    # regenerate parts, probes, openapi.json, subset, drift

cargo build -p gateway --bin eex-gateway
npx tsx contract/tools/conformance.ts server
    # real gateway + stub upstreams over HTTP -> reports/server-http.json

npx tsx contract/tools/conformance.ts client <recording.jsonl|.har> <name>
    # any client's pass rate -> reports/client-<name>.json

npx playwright test -c contract/playwright.capture.config.ts
    # web client, real gateway, recorded -> reports/recordings/web-integration.jsonl
npx playwright test -c contract/playwright.mocked.config.ts
    # web client, mocked tier, recorded -> reports/recordings/web-mocked.jsonl

npx vitest run tests/contracts/clientApiSurface.test.ts tests/contracts/contractLib.test.ts
```

## Recording a native client

Write one JSON object per request to a `.jsonl` file:

```
{"method":"POST","path":"/api/auth/device/link/start","status":200,"requestBody":{...},"responseBody":{...}}
```

or export a HAR, or point the client at
`npx tsx contract/tools/conformance.ts record <listen> <gateway-port> out.jsonl`.
Then run the `client` mode. A request is a pass when its method+path is an
operation, the status is declared for it, and the JSON bodies validate.

## Shared vectors

`tests/vectors/api-*.json` are ordered request/response steps with captures
(`{{code}}`), in the style of the other `tests/vectors` files. The Rust
services replay them in-process, `conformance.ts server` replays the auth and
gateway files over HTTP, and a native client can replay the same steps
against a server or use them as fixtures. `api-auth.json` holds the device
link start / claim / poll sequence a TV runs.

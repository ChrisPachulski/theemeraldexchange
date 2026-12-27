<div align="center">

# emerald-contracts

<em>A token must mean the same thing to every service that reads it.</em>

</div>

`emerald-contracts` defines the tokens, key derivation, `sub` parsing and PII
scrub keys shared across runtimes. The gateway, auth, IPTV, media-core,
transcoder and recommender link the Rust crate. The Apple app uses a Swift
port ([crate overview](src/lib.rs)).

[The integration tests](tests/vectors.rs) load six [shared fixtures](../../tests/vectors/)
for interoperability checks. They cover `stream-token-canonical`, `sub-namespace`,
`telemetry-pii-scrub`, `device-token-kid-rotation`, `internal-principal` and
`hkdf-parity`. [CI](../../.github/workflows/ci.yml) runs them in `rust-test`,
which must pass for the `rust` check.

## Frozen wire values

| What | Value | Code |
| --- | --- | --- |
| HKDF info — session | `eex/session/v1` | [`INFO_SESSION`](src/hkdf.rs) |
| HKDF info — device token | `eex/device-token/v1` | [`INFO_DEVICE_TOKEN`](src/hkdf.rs) |
| HKDF info — internal principal | `eex/internal-principal/v1` | [`INFO_INTERNAL_PRINCIPAL`](src/hkdf.rs) |
| `sub` — Plex | `^plex:(0\|[1-9][0-9]*)$` | [`PLEX_REGEX`](src/sub.rs) |
| `sub` — local | `^local:[0-9A-HJKMNP-TV-Z]{26}$` | [`LOCAL_REGEX`](src/sub.rs) |
| `sub` — Apple | `^apple:[0-9]{6}\.[0-9a-f]{32}\.[0-9]{4}$` | [`APPLE_REGEX`](src/sub.rs) |
| `sub` — Google | `^google:[0-9]{1,32}$` | [`GOOGLE_REGEX`](src/sub.rs) |
| `sub` — WorkOS | `^workos:user_[0-9A-HJKMNP-TV-Z]{26}$` | [`WORKOS_REGEX`](src/sub.rs) |
| Device token — initial TTL (renewed during use), kid | 180 days, `device-v1` | [Device defaults](src/device_token.rs) |
| Internal principal — TTL, kid | 60 s, `internal-v1` | [Principal defaults](src/internal_principal.rs) |
| Stream token — clock skew | `now + 30 ≥ nbf` and `now − 5 ≤ exp` (seconds) | [`enforce_time_window`](src/stream_token.rs) |

**Renaming an [HKDF info string](src/hkdf.rs) silently rotates every key
derived under that label.** The `sub` regex literals define the subject
contract. The Rust and Swift implementations must match exactly.
Run `scripts/check-server-vectors.sh` from the Apple checkout with the server
root as its argument to compare shared fixtures.

<details>
<summary>What a stream-token signature establishes and what to check next</summary>

```mermaid
%%{init: {"flowchart": {"defaultRenderer": "elk"}} }%%
flowchart TD
  token["Presented stream token"] --> verify{{"verify or verify_dual_key"}}
  verify --> valid{"Signature and claims valid?"}
  valid -->|"No"| deny["Reject the token"]
  valid -->|"Yes"| clock{{"enforce_time_window"}}
  clock --> window{"Inside the accepted window?"}
  window -->|"No"| deny
  window -->|"Yes"| scope["Check kind and resource for the request"]
  classDef request fill:#2a4858,stroke:#00f0ff,color:#e0e0e0
  classDef decision fill:#3a3a1a,stroke:#ffcc00,color:#e0e0e0
  classDef gateway fill:#1a3a2a,stroke:#00ff88,color:#e0e0e0
  classDef service fill:#1a1a2a,stroke:#8888cc,color:#e0e0e0
  class token request
  class valid,window decision
  class scope gateway
  class verify,clock,deny service
```

</details>

## Traps

- **Check time separately.** `stream_token::verify` and `verify_dual_key` check
  the signature and parse the claims. Call `enforce_time_window(&claims, now)`
  with Unix seconds before accepting the token. It applies the skew above,
  rejects `exp - iat` over 91 days and rejects `nbf` later than both `iat` and
  `exp` ([stream token checks](src/stream_token.rs)).
- **Stream tokens do not use HKDF.** They HMAC the raw UTF-8 bytes of
  `STREAM_TOKEN_SECRET` ([`sign`](src/stream_token.rs)).
  `INFO_STREAM_TOKEN_RESERVED` exists but is unused at v1, held so a future
  migration cannot reuse the label for something else (`src/hkdf.rs:17-22`).
- **Sign the canonical bytes.** [`canonical_bytes`](src/stream_token.rs) writes
  `exp, iat, jti, k, nbf, rid, sub, v` in that order with no whitespace.
  [`json_escape_string`](src/canonical.rs) matches the original TypeScript
  emitter. `serde_json` follows struct declaration order, which can change.
- **`parse_sub` requires the provider prefix.** Preserve it when a member links a TV.
  A WorkOS account and a local account use distinct namespaces.
- **Unknown stream kinds are rejected.** [`StreamKind::from_wire`](src/stream_token.rs)
  accepts `live`, `vod`, `series`, `catchup`, `segment`, `remux`, `playlist` and `recording`.

## Test

From the repository root with [Rust 1.96](../../rust-toolchain.toml), run the
crate suite. The tests read `tests/vectors/` from the repository root.

```bash
cargo test -p emerald-contracts
```

The `§N` markers in the sources (§3 device tokens, §5 stream tokens, §8 `sub`
namespaces, §15.3 telemetry scrub) index a cross-service contract that is not
tracked in this repo. All runtimes share the same wire formats. The table
above and `tests/vectors/` capture that agreement. A wire change requires
updating the shared fixtures and passing the CI checks.

<!-- seed:gap — author: when the untracked §-contract and this crate disagree, which wins? `src/device_token.rs:22-23` says "contract wins" over design.md. `src/sub.rs:5-6` says the regex literals here are the contract. State the tiebreaker. -->

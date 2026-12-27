# Contributing

The Emerald Exchange is proprietary, source-visible software (see
[LICENSE](./LICENSE)). The repository is public so the self-host installer
can fetch `selfhost/install.sh` directly and so the source is readable, not
because it is open for outside contribution.

## Code contributions

External code contributions are not accepted. There is no public issue
tracker for feature requests and no pull request process for this repo.
Reading the source, running your own instance, and reporting bugs are all
welcome; opening a PR is not the path for changes.

## Bug reports and security reports

- **Security issues** (auth, session, token, invite, or admin-gate bypasses;
  anything exploitable): follow [SECURITY.md](./SECURITY.md) and email
  **pachun95@gmail.com** directly. Do not open a public issue for anything
  exploitable.
- **Non-security bugs**: email the same address with the affected component
  (`crates/gateway`, `crates/auth`, `crates/media-core`, `crates/iptv`, `crates/transcoder`, `crates/recommender`, the
  SPA, or the Apple app) and reproduction steps.

## Running your own instance

Start with the [installation commands](README.md#quick-start-run-your-own-emerald-server).
The installer defaults to [one container](selfhost/docker-compose.one.yml).
The [five-container layout](selfhost/docker-compose.yml) adds optional
media tools. Both use published images. [DEPLOY.md](DEPLOY.md) describes
the separate NAS and Netlify deployment.

## How the maintainer runs the suites locally

From the repository root, use Node 26 and the Rust toolchain in
[`rust-toolchain.toml`](rust-toolchain.toml). See [development setup](README.md#quick-start-development)
for gateway prerequisites. The client packaging tests need `java` and
`javac` on `PATH` (JDK 21 works without the Android SDK). Install the
optional pre-push hook only in a regular clone where `.git` is a directory.

```bash
npm ci
npm run hooks:install     # optional, once per regular clone
npm run lint              # eslint .
npm run build             # tsc -b && vite build
npm test                  # vitest run
npm run test:coverage     # vitest run --coverage
npx playwright install chromium
npm run test:e2e          # mocked API in Chromium
```

Run the Rust workspace tests and the deployment and recovery checks.

```bash
cargo test --locked --workspace --all-targets
python3 -B -m unittest discover -s scripts -p 'test_*.py' -v
```

The integration tests start a local gateway. Build it first. The playback
project also needs Chrome or `EEX_CHROME_PATH` set to a Chrome for Testing
executable.

```bash
cargo build --locked -p gateway --bin eex-gateway
npm run test:e2e:integration
npm run test:e2e:playback
```

When changing a public endpoint, update the [API reference](docs/API.md)
and the [route policy](crates/gateway/tests/security_matrix/policy.rs).
The [client contract tests](tests/contracts/clientRoutes.test.ts) compare
each method and path in the reference with the exported policy.

See [Build & test](README.md#build--test) for a first-frame check.
[CI](.github/workflows/ci.yml) also checks the relevant device packages,
scripts, Rust targets and container builds. The [integration workflow](.github/workflows/e2e-integration.yml)
runs the real gateway against local upstream fixtures.

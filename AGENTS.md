# Repository Guidelines

## Project Structure
- Cargo workspace (`Cargo.toml` at the root): the Worker crate `girls-discord-bot` (`src/`, cdylib + rlib) and the
  pure logic crate `girls-core` (`core/`).
- `core/` decides everything: strings, detection, rendering and splitting, nonces, claims and leases, caps,
  failure classes and retries, the gateway protocol state machine, interaction parsing, payloads, config
  parsing. **It must stay pure**: no `worker`, `wasm-bindgen`, `js-sys` or `web-sys` dependency, no clock or
  randomness of its own (inputs are `now_ms`, `rand01`, strings and rows). Its tests and fixtures live in
  `core/tests/`.
- `src/` only moves data between the Workers APIs and `girls-core`: `lib.rs` (fetch, queue, scheduled entrypoints),
  `http.rs` (router, admin), `interactions.rs`, `consumer.rs` (queue consumer), `gateway_do.rs` + `gateway_sql.rs`
  (the `Gateway` Durable Object), `discord.rs` (REST client with the shadow gate), `media.rs`, `upload.rs`,
  `openai.rs`, `wai.rs`, `crypto.rs`, `net.rs`, `time.rs`, `env.rs`, `log.rs`, `panic_abort.rs`.
- `tools/fake_gateway.py` and `tools/fake_apis.py` are local stand-ins for the Discord Gateway, Discord REST,
  OpenAI and the CDN. `wrangler.jsonc` is production, `wrangler.dev.jsonc` local development.

## Build, Test, and Development Commands (Git Bash on Windows)
- `make test` → `cargo test --workspace` (core golden vectors and unit tests, plus the shadow-gate test).
- `make lint` → `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo clippy -p girls-discord-bot --target wasm32-unknown-unknown -- -D warnings`.
- `make dry-run` → `npx wrangler deploy --dry-run --outdir dist` (production config, no upload).
- `make fake-apis`, `make fake-gateway`, `make dev` (ports 8723, 8722, 8721); `make dev-panic` for the panic check.
- `npm ci` installs the pinned wrangler 4.156.0; always call it through `npx` / the Makefile.

## Coding Rules
- Rust 1.91, edition 2021. Both crate roots deny `unwrap_used`, `expect_used`, `panic`, `indexing_slicing`,
  `unreachable`, `todo`, `unimplemented` outside tests: use `get()`, `?`, `unwrap_or*`. A panic in the Durable
  Object aborts the object (`panic_abort.rs`); in the consumer it is a crash handled by the crash policy.
- Never hold a `RefCell` borrow across an `.await`. Durable Object SQL is synchronous; statements that must be
  atomic (claim + outbox + usage) run in one synchronous turn with no `.await` in between.
- Every log line starts with its emoji (`✅ 🔌 🆔 🔁 💓 🔒 🛑 🛬 🙈 ⏭️ 🧩 🚦 🧱 📮 📊 🧹 📤 🎙️ 👻 🧪 ⚠️ ❌ 📝 💥 🧯 ♻️ 🪦 🩺 📬 📣 ⏱️ 🧾`)
  and goes through `src/log.rs` (gated by `LOG_LEVEL`).
- **Privacy**: never log transcripts, summaries, interaction tokens, secrets, signed CDN URLs or job bodies.
  Filenames, IDs, lengths and durations are fine.
- **Shadow gate**: `src/discord.rs` is the only module that writes to Discord; in shadow mode every write is a
  logged no-op and OpenAI is never called. Keep the unit test that proves no request leaves the client.
- New user-facing strings go in `core/src/strings.rs`, byte-exact, with a test.

## Testing Guidelines
- Pure logic gets unit tests in `core/tests/` (golden vectors from the Python bot are in `core/tests/golden.rs`).
- Glue is tested with `wrangler dev` and the fakes; never against real Discord, OpenAI or Workers AI with
  production credentials. Signed interaction bodies come from the `sign_interaction` example (dev key in the
  git-ignored `.dev-interaction-seed`).

## Operations (production facts)
- Worker `girls-discord-bot` on `https://girls-discord-bot.aleqsd.workers.dev`; Durable Object class `Gateway`,
  object name `main`, location hint `enam`; queue `girls-transcribe` (DLQ `girls-transcribe-dlq`); cron
  `*/15 * * * *`.
- **Exactly one gateway Durable Object may be connected to Discord in the account.** Never run
  `wrangler dev --remote` with the gateway enabled, and never create a second Worker that opens a gateway session:
  two always-on objects exceed the Free DO duration allowance and every DO in the account then fails until
  00:00 UTC.
- A fresh object starts disabled and in shadow mode. Cutover order: interactions endpoint → stop the VPS bot →
  mode `live` → register commands → smoke tests (README "Deploy, shadow canary and cutover").
- Secrets (`DISCORD_BOT_TOKEN`, `OPENAI_API_KEY`, `ADMIN_TOKEN`, optional `ALERT_WEBHOOK_URL`) are set with
  `wrangler secret put` by the user; never commit or print them. `.dev.vars` holds fake local values only.

## Commit & Pull Request Guidelines
- Short imperative commit subjects (`Add`, `Fix`, `Refactor`); one coherent change per commit.
- Pull requests describe behaviour changes, new vars or secrets, and include `make test lint dry-run` results and
  log excerpts for Discord-facing changes.

# girls-discord-bot: Rust Worker on Cloudflare Workers. Targets run in Git Bash (GNU make).
# Deploys are run by a person, locally; `dry-run` never uploads anything.

.PHONY: test lint dev deploy dry-run tail status fmt fake-gateway fake-apis dev-panic

WRANGLER ?= npx wrangler
PYTHON ?= python
STATUS_URL ?= https://girls-discord-bot.aleqsd.workers.dev
export WRANGLER_SEND_METRICS = false

test:
	cargo test --workspace

lint:
	cargo fmt --all --check
	cargo clippy --workspace --all-targets -- -D warnings
	cargo clippy -p girls-discord-bot --target wasm32-unknown-unknown -- -D warnings

fmt:
	cargo fmt --all

# Local Worker (DO, queues, vars all local; no Workers AI) on http://127.0.0.1:8721.
dev:
	$(WRANGLER) dev -c wrangler.dev.jsonc --test-scheduled

# Same, built with the test-panic path (design section 3.7): the fake gateway's `panic` command then
# makes the Durable Object panic, which must abort it, drop the socket and RESUME.
dev-panic:
	RUSTFLAGS='--cfg feature="test-panic"' $(WRANGLER) dev -c wrangler.dev.jsonc --test-scheduled

fake-gateway:
	$(PYTHON) -u tools/fake_gateway.py --port 8722 --heartbeat-ms 5000

fake-apis:
	$(PYTHON) -u tools/fake_apis.py --port 8723

# Production build and validation without uploading.
dry-run:
	$(WRANGLER) deploy --dry-run --outdir dist

# Production deploy (person at the keyboard; see README "Deploy, shadow canary and cutover").
deploy:
	$(WRANGLER) deploy

tail:
	$(WRANGLER) tail girls-discord-bot --format pretty

# Needs ADMIN_TOKEN in the environment; `make status STATUS_URL=http://127.0.0.1:8721` for local runs.
status:
	@test -n "$$ADMIN_TOKEN" || { echo "ADMIN_TOKEN is not set" >&2; exit 1; }
	@curl -sS -H "Authorization: Bearer $$ADMIN_TOKEN" "$(STATUS_URL)/admin/status"; echo

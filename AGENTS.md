# Repository Guidelines

## Project Structure & Module Organization
- `girls_discord_bot/` holds the shipped package. `bot.py` wires the Discord client, transcription service, and health server; `config.py` centralises environment settings. The `services/` subpackage contains HTTP health handling and the OpenAI transcription adapter.
- `__main__.py` enables `python -m girls_discord_bot`; runtime logs land in `logs/` (git-ignored). Keep packaging metadata (`pyproject.toml`, `.egg-info/`) untouched unless you release.
- Add new behaviour inside `girls_discord_bot/` and keep external integrations in `services/` so the bot layer stays thin.

## Build, Test, and Development Commands
- `make install` provisions `.venv` and installs dependencies editable. Manual alternative: `python3.11 -m venv .venv && .venv/bin/pip install -e .`.
- `make run` (aka `python -m girls_discord_bot`) starts the bot against the active environment.
- `make lint` wraps `ruff check .` to catch formatting and quality issues before you push.

## Coding Style & Naming Conventions
- Use 4-space indentation, descriptive snake_case for functions/variables, PascalCase for classes, and uppercase snake case for module constants (`DEFAULT_LOG_LEVEL`).
- Add type hints and docstrings where they clarify behaviour; dataclasses (see `config.py`) keep settings immutable and explicit.
- `ruff` enforces the 100-character line limit and common lint rules—run it before commits.
- Reuse helpers such as `_format_block_quote` when expanding message flows to keep responses consistent.

## Testing Guidelines
- Add coverage under a top-level `tests/` package (create it if missing) with `pytest` or `pytest-asyncio`. Name files `test_<module>.py` and mirror the package layout.
- Mock Discord and OpenAI clients so unit tests run offline; execute suites with `pytest -q`.
- For new async handlers, assert message filtering, attachment detection, and error handling while stubbing `OpenAITranscriber.transcribe_bytes`.

## Commit & Pull Request Guidelines
- Keep commit subjects short and imperative (`Add`, `Fix`, `Refactor`), mirroring existing history (`Add setuptools configuration for package inclusion`). Group related edits; avoid WIP dumps.
- Each pull request should describe behaviour changes, note new env vars, and link issues. Include screenshots or logs when user-visible outputs change.
- Confirm `make lint` and smoke-level tests before requesting review; call out any skipped checks so reviewers understand residual risk.

## Configuration & Operations Notes
- Copy `.env.example` to `.env`, set `DISCORD_BOT_TOKEN` and `OPENAI_API_KEY`, and let `python-dotenv` load them locally; never commit secrets.
- For servers, `make update-service` stops the systemd unit, pulls main, reinstalls in place, and restarts. Verify with `systemctl status girls-discord-bot --no-pager` and `curl http://127.0.0.1:8767/healthz`.

# Girls Discord Bot

A Discord bot that transcribes voice messages and audio attachments, then replies with the transcript as a
block quote (plus a one-line summary for long messages). It runs on **Cloudflare Workers (Free plan)** as one
Rust Worker, `girls-discord-bot`, built with [workers-rs](https://github.com/cloudflare/workers-rs) 0.9.0.

## What users see

| Trigger | Answer |
|---|---|
| A voice message or an audio file (`audio/*`, `application/ogg`, `application/octet-stream`, or a `.ogg .mp3 .wav .m4a .webm` name) in any channel, thread or DM the bot can read | A real reply (no ping) with the transcript quoted (`> …`). Above 400 characters a last line `Résumé : …` is added (`Résumé indisponible pour le moment.` when no summary could be made). Long transcripts are split into up to 8 messages of ≤ 2,000 characters (the 8th ends with `> […] (transcription tronquée)`); the summary is last. Spoiler files (`SPOILER_` name or the spoiler flag) are wrapped in `\|\|…\|\|`. |
| `!health` or `!ping` (alone in the message, any case) | `Toujours debout, toujours sarcastique. ✅ Essaie encore de me fatiguer.` (at most once per channel per 30 s) |
| `/healthcheck` | Ephemeral `Tout roule. …` when the gateway is healthy and live, otherwise (also in shadow mode, where nothing is posted) `Je réponds, mais la transcription automatique est en pause. …` |
| **Apps → Transcrire** on a message (message context menu) | Transcribes that message (or the first forwarded message) and posts the transcript publicly as a reply, then confirms ephemerally with a link. Already transcribed → link to the existing reply; running → "déjà en cours"; nowhere to post → the transcript is sent privately. |
| An audio file the bot cannot handle | `⚠️ I couldn't transcribe \`file\`: …` (too large, request failed, empty transcript) or `⚠️ Something went wrong while processing that voice message.` |

Bots and webhooks are transcribed too; only the bot's own messages are ignored. Error texts stay in English,
everything else is French (unchanged from the Python bot).

## Architecture

```
                 Discord Gateway (wss)                    Discord (HTTP interactions)
                   ▲        │ MESSAGE_CREATE                         │
 IDENTIFY/RESUME/  │        ▼                                        ▼
 HEARTBEAT     ┌───┴──────────────────────────┐  /claim  ┌──────────────────────────┐
               │ Durable Object Gateway "main"│◄─────────│ Worker fetch             │
               │  socket reader + pre-filter  │  /health │  /interactions (Ed25519) │
               │  alarm: heartbeat, reconnect,│◄─────────│  /healthz (static)       │
               │  outbox flush, stats, purge  │◄─/kick───│  /admin/* (Bearer)       │
               │  SQLite: claims, outbox,     │          │ Worker scheduled (*/15)  │
               │  gateway_state, usage, meta  │          └──────────────────────────┘
               └──────────────┬───────────────┘
                              │ alarm: JOBS.sendBatch          ┌───────────────────────────┐
                              └───────────────────────────────►│ Queue girls-transcribe     │
               DO ◄── /progress, /complete ────────────────────│ (DLQ girls-transcribe-dlq) │
                                                               └─────────────┬─────────────┘
                                                                             ▼ one attachment per run
                                                               Worker queue consumer:
                                                               typing check → CDN → Whisper (Workers AI)
                                                               → gpt-transcribe fallback → Gemma / gpt-6-luna
                                                               → replies (paced, deterministic nonces)
```

- **One** SQLite-backed Durable Object (`Gateway`, name `main`, location hint `enam`) holds the only Discord
  Gateway session (intents 37376: guild messages, DMs, message content). Its **alarm** is the heartbeat clock
  (never more than 60 s away), so the object never depends on timers staying resident. Reconnects use a
  persisted exponential backoff and an identify token bucket (≤ 154 IDENTIFYs per day); RESUME is preferred.
- Socket events are pre-filtered on the first 96 characters; only `MESSAGE_CREATE`s with attachments or a
  `!health`/`!ping` are parsed. A claim (one per message, keyed by message ID) and an outbox row are written in
  one synchronous turn; the alarm flushes the outbox to the queue.
- The queue consumer does the work, **one attachment per invocation**, split into a work phase (≤ 12 min) and a
  post phase (≤ 2 min). Transcription: Workers AI `@cf/openai/whisper-large-v3-turbo` first, OpenAI
  `gpt-transcribe` on any Workers AI error or empty result, above `WHISPER_MAX_BYTES`, or once the day's free
  neurons are spent. Summary: Workers AI `@cf/google/gemma-4-26b-a4b-it`, then OpenAI `gpt-6-luna`
  (`store: false`). OpenAI uploads are streamed from the CDN.
- Failures are classified: transient ones retry through new queue messages (try 2 after 5 s, try 3 after 20 s),
  terminal ones answer `S5`/`S6` at once. A message whose consumer **crashed** twice gets `S6` without any AI
  work. Rate-limited posts continue in a delayed post-only message with the same text and nonces, so nothing is
  transcribed twice and no reply is duplicated.
- A panic inside the Durable Object calls `ctx.abort()` (a hook chained after workers-rs's own), which resets
  the object; the pending alarm brings it back and it RESUMEs.

### Free-plan budgets (assumed 3,000 events, 60 voice jobs/day)

| Meter | Use | Share |
|---|---|---|
| DO duration | 11,059 GB-s/day (one always-on 128 MB object) | 85 % of 13,000; **never run a second gateway DO** |
| DO requests | ≈ 2,700/day (heartbeat alarms, `/progress`, `/complete`, cron) | 2.7 % |
| DO rows written | ≈ 3,400/day | 3.4 % |
| Queue operations | ≈ 240/day | 2.4 % |
| Workers AI | ≈ 2,200 neurons/day | 22 % of 10,000 |

Caps far above normal use protect the shared account: 500 automatic attachments/day, 40 per author/day,
100 Transcrire/day, 100 health replies/day and 60 OpenAI audio minutes/day (`0` disables a cap).

Before a file goes to OpenAI, its cost in audio minutes is estimated, and the file is refused (`S5` +
`S10`) when today's spend plus that estimate would pass the cap:

- the duration Whisper measured, when Workers AI ran first;
- otherwise the duration the file's **container states**, read without decoding from its first 64 KiB and,
  for formats that keep their length elsewhere, its last 64 KiB or one box (at most 3 Range requests):
  Ogg (Opus, Vorbis, FLAC, Speex) last granule, MP3 Xing/Info/VBRI frame count or frame sizes, WAV,
  FLAC `STREAMINFO`, MP4/M4A `mvhd`, WebM `Duration` or last cluster, ADTS and AMR frame sizes;
- floors: a voice message never counts less than its size at Discord's 32 kbps voice bitrate (the uploader
  sets `duration_secs`); any other file never less than one minute, nor than its size at 128 kbps when the
  duration comes from headers an uploader could forge (every format but PCM WAV); a file whose container
  states no duration counts its size at 32 kbps.

A 10 MB Opus file at 6 kbps therefore counts its 3.7 h (refused), a 15 MB MP3 at 128 kbps its 15.6 min.
After the call, the duration OpenAI reports (`"usage":{"type":"duration",…}`) replaces the estimate. Spend
already reported to the Durable Object is never counted twice.

**Residual (forged headers).** Container headers are not checked against the audio itself, which would
mean downloading and parsing the whole file. A file whose headers claim a short duration while its audio
is long (very low bitrate, or silence that compresses to almost nothing) counts only the 128 kbps floor:
a 10 MB file counts 10.4 min. If OpenAI then bills the real length and reports no duration usage, the cap
can be overshot about 21× for 6 kbps Opus (≈ 21 h ≈ $5.7 of `gpt-transcribe` per day at the 60 min
default), and more for silence-compressed audio, bounded only by `MAX_AUDIO_BYTES` and what OpenAI accepts
in one request. With duration usage, each answer corrects the day's total, so only files already in flight
(≤ 4 concurrent runs) overshoot. `gpt-transcribe`'s `usage` shape is not documented: the Worker logs it as
`🧾 OpenAI transcription usage: …` (at most hourly per shape), checked in the provider check (step 1) and
the first `.mp3` smoke test below.

## Discord application settings

- **Privileged intent**: Message Content (Developer Portal → Bot). `GET /admin/discord/app` shows
  `message_content_intent`.
- **Permissions** in the channels the bot serves: View Channel, Send Messages (Send Messages in Threads for
  threads) and **Read Message History** (required for replies).
- **Interactions Endpoint URL**: `https://girls-discord-bot.aleqsd.workers.dev/interactions` (set during the
  cutover with `PUT /admin/discord/interactions-endpoint`).

## Configuration

Vars live in `wrangler.jsonc`; secrets are set with `wrangler secret put`.

| Name | Kind | Default | Notes |
|---|---|---|---|
| `DISCORD_BOT_TOKEN` | secret | – | IDENTIFY/RESUME and REST |
| `OPENAI_API_KEY` | secret | – | fallbacks only |
| `ADMIN_TOKEN` | secret | – | protects `/admin/*`; unset → every admin route is 404 |
| `ALERT_WEBHOOK_URL` | secret, optional | – | a Discord channel webhook (`https://discord.com/api/webhooks/…`) for gateway alerts |
| `DISCORD_APPLICATION_ID`, `DISCORD_PUBLIC_KEY` | vars | – | Developer Portal → General Information |
| `GATEWAY_ENABLED` | var | `true` | global kill switch (checked at every alarm tick) |
| `LOG_LEVEL` | var | `INFO` | Python semantics: names, or a number (`0` logs everything) |
| `DEFAULT_VOICE_LOCALE` | var | empty | 2–3 letter language hint (`fr`); anything else is ignored with an error log |
| `MAX_AUDIO_BYTES` | var | `26214400` | larger files get `S5` + `S9` without a download |
| `WAI_ENABLED` | var | `true` | `false` sends every transcription and summary to OpenAI |
| `WAI_TRANSCRIPTION_MODEL`, `WAI_SUMMARY_MODEL` | vars | Whisper turbo, Gemma 4 26B A4B | |
| `WHISPER_AUDIO_INPUT` | var | `base64` | `stream` passes the CDN body to Whisper (then set `WHISPER_MAX_BYTES` = `MAX_AUDIO_BYTES`) |
| `WHISPER_MAX_BYTES` | var | `1000000` | larger files go straight to OpenAI |
| `WAI_SUMMARY_NEURON_CUTOFF` | var | `8000` | Gemma stops once the day's estimated neurons pass it |
| `TRANSCRIPTION_MODEL`, `SUMMARY_MODEL` | vars | `gpt-transcribe`, `gpt-6-luna` | empty → default |
| `OPENAI_UPLOAD_MODE` | var | `stream` | `buffered` only as a contingency |
| `DAILY_JOBS_CAP`, `AUTHOR_DAILY_JOBS_CAP`, `MENU_DAILY_CAP`, `HEALTH_DAILY_CAP`, `OPENAI_DAILY_AUDIO_MINUTES_CAP` | vars | 500, 40, 100, 100, 60 | `0` disables |
| `GATEWAY_URL`, `DISCORD_API_BASE`, `OPENAI_API_BASE`, `DEV_ALLOW_OVERRIDES` | dev only | Discord / OpenAI | without `DEV_ALLOW_OVERRIDES=true`, overrides are ignored (error log) so credentials never leave for another host |

## Admin endpoints

Every route needs `Authorization: Bearer <ADMIN_TOKEN>`.

| Route | Effect |
|---|---|
| `GET /admin/status` | Gateway phase, mode, last ACK age, attempts, identify tokens, outbox, today's and yesterday's usage; 200 when healthy, else 503 |
| `POST /admin/gateway/start` / `stop` | Enable (clears a fatal close) / disable the gateway (closes with 1000) |
| `POST /admin/gateway/mode` | Body `{"mode":"shadow"}` or `{"mode":"live"}`. A fresh object starts **disabled** and in **shadow** mode (it transcribes but never writes to Discord nor calls OpenAI). |
| `GET /admin/discord/app` | Application id, verify key, flags, `message_content_intent`, endpoint URL |
| `PUT /admin/discord/commands` | Registers `/healthcheck` and `Transcrire` (global bulk overwrite) |
| `PUT /admin/discord/interactions-endpoint` | Points Discord at `https://<this host>/interactions` (Discord validates it with PINGs) |
| `GET /admin/openai/check` | `{"status": <code>}` of `GET /v1/models` with the key |

`GET /healthz` (no auth) answers `{"status": "ok"}` like the Python health server; it only proves the Worker
answers.

## Local development

Requirements: Rust 1.91 with the `wasm32-unknown-unknown` target, Node 24, Python 3.11+ with `websockets` ≥ 13
(for the fake gateway), GNU make (Git Bash on Windows).

```sh
npm ci                                    # pinned wrangler 4.156.0
make test lint                            # unit tests, fmt, clippy (native and wasm32)
cp .dev.vars.example .dev.vars            # fake tokens only; add the dev public key:
cargo run -p girls-core --example sign_interaction -- --pubkey   # → DISCORD_PUBLIC_KEY in .dev.vars
make fake-apis                            # terminal 1: fake Discord REST + OpenAI + CDN on :8723
make fake-gateway                         # terminal 2: fake Discord Gateway on :8722 (5 s heartbeats)
make dev                                  # terminal 3: wrangler dev on :8721 (local DO, queues; no Workers AI)
curl -X POST -H "Authorization: Bearer dev-admin-token" http://127.0.0.1:8721/admin/gateway/start
curl -X POST -H "Authorization: Bearer dev-admin-token" -d '{"mode":"live"}' http://127.0.0.1:8721/admin/gateway/mode
curl "http://127.0.0.1:8722/control?cmd=voice"                   # a voice MESSAGE_CREATE → reply printed by fake_apis
```

- Fake gateway commands (stdin or `GET :8722/control?cmd=…`): `voice`, `file`, `health`, `text`,
  `reply-voice`, `forward`, `interaction`, `reconnect`, `invalid true|false`, `close <code>`, `drop`,
  `zombie on|off`, `flood <n>`, `panic`; `GET :8722/state` shows the counters.
- Fake API commands (stdin or `GET :8723/_control?cmd=…`): `inject 429 [seconds|nojson]`, `inject 403 [code]`,
  `inject 500`, `inject 401`, `inject pass`, `inject openai <status>`, `transcript short|long|empty|<text>`,
  `usage off|auto|<seconds>|tokens` (duration- or token-shaped `usage` in transcription answers);
  `GET :8723/_requests` lists what it received.
- Fake CDN: `GET :8723/cdn/<name>?size=N` serves synthetic bytes (`.mp3` 128 kbps frames, `.wav` PCM, other
  names an OGG header without a stated duration); `python tools/fake_apis.py --media-dir DIR` also serves
  real files as `/cdn/<name>?file=<file in DIR>` (pass their real size to the fake gateway as `size=`).
- Interactions: `cargo run -p girls-core --example sign_interaction -- <body.json> --curl http://127.0.0.1:8721/interactions`
  prints a signed curl command (fixtures in `core/tests/fixtures/interaction_*.json`).
- Cron: `curl "http://127.0.0.1:8721/__scheduled?cron=*/15+*+*+*+*"` (`make dev` passes `--test-scheduled`).
- Panic check (design §3.7): `make dev-panic` builds with the `test-panic` cfg; `…/control?cmd=panic` must show
  the abort, a socket drop and a RESUME.
- Workers AI is remote and spends real neurons, so the dev config has no `ai` binding and `WAI_ENABLED=false`.
  **Never run `wrangler dev --remote`** with the gateway enabled: it would create a second always-on Durable
  Object (and a second session on the token).

## Deploy, shadow canary and cutover

Deploys are local (`make deploy`, i.e. `wrangler deploy`); CI only builds and dry-runs. Order matters:

0. **Measure** the current volume on the VPS:
   `ssh ovh "grep 'Posting transcript' /home/ubuntu/GitHub/girls-discord-bot/logs/bot.log | cut -c1-10 | sort | uniq -c | tail -14"`
   (2026-11-25: 0 to 4 transcripts a day).
1. **Provider check** (optional, a few cents): put a real `OPENAI_API_KEY` in `.dev.vars`, temporarily add
   `"ai": { "binding": "AI" }` to `wrangler.dev.jsonc`, run `make dev` with `WAI_ENABLED=true`, inject voice
   events pointing at your own uploads; try `WHISPER_AUDIO_INPUT=stream`. Send one real `.mp3` to
   `gpt-transcribe` (`file` event with `WAI_ENABLED=false`) and note the `🧾 OpenAI transcription usage: …`
   line: `{"seconds":…,"type":"duration"}` means the audio-minutes cap counts billed durations (residual
   above limited to files in flight); any other shape leaves it with the estimates.
2. **Resources and secrets** (once):

   ```sh
   npx wrangler queues create girls-transcribe
   npx wrangler queues create girls-transcribe-dlq
   # Fill DISCORD_APPLICATION_ID and DISCORD_PUBLIC_KEY in wrangler.jsonc, then (Git Bash):
   put_from_vps() {
     v="$(ssh ovh "sed -n 's/^[[:space:]]*\(export[[:space:]]\+\)\?$1[[:space:]]*=[[:space:]]*//p' /home/ubuntu/GitHub/girls-discord-bot/.env" | tr -d '\r' | sed 's/^["'\'']//; s/["'\'']$//')"
     [ "${#v}" -gt 20 ] || { echo "$1: value missing or too short; not stored" >&2; return 1; }
     printf '%s' "$v" | npx wrangler secret put "$1"; unset v
   }
   put_from_vps DISCORD_BOT_TOKEN
   put_from_vps OPENAI_API_KEY
   npx wrangler secret put ADMIN_TOKEN        # paste a token from the password manager (not via the clipboard history)
   ```

3. **Deploy**: `make deploy`. The object starts disabled and in shadow mode: nothing connects yet.
4. **Checks**: `/healthz`, `GET /admin/discord/app` (verify key = var, `message_content_intent: true`),
   `GET /admin/openai/check` (`{"status":200}`).
5. **Shadow canary** (≥ 24 h, across 00:00 UTC; the VPS keeps answering): `POST /admin/gateway/start`;
   `GET /admin/status` shows `ready` / `shadow`. Watch Workers Logs (`cpuTime`, `👻 Shadow job` lines), redeploy
   once (it must RESUME within 60 s). Go/no-go: no `exceededCpu`/`exceededMemory`, p99 CPU ≤ 5 ms (DO) and
   ≤ 7 ms (consumer), no fatal close, ≤ 3 IDENTIFYs/day, Whisper handles OGG/Opus, Gemma answers.
6. **Cutover**, quickly and in this order:
   1. `PUT /admin/discord/interactions-endpoint`;
   2. stop the VPS bot: `ssh ovh 'sudo systemctl disable --now girls-discord-bot'`;
   3. `POST /admin/gateway/mode` with `{"mode":"live"}` (until then `/healthcheck` answers the "en pause"
      text: in shadow mode the Worker posts nothing);
   4. `PUT /admin/discord/commands` (after the VPS stopped, so its sync cannot delete `Transcrire`);
   5. smoke tests in a private channel: `!health`, `/healthcheck`, voice notes of 10 s / 40 s / 3 min, a DM, a
      thread, an `.mp3` (its `⏱️` line states the MP3's duration; record the `🧾` usage line if step 1 was
      skipped), a spoiler file, Transcrire (on a transcribed message, an old one, a text, a forward).
7. **Alerting** (optional): create a channel webhook, `npx wrangler secret put ALERT_WEBHOOK_URL`.

## Monitoring and alerting

- `make tail` (or Workers Logs): `cpuTime` per handler and the emoji lines `🛑 💥 🪦 🚦 🧱 🔁 ♻️`.
- `make status` (`GET /admin/status`, needs `ADMIN_TOKEN` in the environment).
- Cron `*/15 * * * *` kicks the object (re-arms a lost alarm chain) and, with `ALERT_WEBHOOK_URL`, posts
  `🛑 girls-discord-bot: gateway unhealthy (…) since …` after a fatal close or two unhealthy kicks (at most once
  per 6 h).
- Dashboard: DO duration ≈ 11.06k GB-s/day, Workers AI neurons, queue backlog and the DLQ.

## Rollback

| Level | How |
|---|---|
| Code | `npx wrangler rollback <version-id> --message "…"`; the gateway resumes on the old code |
| Gateway only | `POST /admin/gateway/stop` (or mode `shadow`); Transcrire keeps working, `/healthcheck` answers the "en pause" text |
| Back to the VPS | stop the gateway, clear the Interactions Endpoint URL in the Developer Portal, `ssh ovh 'sudo systemctl enable --now girls-discord-bot'` (its command sync removes `Transcrire`). Do not `git pull` the VPS checkout after this migration merged. |
| Remove the Worker | `npx wrangler delete` destroys the object's data: only after the VPS is back |

## Repository layout

```
core/         girls-core: every decision, pure Rust (no worker/wasm dependency), unit tests and fixtures
src/          the Worker glue: fetch router, interactions, queue consumer, Gateway Durable Object, clients
tools/        fake_gateway.py, fake_apis.py (local development only)
wrangler.jsonc / wrangler.dev.jsonc   production / local configuration
```

## License

MIT

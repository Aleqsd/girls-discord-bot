# Girls Discord Bot

A minimalist Discord bot that listens for voice messages, transcribes them with OpenAI Whisper (`gpt-4o-mini-transcribe`), and replies with a cleanly formatted quote of the transcript.

## Features

- Detects Discord voice messages and other audio attachments automatically.
- Streams audio to OpenAI's Whisper API for fast, accurate transcription.
- Replies with the full transcript as a block quote for easy copy/paste.
- Adds a concise summary when the transcript exceeds 400 characters.
- Provides health checks via Discord (`!health`, `/healthcheck`) and an HTTP endpoint.
- Configurable language hint, model, and file size guardrails via environment variables.

## Prerequisites

- Python 3.11+
- A Discord application/bot token with the **Message Content Intent** enabled and the bot invited to your server with `Send Messages` permissions.
- An OpenAI API key with access to the Whisper transcription models (ChatGPT Plus includes API access when billing is enabled).

## Quick Start

```bash
# 1. Create a virtual environment
python -m venv .venv
source .venv/bin/activate  # On Windows use: .venv/Scripts/activate

# 2. Install dependencies
pip install -e .

# 3. Configure secrets
cp .env.example .env
# Edit .env with your DISCORD_BOT_TOKEN and OPENAI_API_KEY

# 4. Run the bot
python -m girls_discord_bot
```

The bot will log to stdout and `logs/bot.log` (by default). Join a channel, send yourself a voice message, and the bot will reply with the transcript.

## Health Check

- Text command: `!health`
- Slash command: `/healthcheck` (Discord can take up to an hour to register global commands; try again later if it isn’t visible yet.)
- HTTP endpoint: `GET http://<HEALTH_HOST>:<HEALTH_PORT>/healthz` (default `127.0.0.1:8767`).

## Configuration

Environment variables drive all secrets and optional tuning:

| Variable               | Required | Default                  | Description                                    |
| ---------------------- | -------- | ------------------------ | ---------------------------------------------- |
| `DISCORD_BOT_TOKEN`    | ✅       | –                        | Token from the Discord Developer Portal.       |
| `OPENAI_API_KEY`       | ✅       | –                        | OpenAI key with Whisper access.                |
| `TRANSCRIPTION_MODEL`  | ❌       | `gpt-4o-mini-transcribe` | Any compatible OpenAI transcription model.     |
| `SUMMARY_MODEL`        | ❌       | `gpt-4o-mini`            | Model used for summaries when transcripts exceed 400 chars. |
| `DEFAULT_VOICE_LOCALE` | ❌       | –                        | Language hint such as `en` or `fr`.            |
| `MAX_AUDIO_BYTES`      | ❌       | `26214400`               | Reject files larger than this many bytes.      |
| `LOG_LEVEL`            | ❌       | `INFO`                   | Logging verbosity (`DEBUG`, `INFO`, etc.).     |
| `LOG_FILE`             | ❌       | `logs/bot.log`           | File path for persisted logs (empty disables). |
| `HEALTH_HOST`          | ❌       | `127.0.0.1`              | Interface for the HTTP health probe.           |
| `HEALTH_PORT`          | ❌       | `8767`                   | Port for the HTTP health probe.                |

### Secrets management

- **Local development**: keep secrets in `.env` (ignored by git). `python-dotenv` automatically loads it.
- **GitHub Actions / CI**: store secrets in repository or organization _Secrets_ and export them before running the bot.
- **Production / VPS**: set environment variables via your process manager (e.g. `EnvironmentFile` for `systemd`) or shell. Do not commit real secrets to the repository.

## Deployment Notes

- Ensure the bot process restarts automatically (`systemd` service, Docker container, etc.).
- The OpenAI Whisper endpoint enforces a 25 MB upload limit—adjust `MAX_AUDIO_BYTES` to stay inside that boundary.
- Discord voice messages are short OGG/Opus clips; other audio files are also accepted provided they meet the size limit.

## Ubuntu Service Setup

1. Clone the repository to `/root/girls-discord-bot`:
   ```bash
   sudo git clone https://github.com/<your-username>/girls-discord-bot.git /root/girls-discord-bot
   sudo chown -R root:root /root/girls-discord-bot
   ```
2. Create the virtual environment and install the package:
   ```bash
   python3.11 -m venv /root/girls-discord-bot/.venv
   /root/girls-discord-bot/.venv/bin/pip install -e /root/girls-discord-bot
   ```
3. Copy and edit environment variables, then lock down the file:
   ```bash
   cp /root/girls-discord-bot/.env.example /root/girls-discord-bot/.env
   nano /root/girls-discord-bot/.env   # fill in DISCORD_BOT_TOKEN, OPENAI_API_KEY, etc.
   chmod 600 /root/girls-discord-bot/.env
   ```
4. Prepare the log directory:
   ```bash
   mkdir -p /root/girls-discord-bot/logs
   chmod 755 /root/girls-discord-bot/logs
   ```
5. Write the `systemd` unit:

   ```bash
   sudo tee /etc/systemd/system/girls-discord-bot.service >/dev/null <<'EOF'
   [Unit]
   Description=Girls Discord transcription bot
   After=network-online.target
   Wants=network-online.target

   [Service]
   Type=simple
   WorkingDirectory=/root/girls-discord-bot
   EnvironmentFile=/root/girls-discord-bot/.env
   ExecStart=/root/girls-discord-bot/.venv/bin/python -m girls_discord_bot
   Restart=on-failure
   RestartSec=5
   User=root
   Group=root
   StandardOutput=append:/root/girls-discord-bot/logs/service.log
   StandardError=inherit

   [Install]
   WantedBy=multi-user.target
   EOF
   ```

6. Reload `systemd`, enable, and start the bot:
   ```bash
   sudo systemctl daemon-reload
   sudo systemctl enable girls-discord-bot
   sudo systemctl start girls-discord-bot
   ```
7. Monitor the service:
   ```bash
   sudo systemctl status girls-discord-bot
   journalctl -u girls-discord-bot -f
   ```

## Ubuntu Service Update

1. Open a root shell on the server:
   ```bash
   sudo -i
   ```
2. Stop the running bot before pulling new code:
   ```bash
   systemctl stop girls-discord-bot
   ```
3. Fetch the latest commit and reinstall in the virtual environment:
   ```bash
   cd /root/girls-discord-bot
   git pull
   /root/girls-discord-bot/.venv/bin/pip install -e /root/girls-discord-bot
   ```
4. Start the service again and confirm it is healthy:
   ```bash
   systemctl start girls-discord-bot
   systemctl status girls-discord-bot --no-pager
   journalctl -u girls-discord-bot -f  # optional live logs
   ```

If you already cloned the repo under `/root/girls-discord-bot`, you can run `make update-service` from that directory to execute the same refresh steps in one go.
If you expose the HTTP health probe beyond localhost, adjust `HEALTH_HOST`/`HEALTH_PORT`, open the firewall as needed, and point your external monitor at `/healthz`. This listener is independent of any other bots you run, so use a distinct port when required.

The bot’s health checks run entirely through Discord (`!health`, `/healthcheck`), so no HTTP port or firewall configuration is required.

## Transcript Formatting

Responses look like the following:

```
> hello team, quick update on today...
> don't forget to file your expense reports
```

The transcript stays quoted for legibility, making it easy to copy without adding extra Discord chatter.

## Development

- Run `ruff check .` to lint (optional).
- Adjust `girls_discord_bot/bot.py` if you want to expand the behaviour (e.g. commands, moderation, etc.).

## License

MIT

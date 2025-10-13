from __future__ import annotations

import os
from dataclasses import dataclass, field

from dotenv import load_dotenv


DEFAULT_TRANSCRIPTION_MODEL = "gpt-4o-mini-transcribe"
DEFAULT_SUMMARY_MODEL = "gpt-4o-mini"
DEFAULT_MAX_AUDIO_BYTES = 25 * 1024 * 1024  # OpenAI Whisper API limit (25 MB)
DEFAULT_LOG_LEVEL = "INFO"
DEFAULT_LOG_FILE = "logs/bot.log"
DEFAULT_HEALTH_HOST = "127.0.0.1"
DEFAULT_HEALTH_PORT = 8767


load_dotenv()


class ConfigurationError(RuntimeError):
    """Raised when required environment configuration is missing."""


@dataclass(frozen=True, slots=True)
class Settings:
    """Application configuration loaded from the environment."""

    discord_bot_token: str
    openai_api_key: str
    transcription_model: str = field(default=DEFAULT_TRANSCRIPTION_MODEL)
    summary_model: str = field(default=DEFAULT_SUMMARY_MODEL)
    default_voice_locale: str | None = field(default=None)
    max_audio_bytes: int = field(default=DEFAULT_MAX_AUDIO_BYTES)
    log_level: str = field(default=DEFAULT_LOG_LEVEL)
    log_file: str | None = field(default=DEFAULT_LOG_FILE)
    health_host: str = field(default=DEFAULT_HEALTH_HOST)
    health_port: int = field(default=DEFAULT_HEALTH_PORT)

    @classmethod
    def from_env(cls) -> "Settings":
        """Build settings from environment variables and provide helpful errors."""

        discord_bot_token = os.getenv("DISCORD_BOT_TOKEN")
        if not discord_bot_token:
            raise ConfigurationError("Missing DISCORD_BOT_TOKEN environment variable.")

        openai_api_key = os.getenv("OPENAI_API_KEY")
        if not openai_api_key:
            raise ConfigurationError("Missing OPENAI_API_KEY environment variable.")

        transcription_model = os.getenv("TRANSCRIPTION_MODEL") or DEFAULT_TRANSCRIPTION_MODEL
        summary_model = os.getenv("SUMMARY_MODEL") or DEFAULT_SUMMARY_MODEL
        default_voice_locale = os.getenv("DEFAULT_VOICE_LOCALE")

        try:
            max_audio_bytes = int(os.getenv("MAX_AUDIO_BYTES") or DEFAULT_MAX_AUDIO_BYTES)
        except ValueError as exc:
            raise ConfigurationError("MAX_AUDIO_BYTES must be an integer value.") from exc

        log_level = (os.getenv("LOG_LEVEL") or DEFAULT_LOG_LEVEL).upper()
        log_file_env = os.getenv("LOG_FILE")
        log_file = None if log_file_env == "" else (log_file_env or DEFAULT_LOG_FILE)
        health_host = os.getenv("HEALTH_HOST") or DEFAULT_HEALTH_HOST
        try:
            health_port = int(os.getenv("HEALTH_PORT") or DEFAULT_HEALTH_PORT)
        except ValueError as exc:
            raise ConfigurationError("HEALTH_PORT must be an integer value.") from exc

        return cls(
            discord_bot_token=discord_bot_token,
            openai_api_key=openai_api_key,
            transcription_model=transcription_model,
            summary_model=summary_model,
            default_voice_locale=default_voice_locale,
            max_audio_bytes=max_audio_bytes,
            log_level=log_level,
            log_file=log_file,
            health_host=health_host,
            health_port=health_port,
        )


settings = Settings.from_env()

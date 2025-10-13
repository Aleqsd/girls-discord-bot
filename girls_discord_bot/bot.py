from __future__ import annotations

import logging
from pathlib import Path
from typing import TYPE_CHECKING

import discord
from discord import app_commands

from girls_discord_bot.config import settings
from girls_discord_bot.services.transcription import (
    OpenAITranscriber,
    Transcript,
    TranscriptionError,
)
from girls_discord_bot.services.health import HealthServer
from girls_discord_bot.services.summary import OpenAISummarizer, SummaryError

if TYPE_CHECKING:
    from girls_discord_bot.services.summary import Summary

log = logging.getLogger(__name__)


def _format_block_quote(text: str) -> str:
    """Convert raw text into a Discord block quote."""

    lines = text.splitlines() or [text]
    return "\n".join(f"> {line}".rstrip() if line else ">" for line in lines)


class VoiceTranscriptBot(discord.Client):
    """Discord bot that listens for voice messages and posts transcriptions."""

    def __init__(self) -> None:
        intents = discord.Intents.default()
        intents.message_content = True  # Required to receive attachment metadata
        intents.messages = True

        super().__init__(intents=intents)
        self.transcriber = OpenAITranscriber()
        self.summarizer = OpenAISummarizer()
        self.tree = app_commands.CommandTree(self)
        self.health_server = HealthServer(
            host=settings.health_host,
            port=settings.health_port,
        )

        @self.tree.command(name="healthcheck", description="Vérifie si le bot respire encore.")
        async def _healthcheck_command(interaction: discord.Interaction) -> None:
            await interaction.response.send_message(
                "Tout roule. Je suis en ligne, cynique, et prête à juger tes vocaux. 🫡",
                ephemeral=True,
            )

    async def setup_hook(self) -> None:
        await self.tree.sync()
        await self.health_server.start()
        log.info("Bot setup complete, commands synced, ready to connect.")

    async def on_ready(self) -> None:
        log.info("Logged in as %s (ID: %s)", self.user, getattr(self.user, "id", "unknown"))

    async def on_message(self, message: discord.Message) -> None:
        log.debug(
            "Received message %s from %s with %d attachments",
            message.id,
            message.author,
            len(message.attachments),
        )

        if message.author == self.user:
            return

        if message.content and message.content.strip().lower() in {"!health", "!ping"}:
            await message.channel.send(
                "Toujours debout, toujours sarcastique. ✅ Essaie encore de me fatiguer.",
                reference=message,
                mention_author=False,
                allowed_mentions=discord.AllowedMentions.none(),
            )
            return

        voice_attachments = [
            attachment
            for attachment in message.attachments
            if self._attachment_is_voice_message(attachment)
        ]

        if not voice_attachments:
            log.debug("Message %s has no voice attachments; ignoring", message.id)
            return

        for attachment in voice_attachments:
            await self._handle_voice_attachment(message, attachment)

    @staticmethod
    def _attachment_is_voice_message(attachment: discord.Attachment) -> bool:
        if getattr(attachment, "is_voice_message", None):
            try:
                if callable(attachment.is_voice_message):
                    if attachment.is_voice_message():
                        return True
                elif attachment.is_voice_message:
                    return True
            except TypeError:
                if callable(attachment.is_voice_message):
                    return attachment.is_voice_message()

        if attachment.content_type:
            if attachment.content_type.startswith("audio/"):
                return True
            if attachment.content_type in {"application/ogg", "application/octet-stream"}:
                return True

        return attachment.filename.lower().endswith((".ogg", ".mp3", ".wav", ".m4a", ".webm"))

    async def _handle_voice_attachment(
        self,
        message: discord.Message,
        attachment: discord.Attachment,
    ) -> None:
        async with message.channel.typing():
            try:
                file_bytes = await attachment.read()
                transcript = await self.transcriber.transcribe_bytes(
                    filename=attachment.filename,
                    file_bytes=file_bytes,
                    locale=settings.default_voice_locale,
                )
            except TranscriptionError as exc:
                log.warning("Transcription error for %s: %s", attachment.filename, exc)
                await message.channel.send(
                    f"⚠️ I couldn't transcribe `{attachment.filename}`: {exc}",
                    reference=message,
                    mention_author=False,
                )
                return
            except Exception:  # pragma: no cover - safety net for unexpected errors
                log.exception("Unexpected error while processing %s", attachment.filename)
                await message.channel.send(
                    "⚠️ Something went wrong while processing that voice message.",
                    reference=message,
                    mention_author=False,
                )
                return

        summary_requested = False
        summary: Summary | None = None
        if len(transcript.text) > 400:
            summary_requested = True
            try:
                summary = await self.summarizer.summarize(transcript.text)
            except SummaryError as exc:
                log.warning("Summary error for message %s: %s", message.id, exc)
            except Exception:  # pragma: no cover - safety net for unexpected errors
                log.exception("Unexpected error while generating summary for message %s", message.id)

        formatted_message = self._build_transcript_message(
            transcript=transcript,
            summary=summary,
            summary_requested=summary_requested,
        )
        log.info(
            "Posting transcript for message %s attachment %s",
            message.id,
            attachment.filename,
        )
        await message.channel.send(
            formatted_message,
            reference=message,
            mention_author=False,
            allowed_mentions=discord.AllowedMentions.none(),
        )

    def _build_transcript_message(
        self,
        *,
        transcript: Transcript,
        summary: Summary | None,
        summary_requested: bool,
    ) -> str:
        quote = _format_block_quote(transcript.text)
        parts = [quote]

        if summary:
            parts.append(f"Résumé : {summary.text}")
        elif summary_requested:
            parts.append("Résumé indisponible pour le moment.")

        return "\n\n".join(parts)

    async def close(self) -> None:
        await self.health_server.stop()
        await super().close()


def run_bot() -> None:
    """Entry point used by the CLI runner."""

    handlers: list[logging.Handler] = []
    if settings.log_file:
        log_path = Path(settings.log_file)
        log_path.parent.mkdir(parents=True, exist_ok=True)
        handlers.append(logging.FileHandler(log_path, encoding="utf-8"))

    handlers.append(logging.StreamHandler())

    if settings.log_level.isdigit():
        log_level_value = int(settings.log_level)
    else:
        log_level_value = getattr(logging, settings.log_level, logging.INFO)

    logging.basicConfig(
        level=log_level_value,
        format="%(asctime)s | %(levelname)-8s | %(name)s | %(message)s",
        handlers=handlers,
    )

    bot = VoiceTranscriptBot()
    bot.run(settings.discord_bot_token)

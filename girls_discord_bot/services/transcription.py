from __future__ import annotations

import logging
from dataclasses import dataclass

from openai import AsyncOpenAI

from girls_discord_bot.config import settings


log = logging.getLogger(__name__)


class TranscriptionError(RuntimeError):
    """Raised when the transcription service cannot complete the request."""


@dataclass(slots=True)
class Transcript:
    """Represents the final transcript from the audio model."""

    text: str
    model: str


class OpenAITranscriber:
    """Adapter around the OpenAI transcription endpoint."""

    def __init__(self) -> None:
        self._client = AsyncOpenAI(api_key=settings.openai_api_key)
        self._model = settings.transcription_model

    async def transcribe_bytes(
        self,
        *,
        filename: str,
        file_bytes: bytes,
        locale: str | None = None,
    ) -> Transcript:
        """Send an audio payload to the OpenAI transcription API."""

        if len(file_bytes) > settings.max_audio_bytes:
            raise TranscriptionError(
                f"Attachment {filename} is larger than the configured limit of "
                f"{settings.max_audio_bytes / (1024 * 1024):.1f} MB."
            )

        request_kwargs = {
            "model": self._model,
            "file": (filename, file_bytes),
        }

        if locale:
            request_kwargs["language"] = locale

        try:
            response = await self._client.audio.transcriptions.create(**request_kwargs)
        except Exception as exc:  # pragma: no cover - external service failure
            log.exception("Transcription failed for %s", filename)
            raise TranscriptionError("Transcription request failed.") from exc

        text = getattr(response, "text", None)
        if not text:
            raise TranscriptionError("Transcription response did not contain any text.")

        return Transcript(text=text.strip(), model=self._model)

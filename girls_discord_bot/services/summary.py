from __future__ import annotations

import logging
from dataclasses import dataclass

from openai import AsyncOpenAI

from girls_discord_bot.config import settings


log = logging.getLogger(__name__)


class SummaryError(RuntimeError):
    """Raised when the summarization request fails."""


@dataclass(slots=True)
class Summary:
    """Represents a concise summary of the transcript."""

    text: str
    model: str


class OpenAISummarizer:
    """Generate a short, neutral summary using the OpenAI responses API."""

    SYSTEM_PROMPT = (
        "Tu es une assistante utile appelée GirlsBot. Résume en UNE phrase claire et factuelle "
        "le message vocal fourni. Utilise la langue du texte lorsque c'est possible. Pas de "
        "sarcasme, pas d'emoji, pas de jugement. Limite la réponse à 140 caractères."
    )

    def __init__(self) -> None:
        self._client = AsyncOpenAI(api_key=settings.openai_api_key)
        self._model = settings.summary_model

    async def summarize(self, transcript_text: str) -> Summary:
        """Return a concise summary for the transcript."""

        if not transcript_text.strip():
            raise SummaryError("Transcript is empty; cannot summarize.")

        try:
            response = await self._client.responses.create(
                model=self._model,
                input=[
                    {"role": "system", "content": self.SYSTEM_PROMPT},
                    {"role": "user", "content": transcript_text.strip()},
                ],
                max_output_tokens=80,
            )
        except Exception as exc:  # pragma: no cover - external service failure
            log.exception("Summary generation failed.")
            raise SummaryError("Summary request failed.") from exc

        summary_text = getattr(response, "output_text", None)
        if not summary_text:
            raise SummaryError("Summary response did not contain any text.")

        clean_line = " ".join(summary_text.strip().split())
        return Summary(text=clean_line, model=self._model)

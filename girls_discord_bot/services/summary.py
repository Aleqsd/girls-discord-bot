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
    """Represents a one-line summary of the transcript."""

    text: str
    model: str


class OpenAISummarizer:
    """Generate a snarky one-line summary using OpenAI responses API."""

    SYSTEM_PROMPT = (
        "Tu es une assistante cynique et sarcastique appelée GirlsBot. Reçois la transcription "
        "d'un message vocal et résume-la en UNE seule phrase en français, pleine d'ironie. "
        "Ajoute au moins un emoji pertinent. N'utilise pas de guillemets ni de reformulations "
        "verbatim. Reste sous les 120 caractères."
    )

    def __init__(self) -> None:
        self._client = AsyncOpenAI(api_key=settings.openai_api_key)
        self._model = settings.summary_model

    async def summarize(self, transcript_text: str) -> Summary:
        """Return a one-line summary for the transcript."""

        if not transcript_text.strip():
            raise SummaryError("Transcript is empty; cannot summarize.")

        try:
            response = await self._client.responses.create(
                model=self._model,
                input=[
                    {"role": "system", "content": self.SYSTEM_PROMPT},
                    {"role": "user", "content": transcript_text.strip()},
                ],
                max_output_tokens=60,
            )
        except Exception as exc:  # pragma: no cover - external service failure
            log.exception("Summary generation failed.")
            raise SummaryError("Summary request failed.") from exc

        summary_text = getattr(response, "output_text", None)
        if not summary_text:
            raise SummaryError("Summary response did not contain any text.")

        line = summary_text.strip().replace("\n", " ")
        return Summary(text=line, model=self._model)

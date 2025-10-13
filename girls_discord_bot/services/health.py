from __future__ import annotations

import asyncio
import logging

from aiohttp import web


log = logging.getLogger(__name__)


class HealthServer:
    """Lightweight HTTP server exposing a readiness endpoint."""

    def __init__(self, *, host: str, port: int) -> None:
        self._host = host
        self._port = port
        self._app = web.Application()
        self._app.add_routes([web.get("/healthz", self._handle_health)])
        self._runner: web.AppRunner | None = None
        self._site: web.TCPSite | None = None
        self._lock = asyncio.Lock()

    async def start(self) -> None:
        async with self._lock:
            if self._runner:
                return

            self._runner = web.AppRunner(self._app)
            await self._runner.setup()
            self._site = web.TCPSite(self._runner, self._host, self._port)
            await self._site.start()
            log.info("Health server listening on http://%s:%d/healthz", self._host, self._port)

    async def stop(self) -> None:
        async with self._lock:
            if not self._runner:
                return

            await self._runner.cleanup()
            self._runner = None
            self._site = None
            log.info("Health server stopped.")

    async def _handle_health(self, request: web.Request) -> web.Response:
        return web.json_response({"status": "ok"})

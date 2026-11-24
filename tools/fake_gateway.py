"""Local stand-in for the Discord Gateway v10 (development only; never contacts Discord).

It speaks enough of the protocol to exercise the Gateway Durable Object under `wrangler dev`:
HELLO, heartbeat ACKs, IDENTIFY -> READY, RESUME -> replay + RESUMED, op 7 / op 9, close codes,
and injectable MESSAGE_CREATE fixtures. Any token is accepted and never printed.

Usage:
    python tools/fake_gateway.py [--port 8722] [--heartbeat-ms 41250]

Commands (stdin, or HTTP on the same port: GET /control?cmd=<url-encoded command>):
    voice [channel_id] [message_id] [cdn_url] [content_type] [filename] [duration]
    file  [channel_id] [message_id] [cdn_url] [content_type] [filename]   (plain upload, no voice metadata)
    health | ping | text | reply-voice | forward | interaction
    reconnect | invalid true|false | close <code> | drop | zombie on|off
    flood <n> | panic | status
GET /state returns counters (connections, identifies, resumes, heartbeats, ...) as JSON.

Requires the `websockets` package (>= 13).
"""

from __future__ import annotations

import argparse
import asyncio
import json
import sys
import time
import urllib.parse
from dataclasses import dataclass, field
from http import HTTPStatus

from websockets.asyncio.server import ServerConnection, serve
from websockets.datastructures import Headers
from websockets.exceptions import ConnectionClosed
from websockets.http11 import Request, Response

START = time.time()
BOT_USER_ID = "1000000000000000001"
AUTHOR_ID = "2000000000000000002"
GUILD_ID = "3000000000000000003"
CHANNEL_ID = "4000000000000000004"
INTENTS = 37376


def log(*parts: object) -> None:
    print(f"[{time.time() - START:8.2f}s]", *parts, flush=True)


@dataclass
class Session:
    session_id: str
    seq: int = 0
    events: list[tuple[int, str]] = field(default_factory=list)


@dataclass
class State:
    port: int
    heartbeat_ms: int
    connection: ServerConnection | None = None
    session: Session | None = None
    sessions: dict[str, Session] = field(default_factory=dict)
    zombie: bool = False
    next_message_id: int = 5000000000000000000
    counters: dict[str, int] = field(
        default_factory=lambda: {
            "connections": 0,
            "identifies": 0,
            "resumes": 0,
            "resume_failures": 0,
            "heartbeats": 0,
            "acks": 0,
            "dispatches": 0,
        }
    )
    last_close: dict[str, object] = field(default_factory=dict)
    last_identify: dict[str, object] = field(default_factory=dict)


STATE: State


def new_message_id() -> str:
    STATE.next_message_id += 1
    return str(STATE.next_message_id)


def cdn_url(filename: str, size: int) -> str:
    return f"http://127.0.0.1:8723/cdn/{urllib.parse.quote(filename)}?size={size}"


def message(content: str = "", attachments: list | None = None, **extra: object) -> dict:
    d = {
        "id": new_message_id(),
        "channel_id": CHANNEL_ID,
        "guild_id": GUILD_ID,
        "author": {"id": AUTHOR_ID, "username": "tester", "discriminator": "0", "bot": False},
        "content": content,
        "timestamp": "2026-11-24T12:00:00.000000+00:00",
        "tts": False,
        "mention_everyone": False,
        "mentions": [],
        "mention_roles": [],
        "attachments": attachments or [],
        "embeds": [],
        "pinned": False,
        "type": 0,
        "flags": 0,
    }
    d.update(extra)
    return d


def voice_attachment(url: str, content_type: str, filename: str, duration: float, size: int) -> dict:
    return {
        "id": new_message_id(),
        "filename": filename,
        "size": size,
        "url": url,
        "proxy_url": url,
        "content_type": content_type,
        "duration_secs": duration,
        "waveform": "AAAAAAAAAAAA",
        "flags": 8192,
    }


async def send_dispatch(t: str, d: object, replay: bool = True) -> int:
    """Sends (or queues for RESUME when disconnected) one dispatch; returns its seq. With
    `replay=False` the event is not kept for RESUME (the one-shot `panic` command)."""
    session = STATE.session
    if session is None:
        log("no session yet; dispatch dropped:", t)
        return -1
    session.seq += 1
    payload = json.dumps({"op": 0, "t": t, "s": session.seq, "d": d}, separators=(",", ":"))
    if replay:
        session.events.append((session.seq, payload))
        del session.events[:-500]
    STATE.counters["dispatches"] += 1
    ws = STATE.connection
    if ws is None:
        log(f"queued {t} s={session.seq} for the next RESUME (no connection)")
        return session.seq
    try:
        await ws.send(payload)
        log(f"sent {t} s={session.seq} ({len(payload)} bytes)")
    except ConnectionClosed:
        log(f"connection closed; {t} s={session.seq} kept for RESUME")
    return session.seq


async def run_command(line: str) -> dict:
    words = line.split()
    if not words:
        return {"ok": False, "error": "empty command"}
    cmd, args = words[0].lower(), words[1:]
    ws = STATE.connection

    def arg(i: int, default: str) -> str:
        return args[i] if len(args) > i else default

    if cmd in ("voice", "file"):
        channel = arg(0, CHANNEL_ID)
        message_id = arg(1, new_message_id())
        voice = cmd == "voice"
        filename = arg(4, "voice-message.ogg" if voice else "note.mp3")
        url = arg(2, cdn_url(filename, 48213))
        size = int((urllib.parse.parse_qs(urllib.parse.urlsplit(url).query).get("size") or ["48213"])[0])
        content_type = arg(3, "audio/ogg" if voice else "audio/mpeg")
        if voice:
            attachment = voice_attachment(url, content_type, filename, float(arg(5, "11.9")), size)
        else:
            # A plain upload: no duration, no waveform, no voice-message flag.
            attachment = {
                "id": new_message_id(),
                "filename": filename,
                "size": size,
                "url": url,
                "proxy_url": url,
                "content_type": content_type,
            }
        d = message(attachments=[attachment])
        d["id"] = message_id
        d["channel_id"] = channel
        d["flags"] = 8192 if voice else 0
        seq = await send_dispatch("MESSAGE_CREATE", d)
        return {"ok": True, "message_id": message_id, "seq": seq}
    if cmd in ("health", "ping"):
        d = message(content=f"  !{cmd.upper() if cmd == 'ping' else cmd} ")
        seq = await send_dispatch("MESSAGE_CREATE", d)
        return {"ok": True, "message_id": d["id"], "seq": seq}
    if cmd == "text":
        d = message(content="salut, pas de vocal ici")
        seq = await send_dispatch("MESSAGE_CREATE", d)
        return {"ok": True, "message_id": d["id"], "seq": seq}
    if cmd == "reply-voice":
        original = message(
            attachments=[
                voice_attachment(cdn_url("voice-message.ogg", 48213), "audio/ogg", "voice-message.ogg", 11.9, 48213)
            ]
        )
        d = message(content="belle note vocale", referenced_message=original, message_reference={"message_id": original["id"]})
        seq = await send_dispatch("MESSAGE_CREATE", d)
        return {"ok": True, "message_id": d["id"], "seq": seq}
    if cmd == "forward":
        snapshot = {
            "message": {
                "content": "",
                "attachments": [
                    voice_attachment(cdn_url("voice-message.ogg", 48213), "audio/ogg", "voice-message.ogg", 11.9, 48213)
                ],
            }
        }
        d = message(message_snapshots=[snapshot], message_reference={"type": 1, "message_id": new_message_id()})
        seq = await send_dispatch("MESSAGE_CREATE", d)
        return {"ok": True, "message_id": d["id"], "seq": seq}
    if cmd == "interaction":
        seq = await send_dispatch("INTERACTION_CREATE", {"id": new_message_id(), "type": 2, "data": {"name": "healthcheck"}})
        return {"ok": True, "seq": seq}
    if cmd == "flood":
        n = int(arg(0, "50"))
        for _ in range(n):
            await send_dispatch("TYPING_START", {"channel_id": CHANNEL_ID, "user_id": AUTHOR_ID, "timestamp": int(time.time())})
        return {"ok": True, "sent": n}
    if cmd == "panic":
        # One-shot: a replayed panic event would crash the resumed object again (poison event).
        seq = await send_dispatch("GIRLS_TEST_PANIC", {}, replay=False)
        return {"ok": True, "seq": seq}
    if cmd == "reconnect":
        if ws is None:
            return {"ok": False, "error": "no connection"}
        await ws.send(json.dumps({"op": 7, "d": None}))
        log("sent op 7 (reconnect)")
        return {"ok": True}
    if cmd == "invalid":
        if ws is None:
            return {"ok": False, "error": "no connection"}
        resumable = arg(0, "false").lower() == "true"
        await ws.send(json.dumps({"op": 9, "d": resumable}))
        log(f"sent op 9 d={str(resumable).lower()}")
        return {"ok": True}
    if cmd == "close":
        if ws is None:
            return {"ok": False, "error": "no connection"}
        code = int(arg(0, "4000"))
        await ws.close(code=code, reason="fake gateway close")
        log(f"closed the socket with {code}")
        return {"ok": True}
    if cmd == "drop":
        if ws is None:
            return {"ok": False, "error": "no connection"}
        ws.transport.abort()
        log("dropped the TCP connection (no close frame)")
        return {"ok": True}
    if cmd == "zombie":
        STATE.zombie = arg(0, "on").lower() == "on"
        log(f"zombie mode {'on' if STATE.zombie else 'off'} (heartbeat ACKs {'withheld' if STATE.zombie else 'sent'})")
        return {"ok": True, "zombie": STATE.zombie}
    if cmd == "status":
        return {"ok": True, **state_snapshot()}
    return {"ok": False, "error": f"unknown command {cmd!r}"}


def state_snapshot() -> dict:
    session = STATE.session
    return {
        "connected": STATE.connection is not None,
        "session_id": session.session_id if session else None,
        "seq": session.seq if session else None,
        "zombie": STATE.zombie,
        "heartbeat_ms": STATE.heartbeat_ms,
        "counters": dict(STATE.counters),
        "last_close": STATE.last_close,
        "last_identify": STATE.last_identify,
    }


async def handle_identify(ws: ServerConnection, d: dict) -> None:
    props = d.get("properties") or {}
    STATE.counters["identifies"] += 1
    STATE.last_identify = {
        "intents": d.get("intents"),
        "token_present": bool(d.get("token")),
        "properties": props,
        "has_presence": "presence" in d,
        "has_compress": "compress" in d,
    }
    log(
        f"IDENTIFY intents={d.get('intents')} token={'<present>' if d.get('token') else '<missing>'} "
        f"properties={props}"
    )
    if d.get("intents") != INTENTS:
        log(f"WARNING: expected intents {INTENTS}")
    session = Session(session_id=f"fake-session-{STATE.counters['identifies']}")
    STATE.sessions[session.session_id] = session
    STATE.session = session
    await send_dispatch(
        "READY",
        {
            "v": 10,
            "user": {"id": BOT_USER_ID, "username": "girls-dev", "discriminator": "0", "bot": True},
            "guilds": [{"id": GUILD_ID, "unavailable": True}],
            "session_id": session.session_id,
            "resume_gateway_url": f"ws://127.0.0.1:{STATE.port}",
            "application": {"id": "000000000000000000", "flags": 1 << 19},
        },
    )


async def handle_resume(ws: ServerConnection, d: dict) -> None:
    session = STATE.sessions.get(str(d.get("session_id")))
    seq = d.get("seq")
    log(f"RESUME session={d.get('session_id')} seq={seq} token={'<present>' if d.get('token') else '<missing>'}")
    if session is None or not isinstance(seq, int):
        STATE.counters["resume_failures"] += 1
        await ws.send(json.dumps({"op": 9, "d": False}))
        log("unknown session: sent op 9 d=false")
        return
    STATE.counters["resumes"] += 1
    STATE.session = session
    missed = [payload for s, payload in session.events if s > seq]
    for payload in missed:
        await ws.send(payload)
    log(f"replayed {len(missed)} missed events")
    await send_dispatch("RESUMED", {})


async def handler(ws: ServerConnection) -> None:
    STATE.counters["connections"] += 1
    previous = STATE.connection
    STATE.connection = ws
    if previous is not None:
        log("a new connection replaces the previous one")
    log(f"client connected {ws.request.path} (connection #{STATE.counters['connections']})")
    await ws.send(json.dumps({"op": 10, "d": {"heartbeat_interval": STATE.heartbeat_ms}, "s": None, "t": None}))
    try:
        async for raw in ws:
            try:
                msg = json.loads(raw)
            except (TypeError, ValueError):
                log("unreadable frame from the client")
                continue
            op = msg.get("op")
            if op == 1:
                STATE.counters["heartbeats"] += 1
                log(f"heartbeat d={msg.get('d')}")
                if not STATE.zombie:
                    await ws.send(json.dumps({"op": 11}))
                    STATE.counters["acks"] += 1
            elif op == 2:
                await handle_identify(ws, msg.get("d") or {})
            elif op == 6:
                await handle_resume(ws, msg.get("d") or {})
            else:
                log(f"op {op} from the client")
    except ConnectionClosed as e:
        rcvd = e.rcvd
        STATE.last_close = {"code": rcvd.code if rcvd else None, "reason": rcvd.reason if rcvd else None}
        log(f"client closed: code={STATE.last_close['code']} reason={STATE.last_close['reason']!r}")
    finally:
        if STATE.connection is ws:
            STATE.connection = None
        log(f"connection #{STATE.counters['connections']} ended (close code {ws.close_code})")


def json_response(status: int, body: dict) -> Response:
    payload = json.dumps(body, indent=1).encode()
    headers = Headers([("Content-Type", "application/json"), ("Content-Length", str(len(payload)))])
    return Response(status, HTTPStatus(status).phrase, headers, payload)


async def process_request(connection: ServerConnection, request: Request) -> Response | None:
    parsed = urllib.parse.urlsplit(request.path)
    if parsed.path == "/state":
        return json_response(200, state_snapshot())
    if parsed.path == "/control":
        query = urllib.parse.parse_qs(parsed.query)
        cmd = (query.get("cmd") or [""])[0]
        log(f"control: {cmd}")
        result = await run_command(cmd)
        return json_response(200 if result.get("ok") else 400, result)
    return None


async def stdin_commands() -> None:
    loop = asyncio.get_running_loop()
    while True:
        line = await loop.run_in_executor(None, sys.stdin.readline)
        if not line:
            return
        line = line.strip()
        if line:
            print(json.dumps(await run_command(line)), flush=True)


async def main() -> None:
    # Payloads carry emoji and accents; never depend on the console code page (Windows: cp1252).
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8", errors="replace")
    global STATE
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--port", type=int, default=8722)
    parser.add_argument("--heartbeat-ms", type=int, default=41250)
    args = parser.parse_args()
    STATE = State(port=args.port, heartbeat_ms=args.heartbeat_ms)
    async with serve(handler, "127.0.0.1", args.port, process_request=process_request, max_size=2**20):
        log(f"fake gateway listening on ws://127.0.0.1:{args.port} (heartbeat {args.heartbeat_ms} ms)")
        if sys.stdin is not None and sys.stdin.isatty():
            asyncio.create_task(stdin_commands())
        await asyncio.Future()


if __name__ == "__main__":
    try:
        asyncio.run(main())
    except KeyboardInterrupt:
        pass

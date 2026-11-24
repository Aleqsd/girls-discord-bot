"""Local stand-in for Discord REST, OpenAI and the attachment CDN (development only).

Prints every request it receives (Discord payloads in full; never audio bytes or Authorization
values), checks the shape of the Discord reply payloads and the multipart framing of transcription
uploads, and can inject failures into the next Discord call. Standard library only.

Usage:
    python tools/fake_apis.py [--port 8723] [--transcript TEXT] [--summary TEXT] [--media-dir DIR]

Routes:
    GET  /cdn/<filename>?size=N        synthetic audio bytes, honours Range: .mp3 = MPEG-1 layer III frames at
                                       128 kbps, .wav = PCM 8 kHz 16-bit mono, .bin/.exe = not audio, anything
                                       else = an OggS header without valid pages (no stated duration)
    GET  /cdn/<filename>?file=NAME     the bytes of DIR/NAME (real encoder output from --media-dir), honours
                                       Range; give the fake gateway its real size as size=N
    POST /api/v10/channels/<id>/messages, /channels/<id>/typing
    PATCH/POST /api/v10/webhooks/<app>/<token>[/messages/@original]
    GET/PATCH /api/v10/applications/@me, PUT /api/v10/applications/<id>/commands
    POST /v1/audio/transcriptions, POST /v1/responses, GET /v1/models
    POST /api/webhooks/<id>/<token>    the optional alert webhook (F8)
    GET  /_requests                    every request seen so far (JSON)
    GET  /_control?cmd=<command>       same commands as stdin

Commands:
    inject 429 [retry_after|nojson]   inject 403 [code]   inject 404 [code]   inject 500   inject 401
    inject pass (lets the next Discord call through; queue it before an injection for a later call)
    inject openai <status>     transcript short|long|empty|<text>      reset
    usage off|auto|<seconds>   transcription answers carry {"usage":{"type":"duration","seconds":…}}
                               (auto: uploaded bytes / 4000, i.e. 32 kbps); off by default
    usage tokens               token-shaped usage ({"type":"tokens",…}: no billed duration)
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
import threading
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

START = time.time()
LOCK = threading.Lock()
REQUESTS: list[dict] = []
INJECT_DISCORD: list[tuple[int, dict, bool]] = []
INJECT_OPENAI: list[int] = []
NEXT_ID = [7000000000000000000]
SHORT_TRANSCRIPT = " Salut, c'est un test du bot de transcription."
LONG_TRANSCRIPT = (
    " Salut tout le monde, je vous envoie ce message vocal pour vous dire que la réunion de demain "
    "est déplacée à quinze heures. Pensez à apporter vos ordinateurs portables et les documents que "
    "nous avons préparés la semaine dernière. Si vous ne pouvez pas venir, prévenez-moi avant ce soir "
    "pour que je puisse réorganiser le planning. Merci beaucoup et à demain, j'espère que tout le monde "
    "va bien et que le week-end s'est bien passé pour vous tous."
)
CONFIG = {"transcript": SHORT_TRANSCRIPT, "summary": "La réunion de demain est déplacée à 15 h.", "usage": None}
MEDIA_DIR: list[str] = []
# MPEG-1 layer III, 128 kbps, 44.1 kHz, stereo, no CRC: 417-byte frames (418 with padding).
MP3_FRAME_HEADER = bytes([0xFF, 0xFB, 0x90, 0x00])


def log(*parts: object) -> None:
    print(f"[{time.time() - START:8.2f}s]", *parts, flush=True)


def next_id() -> str:
    with LOCK:
        NEXT_ID[0] += 1
        return str(NEXT_ID[0])


def utf16_len(s: str) -> int:
    return len(s.encode("utf-16-le")) // 2


def mp3_bytes(size: int) -> bytes:
    """An empty ID3v2 tag, then 128 kbps CBR frames (silent payload) filling `size` bytes."""
    out = bytearray(b"ID3\x04\x00\x00\x00\x00\x00\x00")
    frame = 0
    while len(out) < size:
        # 44.1 kHz: 144 * 128000 / 44100 = 417.96 -> 417 bytes, every other frame padded to 418.
        padded = frame % 2 == 1
        header = bytearray(MP3_FRAME_HEADER)
        if padded:
            header[2] |= 0x02
        out += header + bytes((418 if padded else 417) - 4)
        frame += 1
    return bytes(out[:size])


def wav_bytes(size: int) -> bytes:
    """A PCM WAV header (8 kHz, 16-bit, mono), then silence filling `size` bytes."""
    data = max(size - 44, 0)
    header = b"RIFF" + (36 + data).to_bytes(4, "little") + b"WAVEfmt " + (16).to_bytes(4, "little")
    header += (1).to_bytes(2, "little") + (1).to_bytes(2, "little") + (8000).to_bytes(4, "little")
    header += (16000).to_bytes(4, "little") + (2).to_bytes(2, "little") + (16).to_bytes(2, "little")
    header += b"data" + data.to_bytes(4, "little")
    return header + bytes(data)


def audio_bytes(filename: str, size: int) -> bytes:
    name = filename.lower()
    if name.endswith(".mp3"):
        return mp3_bytes(size)
    if name.endswith(".wav"):
        return wav_bytes(size)
    if name.endswith(".bin") or name.endswith(".exe"):
        head = b"MZ\x90\x00" + b"\x00" * 12
    else:
        head = b"OggS\x00\x02" + b"\x00" * 10
    size = max(size, len(head))
    return head + bytes((i * 31 + 7) % 251 for i in range(size - len(head)))


def media_file(name: str) -> bytes | None:
    """DIR/NAME from --media-dir (a plain file name only: no directories)."""
    if not MEDIA_DIR or os.path.basename(name) != name or name in ("", ".", ".."):
        return None
    path = os.path.join(MEDIA_DIR[0], name)
    if not os.path.isfile(path):
        return None
    with open(path, "rb") as f:
        return f.read()


def check_reply_payload(body: dict) -> list[str]:
    problems = []
    content = body.get("content")
    if not isinstance(content, str) or not content:
        problems.append("content missing")
    elif utf16_len(content) > 2000:
        problems.append(f"content longer than 2000 UTF-16 units ({utf16_len(content)})")
    ref = body.get("message_reference") or {}
    if not ref.get("message_id") or not ref.get("channel_id"):
        problems.append("message_reference incomplete")
    if body.get("allowed_mentions") != {"parse": [], "replied_user": False}:
        problems.append(f"allowed_mentions is {body.get('allowed_mentions')}")
    nonce = body.get("nonce")
    if not isinstance(nonce, str) or not 1 <= len(nonce) <= 25:
        problems.append(f"nonce {nonce!r} invalid")
    if body.get("enforce_nonce") is not True:
        problems.append("enforce_nonce is not true")
    if body.get("flags") not in (4, 4100):
        problems.append(f"flags {body.get('flags')} not 4/4100")
    for key in ("tts", "fail_if_not_exists", "embeds"):
        if key in body:
            problems.append(f"unexpected key {key}")
    return problems


def parse_multipart(content_type: str, data: bytes) -> dict:
    m = re.search(r'boundary="?([^";]+)"?', content_type)
    if not m:
        return {"error": "no boundary in Content-Type"}
    boundary = m.group(1).encode()
    delimiter = b"--" + boundary
    if not data.startswith(delimiter):
        return {"error": "body does not start with the boundary"}
    if not data.endswith(delimiter + b"--\r\n") and not data.endswith(delimiter + b"--"):
        return {"error": "body does not end with the closing boundary"}
    parts = data.split(delimiter)[1:-1]
    fields: dict[str, object] = {}
    for part in parts:
        if not part.startswith(b"\r\n"):
            return {"error": "part does not start with CRLF"}
        header_blob, sep, value = part[2:].partition(b"\r\n\r\n")
        if not sep:
            return {"error": "part without header separator"}
        if not value.endswith(b"\r\n"):
            return {"error": "part value does not end with CRLF"}
        value = value[:-2]
        headers = {}
        for line in header_blob.decode("utf-8", "replace").split("\r\n"):
            k, _, v = line.partition(":")
            headers[k.strip().lower()] = v.strip()
        disposition = headers.get("content-disposition", "")
        name = re.search(r'name="([^"]*)"', disposition)
        filename = re.search(r'filename="([^"]*)"', disposition)
        key = name.group(1) if name else "?"
        if filename:
            fields[key] = {
                "filename": filename.group(1),
                "content_type": headers.get("content-type"),
                "bytes": len(value),
                "head": value[:4].decode("latin-1"),
            }
        else:
            fields[key] = value.decode("utf-8", "replace")
    return {"fields": fields}


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "fake-apis/1.0"

    def log_message(self, fmt: str, *args: object) -> None:  # silence the default access log
        return

    def read_body(self) -> tuple[bytes, dict]:
        info: dict = {}
        if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
            info["chunked"] = True
            chunks = []
            while True:
                size_line = self.rfile.readline().strip()
                size = int(size_line.split(b";")[0], 16)
                if size == 0:
                    self.rfile.readline()
                    break
                chunks.append(self.rfile.read(size))
                self.rfile.readline()
            return b"".join(chunks), info
        length = int(self.headers.get("Content-Length") or 0)
        info["content_length"] = length
        data = self.rfile.read(length) if length else b""
        info["length_matches"] = len(data) == length
        return data, info

    def send(self, status: int, body: object = None, headers: dict | None = None, raw: bytes | None = None) -> None:
        payload = raw if raw is not None else (b"" if body is None else json.dumps(body).encode())
        self.send_response(status)
        if body is not None and raw is None:
            self.send_header("Content-Type", "application/json")
        for k, v in (headers or {}).items():
            self.send_header(k, v)
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(payload)

    def record(self, entry: dict) -> None:
        entry.setdefault("t", round(time.time() - START, 3))
        with LOCK:
            REQUESTS.append(entry)
            del REQUESTS[:-1000]

    # ----------------------------------------------------------------------------------------
    def do_GET(self) -> None:
        self.route("GET")

    def do_HEAD(self) -> None:
        self.route("HEAD")

    def do_POST(self) -> None:
        self.route("POST")

    def do_PATCH(self) -> None:
        self.route("PATCH")

    def do_PUT(self) -> None:
        self.route("PUT")

    def route(self, method: str) -> None:
        url = urllib.parse.urlsplit(self.path)
        path = url.path
        query = urllib.parse.parse_qs(url.query)
        try:
            if path == "/_requests":
                with LOCK:
                    snapshot = list(REQUESTS)
                return self.send(200, snapshot)
            if path == "/_control":
                result = run_command((query.get("cmd") or [""])[0])
                return self.send(200 if result.get("ok") else 400, result)
            if path.startswith("/cdn/"):
                return self.cdn(path, query)
            if path.startswith("/api/webhooks/"):
                return self.alert_webhook(method, path)
            if path.startswith("/api/v10/"):
                return self.discord(method, path[len("/api/v10"):])
            if path.startswith("/v1/"):
                return self.openai(method, path[len("/v1"):])
            self.send(404, {"message": "404: Not Found", "code": 0})
        except Exception as e:  # keep serving after a bad request
            log(f"!! {method} {path} failed: {e!r}")
            self.send(500, {"message": "fake server error"})

    def cdn(self, path: str, query: dict) -> None:
        filename = urllib.parse.unquote(path[len("/cdn/"):])
        source = (query.get("file") or [""])[0]
        if source:
            data = media_file(source)
            if data is None:
                self.record({"api": "cdn", "method": self.command, "path": path, "status": 404})
                return self.send(404, raw=b"no such media file", headers={"Content-Type": "text/plain"})
        else:
            data = audio_bytes(filename, int((query.get("size") or ["48213"])[0]))
        content_type = "audio/ogg"
        if filename.lower().endswith(".bin"):
            content_type = "application/octet-stream"
        elif filename.lower().endswith(".mp3"):
            content_type = "audio/mpeg"
        elif filename.lower().endswith(".m4a"):
            content_type = "audio/mp4"
        elif filename.lower().endswith(".wav"):
            content_type = "audio/x-wav"
        rng = self.headers.get("Range")
        entry = {"api": "cdn", "method": self.command, "path": path, "range": rng, "size": len(data)}
        if rng and rng.startswith("bytes="):
            start_s, _, end_s = rng[len("bytes="):].partition("-")
            start = int(start_s or 0)
            end = min(int(end_s) if end_s else len(data) - 1, len(data) - 1)
            if start >= len(data):
                entry["status"] = 416
                self.record(entry)
                return self.send(416, raw=b"", headers={"Content-Range": f"bytes */{len(data)}"})
            part = data[start : end + 1]
            entry["status"] = 206
            self.record(entry)
            log(f"CDN {filename} range {start}-{end} ({len(part)} bytes)")
            return self.send(
                206,
                raw=part,
                headers={"Content-Type": content_type, "Content-Range": f"bytes {start}-{end}/{len(data)}"},
            )
        entry["status"] = 200
        self.record(entry)
        log(f"CDN {filename} ({len(data)} bytes)")
        self.send(200, raw=data, headers={"Content-Type": content_type})

    def alert_webhook(self, method: str, path: str) -> None:
        body_bytes, _ = self.read_body()
        try:
            body = json.loads(body_bytes)
        except ValueError:
            body = {"_unparsed": body_bytes[:200].decode("utf-8", "replace")}
        self.record({"api": "alert", "method": method, "path": path, "body": body, "status": 204})
        log("ALERT webhook: " + json.dumps(body, ensure_ascii=False))
        self.send(204)

    # ----------------------------------------------------------------------------------------
    def discord(self, method: str, path: str) -> None:
        body_bytes, info = self.read_body()
        body = None
        if body_bytes:
            try:
                body = json.loads(body_bytes)
            except ValueError:
                body = {"_unparsed": body_bytes[:200].decode("utf-8", "replace")}
        auth = self.headers.get("Authorization", "")
        entry = {
            "api": "discord",
            "method": method,
            "path": path,
            "auth": "bot" if auth.startswith("Bot ") else ("other" if auth else "none"),
            "user_agent": self.headers.get("User-Agent"),
            "content_type": self.headers.get("Content-Type"),
            "body": body,
        }
        with LOCK:
            injected = INJECT_DISCORD.pop(0) if INJECT_DISCORD else None
        if injected is not None and injected[0] == 0:
            injected = None  # "inject pass": this call goes through normally
        if injected is not None:
            status, payload, as_json = injected
            entry["status"] = status
            entry["injected"] = True
            self.record(entry)
            log(f"DISCORD {method} {path} -> injected {status}")
            headers = {"X-RateLimit-Remaining": "0", "X-RateLimit-Reset-After": "1.0"} if status == 429 else {}
            if status == 429 and as_json:
                headers["Retry-After"] = str(payload.get("retry_after", 1))
                headers["X-RateLimit-Scope"] = "user"
            if as_json:
                return self.send(status, payload, headers)
            return self.send(status, raw=b"error code: 1015", headers={"Content-Type": "text/plain", **headers})

        m = re.fullmatch(r"/channels/(\d+)/messages", path)
        if m and method == "POST":
            problems = check_reply_payload(body or {})
            entry["problems"] = problems
            entry["status"] = 200
            msg_id = next_id()
            self.record(entry)
            log(f"DISCORD POST {path} reply {'OK' if not problems else 'PROBLEMS ' + str(problems)}")
            log("  payload: " + json.dumps(body, ensure_ascii=False))
            return self.send(
                200,
                {"id": msg_id, "channel_id": m.group(1), "content": (body or {}).get("content", ""), "type": 19},
                {"X-RateLimit-Remaining": "4", "X-RateLimit-Reset-After": "1.0", "X-RateLimit-Bucket": "fake"},
            )
        m = re.fullmatch(r"/channels/(\d+)/typing", path)
        if m and method == "POST":
            entry["status"] = 204
            self.record(entry)
            log(f"DISCORD POST {path} (typing)")
            return self.send(204)
        m = re.fullmatch(r"/webhooks/(\d+)/([^/]+)/messages/@original", path)
        if m and method == "PATCH":
            entry["status"] = 200
            entry["auth_on_webhook"] = bool(auth)
            self.record(entry)
            log(f"DISCORD PATCH webhook @original: " + json.dumps(body, ensure_ascii=False))
            return self.send(200, {"id": next_id(), "channel_id": "0", **(body or {})})
        m = re.fullmatch(r"/webhooks/(\d+)/([^/]+)", path)
        if m and method == "POST":
            entry["status"] = 200
            entry["auth_on_webhook"] = bool(auth)
            self.record(entry)
            log(f"DISCORD POST webhook follow-up: " + json.dumps(body, ensure_ascii=False))
            return self.send(200, {"id": next_id(), "channel_id": "0", **(body or {})})
        if path == "/applications/@me" and method == "GET":
            entry["status"] = 200
            self.record(entry)
            return self.send(
                200,
                {
                    "id": "000000000000000000",
                    "name": "girls-dev",
                    "verify_key": "0" * 64,
                    "flags": 1 << 19,
                    "interactions_endpoint_url": None,
                    "integration_types_config": {"0": {}},
                },
            )
        if path == "/applications/@me" and method == "PATCH":
            entry["status"] = 200
            self.record(entry)
            log("DISCORD PATCH application: " + json.dumps(body))
            return self.send(200, {"id": "000000000000000000", **(body or {})})
        m = re.fullmatch(r"/applications/(\d+)/commands", path)
        if m and method == "PUT":
            entry["status"] = 200
            self.record(entry)
            log("DISCORD PUT commands: " + json.dumps(body, ensure_ascii=False))
            return self.send(200, [{"id": next_id(), **c} for c in (body or [])])
        entry["status"] = 404
        self.record(entry)
        log(f"DISCORD {method} {path} -> 404 (unknown route)")
        self.send(404, {"message": "Unknown route", "code": 0})

    # ----------------------------------------------------------------------------------------
    def openai(self, method: str, path: str) -> None:
        auth = self.headers.get("Authorization", "")
        content_type = self.headers.get("Content-Type", "")
        if path == "/models" and method == "GET":
            self.record({"api": "openai", "method": method, "path": path, "status": 200})
            return self.send(200, {"object": "list", "data": []})
        body_bytes, info = self.read_body()
        entry = {"api": "openai", "method": method, "path": path, "bearer": auth.startswith("Bearer "), **info}
        with LOCK:
            injected = INJECT_OPENAI.pop(0) if INJECT_OPENAI else None
        if path == "/audio/transcriptions" and method == "POST":
            entry["multipart"] = parse_multipart(content_type, body_bytes)
            entry["content_type"] = content_type
            if injected is not None:
                entry["status"] = injected
                self.record(entry)
                log(f"OPENAI transcription -> injected {injected}")
                return self.send(injected, {"error": {"message": "injected", "type": "fake"}})
            entry["status"] = 200
            answer: dict = {"text": CONFIG["transcript"]}
            usage = CONFIG["usage"]
            if usage == "tokens":
                answer["usage"] = {
                    "type": "tokens",
                    "input_tokens": 1200,
                    "input_token_details": {"audio_tokens": 1100, "text_tokens": 100},
                    "output_tokens": 40,
                    "total_tokens": 1240,
                }
                entry["usage_shape"] = "tokens"
            elif usage is not None:
                if usage == "auto":
                    fields = entry["multipart"].get("fields", {})
                    file_part = fields.get("file") if isinstance(fields, dict) else None
                    size = file_part.get("bytes", 0) if isinstance(file_part, dict) else 0
                    seconds = round(size / 4000, 3)
                else:
                    seconds = float(usage)
                answer["usage"] = {"type": "duration", "seconds": seconds}
                entry["billed_seconds"] = seconds
            self.record(entry)
            log("OPENAI transcription " + json.dumps({k: v for k, v in entry.items() if k != "t"}, ensure_ascii=False))
            return self.send(200, answer)
        if path == "/responses" and method == "POST":
            try:
                body = json.loads(body_bytes)
            except ValueError:
                body = {}
            entry["request"] = {
                "model": body.get("model"),
                "max_output_tokens": body.get("max_output_tokens"),
                "reasoning": body.get("reasoning"),
                "text": body.get("text"),
                "store": body.get("store"),
                "roles": [m.get("role") for m in body.get("input", [])],
            }
            if injected is not None:
                entry["status"] = injected
                self.record(entry)
                return self.send(injected, {"error": {"message": "injected"}})
            entry["status"] = 200
            self.record(entry)
            log("OPENAI responses " + json.dumps(entry["request"]))
            return self.send(
                200,
                {
                    "id": "resp_fake",
                    "object": "response",
                    "status": "completed",
                    "output": [
                        {"type": "reasoning", "summary": []},
                        {
                            "type": "message",
                            "role": "assistant",
                            "content": [{"type": "output_text", "text": CONFIG["summary"], "annotations": []}],
                        },
                    ],
                },
            )
        entry["status"] = 404
        self.record(entry)
        self.send(404, {"error": {"message": "unknown route"}})


def run_command(line: str) -> dict:
    words = line.split()
    if not words:
        return {"ok": False, "error": "empty command"}
    cmd, args = words[0].lower(), words[1:]
    if cmd == "inject" and args:
        if args[0] == "pass":
            with LOCK:
                INJECT_DISCORD.append((0, {}, True))
            return {"ok": True}
        if args[0] == "openai":
            status = int(args[1]) if len(args) > 1 else 500
            with LOCK:
                INJECT_OPENAI.append(status)
            log(f"next OpenAI call answers {status}")
            return {"ok": True}
        status = int(args[0])
        if status == 429:
            if len(args) > 1 and args[1] == "nojson":
                injected = (429, {}, False)
            else:
                retry_after = float(args[1]) if len(args) > 1 else 1.0
                injected = (429, {"message": "You are being rate limited.", "retry_after": retry_after, "global": False}, True)
        elif status in (403, 404, 400):
            code = int(args[1]) if len(args) > 1 else {403: 50013, 404: 10003, 400: 50035}[status]
            injected = (status, {"message": "injected", "code": code}, True)
        elif status == 401:
            injected = (401, {"message": "401: Unauthorized", "code": 0}, True)
        else:
            injected = (status, {"message": "injected server error", "code": 0}, True)
        with LOCK:
            INJECT_DISCORD.append(injected)
        log(f"next Discord call answers {injected[0]}")
        return {"ok": True}
    if cmd == "transcript" and args:
        CONFIG["transcript"] = {"short": SHORT_TRANSCRIPT, "long": LONG_TRANSCRIPT, "empty": "   "}.get(
            args[0], " ".join(args)
        )
        return {"ok": True, "chars": len(CONFIG["transcript"])}
    if cmd == "usage" and args:
        value = args[0].lower()
        if value == "off":
            CONFIG["usage"] = None
        elif value in ("auto", "tokens"):
            CONFIG["usage"] = value
        else:
            CONFIG["usage"] = str(float(value))
        return {"ok": True, "usage": CONFIG["usage"]}
    if cmd == "reset":
        with LOCK:
            REQUESTS.clear()
            INJECT_DISCORD.clear()
            INJECT_OPENAI.clear()
        CONFIG["transcript"] = SHORT_TRANSCRIPT
        CONFIG["usage"] = None
        return {"ok": True}
    return {"ok": False, "error": f"unknown command {line!r}"}


def stdin_commands() -> None:
    for line in sys.stdin:
        line = line.strip()
        if line:
            print(json.dumps(run_command(line)), flush=True)


def main() -> None:
    # Payloads carry emoji and accents; never depend on the console code page (Windows: cp1252).
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8", errors="replace")
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--port", type=int, default=8723)
    parser.add_argument("--transcript", default=None)
    parser.add_argument("--summary", default=None)
    parser.add_argument("--media-dir", default=None, help="serve real audio files by name (?file=NAME)")
    args = parser.parse_args()
    if args.media_dir:
        MEDIA_DIR.append(args.media_dir)
    if args.transcript:
        CONFIG["transcript"] = args.transcript
    if args.summary:
        CONFIG["summary"] = args.summary
    server = ThreadingHTTPServer(("127.0.0.1", args.port), Handler)
    server.daemon_threads = True
    log(f"fake Discord REST + OpenAI + CDN listening on http://127.0.0.1:{args.port}")
    if sys.stdin is not None and sys.stdin.isatty():
        threading.Thread(target=stdin_commands, daemon=True).start()
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()

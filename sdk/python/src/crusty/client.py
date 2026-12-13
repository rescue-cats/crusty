"""Layer 1: Async JSON-RPC 2.0 NDJSON client over Unix socket or TLS 1.3 TCP."""

from __future__ import annotations

import asyncio
import json
import logging
import os
import ssl
from collections.abc import AsyncIterator, Sequence
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

from .errors import TransportError, rpc_error_from_dict
from .types import (
    DEFAULT_MAX_FRAME_LEN,
    JSONRPC_VERSION,
    PROTOCOL_VERSION,
    ChannelMember,
    ChannelSummary,
    DaemonStatus,
    EventEnvelope,
    HistoryMessage,
    NetworkSummary,
    ReadMarker,
    SessionHelloResult,
    SubscriptionFilter,
)

logger = logging.getLogger("crusty.client")


def resolve_default_socket_path() -> Path:
    """Resolve the default crustyd Unix socket path per docs/config.md."""
    env_sock = os.environ.get("CRUSTY_SOCKET")
    if env_sock:
        return Path(os.path.expanduser(env_sock))

    xdg_runtime = os.environ.get("XDG_RUNTIME_DIR")
    if xdg_runtime:
        return Path(xdg_runtime) / "crusty" / "crustyd.sock"

    user = os.environ.get("USER") or str(os.getuid())
    return Path(f"/tmp/crusty-{user}") / "crusty" / "crustyd.sock"


class CrustyClient:
    """Low-level async JSON-RPC 2.0 client for crustyd."""

    def __init__(
        self,
        endpoint: str | Path | None = None,
        *,
        client_name: str = "crusty-python-sdk",
        token: str | None = None,
        subscriptions: SubscriptionFilter | None = None,
        max_frame_len: int = DEFAULT_MAX_FRAME_LEN,
        event_queue_size: int = 1024,
        ssl_context: ssl.SSLContext | None = None,
        tls_ca_file: str | Path | None = None,
        tls_insecure_skip_verify: bool = False,
    ) -> None:
        self.endpoint = str(endpoint) if endpoint is not None else None
        self.client_name = client_name
        self.token = token if token is not None else os.environ.get("CRUSTY_IPC_TOKEN")
        self.subscriptions = subscriptions
        self.max_frame_len = max_frame_len
        self.event_queue_size = max(16, event_queue_size)
        self._ssl_context = ssl_context
        self._tls_ca_file = str(tls_ca_file) if tls_ca_file is not None else None
        self._tls_insecure_skip_verify = tls_insecure_skip_verify

        self._reader: asyncio.StreamReader | None = None
        self._writer: asyncio.StreamWriter | None = None
        self._write_lock = asyncio.Lock()
        self._reader_task: asyncio.Task[None] | None = None
        self._pending: dict[int, asyncio.Future[Any]] = {}
        self._events: asyncio.Queue[EventEnvelope | None] = asyncio.Queue(
            maxsize=self.event_queue_size
        )
        self._next_id = 0
        self._hello: SessionHelloResult | None = None
        self._closed = False

    @property
    def session(self) -> SessionHelloResult | None:
        """Session metadata returned by session.hello, or None if not connected."""
        return self._hello

    @property
    def is_connected(self) -> bool:
        return (
            not self._closed
            and self._writer is not None
            and not self._writer.is_closing()
            and self._reader_task is not None
            and not self._reader_task.done()
        )

    async def __aenter__(self) -> CrustyClient:
        await self.connect()
        return self

    async def __aexit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        await self.close()

    def _build_ssl_context(self) -> ssl.SSLContext:
        if self._ssl_context is not None:
            return self._ssl_context
        if self._tls_insecure_skip_verify:
            ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
            ctx.check_hostname = False
            ctx.verify_mode = ssl.CERT_NONE
        else:
            ctx = ssl.create_default_context(cafile=self._tls_ca_file)
        ctx.minimum_version = ssl.TLSVersion.TLSv1_3
        return ctx

    async def connect(self) -> SessionHelloResult:
        """Open the transport connection and perform the session.hello handshake."""
        self._closed = False
        self._events = asyncio.Queue(maxsize=self.event_queue_size)
        self._pending.clear()

        endpoint = self.endpoint
        try:
            if endpoint is None:
                sock_path = resolve_default_socket_path()
                self._reader, self._writer = await asyncio.open_unix_connection(
                    str(sock_path), limit=self.max_frame_len
                )
            elif endpoint.startswith("tls://"):
                parsed = urlsplit(endpoint)
                host = parsed.hostname
                port = parsed.port
                if not host or not port:
                    raise TransportError(f"invalid TLS endpoint (expected tls://host:port): {endpoint}")
                ssl_ctx = self._build_ssl_context()
                self._reader, self._writer = await asyncio.open_connection(
                    host, port, ssl=ssl_ctx, limit=self.max_frame_len
                )
            elif endpoint.startswith("unix://"):
                sock_path = Path(os.path.expanduser(endpoint[len("unix://") :]))
                self._reader, self._writer = await asyncio.open_unix_connection(
                    str(sock_path), limit=self.max_frame_len
                )
            else:
                sock_path = Path(os.path.expanduser(endpoint))
                self._reader, self._writer = await asyncio.open_unix_connection(
                    str(sock_path), limit=self.max_frame_len
                )
        except OSError as exc:
            raise TransportError(f"failed to connect to crustyd ({endpoint or 'default'}): {exc}") from exc

        self._reader_task = asyncio.create_task(self._read_loop(), name="crusty-ipc-reader")

        hello_params: dict[str, Any] = {
            "protocol_version": PROTOCOL_VERSION,
            "client_name": self.client_name,
        }
        if self.token is not None:
            hello_params["token"] = self.token
        if self.subscriptions is not None:
            hello_params["subscriptions"] = self.subscriptions.to_dict()

        try:
            raw = await self.call("session.hello", hello_params)
            self._hello = SessionHelloResult.from_dict(raw)
            return self._hello
        except Exception:
            await self.close(send_detach=False)
            raise

    async def close(self, *, send_detach: bool = True) -> None:
        """Gracefully detach (if connected) and close the transport."""
        if self._closed:
            return
        if send_detach and self.is_connected:
            try:
                await asyncio.wait_for(self.call("session.detach", {}), timeout=1.0)
            except Exception:
                pass
        self._closed = True

        task = self._reader_task
        self._reader_task = None
        if task is not None and not task.done():
            task.cancel()
            try:
                await task
            except asyncio.CancelledError:
                pass

        writer = self._writer
        self._writer = None
        self._reader = None
        if writer is not None:
            writer.close()
            try:
                await writer.wait_closed()
            except Exception:
                pass

        self._fail_pending(TransportError("IPC connection closed"))
        self._enqueue_eof()

    async def call(
        self,
        method: str,
        params: dict[str, Any] | None = None,
        *,
        timeout: float | None = 30.0,
    ) -> Any:
        """Send a JSON-RPC 2.0 request and await its correlated result."""
        if self._writer is None or self._closed:
            raise TransportError("IPC client is not connected")

        self._next_id += 1
        req_id = self._next_id
        frame = {
            "jsonrpc": JSONRPC_VERSION,
            "id": req_id,
            "method": method,
            "params": params if params is not None else {},
        }
        encoded = (json.dumps(frame, separators=(",", ":")) + "\n").encode("utf-8")
        if len(encoded) > self.max_frame_len:
            raise TransportError(
                f"outgoing frame exceeds max_frame_len ({len(encoded)} > {self.max_frame_len})"
            )

        loop = asyncio.get_running_loop()
        fut: asyncio.Future[Any] = loop.create_future()
        self._pending[req_id] = fut

        try:
            async with self._write_lock:
                if self._writer is None or self._writer.is_closing():
                    raise TransportError("IPC connection is closing")
                self._writer.write(encoded)
                await self._writer.drain()
        except Exception as exc:
            self._pending.pop(req_id, None)
            if not fut.done():
                fut.cancel()
            if isinstance(exc, TransportError):
                raise
            raise TransportError(f"failed to send RPC '{method}': {exc}") from exc

        try:
            if timeout is not None:
                return await asyncio.wait_for(fut, timeout=timeout)
            return await fut
        except asyncio.TimeoutError as exc:
            self._pending.pop(req_id, None)
            raise TransportError(f"RPC '{method}' timed out after {timeout}s") from exc

    async def events(self) -> AsyncIterator[EventEnvelope]:
        """Yield incoming daemon push events until the connection closes."""
        while True:
            item = await self._events.get()
            if item is None:
                return
            yield item

    async def _read_loop(self) -> None:
        assert self._reader is not None
        reader = self._reader
        try:
            while True:
                try:
                    raw_line = await reader.readline()
                except asyncio.LimitOverrunError as exc:
                    raise TransportError(f"incoming NDJSON frame exceeded {self.max_frame_len} bytes") from exc

                if not raw_line:
                    break

                line = raw_line.decode("utf-8", errors="strict").strip()
                if not line:
                    continue

                try:
                    msg = json.loads(line)
                except json.JSONDecodeError as exc:
                    raise TransportError(f"invalid JSON frame from daemon: {exc}") from exc

                if not isinstance(msg, dict) or msg.get("jsonrpc") != JSONRPC_VERSION:
                    logger.warning("Ignoring non-JSON-RPC 2.0 frame: %r", msg)
                    continue

                if "id" in msg and "method" not in msg:
                    req_id = msg["id"]
                    fut = self._pending.pop(req_id, None)
                    if fut is not None and not fut.done():
                        if "error" in msg and msg["error"] is not None:
                            fut.set_exception(rpc_error_from_dict(msg["error"]))
                        else:
                            fut.set_result(msg.get("result"))
                elif msg.get("method") == "event":
                    params = msg.get("params")
                    if isinstance(params, dict):
                        env = EventEnvelope.from_dict(params)
                        self._enqueue_event(env)
        except asyncio.CancelledError:
            raise
        except Exception as exc:
            logger.debug("IPC reader loop terminated with error: %s", exc)
            self._fail_pending(
                exc if isinstance(exc, TransportError) else TransportError(str(exc))
            )
        finally:
            self._fail_pending(TransportError("IPC connection closed by daemon"))
            self._enqueue_eof()

    def _enqueue_event(self, env: EventEnvelope) -> None:
        try:
            self._events.put_nowait(env)
        except asyncio.QueueFull:
            # Drop oldest queued event to avoid blocking RPC responses.
            try:
                self._events.get_nowait()
            except asyncio.QueueEmpty:
                pass
            try:
                self._events.put_nowait(env)
            except asyncio.QueueFull:
                pass

    def _enqueue_eof(self) -> None:
        try:
            self._events.put_nowait(None)
        except asyncio.QueueFull:
            try:
                self._events.get_nowait()
            except asyncio.QueueEmpty:
                pass
            try:
                self._events.put_nowait(None)
            except asyncio.QueueFull:
                pass

    def _fail_pending(self, exc: Exception) -> None:
        pending = list(self._pending.values())
        self._pending.clear()
        for fut in pending:
            if not fut.done():
                fut.set_exception(exc)

    # -----------------------------------------------------------------------
    # Typed RPC Methods (crusty-ipc 1.1)
    # -----------------------------------------------------------------------

    async def ping(self) -> str:
        res = await self.call("session.ping", {})
        return str(res["ts"])

    async def subscribe(self, subscriptions: SubscriptionFilter) -> None:
        self.subscriptions = subscriptions
        await self.call("session.subscribe", {"subscriptions": subscriptions.to_dict()})

    async def detach(self) -> None:
        await self.close(send_detach=True)

    async def daemon_status(self) -> DaemonStatus:
        res = await self.call("daemon.status", {})
        return DaemonStatus.from_dict(res)

    async def daemon_reload(self) -> dict[str, Any]:
        return dict(await self.call("daemon.reload", {}))

    async def daemon_shutdown(self) -> dict[str, Any]:
        return dict(await self.call("daemon.shutdown", {}))

    async def network_list(self) -> list[NetworkSummary]:
        res = await self.call("network.list", {})
        return [NetworkSummary.from_dict(n) for n in res.get("networks", ())]

    async def network_connect(self, network: str) -> None:
        await self.call("network.connect", {"network": network})

    async def network_disconnect(self, network: str, reason: str | None = None) -> None:
        params: dict[str, Any] = {"network": network}
        if reason is not None:
            params["reason"] = reason
        await self.call("network.disconnect", params)

    async def network_add(
        self,
        name: str,
        host: str,
        port: int,
        *,
        tls: bool = True,
        nick: str,
        auto_join: Sequence[str] = (),
    ) -> None:
        await self.call(
            "network.add",
            {
                "name": name,
                "host": host,
                "port": port,
                "tls": tls,
                "nick": nick,
                "auto_join": list(auto_join),
            },
        )

    async def network_remove(self, network: str) -> None:
        await self.call("network.remove", {"network": network})

    async def network_motd(self, network: str, target: str | None = None) -> None:
        params: dict[str, Any] = {"network": network}
        if target is not None:
            params["target"] = target
        await self.call("network.motd", params)

    async def channel_list(self, network: str | None = None) -> list[ChannelSummary]:
        params: dict[str, Any] = {}
        if network is not None:
            params["network"] = network
        res = await self.call("channel.list", params)
        return [ChannelSummary.from_dict(c) for c in res.get("channels", ())]

    async def channel_join(self, network: str, channel: str, key: str | None = None) -> None:
        params: dict[str, Any] = {"network": network, "channel": channel}
        if key is not None:
            params["key"] = key
        await self.call("channel.join", params)

    async def channel_part(self, network: str, channel: str, reason: str | None = None) -> None:
        params: dict[str, Any] = {"network": network, "channel": channel}
        if reason is not None:
            params["reason"] = reason
        await self.call("channel.part", params)

    async def channel_topic(self, network: str, channel: str, topic: str | None = None) -> None:
        params: dict[str, Any] = {"network": network, "channel": channel}
        if topic is not None:
            params["topic"] = topic
        await self.call("channel.topic", params)

    async def channel_names(self, network: str, channel: str) -> list[ChannelMember]:
        res = await self.call("channel.names", {"network": network, "channel": channel})
        return [ChannelMember.from_dict(m) for m in res.get("members", ())]

    async def channel_mode(self, network: str, channel: str, modes: Sequence[str]) -> None:
        await self.call(
            "channel.mode",
            {"network": network, "channel": channel, "modes": list(modes)},
        )

    async def channel_kick(
        self,
        network: str,
        channel: str,
        nick: str,
        reason: str | None = None,
    ) -> None:
        params: dict[str, Any] = {"network": network, "channel": channel, "nick": nick}
        if reason is not None:
            params["reason"] = reason
        await self.call("channel.kick", params)

    async def channel_invite(self, network: str, channel: str, nick: str) -> None:
        await self.call("channel.invite", {"network": network, "channel": channel, "nick": nick})

    async def send_message(self, network: str, target: str, text: str) -> str | None:
        res = await self.call("message.send", {"network": network, "target": target, "text": text})
        return res.get("msgid") if isinstance(res, dict) else None

    async def send_notice(self, network: str, target: str, text: str) -> str | None:
        res = await self.call(
            "message.notice", {"network": network, "target": target, "text": text}
        )
        return res.get("msgid") if isinstance(res, dict) else None

    async def send_action(self, network: str, target: str, text: str) -> str | None:
        res = await self.call(
            "message.action", {"network": network, "target": target, "text": text}
        )
        return res.get("msgid") if isinstance(res, dict) else None

    async def send_ctcp(
        self,
        network: str,
        target: str,
        tag: str,
        params: str | None = None,
    ) -> str | None:
        payload: dict[str, Any] = {"network": network, "target": target, "tag": tag}
        if params is not None:
            payload["params"] = params
        res = await self.call("message.ctcp", payload)
        return res.get("msgid") if isinstance(res, dict) else None

    async def send_raw(self, network: str, line: str) -> None:
        await self.call("message.raw", {"network": network, "line": line})

    async def history_fetch(
        self,
        network: str,
        target: str,
        *,
        limit: int = 50,
        before_id: int | None = None,
        after_id: int | None = None,
        before_ts_ms: int | None = None,
        after_ts_ms: int | None = None,
    ) -> list[HistoryMessage]:
        params: dict[str, Any] = {"network": network, "target": target, "limit": limit}
        if before_id is not None:
            params["before_id"] = before_id
        if after_id is not None:
            params["after_id"] = after_id
        if before_ts_ms is not None:
            params["before_ts_ms"] = before_ts_ms
        if after_ts_ms is not None:
            params["after_ts_ms"] = after_ts_ms
        res = await self.call("history.fetch", params)
        return [HistoryMessage.from_dict(m) for m in res.get("messages", ())]

    async def history_search(
        self,
        query: str,
        *,
        network: str | None = None,
        target: str | None = None,
        sender_nick: str | None = None,
        limit: int = 50,
    ) -> list[HistoryMessage]:
        params: dict[str, Any] = {"query": query, "limit": limit}
        if network is not None:
            params["network"] = network
        if target is not None:
            params["target"] = target
        if sender_nick is not None:
            params["sender_nick"] = sender_nick
        res = await self.call("history.search", params)
        return [HistoryMessage.from_dict(m) for m in res.get("messages", ())]

    async def history_mark_read(
        self,
        network: str,
        target: str,
        last_read_ts_ms: int,
        last_read_msg_id: int | None = None,
    ) -> ReadMarker:
        params: dict[str, Any] = {
            "network": network,
            "target": target,
            "last_read_ts_ms": last_read_ts_ms,
        }
        if last_read_msg_id is not None:
            params["last_read_msg_id"] = last_read_msg_id
        res = await self.call("history.mark_read", params)
        return ReadMarker.from_dict(res)

    async def nick_change(self, network: str, nick: str) -> None:
        await self.call("nick.change", {"network": network, "nick": nick})

    async def nick_whois(self, network: str, nick: str) -> None:
        await self.call("nick.whois", {"network": network, "nick": nick})

    async def nick_away(self, network: str, message: str | None = None) -> None:
        params: dict[str, Any] = {"network": network}
        if message is not None:
            params["message"] = message
        await self.call("nick.away", params)

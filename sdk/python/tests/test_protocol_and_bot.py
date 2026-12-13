"""Unit tests for crusty-sdk protocol handling, CrustyClient, Bot, and guards."""

from __future__ import annotations

import asyncio
import json
import tempfile
import unittest
from pathlib import Path
from typing import Any

from crusty import (
    FORBIDDEN,
    PROTOCOL_VERSION,
    UNAUTHORIZED,
    Bot,
    ChannelJoinedEvent,
    Context,
    CrustyClient,
    EventEnvelope,
    ForbiddenError,
    MessageReceivedEvent,
    StreamLaggedEvent,
    SubscriptionFilter,
    UnauthorizedError,
    UnknownEvent,
    require_account,
    require_channel_prefix,
    require_mask,
)


class _MockIpcDaemon:
    """Minimal in-process NDJSON JSON-RPC 2.0 Unix socket server for SDK unit tests."""

    def __init__(self, socket_path: Path, *, expected_token: str | None = None) -> None:
        self.socket_path = socket_path
        self.expected_token = expected_token
        self.received_requests: list[dict[str, Any]] = []
        self.clients: list[asyncio.StreamWriter] = []
        self.server: asyncio.AbstractServer | None = None
        self.members: list[dict[str, Any]] = [
            {"nick": "alice", "prefixes": ["@"], "account": "alice_acct"},
            {"nick": "bob", "prefixes": [], "account": None},
        ]

    async def start(self) -> None:
        self.server = await asyncio.start_unix_server(self._handle, path=str(self.socket_path))

    async def stop(self) -> None:
        for w in list(self.clients):
            w.close()
        self.clients.clear()
        if self.server is not None:
            self.server.close()
            await self.server.wait_closed()

    async def push_event(self, seq: int, kind: str, data: dict[str, Any]) -> None:
        frame = {
            "jsonrpc": "2.0",
            "method": "event",
            "params": {
                "seq": seq,
                "ts": "2026-12-12T12:00:00Z",
                "kind": kind,
                "data": data,
            },
        }
        raw = (json.dumps(frame) + "\n").encode("utf-8")
        for w in list(self.clients):
            if not w.is_closing():
                w.write(raw)
                await w.drain()

    async def _handle(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        self.clients.append(writer)
        try:
            while True:
                line = await reader.readline()
                if not line:
                    break
                req = json.loads(line.decode("utf-8"))
                self.received_requests.append(req)
                req_id = req["id"]
                method = req["method"]
                params = req.get("params") or {}

                if method == "session.hello":
                    if self.expected_token and params.get("token") != self.expected_token:
                        await self._send_err(writer, req_id, UNAUTHORIZED, "invalid bearer token")
                        continue
                    await self._send_ok(
                        writer,
                        req_id,
                        {
                            "server_version": "0.1.0",
                            "protocol_version": PROTOCOL_VERSION,
                            "session_id": "sess-1",
                            "last_seq": 0,
                        },
                    )
                elif method == "session.ping":
                    await self._send_ok(writer, req_id, {"ts": "2026-12-12T12:00:00Z"})
                elif method == "session.detach":
                    await self._send_ok(writer, req_id, {"detached": True})
                    break
                elif method == "daemon.shutdown":
                    await self._send_err(writer, req_id, FORBIDDEN, "not permitted")
                elif method == "channel.names":
                    await self._send_ok(
                        writer,
                        req_id,
                        {
                            "network": params["network"],
                            "channel": params["channel"],
                            "members": self.members,
                        },
                    )
                elif method in ("message.send", "message.notice", "message.action"):
                    await self._send_ok(writer, req_id, {"msgid": None})
                elif method in ("channel.kick", "channel.invite", "channel.mode"):
                    await self._send_ok(writer, req_id, {"ok": True})
                else:
                    await self._send_ok(writer, req_id, {"ok": True})
        finally:
            if writer in self.clients:
                self.clients.remove(writer)
            writer.close()

    @staticmethod
    async def _send_ok(writer: asyncio.StreamWriter, req_id: Any, result: Any) -> None:
        frame = {"jsonrpc": "2.0", "id": req_id, "result": result}
        writer.write((json.dumps(frame) + "\n").encode("utf-8"))
        await writer.drain()

    @staticmethod
    async def _send_err(
        writer: asyncio.StreamWriter, req_id: Any, code: int, message: str
    ) -> None:
        frame = {"jsonrpc": "2.0", "id": req_id, "error": {"code": code, "message": message}}
        writer.write((json.dumps(frame) + "\n").encode("utf-8"))
        await writer.drain()


class TestCrustySdk(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.sock = Path(self._tmp.name) / "crustyd.sock"
        self.daemon = _MockIpcDaemon(self.sock, expected_token="bot-token")
        await self.daemon.start()

    async def asyncTearDown(self) -> None:
        await self.daemon.stop()
        self._tmp.cleanup()

    def test_event_envelope_parsing_and_unknown_fallback(self) -> None:
        env = EventEnvelope.from_dict(
            {
                "seq": 7,
                "ts": "2026-12-12T12:00:00Z",
                "kind": "message.received",
                "data": {
                    "network": "libera",
                    "target": "#rust",
                    "sender": "alice",
                    "sender_mask": "alice!u@example.org",
                    "account": "alice_acct",
                    "kind": "privmsg",
                    "text": "hello",
                    "is_highlight": False,
                    "is_echo": False,
                },
            }
        )
        assert isinstance(env.event, MessageReceivedEvent)
        self.assertEqual(env.event.sender_mask, "alice!u@example.org")
        self.assertEqual(env.event.account, "alice_acct")

        joined = EventEnvelope.from_dict(
            {
                "seq": 8,
                "ts": "2026-12-12T12:00:01Z",
                "kind": "channel.joined",
                "data": {
                    "network": "libera",
                    "channel": "#rust",
                    "nick": "bob",
                    "sender_mask": "bob!b@host",
                    "account": "bob_acct",
                    "is_self": False,
                },
            }
        )
        assert isinstance(joined.event, ChannelJoinedEvent)
        self.assertEqual(joined.event.account, "bob_acct")

        lag = EventEnvelope.from_dict(
            {
                "seq": 9,
                "ts": "2026-12-12T12:00:02Z",
                "kind": "stream.lagged",
                "data": {"dropped_count": 12},
            }
        )
        assert isinstance(lag.event, StreamLaggedEvent)
        self.assertEqual(lag.event.dropped_count, 12)

        future_ev = EventEnvelope.from_dict(
            {
                "seq": 10,
                "ts": "2026-12-12T12:00:03Z",
                "kind": "future.extension",
                "data": {"foo": "bar"},
            }
        )
        assert isinstance(future_ev.event, UnknownEvent)
        self.assertEqual(future_ev.event.kind, "future.extension")

    async def test_client_auth_forbidden_and_concurrent_rpcs(self) -> None:
        bad = CrustyClient(self.sock, token="wrong")
        with self.assertRaises(UnauthorizedError):
            await bad.connect()

        sub = SubscriptionFilter(
            networks=["libera"],
            event_kinds=["message.received"],
            targets=["#rust"],
            ignore_echo=True,
        )
        async with CrustyClient(self.sock, token="bot-token", subscriptions=sub) as client:
            assert client.session is not None
            self.assertEqual(client.session.protocol_version, PROTOCOL_VERSION)

            # Verify subscription filter serialized properly
            hello_req = self.daemon.received_requests[-1]
            self.assertEqual(hello_req["params"]["subscriptions"]["targets"], ["#rust"])
            self.assertTrue(hello_req["params"]["subscriptions"]["ignore_echo"])

            # Concurrent RPC multiplexing
            pings = await asyncio.gather(client.ping(), client.ping(), client.ping())
            self.assertEqual(len(pings), 3)

            # Forbidden error maps to ForbiddenError
            with self.assertRaises(ForbiddenError):
                await client.daemon_shutdown()

    async def test_bot_commands_matchers_guards_timers_and_isolation(self) -> None:
        bot = Bot(
            name="unit-bot",
            endpoint=self.sock,
            token="bot-token",
            prefixes=("!",),
            ignore_echo=True,
            reconnect=False,
        )

        connected_ev = asyncio.Event()
        handled_reply = asyncio.Event()
        handled_kick = asyncio.Event()
        handled_match = asyncio.Event()
        timer_fired = asyncio.Event()
        denied_calls: list[str] = []

        @bot.on("connected")
        async def _on_conn(_ctx: Context) -> None:
            connected_ev.set()

        @bot.command("ping", help="Respond with pong")
        async def _cmd_ping(ctx: Context) -> None:
            await ctx.reply(f"pong {' '.join(ctx.args)}")
            handled_reply.set()

        @bot.command("boom")
        async def _cmd_boom(_ctx: Context) -> None:
            raise RuntimeError("simulated handler crash")

        @bot.command("kick")
        @require_account("alice_acct")
        @require_mask("*!*@example.org")
        @require_channel_prefix("@")
        async def _cmd_kick(ctx: Context) -> None:
            denied_calls.append(ctx.sender or "")
            await ctx.kick(ctx.args[0], reason=" ".join(ctx.args[1:]))
            handled_kick.set()

        @bot.match(r"ticket#(\d+)")
        async def _on_ticket(ctx: Context) -> None:
            assert ctx.match is not None
            await ctx.notice(f"Ticket {ctx.match.group(1)}")
            handled_match.set()

        @bot.every(0.05, run_immediately=True)
        async def _tick(b: Bot) -> None:
            await b.client.ping()
            timer_fired.set()

        run_task = asyncio.create_task(bot.start())
        await asyncio.wait_for(connected_ev.wait(), timeout=3.0)
        await asyncio.wait_for(timer_fired.wait(), timeout=3.0)

        # Echo message must be ignored by Bot
        await self.daemon.push_event(
            1,
            "message.received",
            {
                "network": "libera",
                "target": "#rust",
                "sender": "unit-bot",
                "kind": "privmsg",
                "text": "!ping ignored",
                "is_highlight": False,
                "is_echo": True,
            },
        )

        # Crashing handler must NOT kill subsequent commands
        await self.daemon.push_event(
            2,
            "message.received",
            {
                "network": "libera",
                "target": "#rust",
                "sender": "bob",
                "kind": "privmsg",
                "text": "!boom",
                "is_highlight": False,
                "is_echo": False,
            },
        )

        # Normal command with quoted args + regex trigger
        await self.daemon.push_event(
            3,
            "message.received",
            {
                "network": "libera",
                "target": "#rust",
                "sender": "bob",
                "kind": "privmsg",
                "text": '!ping "hello world"',
                "is_highlight": False,
                "is_echo": False,
            },
        )
        await asyncio.wait_for(handled_reply.wait(), timeout=3.0)

        await self.daemon.push_event(
            4,
            "message.received",
            {
                "network": "libera",
                "target": "#rust",
                "sender": "bob",
                "kind": "privmsg",
                "text": "check ticket#42 please",
                "is_highlight": False,
                "is_echo": False,
            },
        )
        await asyncio.wait_for(handled_match.wait(), timeout=3.0)

        # Unauthorized user (bob) must be blocked by guards on !kick
        await self.daemon.push_event(
            5,
            "message.received",
            {
                "network": "libera",
                "target": "#rust",
                "sender": "bob",
                "sender_mask": "bob!b@untrusted.net",
                "account": "bob_acct",
                "kind": "privmsg",
                "text": "!kick troll bad",
                "is_highlight": False,
                "is_echo": False,
            },
        )

        # Authorized user (alice: account + mask + channel @ op) passes all guards
        await self.daemon.push_event(
            6,
            "message.received",
            {
                "network": "libera",
                "target": "#rust",
                "sender": "alice",
                "sender_mask": "alice!u@example.org",
                "account": "alice_acct",
                "kind": "privmsg",
                "text": "!kick troll spam",
                "is_highlight": False,
                "is_echo": False,
            },
        )
        await asyncio.wait_for(handled_kick.wait(), timeout=3.0)

        await bot.stop()
        await asyncio.wait_for(run_task, timeout=3.0)

        self.assertEqual(denied_calls, ["alice"])
        sent_msgs = [
            r["params"]
            for r in self.daemon.received_requests
            if r["method"] == "message.send"
        ]
        self.assertEqual(
            sent_msgs,
            [{"network": "libera", "target": "#rust", "text": "pong hello world"}],
        )
        kicks = [
            r["params"]
            for r in self.daemon.received_requests
            if r["method"] == "channel.kick"
        ]
        self.assertEqual(
            kicks,
            [{"network": "libera", "channel": "#rust", "nick": "troll", "reason": "spam"}],
        )


if __name__ == "__main__":
    unittest.main()

"""Live end-to-end integration test: Python crusty-sdk <-> real static release crustyd <-> mock IRCd."""

from __future__ import annotations

import asyncio
import os
import tempfile
import unittest
from pathlib import Path

from crusty import (
    Bot,
    Context,
    CrustyClient,
    ForbiddenError,
    require_account,
    require_mask,
)

CRUSTYD_BIN = os.environ.get("CRUSTYD_BIN", "/usr/local/bin/crustyd")


class _MockTcpIrcd:
    """Tiny RFC 1459 / IRCv3 mock server over loopback TCP for live crustyd E2E."""

    def __init__(self) -> None:
        self.server: asyncio.AbstractServer | None = None
        self.port: int = 0
        self.client_writer: asyncio.StreamWriter | None = None
        self.joined = asyncio.Event()
        self.received_lines: list[str] = []
        self.line_event = asyncio.Event()

    async def start(self) -> None:
        self.server = await asyncio.start_server(self._handle, "127.0.0.1", 0)
        sock = self.server.sockets[0]
        self.port = int(sock.getsockname()[1])

    async def stop(self) -> None:
        if self.client_writer is not None:
            self.client_writer.close()
        if self.server is not None:
            self.server.close()
            await self.server.wait_closed()

    async def send_raw(self, line: str) -> None:
        assert self.client_writer is not None
        self.client_writer.write((line + "\r\n").encode("utf-8"))
        await self.client_writer.drain()

    async def wait_for_line(self, predicate, timeout: float = 5.0) -> str:
        deadline = asyncio.get_running_loop().time() + timeout
        while True:
            for line in self.received_lines:
                if predicate(line):
                    return line
            remaining = deadline - asyncio.get_running_loop().time()
            if remaining <= 0:
                raise AssertionError(
                    f"timed out waiting for IRC line; received: {self.received_lines!r}"
                )
            self.line_event.clear()
            try:
                await asyncio.wait_for(self.line_event.wait(), timeout=remaining)
            except asyncio.TimeoutError:
                pass

    async def _handle(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        self.client_writer = writer
        saw_nick = False
        saw_user = False
        saw_cap_end = False
        registered = False
        try:
            while True:
                raw = await reader.readline()
                if not raw:
                    break
                line = raw.decode("utf-8", errors="replace").rstrip("\r\n")
                self.received_lines.append(line)
                self.line_event.set()

                if line.startswith("CAP LS"):
                    await self.send_raw(":mock.ircd CAP * LS :account-tag extended-join")
                elif line.startswith("CAP REQ"):
                    caps = line.split(":", 1)[1] if ":" in line else ""
                    await self.send_raw(f":mock.ircd CAP * ACK :{caps}")
                elif line.startswith("CAP END"):
                    saw_cap_end = True
                elif line.startswith("NICK "):
                    saw_nick = True
                elif line.startswith("USER "):
                    saw_user = True
                elif line.startswith("JOIN "):
                    chan = line.split()[1]
                    await self.send_raw(f":crustybot!b@host JOIN {chan} botacct :Crusty Bot")
                    self.joined.set()

                if saw_nick and saw_user and saw_cap_end and not registered:
                    registered = True
                    await self.send_raw(":mock.ircd 001 crustybot :Welcome to MockIRCd")
        finally:
            writer.close()


@unittest.skipUnless(Path(CRUSTYD_BIN).is_file(), f"crustyd binary not found at {CRUSTYD_BIN}")
class TestLiveCrustydIntegration(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        root = Path(self._tmp.name)
        self.ircd = _MockTcpIrcd()
        await self.ircd.start()

        self.sock_path = root / "crustyd.sock"
        self.pid_path = root / "crustyd.pid"
        self.db_path = root / "live.db"
        self.bot_tok_path = root / "bot.token"
        self.bot_tok_path.write_text("live-bot-secret\n", encoding="utf-8")

        self.cfg_path = root / "daemon.toml"
        self.cfg_path.write_text(
            f"""
[ipc]
unix_socket = "{self.sock_path}"
allow_raw_commands = true

[[ipc.clients]]
name = "py-modbot"
token = {{ file = "{self.bot_tok_path}" }}
role = "bot"
networks = ["testnet"]
targets = ["#bots"]
allow_history = false
allow_raw = false

[storage]
db_path = "{self.db_path}"

[networks.testnet]
server = "127.0.0.1"
port = {self.ircd.port}
tls = false
nick = "crustybot"
auto_connect = true
channels = ["#bots"]
""",
            encoding="utf-8",
        )

        self.proc = await asyncio.create_subprocess_exec(
            CRUSTYD_BIN,
            "--config",
            str(self.cfg_path),
            "--socket",
            str(self.sock_path),
            "--pid-file",
            str(self.pid_path),
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )

        # Wait until crustyd creates the Unix socket and joins #bots
        for _ in range(100):
            if self.sock_path.exists():
                break
            await asyncio.sleep(0.05)
        self.assertTrue(self.sock_path.exists(), "crustyd did not bind Unix socket in time")
        await asyncio.wait_for(self.ircd.joined.wait(), timeout=5.0)

    async def asyncTearDown(self) -> None:
        try:
            async with CrustyClient(self.sock_path, client_name="test-admin") as admin:
                await admin.daemon_shutdown()
        except Exception:
            if self.proc.returncode is None:
                self.proc.terminate()
        try:
            await asyncio.wait_for(self.proc.wait(), timeout=5.0)
        except asyncio.TimeoutError:
            self.proc.kill()
            await self.proc.wait()
        await self.ircd.stop()
        self._tmp.cleanup()

    async def test_python_bot_end_to_end_with_scoped_token(self) -> None:
        bot = Bot(
            name="py-modbot",
            endpoint=self.sock_path,
            token="live-bot-secret",
            prefixes=("!",),
            ignore_echo=True,
            reconnect=False,
        )

        connected = asyncio.Event()
        pong_done = asyncio.Event()
        kick_done = asyncio.Event()

        @bot.on("connected")
        async def _on_conn(ctx: Context) -> None:
            # Verify scoped role enforces ForbiddenError on daemon.shutdown & disallowed channel
            with self.assertRaises(ForbiddenError):
                await ctx.client.daemon_shutdown()
            with self.assertRaises(ForbiddenError):
                await ctx.client.send_message("testnet", "#secret", "nope")
            connected.set()

        @bot.command("ping")
        async def _ping(ctx: Context) -> None:
            await ctx.reply(f"pong from python ({ctx.account})")
            pong_done.set()

        @bot.command("kick")
        @require_account("alice_acct")
        @require_mask("*!*@trusted.org")
        async def _kick(ctx: Context) -> None:
            await ctx.kick(ctx.args[0], reason=" ".join(ctx.args[1:]))
            kick_done.set()

        bot_task = asyncio.create_task(bot.start())
        await asyncio.wait_for(connected.wait(), timeout=5.0)

        # Push disallowed channel message (crustyd must filter it out before reaching Python)
        await self.ircd.send_raw("@account=eve_acct :eve!e@host PRIVMSG #secret :!ping")

        # Push allowed channel messages with IRCv3 account-tag + full hostmask
        await self.ircd.send_raw(
            "@account=alice_acct :alice!u@trusted.org PRIVMSG #bots :!ping"
        )
        await asyncio.wait_for(pong_done.wait(), timeout=5.0)

        await self.ircd.send_raw(
            "@account=alice_acct :alice!u@trusted.org PRIVMSG #bots :!kick troll stop spamming"
        )
        await asyncio.wait_for(kick_done.wait(), timeout=5.0)

        # Verify actual IRC wire commands delivered by crustyd to mock IRCd
        privmsg_line = await self.ircd.wait_for_line(
            lambda l: l.startswith("PRIVMSG #bots :pong from python (alice_acct)")
        )
        self.assertIn("pong from python (alice_acct)", privmsg_line)

        kick_line = await self.ircd.wait_for_line(
            lambda l: l.startswith("KICK #bots troll :stop spamming")
        )
        self.assertEqual(kick_line, "KICK #bots troll :stop spamming")

        await bot.stop()
        await asyncio.wait_for(bot_task, timeout=5.0)


if __name__ == "__main__":
    unittest.main()

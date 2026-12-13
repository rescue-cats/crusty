"""Layer 2: Ergonomic decorator-driven Bot framework built on CrustyClient."""

from __future__ import annotations

import asyncio
import logging
import random
import re
import shlex
import signal
import ssl
from collections.abc import Awaitable, Callable, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from .client import CrustyClient
from .errors import TransportError, UnauthorizedError, VersionMismatchError
from .types import (
    DEFAULT_MAX_FRAME_LEN,
    ChannelJoinedEvent,
    ChannelKickedEvent,
    ChannelPartedEvent,
    EventEnvelope,
    IpcEvent,
    MessageReceivedEvent,
    SubscriptionFilter,
)

logger = logging.getLogger("crusty.bot")

ContextHandler = Callable[["Context"], Awaitable[Any]]
TimerHandler = Callable[["Bot"], Awaitable[Any]]


@dataclass(slots=True)
class Context:
    """Invocation context passed to @bot.on, @bot.command, and @bot.match handlers."""

    bot: Bot
    client: CrustyClient
    envelope: EventEnvelope | None = None
    event: IpcEvent | None = None
    command: str | None = None
    args: list[str] = field(default_factory=list)
    raw_args: str = ""
    match: re.Match[str] | None = None

    @property
    def network(self) -> str | None:
        return getattr(self.event, "network", None)

    @property
    def target(self) -> str | None:
        if self.event is None:
            return None
        if hasattr(self.event, "target"):
            return getattr(self.event, "target")
        if hasattr(self.event, "channel"):
            return getattr(self.event, "channel")
        return None

    @property
    def sender(self) -> str | None:
        if isinstance(self.event, MessageReceivedEvent):
            return self.event.sender
        if isinstance(self.event, (ChannelJoinedEvent, ChannelPartedEvent)):
            return self.event.nick
        if isinstance(self.event, ChannelKickedEvent):
            return self.event.by
        return getattr(self.event, "nick", None)

    @property
    def sender_mask(self) -> str | None:
        return getattr(self.event, "sender_mask", None)

    @property
    def account(self) -> str | None:
        return getattr(self.event, "account", None)

    @property
    def text(self) -> str | None:
        return getattr(self.event, "text", None)

    @property
    def is_echo(self) -> bool:
        return bool(getattr(self.event, "is_echo", False))

    @property
    def is_highlight(self) -> bool:
        return bool(getattr(self.event, "is_highlight", False))

    async def reply(self, text: str) -> str | None:
        """Send a PRIVMSG back to the originating channel or query target."""
        if not self.network or not self.target:
            raise ValueError("cannot reply: event has no network or target")
        return await self.client.send_message(self.network, self.target, text)

    async def notice(self, text: str, *, target: str | None = None) -> str | None:
        """Send a NOTICE to `target` (defaults to the originating target)."""
        dest = target or self.target
        if not self.network or not dest:
            raise ValueError("cannot send notice: event has no network or target")
        return await self.client.send_notice(self.network, dest, text)

    async def action(self, text: str) -> str | None:
        """Send a CTCP ACTION (/me) to the originating target."""
        if not self.network or not self.target:
            raise ValueError("cannot send action: event has no network or target")
        return await self.client.send_action(self.network, self.target, text)

    async def kick(self, nick: str, reason: str | None = None) -> None:
        """Kick `nick` from the originating channel."""
        if not self.network or not self.target:
            raise ValueError("cannot kick: event has no network or channel")
        await self.client.channel_kick(self.network, self.target, nick, reason=reason)

    async def invite(self, nick: str) -> None:
        """Invite `nick` to the originating channel."""
        if not self.network or not self.target:
            raise ValueError("cannot invite: event has no network or channel")
        await self.client.channel_invite(self.network, self.target, nick)

    async def mode(self, *modes: str) -> None:
        """Apply channel modes on the originating channel."""
        if not self.network or not self.target:
            raise ValueError("cannot set mode: event has no network or channel")
        await self.client.channel_mode(self.network, self.target, modes)


@dataclass(slots=True)
class _CommandSpec:
    name: str
    handler: ContextHandler
    help_text: str
    prefixes: tuple[str, ...] | None


@dataclass(slots=True)
class _MatchSpec:
    pattern: re.Pattern[str]
    handler: ContextHandler


@dataclass(slots=True)
class _TimerSpec:
    seconds: float
    handler: TimerHandler
    run_immediately: bool


class Bot:
    """Ergonomic async IRC bot built on top of CrustyClient."""

    def __init__(
        self,
        name: str = "crusty-bot",
        *,
        endpoint: str | Path | None = None,
        token: str | None = None,
        prefixes: Sequence[str] = ("!",),
        networks: Sequence[str] | None = None,
        targets: Sequence[str] | None = None,
        ignore_echo: bool = True,
        help_command: bool = True,
        reconnect: bool = True,
        reconnect_min_delay: float = 1.0,
        reconnect_max_delay: float = 30.0,
        max_frame_len: int = DEFAULT_MAX_FRAME_LEN,
        ssl_context: ssl.SSLContext | None = None,
        tls_ca_file: str | Path | None = None,
        tls_insecure_skip_verify: bool = False,
    ) -> None:
        self.name = name
        self.endpoint = endpoint
        self.token = token
        self.prefixes = tuple(prefixes)
        self.networks = list(networks) if networks is not None else None
        self.targets = list(targets) if targets is not None else None
        self.ignore_echo = ignore_echo
        self.reconnect = reconnect
        self.reconnect_min_delay = max(0.05, reconnect_min_delay)
        self.reconnect_max_delay = max(self.reconnect_min_delay, reconnect_max_delay)
        self.max_frame_len = max_frame_len
        self._ssl_context = ssl_context
        self._tls_ca_file = tls_ca_file
        self._tls_insecure_skip_verify = tls_insecure_skip_verify

        self._event_handlers: dict[str, list[ContextHandler]] = {}
        self._commands: dict[str, _CommandSpec] = {}
        self._command_order: list[_CommandSpec] = []
        self._matchers: list[_MatchSpec] = []
        self._timers: list[_TimerSpec] = []
        self._active_tasks: set[asyncio.Task[Any]] = set()
        self._stop_event = asyncio.Event()
        self._client: CrustyClient | None = None

        if help_command:
            self.command("help", help="List available commands")(self._default_help_handler)

    @property
    def client(self) -> CrustyClient:
        """Currently active CrustyClient (raises RuntimeError if not connected)."""
        if self._client is None:
            raise RuntimeError("Bot is not currently connected")
        return self._client

    def on(self, event_kind: str) -> Callable[[ContextHandler], ContextHandler]:
        """Register an async handler for an IPC event kind (or '*', 'connected', 'disconnected')."""

        def decorator(fn: ContextHandler) -> ContextHandler:
            self._event_handlers.setdefault(event_kind, []).append(fn)
            return fn

        return decorator

    def command(
        self,
        name: str,
        *,
        aliases: Sequence[str] = (),
        help: str = "",
        prefixes: Sequence[str] | None = None,
    ) -> Callable[[ContextHandler], ContextHandler]:
        """Register an async prefixed command handler (e.g. `@bot.command('ping')`)."""
        canonical = name.lower()
        cmd_prefixes = tuple(prefixes) if prefixes is not None else None

        def decorator(fn: ContextHandler) -> ContextHandler:
            spec = _CommandSpec(
                name=canonical,
                handler=fn,
                help_text=help,
                prefixes=cmd_prefixes,
            )
            self._commands[canonical] = spec
            self._command_order = [c for c in self._command_order if c.name != canonical]
            self._command_order.append(spec)
            for alias in aliases:
                self._commands[alias.lower()] = spec
            return fn

        return decorator

    def match(
        self,
        pattern: str | re.Pattern[str],
        *,
        flags: int = 0,
    ) -> Callable[[ContextHandler], ContextHandler]:
        """Register an async regex matcher on incoming message.received text."""
        compiled = pattern if isinstance(pattern, re.Pattern) else re.compile(pattern, flags)

        def decorator(fn: ContextHandler) -> ContextHandler:
            self._matchers.append(_MatchSpec(pattern=compiled, handler=fn))
            return fn

        return decorator

    def every(
        self,
        seconds: float,
        *,
        run_immediately: bool = False,
    ) -> Callable[[TimerHandler], TimerHandler]:
        """Register a periodic async task that runs every `seconds` while connected."""
        if seconds <= 0:
            raise ValueError("every(seconds=...) requires a positive interval")

        def decorator(fn: TimerHandler) -> TimerHandler:
            self._timers.append(
                _TimerSpec(seconds=seconds, handler=fn, run_immediately=run_immediately)
            )
            return fn

        return decorator

    def build_subscription_filter(self) -> SubscriptionFilter:
        """Compute the minimal server-side SubscriptionFilter for registered handlers."""
        explicit_kinds = {
            k for k in self._event_handlers if k not in ("*", "connected", "disconnected")
        }
        if self._commands or self._matchers:
            explicit_kinds.add("message.received")

        event_kinds: list[str] | None
        if "*" in self._event_handlers or not explicit_kinds:
            event_kinds = None
        else:
            event_kinds = sorted(explicit_kinds)

        return SubscriptionFilter(
            networks=self.networks,
            event_kinds=event_kinds,
            targets=self.targets,
            ignore_echo=self.ignore_echo,
        )

    async def start(self) -> None:
        """Connect to crustyd and run the event dispatch loop until `stop()` is called."""
        self._stop_event.clear()
        delay = self.reconnect_min_delay

        while not self._stop_event.is_set():
            client = CrustyClient(
                endpoint=self.endpoint,
                client_name=self.name,
                token=self.token,
                subscriptions=self.build_subscription_filter(),
                max_frame_len=self.max_frame_len,
                ssl_context=self._ssl_context,
                tls_ca_file=self._tls_ca_file,
                tls_insecure_skip_verify=self._tls_insecure_skip_verify,
            )
            self._client = client
            timer_tasks: list[asyncio.Task[None]] = []
            try:
                await client.connect()
                delay = self.reconnect_min_delay
                await self._dispatch_lifecycle("connected", client)

                for spec in self._timers:
                    timer_tasks.append(
                        asyncio.create_task(
                            self._run_timer(spec),
                            name=f"crusty-timer-{spec.handler.__name__}",
                        )
                    )

                stop_waiter = asyncio.create_task(self._stop_event.wait())
                try:
                    event_iter = client.events().__aiter__()
                    while not self._stop_event.is_set():
                        next_ev = asyncio.create_task(event_iter.__anext__())
                        done, _ = await asyncio.wait(
                            {next_ev, stop_waiter},
                            return_when=asyncio.FIRST_COMPLETED,
                        )
                        if stop_waiter in done:
                            next_ev.cancel()
                            try:
                                await next_ev
                            except (asyncio.CancelledError, StopAsyncIteration):
                                pass
                            break
                        try:
                            envelope = next_ev.result()
                        except StopAsyncIteration:
                            break
                        self._dispatch_envelope(client, envelope)
                finally:
                    stop_waiter.cancel()
                    try:
                        await stop_waiter
                    except asyncio.CancelledError:
                        pass

                await self._dispatch_lifecycle("disconnected", client)
            except (UnauthorizedError, VersionMismatchError):
                # Fatal auth/protocol errors should surface immediately rather than retry forever.
                raise
            except TransportError as exc:
                if not self.reconnect or self._stop_event.is_set():
                    raise
                logger.warning("IPC connection lost (%s); reconnecting in %.1fs", exc, delay)
            finally:
                for task in timer_tasks:
                    task.cancel()
                if timer_tasks:
                    await asyncio.gather(*timer_tasks, return_exceptions=True)
                await client.close()
                if self._client is client:
                    self._client = None

            if not self.reconnect or self._stop_event.is_set():
                break

            jitter = random.uniform(0.0, delay * 0.25)
            try:
                await asyncio.wait_for(self._stop_event.wait(), timeout=delay + jitter)
            except asyncio.TimeoutError:
                pass
            delay = min(delay * 2.0, self.reconnect_max_delay)

        if self._active_tasks:
            await asyncio.gather(*list(self._active_tasks), return_exceptions=True)

    async def stop(self) -> None:
        """Signal the bot loop to disconnect and shut down cleanly."""
        self._stop_event.set()
        if self._client is not None:
            await self._client.close()

    def run(self) -> None:
        """Blocking convenience entrypoint with SIGINT/SIGTERM handling."""

        async def _runner() -> None:
            loop = asyncio.get_running_loop()
            for sig in (signal.SIGINT, signal.SIGTERM):
                try:
                    loop.add_signal_handler(sig, lambda: asyncio.create_task(self.stop()))
                except NotImplementedError:
                    pass
            await self.start()

        try:
            asyncio.run(_runner())
        except KeyboardInterrupt:
            pass

    def _dispatch_envelope(self, client: CrustyClient, envelope: EventEnvelope) -> None:
        ev = envelope.event
        if self.ignore_echo and isinstance(ev, MessageReceivedEvent) and ev.is_echo:
            return

        # 1. Exact kind + wildcard handlers
        for kind_key in (envelope.kind, "*"):
            for handler in self._event_handlers.get(kind_key, ()):
                ctx = Context(bot=self, client=client, envelope=envelope, event=ev)
                self._spawn_handler(handler, ctx)

        # 2. Commands & regex matchers on message.received
        if isinstance(ev, MessageReceivedEvent):
            self._dispatch_message_triggers(client, envelope, ev)

    def _dispatch_message_triggers(
        self,
        client: CrustyClient,
        envelope: EventEnvelope,
        ev: MessageReceivedEvent,
    ) -> None:
        text = ev.text
        stripped = text.strip()

        if stripped and self._commands:
            matched_cmd = self._parse_command(stripped)
            if matched_cmd is not None:
                spec, args, raw_args = matched_cmd
                ctx = Context(
                    bot=self,
                    client=client,
                    envelope=envelope,
                    event=ev,
                    command=spec.name,
                    args=args,
                    raw_args=raw_args,
                )
                self._spawn_handler(spec.handler, ctx)

        for matcher in self._matchers:
            m = matcher.pattern.search(text)
            if m is not None:
                ctx = Context(
                    bot=self,
                    client=client,
                    envelope=envelope,
                    event=ev,
                    match=m,
                )
                self._spawn_handler(matcher.handler, ctx)

    def _parse_command(self, text: str) -> tuple[_CommandSpec, list[str], str] | None:
        # Check command-specific prefixes first, then bot default prefixes.
        for name, spec in self._commands.items():
            prefixes = spec.prefixes if spec.prefixes is not None else self.prefixes
            for prefix in prefixes:
                if not text.startswith(prefix):
                    continue
                body = text[len(prefix) :]
                if not body:
                    continue
                parts = body.split(None, 1)
                head = parts[0].lower()
                if head != name:
                    continue
                raw_args = parts[1].strip() if len(parts) > 1 else ""
                args = _split_args(raw_args)
                return spec, args, raw_args
        return None

    async def _dispatch_lifecycle(self, kind: str, client: CrustyClient) -> None:
        for handler in self._event_handlers.get(kind, ()):
            ctx = Context(bot=self, client=client)
            try:
                await handler(ctx)
            except Exception:
                logger.exception("Unhandled exception in '%s' lifecycle handler", kind)

    def _spawn_handler(self, handler: ContextHandler, ctx: Context) -> None:
        async def _guarded() -> None:
            try:
                await handler(ctx)
            except Exception:
                logger.exception(
                    "Unhandled exception in handler %s",
                    getattr(handler, "__name__", repr(handler)),
                )

        task = asyncio.create_task(_guarded())
        self._active_tasks.add(task)
        task.add_done_callback(self._active_tasks.discard)

    async def _run_timer(self, spec: _TimerSpec) -> None:
        if spec.run_immediately:
            try:
                await spec.handler(self)
            except Exception:
                logger.exception("Unhandled exception in timer %s", spec.handler.__name__)

        while not self._stop_event.is_set():
            await asyncio.sleep(spec.seconds)
            if self._stop_event.is_set():
                break
            try:
                await spec.handler(self)
            except Exception:
                logger.exception("Unhandled exception in timer %s", spec.handler.__name__)

    async def _default_help_handler(self, ctx: Context) -> None:
        prefix = self.prefixes[0] if self.prefixes else "!"
        lines = []
        for spec in self._command_order:
            desc = f" — {spec.help_text}" if spec.help_text else ""
            lines.append(f"{prefix}{spec.name}{desc}")
        if lines:
            await ctx.reply("Commands: " + " | ".join(lines))


def _split_args(raw_args: str) -> list[str]:
    if not raw_args:
        return []
    try:
        return shlex.split(raw_args)
    except ValueError:
        return raw_args.split()

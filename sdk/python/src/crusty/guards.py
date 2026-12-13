"""Composable authorization guard decorators for Bot command and event handlers."""

from __future__ import annotations

import fnmatch
import functools
from collections.abc import Awaitable, Callable
from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    from .bot import Context

Handler = Callable[["Context"], Awaitable[Any]]


def require_account(
    *accounts: str,
    case_sensitive: bool = False,
    on_deny: str | None = None,
) -> Callable[[Handler], Handler]:
    """Allow handler execution only if the sender's IRCv3 account matches one of `accounts`."""
    allowed = set(accounts) if case_sensitive else {a.lower() for a in accounts}

    def decorator(fn: Handler) -> Handler:
        @functools.wraps(fn)
        async def wrapper(ctx: Context) -> Any:
            acct = ctx.account
            matched = acct is not None and (
                (acct in allowed) if case_sensitive else (acct.lower() in allowed)
            )
            if not matched:
                if on_deny is not None and ctx.network and ctx.sender:
                    await ctx.notice(on_deny, target=ctx.sender)
                return None
            return await fn(ctx)

        return wrapper

    return decorator


def require_mask(
    *patterns: str,
    case_sensitive: bool = False,
    on_deny: str | None = None,
) -> Callable[[Handler], Handler]:
    """Allow handler execution only if `ctx.sender_mask` matches one of the IRC glob patterns."""
    norm_patterns = tuple(patterns if case_sensitive else (p.lower() for p in patterns))

    def decorator(fn: Handler) -> Handler:
        @functools.wraps(fn)
        async def wrapper(ctx: Context) -> Any:
            mask = ctx.sender_mask
            if mask is None:
                matched = False
            else:
                candidate = mask if case_sensitive else mask.lower()
                matched = any(fnmatch.fnmatchcase(candidate, pat) for pat in norm_patterns)
            if not matched:
                if on_deny is not None and ctx.network and ctx.sender:
                    await ctx.notice(on_deny, target=ctx.sender)
                return None
            return await fn(ctx)

        return wrapper

    return decorator


def require_channel_prefix(
    *prefixes: str,
    on_deny: str | None = None,
) -> Callable[[Handler], Handler]:
    """Allow handler execution only if the sender holds one of `prefixes` (e.g. '@', '~') in the channel."""
    required = set(prefixes)

    def decorator(fn: Handler) -> Handler:
        @functools.wraps(fn)
        async def wrapper(ctx: Context) -> Any:
            if not ctx.network or not ctx.target or not ctx.sender:
                return None
            members = await ctx.client.channel_names(ctx.network, ctx.target)
            sender_lower = ctx.sender.lower()
            matched = any(
                m.nick.lower() == sender_lower and bool(required.intersection(m.prefixes))
                for m in members
            )
            if not matched:
                if on_deny is not None:
                    await ctx.notice(on_deny, target=ctx.sender)
                return None
            return await fn(ctx)

        return wrapper

    return decorator

"""Example Crusty bot showcasing commands, regex triggers, timers, and auth guards.

Run against a local or remote crustyd:
    CRUSTY_SOCKET=/run/user/1000/crusty/crustyd.sock \
    CRUSTY_IPC_TOKEN=my-bot-token \
    python examples/echo_and_mod_bot.py
"""

from __future__ import annotations

import logging

from crusty import Bot, Context, require_account, require_channel_prefix

logging.basicConfig(level=logging.INFO, format="%(asctime)s %(levelname)s %(name)s: %(message)s")

bot = Bot(
    name="example-mod-bot",
    prefixes=("!",),
    ignore_echo=True,
)


@bot.on("connected")
async def on_connected(ctx: Context) -> None:
    networks = await ctx.client.network_list()
    logging.info("Connected to crustyd (%d networks visible)", len(networks))


@bot.command("ping", help="Check if the bot is alive")
async def cmd_ping(ctx: Context) -> None:
    await ctx.reply(f"{ctx.sender}: pong!")


@bot.command("kick", help="Kick a user (channel ops or trusted account only)")
@require_account("admin_acct")
@require_channel_prefix("@", "~", "&")
async def cmd_kick(ctx: Context) -> None:
    if not ctx.args:
        await ctx.notice("Usage: !kick <nick> [reason]", target=ctx.sender)
        return
    target_nick = ctx.args[0]
    reason = " ".join(ctx.args[1:]) or "Requested by operator"
    await ctx.kick(target_nick, reason=reason)


@bot.match(r"\bISSUE-(\d+)\b")
async def on_issue_ref(ctx: Context) -> None:
    assert ctx.match is not None
    issue_num = ctx.match.group(1)
    await ctx.reply(f"https://github.com/rescue-cats/crusty/issues/{issue_num}")


@bot.every(300)
async def heartbeat(b: Bot) -> None:
    ts = await b.client.ping()
    logging.debug("Daemon keepalive ok (%s)", ts)


if __name__ == "__main__":
    bot.run()

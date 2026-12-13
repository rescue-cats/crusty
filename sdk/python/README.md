# `crusty-sdk` — Official Python 3 Bot SDK for Crusty

Zero-dependency `asyncio` Python SDK (`>=3.11`) for writing IRC bots and automation scripts over `crusty-ipc` `1.1` (Unix socket or TLS 1.3 TCP).

## Quick Example

```python
from crusty import Bot, Context, require_account

bot = Bot(name="greeter", prefixes=("!",))

@bot.command("ping", help="Check bot responsiveness")
async def ping(ctx: Context) -> None:
    await ctx.reply(f"{ctx.sender}: pong!")

@bot.command("kick", help="Kick a user (admins only)")
@require_account("alice_acct")
async def kick(ctx: Context) -> None:
    if ctx.args:
        await ctx.kick(ctx.args[0], reason=" ".join(ctx.args[1:]) or None)

if __name__ == "__main__":
    bot.run()
```

See [examples/echo_and_mod_bot.py](examples/echo_and_mod_bot.py) for regex matchers, periodic timers, and channel-prefix guards.

## Containerized Build, Test & Run

All testing and execution run inside Docker (`DOCKER_BUILDKIT=1`):

```sh
# 1. Run Python SDK unit tests
DOCKER_BUILDKIT=1 docker build --target test -f sdk/python/Dockerfile sdk/python

# 2. Build static release crustyd binary and run live Python SDK <-> crustyd integration tests
DOCKER_BUILDKIT=1 docker build --target artifacts -t crusty-artifacts:local .
DOCKER_BUILDKIT=1 docker build --target integration -f sdk/python/Dockerfile sdk/python

# 3. Build minimal non-root bot runtime image and run a bot script against crustyd's Unix socket
DOCKER_BUILDKIT=1 docker build --target runtime -t crusty-python-bot:local -f sdk/python/Dockerfile sdk/python
docker run --rm \
  -v /run/user/1000/crusty:/run/crusty \
  -v "$PWD/my_bot.py:/bot/my_bot.py:ro" \
  -e CRUSTY_SOCKET=/run/crusty/crustyd.sock \
  -e CRUSTY_IPC_TOKEN="$BOT_TOKEN" \
  crusty-python-bot:local /bot/my_bot.py
```

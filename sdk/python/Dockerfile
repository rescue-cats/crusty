# syntax=docker/dockerfile:1.7

ARG PYTHON_VERSION=3.12-alpine3.21
ARG CRUSTYD_ARTIFACT_IMAGE=crusty-artifacts:local

# ------------------------------------------------------------------------------
# Base Python runtime with zero-dependency crusty-sdk
# ------------------------------------------------------------------------------
FROM python:${PYTHON_VERSION} AS base
ENV PYTHONDONTWRITEBYTECODE=1 \
    PYTHONUNBUFFERED=1 \
    PYTHONPATH=/app/src
WORKDIR /app
COPY pyproject.toml README.md ./
COPY src ./src

# ------------------------------------------------------------------------------
# Fast offline unit test stage (stdlib unittest, zero third-party deps)
# ------------------------------------------------------------------------------
FROM base AS test
COPY tests ./tests
COPY examples ./examples
RUN set -eu; \
    python -m py_compile src/crusty/*.py examples/*.py tests/*.py; \
    python -m unittest discover -s tests -p "test_protocol_and_bot.py" -v

# ------------------------------------------------------------------------------
# Live integration stage: tests Python SDK against static release crustyd binary
# Build artifacts first:
#   DOCKER_BUILDKIT=1 docker build --target artifacts -t crusty-artifacts:local .
# Then run:
#   DOCKER_BUILDKIT=1 docker build --target integration -f sdk/python/Dockerfile sdk/python
# ------------------------------------------------------------------------------
FROM ${CRUSTYD_ARTIFACT_IMAGE} AS crustyd-artifacts

FROM test AS integration
COPY --from=crustyd-artifacts /crustyd /usr/local/bin/crustyd
ENV CRUSTYD_BIN=/usr/local/bin/crustyd
RUN set -eu; \
    python -m unittest discover -s tests -p "test_*.py" -v

# ------------------------------------------------------------------------------
# Minimal non-root runtime base image for user bots
# ------------------------------------------------------------------------------
FROM python:${PYTHON_VERSION} AS runtime
ENV PYTHONDONTWRITEBYTECODE=1 \
    PYTHONUNBUFFERED=1 \
    PYTHONPATH=/opt/crusty-sdk/src
RUN addgroup -S crusty && adduser -S -G crusty crusty
WORKDIR /bot
COPY --from=base /app/src /opt/crusty-sdk/src
USER crusty:crusty
ENTRYPOINT ["python"]

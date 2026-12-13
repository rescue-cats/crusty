"""Exception hierarchy and JSON-RPC 2.0 error codes for crusty-ipc."""

from __future__ import annotations

from typing import Any

# Standard JSON-RPC 2.0 error codes
PARSE_ERROR = -32700
INVALID_REQUEST = -32600
METHOD_NOT_FOUND = -32601
INVALID_PARAMS = -32602
INTERNAL_ERROR = -32603

# Crusty IPC domain error codes (docs/ipc-protocol.md)
UNAUTHORIZED = -32000
NETWORK_NOT_CONNECTED = -32001
RATE_LIMITED = -32002
STORAGE_ERROR = -32003
VERSION_MISMATCH = -32004
FORBIDDEN = -32005


class CrustyError(Exception):
    """Base error for all Crusty SDK failures."""


class TransportError(CrustyError):
    """Raised on socket/TLS framing, EOF, or connection failure."""


class RpcError(CrustyError):
    """Raised when crustyd returns a JSON-RPC 2.0 error response."""

    def __init__(self, code: int, message: str, data: Any = None) -> None:
        super().__init__(f"RPC error {code}: {message}")
        self.code = code
        self.message = message
        self.data = data


class UnauthorizedError(RpcError):
    """Error -32000: missing/invalid token or missing session.hello."""


class NetworkNotConnectedError(RpcError):
    """Error -32001: target network does not exist or is not connected."""


class RateLimitedError(RpcError):
    """Error -32002: outbound IRC queue is full / rate limited."""


class StorageError(RpcError):
    """Error -32003: daemon SQLite storage query failed."""


class VersionMismatchError(RpcError):
    """Error -32004: incompatible crusty-ipc MAJOR protocol version."""


class ForbiddenError(RpcError):
    """Error -32005: authenticated client is not permitted by its [[ipc.clients]] scope."""


_CODE_MAP: dict[int, type[RpcError]] = {
    UNAUTHORIZED: UnauthorizedError,
    NETWORK_NOT_CONNECTED: NetworkNotConnectedError,
    RATE_LIMITED: RateLimitedError,
    STORAGE_ERROR: StorageError,
    VERSION_MISMATCH: VersionMismatchError,
    FORBIDDEN: ForbiddenError,
}


def rpc_error_from_dict(payload: dict[str, Any]) -> RpcError:
    """Convert a JSON-RPC error object into the most specific RpcError subclass."""
    code = int(payload.get("code", INTERNAL_ERROR))
    message = str(payload.get("message", "unknown RPC error"))
    data = payload.get("data")
    cls = _CODE_MAP.get(code, RpcError)
    return cls(code=code, message=message, data=data)

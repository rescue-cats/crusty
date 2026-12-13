"""Typed dataclasses mirroring crusty-ipc 1.1 DTOs and push events."""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any

PROTOCOL_VERSION = "1.1"
JSONRPC_VERSION = "2.0"
DEFAULT_MAX_FRAME_LEN = 1024 * 1024


@dataclass(slots=True)
class SubscriptionFilter:
    """Optional server-side push event filter sent in session.hello / session.subscribe."""

    networks: list[str] | None = None
    event_kinds: list[str] | None = None
    targets: list[str] | None = None
    ignore_echo: bool = False

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {}
        if self.networks is not None:
            out["networks"] = list(self.networks)
        if self.event_kinds is not None:
            out["event_kinds"] = list(self.event_kinds)
        if self.targets is not None:
            out["targets"] = list(self.targets)
        if self.ignore_echo:
            out["ignore_echo"] = True
        return out


@dataclass(frozen=True, slots=True)
class SessionHelloResult:
    server_version: str
    protocol_version: str
    session_id: str
    last_seq: int

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> SessionHelloResult:
        return cls(
            server_version=str(data["server_version"]),
            protocol_version=str(data["protocol_version"]),
            session_id=str(data["session_id"]),
            last_seq=int(data["last_seq"]),
        )


@dataclass(frozen=True, slots=True)
class DaemonStatus:
    version: str
    protocol_version: str
    uptime_secs: int
    connected_networks: int
    active_ipc_sessions: int
    bouncer_enabled: bool

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> DaemonStatus:
        return cls(
            version=str(data["version"]),
            protocol_version=str(data["protocol_version"]),
            uptime_secs=int(data["uptime_secs"]),
            connected_networks=int(data["connected_networks"]),
            active_ipc_sessions=int(data["active_ipc_sessions"]),
            bouncer_enabled=bool(data["bouncer_enabled"]),
        )


@dataclass(frozen=True, slots=True)
class NetworkSummary:
    name: str
    phase: str
    nick: str
    server: str
    port: int
    tls: bool
    active_caps: tuple[str, ...]
    channels: tuple[str, ...]

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> NetworkSummary:
        return cls(
            name=str(data["name"]),
            phase=str(data["phase"]),
            nick=str(data["nick"]),
            server=str(data["server"]),
            port=int(data["port"]),
            tls=bool(data["tls"]),
            active_caps=tuple(data.get("active_caps", ())),
            channels=tuple(data.get("channels", ())),
        )


@dataclass(frozen=True, slots=True)
class ChannelMember:
    nick: str
    prefixes: tuple[str, ...] = ()
    account: str | None = None
    away: str | None = None

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> ChannelMember:
        return cls(
            nick=str(data["nick"]),
            prefixes=tuple(str(p) for p in data.get("prefixes", ())),
            account=data.get("account"),
            away=data.get("away"),
        )


@dataclass(frozen=True, slots=True)
class ChannelSummary:
    network: str
    name: str
    member_count: int
    modes: str
    topic: str | None = None

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> ChannelSummary:
        return cls(
            network=str(data["network"]),
            name=str(data["name"]),
            member_count=int(data["member_count"]),
            modes=str(data.get("modes", "")),
            topic=data.get("topic"),
        )


@dataclass(frozen=True, slots=True)
class HistoryMessage:
    id: int
    network: str
    target: str
    ts_ms: int
    kind: str
    body: str
    is_highlight: bool
    msgid: str | None = None
    sender_nick: str | None = None
    tags: dict[str, str | None] = field(default_factory=dict)

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> HistoryMessage:
        return cls(
            id=int(data["id"]),
            network=str(data["network"]),
            target=str(data["target"]),
            ts_ms=int(data["ts_ms"]),
            kind=str(data["kind"]),
            body=str(data["body"]),
            is_highlight=bool(data.get("is_highlight", False)),
            msgid=data.get("msgid"),
            sender_nick=data.get("sender_nick"),
            tags=dict(data.get("tags") or {}),
        )


@dataclass(frozen=True, slots=True)
class ReadMarker:
    network: str
    target: str
    last_read_ts_ms: int
    last_read_msg_id: int | None = None

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> ReadMarker:
        raw_id = data.get("last_read_msg_id")
        return cls(
            network=str(data["network"]),
            target=str(data["target"]),
            last_read_ts_ms=int(data["last_read_ts_ms"]),
            last_read_msg_id=int(raw_id) if raw_id is not None else None,
        )


# ---------------------------------------------------------------------------
# Push Event Dataclasses
# ---------------------------------------------------------------------------


@dataclass(frozen=True, slots=True)
class NetworkStateChangedEvent:
    network: str
    phase: str
    nick: str


@dataclass(frozen=True, slots=True)
class ChannelJoinedEvent:
    network: str
    channel: str
    nick: str
    is_self: bool
    sender_mask: str | None = None
    account: str | None = None


@dataclass(frozen=True, slots=True)
class ChannelPartedEvent:
    network: str
    channel: str
    nick: str
    is_self: bool
    reason: str | None = None
    sender_mask: str | None = None
    account: str | None = None


@dataclass(frozen=True, slots=True)
class ChannelKickedEvent:
    network: str
    channel: str
    nick: str
    is_self: bool
    by: str | None = None
    reason: str | None = None
    sender_mask: str | None = None
    account: str | None = None


@dataclass(frozen=True, slots=True)
class ChannelTopicEvent:
    network: str
    channel: str
    topic: str | None = None
    set_by: str | None = None


@dataclass(frozen=True, slots=True)
class ChannelModeEvent:
    network: str
    channel: str
    modes: tuple[str, ...] = ()


@dataclass(frozen=True, slots=True)
class ChannelNamesUpdatedEvent:
    network: str
    channel: str
    members: tuple[ChannelMember, ...] = ()


@dataclass(frozen=True, slots=True)
class MessageReceivedEvent:
    network: str
    target: str
    kind: str
    text: str
    is_highlight: bool
    is_echo: bool
    sender: str | None = None
    sender_mask: str | None = None
    account: str | None = None
    msgid: str | None = None
    server_time: str | None = None
    tags: dict[str, str | None] = field(default_factory=dict)


@dataclass(frozen=True, slots=True)
class UserNickEvent:
    network: str
    old_nick: str
    new_nick: str
    is_self: bool


@dataclass(frozen=True, slots=True)
class UserQuitEvent:
    network: str
    nick: str
    reason: str | None = None


@dataclass(frozen=True, slots=True)
class UserAwayEvent:
    network: str
    nick: str
    message: str | None = None


@dataclass(frozen=True, slots=True)
class UserAccountEvent:
    network: str
    nick: str
    account: str | None = None


@dataclass(frozen=True, slots=True)
class ReadMarkerUpdatedEvent:
    network: str
    target: str
    last_read_ts_ms: int
    last_read_msg_id: int | None = None


@dataclass(frozen=True, slots=True)
class ServerReplyEvent:
    network: str
    code: str
    text: str
    target: str | None = None


@dataclass(frozen=True, slots=True)
class StreamLaggedEvent:
    dropped_count: int


@dataclass(frozen=True, slots=True)
class UnknownEvent:
    """Forward-compatible fallback for unrecognized future minor-version event kinds."""

    kind: str
    data: dict[str, Any] = field(default_factory=dict)


IpcEvent = (
    NetworkStateChangedEvent
    | ChannelJoinedEvent
    | ChannelPartedEvent
    | ChannelKickedEvent
    | ChannelTopicEvent
    | ChannelModeEvent
    | ChannelNamesUpdatedEvent
    | MessageReceivedEvent
    | UserNickEvent
    | UserQuitEvent
    | UserAwayEvent
    | UserAccountEvent
    | ReadMarkerUpdatedEvent
    | ServerReplyEvent
    | StreamLaggedEvent
    | UnknownEvent
)


@dataclass(frozen=True, slots=True)
class EventEnvelope:
    """Normalized daemon -> client push event frame."""

    seq: int
    ts: str
    kind: str
    data: dict[str, Any]
    event: IpcEvent

    @classmethod
    def from_dict(cls, payload: dict[str, Any]) -> EventEnvelope:
        seq = int(payload.get("seq", 0))
        ts = str(payload.get("ts", ""))
        kind = str(payload.get("kind", ""))
        data = dict(payload.get("data") or {})
        event = _parse_event(kind, data)
        return cls(seq=seq, ts=ts, kind=kind, data=data, event=event)


def _parse_event(kind: str, data: dict[str, Any]) -> IpcEvent:
    if kind == "network.state_changed":
        return NetworkStateChangedEvent(
            network=str(data["network"]),
            phase=str(data["phase"]),
            nick=str(data["nick"]),
        )
    if kind == "channel.joined":
        return ChannelJoinedEvent(
            network=str(data["network"]),
            channel=str(data["channel"]),
            nick=str(data["nick"]),
            is_self=bool(data.get("is_self", False)),
            sender_mask=data.get("sender_mask"),
            account=data.get("account"),
        )
    if kind == "channel.parted":
        return ChannelPartedEvent(
            network=str(data["network"]),
            channel=str(data["channel"]),
            nick=str(data["nick"]),
            is_self=bool(data.get("is_self", False)),
            reason=data.get("reason"),
            sender_mask=data.get("sender_mask"),
            account=data.get("account"),
        )
    if kind == "channel.kicked":
        return ChannelKickedEvent(
            network=str(data["network"]),
            channel=str(data["channel"]),
            nick=str(data["nick"]),
            is_self=bool(data.get("is_self", False)),
            by=data.get("by"),
            reason=data.get("reason"),
            sender_mask=data.get("sender_mask"),
            account=data.get("account"),
        )
    if kind == "channel.topic":
        return ChannelTopicEvent(
            network=str(data["network"]),
            channel=str(data["channel"]),
            topic=data.get("topic"),
            set_by=data.get("set_by"),
        )
    if kind == "channel.mode":
        return ChannelModeEvent(
            network=str(data["network"]),
            channel=str(data["channel"]),
            modes=tuple(str(m) for m in data.get("modes", ())),
        )
    if kind == "channel.names_updated":
        return ChannelNamesUpdatedEvent(
            network=str(data["network"]),
            channel=str(data["channel"]),
            members=tuple(ChannelMember.from_dict(m) for m in data.get("members", ())),
        )
    if kind == "message.received":
        return MessageReceivedEvent(
            network=str(data["network"]),
            target=str(data["target"]),
            kind=str(data["kind"]),
            text=str(data["text"]),
            is_highlight=bool(data.get("is_highlight", False)),
            is_echo=bool(data.get("is_echo", False)),
            sender=data.get("sender"),
            sender_mask=data.get("sender_mask"),
            account=data.get("account"),
            msgid=data.get("msgid"),
            server_time=data.get("server_time"),
            tags=dict(data.get("tags") or {}),
        )
    if kind == "user.nick":
        return UserNickEvent(
            network=str(data["network"]),
            old_nick=str(data["old_nick"]),
            new_nick=str(data["new_nick"]),
            is_self=bool(data.get("is_self", False)),
        )
    if kind == "user.quit":
        return UserQuitEvent(
            network=str(data["network"]),
            nick=str(data["nick"]),
            reason=data.get("reason"),
        )
    if kind == "user.away":
        return UserAwayEvent(
            network=str(data["network"]),
            nick=str(data["nick"]),
            message=data.get("message"),
        )
    if kind == "user.account":
        return UserAccountEvent(
            network=str(data["network"]),
            nick=str(data["nick"]),
            account=data.get("account"),
        )
    if kind == "read_marker.updated":
        raw_id = data.get("last_read_msg_id")
        return ReadMarkerUpdatedEvent(
            network=str(data["network"]),
            target=str(data["target"]),
            last_read_ts_ms=int(data["last_read_ts_ms"]),
            last_read_msg_id=int(raw_id) if raw_id is not None else None,
        )
    if kind == "server.reply":
        return ServerReplyEvent(
            network=str(data["network"]),
            code=str(data["code"]),
            text=str(data["text"]),
            target=data.get("target"),
        )
    if kind == "stream.lagged":
        return StreamLaggedEvent(dropped_count=int(data.get("dropped_count", 0)))
    return UnknownEvent(kind=kind, data=data)

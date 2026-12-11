import hashlib
import json

from typing import Tuple, Any
from ..abletonosc.handler import AbletonOSCHandler
from .rack_paths import parse_path, resolve, resolve_track, NAME_CAP, MAX_REPLY_BYTES, record_bytes, device_record


def chain_reply(head, devices):
    """`head`, the device count, then as many device records as fit a datagram."""
    reply = list(head) + [len(devices)]
    used = record_bytes(reply)
    for device in devices:
        record = device_record(device)
        size = record_bytes(record)
        if used + size > MAX_REPLY_BYTES:
            break
        reply.extend(record)
        used += size
    return tuple(reply)


class DeviceRangeHandler(AbletonOSCHandler):
    """Upstream returns every parameter in one datagram. An Instrument Rack can
    exceed 1000 parameters, which blows past the 9216-byte macOS UDP cap and
    makes sendto raise, so the client receives nothing at all. This mirrors the
    ranged form that clip note queries already have.

    Since wire version 3 the device is named by a dotted path rather than a
    top-level index, so these addresses reach inside Racks. The reply echoes
    the path string in the position the device index used to occupy, which
    leaves the keying at KeyArity::Args(3) -- see src-tauri/src/osc/arity.rs.
    """

    def __init__(self, manager):
        super().__init__(manager)
        self.class_identifier = "device_range"

    def init_api(self):
        def device_chain_fingerprint(params):
            if len(params) != 1:
                return None
            try:
                track_index = int(params[0])
                track = resolve_track(self.song, track_index)
                if track is None:
                    return None
                records = tuple(device_record(device) for device in track.devices)
            except (TypeError, ValueError, OverflowError, AttributeError, RuntimeError):
                return None
            digest = hashlib.sha256(json.dumps(records, separators=(",", ":")).encode("utf-8"))
            return (track_index, len(records), digest.hexdigest())

        self.osc_server.add_handler(
            "/live/mixingpal/get/device_chain/fingerprint", device_chain_fingerprint)

        def device_chain(params):
            if len(params) != 3:
                return None
            try:
                track_index, start, span = (int(value) for value in params)
            except (TypeError, ValueError, OverflowError):
                return None
            if start < 0 or span <= 0:
                return None
            track = resolve_track(self.song, track_index)
            if track is None:
                return None
            devices = track.devices
            reply = [track_index, start, len(devices)]
            used = record_bytes(reply)
            try:
                for device in devices[start:start + min(span, 256)]:
                    record = device_record(device)
                    size = record_bytes(record)
                    if used + size > MAX_REPLY_BYTES:
                        break
                    reply.extend(record)
                    used += size
            except (TypeError, ValueError, OverflowError, AttributeError, RuntimeError):
                return None
            return tuple(reply)

        self.osc_server.add_handler("/live/mixingpal/get/device_chain", device_chain)

        def window_for(params):
            if len(params) != 4:
                return None
            try:
                track_index = int(params[0])
                raw_path = str(params[1])
                start, span = max(0, int(params[2])), max(0, int(params[3]))
            except (TypeError, ValueError):
                return None
            track = resolve_track(self.song, track_index)
            if track is None:
                return None
            path = parse_path(raw_path)
            if path is None:
                return None
            try:
                device = resolve(track, path)
                if device is None:
                    return None
                window = list(device.parameters)[start:start + span]
            except (IndexError, AttributeError, RuntimeError):
                return None
            return track_index, raw_path, start, window

        def ranged(project, fallback):
            def handler(params: Tuple[Any]):
                got = window_for(params)
                if got is None:
                    return None
                track_index, raw_path, start, window = got
                values = []
                for p in window:
                    try:
                        values.append(project(p))
                    except Exception as exc:
                        logger = getattr(self, "logger", None)
                        if logger is not None:
                            logger.debug("Parameter read failed on %s: %s", raw_path, exc)
                        values.append(fallback)
                return (track_index, raw_path, start, *values)
            return handler

        self.osc_server.add_handler(
            "/live/device/get/parameters/value_range",
            ranged(lambda p: float(p.value), 0.0))
        self.osc_server.add_handler(
            "/live/device/get/parameters/name_range",
            ranged(lambda p: str(p.name)[:NAME_CAP], ""))
        self.osc_server.add_handler(
            "/live/device/get/parameters/value_string_range",
            ranged(lambda p: str(p.str_for_value(p.value))[:NAME_CAP], ""))
        self.osc_server.add_handler(
            "/live/device/get/parameters/automation_state_range",
            ranged(lambda p: int(p.automation_state), 0))

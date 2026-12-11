import hashlib
import json

from typing import Tuple, Any
from ..abletonosc.handler import AbletonOSCHandler
from .rack_paths import NAME_CAP, build_window, chain_record, chains_of, parse_path, resolve, resolve_track


def _sidechain_source(device):
    """Readable sidechain routing source when a device exposes one, else ''."""
    try:
        rt = getattr(device, "input_routing_type", None)
        rt_name = str(getattr(rt, "display_name", "") or "") if rt is not None else ""
        if not rt_name or rt_name in ("No Input", "None"):
            return ""
        rc = getattr(device, "input_routing_channel", None)
        rc_name = str(getattr(rc, "display_name", "") or "") if rc is not None else ""
        if rc_name and rc_name not in ("None", rt_name):
            return f"{rt_name} ({rc_name})"[:NAME_CAP]
        return rt_name[:NAME_CAP]
    except (AttributeError, RuntimeError, TypeError, ValueError):
        return ""


class RackHandler(AbletonOSCHandler):
    """Returning None sends no reply, just like a raise inside a handler.
    Both are indistinguishable from a lost datagram to the client."""

    def __init__(self, manager):
        super().__init__(manager)
        self.class_identifier = "rack"

    def init_api(self):
        def device_for(params):
            if len(params) < 2:
                return None, None
            try:
                track_index = int(params[0])
                raw_path = str(params[1])
            except (TypeError, ValueError):
                return None, None
            track = resolve_track(self.song, track_index)
            if track is None:
                return None, raw_path
            path = parse_path(raw_path)
            if path is None:
                return None, raw_path
            try:
                return resolve(track, path), raw_path
            except (IndexError, AttributeError, RuntimeError):
                return None, raw_path

        def rack_chains(params: Tuple[Any], ranged=False):
            device, raw_path = device_for(params)
            if device is None:
                return None
            if len(params) != (5 if ranged else 4):
                return None
            try:
                track_index = int(params[0])
                start = max(0, int(params[2]))
                device_offset = max(0, int(params[3])) if ranged else 0
                span = max(0, int(params[4 if ranged else 3]))
                entries = chains_of(device, resolve_samples=False)
                records = build_window(entries, start, span, device_offset=device_offset)
                flat = [field for record in records for field in record]
                header = (track_index, raw_path, start)
                if ranged:
                    header += (device_offset,)
                return (*header, len(entries),
                        int(bool(getattr(device, "can_have_chains", False))), *flat)
            except (TypeError, ValueError, OverflowError, IndexError, AttributeError, RuntimeError):
                return None

        def rack_fingerprint(params: Tuple[Any]):
            if len(params) != 2:
                return None
            try:
                device, raw_path = device_for(params)
                if device is None:
                    return None
                entries = chains_of(device, resolve_samples=False)
                metadata = (str(device.name)[:NAME_CAP], len(device.parameters),
                            bool(getattr(device, "can_have_chains", False)))
                digest = hashlib.sha256(json.dumps(metadata, separators=(",", ":")).encode("utf-8"))
                for entry in entries:
                    record = chain_record(entry, max_names=len(entry[0].devices))
                    digest.update(json.dumps(record, separators=(",", ":")).encode("utf-8"))
                return (int(params[0]), raw_path, len(entries), digest.hexdigest())
            except (TypeError, ValueError, OverflowError, IndexError, AttributeError, RuntimeError):
                return None

        def device_identity(params: Tuple[Any]):
            device, raw_path = device_for(params)
            if device is None:
                return None
            try:
                return (
                    int(params[0]),
                    raw_path,
                    str(device.name)[:NAME_CAP],
                    len(device.parameters),
                    str(getattr(device, "class_display_name", "") or "")[:NAME_CAP],
                    int(bool(getattr(device, "is_active", True))),
                    _sidechain_source(device),
                )
            except (TypeError, ValueError, AttributeError, RuntimeError):
                return None

        self.osc_server.add_handler(
            "/live/mixingpal/get/rack/fingerprint", rack_fingerprint)
        self.osc_server.add_handler(
            "/live/mixingpal/get/rack/chains", rack_chains)
        self.osc_server.add_handler(
            "/live/mixingpal/get/rack/chains_range", lambda params: rack_chains(params, True))
        self.osc_server.add_handler(
            "/live/mixingpal/get/device/identity", device_identity)

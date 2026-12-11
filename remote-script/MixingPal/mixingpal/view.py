from functools import partial
from typing import Optional, Tuple, Any
from ..abletonosc.handler import AbletonOSCHandler

DETAIL_CLIP_NAME_CAP = 200


class ViewOverrideHandler(AbletonOSCHandler):
    """Upstream's view.py does list(...).index(...) in three places --
    get_selected_device, get_selected_track (and get_selected_clip, which
    calls it), and the selected_track start_listen getter -- all raising
    'ValueError: <X> is not in list' whenever the selected object is not in
    the collection being indexed.

    For devices, that's whenever no device is selected on the selected
    track (the normal state, not an edge case). For tracks, that's whenever
    Master or a Return track is selected: song.tracks excludes both -- that
    exclusion is the entire reason this fork exists -- so selecting Master
    (routine: you go there to check the limiter) raises. Confirmed against
    real Live.

    Beyond throwing on that one request, an uncaught ValueError here is
    worse than it looks: osc_server.py's process() catches it at a level
    that breaks out of the recvfrom drain loop for that tick, so any other
    datagrams already queued behind it go unprocessed until the next tick.
    And because upstream binds the start_listen getter eagerly via
    functools.partial, the same crash fires from inside Live's own
    property_changed_callback the moment the user clicks Master in the UI,
    with no query involved at all.

    Registers over the same addresses (osc_server.add_handler keys on the
    literal string and the manager appends our handlers after upstream's,
    so the last registration for an address wins -- see MixingPalManager)
    with versions that report track index -1 instead of crashing when the
    selected track is Master or a Return track."""

    def __init__(self, manager):
        super().__init__(manager)
        self.class_identifier = "view"

    def _track_index(self):
        try:
            return list(self.song.tracks).index(self.song.view.selected_track)
        except ValueError:
            return -1  # master or a return track is selected

    def init_api(self):
        def get_selected_track(params: Optional[Tuple] = ()):
            return (self._track_index(),)

        def get_selected_device(params: Optional[Tuple] = ()):
            track_index = self._track_index()
            track = self.song.view.selected_track
            device = track.view.selected_device
            if device is None:
                return (track_index, -1)
            try:
                device_index = list(track.devices).index(device)
            except ValueError:
                # A device inside a Rack is selected: it has no top-level index.
                return (track_index, -1)
            return (track_index, device_index)

        def _scene_index():
            try:
                return list(self.song.scenes).index(self.song.view.selected_scene)
            except (ValueError, AttributeError, RuntimeError):
                return -1

        def get_selected_scene(params: Optional[Tuple] = ()):
            return (_scene_index(),)

        def get_selected_clip(params: Optional[Tuple] = ()):
            return (self._track_index(), _scene_index())

        def _selected_channel():
            """(channel_kind, index, track) for song.view.selected_track."""
            track = getattr(self.song.view, "selected_track", None)
            if track is None:
                return ("none", -1, None)
            try:
                return ("track", list(self.song.tracks).index(track), track)
            except ValueError:
                pass
            try:
                return ("return", list(getattr(self.song, "return_tracks", ())).index(track), track)
            except ValueError:
                pass
            if track == getattr(self.song, "master_track", None):
                return ("master", 0, track)
            return ("none", -1, None)

        def _rack_chains(device):
            if getattr(device, "can_have_drum_pads", False):
                return [c for pad in getattr(device, "drum_pads", ()) for c in getattr(pad, "chains", ())]
            return list(getattr(device, "chains", ()))

        def _path_via_parents(track, target):
            """Walk canonical_parent upward in O(depth) to avoid scanning 128 drum pads."""
            hops = []
            cur = target
            for _ in range(5):
                parent = getattr(cur, "canonical_parent", None)
                if parent is None:
                    return None
                if parent == track:
                    try:
                        d_idx = list(getattr(track, "devices", ())).index(cur)
                    except ValueError:
                        return None
                    return [d_idx] + list(reversed(hops))
                # Nested device -> Chain -> Rack Device
                try:
                    d_idx = list(getattr(parent, "devices", ())).index(cur)
                except ValueError:
                    return None
                rack = getattr(parent, "canonical_parent", None)
                if rack is None:
                    return None
                try:
                    c_idx = _rack_chains(rack).index(parent)
                except ValueError:
                    return None
                hops.append(d_idx)
                hops.append(c_idx)
                cur = rack
            return None

        def _find_device_path(devices, target, depth=0):
            if depth > 4:
                return None
            # Check all sibling devices at this level BEFORE descending into Racks,
            # so selecting an EQ after a Drum Rack never scans 128 drum pads.
            for d_idx, dev in enumerate(devices):
                if dev == target:
                    return [d_idx]
            if depth == 4:
                return None
            for d_idx, dev in enumerate(devices):
                if getattr(dev, "can_have_chains", False):
                    for c_idx, chain in enumerate(_rack_chains(dev)):
                        tail = _find_device_path(getattr(chain, "devices", ()), target, depth + 1)
                        if tail is not None:
                            return [d_idx, c_idx, *tail]
            return None

        def get_detail_device(params: Optional[Tuple] = ()):
            """Never raises: an exception breaks out of osc_server's drain loop."""
            try:
                channel, track_index, track = _selected_channel()
                if track is None:
                    return ("none", -1, "", "", "", 0, 0)
                device = getattr(getattr(track, "view", None), "selected_device", None)
                if device is None:
                    return ("none", -1, "", "", "", 0, 0)
                top_devices = list(getattr(track, "devices", ()))
                path = None
                for d_idx, dev in enumerate(top_devices):
                    if dev == device:
                        path = [d_idx]
                        break
                if path is None:
                    path = _path_via_parents(track, device)
                if path is None:
                    path = _find_device_path(top_devices, device)
                if path is None:
                    return ("none", -1, "", "", "", 0, 0)
                raw_path = ".".join(str(p) for p in path)
                name = str(getattr(device, "name", "") or "")[:DETAIL_CLIP_NAME_CAP]
                cls = str(getattr(device, "class_display_name", "") or "")[:DETAIL_CLIP_NAME_CAP]
                is_rack = int(bool(getattr(device, "can_have_chains", False)))
                is_active = int(bool(getattr(device, "is_active", True)))
                return (channel, track_index, raw_path, name, cls, is_rack, is_active)
            except (AttributeError, IndexError, ValueError, RuntimeError, TypeError):
                return ("none", -1, "", "", "", 0, 0)

        def _locate_detail_clip(clip):
            tracks = list(self.song.tracks)
            is_arr = bool(getattr(clip, "is_arrangement_clip", False))
            kind = "arrangement" if is_arr else "session"

            def index_in_track(track):
                if bool(getattr(track, "is_foldable", False)):
                    return None
                if is_arr:
                    clips = list(getattr(track, "arrangement_clips", ()))
                    for i, candidate in enumerate(clips):
                        if candidate == clip:
                            return i
                else:
                    slots = list(getattr(track, "clip_slots", ()))
                    for i, slot in enumerate(slots):
                        if getattr(slot, "clip", None) == clip:
                            return i
                return None

            parent = getattr(clip, "canonical_parent", None)
            candidate_track = parent if is_arr else getattr(parent, "canonical_parent", None)
            if candidate_track is not None:
                try:
                    t_idx = tracks.index(candidate_track)
                except ValueError:
                    t_idx = -1
                if t_idx >= 0:
                    c_idx = index_in_track(tracks[t_idx])
                    if c_idx is not None:
                        return (kind, t_idx, c_idx)

            selected_idx = self._track_index()
            order = ([selected_idx] if 0 <= selected_idx < len(tracks) else []) + [
                i for i in range(len(tracks)) if i != selected_idx
            ]
            for t_idx in order:
                c_idx = index_in_track(tracks[t_idx])
                if c_idx is not None:
                    return (kind, t_idx, c_idx)
            return None

        def get_detail_clip(params: Optional[Tuple] = ()):
            """Never raises: an exception breaks out of osc_server's drain loop."""
            try:
                clip = getattr(self.song.view, "detail_clip", None)
                if clip is None:
                    return ("none", -1, -1, 0, "")
                located = _locate_detail_clip(clip)
                if located is None:
                    return ("none", -1, -1, 0, "")
                kind, track_index, clip_index = located
                is_midi = int(bool(getattr(clip, "is_midi_clip", False)))
                name = str(getattr(clip, "name", "") or "")[:DETAIL_CLIP_NAME_CAP]
                return (kind, track_index, clip_index, is_midi, name)
            except (AttributeError, IndexError, ValueError, RuntimeError, TypeError):
                return ("none", -1, -1, 0, "")

        self.osc_server.add_handler(
            "/live/view/get/selected_track", get_selected_track)
        self.osc_server.add_handler(
            "/live/view/get/selected_scene", get_selected_scene)
        self.osc_server.add_handler(
            "/live/view/get/selected_device", get_selected_device)
        self.osc_server.add_handler(
            "/live/view/get/selected_clip", get_selected_clip)
        self.osc_server.add_handler(
            "/live/mixingpal/get/detail_clip", get_detail_clip)
        self.osc_server.add_handler(
            "/live/mixingpal/get/detail_device", get_detail_device)

        # Upstream binds this listener's getter eagerly via partial (see
        # abletonosc/view.py), so the None-safe get_selected_track above
        # never gets called for it -- the listener callback still holds
        # upstream's unsafe getter unless we also override the
        # start_listen registration itself.
        self.osc_server.add_handler(
            "/live/view/start_listen/selected_track",
            partial(self._start_listen, self.song.view, "selected_track",
                    getter=get_selected_track))
        self.osc_server.add_handler(
            "/live/view/start_listen/selected_scene",
            partial(self._start_listen, self.song.view, "selected_scene",
                    getter=get_selected_scene))

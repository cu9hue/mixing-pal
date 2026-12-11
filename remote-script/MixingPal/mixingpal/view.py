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

        def get_selected_clip(params: Optional[Tuple] = ()):
            scene_index = list(self.song.scenes).index(self.song.view.selected_scene)
            return (self._track_index(), scene_index)

        def _locate_detail_clip(clip):
            """Return (kind, track_index, clip_index) for `song.view.detail_clip`, or None."""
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

            # Fallback when canonical_parent is absent or did not match: try the
            # selected track first, then scan the remaining tracks.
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
            """The clip currently open in Clip View (Arrangement or Session).

            Reply shape: (kind, track_index, clip_index, is_midi, name).
            kind is "arrangement", "session", or "none" (with -1, -1, 0, "").
            Never raises: an exception breaks out of osc_server's drain loop.
            """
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
            "/live/view/get/selected_device", get_selected_device)
        self.osc_server.add_handler(
            "/live/view/get/selected_clip", get_selected_clip)
        self.osc_server.add_handler(
            "/live/mixingpal/get/detail_clip", get_detail_clip)

        # Upstream binds this listener's getter eagerly via partial (see
        # abletonosc/view.py), so the None-safe get_selected_track above
        # never gets called for it -- the listener callback still holds
        # upstream's unsafe getter unless we also override the
        # start_listen registration itself.
        self.osc_server.add_handler(
            "/live/view/start_listen/selected_track",
            partial(self._start_listen, self.song.view, "selected_track",
                    getter=get_selected_track))

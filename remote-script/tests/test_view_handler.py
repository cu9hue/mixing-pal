import importlib.util
from pathlib import Path
import sys
from types import ModuleType, SimpleNamespace as N
import unittest
from unittest.mock import patch


class Base:
    def _start_listen(self, *args, **kwargs):
        pass


def handlers(song):
    root = Path(__file__).resolve().parents[1] / "MixingPal" / "mixingpal"
    base = ModuleType("view_test.abletonosc.handler")
    base.AbletonOSCHandler = Base
    with patch.dict(sys.modules, {base.__name__: base}):
        qualified = "view_test.mixingpal.view"
        spec = importlib.util.spec_from_file_location(qualified, root / "view.py")
        module = importlib.util.module_from_spec(spec)
        sys.modules[qualified] = module
        spec.loader.exec_module(module)
    handler = object.__new__(module.ViewOverrideHandler)
    handler.song = song
    callbacks = {}
    handler.osc_server = N(add_handler=callbacks.__setitem__)
    handler.init_api()
    return callbacks


class SelectedDeviceTests(unittest.TestCase):
    def setUp(self):
        self.eq, self.rack, self.inner = N(name="EQ"), N(name="Rack"), N(name="Inside the rack")
        self.track = N(devices=[self.eq, self.rack], view=N(selected_device=self.eq))
        self.song = N(tracks=[N(), self.track], view=N(selected_track=self.track))
        self.callback = handlers(self.song)["/live/view/get/selected_device"]

    def test_a_top_level_device_reports_its_index(self):
        self.assertEqual(self.callback(()), (1, 0))

    # Raising here sends no reply, so the app would keep naming the previous
    # device as selected.
    def test_a_device_inside_a_rack_reports_no_top_level_device(self):
        self.track.view.selected_device = self.inner
        self.assertEqual(self.callback(()), (1, -1))

    def test_no_selected_device_reports_none(self):
        self.track.view.selected_device = None
        self.assertEqual(self.callback(()), (1, -1))


class DetailClipTests(unittest.TestCase):
    def _track(self, arr_clips=(), slots=(), foldable=False):
        track = N(is_foldable=foldable, arrangement_clips=list(arr_clips), clip_slots=list(slots))
        for clip in track.arrangement_clips:
            clip.canonical_parent = track
        for slot in track.clip_slots:
            slot.canonical_parent = track
            if slot.clip is not None:
                slot.clip.canonical_parent = slot
        return track

    def test_arrangement_midi_clip_reports_kind_track_index_and_name(self):
        c0 = N(is_arrangement_clip=True, is_midi_clip=True, name="Intro")
        c1 = N(is_arrangement_clip=True, is_midi_clip=True, name="Hard Groove")
        t0 = self._track()
        t1 = self._track(arr_clips=[c0, c1])
        song = N(tracks=[t0, t1], view=N(selected_track=t1, detail_clip=c1))
        cb = handlers(song)["/live/mixingpal/get/detail_clip"]
        self.assertEqual(cb(()), ("arrangement", 1, 1, 1, "Hard Groove"))

    def test_session_audio_clip_reports_slot_index_and_zero_midi_flag(self):
        clip = N(is_arrangement_clip=False, is_midi_clip=False, name="Break.wav")
        t0 = self._track(slots=[N(clip=None), N(clip=clip)])
        song = N(tracks=[t0], view=N(selected_track=t0, detail_clip=clip))
        cb = handlers(song)["/live/mixingpal/get/detail_clip"]
        self.assertEqual(cb(()), ("session", 0, 1, 0, "Break.wav"))

    def test_falls_back_to_scan_when_canonical_parent_is_missing(self):
        clip = N(is_arrangement_clip=True, is_midi_clip=True, name="Drum loop")
        t0 = N(is_foldable=False, arrangement_clips=[clip], clip_slots=[])
        song = N(tracks=[t0], view=N(selected_track=t0, detail_clip=clip))
        cb = handlers(song)["/live/mixingpal/get/detail_clip"]
        self.assertEqual(cb(()), ("arrangement", 0, 0, 1, "Drum loop"))

    def test_skips_foldable_group_tracks_and_handles_no_detail_clip(self):
        group = N(is_foldable=True)
        song = N(tracks=[group], view=N(selected_track=group, detail_clip=None))
        cb = handlers(song)["/live/mixingpal/get/detail_clip"]
        self.assertEqual(cb(()), ("none", -1, -1, 0, ""))

    def test_caps_long_clip_names(self):
        clip = N(is_arrangement_clip=True, is_midi_clip=True, name="x" * 500)
        t0 = self._track(arr_clips=[clip])
        song = N(tracks=[t0], view=N(selected_track=t0, detail_clip=clip))
        cb = handlers(song)["/live/mixingpal/get/detail_clip"]
        kind, track_i, clip_i, is_midi, name = cb(())
        self.assertEqual((kind, track_i, clip_i, is_midi), ("arrangement", 0, 0, 1))
        self.assertEqual(len(name), 200)


class DetailDeviceTests(unittest.TestCase):
    def test_top_level_nested_return_and_master_devices(self):
        eq = N(name="EQ Eight", class_display_name="EQ Eight", can_have_chains=False, is_active=True)
        inner = N(name="Simpler", class_display_name="Simpler", can_have_chains=False, is_active=False)
        pad_chain = N(name="Kick", devices=[inner])
        drum_rack = N(name="Kit", class_display_name="Drum Rack", can_have_chains=True,
                      can_have_drum_pads=True, is_active=True,
                      drum_pads=[N(note=35, chains=[]), N(note=36, chains=[pad_chain])])
        ret_dev = N(name="Reverb", class_display_name="Reverb", can_have_chains=False, is_active=True)
        master_dev = N(name="Limiter", class_display_name="Limiter", can_have_chains=False, is_active=True)

        track = N(devices=[eq, drum_rack], view=N(selected_device=eq))
        ret = N(devices=[ret_dev], view=N(selected_device=ret_dev))
        master = N(devices=[master_dev], view=N(selected_device=master_dev))
        song = N(tracks=[track], return_tracks=[ret], master_track=master,
                 view=N(selected_track=track))
        cb = handlers(song)["/live/mixingpal/get/detail_device"]

        self.assertEqual(cb(()), ("track", 0, "0", "EQ Eight", "EQ Eight", 0, 1))

        track.view.selected_device = inner
        self.assertEqual(cb(()), ("track", 0, "1.0.0", "Simpler", "Simpler", 0, 0))

        song.view.selected_track = ret
        self.assertEqual(cb(()), ("return", 0, "0", "Reverb", "Reverb", 0, 1))

        song.view.selected_track = master
        self.assertEqual(cb(()), ("master", 0, "0", "Limiter", "Limiter", 0, 1))

        master.view.selected_device = None
        self.assertEqual(cb(()), ("none", -1, "", "", "", 0, 0))

    def test_top_level_device_after_drum_rack_does_not_scan_drum_pads(self):
        class ExplodingDrumRack:
            name = "Kit"
            class_display_name = "Drum Rack"
            can_have_chains = True
            can_have_drum_pads = True
            is_active = True
            @property
            def drum_pads(self):
                raise AssertionError("top-level selection must not scan drum pads")
        eq = N(name="EQ Eight", class_display_name="EQ Eight", can_have_chains=False, is_active=True)
        track = N(devices=[ExplodingDrumRack(), eq], view=N(selected_device=eq))
        song = N(tracks=[track], return_tracks=[], master_track=None, view=N(selected_track=track))
        cb = handlers(song)["/live/mixingpal/get/detail_device"]
        self.assertEqual(cb(()), ("track", 0, "1", "EQ Eight", "EQ Eight", 0, 1))


if __name__ == "__main__":
    unittest.main()

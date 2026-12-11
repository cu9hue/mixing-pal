import { describe, it, expect } from "vitest";
import {
  SONG_FIELDS,
  TRACK_FIELDS,
  NUM_TRACKS_ADDR,
  CUE_POINTS_ADDR,
  SET_IDENTITY_ADDR,
  SELECTED_DEVICE_ADDR,
  SELECTED_SLOT_ADDR,
  DETAIL_CLIP_ADDR,
  DETAIL_DEVICE_ADDR,
} from "./apply";
import manifest from "../../shared/handled-addresses.json";

// num_tracks, cue_points, and set_identity are handled directly in applyDelta
// (num_tracks prunes state.tracks; cue_points decodes a flat name/time list;
// set_identity decodes three strings into three fields) rather than through
// SONG_FIELDS's generic field-copy map -- see apply.ts's comments on
// NUM_TRACKS_ADDR, CUE_POINTS_ADDR, and SET_IDENTITY_ADDR. Listed here,
// separately from SONG_FIELDS, so the equality check below still holds for
// every field that IS a plain SONG_FIELDS copy.
const handledOutsideFieldMaps = [
  NUM_TRACKS_ADDR,
  CUE_POINTS_ADDR,
  SET_IDENTITY_ADDR,
  SELECTED_DEVICE_ADDR,
  SELECTED_SLOT_ADDR,
  DETAIL_CLIP_ADDR,
  DETAIL_DEVICE_ADDR,
];

// This file is one half of the address-consistency tripwire from I4 in the
// 2026-08-16 whole-branch review: shared/handled-addresses.json is the
// declared ground truth for what apply.ts maps, and src-tauri/src/lib.rs's
// own test asserts that manifest against EMITTED_ADDRESSES (what the
// backend actually sends). A pure-Rust test cannot see this file's actual
// SONG_FIELDS/TRACK_FIELDS objects, so this test is what keeps the manifest
// honest: if apply.ts's mapping changes without updating the manifest, this
// fails; if the manifest changes without updating apply.ts, this also
// fails. Either way, a drift between the two sides fails the build instead
// of shipping silently -- which is exactly the class of bug that let C1
// (a rendered field nothing ever fetched) ship.
describe("shared/handled-addresses.json", () => {
  it("matches the addresses apply.ts actually maps", () => {
    expect(
      [...Object.keys(SONG_FIELDS), ...handledOutsideFieldMaps].sort(),
    ).toEqual([...manifest.songFields].sort());
    expect(Object.keys(TRACK_FIELDS).sort()).toEqual(
      [...manifest.trackFields].sort(),
    );
  });
});

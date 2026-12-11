pub mod arrangement;
pub mod clip_notes;
pub mod clips;
pub mod device_chains;
pub mod device_params;
pub mod fence;
pub mod mixer;
pub mod path;
pub mod rack_contents;
pub mod sample;
pub mod track_detail;

use crate::deltas::Coalescer;
use crate::osc::query::{LiveQuery, QueryError};
use crate::tools::path::DevicePath;
use serde::Serialize;
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// What every tool result carries, so the model can tell "Live said zero"
/// from "Live said nothing" from "too large to send" -- and, for a mirror
/// read, how old the value is. Told the age rather than left to imply live
/// truth.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ToolResult {
    /// `null` when the call produced nothing at all.
    ///
    /// A value AND a `missing_reason` together is a real state, not a
    /// contradiction: a paged clip read that answered some windows and not
    /// others returns the notes it got with `missing_reason: "too_large"`.
    /// `fresh` is false in that case, and the model is expected to say the
    /// read was partial rather than present it as the whole clip.
    pub value: serde_json::Value,
    /// Epoch milliseconds at which this call ran.
    pub queried_at: u64,
    /// Epoch milliseconds at which the underlying value was last observed.
    /// Equal to `queried_at` for a live query; older for a mirror read.
    pub fresh_as_of: Option<u64>,
    pub fresh: bool,
    pub missing_reason: Option<String>,
}

/// Epoch millis. `pub(crate)` so `trace.rs` (via `lib.rs`) uses this exact
/// derivation for a step's `at` field instead of a second implementation.
pub(crate) fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl ToolResult {
    fn live(value: serde_json::Value, missing_reason: Option<String>) -> Self {
        let at = now_millis();
        Self {
            fresh: missing_reason.is_none(),
            value,
            queried_at: at,
            fresh_as_of: Some(at),
            missing_reason,
        }
    }

    fn missing(reason: &str) -> Self {
        Self {
            value: serde_json::Value::Null,
            queried_at: now_millis(),
            fresh_as_of: None,
            fresh: false,
            missing_reason: Some(reason.to_string()),
        }
    }
}

/// What `execute` needs to reach the two data sources.
#[derive(Clone)]
pub struct ToolContext {
    pub coalescer: Arc<Mutex<Coalescer>>,
    /// `None` until the OSC socket binds. Managed before the bind attempt so
    /// the command is always answerable: a tool that needs a live query then
    /// reports `not_connected` instead of the window failing with "state not
    /// managed".
    pub query: Arc<Mutex<Option<Arc<LiveQuery>>>>,
}

/// The complete set of tools the model may call.
///
/// Backend-owned. The webview passes a tool NAME and arguments, never a
/// definition, so it cannot widen this list -- see the spec's "Where the
/// split actually falls". The descriptions are part of the contract: they
/// are what tells the model that `get_track_detail` is a cached read and
/// `get_clip_notes` goes to Live.
/// The tools as sent to a model. Every property left out of `required` also
/// accepts null: some models (GPT-6 Luna) send every property on every call,
/// and null is how they say "not this one". `execute` reads a null as absent.
pub fn tool_schema() -> serde_json::Value {
    let mut tools = declared_tools();
    for tool in tools.as_array_mut().into_iter().flatten() {
        let params = &mut tool["function"]["parameters"];
        let required = params["required"].clone();
        for (key, prop) in params["properties"].as_object_mut().into_iter().flatten() {
            let optional = !required.as_array().is_some_and(|r| r.contains(&json!(key)));
            if let (true, Some(t)) = (optional, prop["type"].as_str()) {
                prop["type"] = json!([t, "null"]);
                if let Some(variants) = prop.get_mut("enum").and_then(|v| v.as_array_mut()) {
                    if !variants.iter().any(|v| v.is_null()) {
                        variants.push(serde_json::Value::Null);
                    }
                }
            }
        }
    }
    tools
}

fn declared_tools() -> serde_json::Value {
    json!([
        {
            "type": "function",
            "function": {
                "name": "get_track_detail",
                "description": "Cached mixer snapshot for one track (name, volume, pan, mute, solo, refreshed ~every 2s). Prefer get_mixer or get_track_overview for live routing, sends, groups, returns, master, and automation state.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "track": { "type": "integer", "description": "Zero-based track index." }
                    },
                    "required": ["track"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "get_clip_notes",
                "description": "MIDI notes in one session-view clip (slot indices come from get_clips; use get_selected_clip for the open clip). Returns notes with authoritative Ableton pitch label (note), clip_position (1-based bar.beat.sixteenth counting the signature's denominator unit; +/- remainder is microtiming/swing), duration_notation, velocity, mute (muted notes do not sound), probability (<1 plays on that share of passes), groove when assigned, loop_region, and pre_midi_effects. On a Drum Rack track, adds pad names, drum_pattern, and unused_pads; on melodic tracks, adds pitch_summary. Output pages at 1024 notes via next_note_offset; clip_changed means discard and retry.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "note_offset": {"type":"integer","minimum":0,"description":"Start offset for continuing a capped output via next_note_offset."},
                        "track": { "type": "integer", "description": "Zero-based track index." },
                        "clip": { "type": "integer", "description": "Zero-based clip slot index." }
                    },
                    "required": ["track", "clip"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "get_clips",
                "description": "Session-view clip overview (first 16 slots per track, or up to 1024 slots when track is supplied). Returns filled slot indices, names, and whether each track is MIDI; use slot indices with get_clip_notes. Check missing and next_slot before claiming a track is empty. Arrangement clips are not covered; Group tracks have no direct clips.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "track": {"type":"integer","minimum":0,"description":"Optional zero-based track index."},
                        "start_slot": {"type":"integer","minimum":0,"description":"Continue from next_slot (requires track)."}
                    },
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "get_arrangement",
                "description": "Arrangement-view clip placements across all tracks or one track: clip index (for get_arrangement_notes), start_position, end_position, the first position after the clip, length_bars, first_unmuted_start, sections (from SECTIONS locators), muted, is_midi, loop_region, repeats_every_bars, the loop's length in bars, and name when set. Use start_position/end_position/sections for bar and section claims (never add length_bars to start_position; beats are quarter notes, not bars). Supply start_beats/end_beats to filter a section before the 512-placement cap; continue truncated tracks with track + clip_offset. Group tracks have no direct placements.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "track": {"type":"integer","minimum":0,"description":"Optional zero-based track index; omit for all tracks."},
                        "start_beats": {"type":"number","minimum":0,"description":"Optional inclusive start in song beats (in 4/4, bars 17-32 are [64,128))."},
                        "end_beats": {"type":"number","exclusiveMinimum":0,"description":"Optional exclusive end in song beats."},
                        "clip_offset": {"type":"integer","minimum":0,"description":"Continue from next_clip_index (requires track, keep same beat range)."}
                    },
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "get_arrangement_notes",
                "description": "MIDI notes of one arrangement clip (index comes from get_arrangement; use get_selected_clip for the open clip). Includes start_position and end_position, the first position after the clip, duration_notation, and positions counting the signature's denominator unit (+/- remainder is microtiming/swing). When view is played, notes lists every sounding pass in song order with timeline_position, clip_position, pass, loop summary, and muted_notes separately (edits apply to clip_position across every pass unless split/consolidated). When view is source (>256 played notes, muted, or paged), notes lists source notes once with timeline_position where the note first sounds in the song (notes without it never sound). Includes groove when assigned, pre_midi_effects, and on Drum Rack tracks pad names, drum_pattern, and unused_pads (on melodic tracks adds pitch_summary). Supply start_beats/end_beats to slice a section; page source view via next_note_offset.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "note_offset": {"type":"integer","minimum":0,"description":"Start offset in source notes (above 0 returns source view)."},
                        "track": { "type": "integer", "description": "Zero-based track index." },
                        "index": { "type": "integer", "description": "Clip index from get_arrangement (not a session slot)." },
                        "start_beats": {"type":"number","minimum":0,"description":"Optional inclusive song beat start."},
                        "end_beats": {"type":"number","exclusiveMinimum":0,"description":"Optional exclusive song beat end."}
                    },
                    "required": ["track", "index"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "get_device_chains",
                "description": "Device chains on every regular track in order. Return and master chains come from get_mixer. Labels: [rack] (open with get_rack_contents), [instrument], [midi effect], [off] (switched off right now, which may be automation at the playhead), and Live's class name in parentheses when renamed like «Dorian #4» (Scale). Use indices with get_device_params; check missing and next_device_offset before claiming a track is empty.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "track": {"type":"integer","minimum":0,"description":"Optional zero-based track index."},
                        "device_offset": {"type":"integer","minimum":0,"description":"Continue from next_device_offset (requires track)."}
                    },
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "get_mixer",
                "description": "Live mixer state for all tracks or one track, plus always all returns and the master: volume, pan (including split stereo), sends named by return track, output routing, group_track, and return/master device chains. An automation field (\"automated\" or \"overridden\") means the shown value is only its value at the playhead, never the setting. Levels and routing are settings, not loudness.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "track": {"type":"integer","minimum":0,"description":"Optional zero-based track index; omit for every track."}
                    },
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "get_device_params",
                "description": "Parameters of one device on a regular track, return track, or master, as name and formatted value (plus class_name, is_active, and sidechain_source when routed). Includes the on/off switch (Device On). On a Rack returns its macros; use get_rack_contents to inspect inner chains. Pass filter (substring, e.g. \"freq\", \"ratio\", \"threshold\") to search large plugins in one call; otherwise pages 256 params via offset/next_offset. automation \"automated\"/\"overridden\" means the value is only the value at the playhead.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "channel": {"type":"string","enum":["track","return","master"],"description":"Channel kind (default \"track\"). Use \"return\" with return index or \"master\" with track 0."},
                        "track": { "type": "integer", "description": "Zero-based track or return index (pass 0 when channel is \"master\")." },
                        "path": {
                            "type": "array",
                            "items": { "type": "integer" },
                            "description": "Odd-length path of alternating device/chain indices, e.g. [2] or [2, 0, 1] (at most 9 entries)."
                        },
                        "filter": {"type":"string","description":"Optional case-insensitive substring to match parameter names across the full device (ideal for large EQs/synths)."},
                        "offset": {"type":"integer","minimum":0,"description":"Parameter index to start at; use next_offset to continue."}
                    },
                    "required": ["track", "path"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "get_rack_contents",
                "description": "Chains and devices inside one [rack] on a track, return, or master. For Drum Racks includes pad MIDI note, note_name, and sample_name when exposed (use sample_name or pad name, not generic Simpler, to identify sounds; descend nested [rack] devices). Marks muted/soloed chains. Use is_rack and total_chains to tell a device that is not a Rack from an empty Rack. Pages 128 chains via offset/next_offset and 32 devices per chain via device_offset/next_device_offset.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "channel": {"type":"string","enum":["track","return","master"],"description":"Channel kind (default \"track\"). Use \"return\" with return index or \"master\" with track 0."},
                        "track": { "type": "integer", "description": "Zero-based track or return index (pass 0 when channel is \"master\")." },
                        "path": {
                            "type": "array",
                            "items": { "type": "integer" },
                            "description": "Odd-length path of alternating device/chain indices, e.g. [2] or [2, 0, 1] (at most 9 entries)."
                        },
                        "offset": {"type":"integer","minimum":0,"description":"Chain index to start at; use next_offset to continue."},
                        "device_offset": {"type":"integer","minimum":0,"description":"Device index within each chain to start at; use next_device_offset to continue."}
                    },
                    "required": ["track", "path"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "get_sample",
                "description": "File settings and audio analysis for one audio clip or Simpler: file name only, length, sample rate, warp, gain, transpose/detune, played region/plays, and analysis (peak, RMS, crest, bands, centroid, stereo correlation, pitch, onsets, attack/tail). Describes the file's region before clip gain, warping, devices and the fader — not what the mix sounds like. Pass exactly one of slot, index, or path (channel \"return\"/\"master\" allowed with path; Drum Sampler and Sampler are not readable via Live's API). analysis_timeout and file_unreachable often pass, so ask once more before telling the producer. profile: true adds time-sliced rms_dbfs and centroid_hz.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "channel": {"type":"string","enum":["track","return","master"],"description":"Optional channel kind for device path targets (default \"track\")."},
                        "track": { "type": "integer", "description": "Zero-based track index (or return index / 0 for master with path)." },
                        "slot": { "type": "integer", "minimum": 0, "description": "Session clip slot from get_clips." },
                        "index": { "type": "integer", "minimum": 0, "description": "Arrangement clip index from get_arrangement." },
                        "path": {
                            "type": "array",
                            "items": { "type": "integer" },
                            "description": "Odd-length device path to a Simpler, e.g. [0, 0, 0]."
                        },
                        "profile": { "type": "boolean", "description": "true adds level and brightness over time (use only when asking how the sample evolves)." }
                    },
                    "required": ["track"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "get_selected_clip",
                "description": "Reads the clip currently open in Live's Clip View in one call (Arrangement or Session, MIDI or audio). Call this first when the producer asks about this clip, my groove, my pattern, or what is selected. Returns full notes + drum_pattern or pitch_summary (MIDI) or sample analysis (audio) plus a selected_clip header, or missing_reason no_clip_open.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "note_offset": {"type":"integer","minimum":0,"description":"Optional offset to continue capped MIDI notes."},
                        "start_beats": {"type":"number","minimum":0,"description":"Optional inclusive song beat start (Arrangement MIDI clip)."},
                        "end_beats": {"type":"number","exclusiveMinimum":0,"description":"Optional exclusive song beat end (Arrangement MIDI clip)."},
                        "profile": {"type":"boolean","description":"Optional: true adds time-sliced level/brightness for an audio clip."}
                    },
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "get_selected_device",
                "description": "Reads the device currently selected in Live's Device View in one call — including devices inside Racks and on Return or Master tracks. Returns its parameters (with optional filter/offset) plus rack contents when it is a Rack, and a selected_device header. Call this first when the producer asks about this EQ, this compressor, this plugin, or what is selected.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "filter": {"type":"string","description":"Optional case-insensitive substring to filter parameter names across large devices."},
                        "offset": {"type":"integer","minimum":0,"description":"Optional parameter offset to continue a truncated read."}
                    },
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "get_track_overview",
                "description": "Reads one regular track's full context in parallel in a single call: mixer state (volume, pan, sends, routing, group), device chain, arrangement placements (with sections), and session clip slots. Use this instead of chaining get_mixer + get_device_chains + get_arrangement + get_clips when inspecting a specific track.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "track": { "type": "integer", "minimum": 0, "description": "Zero-based track index." }
                    },
                    "required": ["track"]
                }
            }
        }
    ])
}

/// Reads a required integer argument. Absent or wrongly typed is reported,
/// never defaulted: answering about track 0 when the model asked about a
/// track it could not name is worse than answering nothing.
///
/// Accepts an f64 too, as long as it's integral: real providers commonly
/// emit floats for integer-typed fields (e.g. `{"track": 1.0}`). A
/// genuinely fractional value (`1.5`) is still refused, not truncated --
/// truncating would answer about a track the model never actually named.
fn int_arg(args: &serde_json::Value, name: &str) -> Option<i64> {
    let value = args.get(name)?;
    if let Some(i) = value.as_i64() {
        return Some(i);
    }
    let f = value.as_f64()?;
    (f.is_finite() && f.fract() == 0.0).then_some(f as i64)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Channel {
    Track(i64),
    Return(i64),
    Master,
}

impl Channel {
    fn wire_index(self) -> i32 {
        match self {
            Channel::Track(t) => t as i32,
            Channel::Return(r) => -(r as i32) - 2,
            Channel::Master => -1,
        }
    }

    fn regular_track(self) -> Option<i64> {
        match self {
            Channel::Track(t) => Some(t),
            _ => None,
        }
    }
}

fn channel_arg(args: &serde_json::Value) -> Option<Channel> {
    let kind = match args.get("channel") {
        None => "track",
        Some(v) => v.as_str()?,
    };
    match kind {
        "track" => {
            let track = int_arg(args, "track").filter(|t| (0..=i64::from(i32::MAX)).contains(t))?;
            Some(Channel::Track(track))
        }
        "return" => {
            // Wire encoding -(r + 2) must stay inside i32.
            let ret = int_arg(args, "track").filter(|r| (0..=i64::from(i32::MAX - 2)).contains(r))?;
            Some(Channel::Return(ret))
        }
        "master" => {
            // Accept track omitted or 0 (schema keeps track required for compatibility).
            if let Some(v) = args.get("track") {
                let t = int_arg(args, "track").filter(|t| *t == 0)?;
                let _ = (v, t);
            }
            Some(Channel::Master)
        }
        _ => None,
    }
}

fn channel_and_path(args: &serde_json::Value) -> Option<(Channel, DevicePath)> {
    let channel = channel_arg(args)?;
    Some((channel, DevicePath::parse(args.get("path"))?))
}

fn filter_arg(args: &serde_json::Value) -> Result<Option<String>, ()> {
    match args.get("filter") {
        None => Ok(None),
        Some(v) => match v.as_str() {
            Some(s) => Ok(Some(s.to_owned())),
            None => Err(()),
        },
    }
}

/// get_sample's channel and its one target. More than one target, or none, is
/// refused rather than guessed. Only device paths are valid on return/master.
fn channel_sample_target(args: &serde_json::Value) -> Option<(Channel, sample::SampleTarget)> {
    let channel = channel_arg(args)?;
    let given = ["slot", "index", "path"].iter().filter(|k| args.get(**k).is_some()).count();
    if given != 1 {
        return None;
    }
    let index = |name| int_arg(args, name).filter(|i| (0..=i64::from(i32::MAX)).contains(i)).map(|i| i as i32);
    let target = if args.get("slot").is_some() {
        if !matches!(channel, Channel::Track(_)) {
            return None;
        }
        sample::SampleTarget::Slot(index("slot")?)
    } else if args.get("index").is_some() {
        if !matches!(channel, Channel::Track(_)) {
            return None;
        }
        sample::SampleTarget::Index(index("index")?)
    } else {
        sample::SampleTarget::Device(DevicePath::parse(args.get("path"))?)
    };
    Some((channel, target))
}

/// One track's mirrored name, used as its identity across a paged query.
///
/// Live resolves `song.tracks[i]` when it HANDLES a message, not when the
/// client sent it -- so a paged note fetch that straddles a track delete or
/// reorder reads a DIFFERENT clip for its later windows and merges the notes
/// into one answer. Sampling the name at both ends catches that. See the
/// spec's "A generation counter" section for why this beats a counter here:
/// a reorder leaves the track count untouched.
fn track_identity(coalescer: &Mutex<Coalescer>, track: i64) -> Option<serde_json::Value> {
    let c = coalescer.lock().ok()?;
    c.lookup("/live/track/get/name", &[json!(track)])?
        .args
        .get(1)
        .cloned()
}

/// The mirrored track count. `num_tracks` is `KeyArity::None`, so the mirror
/// holds it with no key args and the count is `args[0]`. Shared by
/// `get_device_chains`, which reads it once to size the whole-set fetch and
/// again afterward to detect a topology change.
fn track_count(coalescer: &Mutex<Coalescer>) -> Option<i64> {
    let c = coalescer.lock().ok()?;
    c.lookup("/live/song/get/num_tracks", &[])?
        .args
        .first()?
        .as_i64()
}

/// The currently mirrored global meter, when it can safely turn beat offsets
/// into the one-based bar labels producers use in conversation. A set can
/// change meter over time; the payload names this as the current signature,
/// so raw `*_beats` remain authoritative in that unusual case.
fn time_signature(coalescer: &Mutex<Coalescer>) -> Option<(i64, i64)> {
    let c = coalescer.lock().ok()?;
    let numerator = c
        .lookup("/live/song/get/signature_numerator", &[])?
        .args
        .first()?
        .as_i64()?;
    let denominator = c
        .lookup("/live/song/get/signature_denominator", &[])?
        .args
        .first()?
        .as_i64()?;
    (numerator > 0 && denominator > 0).then_some((numerator, denominator))
}

/// The grid Live's position display counts on. The beat digit counts the
/// signature's denominator unit, not quarter notes: 6/8 runs 1.1.1 to
/// 1.6.2, not 1.1.1 to 1.3.4. Positions here count the same way, so a
/// number the model repeats is one the producer can find on Live's ruler. Raw
/// `_beats` values stay quarter notes throughout, as Live's API has them.
struct Grid {
    /// Sixteenths in one denominator unit: 4 in x/4, 2 in x/8, 8 in x/2.
    sixteenths_per_beat: i64,
    sixteenths_per_bar: i64,
}

fn grid(signature: (i64, i64)) -> Option<Grid> {
    let (numerator, denominator) = signature;
    if numerator <= 0 || denominator <= 0 || 16 % denominator != 0 {
        return None;
    }
    let sixteenths_per_beat = 16 / denominator;
    Some(Grid { sixteenths_per_beat, sixteenths_per_bar: numerator * sixteenths_per_beat })
}

/// Quarter-note beats in one bar, for lengths expressed in bars.
fn beats_per_bar(signature: (i64, i64)) -> Option<f64> {
    let (numerator, denominator) = signature;
    let beats = numerator as f64 * 4.0 / denominator as f64;
    (beats.is_finite() && beats > 0.0).then_some(beats)
}

/// Snaps a quarter-note beat offset to the nearest sixteenth and keeps the
/// signed distance to it. Every bar number and position below starts here,
/// so a note 0.02 beats before a bar line is bar 9 minus 0.02 in every
/// field of a payload, never bar 8 in one and bar 9 in another.
fn nearest_sixteenth(beat: f64) -> Option<(i64, f64)> {
    if !beat.is_finite() || beat < 0.0 {
        return None;
    }
    let sixteenths = (beat * 4.0).round() as i64;
    Some((sixteenths, beat - sixteenths as f64 / 4.0))
}

/// Formats a beat offset as the bar.beat.sixteenth position producers see in
/// Live. The raw beat value stays in the payload; a remainder is the note's
/// distance off the sixteenth grid, shown rather than rounded away.
fn musical_position(beat: f64, grid: &Grid) -> Option<String> {
    let (sixteenths, remainder) = nearest_sixteenth(beat)?;
    let bar = sixteenths.div_euclid(grid.sixteenths_per_bar) + 1;
    let in_bar = sixteenths.rem_euclid(grid.sixteenths_per_bar);
    let position = format!(
        "{}.{}.{}",
        bar,
        in_bar / grid.sixteenths_per_beat + 1,
        in_bar % grid.sixteenths_per_beat + 1
    );
    if remainder.abs() <= 0.0001 {
        return Some(position);
    }
    let sign = if remainder.is_sign_negative() { "-" } else { "+" };
    let amount = format!("{:.6}", remainder.abs())
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_owned();
    Some(format!("{position} {sign} {amount} beats"))
}

/// The note value a duration is, when it is one. Anything else keeps only
/// its raw beats: "2/1 note" is not a name a producer uses for a two-bar
/// pad, and "3/4 note" reads as a time signature. Independent of the
/// signature, so it is present whether or not positions are.
fn duration_notation(duration: f64) -> Option<String> {
    if !duration.is_finite() || duration <= 0.0 {
        return None;
    }
    let sixteenths = (duration * 4.0).round() as i64;
    if (duration - sixteenths as f64 / 4.0).abs() > 0.0001 {
        return None;
    }
    let name = match sixteenths {
        1 => "1/16 note",
        2 => "1/8 note",
        3 => "dotted 1/8 note",
        4 => "1/4 note",
        6 => "dotted 1/4 note",
        8 => "1/2 note",
        12 => "dotted 1/2 note",
        16 => "whole note",
        _ => return None,
    };
    Some(name.to_owned())
}

/// Bounds model output because positions roughly double each note's later round-trip cost.
/// Keeps earliest notes and reports omissions, matching `get_arrangement`.
const MAX_NOTES_FOR_MODEL: usize = 1024;

fn trim_notes_for_model(notes: &mut Vec<clip_notes::Note>) -> Option<String> {
    let omitted = notes.len().saturating_sub(MAX_NOTES_FOR_MODEL);
    if omitted == 0 {
        return None;
    }
    notes.truncate(MAX_NOTES_FOR_MODEL);
    Some(format!(
        "model_output_limited_to_{MAX_NOTES_FOR_MODEL}_notes: omitted {omitted} later notes"
    ))
}

fn joined_reason(first: Option<String>, second: Option<String>) -> Option<String> {
    match (first, second) {
        (Some(a), Some(b)) => Some(format!("{a}; {b}")),
        (a, b) => a.or(b),
    }
}

fn notes_payload(
    notes: &[clip_notes::Note],
    signature: Option<(i64, i64)>,
    timeline_start: Option<f64>,
) -> serde_json::Value {
    let mut payload = serde_json::to_value(notes).unwrap_or(serde_json::Value::Null);
    let grid = signature.and_then(grid);
    let Some(items) = payload.as_array_mut() else {
        return payload;
    };
    for (item, note) in items.iter_mut().zip(notes) {
        let Some(object) = item.as_object_mut() else {
            continue;
        };
        if let Some(notation) = duration_notation(note.duration) {
            object.insert("duration_notation".into(), json!(notation));
        }
        let Some(grid) = grid.as_ref() else {
            continue;
        };
        if let Some(position) = musical_position(note.start, grid) {
            object.insert("clip_position".into(), json!(position));
        }
        if let Some(position) =
            timeline_start.and_then(|start| musical_position(start + note.start, grid))
        {
            object.insert("timeline_position".into(), json!(position));
        }
    }
    payload
}

/// Where a source note first sounds in the song, or `None` when it never does
/// inside this placement. Playback starts at the start marker; a looping clip
/// wraps from its loop end back to its loop start, so a note before the marker
/// can first sound on the second pass.
fn first_sounding(
    note: f64,
    start: f64,
    length: f64,
    marker: f64,
    region: Option<&clip_notes::LoopRegion>,
) -> Option<f64> {
    let first_pass_end = region.map_or(f64::INFINITY, |r| r.end_beats);
    let offset = if note >= marker && note < first_pass_end {
        note - marker
    } else {
        let r = region?;
        if note < r.start_beats || note >= r.end_beats || marker >= r.end_beats {
            return None;
        }
        (r.end_beats - marker) + (note - r.start_beats)
    };
    (offset < length).then_some(start + offset)
}

/// The optional `start_beats`/`end_beats` song range; a missing bound is the
/// open end of the timeline. `Err` for a bound that is not a usable number.
fn beat_range(args: &serde_json::Value) -> Result<Option<(f64, f64)>, ()> {
    let bound = |name: &str, open: f64| args.get(name).map_or(Some(open), |v| v.as_f64().filter(|b| b.is_finite()));
    match (args.get("start_beats"), args.get("end_beats")) {
        (None, None) => Ok(None),
        _ => match (bound("start_beats", 0.0), bound("end_beats", f64::INFINITY)) {
            (Some(start), Some(end)) if start >= 0.0 && end > start => Ok(Some((start, end))),
            _ => Err(()),
        },
    }
}

/// Pass starts listed for the model; `loop_passes` still counts them all.
const MAX_LISTED_PASSES: usize = 32;

/// How many of `from`, `from + period`, ... fall before `end`.
fn repeats_before(from: f64, period: f64, end: f64) -> usize {
    if from >= end || period <= 0.0 {
        return usize::from(from < end);
    }
    // Shaved so a pass that would start exactly at `end` is not counted.
    ((end - from) / period - 1e-9).ceil() as usize
}

/// The first wrap from the loop end back to the loop start, in song beats,
/// or `None` when the marker sits past the loop and nothing wraps.
fn first_wrap(start: f64, marker: f64, region: &clip_notes::LoopRegion) -> Option<f64> {
    (marker < region.end_beats).then_some(start + (region.end_beats - marker))
}

fn loop_pass_count(start: f64, length: f64, marker: f64, region: &clip_notes::LoopRegion) -> usize {
    let period = region.end_beats - region.start_beats;
    1 + first_wrap(start, marker, region).map_or(0, |wrap| repeats_before(wrap, period, start + length))
}

/// Where each pass through the loop begins in the song, at most
/// `MAX_LISTED_PASSES` of them: the placement start, then every wrap.
fn loop_pass_starts(start: f64, length: f64, marker: f64, region: &clip_notes::LoopRegion) -> Vec<f64> {
    let period = region.end_beats - region.start_beats;
    let count = loop_pass_count(start, length, marker, region).min(MAX_LISTED_PASSES);
    let wrap = first_wrap(start, marker, region).unwrap_or(start);
    std::iter::once(start).chain((0..).map(|k| wrap + k as f64 * period)).take(count).collect()
}

/// Every song beat a source note sounds at inside this placement, in order:
/// its first sounding, then once per wrap for a note inside the loop.
fn sounding_times(
    note: f64,
    start: f64,
    length: f64,
    marker: f64,
    region: Option<&clip_notes::LoopRegion>,
) -> impl Iterator<Item = f64> {
    let period = region
        .filter(|r| note >= r.start_beats && note < r.end_beats)
        .map(|r| r.end_beats - r.start_beats)
        .filter(|p| *p > 0.0);
    let end = start + length;
    first_sounding(note, start, length, marker, region).into_iter().flat_map(move |first| {
        let repeats = period.map_or(1, |p| repeats_before(first, p, end));
        (0..repeats).map(move |k| first + k as f64 * period.unwrap_or(0.0))
    })
}

/// The one-based loop pass a song beat falls in: the first runs from the
/// placement start to the first wrap, each later one a full loop.
fn pass_of(beat: f64, start: f64, marker: f64, region: Option<&clip_notes::LoopRegion>) -> usize {
    let Some((region, wrap)) = region.and_then(|r| Some((r, first_wrap(start, marker, r)?))) else {
        return 1;
    };
    let period = region.end_beats - region.start_beats;
    if beat < wrap || period <= 0.0 {
        return 1;
    }
    2 + ((beat - wrap) / period + 1e-9).floor() as usize
}

/// Played notes listed for the model; past it the clip is shown once.
const MAX_UNROLLED_NOTES: usize = 256;

/// Why a read falls back to listing each source note once.
enum SourceView {
    TooMany,
    Unplaceable,
    Muted,
    /// A note_offset page or a partial read: the source notes as asked.
    Paged,
}

/// A note that can sound: unmuted, and with a chance to play above zero.
fn can_sound(note: &clip_notes::Note) -> bool {
    !note.mute && note.probability > 0.0
}

/// The unmuted notes as they sound in the song, in order, each once per loop
/// pass: the list a producer hears. A clip listed once reads as one pass.
fn played_notes(
    notes: &clip_notes::ClipNotes,
    signature: Option<(i64, i64)>,
    start: f64,
    length: f64,
    range: Option<(f64, f64)>,
) -> Result<Vec<serde_json::Value>, SourceView> {
    let (Some(marker), Some(grid)) = (notes.source_start_beats, signature.and_then(grid)) else {
        return Err(SourceView::Unplaceable);
    };
    let region = notes.loop_region.as_ref();
    let mut played: Vec<(f64, &clip_notes::Note)> = notes
        .notes
        .iter()
        .filter(|n| can_sound(n))
        .flat_map(|n| sounding_times(n.start, start, length, marker, region).map(move |t| (t, n)))
        .filter(|(t, _)| range.is_none_or(|(from, to)| *t >= from && *t < to))
        .take(MAX_UNROLLED_NOTES + 1)
        .collect();
    if played.len() > MAX_UNROLLED_NOTES {
        return Err(SourceView::TooMany);
    }
    played.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.pitch.cmp(&b.1.pitch)));
    Ok(played
        .into_iter()
        .map(|(beat, note)| {
            let mut item = notes_payload(std::slice::from_ref(note), signature, None)[0].take();
            let object = item.as_object_mut().unwrap();
            object.remove("start");
            object.remove("mute");
            if let Some(position) = musical_position(beat, &grid) {
                object.insert("timeline_position".into(), json!(position));
            }
            object.insert("pass".into(), json!(pass_of(beat, start, marker, region)));
            item
        })
        .collect())
}

/// A placement's loop passes in words, shared by MIDI notes and samples:
/// the loop's size ("1-bar"), how often it plays ("2 times"), the bars it
/// spans, and "; the last pass is cut short" when a pass is partial.
struct PassWords {
    size: String,
    times: String,
    span: String,
    partial: String,
}

/// "bar 2" or "bars 2-3": one-based, the last the bar the placement ends inside.
fn bar_span(start: f64, length: f64, beats_per_bar: f64) -> String {
    let first = (start / beats_per_bar).floor() as i64 + 1;
    let last = ((start + length) / beats_per_bar - 1e-9).ceil() as i64;
    if last <= first { format!("bar {first}") } else { format!("bars {first}-{last}") }
}

fn pass_words(
    signature: (i64, i64),
    start: f64,
    length: f64,
    marker: f64,
    passes: usize,
    region: &clip_notes::LoopRegion,
) -> Option<PassWords> {
    let beats_per_bar = beats_per_bar(signature)?;
    let period = region.end_beats - region.start_beats;
    let bars = period / beats_per_bar;
    let size = if (bars - bars.round()).abs() < 1e-9 { format!("{}-bar", bars.round()) } else { format!("{period}-beat") };
    // Spell out total passes vs repeat count so "played 2 times" is not paraphrased as "repeated twice".
    let times = match passes {
        1 => "once (0 repeats)".to_owned(),
        2 => "2 times total (plays once, repeats once)".to_owned(),
        n => format!("{n} times total (plays once, repeats {} times)", n - 1),
    };
    // A pass that does not hold the whole loop does not play all of it.
    let mut partial = Vec::new();
    if marker > region.start_beats + 1e-9 && marker < region.end_beats {
        partial.push("the first pass starts mid-loop");
    }
    let last_pass_end = first_wrap(start, marker, region).map(|wrap| wrap + (passes - 1) as f64 * period);
    if last_pass_end.is_some_and(|end| start + length < end - 1e-9) {
        partial.push("the last pass is cut short");
    }
    let partial = if partial.is_empty() { String::new() } else { format!("; {}", partial.join(" and ")) };
    Some(PassWords { size, times, span: bar_span(start, length, beats_per_bar), partial })
}

/// The loop in words, such as "a 1-bar loop of 4 notes played 2 times, bars
/// 2-3". Models quote a ready sentence; they do not reliably add up passes.
fn loop_summary(
    notes: &clip_notes::ClipNotes,
    signature: (i64, i64),
    start: f64,
    length: f64,
    marker: f64,
    passes: usize,
    region: &clip_notes::LoopRegion,
) -> Option<String> {
    let PassWords { size, times, span, partial } = pass_words(signature, start, length, marker, passes, region)?;
    let count = notes.notes.iter().filter(|n| can_sound(n) && n.start >= region.start_beats && n.start < region.end_beats).count();
    let notes_word = if count == 1 { "note" } else { "notes" };
    Some(format!("a {size} loop of {count} {notes_word} played {times}, {span}{partial}"))
}

/// The loop's passes: how many there are and where each begins in the song.
fn add_loop_passes(
    payload: &mut serde_json::Value,
    notes: &clip_notes::ClipNotes,
    signature: Option<(i64, i64)>,
    start: f64,
    length: f64,
) {
    let (Some(marker), Some(region)) = (notes.source_start_beats, notes.loop_region.as_ref()) else {
        return;
    };
    let passes = loop_pass_count(start, length, marker, region);
    payload["loop_passes"] = json!(passes);
    payload["loop_repeats"] = json!(passes.saturating_sub(1));
    if let Some(summary) = signature.and_then(|signature| loop_summary(notes, signature, start, length, marker, passes, region)) {
        payload["loop"] = json!(summary);
    }
    if let Some(grid) = signature.and_then(grid) {
        let starts: Vec<_> = loop_pass_starts(start, length, marker, region)
            .into_iter()
            .filter_map(|beat| musical_position(beat, &grid))
            .collect();
        payload["loop_pass_starts"] = json!(starts);
    }
}

fn arrangement_note_payload(
    notes: &clip_notes::ClipNotes,
    signature: Option<(i64, i64)>,
    start: f64,
    length: f64,
) -> serde_json::Value {
    let mut payload = notes_payload(&notes.notes, signature, None);
    let grid = signature.and_then(grid);
    for (item, note) in payload.as_array_mut().unwrap().iter_mut().zip(&notes.notes) {
        let first = notes
            .source_start_beats
            .and_then(|marker| first_sounding(note.start, start, length, marker, notes.loop_region.as_ref()));
        if let Some(position) = first.zip(grid.as_ref()).and_then(|(beat, grid)| musical_position(beat, grid)) {
            item["timeline_position"] = json!(position);
        }
    }
    payload
}

/// The get_arrangement_notes result: the played view when it can be listed,
/// else the source notes from `note_offset`. Also returns why output was
/// trimmed, if it was.
fn arrangement_notes_payload(
    mut result: arrangement::ArrangementClipNotes,
    signature: Option<(i64, i64)>,
    note_offset: usize,
    range: Option<(f64, f64)>,
) -> (serde_json::Value, Option<String>) {
    let source_complete = result.notes.missing_reason.is_none();
    let total_read = result.notes.notes.len();
    let played = if result.muted {
        Err(SourceView::Muted)
    } else if note_offset == 0 && source_complete {
        played_notes(&result.notes, signature, result.start, result.length, range)
    } else {
        Err(SourceView::Paged)
    };
    let mut payload = json!({
        "source_start_beats": result.notes.source_start_beats,
        "note_range": result.notes.note_range.as_ref().map(|range| loop_region_payload(range.start_beats, range.end_beats, signature)),
        "name": result.name,
        "start_beats": result.start,
        "length_beats": result.length,
        "muted": result.muted,
        "is_midi": result.is_midi,
        "loop_region": result.loop_region.map(|region| {
            loop_region_payload(region.start_beats, region.end_beats, signature)
        }),
    });
    // A partial read holds only the notes that arrived, not the clip's total.
    if source_complete {
        payload["source_notes"] = json!(total_read);
    }
    if let Some((from, to)) = range {
        payload["range"] = json!({ "start_beats": from, "end_beats": to.is_finite().then_some(to) });
    }
    // Before the source view pages the notes: the loop is all of them.
    add_loop_passes(&mut payload, &result.notes, signature, result.start, result.length);
    let trimmed = match played {
        Ok(list) => {
            payload["view"] = json!("played");
            payload["count"] = json!(list.len());
            payload["notes"] = json!(list);
            let mut muted: Vec<_> = result.notes.notes.iter().filter(|n| n.mute).cloned().collect();
            let trimmed = trim_notes_for_model(&mut muted);
            if !muted.is_empty() {
                let listed = notes_payload(&muted, signature, None);
                payload["muted_notes"] = json!(listed.as_array().unwrap().iter().map(|n| json!({
                    "note": n["note"], "pitch": n["pitch"], "clip_position": n["clip_position"],
                })).collect::<Vec<_>>());
            }
            trimmed
        }
        Err(why) => {
            result.notes.notes.drain(..note_offset.min(total_read));
            let next_note_offset = (source_complete && total_read.saturating_sub(note_offset) > MAX_NOTES_FOR_MODEL)
                .then_some(note_offset + MAX_NOTES_FOR_MODEL);
            let trimmed = trim_notes_for_model(&mut result.notes.notes);
            payload["view"] = json!("source");
            let reason = match why {
                SourceView::TooMany => Some(format!("more than {MAX_UNROLLED_NOTES} notes sound here; supply start_beats and end_beats to list a section as it plays")),
                SourceView::Muted => Some("the clip is muted, so none of its notes sound".to_owned()),
                SourceView::Unplaceable => Some("the time signature or the clip's start marker is unknown, so the notes cannot be placed in the song".to_owned()),
                SourceView::Paged => None,
            };
            if let Some(reason) = reason {
                payload["view_reason"] = json!(reason);
            }
            payload["note_offset"] = json!(note_offset);
            payload["next_note_offset"] = json!(next_note_offset);
            payload["count"] = json!(result.notes.notes.len());
            payload["notes"] = arrangement_note_payload(&result.notes, signature, result.start, result.length);
            trimmed
        }
    };
    add_bar_timing(&mut payload, result.start, result.length, signature);
    if let Some((groove_name, amount)) = &result.notes.groove {
        payload["groove"] = json!({
            "name": groove_name,
            "amount_percent": (amount * 100.0).round() as i64,
        });
    }
    if let Some(region) = &result.notes.loop_region {
        // Omit repeats_every_* when the placement plays only one pass and never wraps.
        if payload["loop_passes"].as_u64().is_none_or(|p| p > 1) {
            let period = region.end_beats - region.start_beats;
            payload["repeats_every_beats"] = json!(period);
            if let Some(bars) = signature.and_then(beats_per_bar) {
                payload["repeats_every_bars"] = json!(period / bars);
            }
        }
    }
    (payload, trimmed)
}

fn loop_region_payload(
    start_beats: f64,
    end_beats: f64,
    signature: Option<(i64, i64)>,
) -> serde_json::Value {
    let mut payload = json!({ "start_beats": start_beats, "end_beats": end_beats });
    let Some(grid) = signature.and_then(grid) else {
        return payload;
    };
    if let Some(position) = musical_position(start_beats, &grid) {
        payload["start_position"] = json!(position);
    }
    if let Some(position) = musical_position(end_beats, &grid) {
        payload["end_position"] = json!(position);
    }
    payload
}

/// Adds producer-facing bar labels without replacing the unambiguous beat
/// values the OSC protocol carries.
fn arrangement_payload(
    map: &arrangement::ArrangementMap,
    signature: Option<(i64, i64)>,
) -> serde_json::Value {
    let mut payload = json!({ "tracks": map.tracks, "missing": map.missing });
    let Some((numerator, denominator)) = signature else {
        return payload;
    };
    let (Some(beats_per_bar), Some(grid)) =
        (beats_per_bar((numerator, denominator)), grid((numerator, denominator)))
    else {
        return payload;
    };
    payload["time_signature"] = json!({ "numerator": numerator, "denominator": denominator });
    payload["bar_positions_assume_current_signature"] = json!(true);
    let Some(tracks) = payload["tracks"].as_array_mut() else {
        return payload;
    };
    for track in tracks {
        let Some(clips) = track["clips"].as_array_mut() else {
            continue;
        };
        let mut first_audible: Option<f64> = None;
        for clip in clips {
            let (Some(start), Some(length)) =
                (clip["start_beats"].as_f64(), clip["length_beats"].as_f64())
            else {
                continue;
            };
            if let Some(position) = musical_position(start, &grid) {
                clip["start_position"] = json!(position);
            }
            if let Some(position) = musical_position(start + length, &grid) {
                clip["end_position"] = json!(position);
            }
            clip["length_bars"] = json!(length / beats_per_bar);
            let loop_beats = clip["loop_region"]["end_beats"].as_f64().zip(clip["loop_region"]["start_beats"].as_f64());
            if let Some((end, start)) = loop_beats {
                clip["repeats_every_bars"] = json!((end - start) / beats_per_bar);
            }
            if clip["muted"] == json!(false) && first_audible.is_none_or(|first| start < first) {
                first_audible = Some(start);
            }
        }
        if let Some(position) = first_audible.and_then(|start| musical_position(start, &grid)) {
            track["first_unmuted_start"] = json!(position);
        }
    }
    payload
}

/// The producer's locators as the SECTIONS line has them, in song order. `None` when the mirror
/// holds no whole reply: a list cut to one datagram files a late placement under the wrong locator.
fn locators(coalescer: &Mutex<Coalescer>) -> Option<Vec<(String, f64)>> {
    let args = coalescer.lock().ok()?.lookup("/live/mixingpal/get/cue_points", &[])?.args;
    let (total, pairs) = args.split_first()?;
    let mut locators = pairs
        .chunks(2)
        .map(|pair| match pair {
            [name, time] => Some((name.as_str()?.to_owned(), time.as_f64()?)),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    if total.as_u64()? != locators.len() as u64 {
        return None;
    }
    locators.sort_by(|a, b| a.1.total_cmp(&b.1));
    Some(locators)
}

/// Gives each placement the fenced names of the sections it overlaps, in song
/// order. A section runs from its locator to the next, the last to the end.
fn add_sections(payload: &mut serde_json::Value, locators: &[(String, f64)]) {
    if locators.is_empty() {
        return;
    }
    // Sixteenths, as the SECTIONS line snaps its bars, so a clip that ends a
    // hair past a locator does not play in that locator's section.
    let snap = |beat: f64| (beat * 4.0).round();
    let Some(tracks) = payload["tracks"].as_array_mut() else {
        return;
    };
    for clip in tracks.iter_mut().filter_map(|t| t["clips"].as_array_mut()).flatten() {
        let (Some(start), Some(length)) = (clip["start_beats"].as_f64(), clip["length_beats"].as_f64()) else {
            continue;
        };
        let sections: Vec<String> = locators
            .iter()
            .enumerate()
            .filter(|(i, (_, from))| {
                let to = locators.get(i + 1).map_or(f64::INFINITY, |(_, to)| *to);
                snap(start).max(snap(*from)) < snap(start + length).min(snap(to))
            })
            .map(|(_, (name, _))| fence::fence(name))
            .collect();
        clip["sections"] = json!(sections);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DrumPad {
    /// Fenced pad name (as `rack_contents` produces it).
    name: String,
    /// Fenced sample file name when Live exposes one.
    sample_name: Option<String>,
    muted: bool,
    soloed: bool,
}

struct TrackInstrumentContext {
    pre_midi_effects: Option<Vec<String>>,
    drum_pads: std::collections::BTreeMap<i32, DrumPad>,
    instrument_bypassed: bool,
}

fn collect_drum_pads(chains: &[rack_contents::RackChain]) -> std::collections::BTreeMap<i32, DrumPad> {
    let mut pads: std::collections::BTreeMap<i32, DrumPad> = std::collections::BTreeMap::new();
    for chain in chains {
        let Some(pitch) = chain.note else { continue };
        pads.entry(pitch)
            .and_modify(|existing| {
                if existing.name != chain.name {
                    let a = existing.name.trim_matches(['«', '»']);
                    let b = chain.name.trim_matches(['«', '»']);
                    if !a.split(" + ").any(|part| part == b) {
                        existing.name = fence::fence(&format!("{a} + {b}"));
                    }
                }
                if existing.sample_name.is_none() {
                    existing.sample_name = chain.sample_name.clone();
                }
                // A multi-layer pad is only effectively muted if every layer is muted.
                existing.muted &= chain.muted;
                existing.soloed |= chain.soloed;
            })
            .or_insert_with(|| DrumPad {
                name: chain.name.clone(),
                sample_name: chain.sample_name.clone(),
                muted: chain.muted,
                soloed: chain.soloed,
            });
    }
    pads
}

async fn track_instrument_context(query: Arc<LiveQuery>, track: i32) -> TrackInstrumentContext {
    let map = device_chains::get_device_chains_range(
        query.clone(),
        track,
        track + 1,
        0,
        256,
        device_chains::QUERY_TIMEOUT,
    )
    .await;
    let Some(chain) = map.tracks.into_iter().next() else {
        return TrackInstrumentContext {
            pre_midi_effects: None,
            drum_pads: std::collections::BTreeMap::new(),
            instrument_bypassed: false,
        };
    };
    let has_any_instrument = chain
        .kinds
        .iter()
        .any(|(kind, _)| *kind == device_chains::INSTRUMENT);
    let has_active_instrument = chain
        .kinds
        .iter()
        .any(|(kind, active)| *kind == device_chains::INSTRUMENT && *active);
    let active_rack_instrument = chain
        .kinds
        .iter()
        .zip(&chain.racks)
        .enumerate()
        .find(|(_, ((kind, active), is_rack))| {
            *kind == device_chains::INSTRUMENT && *active && **is_rack
        })
        .map(|(i, _)| (i, false));
    let rack_instrument = active_rack_instrument.or_else(|| {
        chain
            .kinds
            .iter()
            .zip(&chain.racks)
            .enumerate()
            .find(|(_, ((kind, _), is_rack))| *kind == device_chains::INSTRUMENT && **is_rack)
            .map(|(i, _)| (i, true))
    });
    let mut instrument_bypassed = has_any_instrument && !has_active_instrument;
    let pre_midi_effects = Some(effects_before_instrument(chain.devices, chain.kinds));
    let mut drum_pads = std::collections::BTreeMap::new();
    if let Some((inst_idx, _)) = rack_instrument {
        let top_path = DevicePath::parse(Some(&json!([inst_idx])));
        if let Some(top_path) = top_path {
            if let Ok(top) = rack_contents::get_rack_contents(
                &query,
                track,
                &top_path,
                0,
                0,
                rack_contents::QUERY_TIMEOUT,
            )
            .await
            {
                drum_pads = collect_drum_pads(&top.chains);
                // If an Instrument Rack wraps a Drum Rack, descend one level (prefer active).
                if drum_pads.is_empty() && top.is_rack == Some(true) {
                    let mut fallback_bypassed: Option<(usize, usize)> = None;
                    for c in top.chains.iter().take(8) {
                        let active_pos = c.devices.iter().position(|d| {
                            d.contains(device_chains::RACK_SUFFIX)
                                && d.contains("[instrument]")
                                && !d.contains("[off]")
                        });
                        let Some(dev_idx) = active_pos else {
                            if fallback_bypassed.is_none() {
                                if let Some(off_pos) = c.devices.iter().position(|d| {
                                    d.contains(device_chains::RACK_SUFFIX)
                                        && d.contains("[instrument]")
                                }) {
                                    fallback_bypassed = Some((c.index, off_pos));
                                }
                            }
                            continue;
                        };
                        let Some(nested_path) = DevicePath::parse(Some(&json!([inst_idx, c.index, dev_idx]))) else {
                            continue;
                        };
                        if let Ok(nested) = rack_contents::get_rack_contents(
                            &query,
                            track,
                            &nested_path,
                            0,
                            0,
                            rack_contents::QUERY_TIMEOUT,
                        )
                        .await
                        {
                            let found = collect_drum_pads(&nested.chains);
                            if !found.is_empty() {
                                drum_pads = found;
                                break;
                            }
                        }
                    }
                    if drum_pads.is_empty() {
                        if let Some((c_idx, dev_idx)) = fallback_bypassed {
                            if let Some(nested_path) = DevicePath::parse(Some(&json!([inst_idx, c_idx, dev_idx]))) {
                                if let Ok(nested) = rack_contents::get_rack_contents(
                                    &query,
                                    track,
                                    &nested_path,
                                    0,
                                    0,
                                    rack_contents::QUERY_TIMEOUT,
                                )
                                .await
                                {
                                    let found = collect_drum_pads(&nested.chains);
                                    if !found.is_empty() {
                                        drum_pads = found;
                                        instrument_bypassed = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    TrackInstrumentContext {
        pre_midi_effects,
        drum_pads,
        instrument_bypassed,
    }
}

fn annotate_note_array_with_pads(
    items: &mut [serde_json::Value],
    pads: &std::collections::BTreeMap<i32, DrumPad>,
) {
    for item in items {
        let Some(object) = item.as_object_mut() else { continue };
        let Some(pitch) = object.get("pitch").and_then(|v| v.as_i64()).and_then(|p| i32::try_from(p).ok()) else {
            continue;
        };
        let Some(pad) = pads.get(&pitch) else { continue };
        object.insert("pad".into(), json!(pad.name));
        if let Some(sample) = &pad.sample_name {
            if sample != &pad.name {
                object.insert("sample".into(), json!(sample));
            }
        }
        if pad.muted {
            object.insert("pad_muted".into(), json!(true));
        }
        if pad.soloed {
            object.insert("pad_soloed".into(), json!(true));
        }
    }
}

fn add_drum_pad_context(
    payload: &mut serde_json::Value,
    pads: &std::collections::BTreeMap<i32, DrumPad>,
) {
    if pads.is_empty() {
        return;
    }
    if let Some(notes) = payload.get_mut("notes").and_then(|v| v.as_array_mut()) {
        annotate_note_array_with_pads(notes, pads);
    }
    if let Some(muted) = payload.get_mut("muted_notes").and_then(|v| v.as_array_mut()) {
        annotate_note_array_with_pads(muted, pads);
    }
    let Some(notes) = payload.get("notes").and_then(|v| v.as_array()) else {
        return;
    };
    if notes.len() > MAX_UNROLLED_NOTES {
        return;
    }
    let is_arrangement_source = payload.get("view").and_then(|v| v.as_str()) == Some("source");
    let placement_unplaceable = payload
        .get("view_reason")
        .and_then(|v| v.as_str())
        .is_some_and(|r| r.contains("cannot be placed"));
    let can_filter_by_timeline = is_arrangement_source
        && !placement_unplaceable
        && (payload.get("time_signature").is_some()
            && payload.get("source_start_beats").and_then(|v| v.as_f64()).is_some()
            || notes.iter().any(|n| n.get("timeline_position").is_some()));
    let mut grouped: std::collections::BTreeMap<i32, (String, Vec<String>, i64, i64)> =
        std::collections::BTreeMap::new();
    for item in notes {
        if item.get("mute").and_then(|v| v.as_bool()) == Some(true) {
            continue;
        }
        let prob = item.get("probability").and_then(|v| v.as_f64());
        if prob.is_some_and(|p| p <= 0.0) {
            continue;
        }
        // In Arrangement source view (when placement was computable), notes without
        // timeline_position never sound in the placement.
        if can_filter_by_timeline && item.get("timeline_position").is_none() {
            continue;
        }
        let Some(pitch) = item.get("pitch").and_then(|v| v.as_i64()).and_then(|p| i32::try_from(p).ok()) else {
            continue;
        };
        let note_label = item
            .get("note")
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .unwrap_or_else(|| clip_notes::ableton_note_name(pitch));
        let pos = item
            .get("timeline_position")
            .or_else(|| item.get("clip_position"))
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .or_else(|| item.get("start").and_then(|v| v.as_f64()).map(|b| format!("{b}b")))
            .unwrap_or_default();
        let vel = item.get("velocity").and_then(|v| v.as_f64()).map(|v| v.round() as i64).unwrap_or(0);
        let hit = match prob {
            Some(p) if p < 1.0 => format!("{pos} (v{vel}, p={p:.2})"),
            _ => format!("{pos} (v{vel})"),
        };
        grouped
            .entry(pitch)
            .and_modify(|(_, hits, min_v, max_v)| {
                hits.push(hit.clone());
                *min_v = (*min_v).min(vel);
                *max_v = (*max_v).max(vel);
            })
            .or_insert_with(|| (note_label, vec![hit], vel, vel));
    }
    let pattern: Vec<serde_json::Value> = grouped
        .iter()
        .map(|(pitch, (note_label, hits, min_v, max_v))| {
            let mut row = json!({
                "note": note_label,
                "pitch": pitch,
                "hits": hits,
                "velocities": { "min": min_v, "max": max_v },
            });
            if let Some(pad) = pads.get(pitch) {
                row["pad"] = json!(pad.name);
                if let Some(sample) = &pad.sample_name {
                    if sample != &pad.name {
                        row["sample"] = json!(sample);
                    }
                }
                if pad.muted {
                    row["pad_muted"] = json!(true);
                }
                if pad.soloed {
                    row["pad_soloed"] = json!(true);
                }
            }
            row
        })
        .collect();
    payload["drum_pattern"] = json!(pattern);

    let unused: Vec<String> = pads
        .iter()
        .filter(|(pitch, _)| !grouped.contains_key(pitch))
        .take(32)
        .map(|(pitch, pad)| format!("{} ({})", pad.name, clip_notes::ableton_note_name(*pitch)))
        .collect();
    if !unused.is_empty() {
        payload["unused_pads"] = json!(unused);
    }
}

/// Summarizes the sounding pitch range of non-drum MIDI clips with explicit MIDI
/// numbers and Ableton's middle-C anchor (C3 = MIDI 60) so register comparisons
/// do not confuse Ableton octaves with scientific pitch (C4 = MIDI 60).
fn add_pitch_summary(payload: &mut serde_json::Value, is_drum_rack: bool) {
    if is_drum_rack {
        return;
    }
    let Some(notes) = payload.get("notes").and_then(|v| v.as_array()) else {
        return;
    };
    let is_arrangement_source = payload.get("view").and_then(|v| v.as_str()) == Some("source");
    let placement_unplaceable = payload
        .get("view_reason")
        .and_then(|v| v.as_str())
        .is_some_and(|r| r.contains("cannot be placed"));
    let can_filter_by_timeline = is_arrangement_source
        && !placement_unplaceable
        && (payload.get("time_signature").is_some()
            && payload.get("source_start_beats").and_then(|v| v.as_f64()).is_some()
            || notes.iter().any(|n| n.get("timeline_position").is_some()));

    let mut pitches = std::collections::BTreeSet::new();
    for item in notes {
        if item.get("mute").and_then(|v| v.as_bool()) == Some(true) {
            continue;
        }
        if item.get("probability").and_then(|v| v.as_f64()).is_some_and(|p| p <= 0.0) {
            continue;
        }
        if can_filter_by_timeline && item.get("timeline_position").is_none() {
            continue;
        }
        if let Some(pitch) = item.get("pitch").and_then(|v| v.as_i64()).and_then(|p| i32::try_from(p).ok()) {
            pitches.insert(pitch);
        }
    }
    let (Some(&min_pitch), Some(&max_pitch)) = (pitches.first(), pitches.last()) else {
        return;
    };
    let mut summary = json!({
        "lowest": format!("{} (MIDI {min_pitch})", clip_notes::ableton_note_name(min_pitch)),
        "highest": format!("{} (MIDI {max_pitch})", clip_notes::ableton_note_name(max_pitch)),
        "span_semitones": max_pitch - min_pitch,
        "ableton_middle_c": "C3 (MIDI 60)",
    });
    if pitches.len() <= 24 {
        let distinct: Vec<String> = pitches.iter().map(|&p| clip_notes::ableton_note_name(p)).collect();
        summary["distinct_notes"] = json!(distinct);
    } else {
        summary["distinct_pitch_count"] = json!(pitches.len());
    }
    payload["pitch_summary"] = summary;
}

/// Top-level MIDI effects that are on, ahead of the first instrument. A
/// switched-off effect changes nothing.
fn effects_before_instrument(devices: Vec<String>, kinds: Vec<(i32, bool)>) -> Vec<String> {
    devices
        .into_iter()
        .zip(kinds)
        .take_while(|(_, (kind, _))| *kind != device_chains::INSTRUMENT)
        .filter(|(_, (kind, active))| *kind == device_chains::MIDI_EFFECT && *active)
        .map(|(label, _)| label)
        .collect()
}

fn add_pre_midi_effects(payload: &mut serde_json::Value, effects: Option<Vec<String>>) {
    match effects {
        Some(effects) if effects.is_empty() => {}
        Some(effects) => payload["pre_midi_effects"] = json!(effects),
        None => payload["pre_midi_effects_unread"] = json!(true),
    }
}

fn add_bar_timing(
    payload: &mut serde_json::Value,
    start_beats: f64,
    length_beats: f64,
    signature: Option<(i64, i64)>,
) {
    let Some((numerator, denominator)) = signature else {
        return;
    };
    let (Some(beats_per_bar), Some(grid)) =
        (beats_per_bar((numerator, denominator)), grid((numerator, denominator)))
    else {
        return;
    };
    payload["time_signature"] = json!({ "numerator": numerator, "denominator": denominator });
    payload["bar_positions_assume_current_signature"] = json!(true);
    if let Some(position) = musical_position(start_beats, &grid) {
        payload["start_position"] = json!(position);
    }
    if let Some(position) = musical_position(start_beats + length_beats, &grid) {
        payload["end_position"] = json!(position);
    }
    payload["length_bars"] = json!(length_beats / beats_per_bar);
}

/// Reject an impossible track index before it becomes an OSC timeout.
///
/// The mirror is advisory: when it has not observed a count yet, a live tool
/// is still allowed to ask Live. When it *has* a non-negative count, though,
/// an index beyond it cannot become valid during this request and asking it
/// makes the model wait for the ordinary two-second no-reply timeout.
fn known_track_is_out_of_range(coalescer: &Mutex<Coalescer>, track: i64) -> bool {
    matches!(track_count(coalescer), Some(count) if count >= 0 && track >= count)
}

/// Whether the track under a paged query moved between two identity samples.
///
/// Abstains when the mirror never held the track to begin with: with nothing
/// to compare against, reporting a change would be a guess, and this is a
/// guard against inventing data rather than a licence to invent a warning.
fn topology_moved(before: &Option<serde_json::Value>, after: &Option<serde_json::Value>) -> bool {
    match (before, after) {
        (None, _) => false,
        // The track fell out of the mirror entirely: a delete that shrank
        // num_tracks past this index (see evict_tracks_at_or_beyond).
        (Some(_), None) => true,
        (Some(b), Some(a)) => b != a,
    }
}

/// Bounds the whole-set fan-out of `get_device_chains`, `get_clips`, and
/// `get_arrangement`.
///
/// The three are the only concurrency in this codebase sized by a mirrored
/// value: each spawns per-track tasks and samples one mirrored name per
/// track at each end of the fetch, all off a count the mirror handed over. A
/// corrupt or absurd count must not become that many tasks or that many
/// samples, so the count is clamped to this ONCE, on the `i64`, before the
/// fan-out, the identity brackets, or the `as i32` narrowing consume it.
/// Clamping later leaves each unclamped consumer holding the raw count, and
/// `as i32` alone WRAPS: `2^32 + 5` narrows to 5.
///
/// A real set is nowhere near this, and it is not unreachable either: only
/// Live Intro (16 tracks) and Lite (8) cap the count -- Standard and Suite
/// do not. A set past this is legal, so the result reports the truncation
/// instead of presenting the first `MAX_FANOUT_TRACKS` tracks as the set.
const MAX_FANOUT_TRACKS: i64 = 512;

/// Arrangement maps are an orientation tool, not a full-score export. A
/// model prompt with hundreds of thousands of placements is slow and causes
/// it to miss the musical evidence it did receive. Keep the earliest
/// placements and mark the result partial; callers can still drill into any
/// returned clip with `get_arrangement_notes`.
const MAX_ARRANGEMENT_CLIPS_FOR_MODEL: usize = 512;

fn offset_arg(args: &serde_json::Value, name: &str) -> Option<usize> {
    if args.get(name).is_none() {
        return Some(0);
    }
    int_arg(args, name).filter(|n| (0..=i64::from(i32::MAX)).contains(n)).map(|n| n as usize)
}

fn trim_arrangement_for_model(map: &mut arrangement::ArrangementMap) -> Option<String> {
    let mut remaining = MAX_ARRANGEMENT_CLIPS_FOR_MODEL;
    let mut omitted = 0usize;
    for track in &mut map.tracks {
        if track.clips.len() > remaining {
            omitted += track.clips.len() - remaining;
            track.next_clip_index = Some(track.clips[remaining].index as usize);
            track.clips.truncate(remaining);
            track.truncated = true;
        }
        remaining = remaining.saturating_sub(track.clips.len());
    }
    (omitted > 0).then(|| {
        format!(
            "model_output_truncated_to_first_{MAX_ARRANGEMENT_CLIPS_FOR_MODEL}_arrangement_clips: omitted {omitted} later placements; narrow start_beats/end_beats or request a track with its next_clip_index as clip_offset"
        )
    })
}

/// Whether a whole-set read's bracket -- `get_device_chains`'s, `get_clips`'s,
/// or `get_arrangement`'s -- caught a topology change.
///
/// A count comparison alone catches an add or a delete but misses a
/// same-count REORDER: the indices in the returned `TrackChain` (or
/// `TrackClips`) list would then silently name the wrong tracks' devices
/// (or clips), and the result would go back as a fresh, fully-formed answer
/// with nothing marking it wrong. So
/// this compares every sampled index's mirrored name too, via the same
/// `topology_moved` rule `get_clip_notes` and `get_device_params` use for
/// one track -- an index the mirror never held abstains rather than
/// reporting a change, exactly as `topology_moved` already does.
///
/// Sampling every index doubles the `track_identity` calls, not the OSC
/// traffic: `track_identity` and `track_count` both read the local mirror,
/// which is already kept warm by the periodic poll, so this costs nothing
/// on the wire.
///
/// NARROWED, NOT CLOSED, and bounded by mirror staleness -- do not read
/// this as a complete reorder guard. Every value it compares, names and
/// count alike, comes from the SAME mirror, which the poll refreshes about
/// every two seconds (`PollKind::TrackState`). So the guard fires only when
/// a poll lands between the two samples. A whole-set fetch finishes in
/// about one Live tick (~100 ms), so on a healthy set most calls sample
/// the same poll twice and see nothing; and a reorder in the up-to-2 s
/// window BEFORE the call is invisible to it entirely -- both samples read
/// identically stale names while the fetch reads Live's new ordering, and
/// the returned indices then pair against the stale index-to-name lines in
/// the context block.
///
/// It is kept because its coverage grows with exactly the calls that need
/// it. That COVERAGE -- not the residual -- is (fetch duration / poll
/// interval): about 5% for a ~100 ms fetch against a 2 s poll, which
/// leaves a residual of 1 - (fetch duration / poll interval), roughly
/// 95%. So the guard catches a small fraction of in-flight reorders and
/// is not a completeness guarantee. What it has going for it is that the
/// fraction rises with the calls that need it: a slow set -- timeouts,
/// retries, a fetch stretching toward the 2 s timeout -- is where a track
/// move is both most likely and most likely to be caught.
/// It costs nothing on the wire, so there is no case for dropping it.
/// Closing it properly needs a change Live tells us about, not one we
/// sample: see the spec's "A generation counter".
fn chains_moved(
    before_count: i64,
    after_count: Option<i64>,
    before: &[Option<serde_json::Value>],
    after: &[Option<serde_json::Value>],
) -> bool {
    after_count != Some(before_count) || before.iter().zip(after).any(|(b, a)| topology_moved(b, a))
}

/// Renders `get_rack_contents`'s payload.
///
/// `total_chains` and `is_rack` are omitted entirely when no window ever
/// decoded, rather than serialised as `null`: an explicit null still invites
/// the model to read something into the field, and `is_rack` is the field the
/// tool description makes load-bearing ("the result says which"). A
/// fabricated `false` there sends the model away from a Rack it should have
/// opened.
///
/// Extracted from the `execute` arm so the omission can be tested at all --
/// `RackContents` is never serialised as a struct, so its `skip_serializing_if`
/// attributes are belt-and-braces and this `if let` is the mechanism that
/// actually runs. Same reason `chain_map_reasons` below was extracted.
fn rack_payload(r: &rack_contents::RackContents) -> serde_json::Value {
    let mut payload = json!({ "chains": r.chains, "truncated": r.truncated, "next_offset": r.next_offset });
    if let Some(total) = r.total_chains {
        payload["total_chains"] = json!(total);
    }
    if let Some(is_rack) = r.is_rack {
        payload["is_rack"] = json!(is_rack);
    }
    payload
}

const MAX_MAP_BYTES: usize = 128 * 1024;
// Leave room for continuation fields and the ToolResult envelope/reasons.
const MAP_METADATA_RESERVE: usize = 24 * 1024;

fn fitting_prefix<T: serde::Serialize>(items: &[T], budget: &mut usize) -> usize {
    items.iter().take_while(|item| {
        let bytes = serde_json::to_vec(item).unwrap().len() + 1;
        if bytes > *budget { return false; }
        *budget -= bytes;
        true
    }).count()
}

/// Keeps the returns, the master, and as many tracks as fit the budget.
/// Returns the first track left out, which the model then reads alone.
fn trim_mixer_for_model(map: &mut mixer::MixerMap) -> Option<i32> {
    let mut tracks = std::mem::take(&mut map.tracks);
    let mut budget = MAX_MAP_BYTES.saturating_sub(MAP_METADATA_RESERVE + serde_json::to_vec(map).unwrap().len());
    let keep = fitting_prefix(&tracks, &mut budget);
    let first_left_out = tracks.get(keep).map(|t| t.track);
    tracks.truncate(keep);
    map.tracks = tracks;
    first_left_out
}

fn trim_clip_map_for_model(map: &mut clips::ClipMap) -> bool {
    let pages: Vec<_> = map.tracks.iter_mut().map(|track| std::mem::take(&mut track.clips)).collect();
    let mut budget = MAX_MAP_BYTES.saturating_sub(MAP_METADATA_RESERVE + serde_json::to_vec(map).unwrap().len());
    let mut trimmed = false;
    for (track, mut page) in map.tracks.iter_mut().zip(pages) {
        let keep = fitting_prefix(&page, &mut budget);
        if keep < page.len() {
            track.next_slot = Some(page[keep].slot);
            page.truncate(keep);
            trimmed = true;
        }
        track.clips = page;
    }
    trimmed
}

fn trim_chain_map_for_model(map: &mut device_chains::ChainMap) -> bool {
    let pages: Vec<_> = map.tracks.iter_mut().map(|track| std::mem::take(&mut track.devices)).collect();
    let mut budget = MAX_MAP_BYTES.saturating_sub(MAP_METADATA_RESERVE + serde_json::to_vec(map).unwrap().len());
    let mut trimmed = false;
    for (track, mut page) in map.tracks.iter_mut().zip(pages) {
        let keep = fitting_prefix(&page, &mut budget);
        if keep < page.len() {
            track.next_device_offset = Some(track.device_offset + keep);
            track.truncated = true;
            page.truncate(keep);
            trimmed = true;
        }
        track.devices = page;
    }
    trimmed
}

/// Assembles `get_device_chains`'s `missing_reason` from the three things
/// that can go partly wrong: a set larger than the fan-out cap, tracks that
/// did not answer at all, and tracks whose device names arrived without
/// their rack marks.
///
/// All three can hold at once, so they are joined rather than one
/// overwriting another. Extracted from the `execute` arm so it can be tested
/// without a connected fake -- inline, the rack-mark case had no test at all.
fn chain_map_reasons(
    num_tracks: i64,
    read_tracks: i64,
    missing: &[i32],
    flags_missing: &[i32],
) -> Option<String> {
    // The truncated tail is named as a count, not pushed into `missing` as
    // thousands of indices: `missing` means "asked, no usable answer", and
    // these were never asked.
    let mut reasons: Vec<String> = Vec::new();
    if num_tracks > read_tracks {
        reasons.push(format!(
            "truncated_to_first_{read_tracks}_tracks: the set has {num_tracks}"
        ));
    }
    if !missing.is_empty() {
        let names: Vec<String> = missing.iter().map(|t| t.to_string()).collect();
        reasons.push(format!("no_reply_for_tracks: {}", names.join(", ")));
    }
    if !flags_missing.is_empty() {
        let names: Vec<String> = flags_missing.iter().map(|t| t.to_string()).collect();
        reasons.push(format!(
            "rack_marks_unavailable_for_tracks: {} (their devices are listed, but which are Racks is unknown)",
            names.join(", ")
        ));
    }
    (!reasons.is_empty()).then(|| reasons.join("; "))
}

/// Assembles `get_clips`'s `missing_reason` from the three things that can go
/// partly wrong: a set larger than the fan-out cap, tracks that did not answer
/// at all, and tracks whose clips arrived without their MIDI flag.
///
/// All three can hold at once, so they are joined rather than one overwriting
/// another. Extracted from the `execute` arm for the same reason
/// `chain_map_reasons` was: inline, the flag case would have no test.
fn clip_map_reasons(
    num_tracks: i64,
    read_tracks: i64,
    missing: &[i32],
    midi_missing: &[i32],
) -> Option<String> {
    let mut reasons: Vec<String> = Vec::new();
    if num_tracks > read_tracks {
        reasons.push(format!(
            "truncated_to_first_{read_tracks}_tracks: the set has {num_tracks}"
        ));
    }
    if !missing.is_empty() {
        let names: Vec<String> = missing.iter().map(|t| t.to_string()).collect();
        reasons.push(format!("no_reply_for_tracks: {}", names.join(", ")));
    }
    if !midi_missing.is_empty() {
        let names: Vec<String> = midi_missing.iter().map(|t| t.to_string()).collect();
        reasons.push(format!(
            "midi_flag_unavailable_for_tracks: {} (their clips are listed, but whether the track is MIDI is unknown)",
            names.join(", ")
        ));
    }
    (!reasons.is_empty()).then(|| reasons.join("; "))
}

/// Assembles `get_arrangement`'s `missing_reason` from the four things that
/// can go partly wrong: a set larger than the fan-out cap, tracks that did not
/// answer, tracks whose timeline was longer than the paging budget, and tracks
/// whose timeline moved between two pages of the same read.
///
/// All four can hold at once, so they are joined rather than one overwriting
/// another. Extracted from the `execute` arm for the same reason
/// `chain_map_reasons` and `clip_map_reasons` were: inline, the truncation
/// case would have no test.
fn arrangement_reasons(
    num_tracks: i64,
    read_tracks: i64,
    missing: &[i32],
    truncated: &[i32],
    changed: &[i32],
) -> Option<String> {
    let mut reasons: Vec<String> = Vec::new();
    if num_tracks > read_tracks {
        reasons.push(format!(
            "truncated_to_first_{read_tracks}_tracks: the set has {num_tracks}"
        ));
    }
    if !missing.is_empty() {
        let names: Vec<String> = missing.iter().map(|t| t.to_string()).collect();
        reasons.push(format!("no_reply_for_tracks: {}", names.join(", ")));
    }
    if !truncated.is_empty() {
        let names: Vec<String> = truncated.iter().map(|t| t.to_string()).collect();
        reasons.push(format!(
            "timeline_truncated_for_tracks: {} (the clips listed are real, but the timeline continues past them)",
            names.join(", ")
        ));
    }
    // Deliberately not folded into `missing`. "The timeline moved under the
    // read" and "the track never answered" are different things to tell a
    // model: the first hands it real clips it should not fully trust, the
    // second hands it nothing at all.
    if !changed.is_empty() {
        let names: Vec<String> = changed.iter().map(|t| t.to_string()).collect();
        reasons.push(format!(
            "timeline_changed_during_read_for_tracks: {} (the clips listed may pair a name with another clip's position)",
            names.join(", ")
        ));
    }
    (!reasons.is_empty()).then(|| reasons.join("; "))
}

/// A null argument is an omitted one; see `tool_schema`.
fn without_nulls(args: &serde_json::Value) -> serde_json::Value {
    match args.as_object() {
        Some(map) => map.iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.clone(), v.clone())).collect(),
        None => args.clone(),
    }
}

async fn run_clip_notes(
    ctx: &ToolContext,
    query: Arc<LiveQuery>,
    track: i64,
    clip: i64,
    note_offset: usize,
) -> ToolResult {
    // Bracket the fetch with track identity: a paged read spans seconds and
    // must not merge notes from two tracks if topology shifts.
    let before = track_identity(&ctx.coalescer, track);
    // The chain/rack read sits inside the bracket too, or a moved track
    // would put its neighbour's MIDI effects or drum pads under these notes.
    let (outcome, inst) = tokio::join!(
        clip_notes::get_clip_notes(
            query.clone(),
            track as i32,
            clip as i32,
            clip_notes::QUERY_TIMEOUT,
        ),
        track_instrument_context(query, track as i32),
    );
    if topology_moved(&before, &track_identity(&ctx.coalescer, track)) {
        return ToolResult::missing("topology_changed");
    }

    match outcome {
        Ok(mut notes) => {
            if matches!(notes.missing_reason.as_deref(), Some("not_midi_clip" | "empty_slot" | "clip_changed")) {
                return ToolResult::missing(notes.missing_reason.as_deref().unwrap());
            }
            let signature = time_signature(&ctx.coalescer);
            let source_complete = notes.missing_reason.is_none();
            if note_offset > 0 && !source_complete {
                return ToolResult::missing(&format!("cannot_continue_partial_note_read: {}", notes.missing_reason.as_deref().unwrap()));
            }
            let total_read = notes.notes.len();
            notes.notes.drain(..note_offset.min(total_read));
            let next_note_offset = (source_complete && total_read.saturating_sub(note_offset) > MAX_NOTES_FOR_MODEL)
                .then_some(note_offset + MAX_NOTES_FOR_MODEL);
            let trimmed = trim_notes_for_model(&mut notes.notes);
            let mut payload = json!({
                "note_offset": note_offset,
                "next_note_offset": next_note_offset,
                "notes": notes_payload(&notes.notes, signature, None),
                "count": notes.notes.len(),
                "source_length_beats": notes.length_beats,
                "source_start_beats": notes.source_start_beats,
                "note_range": notes.note_range.as_ref().map(|range| loop_region_payload(range.start_beats, range.end_beats, signature)),
                "looping": notes.loop_state_known.then_some(notes.loop_region.is_some()),
                "loop_region": notes.loop_region.map(|region| {
                    loop_region_payload(region.start_beats, region.end_beats, signature)
                }),
                "loop_state_known": notes.loop_state_known,
            });
            if let Some((numerator, denominator)) = signature {
                payload["time_signature"] =
                    json!({ "numerator": numerator, "denominator": denominator });
                payload["bar_positions_assume_current_signature"] = json!(true);
            }
            if let Some((groove_name, amount)) = &notes.groove {
                payload["groove"] = json!({
                    "name": groove_name,
                    "amount_percent": (amount * 100.0).round() as i64,
                });
            }
            if notes.clip_muted == Some(true) {
                payload["clip_muted"] = json!(true);
            }
            if inst.instrument_bypassed {
                payload["instrument_bypassed"] = json!(true);
            }
            add_pre_midi_effects(&mut payload, inst.pre_midi_effects);
            add_drum_pad_context(&mut payload, &inst.drum_pads);
            add_pitch_summary(&mut payload, !inst.drum_pads.is_empty());
            ToolResult::live(payload, joined_reason(notes.missing_reason, trimmed))
        }
        Err(QueryError::NoReply) => ToolResult::missing("no_reply"),
        Err(QueryError::Busy) => ToolResult::missing("busy"),
        Err(QueryError::Transport(e)) => {
            ToolResult::missing(&format!("transport_error: {e}"))
        }
    }
}

async fn run_arrangement_notes(
    ctx: &ToolContext,
    query: Arc<LiveQuery>,
    track: i64,
    index: i64,
    note_offset: usize,
    range: Option<(f64, f64)>,
) -> ToolResult {
    // `arrangement::get_arrangement_notes` brackets the clip; this catches
    // the track moving underneath it.
    let before = track_identity(&ctx.coalescer, track);
    let (outcome, inst) = tokio::join!(
        arrangement::get_arrangement_notes(
            query.clone(),
            track as i32,
            index as i32,
            arrangement::QUERY_TIMEOUT,
        ),
        track_instrument_context(query, track as i32),
    );
    if topology_moved(&before, &track_identity(&ctx.coalescer, track)) {
        return ToolResult::missing("topology_changed");
    }

    match outcome {
        Ok(result) => {
            // An emptied read is not an empty clip: say what happened.
            if result.notes.missing_reason.as_deref() == Some("clip_changed") {
                return ToolResult::missing("clip_changed");
            }
            if note_offset > 0 && result.notes.missing_reason.is_some() {
                return ToolResult::missing(&format!("cannot_continue_partial_note_read: {}", result.notes.missing_reason.as_deref().unwrap()));
            }
            let missing_reason = result.notes.missing_reason.clone();
            let (mut payload, trimmed) = arrangement_notes_payload(result, time_signature(&ctx.coalescer), note_offset, range);
            if inst.instrument_bypassed {
                payload["instrument_bypassed"] = json!(true);
            }
            add_pre_midi_effects(&mut payload, inst.pre_midi_effects);
            add_drum_pad_context(&mut payload, &inst.drum_pads);
            add_pitch_summary(&mut payload, !inst.drum_pads.is_empty());
            ToolResult::live(payload, joined_reason(missing_reason, trimmed))
        }
        Err(arrangement::ArrangementNotesError::NotMidi) => {
            ToolResult::missing("not_midi_clip")
        }
        Err(arrangement::ArrangementNotesError::IdentityChanged) => {
            ToolResult::missing("arrangement_clip_identity_changed")
        }
        Err(arrangement::ArrangementNotesError::Query(QueryError::NoReply)) => {
            ToolResult::missing("no_reply")
        }
        Err(arrangement::ArrangementNotesError::Query(QueryError::Busy)) => {
            ToolResult::missing("busy")
        }
        Err(arrangement::ArrangementNotesError::Query(QueryError::Transport(e))) => {
            ToolResult::missing(&format!("transport_error: {e}"))
        }
    }
}

async fn run_sample(
    ctx: &ToolContext,
    query: Arc<LiveQuery>,
    channel: Channel,
    target: &sample::SampleTarget,
    profile: bool,
) -> ToolResult {
    let before = channel
        .regular_track()
        .map(|t| track_identity(&ctx.coalescer, t));
    let wire_track = channel.wire_index();
    let outcome = sample::get_sample(&query, wire_track, target, sample::QUERY_TIMEOUT).await;
    let profile = match (&outcome, profile) {
        (Ok(read), true) => sample::plan_profile(&query, wire_track, target, read).await,
        _ => sample::Profile::Off,
    };
    if let (Some(t), Some(before)) = (channel.regular_track(), before) {
        if topology_moved(&before, &track_identity(&ctx.coalescer, t)) {
            return ToolResult::missing("topology_changed");
        }
    }
    match outcome {
        Ok(read) => {
            let (mut payload, missing) = sample::sample_payload(&read, target.kind(), time_signature(&ctx.coalescer));
            if let Some((analysis, channels)) = sample::analysis_block(&read, &profile).await {
                payload["analysis"] = analysis;
                if let Some(c) = channels {
                    payload["channels"] = json!(c);
                }
            }
            ToolResult::live(payload, missing.map(str::to_owned))
        }
        Err(sample::SampleError::Refused(reason)) => ToolResult::missing(reason),
        Err(sample::SampleError::Malformed) => ToolResult::missing("malformed_reply"),
        Err(sample::SampleError::Query(QueryError::NoReply)) => ToolResult::missing(
            "no_reply: the track may not exist, the connector may need updating, or Live did not answer",
        ),
        Err(sample::SampleError::Query(QueryError::Busy)) => ToolResult::missing("busy"),
        Err(sample::SampleError::Query(QueryError::Transport(e))) => {
            ToolResult::missing(&format!("transport_error: {e}"))
        }
    }
}

async fn run_device_params(
    ctx: &ToolContext,
    query: Arc<LiveQuery>,
    channel: Channel,
    path: &DevicePath,
    offset: usize,
    filter: Option<&str>,
) -> ToolResult {
    let before = channel
        .regular_track()
        .map(|t| track_identity(&ctx.coalescer, t));
    let outcome = device_params::get_device_params_filtered(
        query,
        channel.wire_index(),
        path,
        offset,
        filter,
        device_params::QUERY_TIMEOUT,
    )
    .await;
    if let (Some(t), Some(before)) = (channel.regular_track(), before) {
        if topology_moved(&before, &track_identity(&ctx.coalescer, t)) {
            return ToolResult::missing("topology_changed");
        }
    }

    match outcome {
        Ok(d) => {
            let mut payload = json!({
                "device": d.device,
                "params": d.params,
                "total": d.total,
                "truncated": d.truncated,
                "next_offset": d.next_offset,
            });
            if let Some(cls) = d.class_name {
                payload["class_name"] = json!(cls);
            }
            if let Some(active) = d.is_active {
                payload["is_active"] = json!(active);
            }
            if let Some(sc) = d.sidechain_source {
                payload["sidechain_source"] = json!(sc);
            }
            if let Some(f) = filter.map(str::trim).filter(|s| !s.is_empty()) {
                payload["filter"] = json!(f);
            }
            ToolResult::live(payload, d.missing_reason)
        }
        Err(QueryError::NoReply) => ToolResult::missing(
            "no_reply: the track or the path may not exist, or Live did not answer",
        ),
        Err(QueryError::Busy) => ToolResult::missing("busy"),
        Err(QueryError::Transport(e)) => ToolResult::missing(&format!("transport_error: {e}")),
    }
}

async fn run_rack_contents(
    ctx: &ToolContext,
    query: Arc<LiveQuery>,
    channel: Channel,
    path: &DevicePath,
    offset: usize,
    device_offset: usize,
) -> ToolResult {
    let before = channel
        .regular_track()
        .map(|t| track_identity(&ctx.coalescer, t));
    let outcome = rack_contents::get_rack_contents(
        &query,
        channel.wire_index(),
        path,
        offset,
        device_offset,
        rack_contents::QUERY_TIMEOUT,
    )
    .await;
    if let (Some(t), Some(before)) = (channel.regular_track(), before) {
        if topology_moved(&before, &track_identity(&ctx.coalescer, t)) {
            return ToolResult::missing("topology_changed");
        }
    }

    match outcome {
        Ok(r) => {
            let payload = rack_payload(&r);
            ToolResult::live(payload, r.missing_reason)
        }
        Err(QueryError::NoReply) => ToolResult::missing(
            "no_reply: the track or the path may not exist, or Live did not answer",
        ),
        Err(QueryError::Busy) => ToolResult::missing("busy"),
        Err(QueryError::Transport(e)) => ToolResult::missing(&format!("transport_error: {e}")),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DetailDeviceReply {
    channel: Channel,
    path: DevicePath,
    name: String,
    class_name: String,
    is_rack: bool,
    is_active: bool,
}

fn decode_detail_device(reply: &[rosc::OscType]) -> Result<Option<DetailDeviceReply>, ()> {
    let [
        rosc::OscType::String(channel_kind),
        track_idx,
        rosc::OscType::String(raw_path),
        rosc::OscType::String(name),
        rosc::OscType::String(class_name),
        is_rack,
        is_active,
    ] = reply
    else {
        return Err(());
    };
    let as_int = |v: &rosc::OscType| match v {
        rosc::OscType::Int(i) => Some(i64::from(*i)),
        _ => None,
    };
    let as_bool = |v: &rosc::OscType| match v {
        rosc::OscType::Bool(b) => Some(*b),
        rosc::OscType::Int(i) => Some(*i != 0),
        _ => None,
    };
    let (Some(track), Some(is_rack), Some(is_active)) =
        (as_int(track_idx), as_bool(is_rack), as_bool(is_active))
    else {
        return Err(());
    };
    let channel = match channel_kind.as_str() {
        "none" => return Ok(None),
        "track" if (0..=i64::from(i32::MAX)).contains(&track) => Channel::Track(track),
        "return" if (0..=i64::from(i32::MAX - 2)).contains(&track) => Channel::Return(track),
        "master" => Channel::Master,
        _ => return Err(()),
    };
    let parts: Option<Vec<serde_json::Value>> = raw_path
        .split('.')
        .map(|s| s.parse::<i64>().ok().map(|n| json!(n)))
        .collect();
    let Some(parts) = parts else {
        return Err(());
    };
    let Some(path) = DevicePath::parse(Some(&serde_json::Value::Array(parts))) else {
        return Err(());
    };
    Ok(Some(DetailDeviceReply {
        channel,
        path,
        name: name.clone(),
        class_name: class_name.clone(),
        is_rack,
        is_active,
    }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DetailClipKind {
    Arrangement,
    Session,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DetailClipReply {
    kind: DetailClipKind,
    track: i64,
    index: i64,
    is_midi: bool,
    name: String,
}

fn decode_detail_clip(reply: &[rosc::OscType]) -> Result<Option<DetailClipReply>, ()> {
    let [rosc::OscType::String(kind), track, index, is_midi, rosc::OscType::String(name)] = reply else {
        return Err(());
    };
    let as_int = |v: &rosc::OscType| match v {
        rosc::OscType::Int(i) => Some(i64::from(*i)),
        _ => None,
    };
    let is_midi = match is_midi {
        rosc::OscType::Bool(b) => *b,
        rosc::OscType::Int(i) => *i != 0,
        _ => return Err(()),
    };
    let (Some(track), Some(index)) = (as_int(track), as_int(index)) else {
        return Err(());
    };
    match kind.as_str() {
        "none" => Ok(None),
        "arrangement" if track >= 0 && index >= 0 => Ok(Some(DetailClipReply {
            kind: DetailClipKind::Arrangement,
            track,
            index,
            is_midi,
            name: name.clone(),
        })),
        "session" if track >= 0 && index >= 0 => Ok(Some(DetailClipReply {
            kind: DetailClipKind::Session,
            track,
            index,
            is_midi,
            name: name.clone(),
        })),
        _ => Err(()),
    }
}

pub async fn execute(ctx: &ToolContext, name: &str, args: &serde_json::Value) -> ToolResult {
    let args = &without_nulls(args);
    match name {
        "get_track_detail" => {
            let Some(track) =
                int_arg(args, "track").filter(|t| (0..=i64::from(u32::MAX)).contains(t))
            else {
                return ToolResult::missing("bad_arguments");
            };
            // Short guard, no await inside: the mirror read is synchronous.
            let found = match ctx.coalescer.lock() {
                Ok(c) => track_detail::get_track_detail(&c, track as u32, Instant::now()),
                Err(_) => return ToolResult::missing("mirror_unavailable"),
            };
            let Some((detail, age)) = found else {
                return ToolResult::missing("not_in_mirror");
            };
            let at = now_millis();
            ToolResult {
                value: serde_json::to_value(&detail).unwrap_or(serde_json::Value::Null),
                queried_at: at,
                fresh_as_of: Some(at.saturating_sub(age.as_millis() as u64)),
                fresh: track_detail::is_fresh(age),
                missing_reason: None,
            }
        }
        "get_clip_notes" => {
            let Some(note_offset) = offset_arg(args, "note_offset") else { return ToolResult::missing("bad_arguments"); };
            let (Some(track), Some(clip)) = (
                int_arg(args, "track").filter(|t| (0..=i64::from(i32::MAX)).contains(t)),
                int_arg(args, "clip").filter(|c| (0..=i64::from(i32::MAX)).contains(c)),
            ) else {
                return ToolResult::missing("bad_arguments");
            };
            if known_track_is_out_of_range(&ctx.coalescer, track) {
                return ToolResult::missing("track_out_of_range");
            }
            let query = match ctx.query.lock() {
                Ok(q) => q.clone(),
                Err(_) => return ToolResult::missing("mirror_unavailable"),
            };
            let Some(query) = query else {
                return ToolResult::missing("not_connected");
            };
            run_clip_notes(ctx, query, track, clip, note_offset).await
        }
        "get_clips" => {
            let track = match args.get("track") {
                None => None,
                Some(_) => match int_arg(args, "track").filter(|t| (0..i64::from(i32::MAX)).contains(t)) {
                    Some(t) => Some(t),
                    None => return ToolResult::missing("bad_arguments"),
                },
            };
            let Some(start_slot) = offset_arg(args, "start_slot") else { return ToolResult::missing("bad_arguments"); };
            if args.get("start_slot").is_some() && track.is_none() { return ToolResult::missing("bad_arguments"); }
            // Without a count there is nothing to iterate. Querying 0..0
            // would return an empty map, which reads as "the set has no
            // clips" -- an invented answer, not a missing one.
            let Some(num_tracks) = track_count(&ctx.coalescer).filter(|n| *n >= 0) else {
                return ToolResult::missing("not_in_mirror");
            };
            let read_tracks = num_tracks.min(MAX_FANOUT_TRACKS);
            if track.is_some_and(|t| t >= num_tracks) { return ToolResult::missing("track_out_of_range"); }
            let selected = track.map_or(0..read_tracks, |t| t..t + 1);
            let query = match ctx.query.lock() {
                Ok(q) => q.clone(),
                Err(_) => return ToolResult::missing("mirror_unavailable"),
            };
            let Some(query) = query else {
                return ToolResult::missing("not_connected");
            };

            // Same bracket as the chain map, and `chains_moved` is reused
            // rather than copied: the hazard is identical -- a same-count
            // reorder would leave these track indices naming another
            // track's clips, and the answer would go back looking whole.
            let before: Vec<Option<serde_json::Value>> = selected.clone()
                .map(|t| track_identity(&ctx.coalescer, t))
                .collect();

            let max_pages = if track.is_some() { clips::MAX_PAGES } else { 1 };
            let mut map = clips::get_clips_range(query, selected.start as i32, (selected.end - selected.start) as i32, start_slot as i32, max_pages, clips::QUERY_TIMEOUT).await;

            let after_count = track_count(&ctx.coalescer);
            let after: Vec<Option<serde_json::Value>> = selected.clone()
                .map(|t| track_identity(&ctx.coalescer, t))
                .collect();
            if chains_moved(num_tracks, after_count, &before, &after) {
                return ToolResult::missing("topology_changed");
            }

            let output_limited = trim_clip_map_for_model(&mut map);
            let mut missing_reason = clip_map_reasons(
                if track.is_some() { 1 } else { num_tracks },
                if track.is_some() { 1 } else { read_tracks }, &map.missing, &map.midi_missing);
            if output_limited {
                missing_reason = joined_reason(missing_reason, Some("model_output_limited: continue each track using next_slot".into()));
            }
            if map.tracks.iter().any(|t| t.next_slot.is_some()) {
                missing_reason = joined_reason(missing_reason, Some("session_slots_partial: continue each track from next_slot using track and start_slot".into()));
            }
            ToolResult::live(
                json!({ "tracks": map.tracks, "missing": map.missing, "scope": {"track":track,"start_slot":start_slot} }),
                missing_reason,
            )
        }
        "get_arrangement" => {
            let track = match args.get("track") {
                None => None,
                Some(_) => match int_arg(args, "track").filter(|t| (0..i64::from(i32::MAX)).contains(t)) {
                    Some(t) => Some(t),
                    None => return ToolResult::missing("bad_arguments"),
                },
            };
            let Some(offset) = offset_arg(args, "clip_offset") else {
                return ToolResult::missing("bad_arguments");
            };
            if args.get("clip_offset").is_some() && track.is_none() {
                return ToolResult::missing("bad_arguments");
            }
            let Ok(range) = beat_range(args) else {
                return ToolResult::missing("bad_arguments");
            };
            // Without a count there is nothing to iterate. Querying 0..0
            // would return an empty map, which reads as "the set has no
            // arrangement" -- an invented answer, not a missing one.
            let Some(num_tracks) = track_count(&ctx.coalescer).filter(|n| *n >= 0) else {
                return ToolResult::missing("not_in_mirror");
            };
            let read_tracks = num_tracks.min(MAX_FANOUT_TRACKS);
            if track.is_some_and(|t| t >= num_tracks) {
                return ToolResult::missing("track_out_of_range");
            }
            let selected = track.map_or(0..read_tracks, |t| t..t + 1);
            let query = match ctx.query.lock() {
                Ok(q) => q.clone(),
                Err(_) => return ToolResult::missing("mirror_unavailable"),
            };
            let Some(query) = query else {
                return ToolResult::missing("not_connected");
            };

            // Same bracket as the chain map and the clip map: a same-count
            // reorder would leave these track indices naming another track's
            // timeline, and the answer would go back looking whole.
            let before: Vec<Option<serde_json::Value>> = selected.clone()
                .map(|t| track_identity(&ctx.coalescer, t))
                .collect();

            let mut map =
                arrangement::get_arrangement_range(query, selected.start as i32..selected.end as i32, offset, arrangement::QUERY_TIMEOUT)
                    .await;

            let after_count = track_count(&ctx.coalescer);
            let after: Vec<Option<serde_json::Value>> = selected
                .map(|t| track_identity(&ctx.coalescer, t))
                .collect();
            if chains_moved(num_tracks, after_count, &before, &after) {
                return ToolResult::missing("topology_changed");
            }

            let truncated: Vec<i32> = map
                .tracks
                .iter()
                .filter(|t| t.truncated)
                .map(|t| t.track)
                .collect();
            let mut reasons: Vec<String> = arrangement_reasons(
                if track.is_some() { 1 } else { num_tracks },
                if track.is_some() { 1 } else { read_tracks },
                &map.missing,
                &truncated,
                &map.changed,
            )
            .into_iter()
            .collect();
            if let Some((start, end)) = range {
                for track in &mut map.tracks {
                    track.clips.retain(|clip| clip.start < end && clip.start + clip.length > start);
                }
            }
            if let Some(reason) = trim_arrangement_for_model(&mut map) {
                reasons.push(reason);
            }
            let mut payload = arrangement_payload(&map, time_signature(&ctx.coalescer));
            if let Some(locators) = locators(&ctx.coalescer) {
                add_sections(&mut payload, &locators);
            }
            if let Some(tracks) = payload["tracks"].as_array_mut() {
                for t in tracks {
                    let name = t["track"].as_i64().and_then(|i| track_identity(&ctx.coalescer, i));
                    if let Some(name) = name.as_ref().and_then(|n| n.as_str()) {
                        t["name"] = json!(fence::fence(name));
                    }
                }
            }
            payload["scope"] = json!({"track":track,"clip_offset":offset,
                "start_beats":range.map(|r| r.0),"end_beats":range.map(|r| r.1)});
            ToolResult::live(
                payload,
                (!reasons.is_empty()).then(|| reasons.join("; ")),
            )
        }
        "get_arrangement_notes" => {
            let Some(note_offset) = offset_arg(args, "note_offset") else { return ToolResult::missing("bad_arguments"); };
            let Ok(range) = beat_range(args) else { return ToolResult::missing("bad_arguments"); };
            let (Some(track), Some(index)) = (
                int_arg(args, "track").filter(|t| (0..=i64::from(i32::MAX)).contains(t)),
                int_arg(args, "index").filter(|i| (0..=i64::from(i32::MAX)).contains(i)),
            ) else {
                return ToolResult::missing("bad_arguments");
            };
            if known_track_is_out_of_range(&ctx.coalescer, track) {
                return ToolResult::missing("track_out_of_range");
            }
            let query = match ctx.query.lock() {
                Ok(q) => q.clone(),
                Err(_) => return ToolResult::missing("mirror_unavailable"),
            };
            let Some(query) = query else {
                return ToolResult::missing("not_connected");
            };
            run_arrangement_notes(ctx, query, track, index, note_offset, range).await
        }
        "get_device_chains" => {
            let track = match args.get("track") {
                None => None,
                Some(_) => match int_arg(args, "track").filter(|t| (0..i64::from(i32::MAX)).contains(t)) {
                    Some(t) => Some(t),
                    None => return ToolResult::missing("bad_arguments"),
                },
            };
            let Some(device_offset) = offset_arg(args, "device_offset") else { return ToolResult::missing("bad_arguments"); };
            if args.get("device_offset").is_some() && track.is_none() { return ToolResult::missing("bad_arguments"); }
            // Without a count there is nothing to iterate. Querying 0..0
            // would return an empty map, which reads as "the set has no
            // devices" -- an invented answer, not a missing one.
            let Some(num_tracks) = track_count(&ctx.coalescer).filter(|n| *n >= 0) else {
                return ToolResult::missing("not_in_mirror");
            };
            // Everything below is sized by `read_tracks`, never by
            // `num_tracks`: see MAX_FANOUT_TRACKS.
            let read_tracks = num_tracks.min(MAX_FANOUT_TRACKS);
            if track.is_some_and(|t| t >= num_tracks) { return ToolResult::missing("track_out_of_range"); }
            let selected = track.map_or(0..read_tracks, |t| t..t + 1);
            let query = match ctx.query.lock() {
                Ok(q) => q.clone(),
                Err(_) => return ToolResult::missing("mirror_unavailable"),
            };
            let Some(query) = query else {
                return ToolResult::missing("not_connected");
            };

            // Bracket the whole-set read with every track's mirrored name,
            // not just the count -- see `chains_moved` for why the count
            // alone is not enough.
            let before: Vec<Option<serde_json::Value>> = selected.clone()
                .map(|t| track_identity(&ctx.coalescer, t))
                .collect();

            let mut map = device_chains::get_device_chains_range(
                query, selected.start as i32, selected.end as i32, device_offset, 256,
                device_chains::QUERY_TIMEOUT,
            )
            .await;

            let after_count = track_count(&ctx.coalescer);
            let after: Vec<Option<serde_json::Value>> = selected.clone()
                .map(|t| track_identity(&ctx.coalescer, t))
                .collect();
            // The counts compared here are the REAL ones, clamped or not: a
            // set that grew from 600 to 700 tracks moved, and comparing two
            // clamped counts would call that stable.
            if chains_moved(num_tracks, after_count, &before, &after) {
                return ToolResult::missing("topology_changed");
            }

            let output_limited = trim_chain_map_for_model(&mut map);
            let mut missing_reason = chain_map_reasons(
                if track.is_some() { 1 } else { num_tracks },
                if track.is_some() { 1 } else { read_tracks }, &map.missing, &map.flags_missing);
            if output_limited {
                missing_reason = joined_reason(missing_reason, Some("model_output_limited: continue each track using next_device_offset".into()));
            }
            if map.tracks.iter().any(|t| t.next_device_offset.is_some()) {
                missing_reason = joined_reason(missing_reason, Some("device_list_partial: continue each track using next_device_offset".into()));
            }
            ToolResult::live(
                json!({ "tracks": map.tracks, "missing": map.missing, "scope": {"track":track,"device_offset":device_offset} }),
                missing_reason,
            )
        }
        "get_mixer" => {
            let track = match args.get("track") {
                None => None,
                Some(_) => match int_arg(args, "track").filter(|t| (0..i64::from(i32::MAX)).contains(t)) {
                    Some(t) => Some(t),
                    None => return ToolResult::missing("bad_arguments"),
                },
            };
            let Some(num_tracks) = track_count(&ctx.coalescer).filter(|n| *n >= 0) else {
                return ToolResult::missing("not_in_mirror");
            };
            let read_tracks = num_tracks.min(MAX_FANOUT_TRACKS);
            if track.is_some_and(|t| t >= num_tracks) { return ToolResult::missing("track_out_of_range"); }
            let selected = track.map_or(0..read_tracks, |t| t..t + 1);
            let query = match ctx.query.lock() {
                Ok(q) => q.clone(),
                Err(_) => return ToolResult::missing("mirror_unavailable"),
            };
            let Some(query) = query else {
                return ToolResult::missing("not_connected");
            };
            // The same bracket as the other whole-set reads: a reorder during
            // the fan-out would put one track's sends under another's index.
            let before: Vec<Option<serde_json::Value>> = selected.clone()
                .map(|t| track_identity(&ctx.coalescer, t))
                .collect();
            let map = mixer::get_mixer(query, selected.start as i32..selected.end as i32, mixer::QUERY_TIMEOUT).await;
            let after: Vec<Option<serde_json::Value>> = selected
                .map(|t| track_identity(&ctx.coalescer, t))
                .collect();
            if chains_moved(num_tracks, track_count(&ctx.coalescer), &before, &after) {
                return ToolResult::missing("topology_changed");
            }
            let mut map = map;
            let mut reason = mixer::reasons(
                &map,
                if track.is_some() { 1 } else { num_tracks },
                if track.is_some() { 1 } else { read_tracks },
            );
            if let Some(first) = trim_mixer_for_model(&mut map) {
                reason = joined_reason(reason, Some(format!(
                    "model_output_limited: tracks from {first} on are left out; read each with the track argument"
                )));
            }
            ToolResult::live(json!(map), reason)
        }
        "get_device_params" => {
            let Some(offset) = offset_arg(args, "offset") else { return ToolResult::missing("bad_arguments"); };
            let Ok(filter) = filter_arg(args) else { return ToolResult::missing("bad_arguments"); };
            let Some((channel, path)) = channel_and_path(args) else {
                return ToolResult::missing("bad_arguments");
            };
            if let Some(track) = channel.regular_track() {
                if known_track_is_out_of_range(&ctx.coalescer, track) {
                    return ToolResult::missing("track_out_of_range");
                }
            }
            let query = match ctx.query.lock() {
                Ok(q) => q.clone(),
                Err(_) => return ToolResult::missing("mirror_unavailable"),
            };
            let Some(query) = query else {
                return ToolResult::missing("not_connected");
            };
            run_device_params(ctx, query, channel, &path, offset, filter.as_deref()).await
        }
        "get_rack_contents" => {
            let Some(device_offset) = offset_arg(args, "device_offset") else { return ToolResult::missing("bad_arguments"); };
            let Some(offset) = offset_arg(args, "offset") else { return ToolResult::missing("bad_arguments"); };
            let Some((channel, path)) = channel_and_path(args) else {
                return ToolResult::missing("bad_arguments");
            };
            if let Some(track) = channel.regular_track() {
                if known_track_is_out_of_range(&ctx.coalescer, track) {
                    return ToolResult::missing("track_out_of_range");
                }
            }
            let query = match ctx.query.lock() {
                Ok(q) => q.clone(),
                Err(_) => return ToolResult::missing("mirror_unavailable"),
            };
            let Some(query) = query else {
                return ToolResult::missing("not_connected");
            };
            run_rack_contents(ctx, query, channel, &path, offset, device_offset).await
        }
        "get_sample" => {
            let Some((channel, target)) = channel_sample_target(args) else {
                return ToolResult::missing("bad_arguments");
            };
            let profile = match args.get("profile") {
                None => false,
                Some(v) => match v.as_bool() {
                    Some(b) => b,
                    None => return ToolResult::missing("bad_arguments"),
                },
            };
            if let Some(track) = channel.regular_track() {
                if known_track_is_out_of_range(&ctx.coalescer, track) {
                    return ToolResult::missing("track_out_of_range");
                }
            }
            let query = match ctx.query.lock() {
                Ok(q) => q.clone(),
                Err(_) => return ToolResult::missing("mirror_unavailable"),
            };
            let Some(query) = query else {
                return ToolResult::missing("not_connected");
            };
            run_sample(ctx, query, channel, &target, profile).await
        }
        "get_selected_clip" => {
            let Some(note_offset) = offset_arg(args, "note_offset") else {
                return ToolResult::missing("bad_arguments");
            };
            let Ok(range) = beat_range(args) else {
                return ToolResult::missing("bad_arguments");
            };
            let profile = match args.get("profile") {
                None => false,
                Some(v) => match v.as_bool() {
                    Some(b) => b,
                    None => return ToolResult::missing("bad_arguments"),
                },
            };
            let query = match ctx.query.lock() {
                Ok(q) => q.clone(),
                Err(_) => return ToolResult::missing("mirror_unavailable"),
            };
            let Some(query) = query else {
                return ToolResult::missing("not_connected");
            };
            let reply = match query
                .query("/live/mixingpal/get/detail_clip", vec![], clip_notes::QUERY_TIMEOUT)
                .await
            {
                Ok(r) => r,
                Err(QueryError::NoReply) => return ToolResult::missing(
                    "no_reply: the connector may need updating or Live did not answer",
                ),
                Err(QueryError::Busy) => return ToolResult::missing("busy"),
                Err(QueryError::Transport(e)) => {
                    return ToolResult::missing(&format!("transport_error: {e}"));
                }
            };
            let clip = match decode_detail_clip(&reply) {
                Ok(Some(c)) => c,
                Ok(None) => return ToolResult::missing(
                    "no_clip_open: no clip is currently open in Live's Clip View; use get_arrangement and get_clips to find clips",
                ),
                Err(()) => return ToolResult::missing("malformed_reply"),
            };
            let track_name = track_identity(&ctx.coalescer, clip.track)
                .and_then(|v| v.as_str().map(fence::fence));
            let mut result = match (&clip.kind, clip.is_midi) {
                (DetailClipKind::Arrangement, true) => {
                    run_arrangement_notes(ctx, query, clip.track, clip.index, note_offset, range).await
                }
                (DetailClipKind::Session, true) => {
                    run_clip_notes(ctx, query, clip.track, clip.index, note_offset).await
                }
                (DetailClipKind::Arrangement, false) => {
                    let target = sample::SampleTarget::Index(clip.index as i32);
                    run_sample(ctx, query, Channel::Track(clip.track), &target, profile).await
                }
                (DetailClipKind::Session, false) => {
                    let target = sample::SampleTarget::Slot(clip.index as i32);
                    run_sample(ctx, query, Channel::Track(clip.track), &target, profile).await
                }
            };
            if let Some(obj) = result.value.as_object_mut() {
                let mut meta = json!({
                    "kind": match clip.kind {
                        DetailClipKind::Arrangement => "arrangement",
                        DetailClipKind::Session => "session",
                    },
                    "track": clip.track,
                    "is_midi": clip.is_midi,
                });
                match clip.kind {
                    DetailClipKind::Arrangement => meta["index"] = json!(clip.index),
                    DetailClipKind::Session => meta["slot"] = json!(clip.index),
                }
                if let Some(tn) = track_name {
                    meta["track_name"] = json!(tn);
                }
                if !clip.name.trim().is_empty() {
                    meta["name"] = json!(fence::fence(&clip.name));
                }
                obj.insert("selected_clip".into(), meta);
            }
            result
        }
        "get_selected_device" => {
            let Some(offset) = offset_arg(args, "offset") else {
                return ToolResult::missing("bad_arguments");
            };
            let Ok(filter) = filter_arg(args) else {
                return ToolResult::missing("bad_arguments");
            };
            let query = match ctx.query.lock() {
                Ok(q) => q.clone(),
                Err(_) => return ToolResult::missing("mirror_unavailable"),
            };
            let Some(query) = query else {
                return ToolResult::missing("not_connected");
            };
            let reply = match query
                .query(
                    "/live/mixingpal/get/detail_device",
                    vec![],
                    device_params::QUERY_TIMEOUT,
                )
                .await
            {
                Ok(r) => r,
                Err(QueryError::NoReply) => {
                    return ToolResult::missing(
                        "no_reply: the connector may need updating or Live did not answer",
                    );
                }
                Err(QueryError::Busy) => return ToolResult::missing("busy"),
                Err(QueryError::Transport(e)) => {
                    return ToolResult::missing(&format!("transport_error: {e}"));
                }
            };
            let dev = match decode_detail_device(&reply) {
                Ok(Some(d)) => d,
                Ok(None) => {
                    return ToolResult::missing(
                        "no_device_selected: no device is selected in Live's Device View; use get_device_chains or get_mixer to locate devices",
                    );
                }
                Err(()) => return ToolResult::missing("malformed_reply"),
            };
            let (mut params_res, rack_res) = if dev.is_rack {
                let (p, r) = tokio::join!(
                    run_device_params(ctx, query.clone(), dev.channel, &dev.path, offset, filter.as_deref()),
                    run_rack_contents(ctx, query, dev.channel, &dev.path, 0, 0),
                );
                (p, Some(r))
            } else {
                (
                    run_device_params(ctx, query, dev.channel, &dev.path, offset, filter.as_deref()).await,
                    None,
                )
            };
            let expected_name = fence::fence(&dev.name);
            let params_shifted = params_res
                .value
                .get("device")
                .and_then(|v| v.as_str())
                .is_some_and(|fetched| fetched != expected_name);
            let rack_shifted = rack_res
                .as_ref()
                .and_then(|r| r.value.get("device").and_then(|v| v.as_str()))
                .is_some_and(|fetched| fetched != expected_name);
            if params_shifted || rack_shifted {
                return ToolResult::missing("topology_changed");
            }

            let path_vec: Vec<i32> = dev.path.wire().split('.').filter_map(|s| s.parse().ok()).collect();
            let mut meta = json!({
                "channel": match dev.channel {
                    Channel::Track(_) => "track",
                    Channel::Return(_) => "return",
                    Channel::Master => "master",
                },
                "path": path_vec,
                "name": expected_name,
                "is_rack": dev.is_rack,
                "is_active": dev.is_active,
            });
            if !dev.class_name.trim().is_empty() {
                meta["class_name"] = json!(fence::fence(&dev.class_name));
            }
            match dev.channel {
                Channel::Track(t) => {
                    meta["track"] = json!(t);
                    if let Some(tn) = track_identity(&ctx.coalescer, t)
                        .and_then(|v| v.as_str().map(fence::fence))
                    {
                        meta["track_name"] = json!(tn);
                    }
                }
                Channel::Return(r) => {
                    meta["track"] = json!(r);
                }
                Channel::Master => {
                    meta["track"] = json!(0);
                }
            }

            if params_res.value.is_null() {
                if let Some(rack) = rack_res {
                    if !rack.value.is_null() {
                        params_res.value = json!({
                            "selected_device": meta,
                            "rack": rack.value,
                        });
                    }
                    params_res.missing_reason =
                        joined_reason(params_res.missing_reason, rack.missing_reason);
                    params_res.fresh = params_res.missing_reason.is_none();
                }
            } else if let Some(obj) = params_res.value.as_object_mut() {
                obj.insert("selected_device".into(), meta);
                if let Some(rack) = rack_res {
                    if !rack.value.is_null() {
                        obj.insert("rack".into(), rack.value);
                    }
                    params_res.missing_reason =
                        joined_reason(params_res.missing_reason, rack.missing_reason);
                    params_res.fresh = params_res.missing_reason.is_none();
                }
            }
            params_res
        }
        "get_track_overview" => {
            let Some(track) =
                int_arg(args, "track").filter(|t| (0..i64::from(i32::MAX)).contains(t))
            else {
                return ToolResult::missing("bad_arguments");
            };
            let Some(num_tracks) = track_count(&ctx.coalescer).filter(|n| *n >= 0) else {
                return ToolResult::missing("not_in_mirror");
            };
            if track >= num_tracks {
                return ToolResult::missing("track_out_of_range");
            }
            let query = match ctx.query.lock() {
                Ok(q) => q.clone(),
                Err(_) => return ToolResult::missing("mirror_unavailable"),
            };
            let Some(query) = query else {
                return ToolResult::missing("not_connected");
            };
            let before = track_identity(&ctx.coalescer, track);
            let t = track as i32;
            let (mixer_map, mut chains_map, mut arr_map, mut clips_map) = tokio::join!(
                mixer::get_mixer(query.clone(), t..t + 1, mixer::QUERY_TIMEOUT),
                device_chains::get_device_chains_range(
                    query.clone(),
                    t,
                    t + 1,
                    0,
                    256,
                    device_chains::QUERY_TIMEOUT,
                ),
                arrangement::get_arrangement_range(
                    query.clone(),
                    t..t + 1,
                    0,
                    arrangement::QUERY_TIMEOUT,
                ),
                clips::get_clips_range(query, t, 1, 0, 1, clips::QUERY_TIMEOUT),
            );
            if topology_moved(&before, &track_identity(&ctx.coalescer, track)) {
                return ToolResult::missing("topology_changed");
            }

            let chains_trimmed = trim_chain_map_for_model(&mut chains_map);
            let arr_trim = trim_arrangement_for_model(&mut arr_map);
            let clips_trimmed = trim_clip_map_for_model(&mut clips_map);

            let mut arr_payload = arrangement_payload(&arr_map, time_signature(&ctx.coalescer));
            if let Some(locators) = locators(&ctx.coalescer) {
                add_sections(&mut arr_payload, &locators);
            }

            let mut reasons: Vec<String> = Vec::new();
            if !mixer_map.missing_tracks.is_empty() {
                reasons.push(format!("mixer: no_reply_for_track {track}"));
            }
            if !mixer_map.missing_returns.is_empty() {
                reasons.push("mixer: return_names_unavailable (send targets may use return indices)".into());
            }
            if let Some(r) = chain_map_reasons(1, 1, &chains_map.missing, &chains_map.flags_missing) {
                reasons.push(format!("devices: {r}"));
            }
            if chains_trimmed {
                reasons.push("devices: model_output_limited: continue using get_device_chains with next_device_offset".into());
            }
            if chains_map.tracks.iter().any(|tr| tr.next_device_offset.is_some()) {
                reasons.push("devices: device_list_partial: continue using get_device_chains with next_device_offset".into());
            }
            let truncated_arr: Vec<i32> = arr_map
                .tracks
                .iter()
                .filter(|tr| tr.truncated)
                .map(|tr| tr.track)
                .collect();
            if let Some(r) = arrangement_reasons(1, 1, &arr_map.missing, &truncated_arr, &arr_map.changed) {
                reasons.push(format!("arrangement: {r}"));
            }
            if let Some(r) = arr_trim {
                reasons.push(format!("arrangement: {r}"));
            }
            if let Some(r) = clip_map_reasons(1, 1, &clips_map.missing, &clips_map.midi_missing) {
                reasons.push(format!("clips: {r}"));
            }
            if clips_trimmed {
                reasons.push("clips: model_output_limited: continue using get_clips with next_slot".into());
            }
            if clips_map.tracks.iter().any(|tr| tr.next_slot.is_some()) {
                reasons.push("clips: session_slots_partial: continue using get_clips with start_slot set to next_slot".into());
            }

            let mut payload = json!({
                "track": track,
                "mixer": mixer_map.tracks.into_iter().next(),
                "devices": chains_map.tracks.into_iter().next(),
                "arrangement": arr_payload["tracks"].as_array().and_then(|a| a.first()).cloned(),
                "clips": clips_map.tracks.into_iter().next(),
            });
            if let Some(tn) = before.as_ref().and_then(|v| v.as_str()) {
                payload["name"] = json!(fence::fence(tn));
            }
            ToolResult::live(
                payload,
                (!reasons.is_empty()).then(|| reasons.join("; ")),
            )
        }
        _ => ToolResult::missing("unknown_tool"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deltas::Delta;

    fn disconnected_ctx(c: Coalescer) -> ToolContext {
        ToolContext {
            coalescer: Arc::new(Mutex::new(c)),
            query: Arc::new(Mutex::new(None)),
        }
    }

    fn one_track_mirror() -> Coalescer {
        let mut c = Coalescer::new();
        c.observe_delta(Delta {
            addr: "/live/track/get/name".to_string(),
            args: vec![serde_json::json!(0), serde_json::json!("Bass")],
        });
        c
    }

    /// A `ToolContext` whose Live answers every device-chain query with an
    /// empty chain. Deliberately minimal -- `device_chains`'s own tests own
    /// the wire behaviour of the fan-out; this one only needs the call to
    /// reach its end so the assembled `missing_reason` can be read.
    async fn answering_ctx(c: Coalescer) -> ToolContext {
        scripted_ctx(c, Arc::new(|addr, args| {
            let track = args.first()?.clone();
            Some(if addr == "/live/mixingpal/get/device_chain" { vec![track, args[1].clone(), rosc::OscType::Int(0)] } else { vec![track] })
        }))
        .await
    }

    type Script = Arc<dyn Fn(&str, &[rosc::OscType]) -> Option<Vec<rosc::OscType>> + Send + Sync>;

    /// A `ToolContext` whose Live answers each request with what `script`
    /// returns for its address and arguments; None sends nothing.
    async fn scripted_ctx(c: Coalescer, script: Script) -> ToolContext {
        use crate::osc::requests::RequestTable;
        use crate::osc::socket::OscSocket;

        let live = OscSocket::bind_to(0, 0).await.unwrap();
        let app = Arc::new(OscSocket::bind_to(0, live.local_port()).await.unwrap());
        let app_port = app.local_port();
        let table = Arc::new(Mutex::new(RequestTable::new()));

        let recv_socket = app.clone();
        let recv_table = table.clone();
        tokio::spawn(async move {
            loop {
                if let Ok(msg) = recv_socket.recv().await {
                    if let Ok(mut t) = recv_table.lock() {
                        t.resolve(&msg);
                    }
                }
            }
        });
        tokio::spawn(async move {
            loop {
                let Ok(req) = live.recv().await else { continue };
                let Some(reply) = script(&req.addr, &req.args) else { continue };
                let _ = live.send_to(app_port, &req.addr, reply).await;
            }
        });

        ToolContext {
            coalescer: Arc::new(Mutex::new(c)),
            query: Arc::new(Mutex::new(Some(Arc::new(LiveQuery::new(app, table))))),
        }
    }

    fn mirror_with_tracks(n: i64) -> Coalescer {
        let mut c = one_track_mirror();
        c.observe_delta(Delta {
            addr: "/live/song/get/num_tracks".to_string(),
            args: vec![serde_json::json!(n)],
        });
        c
    }

    #[test]
    fn get_device_chains_takes_no_arguments() {
        // It reads the whole set; making the model supply a track index would
        // defeat the one round trip that justifies the design.
        let schema = tool_schema();
        let tool = schema
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["function"]["name"] == "get_device_chains")
            .unwrap()
            .clone();
        assert_eq!(
            tool["function"]["parameters"]["required"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
    }

    fn description_of(name: &str) -> String {
        tool_schema()
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["function"]["name"] == name)
            .unwrap()["function"]["description"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn a_large_mixer_keeps_returns_and_master_and_names_the_first_track_left_out() {
        let send = |i: usize| mixer::Send { to: format!("«Return {i} with a long name»"), level: "-12.0 dB".into(), automation: None };
        let mut map = mixer::MixerMap {
            tracks: (0..512).map(|t| mixer::TrackMix {
                track: t, volume: "0.0 dB".into(), volume_automation: None, pan: "C".into(), pan_automation: None,
                output: "«Main»".into(), group_track: None, sends: (0..12).map(send).collect(),
            }).collect(),
            returns: vec![],
            master: None,
            missing_tracks: vec![],
            missing_returns: vec![],
        };
        let first = trim_mixer_for_model(&mut map).expect("512 tracks with 12 sends exceed the budget");
        assert_eq!(first as usize, map.tracks.len());
        assert!(serde_json::to_vec(&map).unwrap().len() <= MAX_MAP_BYTES);
        let mut small = mixer::MixerMap { tracks: map.tracks[..2].to_vec(), ..map };
        assert_eq!(trim_mixer_for_model(&mut small), None);
        assert_eq!(small.tracks.len(), 2);
    }

    // intro.als: the 808 placement starts at beat 73.5 with its start marker
    // at 3 inside a [0, 4) loop. Its D1 at source 0 first sounds after one
    // wrap, at 74.5 (19.3.3), not at the clip's start.
    #[test]
    fn a_note_before_the_start_marker_first_sounds_after_the_loop_wraps() {
        let region = clip_notes::LoopRegion { start_beats: 0.0, end_beats: 4.0 };
        let at = |note| first_sounding(note, 73.5, 14.0, 3.0, Some(&region));
        assert_eq!(at(3.25), Some(73.75));
        assert_eq!(at(0.0), Some(74.5));
        assert_eq!(at(1.5), Some(76.0));
        assert_eq!(at(5.0), None);
        // Without a loop, a note before the marker never plays here.
        assert_eq!(first_sounding(0.0, 73.5, 14.0, 3.0, None), None);
        assert_eq!(first_sounding(3.5, 73.5, 14.0, 3.0, None), Some(74.0));
        // A note past the placement's end does not sound.
        assert_eq!(first_sounding(3.5, 73.5, 0.25, 3.0, None), None);
    }

    // The same intro.als placement: five passes start at 73.5 (the partial
    // first one, from the marker), then every wrap from 74.5.
    #[test]
    fn a_looped_note_sounds_once_per_pass_it_reaches() {
        let region = clip_notes::LoopRegion { start_beats: 0.0, end_beats: 4.0 };
        assert_eq!(loop_pass_starts(73.5, 14.0, 3.0, &region), vec![73.5, 74.5, 78.5, 82.5, 86.5]);
        let times = |note| sounding_times(note, 73.5, 14.0, 3.0, Some(&region)).collect::<Vec<_>>();
        assert_eq!(times(3.25), vec![73.75, 77.75, 81.75, 85.75]);
        assert_eq!(times(0.0), vec![74.5, 78.5, 82.5, 86.5]);
        // The placement ends at 87.5, before the fourth 1.5 at 88.0.
        assert_eq!(times(1.5), vec![76.0, 80.0, 84.0]);
        assert!(times(5.0).is_empty());
        assert_eq!(sounding_times(3.5, 73.5, 14.0, 3.0, None).collect::<Vec<_>>(), vec![74.0]);
        assert_eq!(sounding_times(0.0, 73.5, 14.0, 3.0, None).count(), 0);
        // A note before the marker first sounds on pass 2.
        assert_eq!(pass_of(73.75, 73.5, 3.0, Some(&region)), 1);
        assert_eq!(pass_of(74.5, 73.5, 3.0, Some(&region)), 2);
        assert_eq!(pass_of(86.5, 73.5, 3.0, Some(&region)), 5);
    }

    fn bass_loop(length_beats: f64, muted: &[f64]) -> clip_notes::ClipNotes {
        let note = |(pitch, name, start): (i32, &str, f64)| clip_notes::Note {
            pitch, note: name.into(), start, duration: 0.5, velocity: 100.0, mute: muted.contains(&start), probability: 1.0,
        };
        let region = clip_notes::LoopRegion { start_beats: 0.0, end_beats: 4.0 };
        clip_notes::ClipNotes {
            notes: [(45, "A1", 0.0), (48, "C2", 1.0), (52, "E2", 2.0), (55, "G2", 3.0)].map(note).to_vec(),
            length_beats, source_start_beats: Some(0.0), note_range: Some(region.clone()),
            loop_region: Some(region), loop_state_known: true, groove: None, clip_muted: None, missing_reason: None,
        }
    }

    // A 1-bar, four-note loop stretched over bars 2 and 3. A pilot answer
    // said the track had four notes; it plays eight.
    #[test]
    fn a_stretched_loop_lists_every_note_as_it_plays() {
        let played = played_notes(&bass_loop(4.0, &[]), Some((4, 4)), 4.0, 8.0, None).ok().unwrap();
        let listed: Vec<_> = played.iter().map(|n| (n["note"].as_str().unwrap(), n["timeline_position"].as_str().unwrap(), n["clip_position"].as_str().unwrap(), n["pass"].as_u64().unwrap())).collect();
        assert_eq!(listed, [
            ("A1", "2.1.1", "1.1.1", 1), ("C2", "2.2.1", "1.2.1", 1), ("E2", "2.3.1", "1.3.1", 1), ("G2", "2.4.1", "1.4.1", 1),
            ("A1", "3.1.1", "1.1.1", 2), ("C2", "3.2.1", "1.2.1", 2), ("E2", "3.3.1", "1.3.1", 2), ("G2", "3.4.1", "1.4.1", 2),
        ]);
        assert!(played[0].get("start").is_none() && played[0].get("mute").is_none(), "{}", played[0]);
        let mut payload = json!({});
        add_loop_passes(&mut payload, &bass_loop(4.0, &[]), Some((4, 4)), 4.0, 8.0);
        assert_eq!(payload, json!({
            "loop": "a 1-bar loop of 4 notes played 2 times total (plays once, repeats once), bars 2-3",
            "loop_passes": 2, "loop_repeats": 1, "loop_pass_starts": ["2.1.1", "3.1.1"],
        }));
        let mut once = json!({});
        add_loop_passes(&mut once, &bass_loop(4.0, &[2.0]), Some((4, 4)), 4.0, 4.0);
        assert_eq!(once["loop"], json!("a 1-bar loop of 3 notes played once (0 repeats), bar 2"));
        assert_eq!(once["loop_repeats"], json!(0));
        let mut odd = json!({});
        add_loop_passes(&mut odd, &bass_loop(4.0, &[]), Some((7, 8)), 0.0, 7.0);
        assert_eq!(odd["loop"], json!("a 4-beat loop of 4 notes played 2 times total (plays once, repeats once), bars 1-2; the last pass is cut short"));
    }

    #[test]
    fn a_partial_last_pass_and_a_muted_note_do_not_sound() {
        // Seven beats: the second pass stops before its G2.
        let played = played_notes(&bass_loop(4.0, &[1.0]), Some((4, 4)), 4.0, 7.0, None).ok().unwrap();
        let at: Vec<_> = played.iter().map(|n| n["timeline_position"].as_str().unwrap()).collect();
        assert_eq!(at, ["2.1.1", "2.3.1", "2.4.1", "3.1.1", "3.3.1"]);
    }

    #[test]
    fn a_range_lists_only_the_notes_that_start_inside_it() {
        let played = played_notes(&bass_loop(4.0, &[]), Some((4, 4)), 4.0, 8.0, Some((8.0, 10.0))).ok().unwrap();
        let at: Vec<_> = played.iter().map(|n| n["timeline_position"].as_str().unwrap()).collect();
        assert_eq!(at, ["3.1.1", "3.2.1"]);
    }

    #[test]
    fn a_long_loop_falls_back_to_the_source_notes() {
        // 64 bars is exactly the cap; one more bar is past it.
        assert_eq!(played_notes(&bass_loop(4.0, &[]), Some((4, 4)), 0.0, 256.0, None).ok().unwrap().len(), MAX_UNROLLED_NOTES);
        assert!(matches!(played_notes(&bass_loop(4.0, &[]), Some((4, 4)), 0.0, 260.0, None), Err(SourceView::TooMany)));
        assert_eq!(played_notes(&bass_loop(4.0, &[]), Some((4, 4)), 0.0, 260.0, Some((4.0, 12.0))).ok().unwrap().len(), 8);
        // Without a signature there are no positions to give.
        assert!(matches!(played_notes(&bass_loop(4.0, &[]), None, 0.0, 8.0, None), Err(SourceView::Unplaceable)));
        let mut payload = json!({});
        add_loop_passes(&mut payload, &bass_loop(4.0, &[]), Some((4, 4)), 0.0, 400.0);
        assert_eq!(payload["loop_passes"], json!(100));
        assert_eq!(payload["loop_repeats"], json!(99));
        assert_eq!(payload["loop"], json!("a 1-bar loop of 4 notes played 100 times total (plays once, repeats 99 times), bars 1-100"));
        assert_eq!(payload["loop_pass_starts"].as_array().unwrap().len(), MAX_LISTED_PASSES);
    }

    #[test]
    fn a_note_that_can_never_play_is_not_listed_as_sounding() {
        let mut clip = bass_loop(4.0, &[]);
        clip.notes[1].probability = 0.0;
        let played = played_notes(&clip, Some((4, 4)), 4.0, 4.0, None).ok().unwrap();
        let at: Vec<_> = played.iter().map(|n| n["note"].as_str().unwrap()).collect();
        assert_eq!(at, ["A1", "E2", "G2"]);
        let mut payload = json!({});
        add_loop_passes(&mut payload, &clip, Some((4, 4)), 4.0, 4.0);
        assert_eq!(payload["loop"], json!("a 1-bar loop of 3 notes played once (0 repeats), bar 2"));
    }

    #[test]
    fn pass_words_describe_a_loop_without_counting_notes() {
        let region = clip_notes::LoopRegion { start_beats: 0.0, end_beats: 4.0 };
        let words = pass_words((4, 4), 152.0, 14.0, 0.0, 4, &region).unwrap();
        assert_eq!((words.size.as_str(), words.times.as_str(), words.span.as_str(), words.partial.as_str()),
            ("1-bar", "4 times total (plays once, repeats 3 times)", "bars 39-42", "; the last pass is cut short"));
        assert_eq!(bar_span(4.0, 4.0, 4.0), "bar 2");
    }

    // From the marker at beat 3, one beat of a four-note loop plays only G2.
    #[test]
    fn a_partial_pass_is_named_in_the_loop_summary() {
        let mut clip = bass_loop(4.0, &[]);
        clip.source_start_beats = Some(3.0);
        let played = played_notes(&clip, Some((4, 4)), 0.0, 1.0, None).ok().unwrap();
        assert_eq!(played.len(), 1);
        let mut payload = json!({});
        add_loop_passes(&mut payload, &clip, Some((4, 4)), 0.0, 1.0);
        assert_eq!(payload["loop"], json!("a 1-bar loop of 4 notes played once (0 repeats), bar 1; the first pass starts mid-loop"));
        let mut both = json!({});
        add_loop_passes(&mut both, &clip, Some((4, 4)), 0.0, 6.0);
        assert_eq!(both["loop"], json!("a 1-bar loop of 4 notes played 3 times total (plays once, repeats 2 times), bars 1-2; the first pass starts mid-loop and the last pass is cut short"));
    }

    fn placed(clip: clip_notes::ClipNotes, muted: bool) -> arrangement::ArrangementClipNotes {
        arrangement::ArrangementClipNotes {
            name: Some("Bass".into()), start: 4.0, length: 8.0, muted, is_midi: true,
            loop_region: Some(arrangement::LoopRegion { start_beats: 0.0, end_beats: 4.0 }), notes: clip,
        }
    }

    #[test]
    fn a_muted_clip_is_read_as_source_and_says_why() {
        let (payload, _) = arrangement_notes_payload(placed(bass_loop(4.0, &[]), true), Some((4, 4)), 0, None);
        assert_eq!(payload["view"], "source");
        assert!(payload["view_reason"].as_str().unwrap().contains("muted"), "{payload}");
    }

    #[test]
    fn a_clip_that_cannot_be_placed_says_why() {
        let (payload, _) = arrangement_notes_payload(placed(bass_loop(4.0, &[]), false), None, 0, None);
        assert_eq!(payload["view"], "source");
        assert!(payload["view_reason"].as_str().unwrap().contains("time signature"), "{payload}");
    }

    #[test]
    fn a_partial_read_does_not_give_its_note_count_as_the_clip_total() {
        let mut clip = bass_loop(4.0, &[]);
        clip.missing_reason = Some("too_large".into());
        let (payload, _) = arrangement_notes_payload(placed(clip, false), Some((4, 4)), 0, None);
        assert_eq!(payload["view"], "source");
        assert!(payload.get("source_notes").is_none(), "{payload}");
        let (whole, _) = arrangement_notes_payload(placed(bass_loop(4.0, &[]), false), Some((4, 4)), 0, None);
        assert_eq!(whole["source_notes"], 4);
    }

    // The second page holds one note; the loop still holds all four.
    #[test]
    fn a_later_page_still_describes_the_whole_loop() {
        let (payload, _) = arrangement_notes_payload(placed(bass_loop(4.0, &[]), false), Some((4, 4)), 3, None);
        assert_eq!(payload["count"], 1);
        assert_eq!(payload["loop"], json!("a 1-bar loop of 4 notes played 2 times total (plays once, repeats once), bars 2-3"));
    }

    #[test]
    fn single_pass_looping_clip_omits_repeats_every_fields() {
        let mut clip = placed(bass_loop(8.0, &[]), false);
        clip.length = 8.0;
        clip.loop_region = Some(arrangement::LoopRegion { start_beats: 0.0, end_beats: 8.0 });
        clip.notes.loop_region = Some(clip_notes::LoopRegion { start_beats: 0.0, end_beats: 8.0 });
        let (payload, _) = arrangement_notes_payload(clip, Some((4, 4)), 0, None);
        assert_eq!(payload["loop_passes"], json!(1));
        assert_eq!(payload["loop_repeats"], json!(0));
        assert!(payload.get("repeats_every_beats").is_none(), "{payload}");
        assert!(payload.get("repeats_every_bars").is_none(), "{payload}");
    }

    #[test]
    fn pitch_summary_reports_ableton_range_and_skips_drum_racks_and_muted_notes() {
        let mut melodic = json!({
            "view": "played",
            "notes": [
                { "pitch": 48, "note": "C2", "velocity": 100.0 },
                { "pitch": 50, "note": "D2", "velocity": 100.0 },
                { "pitch": 47, "note": "B1", "velocity": 100.0 },
                { "pitch": 24, "note": "C0", "mute": true, "velocity": 100.0 },
                { "pitch": 72, "note": "C4", "probability": 0.0, "velocity": 100.0 },
            ],
        });
        add_pitch_summary(&mut melodic, false);
        assert_eq!(melodic["pitch_summary"], json!({
            "lowest": "B1 (MIDI 47)",
            "highest": "D2 (MIDI 50)",
            "span_semitones": 3,
            "distinct_notes": ["B1", "C2", "D2"],
            "ableton_middle_c": "C3 (MIDI 60)",
        }));

        let mut drums = json!({ "view": "played", "notes": [{ "pitch": 36, "note": "C1" }] });
        add_pitch_summary(&mut drums, true);
        assert!(drums.get("pitch_summary").is_none());
    }

    #[test]
    fn muted_notes_are_capped_like_any_note_list() {
        let note = |start| clip_notes::Note {
            pitch: 45, note: "A1".into(), start, duration: 0.25, velocity: 100.0, mute: true, probability: 1.0,
        };
        let mut clip = bass_loop(4.0, &[]);
        clip.notes.extend((0..MAX_NOTES_FOR_MODEL + 5).map(|i| note(i as f64 / 1024.0)));
        let (payload, trimmed) = arrangement_notes_payload(placed(clip, false), Some((4, 4)), 0, None);
        assert_eq!(payload["view"], "played");
        assert_eq!(payload["muted_notes"].as_array().unwrap().len(), MAX_NOTES_FOR_MODEL);
        assert!(trimmed.unwrap().contains("omitted 5"));
    }

    // The pilot's «Dorian #4» was a Scale device ahead of the instrument:
    // every note the clip sent was moved before it sounded.
    #[test]
    fn only_midi_effects_ahead_of_the_instrument_change_what_plays() {
        let devices = ["«Dorian #4» (Scale) [midi effect]", "«Bass» (Operator) [instrument]", "«Arp» (Arpeggiator) [midi effect]", "«EQ»"]
            .map(String::from)
            .to_vec();
        assert_eq!(
            effects_before_instrument(devices, vec![(4, true), (1, true), (4, true), (2, true)]),
            vec!["«Dorian #4» (Scale) [midi effect]"]
        );
        assert!(effects_before_instrument(vec!["«Bass»".into()], vec![(1, true)]).is_empty());
        // A Scale switched off changes nothing.
        assert!(effects_before_instrument(vec!["«Scale» [midi effect] [off]".into()], vec![(4, false)]).is_empty());
        let mut payload = json!({});
        add_pre_midi_effects(&mut payload, None);
        assert_eq!(payload["pre_midi_effects_unread"], true);
        let mut payload = json!({});
        add_pre_midi_effects(&mut payload, Some(vec![]));
        assert_eq!(payload, json!({}));
    }

    #[test]
    fn the_chain_map_points_at_the_mixer_for_returns_and_master() {
        // It iterates song.tracks. A model told it saw the whole mix will
        // report no reverb when the reverb is on a return.
        let description = description_of("get_device_chains");
        assert!(description.contains("every regular track"));
        assert!(description.contains("Return and master chains come from get_mixer"));
    }

    #[test]
    fn the_chain_map_says_what_its_labels_mean() {
        // [off] is the state at the playhead, which automation can change.
        let description = description_of("get_device_chains");
        for label in ["[off]", "[midi effect]", "[instrument]", "(Scale)", "automation at the playhead"] {
            assert!(description.contains(label), "{label}");
        }
    }

    #[test]
    fn automation_is_never_presented_as_the_setting() {
        for tool in ["get_device_params", "get_mixer"] {
            assert!(description_of(tool).contains("only the value at the playhead") || description_of(tool).contains("only its value at the playhead"), "{tool}");
        }
    }

    #[test]
    fn the_parameter_read_says_it_does_report_the_on_off_switch() {
        // The mirror image of the test above, and the reason the two are
        // separate: `Device.parameters[0]` is the device's on/off switch,
        // named `Device On`, for built-ins, plugins and Racks alike, and
        // `device_range.py` returns every parameter's name and formatted
        // value verbatim -- so this tool DOES carry bypass state. Copying
        // the chain map's sentence here told the model it knew less than it
        // did, so it discarded true evidence it was already holding.
        let description = description_of("get_device_params");
        assert!(description.contains("on/off switch"));
        assert!(description.contains("Device On"));
        assert!(
            !description.contains("bypassed is not reported"),
            "the chain map's sentence must not come back onto the parameter read"
        );
    }

    #[test]
    fn every_description_that_mentions_a_rack_now_points_at_the_way_in() {
        // The replaced version of this test asserted that both tools said
        // racks were opaque. They no longer are, and a description that
        // still said so would talk the model out of a tool it has.
        assert!(description_of("get_device_chains").contains("get_rack_contents"));
        assert!(description_of("get_device_params").contains("get_rack_contents"));
    }

    #[test]
    fn the_rack_tool_says_what_an_empty_result_means() {
        // Zero chains has two causes and only one is a model error, so the
        // description has to name both -- "this rack is empty" is a real
        // observation about a set.
        let d = description_of("get_rack_contents");
        assert!(d.contains("not a Rack"));
        assert!(d.contains("empty"));
    }

    #[test]
    fn both_path_tools_require_a_path_and_no_device_index() {
        for name in ["get_device_params", "get_rack_contents"] {
            let schema = tool_schema();
            let tool = schema
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["function"]["name"] == name)
                .unwrap()
                .clone();
            let required = tool["function"]["parameters"]["required"]
                .as_array()
                .unwrap();
            assert!(required.iter().any(|r| r == "track"), "{name}");
            assert!(required.iter().any(|r| r == "path"), "{name}");
            // Two ways to name one device is an ambiguity a model resolves
            // badly and inconsistently.
            assert!(
                tool["function"]["parameters"]["properties"]["device"].is_null(),
                "{name}"
            );
        }
    }

    #[test]
    fn the_schema_offers_all_three_device_tools() {
        let schema = tool_schema();
        let names: Vec<&str> = schema
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        for expected in [
            "get_device_chains",
            "get_device_params",
            "get_rack_contents",
        ] {
            assert!(names.contains(&expected), "{expected}");
        }
    }

    #[tokio::test]
    async fn a_malformed_path_is_refused_before_it_reaches_the_wire() {
        let ctx = disconnected_ctx(one_track_mirror());
        for path in [json!([]), json!([0, 1]), json!([-1]), json!("0.1")] {
            let r = execute(
                &ctx,
                "get_rack_contents",
                &json!({ "track": 0, "path": path }),
            )
            .await;
            assert_eq!(r.missing_reason.as_deref(), Some("bad_arguments"), "{path}");
        }
    }

    #[tokio::test]
    async fn get_device_chains_without_a_track_count_says_so() {
        // Reports why it could not run instead of querying track 0..0 and
        // returning an empty map, which would read as "the set has no
        // devices".
        let ctx = disconnected_ctx(one_track_mirror());
        let r = execute(&ctx, "get_device_chains", &json!({})).await;
        assert_eq!(r.missing_reason.as_deref(), Some("not_in_mirror"));
    }

    #[tokio::test]
    async fn get_device_chains_reads_the_track_count_from_the_mirror() {
        // Pins the lookup shape: num_tracks is KeyArity::None, so the mirror
        // holds it with no key args and the count is args[0]. If this ever
        // drifts, the tool silently degrades to not_in_mirror.
        let ctx = disconnected_ctx(mirror_with_tracks(8));
        let r = execute(&ctx, "get_device_chains", &json!({})).await;
        assert_eq!(
            r.missing_reason.as_deref(),
            Some("not_connected"),
            "got past the mirror read and failed on the socket, as expected"
        );
    }

    #[tokio::test]
    async fn a_track_count_past_the_fan_out_clamp_is_reported_as_truncated() {
        // Live Standard and Suite put no ceiling on the track count, so a
        // set past the clamp is unusual but legal. Returning the first 512
        // tracks with `missing` empty and `missing_reason: null` would tell
        // the model it saw "every regular track", exactly what the tool
        // description promises -- when it saw 512 of 600.
        let ctx = answering_ctx(mirror_with_tracks(600)).await;
        let r = execute(&ctx, "get_device_chains", &json!({})).await;

        let reason = r.missing_reason.clone().unwrap_or_default();
        assert!(
            reason.starts_with("truncated_to_first_512_tracks"),
            "{reason}"
        );
        assert!(
            reason.contains("600"),
            "the real count has to be named: {reason}"
        );
        assert!(
            !r.fresh,
            "a truncated map is not a complete read of the set"
        );

        let tracks = r.value["tracks"].as_array().unwrap();
        let missing = r.value["missing"].as_array().unwrap();
        assert_eq!(
            tracks.len() + missing.len(),
            512,
            "every queried track is accounted for, and none past the clamp was queried"
        );
        assert!(tracks.iter().all(|t| t["track"].as_i64().unwrap() < 512));
    }

    #[tokio::test]
    async fn a_track_count_past_i32_does_not_wrap_into_a_small_fan_out() {
        // 2^32 + 5 narrows to 5 under `as i32`. Clamping on the i64 first is
        // what stops a corrupt mirrored count from turning a whole-set read
        // into a five-track one that reports itself complete.
        let ctx = answering_ctx(mirror_with_tracks(4_294_967_301)).await;
        let r = execute(&ctx, "get_device_chains", &json!({})).await;

        let reason = r.missing_reason.clone().unwrap_or_default();
        assert!(reason.contains("4294967301"), "{reason}");
        let tracks = r.value["tracks"].as_array().unwrap();
        let missing = r.value["missing"].as_array().unwrap();
        assert_eq!(
            tracks.len() + missing.len(),
            512,
            "the count wrapped instead of clamping"
        );
    }

    #[test]
    fn a_track_count_past_i32_still_finishes_the_identity_bracket() {
        // The clamp bounds the two identity brackets as well as the fan-out,
        // and those brackets are SYNCHRONOUS loops over `0..read_tracks`.
        // Move the clamp below them and the loops run over ~4.29e9 indices;
        // the test above would then hang instead of failing, and a hang is
        // a regression nobody reads as one.
        //
        // Asserting on it needs no bracket length exposed from production
        // code -- run the call under a deadline instead. Three details make
        // that report a failure rather than reproduce the hang:
        //   - multi_thread, so the deadline's timer runs on a worker the
        //     synchronous loop is not occupying;
        //   - `tokio::spawn`, so the loop is on a task the deadline can
        //     stop waiting on;
        //   - `shutdown_background`, because dropping a runtime waits for
        //     its tasks, and a task inside a synchronous loop never yields
        //     -- a normal drop would hang the binary after the assertion
        //     failed but before libtest printed it.
        // The clamped path finishes in ~0.02 s against a 5 s deadline.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let finished = rt.block_on(async {
            let ctx = answering_ctx(mirror_with_tracks(4_294_967_301)).await;
            let call =
                tokio::spawn(async move { execute(&ctx, "get_device_chains", &json!({})).await });
            tokio::time::timeout(std::time::Duration::from_secs(5), call).await
        });
        rt.shutdown_background();

        let r = finished
            .expect("the identity bracket ran unclamped over the raw mirrored count")
            .unwrap();
        assert!(r.missing_reason.unwrap_or_default().contains("4294967301"));
    }

    #[tokio::test]
    async fn get_device_params_refuses_a_missing_device_index() {
        let ctx = disconnected_ctx(one_track_mirror());
        let r = execute(&ctx, "get_device_params", &json!({ "track": 0 })).await;
        assert_eq!(r.missing_reason.as_deref(), Some("bad_arguments"));
    }

    #[test]
    fn the_schema_offers_get_arrangement_with_no_arguments() {
        let tool = tool_schema()
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["function"]["name"] == "get_arrangement")
            .cloned()
            .expect("get_arrangement is in the schema");
        assert_eq!(
            tool["function"]["parameters"]["required"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
    }

    #[test]
    fn arrangement_reasons_names_every_partial_read_at_once() {
        let reason = arrangement_reasons(600, 512, &[3], &[7], &[9]).unwrap();
        assert!(reason.contains("truncated_to_first_512_tracks"));
        assert!(reason.contains("no_reply_for_tracks: 3"));
        assert!(reason.contains("timeline_truncated_for_tracks: 7"));
        assert!(reason.contains("timeline_changed_during_read_for_tracks: 9"));
    }

    #[test]
    fn arrangement_reasons_keeps_a_moved_timeline_apart_from_a_silent_track() {
        // Two different things to tell a model: one track handed over real
        // clips that may be mis-paired, the other handed over nothing.
        let reason = arrangement_reasons(4, 4, &[], &[], &[2]).unwrap();
        assert_eq!(
            reason,
            "timeline_changed_during_read_for_tracks: 2 (the clips listed may pair a name \
             with another clip's position)"
        );
        assert!(!reason.contains("no_reply_for_tracks"));
    }

    #[test]
    fn one_based_bar_positions_do_not_relabel_beats_as_bars() {
        let four_four = grid((4, 4)).unwrap();
        assert_eq!(musical_position(0.0, &four_four), Some("1.1.1".into()));
        assert_eq!(musical_position(28.0, &four_four), Some("8.1.1".into()));
        assert_eq!(musical_position(32.0, &four_four), Some("9.1.1".into()));
    }

    #[test]
    fn note_payload_uses_musical_positions_without_rounding_microtiming() {
        let notes = vec![clip_notes::Note {
            pitch: 40,
            note: "E1".into(),
            start: 2.005_472,
            duration: 0.494_528_1,
            velocity: 100.0,
            mute: false,
            probability: 1.0,
        }];
        let payload = notes_payload(&notes, Some((4, 4)), Some(28.0));
        assert_eq!(payload[0]["start"], json!(2.005_472));
        assert_eq!(payload[0]["duration"], json!(0.494_528_1));
        assert_eq!(payload[0]["clip_position"], json!("1.3.1 + 0.005472 beats"));
        assert_eq!(
            payload[0]["timeline_position"],
            json!("8.3.1 + 0.005472 beats")
        );
        assert!(payload[0].get("duration_notation").is_none());
    }

    // Live's ruler counts the denominator unit as the beat. The fourth
    // eighth of a 6/8 bar is 1.4.1 on that ruler, not 1.2.3.
    #[test]
    fn positions_count_the_denominator_unit_as_the_beat() {
        let six_eight = grid((6, 8)).unwrap();
        assert_eq!(musical_position(1.5, &six_eight), Some("1.4.1".into()));
        assert_eq!(musical_position(3.0, &six_eight), Some("2.1.1".into()));
        assert_eq!(musical_position(0.25, &six_eight), Some("1.1.2".into()));
        let two_two = grid((2, 2)).unwrap();
        assert_eq!(musical_position(2.0, &two_two), Some("1.2.1".into()));
        assert!(grid((4, 3)).is_none());
    }

    #[test]
    fn duration_notation_names_only_plain_note_values() {
        assert_eq!(duration_notation(4.0), Some("whole note".into()));
        assert_eq!(duration_notation(3.0), Some("dotted 1/2 note".into()));
        assert_eq!(duration_notation(0.75), Some("dotted 1/8 note".into()));
        assert_eq!(duration_notation(8.0), None);
        assert_eq!(duration_notation(1.25), None);
        assert_eq!(duration_notation(0.4945), None);
    }

    #[test]
    fn duration_notation_does_not_wait_for_a_signature() {
        let notes = vec![clip_notes::Note {
            pitch: 40,
            note: "E1".into(),
            start: 0.0,
            duration: 1.0,
            velocity: 100.0,
            mute: false,
            probability: 1.0,
        }];
        let payload = notes_payload(&notes, None, None);
        assert_eq!(payload[0]["duration_notation"], json!("1/4 note"));
        assert!(payload[0].get("clip_position").is_none());
    }

    #[test]
    fn notes_beyond_the_model_cap_are_dropped_with_a_count() {
        let mut notes: Vec<clip_notes::Note> = (0..MAX_NOTES_FOR_MODEL + 3)
            .map(|i| clip_notes::Note {
                pitch: 40,
                note: "E1".into(),
                start: i as f64,
                duration: 0.25,
                velocity: 100.0,
                mute: false,
                probability: 1.0,
            })
            .collect();
        let reason = trim_notes_for_model(&mut notes).unwrap();
        assert_eq!(notes.len(), MAX_NOTES_FOR_MODEL);
        assert!(reason.contains("omitted 3 later notes"), "{reason}");
        let mut few = notes[..2].to_vec();
        assert!(trim_notes_for_model(&mut few).is_none());
    }

    #[test]
    fn note_and_loop_payloads_use_one_based_sixteenths_on_grid() {
        let notes = vec![clip_notes::Note {
            pitch: 40,
            note: "E1".into(),
            start: 0.25,
            duration: 0.5,
            velocity: 100.0,
            mute: false,
            probability: 1.0,
        }];
        let payload = notes_payload(&notes, Some((4, 4)), Some(32.0));
        assert_eq!(payload[0]["clip_position"], json!("1.1.2"));
        assert_eq!(payload[0]["timeline_position"], json!("9.1.2"));
        assert_eq!(payload[0]["duration_notation"], json!("1/8 note"));
        let loop_region = loop_region_payload(0.0, 4.0, Some((4, 4)));
        assert_eq!(loop_region["start_position"], json!("1.1.1"));
        assert_eq!(loop_region["end_position"], json!("2.1.1"));
    }

    #[test]
    fn note_tool_descriptions_require_readable_positions_for_editing() {
        for name in ["get_clip_notes", "get_arrangement_notes"] {
            let description = description_of(name);
            assert!(description.contains("duration_notation"), "{name}");
            assert!(description.contains("microtiming"), "{name}");
            assert!(description.contains("denominator unit"), "{name}");
        }
        assert!(description_of("get_arrangement_notes").contains("where the note first sounds in the song"));
        assert!(description_of("get_clip_notes").contains("clip_position"));
        assert!(description_of("get_arrangement_notes").contains("timeline_position"));
        assert!(description_of("get_arrangement").contains("first_unmuted_start"));
        assert!(description_of("get_arrangement").contains("start_position"));
        for name in ["get_arrangement", "get_arrangement_notes"] {
            assert!(description_of(name).contains("end_position, the first position after the clip"), "{name}");
        }
        assert!(description_of("get_arrangement").contains("sections"));
        assert!(description_of("get_arrangement").contains("never add length_bars to start_position"));
    }

    #[test]
    fn arrangement_payload_gives_positions_live_shows_and_each_track_its_first_unmuted_start() {
        // "When does the hat come in" must be a lookup, not a scan of hundreds
        // of placements, and a bar number alone drops the beat: 9.2.1 is not 9.1.1.
        let clip = |index, start, muted| arrangement::ArrangementClip {
            index,
            name: None,
            start,
            length: 4.0,
            muted,
            is_midi: true,
            loop_region: None,
        };
        let map = arrangement::ArrangementMap {
            tracks: vec![
                arrangement::TrackArrangement {
                    track: 0,
                    clips: vec![clip(0, 0.0, true), clip(1, 33.0, false), clip(2, 40.0, false)],
                    truncated: false,
                    next_clip_index: None,
                    changed: false,
                },
                arrangement::TrackArrangement {
                    track: 1,
                    clips: vec![clip(0, 8.0, true)],
                    truncated: false,
                    next_clip_index: None,
                    changed: false,
                },
            ],
            missing: vec![],
            changed: vec![],
        };
        let payload = arrangement_payload(&map, Some((4, 4)));
        assert_eq!(
            payload["time_signature"],
            json!({ "numerator": 4, "denominator": 4 })
        );
        let track = &payload["tracks"][0];
        assert_eq!(track["clips"][0]["start_position"], json!("1.1.1"));
        assert_eq!(track["clips"][1]["start_position"], json!("9.2.1"));
        assert_eq!(track["clips"][1]["end_position"], json!("10.2.1"));
        assert_eq!(track["clips"][1]["length_bars"], json!(1.0));
        assert!(track["clips"][1].get("bar_start").is_none());
        assert_eq!(track["first_unmuted_start"], json!("9.2.1"));
        assert!(payload["tracks"][1].get("first_unmuted_start").is_none());
    }

    #[test]
    fn arrangement_notes_timing_gives_the_position_live_shows() {
        let mut payload = json!({});
        add_bar_timing(&mut payload, 33.0, 8.0, Some((4, 4)));
        assert_eq!(payload["start_position"], json!("9.2.1"));
        assert_eq!(payload["end_position"], json!("11.2.1"));
        assert_eq!(payload["length_bars"], json!(2.0));
        assert!(payload.get("bar_start").is_none());
    }

    #[test]
    fn arrangement_end_position_is_the_first_position_after_the_clip_in_any_signature() {
        // The same meaning as a loop_region's end_position: 16 bars from 1.1.1
        // end at 17.1.1, so "ends where the Drop starts" is a string match.
        let clip = |start, length| arrangement::ArrangementClip {
            index: 0,
            name: None,
            start,
            length,
            muted: false,
            is_midi: true,
            loop_region: None,
        };
        let map = |clips| arrangement::ArrangementMap {
            tracks: vec![arrangement::TrackArrangement {
                track: 0,
                clips,
                truncated: false,
                next_clip_index: None,
                changed: false,
            }],
            missing: vec![],
            changed: vec![],
        };
        let four = arrangement_payload(&map(vec![clip(0.0, 64.0), clip(96.0, 32.0)]), Some((4, 4)));
        assert_eq!(four["tracks"][0]["clips"][0]["end_position"], json!("17.1.1"));
        assert_eq!(four["tracks"][0]["clips"][1]["end_position"], json!("33.1.1"));
        // 6/8: a bar is 3 quarter notes and the beat digit counts eighths.
        let six = arrangement_payload(&map(vec![clip(0.0, 3.0), clip(0.0, 4.5)]), Some((6, 8)));
        assert_eq!(six["tracks"][0]["clips"][0]["end_position"], json!("2.1.1"));
        assert_eq!(six["tracks"][0]["clips"][1]["end_position"], json!("2.4.1"));
        let none = arrangement_payload(&map(vec![clip(0.0, 4.0)]), None);
        assert!(none["tracks"][0]["clips"][0].get("end_position").is_none());
    }

    #[test]
    fn a_looping_placement_says_how_many_bars_its_loop_is() {
        // A loop_region of [0, 4] read as bars became "a four-bar loop" in two eval answers.
        let looping = arrangement::ArrangementClip {
            index: 0,
            name: None,
            start: 0.0,
            length: 64.0,
            muted: false,
            is_midi: true,
            loop_region: Some(arrangement::LoopRegion { start_beats: 0.0, end_beats: 4.0 }),
        };
        let plain = arrangement::ArrangementClip { loop_region: None, ..looping.clone() };
        let map = |clips| arrangement::ArrangementMap {
            tracks: vec![arrangement::TrackArrangement {
                track: 0,
                clips,
                truncated: false,
                next_clip_index: None,
                changed: false,
            }],
            missing: vec![],
            changed: vec![],
        };
        let four = arrangement_payload(&map(vec![looping.clone(), plain]), Some((4, 4)));
        assert_eq!(four["tracks"][0]["clips"][0]["repeats_every_bars"], json!(1.0));
        assert!(four["tracks"][0]["clips"][1].get("repeats_every_bars").is_none());
        let six = arrangement_payload(&map(vec![looping.clone()]), Some((6, 8)));
        assert_eq!(six["tracks"][0]["clips"][0]["repeats_every_bars"], json!(4.0 / 3.0));
        let none = arrangement_payload(&map(vec![looping]), None);
        assert!(none["tracks"][0]["clips"][0].get("repeats_every_bars").is_none());
        assert!(description_of("get_arrangement").contains("repeats_every_bars, the loop's length in bars"));
    }

    fn cue_points_mirror(args: Vec<serde_json::Value>) -> Mutex<Coalescer> {
        let mut c = Coalescer::new();
        c.observe_delta(Delta { addr: "/live/mixingpal/get/cue_points".to_string(), args });
        Mutex::new(c)
    }

    #[test]
    fn locators_are_read_from_the_mirror_in_song_order_and_only_when_whole() {
        let unsorted = cue_points_mirror(vec![json!(2), json!("Drop"), json!(64.0), json!("Intro"), json!(0.0)]);
        assert_eq!(
            locators(&unsorted),
            Some(vec![("Intro".to_string(), 0.0), ("Drop".to_string(), 64.0)])
        );
        assert_eq!(locators(&cue_points_mirror(vec![json!(0)])), Some(vec![]));
        // A reply cut to one datagram: a late placement would land in the last
        // locator that fit, so no sections rather than wrong ones.
        assert_eq!(locators(&cue_points_mirror(vec![json!(3), json!("Intro"), json!(0.0)])), None);
        assert_eq!(locators(&cue_points_mirror(vec![json!(1), json!("Intro")])), None);
        assert_eq!(locators(&Mutex::new(Coalescer::new())), None);
    }

    #[test]
    fn each_placement_names_the_sections_it_overlaps_as_the_sections_line_defines_them() {
        let clip = |index, start, length| arrangement::ArrangementClip {
            index,
            name: None,
            start,
            length,
            muted: false,
            is_midi: true,
            loop_region: None,
        };
        let map = arrangement::ArrangementMap {
            tracks: vec![arrangement::TrackArrangement {
                track: 0,
                clips: vec![
                    clip(0, 0.0, 8.0),
                    clip(1, 16.0, 48.0),
                    clip(2, 56.0, 16.0),
                    clip(3, 96.0, 32.0),
                    clip(4, 63.98, 32.02),
                    clip(5, 150.0, 10.0),
                ],
                truncated: false,
                next_clip_index: None,
                changed: false,
            }],
            missing: vec![],
            changed: vec![],
        };
        let locators = [
            ("Intro\n«x»".to_string(), 16.0),
            ("Drop".to_string(), 64.0),
            ("Break".to_string(), 96.0),
            ("Drop 2".to_string(), 128.0),
        ];
        let mut payload = arrangement_payload(&map, None);
        add_sections(&mut payload, &locators);
        let sections = |i: usize| payload["tracks"][0]["clips"][i]["sections"].clone();
        assert_eq!(sections(0), json!([]));
        // Ends exactly on the Drop locator, so it does not play in the Drop.
        // The names are producer text and arrive fenced.
        assert_eq!(sections(1), json!(["«Intro x»"]));
        assert_eq!(sections(2), json!(["«Intro x»", "«Drop»"]));
        assert_eq!(sections(3), json!(["«Break»"]));
        // A hair off the grid is the sixteenth it snaps to, as on the SECTIONS line.
        assert_eq!(sections(4), json!(["«Drop»"]));
        assert_eq!(sections(5), json!(["«Drop 2»"]));

        let mut without = arrangement_payload(&map, None);
        add_sections(&mut without, &[]);
        assert!(without["tracks"][0]["clips"][0].get("sections").is_none());
    }

    #[tokio::test]
    async fn get_arrangement_reads_sections_from_the_mirrored_locators() {
        let q = arrangement::tests::fake_live(arrangement::tests::FakeLive {
            timelines: vec![vec![("".into(), 0.0, 64.0), ("".into(), 96.0, 128.0)]],
            ..Default::default()
        }).await;
        let mut mirror = mirror_with_tracks(1);
        mirror.observe_delta(Delta {
            addr: "/live/mixingpal/get/cue_points".to_string(),
            args: vec![json!(3), json!("Intro"), json!(0.0), json!("Drop"), json!(64.0), json!("Break"), json!(96.0)],
        });
        let ctx = ToolContext {
            coalescer: Arc::new(Mutex::new(mirror)),
            query: Arc::new(Mutex::new(Some(q))),
        };
        let r = execute(&ctx, "get_arrangement", &json!({})).await;
        assert_eq!(r.missing_reason, None);
        assert_eq!(r.value["tracks"][0]["clips"][0]["sections"], json!(["«Intro»"]));
        assert_eq!(r.value["tracks"][0]["clips"][1]["sections"], json!(["«Break»"]));
    }

    #[tokio::test]
    async fn arrangement_tracks_carry_their_names() {
        // Without a name the model joins the index against the context block's
        // TRACKS list, and a wrong join files one track's clips under another.
        let q = arrangement::tests::fake_live(arrangement::tests::FakeLive {
            timelines: vec![vec![("".into(), 0.0, 4.0)], vec![]],
            ..Default::default()
        }).await;
        let ctx = ToolContext {
            coalescer: Arc::new(Mutex::new(mirror_with_tracks(2))),
            query: Arc::new(Mutex::new(Some(q))),
        };
        let r = execute(&ctx, "get_arrangement", &json!({})).await;
        assert_eq!(r.missing_reason, None);
        assert_eq!(r.value["tracks"][0]["name"], json!("«Bass»"));
        // The mirror holds no name for track 1, so none is invented.
        assert!(r.value["tracks"][1].get("name").is_none());
    }

    #[test]
    fn arrangement_model_payload_is_bounded_and_explicitly_partial() {
        let clips = (0..(MAX_ARRANGEMENT_CLIPS_FOR_MODEL + 2))
            .map(|index| arrangement::ArrangementClip {
                index: index as i32,
                name: None,
                start: index as f64,
                length: 1.0,
                muted: false,
                is_midi: true,
                loop_region: None,
            })
            .collect();
        let mut map = arrangement::ArrangementMap {
            tracks: vec![arrangement::TrackArrangement {
                track: 0,
                clips,
                truncated: false,
                next_clip_index: None,
                changed: false,
            }],
            missing: vec![],
            changed: vec![],
        };
        let reason = trim_arrangement_for_model(&mut map).unwrap();
        assert_eq!(map.tracks[0].clips.len(), MAX_ARRANGEMENT_CLIPS_FOR_MODEL);
        assert!(map.tracks[0].truncated);
        assert!(reason.contains("omitted 2 later placements"));
    }

    #[tokio::test]
    async fn arrangement_section_filter_keeps_later_tracks_before_the_output_cap() {
        let q = arrangement::tests::fake_live(arrangement::tests::FakeLive {
            timelines: vec![
                (0..600).map(|i| (String::new(), i as f32 + 128.0, i as f32 + 129.0)).collect(),
                vec![("ends at break".into(), 32.0, 64.0),
                     ("crosses break start".into(), 60.0, 68.0),
                     ("inside break".into(), 80.0, 84.0),
                     ("starts after break".into(), 128.0, 132.0)],
            ],
            ..Default::default()
        }).await;
        let ctx = ToolContext {
            coalescer: Arc::new(Mutex::new(mirror_with_tracks(2))),
            query: Arc::new(Mutex::new(Some(q))),
        };
        let r = execute(&ctx, "get_arrangement", &json!({"start_beats":64,"end_beats":128})).await;
        assert_eq!(r.missing_reason, None);
        assert_eq!(r.value["tracks"][0]["clips"], json!([]));
        let clips = r.value["tracks"][1]["clips"].as_array().unwrap();
        assert_eq!(clips.len(), 2);
        assert_eq!(clips[0]["index"], 1);
        assert_eq!(clips[1]["index"], 2);
        assert_eq!(r.value["scope"]["start_beats"], 64.0);
    }

    #[tokio::test]
    async fn a_one_sided_range_reads_to_the_open_end() {
        // A pilot model sent start_beats alone, got a bare bad_arguments,
        // and sent it again until the turn ran out of round trips.
        let q = arrangement::tests::fake_live(arrangement::tests::FakeLive {
            timelines: vec![vec![("intro".into(), 0.0, 16.0), ("drop".into(), 64.0, 96.0), ("outro".into(), 128.0, 160.0)]],
            ..Default::default()
        }).await;
        let ctx = ToolContext {
            coalescer: Arc::new(Mutex::new(mirror_with_tracks(1))),
            query: Arc::new(Mutex::new(Some(q))),
        };
        let indices = |r: &ToolResult| r.value["tracks"][0]["clips"].as_array().unwrap()
            .iter().map(|c| c["index"].as_i64().unwrap()).collect::<Vec<_>>();
        let from = execute(&ctx, "get_arrangement", &json!({"start_beats":64})).await;
        assert_eq!(from.missing_reason, None);
        assert_eq!(indices(&from), vec![1, 2]);
        let until = execute(&ctx, "get_arrangement", &json!({"end_beats":64})).await;
        assert_eq!(until.missing_reason, None);
        assert_eq!(indices(&until), vec![0]);
    }

    #[tokio::test]
    async fn arrangement_offset_recovers_a_track_beyond_the_scan_budget() {
        let q = arrangement::tests::fake_live(arrangement::tests::FakeLive {
            timelines: vec![vec![], (0..900).map(|i| (String::new(), i as f32, i as f32 + 1.0)).collect()],
            silent: vec![0],
            ..Default::default()
        }).await;
        let ctx = ToolContext {
            coalescer: Arc::new(Mutex::new(mirror_with_tracks(2))),
            query: Arc::new(Mutex::new(Some(q))),
        };
        let r = execute(&ctx, "get_arrangement", &json!({"track":1,"clip_offset":768})).await;
        assert_eq!(r.missing_reason, None);
        assert_eq!(r.value["tracks"].as_array().unwrap().len(), 1);
        assert_eq!(r.value["tracks"][0]["track"], 1);
        let clips = r.value["tracks"][0]["clips"].as_array().unwrap();
        assert_eq!(clips.len(), 132);
        assert_eq!(clips[0]["index"], 768);
    }

    #[tokio::test]
    async fn arrangement_refuses_invalid_scope_instead_of_reading_the_whole_set() {
        let ctx = disconnected_ctx(mirror_with_tracks(2));
        for args in [json!({"start_beats":128,"end_beats":64}), json!({"start_beats":-1}), json!({"track":-1}),
                     json!({"clip_offset":1}), json!({"track":0,"clip_offset":-1})] {
            let r = execute(&ctx, "get_arrangement", &args).await;
            assert_eq!(r.missing_reason.as_deref(), Some("bad_arguments"), "{args}");
        }
    }

    #[test]
    fn a_clean_arrangement_read_has_no_reason_at_all() {
        assert_eq!(arrangement_reasons(4, 4, &[], &[], &[]), None);
    }

    #[tokio::test]
    async fn get_arrangement_without_a_track_count_says_so() {
        let ctx = disconnected_ctx(one_track_mirror());
        let r = execute(&ctx, "get_arrangement", &json!({})).await;
        assert_eq!(r.missing_reason.as_deref(), Some("not_in_mirror"));
    }

    #[tokio::test]
    async fn get_sample_needs_exactly_one_target() {
        let ctx = disconnected_ctx(one_track_mirror());
        for args in [
            json!({ "track": 0 }),
            json!({ "track": 0, "slot": 0, "index": 0 }),
            json!({ "track": 0, "index": 0, "path": [0] }),
            json!({ "track": 0, "slot": -1 }),
            json!({ "track": -1, "slot": 0 }),
            json!({ "track": 0, "path": [0, 1] }),
            json!({ "slot": 0 }),
        ] {
            let r = execute(&ctx, "get_sample", &args).await;
            assert_eq!(r.missing_reason.as_deref(), Some("bad_arguments"), "{args}");
        }
    }

    #[test]
    fn every_optional_argument_accepts_null() {
        // GPT-6 Luna sends every property in the schema on every call. With no
        // null to send, it filled `get_sample`'s three targets at once and
        // narrowed whole-set reads to track 0.
        for tool in tool_schema().as_array().unwrap() {
            let params = &tool["function"]["parameters"];
            let name = &tool["function"]["name"];
            let required = params["required"].as_array().unwrap();
            for (key, prop) in params["properties"].as_object().unwrap() {
                let types = prop["type"].as_array();
                let nullable = types.is_some_and(|t| t.contains(&json!("null")));
                assert_eq!(nullable, !required.contains(&json!(key)), "{name} {key}: {}", prop["type"]);
            }
        }
    }

    #[tokio::test]
    async fn a_null_argument_reads_as_absent() {
        let ctx = disconnected_ctx(one_track_mirror());
        let args = json!({ "track": 0, "slot": 0, "index": null, "path": null });
        let r = execute(&ctx, "get_sample", &args).await;
        assert_eq!(r.missing_reason.as_deref(), Some("not_connected"));
    }

    #[tokio::test]
    async fn get_sample_before_the_socket_binds_says_so() {
        let ctx = disconnected_ctx(one_track_mirror());
        let r = execute(&ctx, "get_sample", &json!({ "track": 0, "slot": 0 })).await;
        assert_eq!(r.missing_reason.as_deref(), Some("not_connected"));
    }

    #[tokio::test]
    async fn get_sample_on_a_silent_live_says_no_reply() {
        // A wire-14 connector knows no such address and answers nothing.
        let ctx = answering_ctx(one_track_mirror()).await;
        let r = execute(&ctx, "get_sample", &json!({ "track": 0, "index": 0 })).await;
        assert!(r.missing_reason.as_deref().unwrap().starts_with("no_reply"), "{:?}", r.missing_reason);
        assert_eq!(r.value, serde_json::Value::Null);
    }

    #[test]
    fn the_sample_description_says_it_is_not_the_mix() {
        let schema = tool_schema();
        let d = schema.as_array().unwrap().iter().find(|t| t["function"]["name"] == "get_sample").unwrap()["function"]["description"].as_str().unwrap().to_string();
        assert!(d.contains("not what the mix sounds like"), "{d}");
        assert!(d.contains("file name only"), "{d}");
    }

    #[test]
    fn the_sample_description_says_a_slow_drive_is_worth_one_more_try() {
        let schema = tool_schema();
        let d = schema.as_array().unwrap().iter().find(|t| t["function"]["name"] == "get_sample").unwrap()["function"]["description"].as_str().unwrap().to_string();
        assert!(d.contains("analysis_timeout and file_unreachable often pass"), "{d}");
        assert!(d.contains("ask once more before telling the producer"), "{d}");
    }

    #[tokio::test]
    async fn get_arrangement_notes_refuses_arguments_it_cannot_use() {
        // A negative index is not "the first clip". Python slices from the
        // END on one, so it would resolve inside Live to a real but
        // different clip -- the same reason get_device_params refuses a
        // negative path element before it reaches the wire.
        let ctx = disconnected_ctx(one_track_mirror());
        for args in [
            json!({}),
            json!({ "track": 0 }),
            json!({ "index": 0 }),
            json!({ "track": -1, "index": 0 }),
            json!({ "track": 0, "index": -1 }),
        ] {
            let r = execute(&ctx, "get_arrangement_notes", &args).await;
            assert_eq!(r.missing_reason.as_deref(), Some("bad_arguments"), "{args}");
            assert_eq!(r.value, serde_json::Value::Null, "{args}");
        }
    }

    #[tokio::test]
    async fn get_arrangement_notes_before_the_socket_binds_says_so() {
        let ctx = disconnected_ctx(one_track_mirror());
        let r = execute(
            &ctx,
            "get_arrangement_notes",
            &json!({ "track": 0, "index": 0 }),
        )
        .await;
        assert_eq!(r.missing_reason.as_deref(), Some("not_connected"));
    }

    #[tokio::test]
    async fn arrangement_note_output_honors_the_requested_offset() {
        let ctx = moving_clip_ctx(32.0, 32.0).await;
        let r = execute(&ctx, "get_arrangement_notes", &json!({"track":0,"index":0,"note_offset":1})).await;
        assert_eq!(r.value["notes"], json!([]));
        assert_eq!(r.value["note_offset"], 1);
        assert!(r.value["next_note_offset"].is_null());
    }

    #[tokio::test]
    async fn a_clip_that_never_identifies_itself_is_a_named_gap() {
        // `answering_ctx`'s Live echoes the track index and nothing else, so
        // the identity read decodes nothing -- byte-identical to the silence
        // an out-of-range index produces. The tool must name the gap rather
        // than return an empty note list, which would read as "this clip has
        // no notes in it".
        let ctx = answering_ctx(one_track_mirror()).await;
        let r = execute(
            &ctx,
            "get_arrangement_notes",
            &json!({ "track": 0, "index": 0 }),
        )
        .await;
        assert_eq!(r.missing_reason.as_deref(), Some("no_reply"));
        assert_eq!(r.value, serde_json::Value::Null);
    }

    /// A `ToolContext` whose Live answers `get_arrangement_notes`: the clip
    /// at (0, 0) starts at `first` on the first identity read and at
    /// `second` afterwards, and it holds one note.
    ///
    /// `arrangement.rs` owns the wire behaviour of the bracket; this fake
    /// exists so the STRING the arm maps that outcome to can be pinned.
    /// The tool description quotes `arrangement_clip_identity_changed`
    /// verbatim.
    async fn moving_clip_ctx(first: f32, second: f32) -> ToolContext {
        clip_ctx(first, second, false).await
    }

    /// `edited` makes the note snapshot differ after the first count, which
    /// is what a note moved during the read looks like.
    async fn clip_ctx(first: f32, second: f32, edited: bool) -> ToolContext {
        use crate::osc::requests::RequestTable;
        use crate::osc::socket::OscSocket;

        let live = OscSocket::bind_to(0, 0).await.unwrap();
        let app = Arc::new(OscSocket::bind_to(0, live.local_port()).await.unwrap());
        let app_port = app.local_port();
        let table = Arc::new(Mutex::new(RequestTable::new()));

        let recv_socket = app.clone();
        let recv_table = table.clone();
        tokio::spawn(async move {
            loop {
                if let Ok(msg) = recv_socket.recv().await {
                    if let Ok(mut t) = recv_table.lock() {
                        t.resolve(&msg);
                    }
                }
            }
        });

        tokio::spawn(async move {
            let mut seen_identity = 0;
            let mut seen_counts = 0;
            loop {
                let Ok(req) = live.recv().await else { continue };
                let reply = match req.addr.as_str() {
                    "/live/mixingpal/get/arrangement/identity" => {
                        seen_identity += 1;
                        let start = if seen_identity == 1 { first } else { second };
                        vec![
                            req.args[0].clone(),
                            req.args[1].clone(),
                            rosc::OscType::String("Verse".into()),
                            rosc::OscType::Float(start),
                            rosc::OscType::Float(start + 8.0),
                            rosc::OscType::Bool(false),
                            rosc::OscType::Bool(true),
                            rosc::OscType::Bool(false),
                            rosc::OscType::Float(0.0),
                            rosc::OscType::Float(0.0),
                        ]
                    }
                    "/live/arrangement_clip/get/length" => vec![
                        req.args[0].clone(),
                        req.args[1].clone(),
                        rosc::OscType::Float(8.0),
                    ],
                    "/live/arrangement_clip/get/num_notes" => vec![
                        req.args[0].clone(),
                        req.args[1].clone(),
                        rosc::OscType::Int(1),
                        rosc::OscType::String({
                            seen_counts += 1;
                            if edited && seen_counts > 1 { "b" } else { "a" }.repeat(64)
                        }),
                        rosc::OscType::Float(8.0),
                        rosc::OscType::Bool(false),
                        rosc::OscType::Float(0.0),
                        rosc::OscType::Float(0.0),
                        rosc::OscType::Float(0.0),
                        rosc::OscType::Float(8.0),
                    ],
                    "/live/arrangement_clip/get/notes_window" => vec![
                        req.args[0].clone(),
                        req.args[1].clone(),
                        req.args[2].clone(),
                        rosc::OscType::Int(60),
                        rosc::OscType::Float(0.0),
                        rosc::OscType::Float(0.5),
                        rosc::OscType::Float(100.0),
                        rosc::OscType::Bool(false),
                        rosc::OscType::Float(1.0),
                    ],
                    _ => continue,
                };
                let _ = live.send_to(app_port, &req.addr, reply).await;
            }
        });

        ToolContext {
            coalescer: Arc::new(Mutex::new(one_track_mirror())),
            query: Arc::new(Mutex::new(Some(Arc::new(LiveQuery::new(app, table))))),
        }
    }

    // An emptied read reaching the model as `notes: []` reads as an empty clip.
    #[tokio::test]
    async fn notes_edited_mid_read_are_a_missing_result_not_an_empty_clip() {
        let ctx = clip_ctx(32.0, 32.0, true).await;
        let r = execute(&ctx, "get_arrangement_notes", &json!({ "track": 0, "index": 0 })).await;
        assert_eq!(r.missing_reason.as_deref(), Some("clip_changed"));
        assert_eq!(r.value, serde_json::Value::Null);
    }

    #[tokio::test]
    async fn a_clip_that_moved_mid_read_reports_the_literal_the_docs_quote() {
        let ctx = moving_clip_ctx(32.0, 28.0).await;
        let r = execute(
            &ctx,
            "get_arrangement_notes",
            &json!({ "track": 0, "index": 0 }),
        )
        .await;
        assert_eq!(
            r.missing_reason.as_deref(),
            Some("arrangement_clip_identity_changed")
        );
        // A named gap, not a plausible answer: returning the notes with a
        // warning beside them invites the model to use them anyway.
        assert_eq!(r.value, serde_json::Value::Null);
        assert!(!r.fresh);
    }

    #[tokio::test]
    async fn a_clip_that_stayed_put_returns_its_notes_and_its_own_timing() {
        // The success path through the arm, and the field the schema now
        // tells the model to add to each note's start.
        let ctx = moving_clip_ctx(32.0, 32.0).await;
        let r = execute(
            &ctx,
            "get_arrangement_notes",
            &json!({ "track": 0, "index": 0 }),
        )
        .await;
        assert_eq!(r.missing_reason, None);
        assert_eq!(r.value["count"], json!(1));
        assert_eq!(r.value["name"], json!("«Verse»"));
        assert_eq!(r.value["start_beats"], json!(32.0));
        assert_eq!(r.value["length_beats"], json!(8.0));
        assert_eq!(r.value["notes"][0]["start"], json!(0.0));
    }

    #[tokio::test]
    async fn get_device_params_refuses_a_negative_index() {
        // A negative path element is refused before it reaches the wire:
        // Python slices from the END on one, so it would resolve inside
        // Live to a real but different device rather than naming none.
        let ctx = disconnected_ctx(one_track_mirror());
        let result = execute(
            &ctx,
            "get_device_params",
            &json!({ "track": 0, "path": [-1] }),
        )
        .await;
        assert_eq!(result.missing_reason.as_deref(), Some("bad_arguments"));
    }

    #[test]
    fn the_schema_lists_exactly_the_tools_the_model_may_call() {
        let schema = tool_schema();
        let names: Vec<&str> = schema
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap())
            .collect();
        // The proxy's allow-list is pinned to the same file.
        let shared: serde_json::Value =
            serde_json::from_str(include_str!("../../../shared/tool-names.json")).unwrap();
        let shared: Vec<&str> = shared["tools"].as_array().unwrap().iter().map(|n| n.as_str().unwrap()).collect();
        assert_eq!(names, shared);
        // Every entry must be a well-formed OpenAI function tool, or a
        // provider rejects the whole request with a 400 that reads like a
        // model problem.
        for t in schema.as_array().unwrap() {
            assert_eq!(t["type"], "function");
            assert!(t["function"]["description"].is_string());
            assert_eq!(t["function"]["parameters"]["type"], "object");
        }
    }

    #[tokio::test]
    async fn a_mirror_read_reports_an_age_that_is_older_than_its_query_time() {
        let ctx = disconnected_ctx(one_track_mirror());
        let result = execute(&ctx, "get_track_detail", &serde_json::json!({ "track": 0 })).await;
        assert_eq!(result.missing_reason, None);
        assert!(result.fresh);
        assert_eq!(result.value["name"], "«Bass»");
        let fresh_as_of = result
            .fresh_as_of
            .expect("a mirror read must report an age");
        assert!(fresh_as_of <= result.queried_at);
    }

    #[tokio::test]
    async fn a_track_the_mirror_has_never_seen_reports_a_reason_and_no_value() {
        let ctx = disconnected_ctx(one_track_mirror());
        let result = execute(&ctx, "get_track_detail", &serde_json::json!({ "track": 9 })).await;
        assert_eq!(result.value, serde_json::Value::Null);
        assert_eq!(result.missing_reason.as_deref(), Some("not_in_mirror"));
        assert!(!result.fresh);
    }

    #[tokio::test]
    async fn a_live_query_before_the_socket_binds_says_so_rather_than_hanging() {
        let ctx = disconnected_ctx(Coalescer::new());
        let result = execute(
            &ctx,
            "get_clip_notes",
            &serde_json::json!({ "track": 0, "clip": 0 }),
        )
        .await;
        assert_eq!(result.missing_reason.as_deref(), Some("not_connected"));
    }

    #[tokio::test]
    async fn an_unknown_tool_is_reported_not_silently_empty() {
        let ctx = disconnected_ctx(Coalescer::new());
        let result = execute(&ctx, "delete_everything", &serde_json::json!({})).await;
        assert_eq!(result.missing_reason.as_deref(), Some("unknown_tool"));
        assert_eq!(result.value, serde_json::Value::Null);
    }

    #[test]
    fn int_arg_accepts_an_integral_float_but_rejects_a_fractional_one() {
        // Real providers commonly emit floats for integer fields.
        assert_eq!(
            int_arg(&serde_json::json!({ "track": 1.0 }), "track"),
            Some(1)
        );
        assert_eq!(
            int_arg(&serde_json::json!({ "track": -2.0 }), "track"),
            Some(-2)
        );
        assert_eq!(int_arg(&serde_json::json!({ "track": 1.5 }), "track"), None);
        assert_eq!(
            int_arg(&serde_json::json!({ "track": 3 }), "track"),
            Some(3)
        );
    }

    #[test]
    fn track_identity_reads_the_mirrored_name() {
        let coalescer = Mutex::new(one_track_mirror());
        assert_eq!(
            track_identity(&coalescer, 0),
            Some(serde_json::json!("Bass"))
        );
        assert_eq!(track_identity(&coalescer, 4), None);
    }

    #[test]
    fn topology_moved_reports_a_rename_a_reorder_and_a_delete() {
        let bass = Some(serde_json::json!("Bass"));
        let kick = Some(serde_json::json!("Kick"));
        // A reorder shows up here exactly as a rename does: a different name
        // now sits at the index the query was keyed on. That is the case a
        // generation counter driven by num_tracks would miss entirely.
        assert!(topology_moved(&bass, &kick));
        // The track fell out of the mirror: deleted.
        assert!(topology_moved(&bass, &None));
        assert!(!topology_moved(&bass, &bass));
    }

    #[test]
    fn topology_moved_abstains_when_the_mirror_never_held_the_track() {
        // No baseline means no comparison. Reporting a change here would
        // invent a warning, which is the same class of error as inventing a
        // value.
        assert!(!topology_moved(&None, &Some(serde_json::json!("Bass"))));
        assert!(!topology_moved(&None, &None));
    }

    #[test]
    fn track_count_reads_the_mirrored_count_with_no_key_args() {
        // num_tracks is KeyArity::None, so the mirror holds it with no key
        // args and the count is args[0]. If this ever drifts, every reader
        // of track_count silently degrades to not_in_mirror.
        let coalescer = Mutex::new(mirror_with_tracks(8));
        assert_eq!(track_count(&coalescer), Some(8));
        assert_eq!(track_count(&Mutex::new(Coalescer::new())), None);
    }

    #[test]
    fn chains_moved_catches_a_same_count_reorder_a_count_check_alone_would_miss() {
        // This is the bug the count-only guard had: an add or delete changes
        // num_tracks, but a reorder does not. Two tracks swapping places
        // leaves the count identical while every downstream index now names
        // a different track's devices.
        let bass = Some(serde_json::json!("Bass"));
        let kick = Some(serde_json::json!("Kick"));
        let before = vec![bass.clone(), kick.clone()];
        let reordered = vec![kick, bass];
        assert!(chains_moved(2, Some(2), &before, &reordered));
    }

    #[test]
    fn chains_moved_reports_an_added_or_deleted_track() {
        let bass = Some(serde_json::json!("Bass"));
        let before = vec![bass.clone()];
        assert!(chains_moved(1, Some(2), &before, &[bass.clone(), None]));
        assert!(chains_moved(1, Some(0), &before, &[]));
    }

    #[test]
    fn chains_moved_abstains_on_a_stable_set() {
        let bass = Some(serde_json::json!("Bass"));
        let kick = Some(serde_json::json!("Kick"));
        let names = vec![bass, kick];
        assert!(!chains_moved(2, Some(2), &names, &names));
    }

    #[test]
    fn rack_payload_omits_what_was_never_observed_rather_than_nulling_it() {
        // A window-0 decode failure observes NOTHING about the device's
        // structure. An explicit `"is_rack": null` still invites the model to
        // read something into the field, and the tool description tells it
        // this field distinguishes "not a Rack" from "an empty Rack" -- so the
        // key has to be absent, not present-and-empty.
        let unobserved = rack_contents::RackContents {
            next_offset: None,
            chains: vec![],
            total_chains: None,
            is_rack: None,
            truncated: false,
            missing_reason: Some("malformed_reply".to_string()),
        };
        let payload = rack_payload(&unobserved);
        assert!(
            payload.get("is_rack").is_none(),
            "is_rack must be absent, not null"
        );
        assert!(payload.get("total_chains").is_none());
        assert_eq!(payload["chains"], json!([]));
    }

    #[test]
    fn rack_payload_carries_an_empty_rack_as_a_real_observation() {
        // The mirror image, and the reason the two must stay distinguishable:
        // "this Rack has nothing loaded in it" is a real thing to know about a
        // set, and it is reported with the fields present.
        let empty_rack = rack_contents::RackContents {
            next_offset: None,
            chains: vec![],
            total_chains: Some(0),
            is_rack: Some(true),
            truncated: false,
            missing_reason: None,
        };
        let payload = rack_payload(&empty_rack);
        assert_eq!(payload["is_rack"], json!(true));
        assert_eq!(payload["total_chains"], json!(0));
    }

    #[test]
    fn chain_map_reasons_is_none_on_a_clean_read() {
        assert_eq!(chain_map_reasons(4, 4, &[], &[]), None);
    }

    #[test]
    fn chain_map_reasons_names_a_truncated_fan_out_alone() {
        let reason = chain_map_reasons(600, 512, &[], &[]).unwrap();
        assert_eq!(reason, "truncated_to_first_512_tracks: the set has 600");
    }

    #[test]
    fn chain_map_reasons_names_tracks_that_did_not_answer_at_all_alone() {
        let reason = chain_map_reasons(4, 4, &[1, 3], &[]).unwrap();
        assert_eq!(reason, "no_reply_for_tracks: 1, 3");
    }

    #[test]
    fn chain_map_reasons_names_tracks_missing_only_their_rack_marks_alone() {
        // The devices ARE listed for these tracks; only which of them are
        // Racks is unknown. A reader who took this as "these tracks failed"
        // would discard a chain map that is present and correct.
        let reason = chain_map_reasons(4, 4, &[], &[2]).unwrap();
        assert_eq!(
            reason,
            "rack_marks_unavailable_for_tracks: 2 (their devices are listed, but which are Racks is unknown)"
        );
    }

    #[test]
    fn chain_map_reasons_joins_all_three_when_all_three_hold() {
        // All three can hold at once, and none may overwrite another.
        let reason = chain_map_reasons(600, 512, &[1], &[2]).unwrap();
        assert_eq!(
            reason,
            "truncated_to_first_512_tracks: the set has 600; \
no_reply_for_tracks: 1; \
rack_marks_unavailable_for_tracks: 2 (their devices are listed, but which are Racks is unknown)"
        );
    }

    #[tokio::test]
    async fn a_missing_or_wrongly_typed_argument_is_reported_not_defaulted() {
        // Defaulting a missing track index to 0 would answer a question the
        // model did not ask, about a track it did not name.
        let ctx = disconnected_ctx(one_track_mirror());
        for args in [
            serde_json::json!({}),
            serde_json::json!({ "track": "bass" }),
        ] {
            let result = execute(&ctx, "get_track_detail", &args).await;
            assert_eq!(result.missing_reason.as_deref(), Some("bad_arguments"));
        }
    }

    #[test]
    fn the_schema_offers_get_clips_with_no_arguments() {
        // A whole-set read, like get_device_chains: an argument would invite
        // the model to guess a track index it has no reason to know.
        let tool = tool_schema()
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["function"]["name"] == "get_clips")
            .cloned()
            .expect("get_clips is in the schema");
        assert_eq!(
            tool["function"]["parameters"]["required"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
    }

    #[test]
    fn the_clip_tools_point_at_each_other() {
        // Same contract as get_device_chains <-> get_rack_contents: the
        // description is where the model learns the call order.
        assert!(description_of("get_clips").contains("get_clip_notes"));
        assert!(description_of("get_clip_notes").contains("get_clips"));
    }

    #[test]
    fn clip_map_reasons_names_every_partial_read_at_once() {
        // All three can hold together, and none may overwrite another.
        let reason = clip_map_reasons(600, 512, &[3], &[7]).unwrap();
        assert_eq!(
            reason,
            "truncated_to_first_512_tracks: the set has 600; \
no_reply_for_tracks: 3; \
midi_flag_unavailable_for_tracks: 7 (their clips are listed, but whether the track is MIDI is unknown)"
        );
    }

    #[test]
    fn a_clean_clip_read_has_no_reason_at_all() {
        assert_eq!(clip_map_reasons(4, 4, &[], &[]), None);
    }

    #[tokio::test]
    async fn get_clips_without_a_track_count_says_so() {
        // Querying 0..0 would return an empty map, which reads as "the set
        // has no clips" -- an invented answer, not a missing one.
        let ctx = disconnected_ctx(one_track_mirror());
        let r = execute(&ctx, "get_clips", &json!({})).await;
        assert_eq!(r.missing_reason.as_deref(), Some("not_in_mirror"));
    }

    #[tokio::test]
    async fn get_sample_refuses_a_profile_that_is_not_a_boolean() {
        let ctx = disconnected_ctx(one_track_mirror());
        let r = execute(&ctx, "get_sample", &json!({ "track": 0, "index": 0, "profile": "yes" })).await;
        assert_eq!(r.missing_reason.as_deref(), Some("bad_arguments"));
    }

    #[test]
    fn the_sample_schema_offers_a_profile_and_says_what_the_analysis_is() {
        let schema = tool_schema();
        let f = &schema.as_array().unwrap().iter().find(|t| t["function"]["name"] == "get_sample").unwrap()["function"];
        assert_eq!(f["parameters"]["properties"]["profile"]["type"], json!(["boolean", "null"]));
        let d = f["description"].as_str().unwrap();
        assert!(d.contains("before clip gain, warping, devices and the fader"), "{d}");
        assert!(d.len() < 8000);
    }

    /// get_sample's reply for a 3 s mono file at 44.1 kHz, as the connector
    /// sends it: a Simpler (kind 2) or a warped arrangement clip (kind 1).
    fn sample_reply(args: &[rosc::OscType], file: &str) -> Vec<rosc::OscType> {
        use rosc::OscType::{Bool, Float, Int, Nil, String as S};
        let kind = if let Some(Int(k)) = args.get(1) { *k } else { 0 };
        let mut r = args[..3].to_vec();
        r.extend([S("ok".into()), S(file.into()), Float(44100.0), Int(132_300), Bool(kind == 1), Int(4), S("0.00 dB".into()), Float(0.0), Float(0.0), Int(1)]);
        if kind == 2 {
            r.extend([Int(0), Int(132_300), Int(0), Int(132_300), Int(0), Int(0), Nil, Nil]);
        } else {
            r.extend([Float(0.0), Float(6.0), Int(0), Int(132_300)]);
            r.extend([Bool(false), Bool(false), Float(0.0), Float(0.0), Float(6.0), Float(0.0), Float(6.0), Float(120.0)]);
        }
        r
    }

    fn three_seconds() -> String {
        let x = crate::analysis::signals::sine(44_100, 220.0, 3.0, 0.5);
        crate::analysis::signals::wav(44_100, 1, &x).to_string_lossy().into_owned()
    }

    #[tokio::test]
    async fn a_simpler_profile_is_cut_in_half_seconds() {
        let file = three_seconds();
        let ctx = scripted_ctx(one_track_mirror(), Arc::new(move |addr, args| (addr == "/live/mixingpal/get/sample").then(|| sample_reply(args, &file)))).await;
        let r = execute(&ctx, "get_sample", &json!({ "track": 0, "path": [0], "profile": true })).await;
        let profile = &r.value["analysis"]["profile"];
        assert_eq!(profile["at_s"], json!([0.0, 0.5, 1.0, 1.5, 2.0, 2.5]), "{}", r.value);
        assert!(profile.get("beat").is_none());
    }

    /// Live's frames reply: the file's length, and `per_beat` frames for
    /// each beat asked. `sample_reply`'s clip is 6 beats over 132,300 frames.
    fn frames_reply(args: &[rosc::OscType], length: i32, per_beat: f64) -> Option<Vec<rosc::OscType>> {
        let rosc::OscType::String(beats) = &args[3] else { return None };
        let beats: Vec<f64> = beats.split(',').map(|b| b.parse().unwrap()).collect();
        let mut r = args[..4].to_vec();
        r.extend([rosc::OscType::String("ok".into()), rosc::OscType::Int(length), rosc::OscType::Int(beats.len() as i32)]);
        r.extend(beats.iter().map(|b| rosc::OscType::Int((b * per_beat).round() as i32)));
        Some(r)
    }

    /// An arrangement clip, warped, whose frames reply comes from `frames`.
    async fn warped_clip(frames: fn(&[rosc::OscType]) -> Option<Vec<rosc::OscType>>) -> serde_json::Value {
        let file = three_seconds();
        let ctx = scripted_ctx(one_track_mirror(), Arc::new(move |addr, args| match addr {
            "/live/mixingpal/get/sample" => Some(sample_reply(args, &file)),
            "/live/mixingpal/get/sample/frames" => frames(args),
            _ => None,
        }))
        .await;
        execute(&ctx, "get_sample", &json!({ "track": 0, "index": 0, "profile": true })).await.value
    }

    #[tokio::test]
    async fn a_warped_clip_profile_is_cut_on_its_beats() {
        let r = warped_clip(|args| frames_reply(args, 132_300, 22_050.0)).await;
        let profile = &r["analysis"]["profile"];
        assert_eq!(profile["beat"], json!([0.0, 1.0, 2.0, 3.0, 4.0, 5.0]), "{r}");
        assert_eq!(profile["at_s"], json!([0.0, 0.5, 1.0, 1.5, 2.0, 2.5]));
        // A steady sine: every beat at the same level and brightness.
        for column in ["rms_dbfs", "centroid_hz"] {
            let values = profile[column].as_array().unwrap();
            assert_eq!(values.len(), 6, "{column}: {r}");
            assert!(values.iter().all(|v| v.as_f64().is_some_and(|x| (x - values[0].as_f64().unwrap()).abs() < 1.0)), "{column}: {r}");
        }
    }

    #[tokio::test]
    async fn a_lost_frames_reply_costs_only_the_profile() {
        let r = warped_clip(|_| None).await;
        assert_eq!(r["analysis"]["null_because"]["profile"], "profile_unavailable", "{r}");
        assert_eq!(r["analysis"]["pitch"]["note"], "A2");
    }

    #[tokio::test]
    async fn a_clip_replaced_between_the_replies_gets_no_profile_but_its_analysis() {
        let r = warped_clip(|args| frames_reply(args, 999, 22_050.0)).await;
        assert_eq!(r["analysis"]["null_because"]["profile"], "clip_changed", "{r}");
        assert_eq!(r["analysis"]["pitch"]["note"], "A2");
    }

    #[tokio::test]
    async fn a_warp_marker_moved_between_the_replies_gets_no_profile() {
        // The same file, but its 6 beats now span two thirds of it.
        let r = warped_clip(|args| frames_reply(args, 132_300, 14_700.0)).await;
        assert_eq!(r["analysis"]["null_because"]["profile"], "clip_changed", "{r}");
    }

    fn drum_rack_mirror() -> Coalescer {
        let mut c = Coalescer::new();
        c.observe_delta(Delta {
            addr: "/live/song/get/num_tracks".to_string(),
            args: vec![json!(1)],
        });
        c.observe_delta(Delta {
            addr: "/live/track/get/name".to_string(),
            args: vec![json!(0), json!("Drum kit")],
        });
        c.observe_delta(Delta {
            addr: "/live/song/get/signature_numerator".to_string(),
            args: vec![json!(4)],
        });
        c.observe_delta(Delta {
            addr: "/live/song/get/signature_denominator".to_string(),
            args: vec![json!(4)],
        });
        c
    }

    fn fake_drum_rack_script(detail_clip: Vec<rosc::OscType>, nested: bool) -> Script {
        let digest = "a".repeat(64);
        Arc::new(move |addr, args| match addr {
            "/live/mixingpal/get/detail_clip" => Some(detail_clip.clone()),
            "/live/mixingpal/get/arrangement/identity" => Some(vec![
                args[0].clone(),
                args[1].clone(),
                rosc::OscType::String("Hard Groove".into()),
                rosc::OscType::Float(0.0),
                rosc::OscType::Float(4.0),
                rosc::OscType::Bool(false),
                rosc::OscType::Bool(true),
                rosc::OscType::Bool(true),
                rosc::OscType::Float(0.0),
                rosc::OscType::Float(4.0),
            ]),
            "/live/arrangement_clip/get/length" | "/live/clip/get/length" => Some(vec![
                args[0].clone(),
                args[1].clone(),
                rosc::OscType::Float(4.0),
            ]),
            "/live/arrangement_clip/get/num_notes" | "/live/clip/get/num_notes" => Some(vec![
                args[0].clone(),
                args[1].clone(),
                rosc::OscType::Int(4),
                rosc::OscType::String(digest.clone()),
                rosc::OscType::Float(4.0),
                rosc::OscType::Bool(true),
                rosc::OscType::Float(0.0),
                rosc::OscType::Float(4.0),
                rosc::OscType::Float(0.0),
                rosc::OscType::Float(4.0),
            ]),
            "/live/arrangement_clip/get/notes_window" | "/live/clip/get/notes_window" => Some(vec![
                args[0].clone(),
                args[1].clone(),
                args[2].clone(),
                rosc::OscType::Int(36), rosc::OscType::Float(0.0), rosc::OscType::Float(0.25), rosc::OscType::Float(100.0), rosc::OscType::Bool(false), rosc::OscType::Float(1.0),
                rosc::OscType::Int(36), rosc::OscType::Float(2.0), rosc::OscType::Float(0.25), rosc::OscType::Float(100.0), rosc::OscType::Bool(false), rosc::OscType::Float(1.0),
                rosc::OscType::Int(38), rosc::OscType::Float(1.0), rosc::OscType::Float(0.25), rosc::OscType::Float(95.0), rosc::OscType::Bool(false), rosc::OscType::Float(1.0),
                rosc::OscType::Int(42), rosc::OscType::Float(0.5), rosc::OscType::Float(0.25), rosc::OscType::Float(100.0), rosc::OscType::Bool(false), rosc::OscType::Float(1.0),
            ]),
            "/live/mixingpal/get/device_chain/fingerprint" => Some(vec![
                args[0].clone(),
                rosc::OscType::Int(1),
                rosc::OscType::String(digest.clone()),
            ]),
            "/live/mixingpal/get/device_chain" => Some(vec![
                args[0].clone(),
                args[1].clone(),
                rosc::OscType::Int(1),
                rosc::OscType::String(if nested { "Kit Wrapper" } else { "Drum kit" }.into()),
                rosc::OscType::Bool(true),
                rosc::OscType::Bool(true),
                rosc::OscType::Int(device_chains::INSTRUMENT),
                rosc::OscType::String(if nested { "Instrument Rack" } else { "Drum Rack" }.into()),
            ]),
            "/live/mixingpal/get/rack/fingerprint" => {
                let path = match args.get(1) {
                    Some(rosc::OscType::String(p)) => p.as_str(),
                    _ => return None,
                };
                let count = if nested && path == "0" { 1 } else { 5 };
                Some(vec![
                    args[0].clone(),
                    args[1].clone(),
                    rosc::OscType::Int(count),
                    rosc::OscType::String(digest.clone()),
                ])
            }
            "/live/mixingpal/get/rack/chains_range" => {
                let path = match args.get(1) {
                    Some(rosc::OscType::String(p)) => p.as_str(),
                    _ => return None,
                };
                if nested && path == "0" {
                    return Some(vec![
                        args[0].clone(), args[1].clone(), args[2].clone(), args[3].clone(),
                        rosc::OscType::Int(1), rosc::OscType::Int(1),
                        rosc::OscType::String("Main Kit".into()),
                        rosc::OscType::Int(-1), rosc::OscType::Int(0), rosc::OscType::Int(0),
                        rosc::OscType::Nil, rosc::OscType::Int(1), rosc::OscType::Int(1),
                        rosc::OscType::String("Drum Rack".into()),
                        rosc::OscType::Bool(true), rosc::OscType::Bool(true),
                        rosc::OscType::Int(device_chains::INSTRUMENT),
                        rosc::OscType::String("Drum Rack".into()),
                    ]);
                }
                let pad_record = |name: &str, note: i32, sample: Option<&str>| -> Vec<rosc::OscType> {
                    vec![
                        rosc::OscType::String(name.into()),
                        rosc::OscType::Int(note),
                        rosc::OscType::Int(0),
                        rosc::OscType::Int(0),
                        sample.map_or(rosc::OscType::Nil, |s| rosc::OscType::String(s.into())),
                        rosc::OscType::Int(1),
                        rosc::OscType::Int(1),
                        rosc::OscType::String("Simpler".into()),
                        rosc::OscType::Bool(false),
                        rosc::OscType::Bool(true),
                        rosc::OscType::Int(device_chains::INSTRUMENT),
                        rosc::OscType::String("Simpler".into()),
                    ]
                };
                let mut reply = vec![
                    args[0].clone(), args[1].clone(), args[2].clone(), args[3].clone(),
                    rosc::OscType::Int(5), rosc::OscType::Int(1),
                ];
                reply.extend(pad_record("Kick Creh", 36, Some("Kick Creh.wav")));
                reply.extend(pad_record("Snare Celebrate", 38, None));
                reply.extend(pad_record("Snare Snapalappa", 39, None));
                reply.extend(pad_record("Hihat Closed H4", 42, None));
                reply.extend(pad_record("Hihat Open H14", 46, None));
                Some(reply)
            }
            _ => None,
        })
    }

    #[tokio::test]
    async fn get_selected_clip_reads_open_arrangement_drum_clip_with_pad_names_in_one_call() {
        let ctx = scripted_ctx(
            drum_rack_mirror(),
            fake_drum_rack_script(
                vec![
                    rosc::OscType::String("arrangement".into()),
                    rosc::OscType::Int(0),
                    rosc::OscType::Int(0),
                    rosc::OscType::Int(1),
                    rosc::OscType::String("Hard Groove".into()),
                ],
                false,
            ),
        )
        .await;
        let res = execute(&ctx, "get_selected_clip", &json!({})).await;
        assert_eq!(res.missing_reason, None, "{res:?}");
        assert_eq!(res.value["selected_clip"]["kind"], "arrangement");
        assert_eq!(res.value["selected_clip"]["track_name"], "«Drum kit»");
        assert_eq!(res.value["selected_clip"]["index"], 0);
        let notes = res.value["notes"].as_array().unwrap();
        assert_eq!(notes.len(), 4);
        assert_eq!(notes[0]["pad"], "«Kick Creh»");
        assert_eq!(notes[0]["sample"], "«Kick Creh.wav»");
        assert_eq!(notes[1]["pad"], "«Hihat Closed H4»");
        assert_eq!(notes[2]["pad"], "«Snare Celebrate»");
        let pattern = res.value["drum_pattern"].as_array().unwrap();
        assert_eq!(pattern.len(), 3);
        assert_eq!(pattern[0]["pad"], "«Kick Creh»");
        assert_eq!(pattern[0]["hits"], json!(["1.1.1 (v100)", "1.3.1 (v100)"]));
        assert_eq!(pattern[0]["velocities"], json!({ "min": 100, "max": 100 }));
        assert_eq!(
            res.value["unused_pads"],
            json!(["«Snare Snapalappa» (D#1)", "«Hihat Open H14» (A#1)"])
        );
    }

    #[tokio::test]
    async fn get_selected_clip_reads_open_session_clip_and_handles_no_clip_open() {
        let session_ctx = scripted_ctx(
            drum_rack_mirror(),
            fake_drum_rack_script(
                vec![
                    rosc::OscType::String("session".into()),
                    rosc::OscType::Int(0),
                    rosc::OscType::Int(2),
                    rosc::OscType::Int(1),
                    rosc::OscType::String("Loop A".into()),
                ],
                false,
            ),
        )
        .await;
        let res = execute(&session_ctx, "get_selected_clip", &json!({})).await;
        assert_eq!(res.missing_reason, None, "{res:?}");
        assert_eq!(res.value["selected_clip"]["kind"], "session");
        assert_eq!(res.value["selected_clip"]["slot"], 2);
        assert_eq!(res.value["drum_pattern"][0]["pad"], "«Kick Creh»");

        let empty_ctx = scripted_ctx(
            drum_rack_mirror(),
            fake_drum_rack_script(
                vec![
                    rosc::OscType::String("none".into()),
                    rosc::OscType::Int(-1),
                    rosc::OscType::Int(-1),
                    rosc::OscType::Int(0),
                    rosc::OscType::String("".into()),
                ],
                false,
            ),
        )
        .await;
        let none_res = execute(&empty_ctx, "get_selected_clip", &json!({})).await;
        assert!(
            none_res.missing_reason.as_deref().is_some_and(|r| r.starts_with("no_clip_open")),
            "{none_res:?}"
        );
    }

    #[tokio::test]
    async fn arrangement_notes_attach_pad_names_from_drum_rack_nested_in_instrument_rack() {
        let ctx = scripted_ctx(
            drum_rack_mirror(),
            fake_drum_rack_script(
                vec![rosc::OscType::String("none".into()), rosc::OscType::Int(-1), rosc::OscType::Int(-1), rosc::OscType::Int(0), rosc::OscType::String("".into())],
                true,
            ),
        )
        .await;
        let res = execute(&ctx, "get_arrangement_notes", &json!({ "track": 0, "index": 0 })).await;
        assert_eq!(res.missing_reason, None, "{res:?}");
        assert_eq!(res.value["notes"][0]["pad"], "«Kick Creh»");
        assert_eq!(res.value["drum_pattern"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn channel_arg_maps_track_return_and_master_to_wire_indices() {
        assert_eq!(channel_arg(&json!({ "track": 2 })).map(Channel::wire_index), Some(2));
        assert_eq!(
            channel_arg(&json!({ "channel": "return", "track": 0 })).map(Channel::wire_index),
            Some(-2)
        );
        assert_eq!(
            channel_arg(&json!({ "channel": "return", "track": 1 })).map(Channel::wire_index),
            Some(-3)
        );
        assert_eq!(
            channel_arg(&json!({ "channel": "master", "track": 0 })).map(Channel::wire_index),
            Some(-1)
        );
        assert_eq!(
            channel_arg(&json!({ "channel": "master" })).map(Channel::wire_index),
            Some(-1)
        );
        assert!(channel_arg(&json!({ "channel": "master", "track": 1 })).is_none());
        assert!(channel_arg(&json!({ "channel": "bogus", "track": 0 })).is_none());
    }

    #[test]
    fn drum_pattern_skips_zero_probability_and_unsounding_source_notes() {
        let mut pads = std::collections::BTreeMap::new();
        pads.insert(
            36,
            DrumPad {
                name: "«Kick»".into(),
                sample_name: None,
                muted: false,
                soloed: false,
            },
        );
        let mut payload = json!({
            "view": "source",
            "notes": [
                { "pitch": 36, "note": "C1", "timeline_position": "1.1.1", "velocity": 100.0, "mute": false },
                { "pitch": 36, "note": "C1", "timeline_position": "1.2.1", "velocity": 80.0, "mute": false, "probability": 0.0 },
                { "pitch": 36, "note": "C1", "clip_position": "2.1.1", "velocity": 90.0, "mute": false }
            ]
        });
        add_drum_pad_context(&mut payload, &pads);
        let pattern = payload["drum_pattern"].as_array().unwrap();
        assert_eq!(pattern.len(), 1);
        assert_eq!(pattern[0]["hits"], json!(["1.1.1 (v100)"]));
    }

    #[tokio::test]
    async fn get_selected_device_reads_nested_and_master_devices() {
        let ctx = scripted_ctx(
            drum_rack_mirror(),
            Arc::new(|addr: &str, args: &[rosc::OscType]| match addr {
                "/live/mixingpal/get/detail_device" => Some(vec![
                    rosc::OscType::String("master".into()),
                    rosc::OscType::Int(0),
                    rosc::OscType::String("0".into()),
                    rosc::OscType::String("Limiter".into()),
                    rosc::OscType::String("Limiter".into()),
                    rosc::OscType::Int(0),
                    rosc::OscType::Int(1),
                ]),
                "/live/mixingpal/get/device/identity" if args.first() == Some(&rosc::OscType::Int(-1)) => Some(vec![
                    rosc::OscType::Int(-1),
                    rosc::OscType::String("0".into()),
                    rosc::OscType::String("Limiter".into()),
                    rosc::OscType::Int(2),
                    rosc::OscType::String("Limiter".into()),
                    rosc::OscType::Bool(true),
                    rosc::OscType::String("".into()),
                ]),
                "/live/device/get/parameters/name_range" => Some(vec![
                    args[0].clone(),
                    args[1].clone(),
                    args[2].clone(),
                    rosc::OscType::String("Device On".into()),
                    rosc::OscType::String("Ceiling".into()),
                ]),
                "/live/device/get/parameters/value_string_range" => Some(vec![
                    args[0].clone(),
                    args[1].clone(),
                    args[2].clone(),
                    rosc::OscType::String("On".into()),
                    rosc::OscType::String("-0.30 dB".into()),
                ]),
                "/live/device/get/parameters/automation_state_range" => Some(vec![
                    args[0].clone(),
                    args[1].clone(),
                    args[2].clone(),
                    rosc::OscType::Int(0),
                    rosc::OscType::Int(0),
                ]),
                _ => None,
            }),
        )
        .await;
        let res = execute(&ctx, "get_selected_device", &json!({})).await;
        assert_eq!(res.missing_reason, None, "{res:?}");
        assert_eq!(res.value["selected_device"]["channel"], "master");
        assert_eq!(res.value["selected_device"]["name"], "«Limiter»");
        assert_eq!(res.value["class_name"], "«Limiter»");
        assert_eq!(res.value["is_active"], true);
        assert_eq!(res.value["params"][1]["name"], "«Ceiling»");
        assert_eq!(res.value["params"][1]["value"], "«-0.30 dB»");
    }

    #[tokio::test]
    async fn get_track_overview_bundles_mixer_devices_arrangement_and_clips() {
        let digest = "a".repeat(64);
        let ctx = scripted_ctx(
            drum_rack_mirror(),
            Arc::new(move |addr: &str, args: &[rosc::OscType]| match addr {
                "/live/return/get/num_returns" => Some(vec![rosc::OscType::Int(0)]),
                "/live/mixingpal/get/master_mixer" => Some(vec![
                    rosc::OscType::String("Main".into()),
                    rosc::OscType::String("0.0 dB".into()),
                    rosc::OscType::Int(0),
                    rosc::OscType::String("C".into()),
                    rosc::OscType::Int(0),
                    rosc::OscType::Int(0),
                ]),
                "/live/mixingpal/get/track_mixer" => Some(vec![
                    args[0].clone(),
                    rosc::OscType::String("-3.0 dB".into()),
                    rosc::OscType::Int(0),
                    rosc::OscType::String("C".into()),
                    rosc::OscType::Int(0),
                    rosc::OscType::String("Master".into()),
                    rosc::OscType::Int(-1),
                    rosc::OscType::Int(0),
                ]),
                "/live/mixingpal/get/device_chain/fingerprint" => Some(vec![
                    args[0].clone(),
                    rosc::OscType::Int(1),
                    rosc::OscType::String(digest.clone()),
                ]),
                "/live/mixingpal/get/device_chain" => Some(vec![
                    args[0].clone(),
                    args[1].clone(),
                    rosc::OscType::Int(1),
                    rosc::OscType::String("Drum Rack".into()),
                    rosc::OscType::Bool(true),
                    rosc::OscType::Bool(true),
                    rosc::OscType::Int(device_chains::INSTRUMENT),
                    rosc::OscType::String("Drum Rack".into()),
                ]),
                "/live/mixingpal/get/arrangement/fingerprint" => Some(vec![
                    args[0].clone(),
                    rosc::OscType::Int(1),
                    rosc::OscType::String(digest.clone()),
                ]),
                "/live/mixingpal/get/arrangement" => Some(vec![
                    args[0].clone(),
                    args[1].clone(),
                    rosc::OscType::Int(1),
                    rosc::OscType::String("Loop".into()),
                    rosc::OscType::Float(0.0),
                    rosc::OscType::Float(4.0),
                    rosc::OscType::Bool(false),
                    rosc::OscType::Bool(true),
                    rosc::OscType::Bool(true),
                    rosc::OscType::Float(0.0),
                    rosc::OscType::Float(4.0),
                ]),
                "/live/mixingpal/get/session/fingerprint" => Some(vec![
                    args[0].clone(),
                    rosc::OscType::Int(0),
                    rosc::OscType::String(digest.clone()),
                ]),
                "/live/mixingpal/get/session/clips" => Some(vec![
                    args[0].clone(),
                    args[1].clone(),
                    rosc::OscType::Int(0),
                ]),
                "/live/track/get/has_midi_input" => Some(vec![
                    args[0].clone(),
                    rosc::OscType::Bool(true),
                ]),
                _ => None,
            }),
        )
        .await;
        let res = execute(&ctx, "get_track_overview", &json!({ "track": 0 })).await;
        assert_eq!(res.missing_reason, None, "{res:?}");
        assert_eq!(res.value["name"], "«Drum kit»");
        assert_eq!(res.value["mixer"]["volume"], "-3.0 dB");
        assert_eq!(res.value["devices"]["devices"].as_array().unwrap().len(), 1);
        assert_eq!(res.value["arrangement"]["clips"].as_array().unwrap().len(), 1);
        assert_eq!(res.value["clips"]["midi"], true);
    }

    #[test]
    fn optional_enum_properties_accept_null_in_tool_schema() {
        let schema = tool_schema();
        for name in ["get_device_params", "get_rack_contents", "get_sample"] {
            let tool = schema
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["function"]["name"] == name)
                .unwrap();
            let channel = &tool["function"]["parameters"]["properties"]["channel"];
            assert_eq!(channel["type"], json!(["string", "null"]), "{name}");
            assert_eq!(
                channel["enum"],
                json!(["track", "return", "master", null]),
                "{name}"
            );
        }
    }

    #[test]
    fn drum_pattern_keeps_notes_when_source_view_is_unplaceable() {
        let mut pads = std::collections::BTreeMap::new();
        pads.insert(
            36,
            DrumPad {
                name: "«Kick»".into(),
                sample_name: None,
                muted: false,
                soloed: false,
            },
        );
        let mut payload = json!({
            "view": "source",
            "view_reason": "the time signature or the clip's start marker is unknown, so the notes cannot be placed in the song",
            "notes": [
                { "pitch": 36, "note": "C1", "start": 0.0, "velocity": 100.0, "mute": false }
            ]
        });
        add_drum_pad_context(&mut payload, &pads);
        let pattern = payload["drum_pattern"].as_array().unwrap();
        assert_eq!(pattern.len(), 1);
        assert_eq!(pattern[0]["hits"], json!(["0b (v100)"]));
    }

    #[tokio::test]
    async fn get_selected_device_detects_device_shift_and_preserves_rack_on_param_failure() {
        let shifted_ctx = scripted_ctx(
            drum_rack_mirror(),
            Arc::new(|addr: &str, args: &[rosc::OscType]| match addr {
                "/live/mixingpal/get/detail_device" => Some(vec![
                    rosc::OscType::String("track".into()),
                    rosc::OscType::Int(0),
                    rosc::OscType::String("1".into()),
                    rosc::OscType::String("Compressor".into()),
                    rosc::OscType::String("Compressor".into()),
                    rosc::OscType::Int(0),
                    rosc::OscType::Int(1),
                ]),
                "/live/mixingpal/get/device/identity" => Some(vec![
                    args[0].clone(),
                    args[1].clone(),
                    rosc::OscType::String("Reverb".into()),
                    rosc::OscType::Int(0),
                    rosc::OscType::String("Reverb".into()),
                    rosc::OscType::Bool(true),
                    rosc::OscType::String("".into()),
                ]),
                _ => None,
            }),
        )
        .await;
        let shifted = execute(&shifted_ctx, "get_selected_device", &json!({})).await;
        assert_eq!(shifted.missing_reason.as_deref(), Some("topology_changed"));

        let digest = "a".repeat(64);
        let rack_only_ctx = scripted_ctx(
            drum_rack_mirror(),
            Arc::new(move |addr: &str, args: &[rosc::OscType]| match addr {
                "/live/mixingpal/get/detail_device" => Some(vec![
                    rosc::OscType::String("track".into()),
                    rosc::OscType::Int(0),
                    rosc::OscType::String("0".into()),
                    rosc::OscType::String("Drum kit".into()),
                    rosc::OscType::String("Drum Rack".into()),
                    rosc::OscType::Int(1),
                    rosc::OscType::Int(1),
                ]),
                "/live/mixingpal/get/rack/fingerprint" => Some(vec![
                    args[0].clone(),
                    args[1].clone(),
                    rosc::OscType::Int(0),
                    rosc::OscType::String(digest.clone()),
                ]),
                "/live/mixingpal/get/rack/chains_range" => Some(vec![
                    args[0].clone(),
                    args[1].clone(),
                    args[2].clone(),
                    args[3].clone(),
                    rosc::OscType::Int(0),
                    rosc::OscType::Int(1),
                ]),
                _ => None,
            }),
        )
        .await;
        let partial = execute(&rack_only_ctx, "get_selected_device", &json!({})).await;
        assert!(partial.missing_reason.is_some());
        assert_eq!(partial.value["selected_device"]["name"], "«Drum kit»");
        assert!(partial.value.get("rack").is_some());
    }
}

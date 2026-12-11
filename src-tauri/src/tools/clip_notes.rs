use crate::osc::budget::{max_notes_per_window, note_windows};
use crate::osc::query::{LiveQuery, QueryError};
use rosc::OscType;
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;

/// Deliberately equal to `lib.rs`'s `UNKEYED_REQUEST_TIMEOUT`. The poll loop
/// calls `RequestTable::expire` with that window every tick, and expiry drops
/// the waiter, so a longer timeout here could never actually be reached --
/// it would only make this constant a lie about how long the app waits.
pub const QUERY_TIMEOUT: Duration = Duration::from_secs(2);

/// A window whose reply never arrives is split in half and retried, because
/// the two reasons a reply goes missing are indistinguishable on the wire and
/// only one of them gets better with a smaller window: past `MAX_DATAGRAM`,
/// Live's `sendto` raises and the client receives nothing at all.
///
/// Limits initial windows from the untrusted note count.
/// Preserves retries for windows that need subdivision.
pub const MAX_WINDOWS: usize = 16;

/// Limits all note-window requests, including oversized-reply retries.
/// Lets dense clips finish while bounding unresponsive Live.
pub const MAX_WINDOW_REQUESTS: usize = 32;
const MIN_WINDOW_BEATS: f32 = 0.25;

/// `get_notes_extended(from_pitch, pitch_span, ..)` covers
/// `[from_pitch, from_pitch + pitch_span)`, so the span is 128 -- upstream's
/// default of 127 silently omits pitch 127.
const PITCH_START: i32 = 0;
const PITCH_SPAN: i32 = 128;

/// Stamped on every window request and echoed back by
/// `mixingpal/clip_notes.py`'s `notes_window`, so no two window requests
/// ever share a `PendingKey`.
///
/// Process-wide rather than per-call, because per-call ordinals would
/// collide between two reads of the SAME clip running at once: both would
/// start at 0, and if one has halved a window and the other has not, the
/// two requests under one key cover different ranges. One relaxed
/// fetch_add rules that out for the life of the process.
///
/// It costs the request table's ability to JOIN two identical window
/// requests into one datagram. That dedup is worth little here -- two
/// concurrent reads of one clip are rare -- and correctness is worth more.
fn next_window_id() -> u32 {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// The note count gets this fraction of the caller's timeout, not all of it.
///
/// The count is a hint that sizes the first windows; its entire value is
/// avoiding ONE probe Live cannot answer, and such a probe costs exactly
/// one `timeout`. So spending a whole timeout to obtain the hint can never
/// pay, whatever the clip. A quarter leaves several Live ticks -- far more
/// than the one tick a script that knows the endpoint needs -- while
/// capping what a script that does NOT know it can cost.
///
/// This is the only thing standing between a stale install and a
/// regression: a version mismatch warns and keeps running (see
/// `Connection.tsx`'s `version_mismatch`), so an old script answering
/// nothing here is an ordinary state that must stay cheap.
const COUNT_HINT_TIMEOUT_DIVISOR: u32 = 4;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Note {
    pub pitch: i32,
    /// Ableton Live's displayed note name. MIDI octave labels vary between
    /// applications, so this is the name the producer sees in Live.
    pub note: String,
    pub start: f64,
    pub duration: f64,
    pub velocity: f64,
    pub mute: bool,
    /// The share of passes the note plays on, from 0 to 1. Left out at 1.
    #[serde(skip_serializing_if = "plays_every_time")]
    pub probability: f64,
}

/// Values per note on the wire: pitch, start, duration, velocity, mute,
/// probability. One constant, because the decoder and the window filter walk
/// the same stream.
const NOTE_FIELDS: usize = 6;

fn plays_every_time(probability: &f64) -> bool {
    *probability >= 1.0
}

/// The three addresses one note read uses.
///
/// Session and arrangement clips are different objects in Live and are
/// reached by different address families, but the reply shapes are identical
/// by construction (`mixingpal/clip_replies.py` builds both), so everything
/// below this line -- the decoder, the window halving, the retry budget --
/// is shared rather than copied. Copying it was the alternative, and this is
/// the most delicate code in the app.
#[derive(Debug, Clone, Copy)]
pub struct NoteAddresses {
    pub length: &'static str,
    pub num_notes: &'static str,
    pub notes_window: &'static str,
}

pub const SESSION_NOTES: NoteAddresses = NoteAddresses {
    length: "/live/clip/get/length",
    num_notes: "/live/clip/get/num_notes",
    notes_window: "/live/clip/get/notes_window",
};

pub const ARRANGEMENT_NOTES: NoteAddresses = NoteAddresses {
    length: "/live/arrangement_clip/get/length",
    num_notes: "/live/arrangement_clip/get/num_notes",
    notes_window: "/live/arrangement_clip/get/notes_window",
};

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ClipNotes {
    pub notes: Vec<Note>,
    pub length_beats: f64,
    /// Source beat at the placement/launch start; notes retain absolute clip beats.
    pub source_start_beats: Option<f64>,
    /// Absolute source bounds covered by this read (markers and enabled loop).
    pub note_range: Option<LoopRegion>,
    pub loop_region: Option<LoopRegion>,
    pub loop_state_known: bool,
    /// Assigned clip groove name and global groove amount (0..1), when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub groove: Option<(String, f64)>,
    /// True when the clip itself is muted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clip_muted: Option<bool>,
    /// Set when at least one window never answered even at the floor. The
    /// notes returned are then a real but partial read, and saying so is the
    /// whole point: the model must not present part of a clip as all of it.
    pub missing_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LoopRegion {
    pub start_beats: f64,
    pub end_beats: f64,
}

/// Turns the note count Live reported into an estimate worth windowing on.
///
/// Bounded, because the count arrives as an int on an unauthenticated
/// loopback UDP port and is otherwise used to size an allocation. A value
/// near `i32::MAX` would build roughly six million window boundaries and
/// as many queue entries -- tens of megabytes -- before `MAX_WINDOWS`
/// stopped the loop at sixteen requests. No window past that cap can ever
/// be sent, so none past it is worth building, and a clip genuinely larger
/// than the cap reads `too_large` either way.
///
/// A negative count is not a count. It falls back to 0, which is the
/// no-estimate path: one window over the whole clip, narrowed by
/// halve-and-retry.
fn usable_note_estimate(reported: i32) -> usize {
    if reported < 0 {
        return 0;
    }
    (reported as usize).min(MAX_WINDOWS * max_notes_per_window())
}

/// Splits one window into two that tile it exactly.
///
/// The consumer keeps a note when `start >= window_start && start <
/// window_start + span`, in f64 -- so the first half's computed end has to
/// be BIT-IDENTICAL to the second half's start, and the second half has to
/// end exactly where this window did. `(start, half)` plus `(start + half,
/// span - half)` does not: the f32 add in `start + half` rounds, and at a
/// count-sized start like 128/3 that is an overlap of 1.9e-6 in one window
/// (a note there comes back from both halves and is counted twice) and a
/// gap of the same order in the next (a note there is requested by neither
/// and disappears from a read that reports itself complete).
///
/// Both halves are therefore derived from ONE midpoint value and ONE end
/// value, with each span taken as a DIFFERENCE -- the same construction
/// `note_windows` uses for the initial tiling, and exact for the same
/// reason. `mid` need not be the true midpoint; it only has to be a single
/// f32 that both halves share. `end` recovers this window's own right
/// boundary exactly, because `span` was itself built as a difference of f32
/// boundaries, so the real sum `start + span` is an f32 and the add cannot
/// round. `mid - start` and `end - mid` are then exact by Sterbenz's
/// lemma: consecutive boundaries here are always within a factor of two.
///
/// Extracted from the retry loop so this property can be asserted directly
/// rather than inferred from the loop body.
fn halve(start: f32, span: f32) -> ((f32, f32), (f32, f32)) {
    let end = start + span;
    let mid = start + span / 2.0;
    ((start, mid - start), (mid, end - mid))
}

fn as_i32(v: &OscType) -> Option<i32> {
    match v {
        OscType::Int(i) => Some(*i),
        OscType::Float(f) => Some(*f as i32),
        _ => None,
    }
}

/// Widens through f32's shortest-decimal Display for the same reason
/// `deltas::to_json` does: a raw bit-cast keeps f32's rounding error, so
/// 0.5_f32 would arrive as 0.5 but 100.1_f32 as 100.09999847412109.
///
/// `pub(crate)` so `arrangement::decode_page` shares this exact round-trip
/// for `ArrangementClip.start`/`.length` instead of a second implementation
/// that could drift.
pub(crate) fn as_f64(v: &OscType) -> Option<f64> {
    match v {
        OscType::Float(f) => f.to_string().parse::<f64>().ok(),
        OscType::Double(d) => Some(*d),
        OscType::Int(i) => Some(*i as f64),
        _ => None,
    }
}

fn as_bool(v: &OscType) -> Option<bool> {
    match v {
        OscType::Bool(b) => Some(*b),
        OscType::Int(i) => Some(*i != 0),
        _ => None,
    }
}

/// Ableton labels middle C (MIDI 60) as C3, one octave below the scientific
/// pitch convention many MIDI libraries use.
pub(crate) fn ableton_note_name(pitch: i32) -> String {
    const PITCH_CLASSES: [&str; 12] = [
        "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
    ];
    format!(
        "{}{}",
        PITCH_CLASSES[pitch.rem_euclid(12) as usize],
        pitch.div_euclid(12) - 2
    )
}

/// Reply shape: `(track_index, clip_index, window, *note_attributes)` --
/// see `mixingpal/clip_notes.py`'s `notes_window`, which echoes the
/// client's own window ordinal after the two indices and flattens each
/// note to `pitch, start_time, duration, velocity, mute`.
///
/// The `expect_window` check is defence in depth, NOT the thing that
/// catches a mis-attributed reply. The address is `KeyArity::Args(3)`, so
/// `RequestTable::resolve` keys on `(track, clip, window)`: a reply echoing
/// a different window matches no pending entry and is dropped there. Kept
/// for the same reason `decode_strings` keeps its `expect_start` check --
/// one integer compare, and it would still refuse such a reply if it ever
/// reached this decoder by another route.
pub fn decode_notes(args: &[OscType], expect_window: u32) -> Option<Vec<Note>> {
    match args.get(2)? {
        OscType::Int(w) if *w >= 0 && *w as u32 == expect_window => {}
        _ => return None,
    }
    let body = args.get(3..)?;
    if body.len() % NOTE_FIELDS != 0 {
        return None;
    }
    body.chunks_exact(NOTE_FIELDS)
        .map(|c| {
            let pitch = as_i32(&c[0])?;
            Some(Note {
                pitch,
                note: ableton_note_name(pitch),
                start: as_f64(&c[1])?,
                duration: as_f64(&c[2])?,
                velocity: as_f64(&c[3])?,
                mute: as_bool(&c[4])?,
                probability: as_f64(&c[5]).filter(|p| (0.0..=1.0).contains(p))?,
            })
        })
        .collect()
}

/// Fetches notes across the source markers and enabled loop, paging by time window.
///
/// Every window of a round goes out before any of them is awaited, so a
/// clip that needs six windows costs one Live tick, not six:
/// `osc_server.process()` drains the whole socket per tick and answers
/// everything it finds. This is the same shape `get_device_chains` uses,
/// and it is only correct because `/live/clip/get/notes_window` echoes the
/// client's window ordinal -- upstream's `/live/clip/get/notes` echoes only
/// `(track, clip)`, so two windows of one clip were indistinguishable and
/// the second would `Joined` the first and never be sent.
///
/// A window Live could not answer is halved, and the halves go out in the
/// NEXT round, together with the halves of every other window that failed
/// alongside it. Rounds, not a serial descent: a round costs a tick
/// whatever its width.
///
/// One caveat on that tick. An oversized reply makes Live's `sendto` raise,
/// and the exception escapes into `process()`'s outer handler and aborts
/// the rest of that tick's drain -- so a round containing k unanswerable
/// windows costs up to k ticks, not one. That is the failure `num_notes`
/// exists to make rare, and the reason this is a round-based retry rather
/// than one giant fan-out.
pub async fn get_notes_at(
    q: Arc<LiveQuery>,
    addrs: NoteAddresses,
    track: i32,
    clip: i32,
    timeout: Duration,
) -> Result<ClipNotes, QueryError> {
    // Query num_notes first: on current connectors it returns the complete
    // session snapshot (including length, markers, loop, groove, mute) or an
    // explicit "empty_slot" / "not_midi_clip" status in one tick. Only fall
    // back to addrs.length when the snapshot is absent (legacy connector),
    // which avoids a 2-second stall on empty slots.
    let count_reply = q
        .query(
            addrs.num_notes,
            vec![OscType::Int(track), OscType::Int(clip)],
            timeout / COUNT_HINT_TIMEOUT_DIVISOR,
        )
        .await;
    if let Some(OscType::String(status)) = count_reply.as_ref().ok().and_then(|r| r.get(2)) {
        if matches!(status.as_str(), "not_midi_clip" | "empty_slot") {
            return Ok(ClipNotes {
                notes: Vec::new(),
                length_beats: 0.0,
                source_start_beats: None,
                note_range: None,
                loop_region: None,
                loop_state_known: false,
                groove: None,
                clip_muted: None,
                missing_reason: Some(status.clone()),
            });
        }
    }
    let snapshot = count_reply
        .as_ref()
        .ok()
        .and_then(|r| decode_session_snapshot(r));
    // A reply that arrived but whose length value can't be read is not "the
    // clip is empty" -- unwrap_or(0.0) would turn an unreadable reply into a
    // fabricated zero-span window, which returns {notes: [], missing_reason:
    // null}, i.e. an invented "this clip is empty" the reply never said.
    let length = match &snapshot {
        Some(snapshot) => snapshot.length as f32,
        None => {
            let length_reply = q
                .query(
                    addrs.length,
                    vec![OscType::Int(track), OscType::Int(clip)],
                    timeout,
                )
                .await;
            length_reply?
                .get(2)
                .and_then(as_f64)
                .ok_or(QueryError::NoReply)? as f32
        }
    };

    // The count is a HINT, not data: it only decides how wide the first
    // windows are. Every way it can be absent -- a Remote Script too old to
    // know the endpoint, a dropped datagram, a reply this decoder refuses
    // -- falls back to 0 and narrows by halve-and-retry. The snapshot also
    // supplies source bounds; without those the legacy [0, length) read is
    // partial and must report coherence_unavailable.
    let est_notes = count_reply
        .ok()
        .and_then(|r| r.get(2).and_then(as_i32))
        .map(usable_note_estimate)
        .unwrap_or(0);

    let range = snapshot.as_ref().map(|s| s.note_range());
    let range_start = range.as_ref().map_or(0.0, |r| r.start_beats as f32);
    let range_end = range.as_ref().map_or(length, |r| r.end_beats as f32);
    let mut pending: Vec<(f32, f32)> = note_windows(range_end - range_start, est_notes)
        .into_iter()
        .map(|(start, span)| {
            let end = range_start + (start + span);
            let start = range_start + start;
            (start, end - start)
        })
        .collect();
    let mut notes: Vec<Note> = Vec::new();
    let mut missing_reason = None;
    let mut windows_used = 0usize;

    while !pending.is_empty() {
        let room = MAX_WINDOW_REQUESTS.saturating_sub(windows_used);
        if room == 0 {
            missing_reason = Some("too_large".to_string());
            break;
        }
        if pending.len() > room {
            // The windows dropped here were never asked for, so they are a
            // truncation rather than a failure -- but the read is partial
            // either way and has to say so.
            pending.truncate(room);
            missing_reason = Some("too_large".to_string());
        }
        windows_used += pending.len();

        // Spawn every window in this round FIRST so they are all on the
        // wire, then await them in order. Awaiting in order serialises
        // nothing -- the requests already went out -- and it keeps each
        // result paired with the window that asked for it.
        let inflight: Vec<_> = pending
            .iter()
            .map(|&(start, span)| {
                let q = q.clone();
                // The ordinal leads the request because `RequestTable` keys
                // on the first n args of the request and of the reply
                // alike, so the key args have to come first in both.
                let window = next_window_id();
                let args = vec![
                    OscType::Int(track),
                    OscType::Int(clip),
                    OscType::Int(window as i32),
                    OscType::Int(PITCH_START),
                    OscType::Int(PITCH_SPAN),
                    OscType::Float(start),
                    OscType::Float(span),
                ];
                tokio::spawn(
                    async move { (window, q.query(addrs.notes_window, args, timeout).await) },
                )
            })
            .collect();

        let mut next: Vec<(f32, f32)> = Vec::new();
        for (&(start, span), handle) in pending.iter().zip(inflight) {
            match handle.await {
                Ok((window, Ok(reply))) => match decode_notes(&reply, window) {
                    // Live's ranged query form is start-time keyed, so a
                    // correct reply only ever contains notes inside
                    // [start, start + span). This is a no-op on a correct
                    // reply; it is kept because a reply that somehow
                    // carried out-of-range notes must not merge them in.
                    Some(mut decoded) => {
                        let window_start = start as f64;
                        let window_end = window_start + span as f64;
                        // Compare wire coordinates before decimal formatting; otherwise a
                        // rounded-down boundary note can fall outside its own window.
                        let mut raw = reply[3..].chunks_exact(NOTE_FIELDS);
                        decoded.retain(|_| {
                            let start = match &raw.next().unwrap()[1] {
                                OscType::Float(value) => f64::from(*value),
                                value => as_f64(value).unwrap(),
                            };
                            start >= window_start && start < window_end
                        });
                        notes.append(&mut decoded)
                    }
                    None => missing_reason = Some("malformed_reply".to_string()),
                },
                // Halve and retry: the reply may simply have been too large
                // for one datagram. `halve` is what makes the two pieces
                // tile [start, start + span) exactly -- see its doc
                // comment; the obvious arithmetic does not.
                Ok((_, Err(QueryError::NoReply))) if span > MIN_WINDOW_BEATS => {
                    let (first, second) = halve(start, span);
                    next.push(first);
                    next.push(second);
                }
                Ok((_, Err(QueryError::NoReply))) => missing_reason = Some("too_large".to_string()),
                Ok((_, Err(e))) => return Err(e),
                // A panicked window task is one window's worth of missing
                // notes, not a failed read of the clip.
                Err(_) => missing_reason = Some("window_task_failed".to_string()),
            }
        }
        pending = next;
    }

    {
        let status = match &snapshot {
            Some(before) => {
                let after = q
                    .query(
                        addrs.num_notes,
                        vec![OscType::Int(track), OscType::Int(clip)],
                        timeout / COUNT_HINT_TIMEOUT_DIVISOR,
                    )
                    .await
                    .ok();
                let no_midi_clip = after.as_ref().is_some_and(|r| matches!(r.get(2), Some(OscType::String(status)) if matches!(status.as_str(), "not_midi_clip" | "empty_slot")));
                if no_midi_clip {
                    notes.clear();
                    Some("clip_changed")
                } else {
                    match after.and_then(|r| decode_session_snapshot(&r)) {
                        Some(after) if &after == before => None,
                        Some(_) => {
                            notes.clear();
                            Some("clip_changed")
                        }
                        None => Some("coherence_unavailable"),
                    }
                }
            }
            None => Some("coherence_unavailable"),
        };
        if let Some(status) = status {
            missing_reason = Some(match missing_reason {
                Some(reason) => format!("{reason}; {status}"),
                None => status.into(),
            });
        }
    }

    notes.sort_by(|a, b| {
        a.start
            .partial_cmp(&b.start)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.pitch.cmp(&b.pitch))
    });
    Ok(ClipNotes {
        notes,
        length_beats: f64::from(length),
        source_start_beats: snapshot.as_ref().map(|s| s.start_marker),
        note_range: range,
        loop_region: snapshot.as_ref().and_then(|s| s.loop_region.clone()),
        loop_state_known: snapshot.is_some(),
        groove: snapshot.as_ref().and_then(|s| s.groove.clone()),
        clip_muted: snapshot.as_ref().and_then(|s| s.clip_muted),
        missing_reason,
    })
}

#[derive(PartialEq)]
struct SessionSnapshot {
    digest: String,
    length: f64,
    start_marker: f64,
    end_marker: f64,
    loop_region: Option<LoopRegion>,
    groove: Option<(String, f64)>,
    clip_muted: Option<bool>,
}

impl SessionSnapshot {
    fn note_range(&self) -> LoopRegion {
        LoopRegion {
            start_beats: self
                .loop_region
                .as_ref()
                .map_or(self.start_marker, |r| self.start_marker.min(r.start_beats)),
            end_beats: self
                .loop_region
                .as_ref()
                .map_or(self.end_marker, |r| self.end_marker.max(r.end_beats)),
        }
    }
}

fn decode_session_snapshot(reply: &[OscType]) -> Option<SessionSnapshot> {
    if reply.len() != 10 && reply.len() != 13 {
        return None;
    }
    let digest = match &reply[3] {
        OscType::String(value)
            if value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            value.clone()
        }
        _ => return None,
    };
    let length = as_f64(&reply[4])?;
    if !length.is_finite() || length < 0.0 {
        return None;
    }
    let start_marker = as_f64(&reply[8])?;
    let end_marker = as_f64(&reply[9])?;
    if !start_marker.is_finite() || !end_marker.is_finite() || end_marker < start_marker {
        return None;
    }
    let loop_region = decode_loop_region(&reply[5..])?;
    if loop_region
        .as_ref()
        .is_some_and(|r| !r.start_beats.is_finite() || !r.end_beats.is_finite())
    {
        return None;
    }
    let (groove, clip_muted) = if reply.len() == 13 {
        let groove_name = match &reply[10] {
            OscType::String(s) if !s.is_empty() => Some(crate::tools::fence::fence(s)),
            OscType::String(_) => None,
            _ => return None,
        };
        let groove_amount = as_f64(&reply[11])?.clamp(0.0, 1.3);
        let muted = as_bool(&reply[12])?;
        (
            groove_name.map(|n| (n, groove_amount)),
            muted.then_some(true),
        )
    } else {
        (None, None)
    };
    Some(SessionSnapshot {
        digest,
        length,
        start_marker,
        end_marker,
        loop_region,
        groove,
        clip_muted,
    })
}

fn decode_loop_region(args: &[OscType]) -> Option<Option<LoopRegion>> {
    let looping = match args.first()? {
        OscType::Bool(value) => *value,
        OscType::Int(value) => *value != 0,
        _ => return None,
    };
    if !looping {
        return Some(None);
    }
    let start_beats = as_f64(args.get(1)?)?;
    let end_beats = as_f64(args.get(2)?)?;
    (end_beats > start_beats).then_some(Some(LoopRegion {
        start_beats,
        end_beats,
    }))
}

pub async fn get_clip_notes(
    q: Arc<LiveQuery>,
    track: i32,
    clip: i32,
    timeout: Duration,
) -> Result<ClipNotes, QueryError> {
    get_notes_at(q, SESSION_NOTES, track, clip, timeout).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::osc::requests::RequestTable;
    use crate::osc::socket::OscSocket;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    fn note_values(pitch: i32, start: f32) -> Vec<OscType> {
        vec![
            OscType::Int(pitch),
            OscType::Float(start),
            OscType::Float(0.5),
            OscType::Float(100.0),
            OscType::Bool(false),
            OscType::Float(1.0),
        ]
    }

    // A note at 30% probability is not "always plays"; anything outside 0..1
    // is a reply this version does not understand.
    #[test]
    fn decode_notes_keeps_probability_and_refuses_one_out_of_range() {
        let mut args = vec![OscType::Int(0), OscType::Int(0), OscType::Int(0)];
        let mut note = note_values(60, 0.0);
        note[5] = OscType::Float(0.3);
        args.extend(note.clone());
        let notes = decode_notes(&args, 0).unwrap();
        assert!((notes[0].probability - 0.3).abs() < 1e-6);
        assert!(serde_json::to_value(&notes[0]).unwrap().get("probability").is_some());
        note[5] = OscType::Float(1.5);
        let mut bad = vec![OscType::Int(0), OscType::Int(0), OscType::Int(0)];
        bad.extend(note);
        assert!(decode_notes(&bad, 0).is_none());
    }

    #[test]
    fn decode_notes_refuses_a_reply_that_echoes_a_different_window() {
        // Defence in depth, not the thing that catches a mis-attributed
        // reply -- `/live/clip/get/notes_window` is `KeyArity::Args(3)`, so
        // a reply echoing another window matches no pending entry and dies
        // in `RequestTable::resolve`. Exactly the role `decode_strings`'s
        // `expect_start` check plays for device parameters, and kept for
        // the same reason: it costs one integer compare and would still
        // refuse such a reply if it ever arrived by another route.
        let mut args = vec![OscType::Int(2), OscType::Int(1), OscType::Int(7)];
        args.extend(note_values(60, 0.0));

        assert!(decode_notes(&args, 7).is_some(), "its own window decodes");
        assert!(
            decode_notes(&args, 8).is_none(),
            "another window's does not"
        );
    }

    #[test]
    fn decode_notes_reads_each_note_past_the_three_echoed_key_args() {
        // `notes_window` echoes (track_index, clip_index, window) and then
        // flattens pitch, start_time, duration, velocity, mute per note.
        let mut args = vec![OscType::Int(2), OscType::Int(1), OscType::Int(0)];
        args.extend(note_values(60, 0.0));
        args.extend(note_values(64, 1.0));

        let notes = decode_notes(&args, 0).unwrap();
        assert_eq!(notes.len(), 2);
        assert_eq!(
            notes[0],
            Note {
                pitch: 60,
                note: "C3".into(),
                start: 0.0,
                duration: 0.5,
                velocity: 100.0,
                mute: false,
                probability: 1.0,
            }
        );
        assert_eq!(notes[1].pitch, 64);
        assert_eq!(notes[1].note, "E3");
        assert_eq!(notes[1].start, 1.0);
    }

    #[test]
    fn note_names_match_live_piano_roll_labels() {
        assert_eq!(ableton_note_name(40), "E1");
        assert_eq!(ableton_note_name(60), "C3");
        assert_eq!(ableton_note_name(127), "G8");
    }

    #[test]
    fn decode_notes_fails_closed_when_the_body_is_not_a_multiple_of_five() {
        // A misaligned decode would invent notes at wrong pitches -- exactly
        // the plausible-wrong-data this codebase refuses to produce.
        let mut args = vec![OscType::Int(2), OscType::Int(1), OscType::Int(0)];
        args.extend(note_values(60, 0.0));
        args.pop();
        assert!(decode_notes(&args, 0).is_none());
    }

    /// A scripted stand-in for Live. `silent` names the `(time_start,
    /// time_span)` windows it must not answer -- which is what an oversized
    /// reply actually looks like from the client's side.
    ///
    /// `silent_all` exists because enumerating "every window" by hand is a
    /// trap: the splitter halves 16 into 8, 4, 2, 1, 0.5, 0.25, and a
    /// hand-written list that misses any of those spans lets the fake answer
    /// an intermediate window. The test then returns notes and a `None`
    /// missing_reason while its name says the opposite.
    struct FakeLive {
        length: f32,
        notes: Vec<(f32, i32)>,
        silent: Vec<(f32, f32)>,
        silent_all: bool,
        /// When set, replies to EVERY `/live/clip/get/notes` request with
        /// this exact set of notes, ignoring the requested window entirely
        /// -- a stand-in for a late reply that resolves the wrong window's
        /// waiter (see `get_clip_notes`'s doc comment and IMPORTANT 1 in the
        /// 2026-08-16 whole-branch review).
        full_reply: Option<Vec<(f32, i32)>>,
        /// When set, replies to `/live/clip/get/length` with a value that
        /// cannot be read as a number, instead of `fake.length`.
        malformed_length: bool,
        /// Buffers every window request and answers none of them until it
        /// has seen this many. A serial pager can never satisfy it, so it
        /// is how a test asserts the windows really do go out together.
        hold_notes_until: Option<usize>,
        /// Whether this stand-in knows `/live/clip/get/num_notes` at all.
        /// False is a Remote Script installed before the endpoint existed,
        /// which the version handshake warns about but does not refuse to
        /// run against -- see `Connection.tsx`'s `version_mismatch`.
        answers_num_notes: bool,
        num_notes_status: Option<&'static str>,
        changed_snapshot: Option<&'static str>,
        source_markers: Option<(bool, f32, f32, f32, f32)>,
    }

    /// Spawns the fake, plus the receive loop the query path needs, and
    /// returns a LiveQuery pointed at it along with a per-address request
    /// counter so a test can assert the number of round trips.
    async fn spawn(fake: FakeLive) -> (Arc<LiveQuery>, Arc<Mutex<HashMap<String, usize>>>) {
        let live = OscSocket::bind_to(0, 0).await.unwrap();
        let app = Arc::new(OscSocket::bind_to(0, live.local_port()).await.unwrap());
        let app_port = app.local_port();
        let table = Arc::new(Mutex::new(RequestTable::new()));
        let counts = Arc::new(Mutex::new(HashMap::new()));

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

        let seen = counts.clone();
        tokio::spawn(async move {
            let mut held: Vec<Vec<OscType>> = Vec::new();
            loop {
                let req = match live.recv().await {
                    Ok(r) => r,
                    Err(_) => continue,
                };
                *seen.lock().unwrap().entry(req.addr.clone()).or_insert(0) += 1;
                let f = |i: usize| match req.args.get(i) {
                    Some(OscType::Float(v)) => *v,
                    Some(OscType::Int(v)) => *v as f32,
                    _ => 0.0,
                };
                match req.addr.as_str() {
                    "/live/clip/get/length" | "/live/arrangement_clip/get/length" => {
                        let length_arg = if fake.malformed_length {
                            OscType::String("not a number".to_string())
                        } else {
                            OscType::Float(fake.length)
                        };
                        let _ = live
                            .send_to(
                                app_port,
                                &req.addr,
                                vec![req.args[0].clone(), req.args[1].clone(), length_arg],
                            )
                            .await;
                    }
                    "/live/clip/get/num_notes" | "/live/arrangement_clip/get/num_notes"
                        if fake.answers_num_notes =>
                    {
                        let changed = seen.lock().unwrap().get(&req.addr).copied().unwrap_or(0) > 1;
                        if changed && fake.changed_snapshot == Some("missing") {
                            continue;
                        }
                        if changed && fake.changed_snapshot == Some("audio") {
                            let _ = live
                                .send_to(
                                    app_port,
                                    &req.addr,
                                    vec![
                                        req.args[0].clone(),
                                        req.args[1].clone(),
                                        OscType::String("not_midi_clip".into()),
                                    ],
                                )
                                .await;
                            continue;
                        }
                        let _ = live
                            .send_to(
                                app_port,
                                &req.addr,
                                vec![
                                    req.args[0].clone(),
                                    req.args[1].clone(),
                                    fake.num_notes_status
                                        .map(|s| OscType::String(s.into()))
                                        .unwrap_or(OscType::Int(fake.notes.len() as i32)),
                                    OscType::String(
                                        if changed && fake.changed_snapshot.is_some() {
                                            "b"
                                        } else {
                                            "a"
                                        }
                                        .repeat(64),
                                    ),
                                    if fake.malformed_length {
                                        OscType::String("not a number".into())
                                    } else {
                                        OscType::Float(fake.length)
                                    },
                                    OscType::Bool(fake.source_markers.map_or(true, |m| m.0)),
                                    OscType::Float(
                                        if changed && fake.changed_snapshot == Some("loop") {
                                            1.0
                                        } else {
                                            fake.source_markers.map_or(0.0, |m| m.3)
                                        },
                                    ),
                                    OscType::Float(
                                        fake.source_markers.map_or(fake.length, |m| m.4),
                                    ),
                                    OscType::Float(fake.source_markers.map_or(0.0, |m| m.1)),
                                    OscType::Float(
                                        fake.source_markers.map_or(fake.length, |m| m.2),
                                    ),
                                ],
                            )
                            .await;
                    }
                    "/live/clip/get/notes_window" | "/live/arrangement_clip/get/notes_window" => {
                        let (start, span) = (f(5), f(6));
                        let silent = fake.silent_all
                            || fake
                                .silent
                                .iter()
                                .any(|(s, p)| (s - start).abs() < 1e-3 && (p - span).abs() < 1e-3);
                        if silent {
                            continue; // the reply Live could not send
                        }
                        // (track, clip, window) echoed back, ordinal and all.
                        let mut reply = vec![
                            req.args[0].clone(),
                            req.args[1].clone(),
                            req.args[2].clone(),
                        ];
                        if let Some(all) = &fake.full_reply {
                            // Ignores the requested window on purpose --
                            // simulates a reply whose notes don't match the
                            // window it's keyed to resolve.
                            for (at, pitch) in all {
                                reply.extend(note_values(*pitch, *at));
                            }
                        } else {
                            for (at, pitch) in &fake.notes {
                                if *at >= start && *at < start + span {
                                    reply.extend(note_values(*pitch, *at));
                                }
                            }
                        }
                        match fake.hold_notes_until {
                            Some(n) => {
                                held.push(reply);
                                if held.len() < n {
                                    continue;
                                }
                                for reply in held.drain(..) {
                                    let _ = live.send_to(app_port, &req.addr, reply).await;
                                }
                            }
                            None => {
                                let _ = live.send_to(app_port, &req.addr, reply).await;
                            }
                        }
                    }
                    _ => {}
                }
            }
        });

        (Arc::new(LiveQuery::new(app, table)), counts)
    }

    #[tokio::test]
    async fn source_note_windows_cover_nonzero_loops_and_unlooped_markers() {
        for addresses in [SESSION_NOTES, ARRANGEMENT_NOTES] {
            for (markers, times, bounds) in [
                ((true, 8.0, 12.0, 8.0, 12.0), vec![8.0, 11.5], (8.0, 12.0)),
                ((false, 8.0, 12.0, 8.0, 12.0), vec![8.0, 11.5], (8.0, 12.0)),
                (
                    (true, 6.0, 12.0, 8.0, 12.0),
                    vec![6.0, 8.0, 11.5],
                    (6.0, 12.0),
                ),
                (
                    (true, 10.0, 14.0, 8.0, 12.0),
                    vec![8.0, 11.5, 13.0],
                    (8.0, 14.0),
                ),
                ((false, -2.0, 2.0, -2.0, 2.0), vec![-2.0, 1.5], (-2.0, 2.0)),
            ] {
                let (q, _) = spawn(FakeLive {
                    length: 4.0,
                    notes: times.iter().map(|at| (*at, 60)).collect(),
                    silent: vec![],
                    silent_all: false,
                    full_reply: None,
                    malformed_length: false,
                    hold_notes_until: None,
                    answers_num_notes: true,
                    num_notes_status: None,
                    changed_snapshot: None,
                    source_markers: Some(markers),
                })
                .await;
                let result = get_notes_at(q, addresses, 0, 0, FAST).await.unwrap();
                assert_eq!(result.source_start_beats, Some(markers.1 as f64));
                assert_eq!(
                    result.note_range,
                    Some(LoopRegion {
                        start_beats: bounds.0,
                        end_beats: bounds.1
                    })
                );
                assert_eq!(
                    result.notes.iter().map(|n| n.start).collect::<Vec<_>>(),
                    times.iter().map(|at| f64::from(*at)).collect::<Vec<_>>()
                );
                assert_eq!(result.missing_reason, None);
            }
        }
    }

    const FAST: Duration = Duration::from_millis(80);

    #[tokio::test]
    async fn a_clip_that_answers_in_one_window_returns_every_note() {
        let (q, seen) = spawn(FakeLive {
            length: 16.0,
            notes: vec![(0.0, 60), (4.0, 63), (8.0, 67)],
            silent: vec![],
            silent_all: false,
            full_reply: None,
            malformed_length: false,
            answers_num_notes: true,
            num_notes_status: None,
            changed_snapshot: None,
            source_markers: None,
            hold_notes_until: None,
        })
        .await;

        let result = get_clip_notes(q, 2, 1, FAST).await.unwrap();
        assert_eq!(result.notes.len(), 3);
        assert_eq!(result.missing_reason, None);
        assert_eq!(
            seen.lock().unwrap().get("/live/clip/get/notes_window"),
            Some(&1),
            "a clip that fits must cost exactly one round trip"
        );
    }

    #[tokio::test]
    async fn audio_and_empty_slots_do_not_retry_note_windows() {
        for status in ["not_midi_clip", "empty_slot"] {
            let (q, seen) = spawn(FakeLive {
                length: 8.0,
                notes: vec![],
                silent: vec![],
                silent_all: true,
                full_reply: None,
                malformed_length: false,
                answers_num_notes: true,
                num_notes_status: Some(status),
                changed_snapshot: None,
                source_markers: None,
                hold_notes_until: None,
            })
            .await;
            let result = get_clip_notes(q, 0, 0, FAST).await.unwrap();
            assert_eq!(result.missing_reason.as_deref(), Some(status));
            assert!(!seen
                .lock()
                .unwrap()
                .contains_key(SESSION_NOTES.notes_window));
        }
    }

    #[tokio::test]
    async fn session_notes_refuse_changed_content_or_loop_snapshots() {
        for change in ["notes", "loop", "audio", "missing"] {
            let (q, _) = spawn(FakeLive {
                length: 4.0,
                notes: vec![(0.0, 60)],
                silent: vec![],
                silent_all: false,
                full_reply: None,
                malformed_length: false,
                answers_num_notes: true,
                num_notes_status: None,
                changed_snapshot: Some(change),
                source_markers: None,
                hold_notes_until: None,
            })
            .await;
            let result = get_clip_notes(q, 0, 0, FAST).await.unwrap();
            if change == "missing" {
                assert_eq!(
                    result.missing_reason.as_deref(),
                    Some("coherence_unavailable")
                );
            } else {
                assert_eq!(result.missing_reason.as_deref(), Some("clip_changed"));
                assert!(result.notes.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn notes_on_decimal_rounded_window_boundaries_are_not_lost() {
        let mut notes: Vec<_> = (0..720).map(|i| (i as f32 / 100.0, 60)).collect();
        notes.push((8.0_f32 / 3.0, 99));
        let (q, _) = spawn(FakeLive {
            length: 8.0,
            notes,
            silent: vec![],
            silent_all: false,
            full_reply: None,
            malformed_length: false,
            answers_num_notes: true,
            num_notes_status: None,
            changed_snapshot: None,
            source_markers: None,
            hold_notes_until: None,
        })
        .await;
        let result = get_clip_notes(q, 2, 1, FAST).await.unwrap();
        assert_eq!(result.notes.len(), 721);
        assert!(result.notes.iter().any(|n| n.pitch == 99));
        assert_eq!(result.missing_reason, None);
    }

    #[test]
    fn a_reported_note_count_is_clamped_to_what_the_window_budget_can_ever_use() {
        // The count arrives as an int on an unauthenticated loopback UDP
        // port. Used raw, a value near i32::MAX makes `note_windows`
        // allocate roughly six million boundaries and the queue as many
        // windows -- tens of megabytes -- before `MAX_WINDOWS` stops the
        // loop at sixteen requests. Nothing past that cap can ever be sent,
        // so nothing past it is worth building.
        let cap = MAX_WINDOWS * max_notes_per_window();

        assert_eq!(
            usable_note_estimate(i32::MAX),
            cap,
            "a hostile count is bounded"
        );
        assert_eq!(usable_note_estimate(cap as i32 + 1), cap);
        assert_eq!(
            note_windows(128.0, usable_note_estimate(i32::MAX)).len(),
            MAX_WINDOWS
        );

        // A count the budget CAN use is passed through untouched -- the
        // clamp must not quietly under-window an ordinary dense clip.
        assert_eq!(usable_note_estimate(2048), 2048);
        assert_eq!(usable_note_estimate(0), 0);

        // Negative is not a count. Falling back to 0 is the no-estimate
        // path, which is exactly what this function did before the endpoint
        // existed.
        assert_eq!(usable_note_estimate(-1), 0);
    }

    #[test]
    fn halving_keeps_the_boundary_the_consumer_compares_on_bit_exact() {
        // `get_clip_notes` keeps a note when
        // `start >= window_start && start < window_start + span`, in f64.
        // So the first half's computed END must be bit-identical to the
        // second half's start, and the second half must end exactly where
        // the parent did -- the same requirement `note_windows` already
        // meets for the initial tiling, carried into the retry path.
        //
        // It held for free while every window descended from `(0, length)`
        // by halving: those starts are dyadic and `start + span / 2` is
        // exact. Count-sized windows start at values like 128/3, where the
        // f32 add rounds. At 128/3 the first split OVERLAPS by 1.9e-6 (a
        // note there is returned by both halves and counted twice) and the
        // next one GAPS by the same order (a note there is requested by
        // neither half and vanishes from a read that reports itself
        // complete).
        //
        // Walks the real descent, not a hand-picked pair: every window
        // `note_windows` produces, halved down to the floor.
        for est in [719usize, 1000, 2049, 5000] {
            let mut queue: Vec<(f32, f32)> = note_windows(128.0, est);
            let mut depth = 0;
            while let Some((start, span)) = queue.pop() {
                let ((a_start, a_span), (b_start, b_span)) = halve(start, span);

                assert_eq!(
                    a_start as f64 + a_span as f64,
                    b_start as f64,
                    "gap or overlap between halves of ({start}, {span}), est {est}"
                );
                assert_eq!(
                    b_start as f64 + b_span as f64,
                    start as f64 + span as f64,
                    "the second half must end exactly where ({start}, {span}) did, est {est}"
                );
                assert!(a_span > 0.0 && b_span > 0.0, "neither half may be empty");

                depth += 1;
                if depth < 64 && a_span > MIN_WINDOW_BEATS {
                    queue.push((a_start, a_span));
                    queue.push((b_start, b_span));
                }
            }
        }
    }

    #[tokio::test]
    async fn every_window_of_a_clip_is_in_flight_before_any_of_them_is_awaited() {
        // `/live/clip/get/notes_window` echoes the window ordinal, so two
        // windows of one clip are distinct keys and the whole clip fits in
        // one Live tick. Upstream's `/live/clip/get/notes` echoes only
        // (track, clip), which forces them serial: the second would
        // `Joined` the first and never be sent.
        //
        // The fake answers nothing until BOTH windows have arrived, which a
        // serial pager can never satisfy -- it would time out on the first
        // and start halving, which shows up as more than two requests and a
        // partial read.
        let notes: Vec<(f32, i32)> = (0..400)
            .map(|i| (i as f32 * 16.0 / 400.0, 36 + (i % 60) as i32))
            .collect();
        let (q, seen) = spawn(FakeLive {
            length: 16.0,
            notes,
            silent: vec![],
            silent_all: false,
            full_reply: None,
            malformed_length: false,
            answers_num_notes: true,
            num_notes_status: None,
            changed_snapshot: None,
            source_markers: None,
            hold_notes_until: Some(2),
        })
        .await;

        let result = get_clip_notes(q, 2, 1, FAST).await.unwrap();

        assert_eq!(result.notes.len(), 400);
        assert_eq!(result.missing_reason, None);
        assert_eq!(
            seen.lock().unwrap().get("/live/clip/get/notes_window"),
            Some(&2),
            "exactly the two windows the count called for, both in flight at once"
        );
    }

    #[tokio::test]
    async fn a_dense_clip_is_windowed_from_the_note_count_and_never_probes_the_whole_clip() {
        // The measured failure this endpoint exists to remove. Without a
        // note count, `note_windows(length, 0)` returns ONE window covering
        // the whole clip, whatever the density -- so the first request for
        // any clip past 358 notes is one Live cannot answer, and the client
        // learns that only by waiting out the full timeout before it starts
        // halving. Here the whole-clip window is the one the fake refuses,
        // so a run that still probes it costs a timeout and an extra round
        // trip, and a run that sizes its windows from the count costs
        // neither.
        //
        // 400 notes over 16 beats needs ceil(400 / 358) = 2 windows.
        let notes: Vec<(f32, i32)> = (0..400)
            .map(|i| (i as f32 * 16.0 / 400.0, 36 + (i % 60) as i32))
            .collect();
        let (q, seen) = spawn(FakeLive {
            length: 16.0,
            notes: notes.clone(),
            silent: vec![(0.0, 16.0)],
            silent_all: false,
            full_reply: None,
            malformed_length: false,
            answers_num_notes: true,
            num_notes_status: None,
            changed_snapshot: None,
            source_markers: None,
            hold_notes_until: None,
        })
        .await;

        let result = get_clip_notes(q, 2, 1, FAST).await.unwrap();

        assert_eq!(
            result.notes.len(),
            400,
            "every note, reassembled from both windows"
        );
        assert_eq!(result.missing_reason, None);
        assert_eq!(
            seen.lock().unwrap().get("/live/clip/get/notes_window"),
            Some(&2),
            "two windows sized from the count -- never the whole-clip probe that \
             cannot be answered"
        );
    }

    #[tokio::test]
    async fn a_clustered_clip_uses_the_retry_budget_to_return_every_note() {
        // All 2,048 notes occupy the first 12.5%, forcing three retry rounds.
        // A complete read takes 18 requests, within the bounded retry budget.
        let notes: Vec<(f32, i32)> = (0..2_048)
            .map(|i| (i as f32 / 128.0, 36 + (i % 60) as i32))
            .collect();
        let initial_span = 128.0 / 6.0;
        let half = initial_span / 2.0;
        let quarter = initial_span / 4.0;
        let (q, seen) = spawn(FakeLive {
            length: 128.0,
            notes,
            silent: vec![
                (0.0, initial_span),
                (0.0, half),
                (half, half),
                (0.0, quarter),
                (quarter, quarter),
                (half, quarter),
            ],
            silent_all: false,
            full_reply: None,
            malformed_length: false,
            answers_num_notes: true,
            num_notes_status: None,
            changed_snapshot: None,
            source_markers: None,
            hold_notes_until: None,
        })
        .await;

        let result = get_clip_notes(q, 2, 1, FAST).await.unwrap();

        assert_eq!(result.notes.len(), 2_048);
        assert_eq!(result.missing_reason, None);
        assert!(
            *seen
                .lock()
                .unwrap()
                .get("/live/clip/get/notes_window")
                .unwrap()
                <= 32,
            "the complete-read retry budget stays bounded"
        );
    }

    #[tokio::test]
    async fn a_script_too_old_to_report_the_note_count_does_not_wait_out_the_query_timeout() {
        // A version mismatch WARNS and keeps running (see `Connection.tsx`'s
        // `version_mismatch`), so a producer who has not reinstalled yet is
        // an ordinary state, not an error. The note count is optional, and
        // its whole value is saving ONE wasted probe -- which costs exactly
        // one timeout. So waiting a whole timeout to obtain it can never
        // pay, and this asserts the wait is a fraction of one.
        //
        // Without that bound, an old script would make every clip read pay
        // the full timeout before it even starts.
        let (q, _seen) = spawn(FakeLive {
            length: 16.0,
            notes: vec![(0.0, 60), (4.0, 63), (8.0, 67)],
            silent: vec![],
            silent_all: false,
            full_reply: None,
            malformed_length: false,
            answers_num_notes: false,
            num_notes_status: None,
            changed_snapshot: None,
            source_markers: None,
            hold_notes_until: None,
        })
        .await;

        let timeout = Duration::from_millis(400);
        let started = std::time::Instant::now();
        let result = get_clip_notes(q, 2, 1, timeout).await.unwrap();
        let elapsed = started.elapsed();

        assert_eq!(
            result.notes.len(),
            3,
            "the clip still reads, count or no count"
        );
        assert_eq!(
            result.missing_reason.as_deref(),
            Some("coherence_unavailable")
        );
        assert!(
            elapsed < timeout / 2,
            "an absent count must cost a fraction of the timeout, not all of it; \
             took {elapsed:?} of a {timeout:?} budget"
        );
    }

    #[tokio::test]
    async fn an_unanswered_window_is_halved_and_retried() {
        // The full 16-beat window is the one Live cannot send. Both halves
        // answer, and every note must survive reassembly.
        let (q, _seen) = spawn(FakeLive {
            length: 16.0,
            notes: vec![(0.0, 60), (4.0, 63), (8.0, 67), (12.0, 70)],
            silent: vec![(0.0, 16.0)],
            silent_all: false,
            full_reply: None,
            malformed_length: false,
            answers_num_notes: true,
            num_notes_status: None,
            changed_snapshot: None,
            source_markers: None,
            hold_notes_until: None,
        })
        .await;

        let result = get_clip_notes(q, 2, 1, FAST).await.unwrap();
        assert_eq!(
            result.missing_reason, None,
            "the halves answered, so nothing is missing"
        );
        assert_eq!(
            result.notes.iter().map(|n| n.pitch).collect::<Vec<_>>(),
            vec![60, 63, 67, 70],
            "notes from both halves, in time order, with no gap or duplicate"
        );
    }

    #[tokio::test]
    async fn a_clip_that_never_answers_reports_too_large_and_stops() {
        // Every window is silent -- silent_all, not an enumerated list. See
        // FakeLive's doc comment: a list that misses one span the splitter
        // tries makes this test pass for the wrong reason.
        let (q, seen) = spawn(FakeLive {
            length: 16.0,
            notes: vec![(0.0, 60)],
            silent: vec![],
            silent_all: true,
            full_reply: None,
            malformed_length: false,
            answers_num_notes: true,
            num_notes_status: None,
            changed_snapshot: None,
            source_markers: None,
            hold_notes_until: None,
        })
        .await;

        let result = get_clip_notes(q, 2, 1, FAST).await.unwrap();
        assert_eq!(result.missing_reason.as_deref(), Some("too_large"));
        assert!(result.notes.is_empty());
        assert!(
            *seen
                .lock()
                .unwrap()
                .get("/live/clip/get/notes_window")
                .unwrap()
                <= MAX_WINDOW_REQUESTS,
            "the splitter must be bounded"
        );
    }

    #[tokio::test]
    async fn an_empty_clip_slot_surfaces_as_no_reply_rather_than_zero_notes() {
        // An empty slot makes `clip` None inside the handler, which raises
        // and answers nothing. "The clip has no notes" and "there is no
        // clip" are different facts and must not collapse.
        // No responder is spawned: nothing answers, which is exactly what
        // Live does here. `_live` only exists to own a port to aim at.
        let _live = OscSocket::bind_to(0, 0).await.unwrap();
        let app = Arc::new(OscSocket::bind_to(0, _live.local_port()).await.unwrap());
        let table = Arc::new(Mutex::new(RequestTable::new()));
        let q = Arc::new(LiveQuery::new(app, table));
        assert_eq!(
            get_clip_notes(q, 9, 9, FAST).await,
            Err(QueryError::NoReply)
        );
    }

    #[tokio::test]
    async fn notes_outside_the_requested_window_are_dropped_not_merged() {
        // IMPORTANT 1 (2026-08-16 whole-branch review): /live/clip/get/notes
        // is KeyArity::Args(2) -- the reply echoes only (track, clip), not
        // the window. A late reply meant for a cancelled window can resolve
        // a different, currently in-flight window's waiter. full_reply
        // stands in for that: every request gets back the SAME note set,
        // including one note (start = 12.0) outside the single window this
        // 8-beat clip actually asks for ([0, 8)).
        let (q, _seen) = spawn(FakeLive {
            length: 8.0,
            notes: vec![],
            silent: vec![],
            silent_all: false,
            full_reply: Some(vec![(0.0, 60), (4.0, 63), (12.0, 70)]),
            malformed_length: false,
            answers_num_notes: true,
            num_notes_status: None,
            changed_snapshot: None,
            source_markers: None,
            hold_notes_until: None,
        })
        .await;

        let result = get_clip_notes(q, 2, 1, FAST).await.unwrap();
        assert_eq!(
            result.notes.iter().map(|n| n.pitch).collect::<Vec<_>>(),
            vec![60, 63],
            "the note at start=12.0, outside [0, 8), must be dropped rather than merged in"
        );
        assert_eq!(result.missing_reason, None);
    }

    #[tokio::test]
    async fn a_correct_reply_within_its_window_loses_no_notes() {
        // The normal path, unaffected by the window filter above: every note
        // the fake returns already falls inside the single window this clip
        // is fetched in, so none of them should be dropped.
        let (q, _seen) = spawn(FakeLive {
            length: 8.0,
            notes: vec![(0.0, 60), (4.0, 63), (7.9, 70)],
            silent: vec![],
            silent_all: false,
            full_reply: None,
            malformed_length: false,
            answers_num_notes: true,
            num_notes_status: None,
            changed_snapshot: None,
            source_markers: None,
            hold_notes_until: None,
        })
        .await;

        let result = get_clip_notes(q, 2, 1, FAST).await.unwrap();
        assert_eq!(
            result.notes.iter().map(|n| n.pitch).collect::<Vec<_>>(),
            vec![60, 63, 70]
        );
        assert_eq!(result.missing_reason, None);
    }

    #[tokio::test]
    async fn a_malformed_length_reply_is_reported_rather_than_treated_as_an_empty_clip() {
        // MINOR 10 (2026-08-16 whole-branch review): unwrap_or(0.0) on an
        // unreadable length reply used to fabricate a zero-span window,
        // returning {notes: [], missing_reason: null} -- "this clip is
        // empty", invented from a reply that could not be read.
        let (q, _seen) = spawn(FakeLive {
            length: 16.0,
            notes: vec![(0.0, 60)],
            silent: vec![],
            silent_all: false,
            full_reply: None,
            malformed_length: true,
            answers_num_notes: true,
            num_notes_status: None,
            changed_snapshot: None,
            source_markers: None,
            hold_notes_until: None,
        })
        .await;

        assert_eq!(
            get_clip_notes(q, 2, 1, FAST).await,
            Err(QueryError::NoReply)
        );
    }
}

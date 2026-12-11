mod analysis;
mod updates;
mod bulk;
mod connector;
mod deltas;
mod install;
mod model;
mod proxy;
mod osc;
mod settings;
mod threads;
mod tools;
mod trace;
mod reports;
mod window;

/// The crate's private internals, re-exported for `benches/hot_paths.rs`.
///
/// Feature-gated so the app build never compiles it: a benchmark must not be
/// able to widen the surface the app itself ships. Everything here is
/// already reachable from the crate's own tests -- this only lets a separate
/// bench target reach the same functions.
#[cfg(feature = "bench")]
pub mod bench_api {
    pub use crate::analysis::analyse;
    pub use crate::bulk::{decode_mixer_data, decode_track_data};
    pub use crate::deltas::{Coalescer, Delta};
    pub use crate::osc::arity::key_arity;
    pub use crate::osc::budget::{mixer_chunks, note_windows, param_string_windows, track_chunks};
    pub use crate::osc::budget::MAX_DATAGRAM;
    pub use crate::osc::query::{LiveQuery, QueryError};
    pub use crate::osc::requests::RequestTable;
    pub use crate::osc::socket::OscSocket;
    pub use crate::tools::clip_notes::{decode_notes, get_clip_notes, Note};
    pub use crate::tools::device_chains::get_device_chains_range;
    pub use crate::tools::device_params::get_device_params;
    pub use crate::tools::path::DevicePath;
    pub use crate::tools::fence::fence;
    pub use crate::tools::track_detail::get_track_detail;
    pub use crate::trace::{Trace, TraceStep};
}

/// The crate's private internals, re-exported for `tests/evals.rs`.
///
/// Feature-gated for the same reason `bench_api` is: an eval must not widen
/// the surface the app ships. The `evals` feature also gates the test target
/// itself, so a plain `cargo test` cannot reach a provider by accident.
#[cfg(feature = "evals")]
pub mod eval_api {
    pub use crate::deltas::{Coalescer, Delta};
    pub use crate::model::{
        build_body, build_body_with, complete, complete_with_body, post_chat, ChatMessage,
        Completion, ToolCall, MODEL_CONNECT_TIMEOUT, MODEL_TIMEOUT, REMINDER, SYSTEM_PROMPT,
    };
    pub use crate::osc::query::LiveQuery;
    pub use crate::osc::requests::RequestTable;
    pub use crate::osc::socket::OscSocket;
    pub use crate::settings::{Experience, Settings};
    pub use crate::tools::{execute, ToolContext, ToolResult};
}

use bulk::{decode_mixer_data, decode_track_data, MIXER_ADDRS, TRACK_DATA_ADDRS};
use deltas::{Coalescer, Delta};
use model::{ChatMessage, Completion};
use osc::budget::{mixer_chunks, track_data_chunks};
use osc::pollers::{PollKind, PollSchedule};
use osc::requests::{Registration, RequestTable};
use osc::query::LiveQuery;
use osc::socket::OscSocket;
use osc::subs::SINGLETON_SUBSCRIPTIONS;
use rosc::OscType;
use settings::{Experience, Settings, SettingsView, DEFAULT_MODEL};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{Emitter, Manager};
use tools::{ToolContext, ToolResult};
use trace::{Trace, TraceStep};

/// Property names requested per `track_data` chunk. Kept next to the chunk
/// builder because `track_chunks`' byte-budget math needs the count to
/// match exactly what actually goes on the wire.
const TRACK_DATA_PROPERTIES: [&str; 3] = ["track.name", "track.mute", "track.solo"];

/// Every address that can end up in a `Delta` the frontend actually
/// receives: subscription replies (`SINGLETON_SUBSCRIPTIONS`'s `get`
/// addresses), the two keyless counters this loop caches for `track_chunks`
/// (observed raw, same as any other reply), and `track_data`/`mixer_data`'s
/// decoded per-track addresses (`TRACK_DATA_ADDRS`/`MIXER_ADDRS` -- the raw
/// bulk addresses themselves never reach the frontend; see the receive
/// loop's `is_resolve_only` skip). `PollKind::Selection`'s and
/// `PollKind::Meters`' own addresses are observed raw and included too.
///
/// `/live/clip/get/notes` and `/live/clip/get/length` are deliberately
/// absent: they are also skipped by `is_resolve_only` (IMPORTANT 3,
/// 2026-08-16 whole-branch review) -- their replies resolve a LiveQuery
/// caller directly and never enter the coalescer, so they can never end up
/// in a `Delta` at all.
///
/// Exported so `every_emitted_address_is_handled_or_explicitly_allowed`
/// (below) can assert this list and `apply.ts`'s address mappings
/// (`shared/handled-addresses.json`) never drift apart silently -- I4 in the
/// 2026-08-16 whole-branch review: this is the tripwire whose absence is
/// exactly why C1 (a rendered field nothing ever fetched) shipped.
pub const EMITTED_ADDRESSES: &[&str] = &[
    // SINGLETON_SUBSCRIPTIONS reply (get) addresses.
    "/live/song/get/tempo",
    "/live/song/get/is_playing",
    "/live/song/get/root_note",
    "/live/song/get/scale_name",
    "/live/song/get/loop",
    "/live/song/get/loop_start",
    "/live/song/get/loop_length",
    "/live/song/get/signature_numerator",
    "/live/song/get/signature_denominator",
    "/live/song/get/beat",
    "/live/view/get/selected_track",
    "/live/view/get/selected_scene",
    // PollKind::TrackState's own keyless counters, observed raw (see
    // TrackCounts).
    "/live/song/get/num_tracks",
    "/live/song/get/num_scenes",
    // track_data/mixer_data are Unkeyed bulk replies, skipped by observe()
    // and decoded into these instead (bulk::TRACK_DATA_ADDRS/MIXER_ADDRS).
    "/live/track/get/name",
    "/live/track/get/mute",
    "/live/track/get/solo",
    "/live/track/get/volume",
    "/live/track/get/volume_db",
    "/live/track/get/panning",
    // PollKind::Selection, observed raw.
    "/live/view/get/selected_clip",
    "/live/view/get/selected_device",
    "/live/mixingpal/get/detail_clip",
    "/live/mixingpal/get/detail_device",
    // PollKind::Meters, observed raw.
    "/live/master/get/output_meter_level",
    // PollKind::ScriptVersion, observed raw -- the wire-version handshake.
    "/live/mixingpal/get/version",
    // PollKind::CuePoints, observed raw. Unlike every other polled address
    // above, this one is mirrored on purpose (NOT in is_resolve_only): the
    // digest reads the producer's locators from SetState on every turn.
    "/live/mixingpal/get/cue_points",
    // PollKind::SetIdentity, observed raw and mirrored like cue_points:
    // the frontend reads the set's id, name, and path from SetState.
    "/live/mixingpal/get/set_identity",
];

/// Every literal address the poll loop sends on the wire, outside of
/// `SINGLETON_SUBSCRIPTIONS` (checked separately, since it already has its
/// own name). Exists solely so
/// `every_poll_loop_send_and_subscription_is_read_only` (below) has a
/// concrete list to check against `osc::socket::is_read_only_address` --
/// F4 in the 2026-08-16 whole-branch review: the read-only guarantee is
/// structural (every `send_to` call asserts it), but this test is what
/// proves every address this codebase actually sends today passes that
/// assertion, rather than trusting it by inspection.
///
/// Also covers the addresses `LiveQuery` sends on behalf of the tools --
/// not sent by the poll loop itself, but still `send`/`send_to` call sites
/// this codebase uses today, so still in scope for the same tripwire
/// (MINOR 11, 2026-08-16 whole-branch review). The list only means what it
/// says while it stays complete, so a new tool address belongs here in the
/// same commit that first sends it.
#[cfg(test)]
const POLL_LOOP_SENT_ADDRESSES: &[&str] = &[
    "/live/song/get/num_tracks",
    "/live/song/get/num_scenes",
    "/live/song/get/track_data",
    "/live/track/get/mixer_data",
    "/live/view/get/selected_clip",
    "/live/view/get/selected_device",
    "/live/mixingpal/get/detail_clip",
    "/live/mixingpal/get/detail_device",
    "/live/master/get/output_meter_level",
    "/live/clip/get/notes",
    "/live/clip/get/length",
    // get_device_chains and get_device_params.
    "/live/track/get/clips/name",
    "/live/track/get/has_midi_input",
    "/live/track/get/devices/name",
    "/live/track/get/devices/can_have_chains",
    "/live/mixingpal/get/device/identity",
    "/live/device/get/parameters/name_range",
    "/live/device/get/parameters/value_string_range",
    "/live/mixingpal/get/version",
    "/live/mixingpal/get/rack/chains",
    "/live/mixingpal/get/arrangement",
    "/live/arrangement_clip/get/length",
    "/live/arrangement_clip/get/num_notes",
    "/live/mixingpal/get/arrangement/identity",
    "/live/arrangement_clip/get/notes_window",
    "/live/mixingpal/get/cue_points",
    "/live/mixingpal/get/set_identity",
    // get_device_params' automation flags and get_mixer.
    "/live/device/get/parameters/automation_state_range",
    "/live/return/get/num_returns",
    "/live/mixingpal/get/track_mixer",
    "/live/mixingpal/get/return_mixer",
    "/live/mixingpal/get/master_mixer",
    "/live/mixingpal/get/sample",
    "/live/mixingpal/get/sample/frames",
];

/// How often the poll loop unconditionally resends `SINGLETON_SUBSCRIPTIONS`,
/// whether or not any traffic has arrived in between.
///
/// Not silence-gated, and this is the mechanism that recovers a project
/// switch. Confirmed against Live 12.2.5 on 2026-08-16 by reading the
/// script's own log across a real project load:
///
/// ```text
/// 18:49:56  Adding listener ... tempo     <- resend N
/// 18:50:07  Started AbletonOSC            <- Live re-instantiates the script
/// 18:50:16  Adding listener ... tempo     <- resend N+2 rebinds
/// 18:50:16  Property tempo changed: (123.0,)
/// ```
///
/// Loading a project makes Live re-instantiate the Control Surface. That
/// re-runs `init_api()`, which registers the OSC *handlers* -- but listeners
/// are only ever created when a client sends `start_listen`, so the restart
/// destroys every subscription and Live never recreates them. Meanwhile every
/// polled getter (`track_data`, `mixer_data`, `num_tracks`, meters) keeps
/// working against the new song, so traffic keeps flowing and `lastSeen` stays
/// fresh. Absence of traffic is therefore not a signal that subscriptions
/// died: a silence-gated resend would never fire, and tempo/key/scale would
/// sit frozen on the previous project's values indefinitely while the app
/// looked healthy.
///
/// One interval is also the worst-case recovery latency for that case
/// (~9s was observed above), which is why this is seconds rather than minutes.
/// The same mechanism covers "Live restarted", "Live hadn't started yet when
/// we first subscribed", and "a subscribe datagram got dropped".
///
/// Resending is safe and self-healing rather than merely harmless: a repeat
/// `_start_listen` for an existing key calls `_stop_listen` first, and for
/// these index-free song/view targets that removal resolves to the same
/// object it was registered on. It must never be extended to an indexed
/// address -- see `SINGLETON_SUBSCRIPTIONS`.
const SUBSCRIPTION_RESEND_INTERVAL: Duration = Duration::from_secs(10);

/// The first wire version whose connector answers
/// `/live/mixingpal/get/set_identity`. Polled only once the handshake has
/// said so; see `poll_kind`.
const SET_IDENTITY_WIRE_VERSION: i64 = 12;

const DETAIL_CLIP_WIRE_VERSION: i64 = 17;

/// Same window `RequestTable::expire` uses to free a single-flight slot.
/// Reused here so `inflight_track_data`/`inflight_mixer_data` (below) can
/// never outlive the request they describe -- see
/// `clear_stale_inflight`'s doc comment for why a stranded range would
/// otherwise misattribute a later, differently-ranged reply.
const UNKEYED_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

/// Cached as replies to `/live/song/get/{num_tracks,num_scenes}` arrive
/// through the normal receive-loop observation path. `track_chunks` needs
/// the real counts, and parsing a `track_data` reply requires them anyway
/// since its clip segments are positional -- so chunked polling is skipped
/// until both are known rather than guessed.
///
/// `inflight_track_data`/`inflight_mixer_data` record the `(min, max)`
/// track range the poll loop just sent a request for, at the moment it
/// sends it. Both replies are `KeyArity::Unkeyed` -- they echo no range --
/// so this is the only place that knowledge exists once the request is on
/// the wire; the receive loop reads and clears the matching field when the
/// reply arrives, and `clear_stale_inflight` clears it if the reply never
/// does. The paired `_sent_at` fields exist only to drive that timeout and
/// are not part of the brief's stated field set.
#[derive(Default)]
struct TrackCounts {
    num_tracks: Option<usize>,
    num_scenes: Option<usize>,
    /// The last wire-version reply, so the poll loop, which cannot see the
    /// mirror, can hold back an address a stale connector does not know.
    script_version: Option<i64>,
    inflight_track_data: Option<(u32, u32)>,
    inflight_mixer_data: Option<(u32, u32)>,
    track_data_sent_at: Option<Instant>,
    mixer_data_sent_at: Option<Instant>,
}

/// Clears a stranded `inflight_track_data`/`inflight_mixer_data` range once
/// its request is older than `UNKEYED_REQUEST_TIMEOUT` -- the same window
/// `RequestTable::expire` uses to free the matching single-flight slot.
/// Without this, a reply that's lost in transit would leave the old range
/// sitting in `TrackCounts` forever (or until happenstance overwrites it
/// with the next successful send), so a later stray or zombie packet at the
/// same address could be decoded under a range nothing actually confirmed.
/// Called once per poll tick, alongside `RequestTable::expire`.
fn clear_stale_inflight(counts: &Mutex<TrackCounts>, now: Instant) {
    if let Ok(mut c) = counts.lock() {
        if c.track_data_sent_at
            .is_some_and(|t| now.duration_since(t) > UNKEYED_REQUEST_TIMEOUT)
        {
            c.inflight_track_data = None;
            c.track_data_sent_at = None;
        }
        if c.mixer_data_sent_at
            .is_some_and(|t| now.duration_since(t) > UNKEYED_REQUEST_TIMEOUT)
        {
            c.inflight_mixer_data = None;
            c.mixer_data_sent_at = None;
        }
    }
}

/// Everything the receive loop does with one inbound datagram: observe it,
/// resolve any request it completes, cache the two keyless counters the
/// chunker needs, and decode the two bulk replies against the range the poll
/// loop recorded when it sent them.
///
/// A free function rather than the body of `setup()`'s spawn closure, which
/// is where this logic used to live and where no test could reach it. The
/// 2026-08-16 whole-branch review found a Critical bug in exactly this seam
/// (a rendered field nothing fetched) that thirteen task reviews missed,
/// because the only way to exercise the loop was to run the app.
fn handle_inbound(
    msg: &rosc::OscMessage,
    coalescer: &Mutex<Coalescer>,
    table: &Mutex<RequestTable>,
    counts: &Mutex<TrackCounts>,
) {
    // Addresses whose reply resolves its own request and is consumed
    // directly by whatever's awaiting it, but must never enter the
    // coalescer:
    //
    // - track_data and mixer_data are raw bulk arrays (up to ~1800 values)
    //   that get decoded into real per-track deltas below and observed
    //   THERE (via observe_delta) instead. Observing the raw reply here too
    //   would coalesce and retain the whole bulk array under its own
    //   request address forever -- re-sent in full on every webview reload
    //   via snapshot(), and never evicted, since evict_tracks_at_or_beyond
    //   only matches the decoded per-track addresses, not these.
    // - clip/get/notes, clip/get/num_notes and clip/get/length are
    //   LiveQuery-only round trips
    //   (get_clip_notes): the tool call awaiting the reply reads it
    //   straight off the request table's resolve, same as every other
    //   LiveQuery caller. A 450-note reply is ~2,250 JSON values; observing
    //   it here would retain it forever keyed on (track, clip), stream it
    //   to the frontend in a live://deltas batch, and replay it on every
    //   reload -- and unlike track_data/mixer_data it never evicts, since
    //   evict_tracks_at_or_beyond is only called with the track/mixer
    //   address lists. IMPORTANT 3, 2026-08-16 whole-branch review.
    // - clips/name and has_midi_input are get_clips's two reads. Smaller
    //   than a clip's notes, but the same case: keyed per track, so a
    //   whole-set call retains one entry per track holding that track's clip
    //   names, streams them to a webview that has no mapping for either
    //   address, and replays them on every reload.
    // - the device addresses are the same case again, for
    //   get_device_chains, get_device_params and get_rack_contents. The
    //   spec says "no mirror storage for chains" outright, and a parameter
    //   page is keyed on (track, path, start), so one call on a
    //   300-parameter device would leave four-plus retained entries holding
    //   up to 512 strings for the rest of the session -- never evicted, for
    //   the same reason clip notes never were.
    // - arrangement is get_arrangement's paged read of one track's timeline,
    //   keyed on (track, start): the same case as the parameter page, one
    //   retained entry per page rather than per track.
    // - the arrangement/identity and arrangement_clip addresses are
    //   get_arrangement_notes's reads, keyed on (track, index) or (track,
    //   index, window) -- the same case as clip/get/notes and friends, for
    //   a clip on the timeline instead of in a session slot.
    let is_resolve_only = matches!(
        msg.addr.as_str(),
        "/live/song/get/track_data"
            | "/live/track/get/mixer_data"
            | "/live/clip/get/notes"
            | "/live/clip/get/notes_window"
            | "/live/clip/get/num_notes"
            | "/live/clip/get/length"
            | "/live/track/get/clips/name"
            | "/live/track/get/has_midi_input"
            | "/live/track/get/devices/name"
            | "/live/track/get/devices/can_have_chains"
            | "/live/mixingpal/get/device/identity"
            | "/live/device/get/parameters/name_range"
            | "/live/device/get/parameters/value_string_range"
            | "/live/mixingpal/get/rack/chains"
            | "/live/mixingpal/get/arrangement"
            | "/live/mixingpal/get/arrangement/identity"
            | "/live/arrangement_clip/get/length"
            | "/live/arrangement_clip/get/num_notes"
            | "/live/arrangement_clip/get/notes_window"
            | "/live/mixingpal/get/session/clips"
            | "/live/mixingpal/get/session/fingerprint"
            | "/live/mixingpal/get/device_chain"
            | "/live/mixingpal/get/device_chain/fingerprint"
            | "/live/mixingpal/get/rack/chains_range"
            | "/live/mixingpal/get/rack/fingerprint"
            | "/live/mixingpal/get/arrangement/fingerprint"
            | "/live/mixingpal/get/clip/loop_region"
            | "/live/device/get/parameters/automation_state_range"
            | "/live/return/get/num_returns"
            | "/live/mixingpal/get/track_mixer"
            | "/live/mixingpal/get/return_mixer"
            | "/live/mixingpal/get/master_mixer"
            | "/live/mixingpal/get/sample"
            | "/live/mixingpal/get/sample/frames"
    );
    if !is_resolve_only {
        if let Ok(mut c) = coalescer.lock() {
            c.observe(msg);
        }
    }
    // Every inbound packet is an observation first
    // and a promise resolution second (see
    // `RequestTable::resolve`'s doc comment).
    // Resolving here -- rather than leaving a
    // single-flight slot to clear only via
    // `expire`'s 2s timeout -- is what makes the
    // rates in `PollKind::interval` the rates that
    // actually go out on the wire.
    if let Ok(mut t) = table.lock() {
        t.resolve(msg);
    }
    // The poll loop needs the real track and scene
    // counts to chunk `track_data` correctly. Cache
    // them here, through the same observation path
    // everything else already flows through,
    // instead of adding a second call site that
    // waits on its own reply.
    match (msg.addr.as_str(), msg.args.first()) {
        ("/live/song/get/num_tracks", Some(OscType::Int(n))) => {
            let new_count = (*n).max(0) as usize;
            let shrank = match counts.lock() {
                Ok(mut c) => {
                    let shrank = c
                        .num_tracks
                        .is_some_and(|old| new_count < old);
                    c.num_tracks = Some(new_count);
                    shrank
                }
                Err(_) => false,
            };
            // A shrink means at least one track was
            // deleted in Live. There is no "track
            // removed" message -- only a smaller
            // count on the next poll -- so this is
            // the only signal that stale retained
            // entries (see
            // `Coalescer::evict_tracks_at_or_beyond`)
            // need sweeping before a reload's
            // `snapshot()` can resurrect them as
            // phantom rows.
            if shrank {
                if let Ok(mut c) = coalescer.lock() {
                    let addrs: Vec<&str> = TRACK_DATA_ADDRS
                        .iter()
                        .chain(MIXER_ADDRS.iter())
                        .copied()
                        .collect();
                    c.evict_tracks_at_or_beyond(
                        &addrs,
                        new_count as u32,
                    );
                }
            }
        }
        ("/live/song/get/num_scenes", Some(OscType::Int(n))) => {
            if let Ok(mut c) = counts.lock() {
                c.num_scenes = Some((*n).max(0) as usize);
            }
        }
        ("/live/mixingpal/get/version", Some(OscType::Int(v))) => {
            if let Ok(mut c) = counts.lock() {
                c.script_version = Some(i64::from(*v));
            }
        }
        _ => {}
    }

    // track_data and mixer_data are both
    // `KeyArity::Unkeyed` -- the reply echoes no
    // range -- so attributing this one to a track
    // range means reading (and clearing) whatever
    // range the poll loop most recently recorded
    // for this address in `TrackCounts`. A `None`
    // here means no range is known for this reply
    // (never sent one, or `clear_stale_inflight`
    // already reclaimed it): decoding would have to
    // guess the range, which is exactly the
    // plausible-wrong-data this design avoids, so
    // it's dropped instead.
    match msg.addr.as_str() {
        "/live/song/get/track_data" => {
            let range = match counts.lock() {
                Ok(mut c) => c.inflight_track_data.take(),
                Err(_) => None,
            };
            match range {
                Some(range) => {
                    let deltas = decode_track_data(range, &msg.args);
                    if let Ok(mut c) = coalescer.lock() {
                        for delta in deltas {
                            c.observe_delta(delta);
                        }
                    }
                }
                None => eprintln!(
                    "track_data reply arrived with no in-flight \
                     range recorded; dropping"
                ),
            }
        }
        "/live/track/get/mixer_data" => {
            let range = match counts.lock() {
                Ok(mut c) => c.inflight_mixer_data.take(),
                Err(_) => None,
            };
            match range {
                Some(range) => {
                    let deltas = decode_mixer_data(range, &msg.args);
                    if let Ok(mut c) = coalescer.lock() {
                        for delta in deltas {
                            c.observe_delta(delta);
                        }
                    }
                }
                None => eprintln!(
                    "mixer_data reply arrived with no in-flight \
                     range recorded; dropping"
                ),
            }
        }
        _ => {}
    }
}

/// Returns every retained value (see `Coalescer::snapshot`) so a webview
/// that just mounted -- or just reloaded -- can catch up on state that
/// already arrived and was drained by the emit loop before its listener
/// existed. This is what makes a reload "cost a resnapshot and nothing
/// more": the subscriptions live in Rust and never resend on their own, so
/// without this the frontend would see only values that change *after* it
/// starts listening, and a set left at its defaults would show nothing.
#[tauri::command]
fn snapshot(state: tauri::State<Arc<Mutex<Coalescer>>>) -> Vec<Delta> {
    match state.lock() {
        Ok(c) => c.snapshot(),
        Err(_) => Vec::new(),
    }
}

/// Reported via the `connection_status` command so `Connection.tsx` can
/// tell a port conflict (the socket never bound, so the receive and poll
/// loops never started) apart from "bound but Live hasn't sent anything
/// yet" -- the latter is already covered by the existing `lastSeen`
/// staleness check, which is driven by actual deltas.
///
/// Fix for F3 (2026-08-16 whole-branch review): before this existed, a bind
/// failure only printed to stderr and left the window showing the
/// "not connected to Live" banner -- a confidently wrong diagnosis when the
/// real cause is a leftover probe script or a second copy of the app
/// already holding the port.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum ConnectionStatus {
    /// The socket bound; the receive and poll loops are running normally.
    /// Whether Live itself is talking to it is a separate question, answered
    /// by the frontend's own `lastSeen` staleness check.
    Bound,
    /// `OscSocket::bind()` failed before the receive/poll loops could even
    /// start. `port` and `error` let the frontend name the exact port and
    /// show the OS's own reason (almost always "address in use").
    BindFailed { port: u16, error: String },
}

impl ConnectionStatus {
    fn bind_failed(port: u16, err: &std::io::Error) -> Self {
        ConnectionStatus::BindFailed { port, error: err.to_string() }
    }
}

#[tauri::command]
fn connection_status(state: tauri::State<Arc<Mutex<ConnectionStatus>>>) -> ConnectionStatus {
    match state.lock() {
        Ok(s) => s.clone(),
        // Poisoned only if some other code panicked while holding this
        // lock, which nothing here ever does while holding it; Bound is the
        // harmless default either way -- the frontend's lastSeen staleness
        // check still catches real silence.
        Err(_) => ConnectionStatus::Bound,
    }
}

/// The webview names a tool and passes arguments; it never supplies a tool
/// definition. See `tools::tool_schema`.
///
/// Records one `Tool` trace step -- name, args, and the full `ToolResult` --
/// after the call completes, so `missing_reason`/`fresh`/`fresh_as_of` are
/// visible in the trace pane exactly as the model saw them.
#[tauri::command]
async fn execute_tool(
    name: String,
    args: serde_json::Value,
    context: Option<serde_json::Value>,
    ctx: tauri::State<'_, ToolContext>,
    model_state: tauri::State<'_, Arc<ModelState>>,
    trace_state: tauri::State<'_, Arc<Mutex<Trace>>>,
) -> Result<ToolResult, String> {
    // Clone out of managed state so nothing borrowed from `State` is held
    // across the await.
    let ctx = ctx.inner().clone();
    let start = Instant::now();
    let result = tools::execute(&ctx, &name, &args).await;
    let duration_ms = start.elapsed().as_millis() as u64;

    // Locks taken only after the await above, one at a time, each released
    // before the next -- never held across an .await, never two at once.
    let redact_value = match model_state.settings.lock() {
        Ok(s) => s.base_url.clone(),
        // A poisoned settings lock is not this call's problem to fail over;
        // worst case the trace step goes unredacted for a base_url that
        // could not be read anyway.
        Err(_) => String::new(),
    };
    let result_json = serde_json::to_value(&result).unwrap_or(serde_json::Value::Null);
    if context.is_none() {
        if let Ok(mut t) = trace_state.lock() {
            t.push(TraceStep::tool(tools::now_millis(), name, args, result_json, duration_ms, &redact_value));
        }
    }

    Ok(result)
}

/// Everything the model commands need. The key is inside `Settings` and
/// never leaves this struct.
struct ModelState {
    settings: Mutex<Settings>,
    /// None until the producer chooses in setup; the prompt treats that as
    /// the default.
    experience: Mutex<Option<Experience>>,
    config_dir: PathBuf,
    client: reqwest::Client,
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The saved thread for a set, by its stored id and then by its path. None
/// when there is none, and the card starts that set's thread empty. An
/// error when the file could not be read, and the card keeps what it shows.
#[tauri::command]
fn load_thread(
    set_id: String,
    set_path: Option<String>,
    state: tauri::State<'_, Arc<ModelState>>,
) -> Result<Option<threads::Thread>, String> {
    threads::load(
        &state.config_dir.join(threads::THREADS_DIR),
        &set_id,
        set_path.as_deref(),
        unix_now(),
    )
    .map_err(|e| e.to_string())
}

#[tauri::command]
fn save_thread(
    set_id: String,
    set_path: Option<String>,
    exchanges: Vec<threads::Exchange>,
    goal: Option<String>,
    note: Vec<threads::Bullet>,
    next_bullet: u64,
    outcomes: Vec<threads::Outcome>,
    state: tauri::State<'_, Arc<ModelState>>,
) -> Result<(), String> {
    let thread = threads::Thread { exchanges, goal, saved_at: unix_now(), note, next_bullet, outcomes };
    threads::save(
        &state.config_dir.join(threads::THREADS_DIR),
        &set_id,
        set_path.as_deref(),
        &thread,
    )
    .map_err(|e| e.to_string())
}

#[tauri::command]
fn get_settings(state: tauri::State<'_, Arc<ModelState>>) -> SettingsView {
    match state.settings.lock() {
        Ok(s) => SettingsView::from(&*s),
        Err(_) => SettingsView::from(&Settings::default()),
    }
}

#[tauri::command]
fn get_experience(state: tauri::State<'_, Arc<ModelState>>) -> Option<Experience> {
    state.experience.lock().ok().and_then(|e| *e)
}

#[tauri::command]
fn set_experience(experience: Experience, state: tauri::State<'_, Arc<ModelState>>) -> Result<(), String> {
    settings::save_experience(&state.config_dir, experience)
        .map_err(|e| format!("could not save your choice: {e}"))?;
    if let Ok(mut stored) = state.experience.lock() {
        *stored = Some(experience);
    }
    Ok(())
}

fn current_experience(state: &ModelState) -> Experience {
    state.experience.lock().ok().and_then(|e| *e).unwrap_or_default()
}

/// Probes before persisting. A model that fails is refused with a message
/// naming it and showing what it returned instead -- see `model::probe`.
///
/// `api_key` empty (after trimming) means "keep the stored key", so the
/// settings pane can show a placeholder rather than the real key and still
/// let the producer change only the model. Trimmed, not just checked, so a
/// stray-whitespace paste can't silently overwrite a good stored key with
/// blanks.
#[tauri::command]
async fn save_settings(
    base_url: String,
    model_name: String,
    api_key: String,
    state: tauri::State<'_, Arc<ModelState>>,
) -> Result<SettingsView, String> {
    if !cfg!(feature = "direct-provider") {
        return Err("Provider settings require a direct-provider development build.".into());
    }
    save_settings_impl(base_url, model_name, api_key, state.inner().clone()).await
}

/// The body of `save_settings`, extracted so tests can drive the real
/// probe-before-persist path without going through a `#[tauri::command]`
/// (awkward to invoke directly from a unit test since it takes
/// `tauri::State`).
async fn save_settings_impl(
    base_url: String,
    model_name: String,
    api_key: String,
    state: Arc<ModelState>,
) -> Result<SettingsView, String> {
    let candidate = {
        let stored = state
            .settings
            .lock()
            .map_err(|_| "settings lock poisoned".to_string())?;
        let trimmed_key = api_key.trim();
        let trimmed_model = model_name.trim();
        Settings {
            base_url: base_url.trim().to_string(),
            model: if trimmed_model.is_empty() { DEFAULT_MODEL.to_string() } else { trimmed_model.to_string() },
            api_key: if trimmed_key.is_empty() { stored.api_key.clone() } else { trimmed_key.to_string() },
        }
    };

    model::probe(&state.client, &candidate)
        .await
        .map_err(|f| f.to_string())?;

    settings::save(&state.config_dir, &candidate).map_err(|e| format!("could not save settings: {e}"))?;
    let view = SettingsView::from(&candidate);
    if let Ok(mut s) = state.settings.lock() {
        *s = candidate;
    }
    Ok(view)
}

/// Records one `Model` trace step -- the exact body sent, the outcome
/// (success or error, unambiguous by tag), and the elapsed time.
///
/// The body is assembled via `model::build_body` rather than duplicated
/// here, so the trace can never show something other than what was really
/// sent -- see `model::build_body`'s doc comment.
#[tauri::command]
async fn model_complete(
    messages: Vec<ChatMessage>,
    turn_id: Option<uuid::Uuid>,
    request_id: Option<uuid::Uuid>,
    round: Option<u8>,
    capture_epoch: Option<u64>,
    state: tauri::State<'_, Arc<ModelState>>,
    proxy_state: tauri::State<'_, Arc<proxy::Proxy>>,
    trace_state: tauri::State<'_, Arc<Mutex<Trace>>>,
) -> Result<serde_json::Value, proxy::ProxyError> {
    if !cfg!(feature = "direct-provider") {
        let body = model::build_body(&Settings::default(), current_experience(&state), &messages)
            .map_err(|message| proxy::ProxyError { code: "invalid_request".into(), message })?;
        let required = || proxy::ProxyError { code: "invalid_request".into(), message: "A turn and request identifier are required.".into() };
        let owner = proxy_state.account_id().unwrap_or_default();
        let start = Instant::now();
        let result = proxy_state.complete(body.clone(), turn_id.ok_or_else(required)?, request_id.ok_or_else(required)?, round.ok_or_else(required)?, capture_epoch).await;
        let outcome = match &result {
            Ok(reply) => serde_json::json!({ "ok": { "text": reply["text"], "tool_calls": reply["tool_calls"] } }),
            Err(error) => serde_json::json!({ "error": error.message }),
        };
        if let Ok(mut trace) = trace_state.lock() {
            trace.push(TraceStep::model(tools::now_millis(), body, outcome, start.elapsed().as_millis() as u64, "").with_context(trace::TraceContext {
                account_id: owner, turn_id: turn_id.unwrap().to_string(), request_id: request_id.map(|id| id.to_string()),
                round: round.map(u64::from), tool_call_id: None,
            }));
        }
        return result;
    }
    let result = direct_complete(messages, state.inner().clone(), trace_state.inner().clone()).await
        .map_err(|message| proxy::ProxyError { code: "provider_failed".into(), message })?;
    Ok(serde_json::to_value(result).unwrap())
}

async fn direct_complete(
    messages: Vec<ChatMessage>,
    state: Arc<ModelState>,
    trace_state: Arc<Mutex<Trace>>,
) -> Result<Completion, String> {
    let settings = {
        let s = state
            .settings
            .lock()
            .map_err(|_| "settings lock poisoned".to_string())?;
        s.clone()
    };
    if settings.model.is_empty() || settings.api_key.is_empty() {
        return Err("No model is configured yet. Open Settings and choose a provider, model, and key.".to_string());
    }

    let body = model::build_body(&settings, current_experience(&state), &messages)?;
    let start = Instant::now();
    let result = model::complete_with_body(&state.client, &settings, body.clone()).await;
    let duration_ms = start.elapsed().as_millis() as u64;

    // Outcome is unambiguous by construction: a Completion under "ok" or an
    // error string under "error", never both.
    let outcome = match &result {
        Ok(completion) => serde_json::json!({ "ok": completion }),
        Err(err) => serde_json::json!({ "error": err }),
    };
    // Lock taken only after the await above, and released before this
    // function returns -- never held across an .await, never alongside the
    // settings lock above (already dropped by the time this runs).
    if let Ok(mut t) = trace_state.lock() {
        t.push(TraceStep::model(tools::now_millis(), body, outcome, duration_ms, &settings.base_url));
    }

    result
}

#[tauri::command]
async fn account_status(state: tauri::State<'_, Arc<proxy::Proxy>>) -> Result<serde_json::Value, proxy::ProxyError> {
    state.account().await
}

#[tauri::command]
async fn account_send_code(email: String, state: tauri::State<'_, Arc<proxy::Proxy>>) -> Result<(), proxy::ProxyError> {
    state.send_code(email).await
}

#[tauri::command]
async fn account_sign_in(email: String, code: String, state: tauri::State<'_, Arc<proxy::Proxy>>) -> Result<serde_json::Value, proxy::ProxyError> {
    state.sign_in(email, code).await
}

#[tauri::command]
async fn account_redeem(code: String, state: tauri::State<'_, Arc<proxy::Proxy>>) -> Result<serde_json::Value, proxy::ProxyError> {
    state.redeem(code).await
}

/// Only Stripe's own Checkout, Portal and hosted invoice pages open from a billing reply.
fn billing_url(value: &serde_json::Value) -> Result<String, proxy::ProxyError> {
    let unreadable = || proxy::ProxyError::new("invalid_response", "The billing link is not a Stripe page.");
    let url = reqwest::Url::parse(value["url"].as_str().unwrap_or_default()).map_err(|_| unreadable())?;
    if url.scheme() != "https" || !matches!(url.host_str(), Some("checkout.stripe.com" | "billing.stripe.com" | "invoice.stripe.com")) {
        return Err(unreadable());
    }
    Ok(url.into())
}

/// Validates the reply's URL and opens it with `program`. A failed launch is a failure.
fn open_billing_page(reply: &serde_json::Value, program: &str) -> Result<serde_json::Value, proxy::ProxyError> {
    let url = billing_url(reply)?;
    let opened = std::process::Command::new(program).arg(&url).status().map(|status| status.success()).unwrap_or(false);
    if !opened { return Err(proxy::ProxyError::new("open_failed", "The browser could not be opened.")); }
    Ok(serde_json::json!({ "opened": true }))
}

/// A `url` with no `access` is a Stripe invoice page to open. Anything else is the account view.
fn billing_reply(reply: serde_json::Value, program: &str) -> Result<serde_json::Value, proxy::ProxyError> {
    if reply.get("url").is_some() && reply.get("access").is_none() { open_billing_page(&reply, program) } else { Ok(reply) }
}

#[tauri::command]
async fn account_billing(action: String, plan: Option<String>, state: tauri::State<'_, Arc<proxy::Proxy>>) -> Result<serde_json::Value, proxy::ProxyError> {
    match action.as_str() {
        "checkout" | "portal" => open_billing_page(&state.billing(&action, plan.as_deref()).await?, "/usr/bin/open"),
        "start-now" | "upgrade" => billing_reply(state.billing(&action, None).await?, "/usr/bin/open"),
        _ => Err(proxy::ProxyError::new("invalid_request", "Unknown billing action.")),
    }
}

#[tauri::command]
async fn account_sign_out(state: tauri::State<'_, Arc<proxy::Proxy>>, trace_state: tauri::State<'_, Arc<Mutex<Trace>>>) -> Result<(), proxy::ProxyError> {
    state.sign_out().await?;
    if let Ok(mut trace) = trace_state.lock() { trace.clear(); }
    Ok(())
}

/// The sign-in and plan screens link to these pages and to the support address; nothing else opens from a page name.
fn page_url(page: &str) -> Option<&'static str> {
    match page {
        "terms" => Some("https://mixingpal.com/terms/"),
        "privacy" => Some("https://mixingpal.com/privacy/"),
        "support" => Some("mailto:hello@mixingpal.com"),
        _ => None,
    }
}

#[tauri::command]
fn open_page(page: String) -> Result<(), proxy::ProxyError> {
    let url = page_url(&page).ok_or_else(|| proxy::ProxyError::new("invalid_request", "Unknown page."))?;
    let opened = std::process::Command::new("/usr/bin/open").arg(url).status().map(|status| status.success()).unwrap_or(false);
    if opened { Ok(()) } else { Err(proxy::ProxyError::new("open_failed", "The browser could not be opened.")) }
}

#[tauri::command]
async fn account_accept_terms(state: tauri::State<'_, Arc<proxy::Proxy>>) -> Result<serde_json::Value, proxy::ProxyError> {
    state.accept_terms().await
}

#[tauri::command]
async fn account_consent(enabled: bool, state: tauri::State<'_, Arc<proxy::Proxy>>) -> Result<serde_json::Value, proxy::ProxyError> {
    state.consent(enabled).await
}

#[tauri::command]
async fn account_delete(state: tauri::State<'_, Arc<proxy::Proxy>>, trace_state: tauri::State<'_, Arc<Mutex<Trace>>>) -> Result<(), proxy::ProxyError> {
    state.delete_account().await?;
    if let Ok(mut trace) = trace_state.lock() { trace.clear(); }
    Ok(())
}

#[tauri::command]
async fn turn_event(turn_id: uuid::Uuid, event: serde_json::Value, state: tauri::State<'_, Arc<proxy::Proxy>>,
    trace_state: tauri::State<'_, Arc<Mutex<Trace>>>) -> Result<(), proxy::ProxyError> {
    if event["kind"] == "tool" {
        let data = &event["data"];
        let step = TraceStep::tool(event["at"].as_u64().unwrap_or_else(tools::now_millis),
            data["name"].as_str().unwrap_or("unknown").into(),
            serde_json::from_str(data["arguments"].as_str().unwrap_or("")).unwrap_or(data["arguments"].clone()),
            data["result"].clone(), data["duration_ms"].as_u64().unwrap_or(0), "")
            .with_context(trace::TraceContext { account_id: state.account_id().unwrap_or_default(),
                turn_id: turn_id.to_string(), request_id: data["request_id"].as_str().map(str::to_owned),
                round: data["round"].as_u64(), tool_call_id: data["tool_call_id"].as_str().map(str::to_owned) });
        if let Ok(mut trace) = trace_state.lock() { trace.push(step); }
    }
    state.event(turn_id, event).await
}

#[tauri::command]
async fn turn_feedback(turn_id: uuid::Uuid, feedback: serde_json::Value, state: tauri::State<'_, Arc<proxy::Proxy>>) -> Result<serde_json::Value, proxy::ProxyError> {
    state.feedback(turn_id, feedback).await
}

#[tauri::command]
async fn account_delete_shared(state: tauri::State<'_, Arc<proxy::Proxy>>) -> Result<(), proxy::ProxyError> {
    state.delete_shared().await
}

fn report_connection(ctx: &ToolContext) -> (Option<u64>, bool) {
    let retained = ctx.coalescer.lock().ok().and_then(|c| c.lookup("/live/mixingpal/get/version", &[]));
    let version = retained.as_ref().and_then(|r| r.args.first()).and_then(|v| v.as_u64());
    let connected = retained.is_some_and(|r| r.observed_at.elapsed() < Duration::from_secs(15));
    (version, connected)
}

#[tauri::command]
fn incident_snapshot(exchange: Option<threads::Exchange>, ctx: tauri::State<'_, ToolContext>,
    state: tauri::State<'_, Arc<proxy::Proxy>>, trace_state: tauri::State<'_, Arc<Mutex<Trace>>>) -> Result<serde_json::Value, String> {
    let account = state.account_id().ok_or("Sign in to report a problem.")?;
    let (version, connected) = report_connection(&ctx);
    let trace = trace_state.lock().map_err(|_| "The local trace is unavailable.")?;
    Ok(reports::incident_snapshot(&trace, &account, exchange.as_ref(),
        Some(serde_json::json!({"connected": connected, "wire_version": version}))))
}

#[tauri::command]
async fn report_submit(input: reports::ReportInput, ctx: tauri::State<'_, ToolContext>, state: tauri::State<'_, Arc<proxy::Proxy>>,
    trace_state: tauri::State<'_, Arc<Mutex<Trace>>>) -> Result<reports::ReportReceipt, proxy::ProxyError> {
    let owner = state.account_id().ok_or_else(|| proxy::ProxyError::new("sign_in_required", "Sign in to report a problem."))?;
    let (version, connected) = report_connection(&ctx);
    let payload = {
        let trace = trace_state.lock().map_err(|_| proxy::ProxyError::new("trace_unavailable", "The local trace is unavailable."))?;
        reports::build_payload(&input, &owner, &trace, version, connected)?
    };
    let receipt = state.queue_report(&owner, payload).await?;
    state.flush_reports().await?;
    state.list_reports().await?.into_iter().find(|r| r.id == receipt.id)
        .ok_or_else(|| proxy::ProxyError::new("account_changed", "Your account changed while sending the report."))
}

#[tauri::command]
async fn report_list(state: tauri::State<'_, Arc<proxy::Proxy>>) -> Result<Vec<reports::ReportReceipt>, proxy::ProxyError> {
    state.list_reports().await
}

#[tauri::command]
async fn report_delete(id: uuid::Uuid, state: tauri::State<'_, Arc<proxy::Proxy>>) -> Result<(), proxy::ProxyError> {
    state.delete_report(id).await?;
    state.flush_reports().await
}

/// Every recorded step, oldest first -- see `trace.rs`'s module doc for why
/// this exists.
#[tauri::command]
fn trace(state: tauri::State<Arc<Mutex<Trace>>>) -> Vec<TraceStep> {
    match state.lock() {
        Ok(t) => t.steps(),
        Err(_) => Vec::new(),
    }
}

#[tauri::command]
fn clear_trace(state: tauri::State<Arc<Mutex<Trace>>>) {
    if let Ok(mut t) = state.lock() {
        t.clear();
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
/// The macOS app menu with one addition: Settings…, ⌘, which opens the
/// pane of model-calling fields that used to hide behind "What I can see".
/// Those fields are not part of anyone's day, so they live where every Mac
/// app keeps its preferences and nowhere on the card. The default menu is
/// kept whole: it carries the Edit menu, without which ⌘C and ⌘V do
/// nothing in a text field.
const SETTINGS_MENU_ID: &str = "settings";
/// Emitted to the window when the producer picks Settings…; App opens the pane.
const SETTINGS_EVENT: &str = "menu://settings";

fn install_menu(app: &tauri::AppHandle) -> tauri::Result<()> {
    use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
    let menu = Menu::default(app)?;
    let settings = MenuItem::with_id(app, SETTINGS_MENU_ID, "Settings…", true, Some("CmdOrCtrl+,"))?;
    // The first submenu is the app's own: About, a separator, then Services
    // and the rest. Settings goes under About, where macOS puts it.
    if let Some(app_menu) = menu.items()?.first().and_then(|i| i.as_submenu().cloned()) {
        app_menu.insert(&settings, 2)?;
        app_menu.insert(&PredefinedMenuItem::separator(app)?, 3)?;
    }
    app.set_menu(menu)?;
    app.on_menu_event(|app, event| {
        if event.id().as_ref() == SETTINGS_MENU_ID {
            if let Err(e) = app.emit(SETTINGS_EVENT, ()) {
                eprintln!("menu: could not announce Settings ({e})");
            }
        }
    });
    Ok(())
}

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .invoke_handler(tauri::generate_handler![
            updates::check_update,
            updates::download_update,
            updates::install_update,
            updates::set_update_channel,
            snapshot,
            connection_status,
            execute_tool,
            get_settings,
            save_settings,
            get_experience,
            set_experience,
            load_thread,
            save_thread,
            model_complete,
            account_status,
            account_send_code,
            account_sign_in,
            account_redeem,
            account_billing,
            account_sign_out,
            account_consent,
            account_accept_terms,
            open_page,
            account_delete,
            turn_event,
            turn_feedback,
            account_delete_shared,
            trace,
            clear_trace,
            incident_snapshot,
            report_submit,
            report_list,
            report_delete,
            window::set_window_mode,
            install::connector_status,
            install::install_connector,
            install::live_is_running
        ])
        .setup(|app| {
            app.manage(updates::Updates::load(app.path().app_config_dir()?));
            let handle = app.handle().clone();
            install_menu(&handle)?;
            let coalescer = Arc::new(Mutex::new(Coalescer::new()));
            // Managed state so the `snapshot` command can reach the same
            // coalescer the receive loop feeds.
            app.manage(coalescer.clone());
            let counts = Arc::new(Mutex::new(TrackCounts::default()));
            // Shared with the receive loop so a reply can actually clear
            // its own single-flight slot instead of every address's rate
            // being an accidental function of `expire`'s timeout. See the
            // resolve() call in the receive loop below.
            let table = Arc::new(Mutex::new(RequestTable::new()));

            // Managed before the bind attempt below so `connection_status`
            // is answerable regardless of how that attempt turns out.
            let connection_status = Arc::new(Mutex::new(ConnectionStatus::Bound));
            app.manage(connection_status.clone());

            // Managed before the bind attempt for the same reason
            // connection_status is: a failed bind must leave the tool
            // command answerable, reporting "not_connected" rather than
            // failing with "state not managed".
            let live_query: Arc<Mutex<Option<Arc<LiveQuery>>>> = Arc::new(Mutex::new(None));
            app.manage(ToolContext {
                coalescer: coalescer.clone(),
                query: live_query.clone(),
            });

            // Managed before the bind attempt for the same reason: a failed
            // socket must not take tracing down with it, and the trace pane
            // should be able to show that model calls still work even when
            // Live isn't reachable.
            app.manage(Arc::new(Mutex::new(Trace::new())));

            // The config dir is where the API key lives. Managed before the
            // bind attempt for the same reason everything else here is: a
            // failed socket must not take the chat pane down with it.
            let config_dir = app.path().app_config_dir().unwrap_or_else(|_| PathBuf::from("."));
            let proxy = Arc::new(proxy::Proxy::new(&config_dir));
            app.manage(proxy.clone());
            tauri::async_runtime::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    if let Err(e) = proxy.flush_reports().await {
                        eprintln!("pilot: pending reports were not sent ({})", e.code);
                    }
                    if let Err(e) = proxy.flush().await {
                        eprintln!("pilot: pending events were not sent ({})", e.code);
                    }
                }
            });
            // Threads nobody has opened in thirty days go at startup, once.
            match threads::prune(&config_dir.join(threads::THREADS_DIR), unix_now()) {
                Ok(0) => {}
                Ok(n) => eprintln!("threads: dropped {n} not opened in thirty days"),
                Err(e) => eprintln!("threads: prune failed: {e}"),
            }
            app.manage(Arc::new(ModelState {
                settings: Mutex::new(settings::load(&config_dir)),
                experience: Mutex::new(settings::load_experience(&config_dir)),
                config_dir,
                // Bounded, so a router that accepts a request and never
                // answers becomes a provider error instead of a chat pane
                // stuck thinking. The numbers live beside the message that
                // quotes them: see model::MODEL_TIMEOUT.
                client: reqwest::Client::builder()
                    .connect_timeout(model::MODEL_CONNECT_TIMEOUT)
                    .timeout(model::MODEL_TIMEOUT)
                    .build()
                    .expect("the built-in HTTP client configuration is valid"),
            }));

            // Bound synchronously, via the background tokio runtime Tauri
            // already manages, so the same Arc<OscSocket> can be handed to
            // both the receive loop and the poll loop from the start. This
            // call runs on the platform event-loop thread (setup's caller),
            // not inside that runtime's own worker pool, so blocking here
            // is safe -- it is not a nested block_on.
            let socket = match tauri::async_runtime::block_on(OscSocket::bind()) {
                Ok(s) => Arc::new(s),
                Err(e) => {
                    eprintln!("failed to bind OSC socket: {e}");
                    if let Ok(mut s) = connection_status.lock() {
                        *s = ConnectionStatus::bind_failed(osc::socket::CLIENT_PORT, &e);
                    }
                    return Ok(());
                }
            };

            if let Ok(mut q) = live_query.lock() {
                *q = Some(Arc::new(LiveQuery::new(socket.clone(), table.clone())));
            }

            // Sole reader: this loop is the only caller of `recv()` on
            // this socket for the lifetime of the app. Do not add a second
            // `recv()` caller — see `OscSocket::recv`'s doc comment for why
            // that hangs indefinitely. The poll loop below only ever calls
            // `send()`, which is safe from multiple `Arc` holders.
            let recv_socket = socket.clone();
            let recv_coalescer = coalescer.clone();
            let recv_counts = counts.clone();
            let recv_table = table.clone();
            tauri::async_runtime::spawn(async move {
                for addr in SINGLETON_SUBSCRIPTIONS {
                    let _ = recv_socket.send(addr, vec![]).await;
                }
                loop {
                    match recv_socket.recv().await {
                        Ok(msg) => handle_inbound(&msg, &recv_coalescer, &recv_table, &recv_counts),
                        Err(e) => {
                            eprintln!("osc recv error: {e}");
                            // "Live isn't running" (connection refused on
                            // every recv) is the normal startup state, not a
                            // rare fault, and this loop has no other
                            // throttle -- without a backoff, a persistent
                            // immediate error spins the receive task at
                            // 100% CPU in an app that's always-on-top and
                            // typically left running for a whole session.
                            tokio::time::sleep(Duration::from_millis(500)).await;
                        }
                    }
                }
            });

            // Emit loop: one batch every 250 ms.
            tauri::async_runtime::spawn(async move {
                let mut ticker = tokio::time::interval(Duration::from_millis(250));
                loop {
                    ticker.tick().await;
                    let batch = match coalescer.lock() {
                        Ok(mut c) => c.drain(),
                        Err(_) => continue,
                    };
                    if !batch.is_empty() {
                        let _ = handle.emit("live://deltas", batch);
                    }
                }
            });

            // Poll loop: drives every indexed address that cannot be safely
            // subscribed (see `SINGLETON_SUBSCRIPTIONS`'s doc comment) by
            // asking for it on a fixed schedule instead.
            let poll_socket = socket.clone();
            let poll_counts = counts.clone();
            let poll_table = table.clone();
            tauri::async_runtime::spawn(async move {
                let mut schedule = PollSchedule::new(Instant::now());
                let mut ticker = tokio::time::interval(Duration::from_millis(250));
                let mut track_data_queue: VecDeque<(usize, usize)> = VecDeque::new();
                // The (num_tracks, num_scenes) the queue above was built
                // against, so a topology change can invalidate a
                // mid-sweep queue instead of finishing a sweep that's
                // already stale.
                let mut queue_built_for: Option<(usize, usize)> = None;
                let mut mixer_queue: VecDeque<(usize, usize)> = VecDeque::new();
                // The num_tracks the queue above was built against, mirroring
                // queue_built_for's role for track_data_queue.
                let mut mixer_built_for: Option<usize> = None;

                // `PollSchedule::new` seeds every kind's last-run to `now`,
                // so nothing would be due for a full interval — up to 2s of
                // empty state right after connect. Force one immediate pass
                // over every kind so the first snapshot starts filling in
                // right away; `schedule.mark` below then puts each kind
                // back on its normal cadence.
                let start = Instant::now();
                // The receive loop already sent SINGLETON_SUBSCRIPTIONS
                // once before this loop starts; the periodic resend below
                // starts counting from here.
                let mut last_resubscribe = start;
                for kind in PollKind::all() {
                    poll_kind(
                        kind,
                        start,
                        &poll_table,
                        &poll_socket,
                        &poll_counts,
                        &mut track_data_queue,
                        &mut queue_built_for,
                        &mut mixer_queue,
                        &mut mixer_built_for,
                    )
                    .await;
                    schedule.mark(kind, start);
                }

                loop {
                    ticker.tick().await;
                    let now = Instant::now();

                    // Free slots BEFORE anything else can claim them this
                    // tick, so a request whose window just elapsed is
                    // retryable on this very tick rather than the next one.
                    match poll_table.lock() {
                        Ok(mut t) => {
                            t.expire(now, UNKEYED_REQUEST_TIMEOUT);
                        }
                        Err(_) => {
                            eprintln!(
                                "osc request table lock poisoned; cannot expire stale requests"
                            );
                        }
                    }
                    // Same reasoning, for the in-flight ranges `TrackCounts`
                    // tracks alongside the request table's own slots -- see
                    // `clear_stale_inflight`'s doc comment.
                    clear_stale_inflight(&poll_counts, now);

                    // Unconditional, not silence-gated -- see
                    // SUBSCRIPTION_RESEND_INTERVAL's doc comment for why a
                    // set load in Live leaves subscriptions dead while
                    // traffic (track_data, mixer_data, meters) keeps
                    // flowing, so absence of traffic can't be trusted as
                    // the signal to resubscribe on.
                    maybe_resubscribe(&poll_socket, now, &mut last_resubscribe).await;

                    // Retry work a previous tick left Deferred (a
                    // single-flight address still had another request
                    // outstanding) before considering what's newly due.
                    // Dropping this, the way `if let Registration::New(_)
                    // = ...` alone would, silently loses track_data chunks
                    // 2..n and any deferred mixer_data poll forever.
                    drain_track_data_queue(
                        &poll_table,
                        &poll_socket,
                        &poll_counts,
                        &mut track_data_queue,
                        now,
                    )
                    .await;
                    drain_mixer_data_queue(
                        &poll_table,
                        &poll_socket,
                        &poll_counts,
                        &mut mixer_queue,
                        now,
                    )
                    .await;

                    for kind in schedule.due(now) {
                        poll_kind(
                            kind,
                            now,
                            &poll_table,
                            &poll_socket,
                            &poll_counts,
                            &mut track_data_queue,
                            &mut queue_built_for,
                            &mut mixer_queue,
                            &mut mixer_built_for,
                        )
                        .await;
                        schedule.mark(kind, now);
                    }
                }
            });

            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

/// Resends every `SINGLETON_SUBSCRIPTIONS` address once
/// `SUBSCRIPTION_RESEND_INTERVAL` has elapsed since the last resend, and
/// advances `last_resubscribe`. Unconditional: see
/// `SUBSCRIPTION_RESEND_INTERVAL`'s doc comment for why gating this on
/// recent silence would miss the case where Live loads a different project
/// and keeps producing traffic on every polled address while the
/// subscriptions themselves are dead.
async fn maybe_resubscribe(poll_socket: &OscSocket, now: Instant, last_resubscribe: &mut Instant) {
    if now.duration_since(*last_resubscribe) < SUBSCRIPTION_RESEND_INTERVAL {
        return;
    }
    for addr in SINGLETON_SUBSCRIPTIONS {
        let _ = poll_socket.send(addr, vec![]).await;
    }
    *last_resubscribe = now;
}

/// Executes one `PollKind`'s share of work for a single pass, whether that
/// pass is the forced immediate one at connect or a normal scheduled tick.
#[allow(clippy::too_many_arguments)]
async fn poll_kind(
    kind: PollKind,
    now: Instant,
    table: &Mutex<RequestTable>,
    poll_socket: &OscSocket,
    counts: &Mutex<TrackCounts>,
    track_data_queue: &mut VecDeque<(usize, usize)>,
    queue_built_for: &mut Option<(usize, usize)>,
    mixer_queue: &mut VecDeque<(usize, usize)>,
    mixer_built_for: &mut Option<usize>,
) {
    match kind {
        PollKind::TrackState => {
            // Both keyless (`KeyArity::None`), so these never Defer — they
            // settle as New or Joined every time.
            for addr in ["/live/song/get/num_tracks", "/live/song/get/num_scenes"] {
                register_and_send(table, poll_socket, now, addr, vec![]).await;
            }

            let (num_tracks, num_scenes) = match counts.lock() {
                Ok(c) => (c.num_tracks, c.num_scenes),
                Err(_) => (None, None),
            };
            // track_chunks needs the real counts; skip the chunked poll
            // until both are known. Self-correcting: the requests above
            // populate them within a poll or two of connecting.
            if let (Some(num_tracks), Some(num_scenes)) = (num_tracks, num_scenes) {
                let current = (num_tracks, num_scenes);
                if *queue_built_for != Some(current) || track_data_queue.is_empty() {
                    // Either the first time both counts are known, or the
                    // counts changed since the queue was built (a track
                    // was added/removed mid-sweep), or a prior sweep fully
                    // drained -- track names/mute/solo refresh every 2s per
                    // the spec's poll table, so an unchanged-but-empty
                    // queue must still be rebuilt every tick, not just the
                    // first time counts become known. Regression for F1
                    // (2026-08-16 whole-branch review): the old condition
                    // only checked for a counts change, so once the single
                    // sweep for a session drained, nothing was ever queued
                    // again and track_data was sent exactly once total.
                    //
                    // Either way, whatever is still queued was built
                    // against stale counts and would request wrong ranges,
                    // so restart the sweep instead of draining the stale
                    // one out first.
                    track_data_queue.clear();
                    let string_props = TRACK_DATA_PROPERTIES
                        .iter()
                        .filter(|p| p.ends_with(".name"))
                        .count();
                    let scalar_props = TRACK_DATA_PROPERTIES.len() - string_props;
                    track_data_queue.extend(track_data_chunks(
                        num_tracks,
                        num_scenes,
                        scalar_props,
                        string_props,
                        // TRACK_DATA_PROPERTIES is all track.*, no clip.*
                        // properties -- see track_chunks' doc comment for
                        // why that term must stay 0 here.
                        0,
                    ));
                    *queue_built_for = Some(current);
                }
                drain_track_data_queue(table, poll_socket, counts, track_data_queue, now).await;
            }
        }
        PollKind::Faders => {
            let num_tracks = match counts.lock() {
                Ok(c) => c.num_tracks,
                Err(_) => None,
            };
            // Nothing goes out until num_tracks is known: a chunked sweep
            // needs a real count. That costs one poll interval on connect
            // and saves a round trip whose reply could only be discarded.
            if let Some(n) = num_tracks {
                // `|| is_empty()` for the same reason TrackState has it (F1,
                // 2026-08-16 whole-branch review): a sweep that drains must
                // be rebuilt on the next tick, or faders freeze after one
                // pass while everything else keeps updating.
                if *mixer_built_for != Some(n) || mixer_queue.is_empty() {
                    mixer_queue.clear();
                    mixer_queue.extend(mixer_chunks(n));
                    *mixer_built_for = Some(n);
                }
                drain_mixer_data_queue(table, poll_socket, counts, mixer_queue, now).await;
            }
        }
        PollKind::Selection => {
            for addr in [
                "/live/view/get/selected_clip",
                "/live/view/get/selected_device",
            ] {
                register_and_send(table, poll_socket, now, addr, vec![]).await;
            }
            let version = counts.lock().ok().and_then(|c| c.script_version);
            if version.is_some_and(|v| v >= DETAIL_CLIP_WIRE_VERSION) {
                for addr in [
                    "/live/mixingpal/get/detail_clip",
                    "/live/mixingpal/get/detail_device",
                ] {
                    register_and_send(table, poll_socket, now, addr, vec![]).await;
                }
            }
        }
        PollKind::Meters => {
            register_and_send(
                table,
                poll_socket,
                now,
                "/live/master/get/output_meter_level",
                vec![],
            )
            .await;
        }
        PollKind::FocusedNotes => {
            // Left unwired: a later plan owns the focused-clip digest and
            // calls `NoteTracker` directly.
        }
        PollKind::ScriptVersion => {
            register_and_send(
                table,
                poll_socket,
                now,
                "/live/mixingpal/get/version",
                vec![],
            )
            .await;
        }
        PollKind::CuePoints => {
            register_and_send(table, poll_socket, now, "/live/mixingpal/get/cue_points", vec![])
                .await;
        }
        PollKind::SetIdentity => {
            // Gated on the handshake: a connector older than 12 does not
            // know this address, logs it at ERROR, and forwards the error
            // to the app once a poll. Nothing goes out until a version
            // reply says 12 or more. The cached reply is replaced only by
            // the next one, so a connector downgraded while the app is
            // open is asked for up to five polls before the 5s version
            // poll shuts the gate again; bounded, and accepted.
            let version = match counts.lock() {
                Ok(c) => c.script_version,
                Err(_) => {
                    eprintln!(
                        "track counts lock poisoned; skipping the set identity poll this tick"
                    );
                    return;
                }
            };
            if version.is_some_and(|v| v >= SET_IDENTITY_WIRE_VERSION) {
                register_and_send(
                    table,
                    poll_socket,
                    now,
                    "/live/mixingpal/get/set_identity",
                    vec![],
                )
                .await;
            }
        }
    }
}

/// Registers `addr` and sends immediately if it's newly registered. Only
/// meant for `KeyArity::None` addresses: `Joined` is fine to drop (an
/// equivalent request is already in flight) and `Deferred` is structurally
/// unreachable for a keyless address. On a poisoned lock, logs and skips
/// rather than fabricating a `Registration` value for a failure this table
/// was never asked to classify.
async fn register_and_send(
    table: &Mutex<RequestTable>,
    poll_socket: &OscSocket,
    now: Instant,
    addr: &str,
    args: Vec<OscType>,
) {
    let registration = match table.lock() {
        Ok(mut t) => t.register(now, addr, &args),
        Err(_) => {
            eprintln!("osc request table lock poisoned; skipping {addr} this tick");
            return;
        }
    };
    if let Registration::New(_) = registration {
        let _ = poll_socket.send(addr, args).await;
    }
}

/// Drains as much of the `track_data` chunk queue as the single-flight
/// address currently allows. `track_data` is `KeyArity::Unkeyed`, so at
/// most one chunk can be outstanding at a time; the first `Deferred` means
/// every later chunk would defer too, so this stops there rather than
/// burning cycles re-registering chunks already known to be blocked.
async fn drain_track_data_queue(
    table: &Mutex<RequestTable>,
    poll_socket: &OscSocket,
    counts: &Mutex<TrackCounts>,
    queue: &mut VecDeque<(usize, usize)>,
    now: Instant,
) {
    while let Some(&(min, max)) = queue.front() {
        let mut args = vec![OscType::Int(min as i32), OscType::Int(max as i32)];
        args.extend(
            TRACK_DATA_PROPERTIES
                .iter()
                .map(|p| OscType::String((*p).to_string())),
        );
        let registration = match table.lock() {
            Ok(mut t) => t.register(now, "/live/song/get/track_data", &args),
            Err(_) => {
                eprintln!(
                    "osc request table lock poisoned; skipping track_data chunk this tick"
                );
                break;
            }
        };
        match registration {
            Registration::New(_) => {
                let _ = poll_socket.send("/live/song/get/track_data", args).await;
                queue.pop_front();
                // Record exactly the range just sent, so the receive loop
                // can decode this reply's keyless values back into the
                // right track indices when it arrives (see
                // `TrackCounts::inflight_track_data`'s doc comment).
                if let Ok(mut c) = counts.lock() {
                    c.inflight_track_data = Some((min as u32, max as u32));
                    c.track_data_sent_at = Some(now);
                }
            }
            // track_data is KeyArity::Unkeyed, so Joined is structurally
            // unreachable here (the per-address outstanding flag would
            // already have returned Deferred first). If that invariant
            // ever breaks anyway, treating it as a reason to retry rather
            // than pop keeps the worst case a redundant send instead of a
            // silently dropped chunk.
            Registration::Joined(_) | Registration::Deferred => break,
        }
    }
}

/// Drains as much of the `mixer_data` chunk queue as the single-flight
/// address currently allows. Same shape as `drain_track_data_queue`, and for
/// the same reason: `mixer_data` is `KeyArity::Unkeyed`, so at most one
/// chunk can be outstanding at a time, and the first `Deferred` means every
/// later chunk would defer too.
async fn drain_mixer_data_queue(
    table: &Mutex<RequestTable>,
    poll_socket: &OscSocket,
    counts: &Mutex<TrackCounts>,
    queue: &mut VecDeque<(usize, usize)>,
    now: Instant,
) {
    while let Some(&(min, max)) = queue.front() {
        let args = vec![OscType::Int(min as i32), OscType::Int(max as i32)];
        let registration = match table.lock() {
            Ok(mut t) => t.register(now, "/live/track/get/mixer_data", &args),
            Err(_) => {
                eprintln!(
                    "osc request table lock poisoned; skipping mixer_data chunk this tick"
                );
                break;
            }
        };
        match registration {
            Registration::New(_) => {
                let _ = poll_socket.send("/live/track/get/mixer_data", args).await;
                queue.pop_front();
                // The exact range just sent. Plan 1 asked for `(0, -1)` and
                // had to reconstruct the extent from a separately-polled
                // count, dropping the reply outright whenever that count was
                // not yet known; a concrete range removes the guess.
                if let Ok(mut c) = counts.lock() {
                    c.inflight_mixer_data = Some((min as u32, max as u32));
                    c.mixer_data_sent_at = Some(now);
                }
            }
            Registration::Joined(_) | Registration::Deferred => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rosc::OscMessage;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[derive(serde::Deserialize)]
    struct HandledAddresses {
        #[serde(rename = "songFields")]
        song_fields: Vec<String>,
        #[serde(rename = "trackFields")]
        track_fields: Vec<String>,
    }

    fn load_handled_addresses() -> HandledAddresses {
        // Same manifest src/live/addresses.test.ts checks against apply.ts's
        // actual SONG_FIELDS/TRACK_FIELDS -- see that file's comment. A pure
        // Rust test can't see apply.ts, so both sides cross-check against
        // this one shared file instead of against each other directly.
        serde_json::from_str(include_str!("../../shared/handled-addresses.json"))
            .expect("shared/handled-addresses.json must be valid JSON matching HandledAddresses")
    }

    #[test]
    fn emitted_addresses_includes_every_bulk_decoded_address() {
        // Sanity check on EMITTED_ADDRESSES itself: it must actually contain
        // what TRACK_DATA_ADDRS/MIXER_ADDRS produce, so it can't drift from
        // what decode_track_data/decode_mixer_data really emit.
        for addr in TRACK_DATA_ADDRS.iter().chain(MIXER_ADDRS.iter()) {
            assert!(
                EMITTED_ADDRESSES.contains(addr),
                "{addr} is decoded from a bulk reply but missing from EMITTED_ADDRESSES"
            );
        }
    }

    #[test]
    fn every_emitted_address_is_handled_by_the_frontend_or_explicitly_allowed() {
        let manifest = load_handled_addresses();
        let handled: HashSet<&str> = manifest
            .song_fields
            .iter()
            .chain(manifest.track_fields.iter())
            .map(String::as_str)
            .collect();

        // Known, deliberate gaps -- backend emits these, apply.ts doesn't
        // model them (yet). Each entry needs a reason, not just a listing,
        // per I4 in the 2026-08-16 whole-branch review.
        let allowed_unhandled: &[&str] = &[
            // Polled every 2s but SetState has no field for it yet.
            "/live/master/get/output_meter_level",
            // Subscribed via SINGLETON_SUBSCRIPTIONS but not modelled in
            // SetState. The signature, loop, and selection properties left
            // this list when apply.ts started mapping them, so a dropped
            // mapping fails the build.
            "/live/song/get/beat",
            "/live/view/get/selected_scene",
            // Cached internally for track_chunks' byte-budget math; observed
            // raw like any other reply, but not (yet) surfaced in SetState.
            // num_tracks is NOT here (F2, 2026-08-16 whole-branch review):
            // apply.ts now handles it directly, pruning state.tracks of any
            // stale index a shrink leaves behind -- see NUM_TRACKS_ADDR.
            "/live/song/get/num_scenes",
        ];

        for addr in EMITTED_ADDRESSES {
            assert!(
                handled.contains(addr) || allowed_unhandled.contains(addr),
                "{addr} is emitted to the frontend but apply.ts has no mapping \
                 for it and it is not in allowed_unhandled -- add a mapping in \
                 apply.ts (and shared/handled-addresses.json) or extend \
                 allowed_unhandled with a reason"
            );
        }
    }

    #[test]
    fn every_frontend_handled_address_is_emitted_or_explicitly_allowed() {
        let manifest = load_handled_addresses();

        // apply.ts models per-track meters ahead of backend support: they
        // need mixer_data extended again, and the spec polls them only for
        // the focused/armed/soloed subset, not the whole table. volume_db
        // used to be here too -- C1 (2026-08-16 whole-branch review) -- and
        // is now actually emitted.
        let allowed_unemitted: &[&str] = &["/live/track/get/output_meter_level"];

        for addr in manifest.song_fields.iter().chain(manifest.track_fields.iter()) {
            assert!(
                EMITTED_ADDRESSES.contains(&addr.as_str()) || allowed_unemitted.contains(&addr.as_str()),
                "{addr} is mapped in apply.ts but nothing in the backend ever \
                 emits it, and it is not in allowed_unemitted -- wire it up or \
                 extend allowed_unemitted with a reason"
            );
        }
    }

    #[test]
    fn every_poll_loop_send_and_subscription_is_read_only() {
        // F4 (2026-08-16 whole-branch review): every address this codebase
        // actually sends must pass send_to's structural read-only check.
        // SINGLETON_SUBSCRIPTIONS and POLL_LOOP_SENT_ADDRESSES together are
        // every literal address any send()/send_to() call site in this
        // codebase uses today.
        for addr in SINGLETON_SUBSCRIPTIONS.iter().chain(POLL_LOOP_SENT_ADDRESSES.iter()) {
            assert!(
                osc::socket::is_read_only_address(addr),
                "{addr} would be refused by send_to's read-only guard"
            );
        }
    }

    /// Every address a TOOL sends and the frontend cannot use. A reply on
    /// one of these is consumed by the awaiting `LiveQuery` caller and must
    /// never reach the coalescer: it is keyed per track or per page, so it
    /// is retained for the session, streamed to the webview in a
    /// `live://deltas` batch that `applyDelta` has no mapping for, replayed
    /// on every reload via `snapshot()`, and never evicted, because
    /// `evict_tracks_at_or_beyond` only matches the track and mixer address
    /// lists.
    ///
    /// `get_clips` shipped without its two addresses here and in
    /// `POLL_LOOP_SENT_ADDRESSES`, through eight task reviews and a
    /// whole-branch review. A new tool address belongs in this list in the
    /// same commit that first sends it.
    const TOOL_ONLY_REPLY_ADDRESSES: &[&str] = &[
        "/live/clip/get/notes_window",
        "/live/clip/get/num_notes",
        "/live/clip/get/length",
        "/live/track/get/clips/name",
        "/live/track/get/has_midi_input",
        "/live/track/get/devices/name",
        "/live/track/get/devices/can_have_chains",
        "/live/mixingpal/get/device/identity",
        "/live/device/get/parameters/name_range",
        "/live/device/get/parameters/value_string_range",
        "/live/mixingpal/get/rack/chains",
        "/live/mixingpal/get/arrangement",
        "/live/mixingpal/get/arrangement/identity",
        "/live/arrangement_clip/get/length",
        "/live/arrangement_clip/get/num_notes",
        "/live/arrangement_clip/get/notes_window",
        "/live/mixingpal/get/session/clips",
        "/live/mixingpal/get/session/fingerprint",
        "/live/mixingpal/get/device_chain",
        "/live/mixingpal/get/device_chain/fingerprint",
        "/live/mixingpal/get/rack/chains_range",
        "/live/mixingpal/get/rack/fingerprint",
        "/live/mixingpal/get/arrangement/fingerprint",
        "/live/mixingpal/get/clip/loop_region",
        "/live/device/get/parameters/automation_state_range",
        "/live/return/get/num_returns",
        "/live/mixingpal/get/track_mixer",
        "/live/mixingpal/get/return_mixer",
        "/live/mixingpal/get/master_mixer",
        "/live/mixingpal/get/sample",
        "/live/mixingpal/get/sample/frames",
    ];

    #[test]
    fn a_tool_reply_never_lands_in_the_mirror() {
        // Behavioural, not a list comparison: each address goes through the
        // real receive path and the mirror must still be empty afterwards.
        for addr in TOOL_ONLY_REPLY_ADDRESSES {
            let coalescer = Mutex::new(Coalescer::new());
            let table = Mutex::new(RequestTable::new());
            let counts = Mutex::new(TrackCounts::default());
            let msg = rosc::OscMessage {
                addr: (*addr).to_string(),
                args: vec![OscType::Int(0), OscType::String("x".into())],
            };
            handle_inbound(&msg, &coalescer, &table, &counts);
            assert!(
                coalescer.lock().unwrap().snapshot().is_empty(),
                "{addr} was retained in the mirror; add it to is_resolve_only"
            );
        }
    }

    #[test]
    fn a_version_reply_fills_the_shared_script_version() {
        // IMPORTANT 3 (2026-09-07 whole-branch review): the identity poll is
        // gated on this field, and nothing else exercised the arm that fills
        // it. A mistyped address here would leave the gate shut forever with
        // every other test green.
        let coalescer = Mutex::new(Coalescer::new());
        let table = Mutex::new(RequestTable::new());
        let counts = Mutex::new(TrackCounts::default());
        let msg = rosc::OscMessage {
            addr: "/live/mixingpal/get/version".to_string(),
            args: vec![OscType::Int(12)],
        };
        handle_inbound(&msg, &coalescer, &table, &counts);
        assert_eq!(counts.lock().unwrap().script_version, Some(12));
    }

    #[test]
    fn an_identity_reply_lands_in_the_mirror() {
        // The twin of `a_tool_reply_never_lands_in_the_mirror`: the frontend
        // reads set_identity from the mirror, like the locators, so this
        // reply must be retained and replayed on a reload.
        let coalescer = Mutex::new(Coalescer::new());
        let table = Mutex::new(RequestTable::new());
        let counts = Mutex::new(TrackCounts::default());
        let msg = rosc::OscMessage {
            addr: "/live/mixingpal/get/set_identity".to_string(),
            args: vec![
                OscType::String("0123456789abcdef0123456789abcdef".into()),
                OscType::String("Track".into()),
                OscType::String("/x/Track.als".into()),
            ],
        };
        handle_inbound(&msg, &coalescer, &table, &counts);
        let snapshot = coalescer.lock().unwrap().snapshot();
        let delta = snapshot
            .iter()
            .find(|d| d.addr == "/live/mixingpal/get/set_identity")
            .expect("the identity reply must be retained in the mirror");
        assert_eq!(
            delta.args,
            vec![
                serde_json::json!("0123456789abcdef0123456789abcdef"),
                serde_json::json!("Track"),
                serde_json::json!("/x/Track.als"),
            ]
        );
    }

    #[test]
    fn wire_version_matches_the_shared_manifest() {
        // Three-way tripwire for the wire-version handshake. The Python
        // Remote Script is a separately deployed artefact -- copied into
        // Live's Remote Scripts folder -- so it cannot read shared/ at
        // runtime and hardcodes WIRE_VERSION as a literal instead. This test
        // parses that literal out of the actual file and asserts it equals
        // shared/wire-version.json, the one source of truth both the Rust
        // and TypeScript sides read. Without this, the Python and the app
        // could disagree about what "version 2" even means, which defeats
        // the whole handshake -- exactly the class of silent drift that let
        // the mixer_data 2-vs-3-argument incident ship undetected.
        let py = include_str!("../../remote-script/MixingPal/mixingpal/version.py");
        let line = py
            .lines()
            .find(|l| l.trim_start().starts_with("WIRE_VERSION"))
            .expect("mixingpal/version.py must define WIRE_VERSION");
        let py_version: u64 = line
            .split('=')
            .nth(1)
            .expect("WIRE_VERSION line must have a value")
            .trim()
            .parse()
            .expect("WIRE_VERSION must be a plain integer literal");

        #[derive(serde::Deserialize)]
        struct WireVersion {
            version: u64,
        }
        let manifest: WireVersion =
            serde_json::from_str(include_str!("../../shared/wire-version.json"))
                .expect("shared/wire-version.json must be valid JSON matching WireVersion");

        assert_eq!(
            py_version, manifest.version,
            "mixingpal/version.py's WIRE_VERSION ({py_version}) must match \
             shared/wire-version.json's version ({}) -- update both together",
            manifest.version
        );
    }

    #[test]
    fn a_clip_notes_reply_never_enters_the_coalescer() {
        // IMPORTANT 3 (2026-08-16 whole-branch review): a clip-notes reply
        // resolves a LiveQuery caller directly and must never be observed
        // into the coalescer -- retained forever, streamed to the frontend,
        // and replayed on every reload, none of which apply.ts even reads.
        let coalescer = Mutex::new(Coalescer::new());
        let table = Mutex::new(RequestTable::new());
        let counts = Mutex::new(TrackCounts::default());
        let msg = OscMessage {
            addr: "/live/clip/get/notes".to_string(),
            args: vec![
                OscType::Int(0),
                OscType::Int(0),
                OscType::Int(60),
                OscType::Float(0.0),
                OscType::Float(0.5),
                OscType::Float(100.0),
                OscType::Bool(false),
            ],
        };
        handle_inbound(&msg, &coalescer, &table, &counts);
        assert!(
            coalescer.lock().unwrap().snapshot().is_empty(),
            "a clip-notes reply must not be retained in the coalescer"
        );
    }

    #[test]
    fn a_device_reply_never_enters_the_coalescer() {
        // The twin of the clip-notes case above, for the device addresses.
        // Each one resolves a LiveQuery caller directly; nothing in apply.ts
        // reads any of them, and a parameter page keyed on (track, path,
        // start) would otherwise be retained for the whole session and
        // replayed on every reload.
        for addr in [
            "/live/track/get/devices/name",
            "/live/mixingpal/get/device/identity",
            "/live/device/get/parameters/name_range",
            "/live/device/get/parameters/value_string_range",
        ] {
            let coalescer = Mutex::new(Coalescer::new());
            let table = Mutex::new(RequestTable::new());
            let counts = Mutex::new(TrackCounts::default());
            let msg = OscMessage {
                addr: addr.to_string(),
                args: vec![
                    OscType::Int(0),
                    OscType::Int(0),
                    OscType::Int(0),
                    OscType::String("Frequency".to_string()),
                ],
            };
            handle_inbound(&msg, &coalescer, &table, &counts);
            assert!(
                coalescer.lock().unwrap().snapshot().is_empty(),
                "{addr} must not be retained in the coalescer"
            );
        }
    }

    #[test]
    fn bind_failed_status_names_the_port_and_carries_the_os_error() {
        let err = std::io::Error::new(std::io::ErrorKind::AddrInUse, "address already in use");
        let status = ConnectionStatus::bind_failed(11001, &err);
        match status {
            ConnectionStatus::BindFailed { port, error } => {
                assert_eq!(port, 11001);
                assert!(error.contains("already in use"), "expected the OS error text, got {error:?}");
            }
            other => panic!("expected BindFailed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_held_client_port_makes_the_real_bind_fail_the_way_setup_reacts_to() {
        // Reproduces the actual failure `setup()` detects: something else
        // (a leftover probe script, a second copy of the app) already holds
        // the port OscSocket::bind() wants. This is what F3 turns into a
        // ConnectionStatus::BindFailed instead of the old silent stderr
        // print and a misleading "Live isn't running" banner.
        let holder = OscSocket::bind_to(0, 0).await.unwrap();
        let held_port = holder.local_port();
        let result = OscSocket::bind_to(held_port, 0).await;
        assert!(
            result.is_err(),
            "binding an already-held port must fail, not silently succeed"
        );
    }

    async fn recv_message(listener: &OscSocket) -> OscMessage {
        listener.recv().await.expect("expected a datagram")
    }

    #[tokio::test]
    async fn resubscribe_interval_resends_every_singleton_subscription() {
        let listener = OscSocket::bind_to(0, 0).await.unwrap();
        let poll_socket = OscSocket::bind_to(0, listener.local_port()).await.unwrap();
        let start = Instant::now();
        let mut last_resubscribe = start;

        // Before the interval elapses, nothing is sent.
        maybe_resubscribe(&poll_socket, start, &mut last_resubscribe).await;
        let nothing_sent =
            tokio::time::timeout(Duration::from_millis(50), recv_message(&listener)).await;
        assert!(
            nothing_sent.is_err(),
            "resubscribe must not fire before the interval elapses"
        );
        assert_eq!(last_resubscribe, start);

        // Once the interval elapses, every SINGLETON_SUBSCRIPTIONS address
        // goes out again -- unconditionally, regardless of whether any
        // traffic arrived in between. That's the property that heals a
        // Live project switch, where polled addresses keep replying but
        // the song/view listeners are dead.
        //
        // UDP guarantees nothing about arrival order between independent
        // sends, even over loopback, so this checks the SET of addresses
        // received rather than asserting they arrive in send order.
        let later = start + SUBSCRIPTION_RESEND_INTERVAL;
        maybe_resubscribe(&poll_socket, later, &mut last_resubscribe).await;
        let mut received = std::collections::HashSet::new();
        for _ in SINGLETON_SUBSCRIPTIONS {
            let msg = tokio::time::timeout(Duration::from_millis(200), recv_message(&listener))
                .await
                .expect("expected every SINGLETON_SUBSCRIPTIONS address to be resent");
            received.insert(msg.addr);
        }
        let expected: std::collections::HashSet<String> = SINGLETON_SUBSCRIPTIONS
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(received, expected);
        assert_eq!(last_resubscribe, later);
    }

    #[tokio::test]
    async fn track_data_queue_retries_deferred_chunks_across_ticks() {
        let listener = OscSocket::bind_to(0, 0).await.unwrap();
        let poll_socket = OscSocket::bind_to(0, listener.local_port()).await.unwrap();
        let table = Mutex::new(RequestTable::new());
        let counts = Mutex::new(TrackCounts::default());
        let mut queue: VecDeque<(usize, usize)> = VecDeque::from([(0, 1), (1, 2), (2, 3)]);
        let start = Instant::now();

        // First pass: track_data is single-flight per address, so only
        // chunk 1 goes out. Chunks 2 and 3 must stay queued, not be
        // dropped, per the brief's carried-forward Deferred-retry fix.
        drain_track_data_queue(&table, &poll_socket, &counts, &mut queue, start).await;

        let msg = recv_message(&listener).await;
        assert_eq!(msg.addr, "/live/song/get/track_data");
        assert_eq!(msg.args[0], OscType::Int(0));
        assert_eq!(msg.args[1], OscType::Int(1));
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.front(), Some(&(1, 2)));
        assert_eq!(
            counts.lock().unwrap().inflight_track_data,
            Some((0, 1)),
            "the exact chunk just sent must be recorded so the receive loop can decode its reply"
        );

        // A second pass before the slot frees must not send anything new.
        drain_track_data_queue(&table, &poll_socket, &counts, &mut queue, start).await;
        assert_eq!(queue.len(), 2);
        let nothing_sent =
            tokio::time::timeout(Duration::from_millis(50), recv_message(&listener)).await;
        assert!(
            nothing_sent.is_err(),
            "no chunk should be sent while chunk 1 is still in flight"
        );

        // Once the slot expires, the next pass sends chunk 2.
        let later = start + Duration::from_secs(3);
        {
            let mut t = table.lock().unwrap();
            t.expire(later, Duration::from_secs(2));
        }
        drain_track_data_queue(&table, &poll_socket, &counts, &mut queue, later).await;
        let msg2 = tokio::time::timeout(Duration::from_millis(200), recv_message(&listener))
            .await
            .expect("expected chunk 2 to be sent once the slot expired");
        assert_eq!(msg2.args[0], OscType::Int(1));
        assert_eq!(msg2.args[1], OscType::Int(2));
        assert_eq!(queue.len(), 1);
        assert_eq!(counts.lock().unwrap().inflight_track_data, Some((1, 2)));
    }

    // --- poll_kind's TrackState arm -----------------------------------
    //
    // Regression coverage for F1 (2026-08-16 whole-branch review): before
    // this fix, `poll_kind` had no test at all, and the bug it shipped with
    // -- track_data sent exactly once per session -- lived entirely in the
    // refill condition below `drain_track_data_queue`, which the existing
    // `track_data_queue_retries_deferred_chunks_across_ticks` test never
    // exercises (it hands `drain_track_data_queue` a pre-populated queue
    // directly, bypassing `poll_kind` entirely).

    #[tokio::test]
    async fn poll_kind_trackstate_refills_the_queue_after_it_drains_on_a_later_tick() {
        // The old refill condition (`*queue_built_for != Some(current)`)
        // only rebuilt the queue when (num_tracks, num_scenes) changed. For
        // a small set, the queue built on the first tick is a single chunk
        // that drains immediately in the same tick -- so every later tick
        // found the counts unchanged and the queue empty, and skipped the
        // refill forever. Track names/mute/solo refresh every 2s per the
        // spec's poll table; this proves they actually do.
        let listener = OscSocket::bind_to(0, 0).await.unwrap();
        let poll_socket = OscSocket::bind_to(0, listener.local_port()).await.unwrap();
        let table = Mutex::new(RequestTable::new());
        let counts = Mutex::new(TrackCounts {
            num_tracks: Some(3),
            num_scenes: Some(1),
            ..Default::default()
        });
        let mut queue: VecDeque<(usize, usize)> = VecDeque::new();
        let mut queue_built_for: Option<(usize, usize)> = None;
        let mut mixer_queue: VecDeque<(usize, usize)> = VecDeque::new();
        let mut mixer_built_for: Option<usize> = None;
        let start = Instant::now();

        // First tick: counts are already known, so the queue builds and its
        // one chunk (a 3-track/1-scene set fits in a single chunk) drains
        // immediately, in the same call.
        poll_kind(
            PollKind::TrackState,
            start,
            &table,
            &poll_socket,
            &counts,
            &mut queue,
            &mut queue_built_for,
            &mut mixer_queue,
            &mut mixer_built_for,
        )
        .await;

        let mut first_tick_addrs = HashSet::new();
        for _ in 0..3 {
            let msg = tokio::time::timeout(Duration::from_millis(200), recv_message(&listener))
                .await
                .expect("expected num_tracks, num_scenes, and track_data on the first tick");
            first_tick_addrs.insert(msg.addr);
        }
        assert!(first_tick_addrs.contains("/live/song/get/track_data"));
        assert_eq!(queue_built_for, Some((3, 1)));
        assert!(queue.is_empty(), "the single chunk must have drained immediately");

        // Free track_data's single-flight slot, as the receive loop would
        // once the reply actually arrives.
        {
            let mut t = table.lock().unwrap();
            t.resolve(&OscMessage { addr: "/live/song/get/track_data".to_string(), args: vec![] });
        }

        // Second tick, same counts -- nothing changed in Live. track_data
        // must still be resent.
        let later = start + Duration::from_secs(2);
        poll_kind(
            PollKind::TrackState,
            later,
            &table,
            &poll_socket,
            &counts,
            &mut queue,
            &mut queue_built_for,
            &mut mixer_queue,
            &mut mixer_built_for,
        )
        .await;

        // num_tracks/num_scenes are still pending from the first tick (never
        // resolved), so register_and_send must not resend them -- only
        // track_data should go out this time.
        let msg = tokio::time::timeout(Duration::from_millis(200), recv_message(&listener))
            .await
            .expect(
                "track_data must be resent once the queue has drained, \
                 even though counts didn't change",
            );
        assert_eq!(msg.addr, "/live/song/get/track_data");
        let nothing_more =
            tokio::time::timeout(Duration::from_millis(50), recv_message(&listener)).await;
        assert!(nothing_more.is_err(), "num_tracks/num_scenes must not be resent while still pending");
    }

    #[tokio::test]
    async fn poll_kind_trackstate_discards_a_partial_sweep_when_counts_change() {
        // A track add/remove mid-sweep must restart the sweep against the
        // new counts rather than finish draining ranges that no longer
        // describe the real set.
        let listener = OscSocket::bind_to(0, 0).await.unwrap();
        let poll_socket = OscSocket::bind_to(0, listener.local_port()).await.unwrap();
        let table = Mutex::new(RequestTable::new());
        // 1200 tracks / 1 scene, 3 track.* properties: tracks_per_chunk is
        // fixed at budget_values()/3 == 597 for a clip_props=0 request, so
        // this yields three chunks: (0,597), (597,1194), (1194,1200).
        let counts = Mutex::new(TrackCounts {
            num_tracks: Some(1200),
            num_scenes: Some(1),
            ..Default::default()
        });
        let mut queue: VecDeque<(usize, usize)> = VecDeque::new();
        let mut queue_built_for: Option<(usize, usize)> = None;
        let mut mixer_queue: VecDeque<(usize, usize)> = VecDeque::new();
        let mut mixer_built_for: Option<usize> = None;
        let start = Instant::now();

        poll_kind(
            PollKind::TrackState,
            start,
            &table,
            &poll_socket,
            &counts,
            &mut queue,
            &mut queue_built_for,
            &mut mixer_queue,
            &mut mixer_built_for,
        )
        .await;
        // Drain the num_tracks/num_scenes/track_data datagrams this tick
        // sent; the queue now holds the two chunks track_data's
        // single-flight slot deferred.
        for _ in 0..3 {
            tokio::time::timeout(Duration::from_millis(200), recv_message(&listener))
                .await
                .expect("expected num_tracks, num_scenes, and the first track_data chunk");
        }
        assert_eq!(queue_built_for, Some((1200, 1)));
        let expected_1200 = track_data_chunks(1200, 1, 2, 1, 0);
        assert_eq!(
            queue,
            VecDeque::from(expected_1200[1..].to_vec()),
            "remaining chunks must still be queued, not dropped"
        );

        // A track was deleted mid-sweep: num_tracks drops to 800. Free the
        // single-flight slot first, as the receive loop would once the
        // first chunk's reply arrives.
        {
            let mut t = table.lock().unwrap();
            t.resolve(&OscMessage { addr: "/live/song/get/track_data".to_string(), args: vec![] });
        }
        counts.lock().unwrap().num_tracks = Some(800);

        let later = start + Duration::from_secs(2);
        poll_kind(
            PollKind::TrackState,
            later,
            &table,
            &poll_socket,
            &counts,
            &mut queue,
            &mut queue_built_for,
            &mut mixer_queue,
            &mut mixer_built_for,
        )
        .await;

        assert_eq!(queue_built_for, Some((800, 1)));
        let expected_800 = track_data_chunks(800, 1, 2, 1, 0);
        assert_eq!(
            queue,
            VecDeque::from(expected_800[1..].to_vec()),
            "the stale sweep must be discarded and rebuilt against the new count, \
             not finished or merged with the old one"
        );
        assert_eq!(
            counts.lock().unwrap().inflight_track_data,
            Some((expected_800[0].0 as u32, expected_800[0].1 as u32))
        );
    }

    #[tokio::test]
    async fn poll_kind_trackstate_sends_no_track_data_while_counts_are_unknown() {
        // The very first tick(s) after connect can fire before either
        // num_tracks or num_scenes has a reply yet. track_chunks needs both
        // real counts, so nothing chunked may go out until then.
        let listener = OscSocket::bind_to(0, 0).await.unwrap();
        let poll_socket = OscSocket::bind_to(0, listener.local_port()).await.unwrap();
        let table = Mutex::new(RequestTable::new());
        let counts = Mutex::new(TrackCounts::default());
        let mut queue: VecDeque<(usize, usize)> = VecDeque::new();
        let mut queue_built_for: Option<(usize, usize)> = None;
        let mut mixer_queue: VecDeque<(usize, usize)> = VecDeque::new();
        let mut mixer_built_for: Option<usize> = None;
        let start = Instant::now();

        poll_kind(
            PollKind::TrackState,
            start,
            &table,
            &poll_socket,
            &counts,
            &mut queue,
            &mut queue_built_for,
            &mut mixer_queue,
            &mut mixer_built_for,
        )
        .await;

        let mut seen = HashSet::new();
        for _ in 0..2 {
            let msg = tokio::time::timeout(Duration::from_millis(200), recv_message(&listener))
                .await
                .expect("expected num_tracks and num_scenes requests");
            seen.insert(msg.addr);
        }
        let expected: HashSet<String> = ["/live/song/get/num_tracks", "/live/song/get/num_scenes"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(seen, expected);

        let nothing_more =
            tokio::time::timeout(Duration::from_millis(50), recv_message(&listener)).await;
        assert!(nothing_more.is_err(), "track_data must not be sent while counts are unknown");
        assert!(queue.is_empty());
        assert_eq!(queue_built_for, None);
    }

    #[tokio::test]
    async fn mixer_data_queue_retries_deferred_chunks_across_ticks() {
        let listener = OscSocket::bind_to(0, 0).await.unwrap();
        let poll_socket = OscSocket::bind_to(0, listener.local_port()).await.unwrap();
        let table = Mutex::new(RequestTable::new());
        let counts = Mutex::new(TrackCounts::default());
        let mut queue: VecDeque<(usize, usize)> = VecDeque::from([(0, 331), (331, 400)]);
        let start = Instant::now();

        drain_mixer_data_queue(&table, &poll_socket, &counts, &mut queue, start).await;
        let msg = recv_message(&listener).await;
        assert_eq!(msg.addr, "/live/track/get/mixer_data");
        assert_eq!(msg.args[0], OscType::Int(0));
        assert_eq!(msg.args[1], OscType::Int(331));
        assert_eq!(queue.len(), 1, "chunk 2 must stay queued, not be dropped");
        assert_eq!(
            counts.lock().unwrap().inflight_mixer_data,
            Some((0, 331)),
            "the exact range sent must be recorded, not a count-derived guess"
        );

        let later = start + Duration::from_secs(3);
        {
            let mut t = table.lock().unwrap();
            t.expire(later, Duration::from_secs(2));
        }
        drain_mixer_data_queue(&table, &poll_socket, &counts, &mut queue, later).await;
        let msg2 = tokio::time::timeout(Duration::from_millis(200), recv_message(&listener))
            .await
            .expect("expected chunk 2 once the slot expired");
        assert_eq!(msg2.args[0], OscType::Int(331));
        assert_eq!(counts.lock().unwrap().inflight_mixer_data, Some((331, 400)));
    }

    #[tokio::test]
    async fn poll_kind_faders_sends_nothing_while_num_tracks_is_unknown() {
        let listener = OscSocket::bind_to(0, 0).await.unwrap();
        let poll_socket = OscSocket::bind_to(0, listener.local_port()).await.unwrap();
        let table = Mutex::new(RequestTable::new());
        let counts = Mutex::new(TrackCounts::default());
        let mut track_queue: VecDeque<(usize, usize)> = VecDeque::new();
        let mut track_built_for: Option<(usize, usize)> = None;
        let mut mixer_queue: VecDeque<(usize, usize)> = VecDeque::new();
        let mut mixer_built_for: Option<usize> = None;

        poll_kind(
            PollKind::Faders,
            Instant::now(),
            &table,
            &poll_socket,
            &counts,
            &mut track_queue,
            &mut track_built_for,
            &mut mixer_queue,
            &mut mixer_built_for,
        )
        .await;

        let nothing =
            tokio::time::timeout(Duration::from_millis(50), recv_message(&listener)).await;
        assert!(nothing.is_err(), "a chunked sweep must wait for a real track count");
        assert!(mixer_queue.is_empty());
        assert_eq!(mixer_built_for, None);
    }

    #[tokio::test]
    async fn poll_kind_set_identity_waits_for_a_connector_that_knows_the_address() {
        // A connector older than wire 12 logs an unknown address at ERROR
        // and forwards it to the app as /live/error, once per poll. At one
        // poll a second that would fill its log and our error stream until
        // the producer reinstalls, so nothing goes out until the handshake says 12+.
        let listener = OscSocket::bind_to(0, 0).await.unwrap();
        let poll_socket = OscSocket::bind_to(0, listener.local_port()).await.unwrap();
        let table = Mutex::new(RequestTable::new());
        let counts = Mutex::new(TrackCounts::default());
        let mut track_queue: VecDeque<(usize, usize)> = VecDeque::new();
        let mut track_built_for: Option<(usize, usize)> = None;
        let mut mixer_queue: VecDeque<(usize, usize)> = VecDeque::new();
        let mut mixer_built_for: Option<usize> = None;

        for version in [None, Some(11)] {
            counts.lock().unwrap().script_version = version;
            poll_kind(
                PollKind::SetIdentity,
                Instant::now(),
                &table,
                &poll_socket,
                &counts,
                &mut track_queue,
                &mut track_built_for,
                &mut mixer_queue,
                &mut mixer_built_for,
            )
            .await;
            let nothing =
                tokio::time::timeout(Duration::from_millis(50), recv_message(&listener)).await;
            assert!(nothing.is_err(), "version {version:?} must not be asked for set_identity");
        }

        counts.lock().unwrap().script_version = Some(12);
        poll_kind(
            PollKind::SetIdentity,
            Instant::now(),
            &table,
            &poll_socket,
            &counts,
            &mut track_queue,
            &mut track_built_for,
            &mut mixer_queue,
            &mut mixer_built_for,
        )
        .await;
        let msg = tokio::time::timeout(Duration::from_millis(500), recv_message(&listener))
            .await
            .expect("a wire-12 connector is asked for set_identity");
        assert_eq!(msg.addr, "/live/mixingpal/get/set_identity");
    }

    #[tokio::test]
    async fn poll_kind_faders_refills_the_queue_after_it_drains() {
        // The F1 lesson, applied to faders: a single-chunk sweep drains inside
        // its own tick, so a refill condition that only fires on a count change
        // would send mixer_data exactly once per session and freeze every fader.
        let listener = OscSocket::bind_to(0, 0).await.unwrap();
        let poll_socket = OscSocket::bind_to(0, listener.local_port()).await.unwrap();
        let table = Mutex::new(RequestTable::new());
        let counts = Mutex::new(TrackCounts { num_tracks: Some(8), ..Default::default() });
        let mut track_queue: VecDeque<(usize, usize)> = VecDeque::new();
        let mut track_built_for: Option<(usize, usize)> = None;
        let mut mixer_queue: VecDeque<(usize, usize)> = VecDeque::new();
        let mut mixer_built_for: Option<usize> = None;
        let start = Instant::now();

        poll_kind(
            PollKind::Faders,
            start,
            &table,
            &poll_socket,
            &counts,
            &mut track_queue,
            &mut track_built_for,
            &mut mixer_queue,
            &mut mixer_built_for,
        )
        .await;
        let first = recv_message(&listener).await;
        assert_eq!(first.args[1], OscType::Int(8));

        // Free the slot as the receive loop would once the reply lands.
        {
            let mut t = table.lock().unwrap();
            t.resolve(&OscMessage {
                addr: "/live/track/get/mixer_data".to_string(),
                args: vec![],
            });
        }

        let later = start + Duration::from_secs(2);
        poll_kind(
            PollKind::Faders,
            later,
            &table,
            &poll_socket,
            &counts,
            &mut track_queue,
            &mut track_built_for,
            &mut mixer_queue,
            &mut mixer_built_for,
        )
        .await;
        let second = tokio::time::timeout(Duration::from_millis(200), recv_message(&listener))
            .await
            .expect("mixer_data must be resent once the queue drained");
        assert_eq!(second.addr, "/live/track/get/mixer_data");
    }

    #[test]
    fn clear_stale_inflight_reclaims_a_range_whose_reply_never_arrived() {
        let counts = Mutex::new(TrackCounts {
            inflight_track_data: Some((0, 8)),
            track_data_sent_at: Some(Instant::now()),
            inflight_mixer_data: Some((0, 8)),
            mixer_data_sent_at: Some(Instant::now()),
            ..Default::default()
        });
        let start = Instant::now();

        // Still within the timeout: nothing is cleared.
        clear_stale_inflight(&counts, start);
        {
            let c = counts.lock().unwrap();
            assert_eq!(c.inflight_track_data, Some((0, 8)));
            assert_eq!(c.inflight_mixer_data, Some((0, 8)));
        }

        // Past the timeout: both stranded ranges are reclaimed.
        let later = start + UNKEYED_REQUEST_TIMEOUT + Duration::from_millis(1);
        clear_stale_inflight(&counts, later);
        let c = counts.lock().unwrap();
        assert_eq!(c.inflight_track_data, None);
        assert_eq!(c.inflight_mixer_data, None);
    }

    // --- handle_inbound ------------------------------------------------
    //
    // The receive loop's body used to live inside setup()'s spawn closure,
    // where no test could reach it. These three cover invariants that were
    // only ever asserted by reading the code.

    fn inbound_fixture() -> (Mutex<Coalescer>, Mutex<RequestTable>, Mutex<TrackCounts>) {
        (
            Mutex::new(Coalescer::new()),
            Mutex::new(RequestTable::new()),
            Mutex::new(TrackCounts::default()),
        )
    }

    #[test]
    fn a_bulk_reply_is_never_retained_under_its_own_raw_address() {
        // The raw track_data array is up to ~1800 values. Retaining it would
        // replay the whole array on every webview reload via snapshot(), and
        // evict_tracks_at_or_beyond only matches the decoded per-track
        // addresses, so it would never be cleaned up either.
        let (coalescer, table, counts) = inbound_fixture();
        counts.lock().unwrap().inflight_track_data = Some((0, 1));

        handle_inbound(
            &OscMessage {
                addr: "/live/song/get/track_data".to_string(),
                args: vec![
                    OscType::String("Kick".into()),
                    OscType::Bool(false),
                    OscType::Bool(true),
                ],
            },
            &coalescer,
            &table,
            &counts,
        );

        let snapshot = coalescer.lock().unwrap().snapshot();
        assert!(
            snapshot.iter().all(|d| d.addr != "/live/song/get/track_data"),
            "the raw bulk array must never be retained"
        );
        assert!(
            snapshot.iter().any(|d| d.addr == "/live/track/get/name"),
            "the decoded per-track deltas must be retained instead"
        );
    }

    #[test]
    fn a_bulk_reply_with_no_recorded_range_is_dropped_rather_than_decoded() {
        // track_data echoes no range, so the only knowledge of which tracks a
        // reply describes is the range the poll loop recorded when it sent the
        // request. With none recorded, decoding would have to guess.
        let (coalescer, table, counts) = inbound_fixture();

        handle_inbound(
            &OscMessage {
                addr: "/live/song/get/track_data".to_string(),
                args: vec![
                    OscType::String("Kick".into()),
                    OscType::Bool(false),
                    OscType::Bool(true),
                ],
            },
            &coalescer,
            &table,
            &counts,
        );

        assert!(coalescer.lock().unwrap().snapshot().is_empty());
    }

    #[test]
    fn a_clip_note_count_reply_is_never_retained() {
        // `/live/clip/get/num_notes` is a LiveQuery-only round trip, like
        // `/live/clip/get/length` beside it: `get_clip_notes` reads the
        // answer straight off the request table's resolve. Observing it
        // would retain one entry per (track, clip) for the rest of the
        // session, and `evict_tracks_at_or_beyond` is only ever called with
        // the track and mixer address lists, so nothing would ever clean it
        // up -- the same leak IMPORTANT 3 caught for clip notes themselves.
        let (coalescer, table, counts) = inbound_fixture();

        handle_inbound(
            &OscMessage {
                addr: "/live/clip/get/num_notes".to_string(),
                args: vec![OscType::Int(2), OscType::Int(1), OscType::Int(400)],
            },
            &coalescer,
            &table,
            &counts,
        );

        assert!(
            coalescer.lock().unwrap().snapshot().is_empty(),
            "a note-count reply must resolve its request and reach the mirror never"
        );
    }

    #[test]
    fn a_num_tracks_shrink_evicts_retained_rows_for_tracks_that_no_longer_exist() {
        let (coalescer, table, counts) = inbound_fixture();
        counts.lock().unwrap().inflight_track_data = Some((0, 2));

        handle_inbound(
            &OscMessage {
                addr: "/live/song/get/track_data".to_string(),
                args: vec![
                    OscType::String("Kick".into()),
                    OscType::Bool(false),
                    OscType::Bool(false),
                    OscType::String("Bass".into()),
                    OscType::Bool(false),
                    OscType::Bool(false),
                ],
            },
            &coalescer,
            &table,
            &counts,
        );

        for n in [2, 1] {
            handle_inbound(
                &OscMessage {
                    addr: "/live/song/get/num_tracks".to_string(),
                    args: vec![OscType::Int(n)],
                },
                &coalescer,
                &table,
                &counts,
            );
        }

        let names: Vec<_> = coalescer
            .lock()
            .unwrap()
            .snapshot()
            .into_iter()
            .filter(|d| d.addr == "/live/track/get/name")
            .collect();
        assert_eq!(names.len(), 1, "track 1's retained row must go when the set shrinks to 1");
        assert_eq!(names[0].args[0], serde_json::json!(0));
    }

    // --- save_settings_impl -------------------------------------------
    //
    // Regression coverage for the probe-before-persist ordering: the whole
    // point of capability gating is that a model which fails the probe is
    // never written to disk. Nothing asserted that before these tests.

    /// A unique scratch directory per test -- cargo runs tests in parallel,
    /// so a shared path would be flaky only under load.
    fn scratch_dir() -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        std::env::temp_dir().join(format!(
            "mixing-pal-lib-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ))
    }

    fn model_state(dir: PathBuf, initial: Settings) -> Arc<ModelState> {
        Arc::new(ModelState {
            settings: Mutex::new(initial),
            experience: Mutex::new(None),
            config_dir: dir,
            client: reqwest::Client::new(),
        })
    }

    /// A response with no `tool_calls` field -- the probe must refuse it.
    async fn mount_failing_probe(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{ "message": { "role": "assistant", "content": "sure, I can help" } }]
            })))
            .mount(server)
            .await;
    }

    /// A response carrying a real call to the probe's own tool -- see
    /// `model::PROBE_TOOL`.
    async fn mount_passing_probe(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{ "message": { "role": "assistant", "tool_calls": [{
                    "id": "call_1", "type": "function",
                    "function": { "name": model::PROBE_TOOL, "arguments": "{\"value\":1}" }
                }]}}]
            })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_failing_probe_writes_nothing_and_leaves_stored_settings_untouched() {
        let server = MockServer::start().await;
        mount_failing_probe(&server).await;
        let dir = scratch_dir();
        let previous = Settings {
            base_url: server.uri(),
            model: "old/model".to_string(),
            api_key: "sk-old".to_string(),
        };
        let state = model_state(dir.clone(), previous.clone());

        let err = save_settings_impl(
            server.uri(),
            "new/model".to_string(),
            "sk-new".to_string(),
            state.clone(),
        )
        .await
        .unwrap_err();
        assert!(err.contains("new/model"), "the refusal must name the model that failed: {err}");

        assert!(
            !dir.join(settings::SETTINGS_FILE).exists(),
            "a model that fails the probe must never be written to disk"
        );
        assert_eq!(
            *state.settings.lock().unwrap(),
            previous,
            "the in-memory settings must be untouched by a failed probe"
        );
    }

    #[tokio::test]
    async fn a_passing_probe_writes_settings_and_returns_a_view_with_no_key() {
        let server = MockServer::start().await;
        mount_passing_probe(&server).await;
        let dir = scratch_dir();
        let state = model_state(dir.clone(), Settings::default());

        let view = save_settings_impl(
            server.uri(),
            "good/model".to_string(),
            "sk-good".to_string(),
            state.clone(),
        )
        .await
        .unwrap();

        assert_eq!(view.model, "good/model");
        assert!(view.has_key);
        let json = serde_json::to_string(&view).unwrap();
        assert!(!json.contains("sk-good"), "the returned view must carry no key material: {json}");

        assert!(dir.join(settings::SETTINGS_FILE).exists(), "a passing probe must write the file");
        let reloaded = settings::load(&dir);
        assert_eq!(reloaded.model, "good/model");
        assert_eq!(reloaded.api_key, "sk-good");
        assert_eq!(*state.settings.lock().unwrap(), reloaded);
    }

    #[tokio::test]
    async fn an_empty_model_saves_and_probes_the_default() {
        let server = MockServer::start().await;
        mount_passing_probe(&server).await;
        let dir = scratch_dir();
        let state = model_state(dir.clone(), Settings::default());

        let view = save_settings_impl(server.uri(), "  ".to_string(), "sk-good".to_string(), state.clone())
            .await
            .unwrap();

        assert_eq!(view.model, settings::DEFAULT_MODEL);
        assert_eq!(settings::load(&dir).model, settings::DEFAULT_MODEL);
        let probed: serde_json::Value =
            serde_json::from_slice(&server.received_requests().await.unwrap()[0].body).unwrap();
        assert_eq!(probed["model"], settings::DEFAULT_MODEL, "the probe must test the model that gets saved");
    }

    #[tokio::test]
    async fn an_empty_api_key_keeps_the_stored_key() {
        let server = MockServer::start().await;
        mount_passing_probe(&server).await;
        let dir = scratch_dir();
        let state = model_state(dir.clone(), Settings::default());

        save_settings_impl(server.uri(), "model/one".to_string(), "sk-keep".to_string(), state.clone())
            .await
            .unwrap();

        // Whitespace-only, not just empty -- see the trim fix: a
        // stray-whitespace paste must not overwrite a good stored key with
        // blanks either.
        save_settings_impl(server.uri(), "model/two".to_string(), "   ".to_string(), state.clone())
            .await
            .unwrap();

        let stored = state.settings.lock().unwrap();
        assert_eq!(stored.api_key, "sk-keep", "an empty/whitespace key must keep the stored key");
        assert_eq!(stored.model, "model/two", "the model must still change");
    }

    #[test]
    fn only_stripe_pages_open_from_a_billing_reply() {
        assert!(billing_url(&serde_json::json!({ "url": "https://checkout.stripe.com/c/pay/cs_test_1" })).is_ok());
        assert!(billing_url(&serde_json::json!({ "url": "https://billing.stripe.com/p/session/test_1" })).is_ok());
        assert!(billing_url(&serde_json::json!({ "url": "https://invoice.stripe.com/i/acct_1/test_1" })).is_ok());
        for bad in ["https://invoice.stripe.com.evil.example/i/x", "https://evilinvoice.stripe.com/i/x", "https://invoice.stripe.com@evil.example/i/x",
            "http://invoice.stripe.com/i/x", "http://checkout.stripe.com/c/pay/x", "https://checkout.stripe.com.evil.example/x",
            "https://evil.example/", "file:///etc/passwd", ""] {
            assert!(billing_url(&serde_json::json!({ "url": bad })).is_err(), "{bad}");
        }
        assert!(billing_url(&serde_json::json!({})).is_err());
    }

    #[test]
    fn only_the_terms_privacy_and_support_links_open_from_a_page_name() {
        assert_eq!(page_url("terms"), Some("https://mixingpal.com/terms/"));
        assert_eq!(page_url("privacy"), Some("https://mixingpal.com/privacy/"));
        assert_eq!(page_url("support"), Some("mailto:hello@mixingpal.com"));
        for bad in ["", "Terms", "https://evil.example/", "../terms", "beta", "mailto:someone@example.com"] {
            assert_eq!(page_url(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_reply_with_a_url_and_no_access_opens_the_invoice_page() {
        let invoice = serde_json::json!({ "url": "https://invoice.stripe.com/i/acct_1/test_1" });
        assert_eq!(billing_reply(invoice, "/usr/bin/true").unwrap(), serde_json::json!({ "opened": true }));
    }

    #[test]
    fn an_account_view_passes_through_without_opening_anything() {
        let view = serde_json::json!({ "access": "active", "capture": false });
        assert_eq!(billing_reply(view.clone(), "/nonexistent/open").unwrap(), view);
    }

    #[test]
    fn an_invoice_url_outside_stripe_is_refused_and_never_opened() {
        let error = billing_reply(serde_json::json!({ "url": "https://evil.example/i/x" }), "/nonexistent/open").unwrap_err();
        assert_eq!(error.code, "invalid_response");
    }

    #[test]
    fn a_failed_open_is_a_failure() {
        let page = serde_json::json!({ "url": "https://checkout.stripe.com/c/pay/cs_test_1" });
        assert_eq!(open_billing_page(&page, "/usr/bin/false").unwrap_err().code, "open_failed");
        assert_eq!(open_billing_page(&page, "/nonexistent/open").unwrap_err().code, "open_failed");
        assert!(open_billing_page(&page, "/usr/bin/true").is_ok());
    }
}

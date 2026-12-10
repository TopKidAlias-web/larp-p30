//! Environment-variable feature flags for GPU CPU-overhead optimizations.
//! Every optimization defaults to ON; set `<FLAG>=0` or `<FLAG>=off` to
//! disable it for A/B testing without rebuilding.

use std::sync::OnceLock;

#[inline]
pub(crate) fn env_bool(cell: &OnceLock<bool>, var: &str, label: &str) -> bool {
    *cell.get_or_init(|| {
        let on = flag_on(std::env::var_os(var).as_deref());
        tracing::info!(on, "perf: {label} ({var})");
        on
    })
}

/// Whether a flag's value leaves its optimization on: unset, or anything but
/// `0` / `off`. The value is trimmed first: `set LARP_OPT_COPY_BATCH=0 ` in a
/// `.cmd` keeps the space, and the switch must still turn the path off.
fn flag_on(value: Option<&std::ffi::OsStr>) -> bool {
    value
        .and_then(|v| v.to_str())
        .map(str::trim)
        .is_none_or(|v| v != "0" && !v.eq_ignore_ascii_case("off"))
}

/// `LARP_NOTE_BUFFER_BIT` (default on): a title slot made again with a
/// buffer view while its bit in `is_buffer` already says it holds one skips
/// the lock over the set of buffer slots and the set's insert, which would
/// find it there (the bit and the set change together, under that lock,
/// and every change of a slot's is under the slot's making lock). The slot
/// is still noted changed. `=0` takes the lock and inserts as before.
#[inline]
pub(crate) fn note_buffer_bit() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_NOTE_BUFFER_BIT", "buffer slots made again skip the set they are in")
}

/// `LARP_KEEP_SAME` (default on): a title slot made again of the resource
/// it already keeps leaves its reference as it is, as `keep_shown` does,
/// instead of swapping in a new reference to the same resource and retiring
/// the old one: the resource stays referenced by the slot throughout either
/// way. `=0` swaps and retires as before.
#[inline]
pub(crate) fn keep_same() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_KEEP_SAME", "slots made again of the resource they keep keep their reference")
}

/// `LARP_HELD_LATELY_WIDE` (default on): a host list notes the copies it
/// holds at 256 places, not 8, so a copy asked again takes the list's lock
/// and its map less often (`HostList::hold_copy`). `=0` restores the 8.
#[inline]
pub(crate) fn held_lately_wide() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_HELD_LATELY_WIDE", "list copies held noted at 256 places")
}

#[inline]
pub(crate) fn fast_heap_tables() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_FAST_HEAP_TABLES", "fast heap table cache")
}

#[inline]
pub(crate) fn opt_copy_batch() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_OPT_COPY_BATCH", "copy-upload batching & coalescing")
}

#[inline]
pub(crate) fn opt_view_mirror() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_OPT_VIEW_MIRROR", "descriptor view mirror fast path")
}

#[inline]
pub(crate) fn opt_list_reuse() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_OPT_LIST_REUSE", "command-list reset/recycle fast path")
}

#[inline]
pub(crate) fn opt_release_held() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "LARP_OPT_RELEASE_HELD",
        "non-blocking release_held + bounded COM reaper",
    )
}

/// An opt-in switch (default off): on only for `1`, `on`, `true` or `yes`
/// (trimmed, any case). Read once; logged at its first use.
#[inline]
pub(crate) fn env_opt_in(cell: &OnceLock<bool>, var: &str, label: &str) -> bool {
    *cell.get_or_init(|| {
        let on = opt_in(std::env::var_os(var).as_deref());
        tracing::info!(on, "perf: {label} ({var}, opt-in)");
        on
    })
}

/// Whether an opt-in switch's value turns it on.
fn opt_in(value: Option<&std::ffi::OsStr>) -> bool {
    value.and_then(|v| v.to_str()).map(str::trim).is_some_and(|v| {
        v == "1" || v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes")
    })
}

/// `LARP_SIDE_QUEUES_HIGH=1` (L37, default off): the copy queue and the fed
/// heap scatter's compute queue are made at `D3D12_COMMAND_QUEUE_PRIORITY_HIGH`
/// instead of normal. Every submission of the graphics queue waits on the
/// card for both (`Host::behind_copies`); run34/run35 traces show the
/// graphics queue held behind them 0.23-0.51 ms a frame while their lists
/// shared the card with the graphics queue's. Scheduling only: the same
/// lists, waits and signals, so the same bytes and pixels.
#[inline]
pub(crate) fn side_queues_high() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_opt_in(&ON, "LARP_SIDE_QUEUES_HIGH", "copy and fed heap scatter queues at high priority")
}

/// The priority a side queue (copy, fed heap scatter) is made with:
/// [`side_queues_high`]'s.
pub(crate) fn side_queue_priority() -> i32 {
    side_queue_priority_for(side_queues_high())
}

fn side_queue_priority_for(high: bool) -> i32 {
    use windows::Win32::Graphics::Direct3D12::{D3D12_COMMAND_QUEUE_PRIORITY_HIGH, D3D12_COMMAND_QUEUE_PRIORITY_NORMAL};
    if high { D3D12_COMMAND_QUEUE_PRIORITY_HIGH.0 } else { D3D12_COMMAND_QUEUE_PRIORITY_NORMAL.0 }
}

/// `LARP_STEP_PLAN_SKIP=1`: a list's submission-time steps skip the card
/// plan's per-step lookup when the submission planned nothing for the card
/// (`crate::host`'s `run_deferred`).
#[inline]
pub(crate) fn step_plan_skip() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_opt_in(&ON, "LARP_STEP_PLAN_SKIP", "skip empty card-plan lookups per step")
}

/// `LARP_ASK_SPANS_AT_RECORD=1`: each host list keeps, as it records, the
/// span of its refreshes per host copy, and the submission's one
/// write-watch asking takes those spans instead of walking every step.
#[inline]
pub(crate) fn ask_spans_at_record() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_opt_in(&ON, "LARP_ASK_SPANS_AT_RECORD", "refresh spans kept at record time for the write-watch asking")
}

/// `LARP_PIPELINE_NAME_ONCE=1`: a bind notes its pipeline's name only at
/// the list's first hold of that pipeline, and holds the pipeline and its
/// root signature under one lock.
#[inline]
pub(crate) fn pipeline_name_once() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_opt_in(&ON, "LARP_PIPELINE_NAME_ONCE", "pipeline name noted once per list")
}

/// `LARP_STEP_SUMMARY=1`: each host list keeps, as its steps are pushed, a
/// summary of them (a step that may write title memory anywhere, the title
/// ranges its CPU steps read or write, joined at the list's close, where its
/// shader-write declarations are, and per host copy the span it refreshes),
/// and the submission's checks against the flights in the air
/// (`crate::host`'s `late_blocked`, `plan_card_order`, `stale_under_flights`)
/// and its declared writes (`declared_writes`) read the summary instead of
/// walking every step of every list where the summary decides.
#[inline]
pub(crate) fn step_summary() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_opt_in(&ON, "LARP_STEP_SUMMARY", "per-list step summaries kept at record time for the submission's checks")
}

/// `LARP_BATCH_LAST_HIT=1`: a submission's refresh batch (`crate::host`'s
/// `Batch`) remembers the host copy it was last given and finds it again
/// without its index map (consecutive refreshes are mostly of one copy).
#[inline]
pub(crate) fn batch_last_hit() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_opt_in(&ON, "LARP_BATCH_LAST_HIT", "refresh batch remembers its last copy")
}

/// Whether to install the title's native fence wait detour on supported builds.
pub fn opt_fence_wait() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_OPT_FENCE_WAIT", "title fence wait")
}

#[inline]
pub(crate) fn opt_skip_untouched_lists() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "LARP_OPT_SKIP_UNTOUCHED_LISTS",
        "skip submitting untouched title command lists",
    )
}

#[cfg(test)]
mod tests {
    use super::{flag_on, opt_in};
    use std::ffi::OsStr;

    #[test]
    fn unset_or_other_values_leave_the_optimization_on() {
        assert!(flag_on(None));
        assert!(flag_on(Some(OsStr::new("1"))));
        assert!(flag_on(Some(OsStr::new("on"))));
        assert!(flag_on(Some(OsStr::new(""))));
    }

    #[test]
    fn side_queues_are_normal_priority_unless_asked_for() {
        use windows::Win32::Graphics::Direct3D12::{D3D12_COMMAND_QUEUE_PRIORITY_HIGH, D3D12_COMMAND_QUEUE_PRIORITY_NORMAL};
        assert_eq!(super::side_queue_priority_for(false), D3D12_COMMAND_QUEUE_PRIORITY_NORMAL.0);
        assert_eq!(super::side_queue_priority_for(true), D3D12_COMMAND_QUEUE_PRIORITY_HIGH.0);
    }

    #[test]
    fn opt_in_switches_are_off_unless_asked_for() {
        assert!(!opt_in(None));
        for v in ["", "0", "off", "no", "2", "enable"] {
            assert!(!opt_in(Some(OsStr::new(v))), "{v:?} should leave the switch off");
        }
        for v in ["1", "on", "ON", "true", "Yes", " 1 ", "1
"] {
            assert!(opt_in(Some(OsStr::new(v))), "{v:?} should turn the switch on");
        }
    }

    #[test]
    fn zero_or_off_turn_it_off_even_with_spaces() {
        for v in ["0", "off", "OFF", "Off", "0 ", " 0", "off ", "\t0\r\n"] {
            assert!(
                !flag_on(Some(OsStr::new(v))),
                "{v:?} should turn the flag off"
            );
        }
    }
}

/// `LARP_HEAP_REFRESH_BATCH` (default on): the heap pass asks its copies'
/// refreshes of the list under one take of the list's lock
/// (`HostList::refresh_batch`), in the same order and with the same holds,
/// notes and deferred refreshes as one `Shadow::refresh` each. `=0` asks
/// them one by one as before.
#[inline]
#[cfg_attr(feature = "diagnostics", allow(dead_code))]
pub(crate) fn heap_refresh_batch() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_HEAP_REFRESH_BATCH", "heap pass: copies' refreshes asked under one list lock")
}

/// `LARP_SPAN_BOUNDS` (default on): the heap pass's per-copy spans keep
/// their lowest beginning and highest end as views are put and taken, so a
/// pass reads them without walking each span's two B-trees (the same values
/// as their first and last keys). `=0` reads the trees as before.
#[inline]
pub(crate) fn span_bounds() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_SPAN_BOUNDS", "heap pass: copies' spans keep their bounds")
}

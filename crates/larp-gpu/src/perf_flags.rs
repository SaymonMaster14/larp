//! Environment-variable feature flags for GPU CPU-overhead optimizations.
//! Rendering-exact optimizations default to ON (`<FLAG>=0` or `<FLAG>=off`
//! disables them for A/B testing without rebuilding). Flags that trade visual
//! accuracy for frame-time consistency (such as `LARP_OPT_ASYNC_WORLD_PSOS`)
//! default to OFF (`<FLAG>=1` or `<FLAG>=on` enables them).

use std::sync::OnceLock;

#[inline]
pub(crate) fn env_bool(cell: &OnceLock<bool>, var: &str, label: &str) -> bool {
    *cell.get_or_init(|| {
        let on = flag_on(std::env::var_os(var).as_deref());
        tracing::info!(on, "perf: {label} ({var})");
        on
    })
}

#[allow(dead_code)]
#[inline]
pub(crate) fn env_bool_opt_in(cell: &OnceLock<bool>, var: &str, label: &str) -> bool {
    *cell.get_or_init(|| {
        let on = std::env::var_os(var)
            .and_then(|v| v.to_str().map(|s| s.trim().to_owned()))
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true"));
        tracing::info!(on, "perf: {label} ({var}, opt-in)");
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

/// Generation counter for live-toggled flags (constant `0` for env-var flags).
#[inline]
pub(crate) fn toggle_gen() -> u64 {
    0
}

/// Default ON (`LARP_OPT_ASYNC_WORLD_PSOS=0` disables): skips blocking
/// `wait_for()` for newly-seen non-lasting graphics PSOs during steady 3D
/// world rendering (`>= 30` consecutive frames with `>= 500` draws). Trades
/// brief missing first draws / momentary pop-in while background workers
/// compile for elimination of 1-2s shader-compile freezes; lasting/compute/
/// skin-bake pipelines still wait synchronously.
#[inline]
pub(crate) fn opt_async_world_psos() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "LARP_OPT_ASYNC_WORLD_PSOS",
        "async non-lasting graphics PSOs in steady open world",
    )
}

#[inline]
pub(crate) fn opt_async_copy() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "LARP_OPT_ASYNC_COPY",
        "async larp-copy worker + upload coalescing",
    )
}

#[inline]
pub(crate) fn opt_fast_bind() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "LARP_OPT_FAST_BIND",
        "heap_buffers cache + stand/stage_lists + dirty-root fast bind",
    )
}

#[inline]
pub(crate) fn opt_async_reset() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "LARP_OPT_ASYNC_RESET",
        "non-settling coalescing peek + async allocator reset + COM reaper",
    )
}

#[inline]
pub(crate) fn opt_tex_pool() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "LARP_OPT_TEX_POOL",
        "normal-priority reaper + texevents 32 MiB arena pool + lock fixes",
    )
}

#[inline]
pub(crate) fn opt_fast_stand() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "LARP_OPT_FAST_STAND",
        "4B TableScratch bump + memcmp stand + single-read decode + Memo::find_ref",
    )
}

#[inline]
pub(crate) fn opt_fast_views() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "LARP_OPT_FAST_VIEWS",
        "lock-free note_buffer bitmap + mirror_written + fast ExecuteIndirect/copy",
    )
}

#[inline]
pub(crate) fn opt_heapfeed_fast() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "LARP_OPT_HEAPFEED_FAST",
        "16-shard striped heapfeed arenas + zero-alloc outside + per-shard coalescing",
    )
}

#[inline]
pub(crate) fn opt_heap_pass_fast() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "LARP_OPT_HEAP_PASS_FAST",
        "async background heap_pass worker + zero-wait recording + submit barrier",
    )
}

#[inline]
pub(crate) fn opt_safecopy_private() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "LARP_OPT_SAFECOPY_PRIVATE",
        "in-place VEH safecopy on private RW XMemVirtualAlloc heaps + lock-free range lists",
    )
}

#[inline]
pub(crate) fn opt_heap_pass_par() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "LARP_OPT_HEAP_PASS_PAR",
        "parallel 4-thread heap_pass + skip ghost re-mark + reuse MadeOn copy",
    )
}

#[inline]
pub(crate) fn opt_heapfeed_64() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "LARP_OPT_HEAPFEED_64",
        "64-shard 16 KiB address-striped heapfeed arenas (eliminates bump-allocator shard collisions)",
    )
}

#[cfg(test)]
mod tests {
    use super::flag_on;
    use std::ffi::OsStr;

    #[test]
    fn unset_or_other_values_leave_the_optimization_on() {
        assert!(flag_on(None));
        assert!(flag_on(Some(OsStr::new("1"))));
        assert!(flag_on(Some(OsStr::new("on"))));
        assert!(flag_on(Some(OsStr::new(""))));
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

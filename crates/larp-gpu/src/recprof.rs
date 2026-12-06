//! Ultra-low-overhead opt-in release-mode CPU profiler (`LARP_RECPROF=1`).
//!
//! When `LARP_RECPROF` is unset or `0` (default), every hook compiles down to
//! a single relaxed `AtomicBool` load and exits immediately with zero clock
//! reads or locks. When `LARP_RECPROF=1`, it measures real release-mode CPU
//! breakdown across recording threads, `State::bind` sub-phases, `heap_pass`,
//! `heapfeed::written`, `copy_send`, `safecopy`, and `ReadProcessMemory`
//! callers without any `--features diagnostics` distortion.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

static INIT: OnceLock<bool> = OnceLock::new();
static ENABLED: AtomicBool = AtomicBool::new(false);

#[inline(always)]
pub(crate) fn on() -> bool {
    if ENABLED.load(Relaxed) {
        return true;
    }
    if INIT.get().is_some() {
        return false;
    }
    init_slow()
}

#[cold]
fn init_slow() -> bool {
    let v = *INIT.get_or_init(|| {
        let active = std::env::var_os("LARP_RECPROF")
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true"));
        if active {
            ENABLED.store(true, Relaxed);
            tracing::info!("recprof: release-mode CPU breakdown profiler enabled (LARP_RECPROF=1)");
        }
        active
    });
    v
}

#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum Op {
    ListWithState = 0,
    OpDrawIndexed,
    OpDraw,
    OpDispatch,
    OpExecIndirect,
    OpSetTargets,
    BindTotal,
    BindTableLists,
    BindUserData,
    BindRoots,
    BindHeapBuffers,
    BindInputs,
    HeapPass,
    RefreshHeapSpans,
    HeapFeedWritten,
    HeapFeedCopy,
    CopySend,
    SafeCopyInPlace,
    RpmSyscall,
    ShadowFound,
    HeapPassWait,
    SafeCopyFault,
}

const OPS: usize = 22;

const NAMES: [&str; OPS] = [
    "list::with_state",
    "draw_indexed",
    "draw",
    "dispatch",
    "execute_indirect",
    "set_targets",
    "bind::total",
    "bind::table_lists",
    "bind::user_data",
    "bind::roots",
    "bind::heap_buffers",
    "bind::inputs",
    "heap_pass",
    "refresh_heap_spans",
    "heapfeed::written",
    "heapfeed::copy",
    "copy_send",
    "safecopy::in_place",
    "ReadProcessMemory",
    "shadow::found",
    "heap_pass_wait",
    "safecopy::fault",
];

static FRAMES: AtomicU64 = AtomicU64::new(0);
static CALLS: [AtomicU64; OPS] = [const { AtomicU64::new(0) }; OPS];
static NS: [AtomicU64; OPS] = [const { AtomicU64::new(0) }; OPS];

#[inline(always)]
pub(crate) fn on_frame() {
    if on() {
        FRAMES.fetch_add(1, Relaxed);
    }
}

/// Top `ReadProcessMemory` callers when `LARP_RECPROF=1`:
/// `(file:line) -> (calls, bytes, ns)`.
static RPM_CALLERS: Mutex<Option<HashMap<String, (u64, u64, u64)>>> = Mutex::new(None);

pub(crate) struct Span {
    op: Op,
    started: Option<Instant>,
}

#[inline(always)]
pub(crate) fn span(op: Op) -> Span {
    let started = if on() { Some(Instant::now()) } else { None };
    Span { op, started }
}

impl Drop for Span {
    #[inline(always)]
    fn drop(&mut self) {
        if let Some(started) = self.started {
            let idx = self.op as usize;
            CALLS[idx].fetch_add(1, Relaxed);
            NS[idx].fetch_add(started.elapsed().as_nanos() as u64, Relaxed);
        }
    }
}

#[inline(always)]
pub(crate) fn record_rpm(caller: &'static std::panic::Location<'static>, src: usize, len: usize, started: Option<Instant>) {
    let Some(started) = started else { return };
    let ns = started.elapsed().as_nanos() as u64;
    CALLS[Op::RpmSyscall as usize].fetch_add(1, Relaxed);
    NS[Op::RpmSyscall as usize].fetch_add(ns, Relaxed);
    let key = format!("{}:{} ({})", caller.file(), caller.line(), crate::regions::brief(src));
    let mut map = RPM_CALLERS.lock().unwrap_or_else(|e| e.into_inner());
    let e = map.get_or_insert_with(HashMap::new).entry(key).or_insert((0, 0, 0));
    e.0 += 1;
    e.1 += len as u64;
    e.2 += ns;
}

pub(crate) fn report() {
    if !on() {
        return;
    }
    let frames = FRAMES.swap(0, Relaxed) as f64;
    if frames <= 0.0 {
        return;
    }
    let mut parts = Vec::with_capacity(OPS);
    for (i, name) in NAMES.iter().enumerate() {
        let calls = CALLS[i].swap(0, Relaxed);
        let ns = NS[i].swap(0, Relaxed);
        if calls == 0 {
            continue;
        }
        let ms_per_frame = ns as f64 / 1e6 / frames;
        let calls_per_frame = calls as f64 / frames;
        if ms_per_frame >= 0.05 {
            parts.push(format!("{name}={ms_per_frame:.2}ms({calls_per_frame:.0})"));
        }
    }
    if !parts.is_empty() {
        tracing::info!("recprof/frame (all threads summed): {}", parts.join(" | "));
    }
    let rpm_map = RPM_CALLERS.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(map) = rpm_map
        && !map.is_empty()
    {
        let mut rows: Vec<_> = map.into_iter().collect();
        rows.sort_by_key(|(_, (_, _, ns))| std::cmp::Reverse(*ns));
        let top: Vec<String> = rows
            .into_iter()
            .take(8)
            .map(|(k, (c, b, ns))| {
                format!(
                    "{k}: {:.2}ms {:.0}calls {:.2}MB",
                    ns as f64 / 1e6 / frames,
                    c as f64 / frames,
                    b as f64 / 1e6 / frames,
                )
            })
            .collect();
        tracing::info!("recprof RPM/frame: {}", top.join(" ; "));
    }
}

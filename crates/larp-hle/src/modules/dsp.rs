//! The console's audio DSP (`chad.dll`): streams that convolve blocks of
//! float samples with an impulse response (reverb), or run other block
//! transforms, on a coprocessor.
//!
//! A title connects once with a memory block for the DSP, activates
//! streams, and submits one command per block (gains, an input and an
//! output buffer). Activation hands back a status block whose second word is
//! the ticket of the last completed command and whose fourth is its result;
//! the title checks it one block later and treats a late command as an
//! overrun. Commands complete when submitted here.
//!
//! Mono 1024-sample convolution streams are computed on the CPU using
//! partitioned frequency-domain convolution with a 2048-point radix-2 FFT.
//! Unsupported stream kinds, channel counts, or block sizes output silence.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering, fence};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;

use super::xasync::E_INVALIDARG;
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleModule, hle_export};

const E_POINTER: HRESULT = 0x8000_4003_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;

const CONVOLUTION: u32 = 1;
/// Option bits that need a stereo stream, and one convolution refuses.
const STEREO_OPTIONS: u32 = 2 | 8;
const NOT_FOR_CONVOLUTION: u32 = 4;

const BLOCK_SIZE: usize = 1024;
const FFT_SIZE: usize = 2048;
const HALF_BINS: usize = 1024;
const FFT_LOG2: u32 = 11;
const IR_SENTINEL: u32 = 0xFFFF_ACE1;
const IFFT_SCALE: f32 = 2.0 / (FFT_SIZE as f32);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Complex {
    re: f32,
    im: f32,
}

impl Complex {
    const ZERO: Self = Self { re: 0.0, im: 0.0 };

    #[inline]
    fn conj(self) -> Self {
        Self {
            re: self.re,
            im: -self.im,
        }
    }

    #[inline]
    fn mul(self, rhs: Self) -> Self {
        Self {
            re: self.re * rhs.re - self.im * rhs.im,
            im: self.re * rhs.im + self.im * rhs.re,
        }
    }

    #[inline]
    fn mul_add_to(&self, rhs: Self, acc: &mut Self) {
        acc.re += self.re * rhs.re - self.im * rhs.im;
        acc.im += self.re * rhs.im + self.im * rhs.re;
    }
}

struct FftPlan {
    bit_rev: [u16; FFT_SIZE],
    fwd_twiddles: Vec<Complex>,
    inv_twiddles: Vec<Complex>,
}

static FFT_PLAN: OnceLock<FftPlan> = OnceLock::new();

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2,fma")]
unsafe fn mul_add_slice_avx2(acc: &mut [Complex], x: &[Complex], ir: &[Complex]) {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    let len = acc.len().min(x.len()).min(ir.len());
    let mut i = 0usize;
    let acc_ptr = acc.as_mut_ptr().cast::<f32>();
    let x_ptr = x.as_ptr().cast::<f32>();
    let ir_ptr = ir.as_ptr().cast::<f32>();
    while i + 4 <= len {
        let f = i * 2;
        // SAFETY: `Complex` is `#[repr(C)] { re: f32, im: f32 }`, and `i + 4 <= len`
        // bounds 8 `f32` elements inside all three slices.
        unsafe {
            let av = _mm256_loadu_ps(acc_ptr.add(f));
            let xv = _mm256_loadu_ps(x_ptr.add(f));
            let yv = _mm256_loadu_ps(ir_ptr.add(f));
            let x_re = _mm256_moveldup_ps(xv);
            let x_im = _mm256_movehdup_ps(xv);
            let y_sw = _mm256_permute_ps(yv, 0xB1);
            // Even lanes: x_re*y_re - x_im*y_im; odd lanes: x_re*y_im + x_im*y_re.
            let prod = _mm256_fmaddsub_ps(x_re, yv, _mm256_mul_ps(x_im, y_sw));
            _mm256_storeu_ps(acc_ptr.add(f), _mm256_add_ps(av, prod));
        }
        i += 4;
    }
    while i < len {
        x[i].mul_add_to(ir[i], &mut acc[i]);
        i += 1;
    }
}

#[inline]
fn mul_add_slice(acc: &mut [Complex], x: &[Complex], ir: &[Complex]) {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        static HAS_AVX2_FMA: OnceLock<bool> = OnceLock::new();
        let use_avx2 = *HAS_AVX2_FMA
            .get_or_init(|| is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma"));
        if use_avx2 {
            // SAFETY: runtime-verified AVX2 + FMA support.
            unsafe { mul_add_slice_avx2(acc, x, ir) };
            return;
        }
    }
    for ((dst, &xv), &irv) in acc.iter_mut().zip(x).zip(ir) {
        xv.mul_add_to(irv, dst);
    }
}
fn fft_plan() -> &'static FftPlan {
    FFT_PLAN.get_or_init(|| {
        let mut bit_rev = [0u16; FFT_SIZE];
        let shift = u16::BITS - FFT_LOG2;
        for i in 0..FFT_SIZE {
            bit_rev[i] = (i as u16).reverse_bits() >> shift;
        }
        let mut fwd_twiddles = Vec::with_capacity(FFT_SIZE - 1);
        let mut inv_twiddles = Vec::with_capacity(FFT_SIZE - 1);
        for stage in 0..FFT_LOG2 {
            let half = 1usize << stage;
            let len = (half << 1) as f64;
            for k in 0..half {
                let angle = 2.0 * std::f64::consts::PI * (k as f64) / len;
                let (sin, cos) = angle.sin_cos();
                fwd_twiddles.push(Complex {
                    re: cos as f32,
                    im: -sin as f32,
                });
                inv_twiddles.push(Complex {
                    re: cos as f32,
                    im: sin as f32,
                });
            }
        }
        FftPlan {
            bit_rev,
            fwd_twiddles,
            inv_twiddles,
        }
    })
}

/// In-place radix-2 DIT FFT (unnormalized for both forward and inverse).
fn fft(buf: &mut [Complex; FFT_SIZE], inverse: bool) {
    let plan = fft_plan();
    for i in 0..FFT_SIZE {
        let j = plan.bit_rev[i] as usize;
        if i < j {
            buf.swap(i, j);
        }
    }
    let twiddles_all = if inverse {
        &plan.inv_twiddles
    } else {
        &plan.fwd_twiddles
    };
    for stage in 0..FFT_LOG2 {
        let half = 1usize << stage;
        let step = half << 1;
        let twiddles = &twiddles_all[(half - 1)..(half - 1 + half)];
        for block_start in (0..FFT_SIZE).step_by(step) {
            for k in 0..half {
                let i0 = block_start + k;
                let i1 = i0 + half;
                let t = buf[i1].mul(twiddles[k]);
                let u = buf[i0];
                buf[i0] = Complex {
                    re: u.re + t.re,
                    im: u.im + t.im,
                };
                buf[i1] = Complex {
                    re: u.re - t.re,
                    im: u.im - t.im,
                };
            }
        }
    }
}

struct ConvolutionState {
    ir_partitions: Vec<Complex>,
    num_partitions: usize,
    ring: Vec<Complex>,
    ring_head: usize,
    fft_buf: Box<[Complex; FFT_SIZE]>,
}

impl ConvolutionState {
    /// Parses a partitioned frequency-domain IR for mono 1024-sample convolution.
    fn from_desc(desc: &StreamDesc) -> Option<Self> {
        let (kind, frames, channels, ir_floats, ir) =
            (desc.kind, desc.frames, desc.channels, desc.ir_floats, desc.ir);
        if kind != CONVOLUTION || channels != 1 || frames != BLOCK_SIZE as u32 || ir.is_null() {
            return None;
        }
        let mut num_partitions = (ir_floats as usize) / FFT_SIZE;
        if num_partitions == 0 {
            return None;
        }
        // SAFETY: `ir` is non-null and the title provides at least `ir_floats` f32 values.
        let ir_slice = unsafe { std::slice::from_raw_parts(ir, num_partitions * FFT_SIZE) };
        if ir_slice[(num_partitions - 1) * FFT_SIZE].to_bits() == IR_SENTINEL {
            num_partitions -= 1;
        }
        if num_partitions == 0 {
            return None;
        }
        let mut ir_partitions = Vec::with_capacity(num_partitions * HALF_BINS);
        for p in 0..num_partitions {
            let part = &ir_slice[p * FFT_SIZE..(p + 1) * FFT_SIZE];
            for b in 0..HALF_BINS {
                ir_partitions.push(Complex {
                    re: part[2 * b],
                    im: part[2 * b + 1],
                });
            }
        }
        Some(Self {
            ir_partitions,
            num_partitions,
            ring: vec![Complex::ZERO; num_partitions * HALF_BINS],
            ring_head: 0,
            fft_buf: Box::new([Complex::ZERO; FFT_SIZE]),
        })
    }

    fn process(&mut self, input: &[f32], output: &mut [f32], gains: [f32; 2]) {
        for i in 0..BLOCK_SIZE {
            self.fft_buf[i] = Complex {
                re: input[i],
                im: 0.0,
            };
        }
        self.fft_buf[BLOCK_SIZE..FFT_SIZE].fill(Complex::ZERO);

        fft(&mut self.fft_buf, false);

        let head = self.ring_head;
        let head_offset = head * HALF_BINS;
        self.ring[head_offset..head_offset + HALF_BINS]
            .copy_from_slice(&self.fft_buf[..HALF_BINS]);

        let split = head_offset + HALF_BINS;
        let (ring_first, ring_second) = self.ring.split_at(split);
        let (ir_first, ir_second) = self.ir_partitions.split_at(split);

        let acc = &mut self.fft_buf[..HALF_BINS];
        acc.fill(Complex::ZERO);
        for (ring_slice, ir_slice) in [(ring_first, ir_first), (ring_second, ir_second)] {
            for (x_part, ir_part) in ring_slice
                .chunks_exact(HALF_BINS)
                .rev()
                .zip(ir_slice.chunks_exact(HALF_BINS))
            {
                mul_add_slice(acc, x_part, ir_part);
            }
        }

        self.ring_head = if head + 1 == self.num_partitions {
            0
        } else {
            head + 1
        };

        self.fft_buf[HALF_BINS] = Complex::ZERO;
        for b in 1..HALF_BINS {
            self.fft_buf[FFT_SIZE - b] = self.fft_buf[b].conj();
        }

        fft(&mut self.fft_buf, true);

        let gain_start = gains[0];
        let gain_step = (gains[1] - gains[0]) / (BLOCK_SIZE as f32);
        for i in 0..BLOCK_SIZE {
            let gain = gain_start + gain_step * (i as f32);
            output[i] = self.fft_buf[BLOCK_SIZE + i].re * IFFT_SCALE * gain;
        }
    }
}

struct DspJob {
    stream: *mut Stream,
    input: *const f32,
    output: *mut f32,
    gains: [f32; 2],
    ticket: u32,
}

// SAFETY: `DspJob` pointers remain valid until `XDspDeactivate` drains `in_flight`
// to 0; all jobs for a given stream execute sequentially on the single DSP worker.
unsafe impl Send for DspJob {}

struct DspQueue {
    pending: VecDeque<DspJob>,
    shutdown: bool,
}

struct DspWorker {
    queue: Arc<(Mutex<DspQueue>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl DspWorker {
    fn spawn() -> Option<Self> {
        let queue = Arc::new((
            Mutex::new(DspQueue {
                pending: VecDeque::new(),
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let q = Arc::clone(&queue);
        let handle = std::thread::Builder::new()
            .name("larp DSP convolution".into())
            .spawn(move || {
                #[cfg(not(test))]
                super::audio::boost_audio_thread("larp DSP convolution");
                let mut batch: VecDeque<DspJob> = VecDeque::new();
                loop {
                    {
                        let mut guard = q.0.lock().unwrap_or_else(|e| e.into_inner());
                        while guard.pending.is_empty() && !guard.shutdown {
                            guard = q.1.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                        if guard.pending.is_empty() && guard.shutdown {
                            break;
                        }
                        std::mem::swap(&mut guard.pending, &mut batch);
                    }
                    while let Some(job) = batch.pop_front() {
                        // SAFETY: `XDspDeactivate` waits for `in_flight == 0` before
                        // freeing `Stream`, and only shared `&Stream` references are
                        // formed here and in `XDspSubmitCommand` (no `&mut Stream`
                        // aliasing).
                        unsafe {
                            let stream = &*job.stream;
                            {
                                let mut conv = stream
                                    .convolution
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                if let Some(conv) = conv.as_mut() {
                                    let input = std::slice::from_raw_parts(job.input, BLOCK_SIZE);
                                    let output =
                                        std::slice::from_raw_parts_mut(job.output, BLOCK_SIZE);
                                    conv.process(input, output, job.gains);
                                }
                            }
                            std::ptr::write_volatile(&raw mut (*stream.status).result, S_OK);
                            fence(Ordering::Release);
                            std::ptr::write_volatile(
                                &raw mut (*stream.status).completed,
                                job.ticket,
                            );
                            let (lock, cv) = &*stream.in_flight;
                            let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
                            *count -= 1;
                            if *count == 0 {
                                cv.notify_all();
                            }
                        }
                    }
                }
            })
            .ok()?;
        Some(Self {
            queue,
            handle: Some(handle),
        })
    }

    fn shutdown(&mut self) {
        {
            let mut guard = self.queue.0.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutdown = true;
            self.queue.1.notify_all();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn dsp_async_enabled() -> bool {
    if let Ok(v) = std::env::var("LARP_DSP_ASYNC")
        && matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no")
    {
        return false;
    }
    true
}

pub struct Dsp {
    max_streams: u32,
    active: Mutex<u32>,
    worker: Option<DspWorker>,
}

/// What activation describes.
#[repr(C, packed)]
pub struct StreamDesc {
    kind: u32,
    options: u32,
    frames: u32,
    channels: u32,
    ir_floats: u32,
    ir: *const f32,
}

/// The status block a stream's owner polls.
#[repr(C)]
pub struct Status {
    submitted: u32,
    completed: u32,
    reserved: u32,
    result: HRESULT,
}

pub struct Stream {
    dsp: *mut Dsp,
    frames: u32,
    channels: u32,
    /// Heap-allocated status block handed to the title (`Box::into_raw`); accessed
    /// only via volatile field writes so `XDspSubmitCommand` and `DspWorker` never
    /// create aliasing `&mut Status` references. Freed in `Drop` after `in_flight == 0`.
    status: *mut Status,
    submitted: AtomicU32,
    has_convolution: bool,
    convolution: Mutex<Option<ConvolutionState>>,
    in_flight: Arc<(Mutex<u32>, Condvar)>,
}

impl Stream {
    fn wait_in_flight(&self) {
        let (lock, cv) = &*self.in_flight;
        let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *count > 0 {
            count = cv.wait(count).unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if !self.status.is_null() {
            // SAFETY: allocated by `Box::into_raw` in `XDspActivate`, and
            // `XDspDeactivate` drained `in_flight` to 0 before dropping `Stream`.
            drop(unsafe { Box::from_raw(self.status) });
        }
    }
}

/// One block of work.
#[repr(C)]
pub struct Command {
    gains: [f32; 2],
    input: *const f32,
    output: *mut f32,
    reserved: u64,
}

pub extern "system" fn XDspConnectWithMaximumStreamLimit(
    base: *mut c_void,
    base_length: u32,
    ir_seconds: u32,
    max_streams: u32,
    max_channels: u32,
    out: *mut *mut Dsp,
) -> HRESULT {
    if base.is_null()
        || !(0x1_0000..=0x1F40_0000).contains(&base_length)
        || ir_seconds > 0x80
        || max_streams > 0x100
        || max_channels > 2
    {
        return E_INVALIDARG;
    }
    if out.is_null() {
        return E_POINTER;
    }
    let worker = if dsp_async_enabled() {
        DspWorker::spawn()
    } else {
        None
    };
    tracing::info!(
        base_length,
        ir_seconds,
        max_streams,
        max_channels,
        async_worker = worker.is_some(),
        "audio DSP: connected"
    );
    let dsp = Box::new(Dsp {
        max_streams,
        active: Mutex::new(0),
        worker,
    });
    // SAFETY: checked non-null.
    unsafe { out.write(Box::into_raw(dsp)) };
    S_OK
}

pub extern "system" fn XDspDisconnect(dsp: *mut Dsp) -> HRESULT {
    if dsp.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XDspConnectWithMaximumStreamLimit`; disconnected
    // once, after its streams.
    let mut dsp = unsafe { Box::from_raw(dsp) };
    if let Some(worker) = dsp.worker.as_mut() {
        worker.shutdown();
    }
    S_OK
}

fn valid(desc: &StreamDesc) -> bool {
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    let shape = if kind == CONVOLUTION {
        (1..=2).contains(&channels)
            && matches!(frames, 0x200 | 0x400)
            && options & NOT_FOR_CONVOLUTION == 0
    } else {
        channels == 1 && matches!(frames, 0x200 | 0x400 | 0x800)
    };
    shape && (options & STEREO_OPTIONS == 0 || channels == 2)
}

pub extern "system" fn XDspActivate(
    dsp: *mut Dsp,
    desc: *const StreamDesc,
    status: *mut *const Status,
    stream: *mut *mut Stream,
) -> HRESULT {
    if status.is_null() || stream.is_null() {
        return E_POINTER;
    }
    if dsp.is_null() || desc.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes its description.
    let desc = unsafe { &*desc };
    if !valid(desc) {
        return E_INVALIDARG;
    }
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    tracing::trace!(
        kind,
        options,
        frames,
        channels,
        "audio DSP stream: activated"
    );
    {
        // SAFETY: a connection from `XDspConnectWithMaximumStreamLimit`.
        let dsp = unsafe { &*dsp };
        let mut active = dsp.active.lock().unwrap_or_else(|e| e.into_inner());
        if *active >= dsp.max_streams {
            return E_OUTOFMEMORY;
        }
        *active += 1;
    }
    let conv = ConvolutionState::from_desc(desc);
    let status_ptr = Box::into_raw(Box::new(Status {
        submitted: 0,
        completed: 0,
        reserved: 0,
        result: S_OK,
    }));
    let new = Box::new(Stream {
        dsp,
        frames: desc.frames,
        channels: desc.channels,
        status: status_ptr,
        submitted: AtomicU32::new(0),
        has_convolution: conv.is_some(),
        convolution: Mutex::new(conv),
        in_flight: Arc::new((Mutex::new(0), Condvar::new())),
    });
    // SAFETY: checked non-null.
    unsafe {
        status.write(status_ptr);
        stream.write(Box::into_raw(new));
    }
    S_OK
}

pub extern "system" fn XDspDeactivate(stream: *mut Stream) -> HRESULT {
    if stream.is_null() {
        return E_INVALIDARG;
    }
    // Wait for any in-flight async convolution on this stream before dropping `Stream`.
    // SAFETY: made by `XDspActivate`; deactivated once.
    unsafe { &*stream }.wait_in_flight();
    // SAFETY: made by `XDspActivate`; deactivated once, and no worker references it now.
    let stream = unsafe { Box::from_raw(stream) };
    // SAFETY: the connection outlives its streams.
    let dsp = unsafe { &*stream.dsp };
    *dsp.active.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
    S_OK
}

/// Processes one block and publishes completion: mono 1024-sample convolution
/// runs asynchronously on the DSP worker thread when enabled (with AVX2+FMA);
/// unsupported modes write silence inline.
pub extern "system" fn XDspSubmitCommand(
    stream: *mut Stream,
    command: *const Command,
    ticket: *mut u32,
) -> HRESULT {
    if stream.is_null() || command.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a stream from `XDspActivate`, the title's command, and its live connection.
    let (stream_ref, command, dsp) = unsafe { (&*stream, &*command, &*(*stream).dsp) };
    let next = stream_ref.submitted.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    if !command.output.is_null()
        && !command.input.is_null()
        && stream_ref.has_convolution
        && let Some(worker) = &dsp.worker
    {
        // SAFETY: title polls `status.completed` on the following block; publish
        // `submitted` and hand the convolution work off to the DSP worker.
        unsafe {
            std::ptr::write_volatile(&raw mut (*stream_ref.status).submitted, next);
        }
        if !ticket.is_null() {
            // SAFETY: optional out parameter.
            unsafe { ticket.write(next) };
        }
        {
            let (lock, _) = &*stream_ref.in_flight;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        }
        let job = DspJob {
            stream,
            input: command.input,
            output: command.output,
            gains: command.gains,
            ticket: next,
        };
        let mut guard = worker.queue.0.lock().unwrap_or_else(|e| e.into_inner());
        guard.pending.push_back(job);
        worker.queue.1.notify_one();
        return S_OK;
    }

    // Drain any prior async command on this stream so inline completion stays ordered.
    stream_ref.wait_in_flight();

    if !command.output.is_null() {
        let mut conv = stream_ref
            .convolution
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(conv) = conv.as_mut()
            && !command.input.is_null()
        {
            // SAFETY: mono 1024-sample convolution stream; title provides one
            // `BLOCK_SIZE` input block and one `BLOCK_SIZE` output block.
            let (input, output) = unsafe {
                (
                    std::slice::from_raw_parts(command.input, BLOCK_SIZE),
                    std::slice::from_raw_parts_mut(command.output, BLOCK_SIZE),
                )
            };
            conv.process(input, output, command.gains);
        } else {
            let samples = (stream_ref.frames * stream_ref.channels) as usize;
            // SAFETY: the title's output buffer holds one block of the stream.
            unsafe { std::ptr::write_bytes(command.output, 0, samples) };
        }
    }
    // SAFETY: the status block is read by title code on other threads; the
    // release fence ensures output samples are visible before `completed`.
    unsafe {
        std::ptr::write_volatile(&raw mut (*stream_ref.status).submitted, next);
        std::ptr::write_volatile(&raw mut (*stream_ref.status).result, S_OK);
        fence(Ordering::Release);
        std::ptr::write_volatile(&raw mut (*stream_ref.status).completed, next);
    }
    if !ticket.is_null() {
        // SAFETY: optional out parameter.
        unsafe { ticket.write(next) };
    }
    S_OK
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "dsp",
        dlls: &["chad.dll"],
        exports: vec![
            hle_export!(XDspConnectWithMaximumStreamLimit),
            hle_export!(XDspDisconnect),
            hle_export!(XDspActivate),
            hle_export!(XDspDeactivate),
            hle_export!(XDspSubmitCommand),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_desc(kind: u32, frames: u32, channels: u32, ir: &[f32]) -> StreamDesc {
        StreamDesc {
            kind,
            options: 0,
            frames,
            channels,
            ir_floats: ir.len() as u32,
            ir: if ir.is_empty() {
                std::ptr::null()
            } else {
                ir.as_ptr()
            },
        }
    }

    #[test]
    fn convolution_bin_scale_and_gain_ramp() {
        let mut ir = vec![0.0f32; FFT_SIZE];
        ir[2 * 4] = 1.0;

        let desc = make_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &ir);
        let mut conv = ConvolutionState::from_desc(&desc).expect("mono 1024 convolution");

        let mut input = vec![0.0f32; BLOCK_SIZE];
        input[0] = 1.0;
        let mut output = vec![0.0f32; BLOCK_SIZE];

        conv.process(&input, &mut output, [0.25, 0.75]);

        for (i, &sample) in output.iter().enumerate() {
            let n = (BLOCK_SIZE + i) as f32;
            let gain = 0.25 + 0.5 * (i as f32 / BLOCK_SIZE as f32);
            let expected =
                2.0 * (2.0 * std::f32::consts::PI * 4.0 * n / FFT_SIZE as f32).cos()
                    * IFFT_SCALE
                    * gain;
            assert!(
                (sample - expected).abs() < 1e-5,
                "sample {i}: got {sample}, expected {expected}"
            );
        }
    }

    #[test]
    fn ir_sentinel_skips_final_partition() {
        let mut ir = vec![0.0f32; 2 * FFT_SIZE];
        ir[FFT_SIZE] = f32::from_bits(IR_SENTINEL);
        ir[FFT_SIZE + 2 * 4] = 1.0;

        let desc = make_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &ir);
        let mut conv = ConvolutionState::from_desc(&desc).expect("1 valid partition remains");
        assert_eq!(conv.num_partitions, 1);

        let mut impulse = vec![0.0f32; BLOCK_SIZE];
        impulse[0] = 1.0;
        let zeros = vec![0.0f32; BLOCK_SIZE];
        let mut output = vec![1.0f32; BLOCK_SIZE];

        conv.process(&impulse, &mut output, [1.0, 1.0]);
        assert!(output.iter().all(|&s| s.abs() < 1e-6));

        conv.process(&zeros, &mut output, [1.0, 1.0]);
        assert!(output.iter().all(|&s| s.abs() < 1e-6));

        let mut only_sentinel = vec![0.0f32; FFT_SIZE];
        only_sentinel[0] = f32::from_bits(IR_SENTINEL);
        let empty_desc = make_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &only_sentinel);
        assert!(ConvolutionState::from_desc(&empty_desc).is_none());
    }

    #[test]
    fn spectrum_ring_delays_by_partition() {
        let mut ir = vec![0.0f32; 2 * FFT_SIZE];
        ir[FFT_SIZE + 2 * 4] = 1.0;

        let desc = make_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &ir);
        let mut conv = ConvolutionState::from_desc(&desc).expect("2-partition convolution");

        let mut impulse = vec![0.0f32; BLOCK_SIZE];
        impulse[0] = 1.0;
        let zeros = vec![0.0f32; BLOCK_SIZE];
        let mut output = vec![0.0f32; BLOCK_SIZE];

        conv.process(&impulse, &mut output, [1.0, 1.0]);
        assert!(output.iter().all(|&s| s.abs() < 1e-6));

        conv.process(&zeros, &mut output, [1.0, 1.0]);
        for (i, &sample) in output.iter().enumerate() {
            let n = (BLOCK_SIZE + i) as f32;
            let expected =
                2.0 * (2.0 * std::f32::consts::PI * 4.0 * n / FFT_SIZE as f32).cos() * IFFT_SCALE;
            assert!(
                (sample - expected).abs() < 1e-5,
                "delayed sample {i}: got {sample}, expected {expected}"
            );
        }

        conv.process(&zeros, &mut output, [1.0, 1.0]);
        assert!(output.iter().all(|&s| s.abs() < 1e-6));
    }

    #[test]
    fn unsupported_modes_output_silence_and_publish_completion() {
        let mut dsp_mem = vec![0u8; 0x1_0000];
        let mut dsp = std::ptr::null_mut();
        let hr = XDspConnectWithMaximumStreamLimit(
            dsp_mem.as_mut_ptr().cast(),
            dsp_mem.len() as u32,
            1,
            4,
            2,
            &mut dsp,
        );
        assert_eq!(hr, S_OK);
        assert!(!dsp.is_null());

        for (kind, channels) in [(CONVOLUTION, 2), (2, 1)] {
            let desc = make_desc(kind, BLOCK_SIZE as u32, channels, &[]);
            let mut status_ptr = std::ptr::null();
            let mut stream = std::ptr::null_mut();
            assert_eq!(
                XDspActivate(dsp, &desc, &mut status_ptr, &mut stream),
                S_OK
            );
            assert!(!status_ptr.is_null());
            assert!(!stream.is_null());

            let samples = BLOCK_SIZE * channels as usize;
            let input = vec![1.0f32; samples];
            let mut output = vec![1.0f32; samples];
            let cmd = Command {
                gains: [1.0, 1.0],
                input: input.as_ptr(),
                output: output.as_mut_ptr(),
                reserved: 0,
            };
            let mut ticket = 0u32;
            assert_eq!(XDspSubmitCommand(stream, &cmd, &mut ticket), S_OK);
            assert_eq!(ticket, 1);
            assert!(output.iter().all(|&s| s == 0.0));

            // SAFETY: `status_ptr` points to the stream's live status block until deactivation.
            let status = unsafe { &*status_ptr };
            assert_eq!(status.submitted, 1);
            assert_eq!(status.completed, 1);
            assert_eq!(status.result, S_OK);

            assert_eq!(XDspDeactivate(stream), S_OK);
        }

        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn async_convolution_publishes_ticket_and_deactivates_cleanly() {
        let mut ir = vec![0.0f32; FFT_SIZE];
        ir[2 * 4] = 1.0;

        let mut dsp_mem = vec![0u8; 0x1_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                dsp_mem.as_mut_ptr().cast(),
                dsp_mem.len() as u32,
                1,
                4,
                1,
                &mut dsp,
            ),
            S_OK
        );

        let desc = make_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &ir);
        let mut status_ptr = std::ptr::null();
        let mut stream = std::ptr::null_mut();
        assert_eq!(XDspActivate(dsp, &desc, &mut status_ptr, &mut stream), S_OK);

        let mut input = vec![0.0f32; BLOCK_SIZE];
        input[0] = 1.0;
        let mut output = vec![0.0f32; BLOCK_SIZE];
        let cmd = Command {
            gains: [0.25, 0.75],
            input: input.as_ptr(),
            output: output.as_mut_ptr(),
            reserved: 0,
        };
        let mut ticket = 0u32;
        assert_eq!(XDspSubmitCommand(stream, &cmd, &mut ticket), S_OK);
        assert_eq!(ticket, 1);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        // SAFETY: `status_ptr` stays valid until `XDspDeactivate`.
        while unsafe { std::ptr::read_volatile(&(*status_ptr).completed) } < ticket {
            assert!(std::time::Instant::now() < deadline, "DSP worker timed out");
            std::thread::yield_now();
        }
        fence(Ordering::Acquire);

        for (i, &sample) in output.iter().enumerate() {
            let n = (BLOCK_SIZE + i) as f32;
            let gain = 0.25 + 0.5 * (i as f32 / BLOCK_SIZE as f32);
            let expected =
                2.0 * (2.0 * std::f32::consts::PI * 4.0 * n / FFT_SIZE as f32).cos()
                    * IFFT_SCALE
                    * gain;
            assert!(
                (sample - expected).abs() < 1e-5,
                "async sample {i}: got {sample}, expected {expected}"
            );
        }

        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn mul_add_slice_matches_scalar_reference() {
        let mut acc_fast = vec![Complex::ZERO; HALF_BINS];
        let mut acc_ref = vec![Complex::ZERO; HALF_BINS];
        let x: Vec<Complex> = (0..HALF_BINS)
            .map(|i| Complex {
                re: (i as f32 * 0.13).sin(),
                im: (i as f32 * 0.29).cos(),
            })
            .collect();
        let ir: Vec<Complex> = (0..HALF_BINS)
            .map(|i| Complex {
                re: (i as f32 * 0.07).cos(),
                im: -(i as f32 * 0.19).sin(),
            })
            .collect();

        mul_add_slice(&mut acc_fast, &x, &ir);
        for ((dst, &xv), &irv) in acc_ref.iter_mut().zip(&x).zip(&ir) {
            xv.mul_add_to(irv, dst);
        }
        for i in 0..HALF_BINS {
            assert!((acc_fast[i].re - acc_ref[i].re).abs() < 1e-5, "bin {i} re");
            assert!((acc_fast[i].im - acc_ref[i].im).abs() < 1e-5, "bin {i} im");
        }
    }
}

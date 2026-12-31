//! One frame or a no-change reply per poll. Input can also flow upstream
//! while the previous image is still in transit.
use super::*;

pub const POLL: u16 = 32;
pub const IDLE: u16 = 33;
pub const INPUT: u16 = 46;
pub const ASSIST: u16 = 92;
pub const MAX_INPUT: usize = 128;
pub const MAX_ASSISTANTS: usize = 16;
const LZ4: u32 = 1;
const ZSTD: u32 = 2;
const CODEC_MASK: u32 = 0b11;
const ROW_DELTA: u32 = 4;
pub const ZSTD_STREAM: u32 = 8;
pub const ZSTD_STREAM_RESET: u32 = 16;
pub const LZ4_BLOCKS: u32 = 32;
pub const LZ4_FINE_BLOCKS: u32 = 64;

// The raw frame length (plus LZ4_FINE_BLOCKS when negotiated) fixes both block
// count and output offsets. No table of peer-supplied offsets, dictionary, or
// cross-frame state.
const BLOCK_MIN: usize = 1024 * 1024;
const FINE_BLOCK_MIN: usize = 256 * 1024;
const MAX_BLOCKS: usize = 6;
const MAX_RETAINED_BLOCK_BYTES: usize = 32 * 1024 * 1024;

fn block_size_with_min(len: usize, min_block: usize) -> Option<usize> {
    let count = (len / min_block).min(MAX_BLOCKS);
    (count >= 2).then(|| len.div_ceil(count))
}

#[cfg(test)]
fn block_size(len: usize) -> Option<usize> {
    block_size_with_min(len, BLOCK_MIN)
}

fn select_block_size(len: usize, allow_coarse: bool, allow_fine: bool) -> Option<(usize, u32)> {
    if !allow_coarse {
        return None;
    }
    let coarse = block_size_with_min(len, BLOCK_MIN);
    if allow_fine {
        let fine = block_size_with_min(len, FINE_BLOCK_MIN);
        if fine.is_some() && fine != coarse {
            return fine.map(|b| (b, LZ4 | LZ4_BLOCKS | LZ4_FINE_BLOCKS));
        }
    }
    coarse.map(|b| (b, LZ4 | LZ4_BLOCKS))
}

enum Lz4Job {
    Compress {
        idx: usize,
        raw: std::sync::Arc<Vec<u8>>,
        start: usize,
        end: usize,
        bound: usize,
        buf: Vec<u8>,
    },
    Decompress {
        idx: usize,
        payload: std::sync::Arc<Vec<u8>>,
        start: usize,
        end: usize,
        dst_len: usize,
        buf: Vec<u8>,
    },
}

struct Lz4JobResult {
    idx: usize,
    len_or_ok: usize,
    ok: bool,
    buf: Vec<u8>,
}

struct Lz4PoolInner {
    pending: usize,
    jobs: Vec<Lz4Job>,
    results: [Option<Lz4JobResult>; MAX_BLOCKS],
}

struct Lz4PoolState {
    inner: std::sync::Mutex<Lz4PoolInner>,
    work_cv: std::sync::Condvar,
    done_cv: std::sync::Condvar,
}

struct Lz4WorkerPool {
    lock: std::sync::Mutex<()>,
    state: std::sync::Arc<Lz4PoolState>,
    workers: usize,
}

fn run_lz4_job(job: Lz4Job) -> Lz4JobResult {
    match job {
        Lz4Job::Compress {
            idx,
            raw,
            start,
            end,
            bound,
            mut buf,
        } => {
            if buf.len() < bound {
                buf.resize(bound, 0);
            }
            let input = &raw[start..end];
            let mut len = input.len();
            if let Ok(n) = lz4_flex::block::compress_into(input, &mut buf[..bound]) {
                len = n.min(input.len());
            }
            drop(raw);
            Lz4JobResult {
                idx,
                len_or_ok: len,
                ok: true,
                buf,
            }
        }
        Lz4Job::Decompress {
            idx,
            payload,
            start,
            end,
            dst_len,
            mut buf,
        } => {
            if buf.len() < dst_len {
                buf.resize(dst_len, 0);
            }
            let data = &payload[start..end];
            let ok = unpack_one_block(data, &mut buf[..dst_len]).is_ok();
            drop(payload);
            Lz4JobResult {
                idx,
                len_or_ok: dst_len,
                ok,
                buf,
            }
        }
    }
}

fn finish_lz4_job(state: &Lz4PoolState, res: Lz4JobResult) {
    let mut g = state.inner.lock().unwrap_or_else(|e| e.into_inner());
    let idx = res.idx;
    if idx < MAX_BLOCKS {
        g.results[idx] = Some(res);
    }
    if g.pending > 0 {
        g.pending -= 1;
        if g.pending == 0 {
            state.done_cv.notify_one();
        }
    }
}

fn execute_lz4_job(state: &Lz4PoolState, job: Lz4Job) {
    let idx = match &job {
        Lz4Job::Compress { idx, .. } | Lz4Job::Decompress { idx, .. } => *idx,
    };
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_lz4_job(job)));
    let res = outcome.unwrap_or(Lz4JobResult {
        idx,
        len_or_ok: 0,
        ok: false,
        buf: Vec::new(),
    });
    finish_lz4_job(state, res);
}

fn lz4_worker_pool() -> &'static Lz4WorkerPool {
    static POOL: std::sync::OnceLock<Lz4WorkerPool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let state = std::sync::Arc::new(Lz4PoolState {
            inner: std::sync::Mutex::new(Lz4PoolInner {
                pending: 0,
                jobs: Vec::with_capacity(MAX_BLOCKS),
                results: [const { None }; MAX_BLOCKS],
            }),
            work_cv: std::sync::Condvar::new(),
            done_cv: std::sync::Condvar::new(),
        });
        let target = std::thread::available_parallelism()
            .map_or(0, |n| n.get().saturating_sub(1))
            .min(MAX_BLOCKS - 1);
        let mut workers = 0usize;
        for i in 0..target {
            let st = std::sync::Arc::clone(&state);
            if std::thread::Builder::new()
                .name(format!("xb-lz4-{i}"))
                .spawn(move || {
                    loop {
                        let job = {
                            let mut g = st.inner.lock().unwrap_or_else(|e| e.into_inner());
                            while g.jobs.is_empty() {
                                g = st.work_cv.wait(g).unwrap_or_else(|e| e.into_inner());
                            }
                            g.jobs.pop()
                        };
                        if let Some(job) = job {
                            execute_lz4_job(&st, job);
                        }
                    }
                })
                .is_ok()
            {
                workers += 1;
            }
        }
        Lz4WorkerPool {
            lock: std::sync::Mutex::new(()),
            state,
            workers,
        }
    })
}

fn run_lz4_batch(jobs: Vec<Lz4Job>) -> [Option<Lz4JobResult>; MAX_BLOCKS] {
    let pool = lz4_worker_pool();
    let count = jobs.len();
    let mut g = pool.state.inner.lock().unwrap_or_else(|e| e.into_inner());
    g.pending = count;
    g.results = [const { None }; MAX_BLOCKS];
    g.jobs.clear();
    // Reverse order so `pop()` hands out block 0 first.
    g.jobs.extend(jobs.into_iter().rev());
    pool.state.work_cv.notify_all();
    drop(g);

    loop {
        let next = {
            let mut g = pool.state.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.jobs.pop()
        };
        let Some(job) = next else {
            break;
        };
        execute_lz4_job(&pool.state, job);
    }

    let mut g = pool.state.inner.lock().unwrap_or_else(|e| e.into_inner());
    while g.pending > 0 {
        g = pool
            .state
            .done_cv
            .wait(g)
            .unwrap_or_else(|e| e.into_inner());
    }
    std::mem::replace(&mut g.results, [const { None }; MAX_BLOCKS])
}

fn total_block_cap(block_bufs: &[Vec<u8>; MAX_BLOCKS]) -> usize {
    block_bufs
        .iter()
        .fold(0usize, |acc, b| acc.saturating_add(b.capacity()))
}

fn reset_block_bufs(block_bufs: &mut [Vec<u8>; MAX_BLOCKS]) {
    for buf in block_bufs {
        *buf = Vec::new();
    }
}

fn enforce_block_budget(retain: bool, block_bufs: &mut [Vec<u8>; MAX_BLOCKS]) {
    if !retain || total_block_cap(block_bufs) > MAX_RETAINED_BLOCK_BYTES {
        reset_block_bufs(block_bufs);
    }
}

fn enforce_lz4_scratch_budget(
    retain: bool,
    dec_in: &mut Vec<u8>,
    block_bufs: &mut [Vec<u8>; MAX_BLOCKS],
) {
    enforce_block_budget(retain, block_bufs);
    if !retain
        || dec_in
            .capacity()
            .saturating_add(total_block_cap(block_bufs))
            > MAX_RETAINED_BLOCK_BYTES
    {
        *dec_in = Vec::new();
    }
}

fn pack_blocks(
    raw: &mut Vec<u8>,
    block: usize,
    block_bufs: &mut [Vec<u8>; MAX_BLOCKS],
    use_pool: bool,
) -> Option<Vec<u8>> {
    let raw_len = raw.len();
    let bound = lz4_flex::block::get_maximum_output_size(block);
    let count = raw_len.div_ceil(block);
    debug_assert!((2..=MAX_BLOCKS).contains(&count));
    let retain = count.saturating_mul(bound) <= MAX_RETAINED_BLOCK_BYTES;
    let mut lengths = [0usize; MAX_BLOCKS];

    if use_pool {
        let pool = lz4_worker_pool();
        if pool.workers >= 1
            && let Ok(_guard) = pool.lock.try_lock()
        {
            let raw_arc = std::sync::Arc::new(std::mem::take(raw));
            let mut jobs = Vec::with_capacity(count);
            for (i, slot) in block_bufs.iter_mut().enumerate().take(count) {
                let start = i * block;
                let end = (start + block).min(raw_len);
                jobs.push(Lz4Job::Compress {
                    idx: i,
                    raw: std::sync::Arc::clone(&raw_arc),
                    start,
                    end,
                    bound,
                    buf: std::mem::take(slot),
                });
            }
            let mut results = run_lz4_batch(jobs);
            *raw = std::sync::Arc::try_unwrap(raw_arc).unwrap_or_else(|a| (*a).clone());
            for i in 0..count {
                let start = i * block;
                let end = (start + block).min(raw_len);
                let input_len = end - start;
                if let Some(res) = results[i].take() {
                    lengths[i] = if res.ok {
                        res.len_or_ok.min(input_len)
                    } else {
                        input_len
                    };
                    // Always keep res.buf until packet assembly finishes; oversized
                    // buffers are released right after assembly when !retain.
                    block_bufs[i] = res.buf;
                } else {
                    lengths[i] = input_len;
                }
            }
        } else {
            // Pool busy or single-core: compress serially to avoid oversubscription.
            for (i, (input, len)) in raw.chunks(block).zip(&mut lengths).enumerate() {
                let buf = &mut block_bufs[i];
                if buf.len() < bound {
                    buf.resize(bound, 0);
                }
                *len = lz4_flex::block::compress_into(input, &mut buf[..bound])
                    .map_or(input.len(), |n| n.min(input.len()));
            }
        }
    } else {
        // Scoped threads for explicit library callers and equivalence tests.
        for slot in block_bufs.iter_mut().take(count) {
            if slot.len() < bound {
                slot.resize(bound, 0);
            }
        }
        let (first_in, rest_in) = raw.split_at(block.min(raw_len));
        let (first_buf, rest_bufs) = block_bufs.split_first_mut().unwrap();
        let (first_len, rest_lens) = lengths.split_first_mut().unwrap();
        std::thread::scope(|scope| {
            for ((input, output), len) in rest_in
                .chunks(block)
                .zip(rest_bufs.iter_mut())
                .zip(rest_lens.iter_mut())
            {
                *len = input.len();
                let out_slice = &mut output[..bound];
                let _ = std::thread::Builder::new().spawn_scoped(scope, move || {
                    if let Ok(n) = lz4_flex::block::compress_into(input, out_slice) {
                        *len = n.min(input.len());
                    }
                });
            }
            *first_len = lz4_flex::block::compress_into(first_in, &mut first_buf[..bound])
                .map_or(first_in.len(), |n| n.min(first_in.len()));
        });
    }

    let n = 4 + 4 * count + lengths[..count].iter().sum::<usize>();
    let body = if n < raw_len {
        let mut out = Vec::with_capacity(n);
        out.extend_from_slice(&(raw_len as u32).to_le_bytes());
        for (i, input) in raw.chunks(block).enumerate() {
            let len = lengths[i];
            out.extend_from_slice(&(len as u32).to_le_bytes());
            out.extend_from_slice(if len == input.len() {
                input
            } else {
                &block_bufs[i][..len]
            });
        }
        Some(out)
    } else {
        None
    };
    enforce_block_budget(retain, block_bufs);
    body
}

fn unpack_one_block(data: &[u8], dst: &mut [u8]) -> Result<()> {
    if data.len() == dst.len() {
        dst.copy_from_slice(data);
        Ok(())
    } else if lz4_flex::block::decompress_into(data, dst).map_err(|_| Error::Length)? != dst.len() {
        Err(Error::Length)
    } else {
        Ok(())
    }
}

/// Process-wide cap on concurrent parallel `LZ4_BLOCKS` decompressions; extra sessions decode serially.
const MAX_PARALLEL_LZ4_DECODES: usize = 1;
static ACTIVE_PARALLEL_LZ4_DECODES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

struct ParallelSlot;

impl Drop for ParallelSlot {
    fn drop(&mut self) {
        ACTIVE_PARALLEL_LZ4_DECODES.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

fn try_parallel_slot() -> Option<ParallelSlot> {
    let mut cur = ACTIVE_PARALLEL_LZ4_DECODES.load(std::sync::atomic::Ordering::Acquire);
    while cur < MAX_PARALLEL_LZ4_DECODES {
        match ACTIVE_PARALLEL_LZ4_DECODES.compare_exchange_weak(
            cur,
            cur + 1,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        ) {
            Ok(_) => return Some(ParallelSlot),
            Err(observed) => cur = observed,
        }
    }
    None
}

/// Pre-validates every block header, length bound, and trailing byte before
/// touching `out` or dispatching workers. The pooled parallel path also
/// verifies every block decompresses to its exact length before writing to
/// `out`; serial/scoped fallback paths may partially write `out` on a payload
/// error (returning `Err` so callers discard `out`). Returns `true` when
/// multi-threaded decompression ran.
fn unpack_blocks(
    payload: &[u8],
    out: &mut [u8],
    fine: bool,
    parallel: bool,
    use_pool: bool,
    dec_in: &mut Vec<u8>,
    block_bufs: &mut [Vec<u8>; MAX_BLOCKS],
) -> Result<bool> {
    let min_block = if fine { FINE_BLOCK_MIN } else { BLOCK_MIN };
    let block = block_size_with_min(out.len(), min_block).ok_or(Error::Length)?;
    let mut ranges: [(usize, usize); MAX_BLOCKS] = [(0, 0); MAX_BLOCKS];
    let mut dst_lens: [usize; MAX_BLOCKS] = [0; MAX_BLOCKS];
    let mut count = 0usize;
    let mut r = Reader::new(payload);
    let mut offset = 0usize;
    for dst in out.chunks(block) {
        let n = r.u32()? as usize;
        offset += 4;
        if n == 0 || n > dst.len() {
            return Err(Error::Length);
        }
        let _ = r.take(n)?;
        ranges[count] = (offset, offset + n);
        offset += n;
        dst_lens[count] = dst.len();
        count += 1;
    }
    r.end()?;

    let serial_unpack = |out: &mut [u8]| -> Result<bool> {
        for (i, dst) in out.chunks_mut(block).enumerate() {
            let (start, end) = ranges[i];
            unpack_one_block(&payload[start..end], dst)?;
        }
        Ok(false)
    };
    let workers = if parallel && count >= 2 {
        std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(count)
            .min(MAX_BLOCKS)
    } else {
        1
    };
    if workers < 2 {
        return serial_unpack(out);
    }
    let Some(_slot) = try_parallel_slot() else {
        return serial_unpack(out);
    };

    if use_pool {
        let pool = lz4_worker_pool();
        if pool.workers >= 1
            && let Ok(_guard) = pool.lock.try_lock()
        {
            dec_in.clear();
            dec_in.extend_from_slice(payload);
            let payload_arc = std::sync::Arc::new(std::mem::take(dec_in));
            let retain = count.saturating_mul(block) <= MAX_RETAINED_BLOCK_BYTES;
            let mut jobs = Vec::with_capacity(count);
            for i in 0..count {
                let (start, end) = ranges[i];
                jobs.push(Lz4Job::Decompress {
                    idx: i,
                    payload: std::sync::Arc::clone(&payload_arc),
                    start,
                    end,
                    dst_len: dst_lens[i],
                    buf: std::mem::take(&mut block_bufs[i]),
                });
            }
            let mut results = run_lz4_batch(jobs);
            *dec_in = std::sync::Arc::try_unwrap(payload_arc).unwrap_or_else(|a| (*a).clone());

            let mut all_ok = true;
            for i in 0..count {
                if let Some(res) = results[i].take() {
                    if !res.ok {
                        all_ok = false;
                    }
                    // Always keep res.buf until all blocks succeed and are copied out.
                    block_bufs[i] = res.buf;
                } else {
                    all_ok = false;
                }
            }
            if all_ok {
                for (i, dst) in out.chunks_mut(block).enumerate() {
                    dst.copy_from_slice(&block_bufs[i][..dst.len()]);
                }
            }
            enforce_lz4_scratch_budget(retain, dec_in, block_bufs);
            if !all_ok {
                return Err(Error::Length);
            }
            return Ok(true);
        }
        return serial_unpack(out);
    }

    let queue = std::sync::Mutex::new(
        out.chunks_mut(block)
            .zip(&ranges[..count])
            .rev()
            .collect::<Vec<_>>(),
    );
    let failed = std::sync::atomic::AtomicBool::new(false);
    let spawned = std::sync::atomic::AtomicBool::new(false);
    let drain = || {
        while !failed.load(std::sync::atomic::Ordering::Relaxed) {
            let item = queue.lock().unwrap_or_else(|e| e.into_inner()).pop();
            let Some((dst, &(start, end))) = item else {
                break;
            };
            if unpack_one_block(&payload[start..end], dst).is_err() {
                failed.store(true, std::sync::atomic::Ordering::Relaxed);
                break;
            }
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..workers {
            let drain_ref = &drain;
            if std::thread::Builder::new()
                .spawn_scoped(scope, drain_ref)
                .is_ok()
            {
                spawned.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
        drain();
    });
    if failed.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(Error::Length);
    }
    Ok(spawned.load(std::sync::atomic::Ordering::Relaxed))
}
const ZSTD_STREAM_WINDOW_LOG: u32 = 19; // 512 KiB bounded sliding window
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

/// Frame-level lossless compression tier. `Zstd1` and `Zstd4` also enable
/// reversible per-row horizontal channel differencing on continuous-tone or
/// anti-aliased raw BGRA patches when a fast scanline sample predicts gain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Compression {
    #[default]
    Lz4,
    Zstd1,
    Zstd4,
}

/// Effective link rate estimator over acknowledged frames (16-slot trimmed
/// mean after subtracting observed minimum path RTT), driving automatic
/// lossless tier selection (`>= 20 MB/s -> Lz4`, `5..20 MB/s -> Zstd1`,
/// `< 5 MB/s -> Zstd4`).
#[derive(Debug, Clone)]
pub struct RateEstimator {
    min_rtt_us: u64,
    min_owd_us: Option<i64>,
    forward_jump_streak: u8,
    forward_jump_min_owd: i64,
    ring: [u64; 16],
    count: usize,
    cursor: usize,
}

impl Default for RateEstimator {
    fn default() -> Self {
        Self {
            min_rtt_us: u64::MAX,
            min_owd_us: None,
            forward_jump_streak: 0,
            forward_jump_min_owd: 0,
            ring: [0; 16],
            count: 0,
            cursor: 0,
        }
    }
}

impl RateEstimator {
    fn record_bps(&mut self, write_bytes: usize, transfer_us: u64) {
        let bps = (write_bytes as u128 * 1_000_000 / u128::from(transfer_us.max(250)))
            .min(u128::from(u64::MAX)) as u64;
        self.ring[self.cursor] = bps;
        self.cursor = (self.cursor + 1) % self.ring.len();
        self.count = (self.count + 1).min(self.ring.len());
    }

    pub fn observe(&mut self, write_bytes: usize, rtt_us: u64) {
        if rtt_us == 0 || rtt_us >= 5_000_000 {
            return;
        }
        // Small control/idle replies calibrate the unloaded path RTT floor.
        if write_bytes <= 1024 {
            self.min_rtt_us = self.min_rtt_us.min(rtt_us);
            return;
        }
        let base = if self.min_rtt_us == u64::MAX {
            0
        } else {
            self.min_rtt_us
        };
        // If a large reply arrives even faster than the prior floor, update floor.
        if rtt_us < self.min_rtt_us {
            self.min_rtt_us = rtt_us / 2;
        }
        let transfer_us = rtt_us.saturating_sub(base).max(250);
        if write_bytes >= 32 * 1024 {
            self.record_bps(write_bytes, transfer_us);
        }
    }

    /// Observe one-way server-to-client delivery using microsecond timestamps
    /// from `window::Receipt`. Constant clock offset, negative skew, `u64`
    /// wrap-around, and non-monotonic backward jumps are handled safely with
    /// pure integer arithmetic (never panics or produces NaN).
    pub fn observe_one_way(
        &mut self,
        write_bytes: usize,
        server_send_us: u64,
        client_recv_us: u64,
    ) {
        if write_bytes == 0 || server_send_us == 0 || client_recv_us == 0 {
            return;
        }
        let owd_us = client_recv_us.wrapping_sub(server_send_us) as i64;
        let Some(base) = self.min_owd_us else {
            // First sample calibrates the unknown clock offset + unloaded OWD floor.
            self.min_owd_us = Some(owd_us);
            return;
        };
        let delta = i128::from(owd_us) - i128::from(base);
        if delta < 0 {
            // Lower delay or backward clock jump: refresh floor without emitting a bogus sample.
            self.min_owd_us = Some(owd_us);
            self.forward_jump_streak = 0;
            return;
        }
        if delta >= 5_000_000 {
            // Ignore isolated outliers, but recalibrate if a forward wall-clock
            // step persists across consecutive observations so rate recovery
            // never gets permanently wedged.
            if self.forward_jump_streak == 0 {
                self.forward_jump_min_owd = owd_us;
                self.forward_jump_streak = 1;
            } else {
                self.forward_jump_min_owd = self.forward_jump_min_owd.min(owd_us);
                self.forward_jump_streak = self.forward_jump_streak.saturating_add(1);
            }
            if self.forward_jump_streak >= 4 {
                self.min_owd_us = Some(self.forward_jump_min_owd);
                self.forward_jump_streak = 0;
            }
            return;
        }
        self.forward_jump_streak = 0;
        if write_bytes <= 1024 {
            return;
        }
        if write_bytes >= 32 * 1024 {
            self.record_bps(write_bytes, delta as u64);
        }
    }

    pub fn min_rtt_us(&self) -> Option<u64> {
        (self.min_rtt_us != u64::MAX).then_some(self.min_rtt_us)
    }

    pub fn min_owd_us(&self) -> Option<i64> {
        self.min_owd_us
    }

    pub fn estimated_bytes_per_sec(&self) -> Option<u64> {
        if self.count == 0 {
            return None;
        }
        let mut samples = [0u64; 16];
        samples[..self.count].copy_from_slice(&self.ring[..self.count]);
        let active = &mut samples[..self.count];
        active.sort_unstable();
        let slice = if active.len() >= 4 {
            &active[1..active.len() - 1]
        } else {
            active
        };
        let sum: u128 = slice.iter().map(|&v| u128::from(v)).sum();
        Some((sum / slice.len() as u128) as u64)
    }

    pub fn select(&self) -> Compression {
        match self.estimated_bytes_per_sec() {
            None => Compression::Lz4,
            Some(bps) if bps >= 20_000_000 => Compression::Lz4,
            Some(bps) if bps >= 5_000_000 => Compression::Zstd1,
            Some(_) => Compression::Zstd4,
        }
    }
}

const SHADOW_MAX_PROBE_BYTES: usize = 64 * 1024;
const SHADOW_ZSTD_WINDOW_BYTES: usize = 1 << ZSTD_STREAM_WINDOW_LOG;
// Supply a full 512 KiB preceding prefix so every byte of the <= 64 KiB target
// slice can look back the full `1 << 19` (`512 KiB`) streaming window distance
// (e.g. ~486 KiB vertical tile-row stride on 3250-wide dense XEDA frames).
const SHADOW_MAX_PREFIX_BYTES: usize = SHADOW_ZSTD_WINDOW_BYTES;
const SHADOW_LZ4_WINDOW_BYTES: usize = 64 * 1024;
const SHADOW_MIN_PROBE_RAW_BYTES: usize = 32 * 1024;
const SHADOW_PROBE_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
const SHADOW_PROBE_MIN_FRAMES: u32 = 64;
const SHADOW_PROBE_MIN_BYTES: usize = 24 * 1024 * 1024;
const SHADOW_LAN_LZ4_FLOOR_BPS: u64 = 50_000_000;
const SHADOW_WINDOW_FRAMES: u8 = 8;
const SHADOW_SWITCH_STREAK: u8 = 3;
const SHADOW_COOLDOWN_WINDOWS: u8 = 1;
const SHADOW_ZSTD_RESET_PENALTY_BYTES: u64 = 24 * 1024;
const SHADOW_RATIO_SCALE: u64 = 16_384;
const SHADOW_BULK_CHUNK_BYTES: usize = 48 * 1024;
const SHADOW_ALL_TIERS: [Compression; 3] =
    [Compression::Lz4, Compression::Zstd1, Compression::Zstd4];

const fn shadow_tier_index(tier: Compression) -> usize {
    match tier {
        Compression::Lz4 => 0,
        Compression::Zstd1 => 1,
        Compression::Zstd4 => 2,
    }
}

fn ewma_opt_u64(slot: &mut Option<u64>, obs: u64) {
    *slot = Some(match *slot {
        Some(prev) => (prev.saturating_mul(3).saturating_add(obs)) / 4,
        None => obs,
    });
}

fn bulk_wire_bytes(body_len: usize, extra_wire_bytes: usize) -> usize {
    let frame_wire = if body_len == 0 {
        super::codec::HEADER
    } else {
        body_len
            .div_ceil(SHADOW_BULK_CHUNK_BYTES)
            .saturating_mul(super::codec::HEADER)
            .saturating_add(body_len)
    };
    frame_wire.saturating_add(extra_wire_bytes)
}

fn lz4_encode_gain_x10(raw_bytes: usize, scratch: &LiveCodecScratch) -> u64 {
    let Some((block, _)) = select_block_size(
        raw_bytes,
        scratch.allow_lz4_blocks,
        scratch.allow_lz4_fine_blocks,
    ) else {
        return 10;
    };
    let avail = std::thread::available_parallelism().map_or(1, |n| n.get());
    if avail < 2 {
        return 10;
    }
    let blocks = raw_bytes.div_ceil(block);
    let eff_threads = blocks.min(avail) as u64;
    (6 + 4 * eff_threads).max(10)
}

/// Per-frame causal shadow prediction across lossless compression tiers.
/// All durations are microseconds; `recommended` applies windowed hysteresis
/// and Zstd stream-reset amortization on top of instant `candidate`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShadowPrediction {
    pub recommended: Option<Compression>,
    pub candidate: Option<Compression>,
    pub pred_lz4_us: u64,
    pub pred_zstd1_us: u64,
    pub pred_zstd4_us: u64,
    pub pred_lz4_bytes: usize,
    pub pred_zstd1_bytes: usize,
    pub pred_zstd4_bytes: usize,
    pub probe_bytes: usize,
}

/// Frame metrics fed to [`ShadowTierPredictor`] after active-path encoding.
#[derive(Debug, Clone, Copy)]
pub struct ShadowFrameObs {
    pub frame: u64,
    pub is_reset: bool,
    pub active_tier: Compression,
    pub raw_bytes: usize,
    pub compressed_body_bytes: usize,
    pub extra_wire_bytes: usize,
    pub serialize_us: u64,
    pub outer_compress_us: u64,
    pub estimated_bps: Option<u64>,
    pub applied_frame: u64,
    pub client_process_us: u64,
    pub allow_probe: bool,
    pub now: std::time::Instant,
}

fn select_probe_window(raw: &[u8]) -> (&[u8], &[u8]) {
    let len = raw.len();
    if len <= SHADOW_MAX_PROBE_BYTES {
        return (&[], raw);
    }
    let target_len = SHADOW_MAX_PROBE_BYTES;
    let min_end = SHADOW_MAX_PREFIX_BYTES + target_len;
    let end = (len / 2 + target_len / 2).max(min_end).min(len);
    let target_start = end - target_len;
    let prefix_len = target_start.min(SHADOW_MAX_PREFIX_BYTES);
    let prefix_start = target_start - prefix_len;
    (&raw[prefix_start..target_start], &raw[target_start..end])
}

struct ShadowProbeScratch {
    lz4_window_buf: Vec<u8>,
    prefix_cmp_buf: Vec<u8>,
    out_buf: Vec<u8>,
    dec_buf: Vec<u8>,
    zstd_l1: zstd_native::StreamEncoder,
    zstd_l4: zstd_native::StreamEncoder,
    zstd_dec: zstd_native::StreamDecoder,
}

fn flush_stream_chunk(
    enc: &mut zstd_native::StreamEncoder,
    mut src: &[u8],
    dst: &mut [u8],
) -> Option<usize> {
    let mut total = 0usize;
    loop {
        let p = enc
            .compress(src, &mut dst[total..], zstd_native::EndOp::Flush)
            .ok()?;
        src = &src[p.read..];
        total += p.written;
        if src.is_empty() && p.remaining == 0 {
            return Some(total);
        }
        if total >= dst.len() || (p.read == 0 && p.written == 0) {
            return None;
        }
    }
}

fn decode_stream_chunk(
    dec: &mut zstd_native::StreamDecoder,
    mut payload: &[u8],
    mut out: &mut [u8],
) -> bool {
    while !payload.is_empty() || !out.is_empty() {
        let Ok(p) = dec.decode(payload, out) else {
            return false;
        };
        payload = &payload[p.read..];
        out = &mut out[p.written..];
        if p.read == 0 && p.written == 0 {
            return false;
        }
        if out.is_empty() && !payload.is_empty() {
            return false;
        }
    }
    true
}

/// Fully consume `payload` AND drain all `expected_len` uncompressed prefix bytes
/// from `dec` into bounded `scratch_out` chunks so no buffered prefix tail can
/// leak into the subsequent timed `target` decode.
fn drain_stream_prefix(
    dec: &mut zstd_native::StreamDecoder,
    mut payload: &[u8],
    expected_len: usize,
    scratch_out: &mut [u8],
) -> bool {
    if scratch_out.is_empty() {
        return expected_len == 0 && payload.is_empty();
    }
    let mut have = 0usize;
    while !payload.is_empty() || have < expected_len {
        let cap = (expected_len - have).min(scratch_out.len());
        if cap == 0 {
            return false;
        }
        let Ok(p) = dec.decode(payload, &mut scratch_out[..cap]) else {
            return false;
        };
        if p.read == 0 && p.written == 0 {
            return false;
        }
        payload = &payload[p.read..];
        have += p.written;
    }
    have == expected_len && payload.is_empty()
}

impl ShadowProbeScratch {
    fn new() -> Self {
        let max_lz4_in = SHADOW_LZ4_WINDOW_BYTES + SHADOW_MAX_PROBE_BYTES;
        let max_prefix_out = zstd_native::compress_bound(SHADOW_MAX_PREFIX_BYTES);
        let max_out = lz4_flex::block::get_maximum_output_size(max_lz4_in)
            .max(zstd_native::compress_bound(SHADOW_MAX_PROBE_BYTES))
            .max(140 * 1024);
        // Use non-trivial pseudo-random bytes during warm-up so every ring-buffer,
        // hash/chain table, and entropy workspace page is faulted in once.
        let mut init_buf = vec![0u8; SHADOW_MAX_PREFIX_BYTES];
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        for chunk in init_buf.as_chunks_mut::<8>().0 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let word = if (state & 0x300) == 0 {
                0x1122_3344_5566_7788
            } else {
                state
            };
            *chunk = word.to_le_bytes();
        }
        let mut scratch = Self {
            lz4_window_buf: Vec::with_capacity(max_lz4_in),
            prefix_cmp_buf: vec![0u8; max_prefix_out],
            out_buf: vec![0u8; max_out],
            dec_buf: vec![0u8; SHADOW_MAX_PROBE_BYTES],
            zstd_l1: make_stream_encoder(1),
            zstd_l4: make_stream_encoder(4),
            zstd_dec: make_stream_decoder(),
        };
        if let Some(np) =
            flush_stream_chunk(&mut scratch.zstd_l1, &init_buf, &mut scratch.prefix_cmp_buf)
            && let Some(nt) = flush_stream_chunk(
                &mut scratch.zstd_l1,
                &init_buf[..SHADOW_MAX_PROBE_BYTES],
                &mut scratch.out_buf,
            )
        {
            scratch.zstd_dec.reset();
            if drain_stream_prefix(
                &mut scratch.zstd_dec,
                &scratch.prefix_cmp_buf[..np],
                init_buf.len(),
                &mut scratch.dec_buf,
            ) {
                let _ = decode_stream_chunk(
                    &mut scratch.zstd_dec,
                    &scratch.out_buf[..nt],
                    &mut scratch.dec_buf,
                );
            }
        }
        let _ = flush_stream_chunk(&mut scratch.zstd_l4, &init_buf, &mut scratch.prefix_cmp_buf);
        let _ = flush_stream_chunk(
            &mut scratch.zstd_l4,
            &init_buf[..SHADOW_MAX_PROBE_BYTES],
            &mut scratch.out_buf,
        );
        scratch.zstd_l1.reset();
        scratch.zstd_l4.reset();
        scratch.zstd_dec.reset();
        scratch
    }
}

/// Online per-connection cost predictor and hysteresis selector for `{Lz4, Zstd1, Zstd4}`.
///
/// Combines `RateEstimator` goodput (`B_eff`), active-tier live compression
/// ratio and outer-encode speed EWMAs, client `Receipt` decode/apply
/// throughput, and bounded idle micro-sampling (`<= 1/s`, `<= 1/64` stationary
/// frames or regime shift, `<= 64 KiB` target compressed against the preceding
/// `<= 512 KiB` slice matching the `512 KiB` `ZSTD_STREAM` window in an isolated
/// scratch compressor that never touches streaming Zstd state).
pub struct ShadowTierPredictor {
    sample_ratio_fp: [u64; 3],
    sample_enc_1core_bpms: [u64; 3],
    sample_dec_bpms: [u64; 3],
    live_ratio_ewma_fp: [Option<u64>; 3],
    live_enc_1core_bpms_ewma: [Option<u64>; 3],
    client_total_bpms_ewma: [Option<u64>; 3],
    last_client_ref: Option<(usize, u64)>,
    sent_ring: [(u64, usize, Compression); 16],
    sent_cursor: usize,
    last_applied_frame: u64,
    probes_done: u64,
    frames_since_probe: u32,
    bytes_since_probe: usize,
    last_probe_at: Option<std::time::Instant>,
    last_probe_raw_bytes: usize,
    last_probe_was_reset: bool,
    probe_scratch: Option<Box<ShadowProbeScratch>>,
    recommended: Compression,
    sub_lan_seeded: bool,
    last_active_tier: Compression,
    last_raw_bytes: usize,
    window_count: u8,
    window_cost_us: [u64; 3],
    streak_tier: Option<Compression>,
    win_streak: u8,
    cooldown_windows: u8,
}

impl Default for ShadowTierPredictor {
    fn default() -> Self {
        Self::new()
    }
}

impl ShadowTierPredictor {
    pub fn new() -> Self {
        Self {
            // Conservative priors (~0.65, ~0.48, ~0.44) until first idle probe.
            sample_ratio_fp: [10_650, 7_864, 7_209],
            sample_enc_1core_bpms: [180_000, 120_000, 52_000],
            sample_dec_bpms: [950_000, 750_000, 750_000],
            live_ratio_ewma_fp: [None; 3],
            live_enc_1core_bpms_ewma: [None; 3],
            client_total_bpms_ewma: [None; 3],
            last_client_ref: None,
            sent_ring: [(0, 0, Compression::Lz4); 16],
            sent_cursor: 0,
            last_applied_frame: 0,
            probes_done: 0,
            frames_since_probe: 0,
            bytes_since_probe: 0,
            last_probe_at: None,
            last_probe_raw_bytes: 0,
            last_probe_was_reset: false,
            probe_scratch: None,
            recommended: Compression::Lz4,
            sub_lan_seeded: false,
            last_active_tier: Compression::Lz4,
            last_raw_bytes: 1024 * 1024,
            window_count: 0,
            window_cost_us: [0; 3],
            streak_tier: None,
            win_streak: 0,
            cooldown_windows: 0,
        }
    }

    pub fn probes_done(&self) -> u64 {
        self.probes_done
    }

    pub fn reset_epoch(&mut self) {
        self.sent_ring = [(0, 0, Compression::Lz4); 16];
        self.sent_cursor = 0;
        self.last_applied_frame = 0;
        self.reset_to_lan_lz4();
    }

    fn reset_to_lan_lz4(&mut self) {
        self.recommended = Compression::Lz4;
        self.sub_lan_seeded = false;
        self.window_count = 0;
        self.window_cost_us = [0; 3];
        self.streak_tier = None;
        self.win_streak = 0;
        self.cooldown_windows = 0;
    }

    /// Stage-2 active wire tier selector for `CompressionMode::Auto`.
    ///
    /// Falls back to `Compression::Lz4` when `estimated_bps` is unknown,
    /// immediately locks to `Compression::Lz4` on high-goodput LAN (`>= 50 MB/s`)
    /// while clearing `sub_lan_seeded` and hysteresis state (so any later drop
    /// below `50 MB/s` re-seeds immediately from `predict_costs`), and uses
    /// `fallback` (`RateEstimator::select()`) below `50 MB/s` until the first
    /// content probe completes.
    pub fn select_tier(
        &mut self,
        estimated_bps: Option<u64>,
        fallback: Compression,
        scratch: &LiveCodecScratch,
    ) -> Compression {
        let Some(bps) = estimated_bps.filter(|&b| b > 0) else {
            self.reset_to_lan_lz4();
            return Compression::Lz4;
        };
        if bps >= SHADOW_LAN_LZ4_FLOOR_BPS {
            self.reset_to_lan_lz4();
            return Compression::Lz4;
        }
        if self.probes_done == 0 {
            return fallback;
        }
        if !self.sub_lan_seeded {
            let ref_raw = self.last_raw_bytes.max(SHADOW_MAX_PROBE_BYTES);
            let active_idx = shadow_tier_index(self.last_active_tier);
            let (_, pred_us) = self.predict_costs(ref_raw, active_idx, 0, 0, Some(bps), scratch);
            let mut best = 0usize;
            for idx in 1..3 {
                if pred_us[idx] < pred_us[best] {
                    best = idx;
                }
            }
            self.recommended = SHADOW_ALL_TIERS[best];
            self.sub_lan_seeded = true;
            self.window_count = 0;
            self.window_cost_us = [0; 3];
            self.streak_tier = None;
            self.win_streak = 0;
            self.cooldown_windows = 0;
        }
        self.recommended
    }

    fn ingest_receipt(&mut self, applied_frame: u64, client_process_us: u64) {
        if applied_frame == 0
            || applied_frame <= self.last_applied_frame
            || client_process_us == 0
            || client_process_us >= 5_000_000
        {
            return;
        }
        self.last_applied_frame = applied_frame;
        let Some(&(_, sent_raw, sent_tier)) = self
            .sent_ring
            .iter()
            .find(|&&(f, raw, _)| f == applied_frame && raw >= 16 * 1024)
        else {
            return;
        };
        let bpms = ((sent_raw as u128 * 1_000) / u128::from(client_process_us))
            .clamp(1_000, 20_000_000) as u64;
        let idx = shadow_tier_index(sent_tier);
        ewma_opt_u64(&mut self.client_total_bpms_ewma[idx], bpms);
        if let Some(ewma) = self.client_total_bpms_ewma[idx] {
            self.last_client_ref = Some((idx, ewma));
        }
    }

    fn maybe_run_probe(&mut self, obs: &ShadowFrameObs, raw_slice: &[u8]) -> usize {
        if !obs.allow_probe
            || obs.raw_bytes < SHADOW_MIN_PROBE_RAW_BYTES
            || raw_slice.len() < SHADOW_MIN_PROBE_RAW_BYTES
            || raw_slice.len() > obs.raw_bytes
        {
            return 0;
        }
        let mut first_incremental = false;
        let mut regime_shift = false;
        if self.probes_done > 0 {
            if let Some(last) = self.last_probe_at
                && obs.now.saturating_duration_since(last) < SHADOW_PROBE_MIN_INTERVAL
            {
                return 0;
            }
            first_incremental = self.last_probe_was_reset && !obs.is_reset;
            regime_shift = first_incremental
                || obs.raw_bytes >= self.last_probe_raw_bytes.saturating_mul(2)
                || self.last_probe_raw_bytes >= obs.raw_bytes.saturating_mul(2);
            if !regime_shift
                && self.frames_since_probe < SHADOW_PROBE_MIN_FRAMES
                && self.bytes_since_probe < SHADOW_PROBE_MIN_BYTES
            {
                return 0;
            }
        }

        let (prefix, target) = select_probe_window(raw_slice);
        let sample_len = target.len();
        if sample_len == 0 {
            return 0;
        }
        let probe = self
            .probe_scratch
            .get_or_insert_with(|| Box::new(ShadowProbeScratch::new()));

        let first = self.probes_done == 0;
        let update_ratio = |dst: &mut u64, val: u64| {
            *dst = if first || first_incremental {
                val
            } else if regime_shift {
                (dst.saturating_add(val.saturating_mul(3))) / 4
            } else {
                (dst.saturating_mul(3).saturating_add(val)) / 4
            };
        };
        let update_speed = |dst: &mut u64, val: u64| {
            *dst = if first {
                val
            } else if regime_shift {
                (dst.saturating_add(val)) / 2
            } else {
                (dst.saturating_mul(3).saturating_add(val)) / 4
            };
        };

        let use_prefix = !prefix.is_empty();
        let ns_to_bpms = |ns: u128| -> u64 {
            ((sample_len as u128 * 1_000_000) / ns.max(100)).clamp(1_000, 20_000_000) as u64
        };
        let len_to_ratio = |written: usize| -> u64 {
            ((written.min(sample_len) as u128 * u128::from(SHADOW_RATIO_SCALE))
                / (sample_len as u128))
                .clamp(256, u128::from(SHADOW_RATIO_SCALE)) as u64
        };

        // 1. LZ4 probe: time 1-core encode/decode on `target` (`<= 64 KiB`), and
        // measure marginal byte ratio against its preceding `<= 64 KiB` window.
        let t0 = std::time::Instant::now();
        let lz4_plain_written = lz4_flex::block::compress_into(target, &mut probe.out_buf).ok();
        let lz4_enc_ns = t0.elapsed().as_nanos();
        update_speed(&mut self.sample_enc_1core_bpms[0], ns_to_bpms(lz4_enc_ns));
        if let Some(written) = lz4_plain_written
            && written < sample_len
        {
            let td = std::time::Instant::now();
            let ok = lz4_flex::block::decompress_into(
                &probe.out_buf[..written],
                &mut probe.dec_buf[..sample_len],
            )
            .is_ok_and(|n| n == sample_len);
            let dec_ns = td.elapsed().as_nanos();
            if ok && probe.dec_buf[..sample_len] == *target {
                update_speed(
                    &mut self.sample_dec_bpms[0],
                    ns_to_bpms(dec_ns).clamp(50_000, 10_000_000),
                );
            }
        }
        let lz4_len = if use_prefix {
            let p64 = &prefix[prefix.len() - prefix.len().min(SHADOW_LZ4_WINDOW_BYTES)..];
            probe.lz4_window_buf.clear();
            probe.lz4_window_buf.extend_from_slice(p64);
            probe.lz4_window_buf.extend_from_slice(target);
            match (
                lz4_flex::block::compress_into(p64, &mut probe.out_buf),
                lz4_flex::block::compress_into(&probe.lz4_window_buf, &mut probe.out_buf),
            ) {
                (Ok(np), Ok(npt)) => npt.saturating_sub(np).clamp(1, sample_len),
                _ => lz4_plain_written.map_or(sample_len, |n| n.min(sample_len)),
            }
        } else {
            lz4_plain_written.map_or(sample_len, |n| n.min(sample_len))
        };
        update_ratio(&mut self.sample_ratio_fp[0], len_to_ratio(lz4_len));

        // 2. Zstd-1 & Zstd-4 isolated 512 KiB `StreamEncoder` probes:
        // Pre-warm the `512 KiB` ring buffer + `HufRepeat`/`FseRepeat` entropy tables
        // with `prefix` untimed, then time and measure a single `EndOp::Flush` of
        // `target` (`<= 64 KiB`). Never touches active streaming Zstd contexts.
        for (tier_idx, level) in [(1usize, 1i32), (2usize, 4i32)] {
            let enc = if level == 4 {
                &mut probe.zstd_l4
            } else {
                &mut probe.zstd_l1
            };
            enc.reset();
            let _ = enc.set_window_log(ZSTD_STREAM_WINDOW_LOG);
            let pref_cmp_len = if use_prefix {
                flush_stream_chunk(enc, prefix, &mut probe.prefix_cmp_buf)
            } else {
                Some(0)
            };
            let t_enc = std::time::Instant::now();
            let target_written = if pref_cmp_len.is_some() {
                flush_stream_chunk(enc, target, &mut probe.out_buf)
            } else {
                None
            };
            let enc_ns = t_enc.elapsed().as_nanos();
            let z_len = target_written.map_or(sample_len, |n| n.clamp(1, sample_len));
            update_ratio(&mut self.sample_ratio_fp[tier_idx], len_to_ratio(z_len));
            if target_written.is_some() {
                update_speed(
                    &mut self.sample_enc_1core_bpms[tier_idx],
                    ns_to_bpms(enc_ns),
                );
            }
            if let (Some(np), Some(nt)) = (pref_cmp_len, target_written)
                && nt < sample_len
            {
                probe.zstd_dec.reset();
                let prefix_ok = np == 0
                    || drain_stream_prefix(
                        &mut probe.zstd_dec,
                        &probe.prefix_cmp_buf[..np],
                        prefix.len(),
                        &mut probe.dec_buf,
                    );
                if prefix_ok {
                    let td = std::time::Instant::now();
                    let ok = decode_stream_chunk(
                        &mut probe.zstd_dec,
                        &probe.out_buf[..nt],
                        &mut probe.dec_buf[..sample_len],
                    );
                    let dec_ns = td.elapsed().as_nanos();
                    if ok && probe.dec_buf[..sample_len] == *target {
                        update_speed(
                            &mut self.sample_dec_bpms[tier_idx],
                            ns_to_bpms(dec_ns).clamp(50_000, 10_000_000),
                        );
                    }
                }
            }
        }

        // Enforce physical level ordering against transient micro-probe jitter.
        self.sample_ratio_fp[1] = self.sample_ratio_fp[1].min(self.sample_ratio_fp[0]);
        self.sample_ratio_fp[2] = self.sample_ratio_fp[2].min(self.sample_ratio_fp[1]);
        self.sample_enc_1core_bpms[2] =
            self.sample_enc_1core_bpms[2].min(self.sample_enc_1core_bpms[1]);

        self.probes_done = self.probes_done.saturating_add(1);
        self.frames_since_probe = 0;
        self.bytes_since_probe = 0;
        self.last_probe_at = Some(obs.now);
        self.last_probe_raw_bytes = obs.raw_bytes;
        self.last_probe_was_reset = obs.is_reset;
        sample_len
    }

    fn estimate_ratio_fp(&self, tier_idx: usize, active_idx: usize) -> u64 {
        if let Some(active_live) = self.live_ratio_ewma_fp[active_idx] {
            if tier_idx == active_idx {
                return active_live;
            }
            let num = u128::from(active_live) * u128::from(self.sample_ratio_fp[tier_idx]);
            let den = u128::from(self.sample_ratio_fp[active_idx].max(256));
            (num / den).clamp(256, u128::from(SHADOW_RATIO_SCALE)) as u64
        } else {
            self.sample_ratio_fp[tier_idx]
        }
    }

    fn estimate_enc_bpms(
        &self,
        tier_idx: usize,
        _active_idx: usize,
        raw_bytes: usize,
        scratch: &LiveCodecScratch,
    ) -> u64 {
        if tier_idx == 0 {
            let one_core = self.live_enc_1core_bpms_ewma[0]
                .unwrap_or_else(|| self.sample_enc_1core_bpms[0].max(1_000));
            let gain_x10 = lz4_encode_gain_x10(raw_bytes, scratch);
            return (one_core.saturating_mul(gain_x10) / 10).clamp(1_000, 20_000_000);
        }
        if let Some(live_1c) = self.live_enc_1core_bpms_ewma[tier_idx] {
            return live_1c.clamp(1_000, 20_000_000);
        }
        // 64 KiB stream flushes execute inside L1/L2 cache; multi-hundred-KiB /
        // multi-MiB frames stream through L3/DRAM at ~0.8x of the 64 KiB rate.
        let dram_adjusted = |probe_1c: u64| -> u64 {
            if raw_bytes > 256 * 1024 {
                (probe_1c.saturating_mul(4) / 5).max(1_000)
            } else {
                probe_1c.max(1_000)
            }
        };
        // Only cross-scale between the two 1-core streaming Zstd levels (never
        // from multi-block parallel LZ4, which has a separate memory/pool path).
        let other_zstd = if tier_idx == 1 { 2 } else { 1 };
        let base = dram_adjusted(self.sample_enc_1core_bpms[tier_idx]);
        if let Some(other_live) = self.live_enc_1core_bpms_ewma[other_zstd] {
            let other_base = dram_adjusted(self.sample_enc_1core_bpms[other_zstd]);
            let scaled = (u128::from(base) * u128::from(other_live)) / u128::from(other_base);
            let lo = u128::from((base * 2 / 3).max(1_000));
            let hi = u128::from(base.saturating_mul(3) / 2).min(20_000_000);
            scaled.clamp(lo, hi) as u64
        } else {
            base.min(20_000_000)
        }
    }

    fn estimate_client_us(
        &self,
        tier_idx: usize,
        active_idx: usize,
        raw_bytes: usize,
        serialize_us: u64,
    ) -> u64 {
        let client_ref = self.client_total_bpms_ewma[active_idx]
            .map(|bpms| (active_idx, bpms))
            .or(self.last_client_ref);
        let raw_u128 = raw_bytes as u128;
        let Some((ref_idx, ref_total_bpms)) = client_ref else {
            let dec_us =
                (raw_u128 * 1_000 / u128::from(self.sample_dec_bpms[tier_idx].max(1_000))) as u64;
            return serialize_us.saturating_add(dec_us);
        };
        let ref_total_us = (raw_u128 * 1_000 / u128::from(ref_total_bpms.max(1_000))) as u64;
        if tier_idx == ref_idx {
            return ref_total_us;
        }
        let ref_base_dec_us =
            (raw_u128 * 1_000 / u128::from(self.sample_dec_bpms[ref_idx].max(1_000))) as u64;
        let tier_base_dec_us =
            (raw_u128 * 1_000 / u128::from(self.sample_dec_bpms[tier_idx].max(1_000))) as u64;
        let server_equiv_us = serialize_us.saturating_add(ref_base_dec_us).max(1);
        let scale_x16 =
            (u128::from(ref_total_us) * 16 / u128::from(server_equiv_us)).clamp(8, 48) as u64;
        let scaled_ref_dec = ref_base_dec_us.saturating_mul(scale_x16) / 16;
        let scaled_tier_dec = tier_base_dec_us.saturating_mul(scale_x16) / 16;
        ref_total_us
            .saturating_add(scaled_tier_dec)
            .saturating_sub(scaled_ref_dec)
    }

    fn update_hysteresis(&mut self, pred_us: [u64; 3], raw_bytes: usize, bps: Option<u64>) {
        let Some(bps) = bps.filter(|&b| b > 0) else {
            self.reset_to_lan_lz4();
            return;
        };
        // High-goodput LAN hard lock (>= 50 MB/s): immediately return to and
        // hold Lz4 regardless of frame size or prior sub-LAN seeding, clearing
        // sub-LAN seed/window/streak/cooldown so any subsequent drop below
        // 50 MB/s re-seeds directly from the calibrated cost model.
        if bps >= SHADOW_LAN_LZ4_FLOOR_BPS {
            self.reset_to_lan_lz4();
            return;
        }
        if raw_bytes < 4 * 1024 {
            return;
        }
        for (acc, &cost) in self.window_cost_us.iter_mut().zip(&pred_us) {
            *acc = acc.saturating_add(cost);
        }
        self.window_count = self.window_count.saturating_add(1);
        if self.window_count < SHADOW_WINDOW_FRAMES {
            return;
        }
        let win_costs = std::mem::take(&mut self.window_cost_us);
        self.window_count = 0;

        let mut best_idx = 0usize;
        for idx in 1..3 {
            if win_costs[idx] < win_costs[best_idx] {
                best_idx = idx;
            }
        }
        let best_tier = SHADOW_ALL_TIERS[best_idx];
        let cur_idx = shadow_tier_index(self.recommended);
        let cur_cost = win_costs[cur_idx];

        // Asymmetric fast-backoff: if currently on Zstd and LZ4 beats it by > 25%
        // and > 20 ms/frame across the window, step down immediately.
        if self.recommended != Compression::Lz4
            && win_costs[0].saturating_add(160_000) < cur_cost
            && win_costs[0].saturating_mul(4) < cur_cost.saturating_mul(3)
        {
            self.recommended = Compression::Lz4;
            self.streak_tier = None;
            self.win_streak = 0;
            self.cooldown_windows = SHADOW_COOLDOWN_WINDOWS;
            return;
        }

        if self.cooldown_windows > 0 {
            self.cooldown_windows -= 1;
            self.streak_tier = None;
            self.win_streak = 0;
            return;
        }

        if best_tier == self.recommended {
            self.streak_tier = None;
            self.win_streak = 0;
            return;
        }

        let noise_margin_us = (cur_cost / 20).max(u64::from(SHADOW_WINDOW_FRAMES) * 250);
        let reset_penalty_us = if best_tier != Compression::Lz4 {
            ((u128::from(SHADOW_ZSTD_RESET_PENALTY_BYTES) * 1_000_000) / u128::from(bps)) as u64
        } else {
            0
        };
        let required_gain = noise_margin_us.saturating_add(reset_penalty_us);
        if win_costs[best_idx].saturating_add(required_gain) <= cur_cost {
            if self.streak_tier == Some(best_tier) {
                self.win_streak = self.win_streak.saturating_add(1);
            } else {
                self.streak_tier = Some(best_tier);
                self.win_streak = 1;
            }
            if self.win_streak >= SHADOW_SWITCH_STREAK {
                self.recommended = best_tier;
                self.streak_tier = None;
                self.win_streak = 0;
                self.cooldown_windows = SHADOW_COOLDOWN_WINDOWS;
            }
        } else {
            self.streak_tier = None;
            self.win_streak = 0;
        }
    }

    fn update_live_ewmas(&mut self, obs: &ShadowFrameObs, scratch: &LiveCodecScratch) {
        let active_idx = shadow_tier_index(obs.active_tier);
        if obs.raw_bytes >= 4 * 1024 {
            let ratio_fp = ((obs.compressed_body_bytes.min(obs.raw_bytes) as u128
                * u128::from(SHADOW_RATIO_SCALE))
                / (obs.raw_bytes as u128))
                .clamp(256, u128::from(SHADOW_RATIO_SCALE)) as u64;
            ewma_opt_u64(&mut self.live_ratio_ewma_fp[active_idx], ratio_fp);
        }
        if obs.raw_bytes >= 16 * 1024 && obs.outer_compress_us > 0 {
            let multi_bpms = ((obs.raw_bytes as u128 * 1_000) / u128::from(obs.outer_compress_us))
                .clamp(1_000, 20_000_000) as u64;
            let one_core_bpms = if active_idx == 0 {
                let gain_x10 = lz4_encode_gain_x10(obs.raw_bytes, scratch);
                (multi_bpms.saturating_mul(10) / gain_x10).clamp(1_000, 20_000_000)
            } else {
                multi_bpms
            };
            ewma_opt_u64(
                &mut self.live_enc_1core_bpms_ewma[active_idx],
                one_core_bpms,
            );
        }
        self.sent_ring[self.sent_cursor] = (obs.frame, obs.raw_bytes, obs.active_tier);
        self.sent_cursor = (self.sent_cursor + 1) % self.sent_ring.len();
    }

    fn predict_costs(
        &self,
        raw_bytes: usize,
        active_idx: usize,
        extra_wire_bytes: usize,
        serialize_us: u64,
        estimated_bps: Option<u64>,
        scratch: &LiveCodecScratch,
    ) -> ([usize; 3], [u64; 3]) {
        let mut ratios = [
            self.estimate_ratio_fp(0, active_idx),
            self.estimate_ratio_fp(1, active_idx),
            self.estimate_ratio_fp(2, active_idx),
        ];
        ratios[1] = ratios[1].min(ratios[0]);
        ratios[2] = ratios[2].min(ratios[1]);
        let mut pred_bytes = [0usize; 3];
        let mut pred_us = [0u64; 3];

        for idx in 0..3 {
            let body_bytes = if raw_bytes < 1024 {
                raw_bytes
            } else {
                ((raw_bytes as u128 * u128::from(ratios[idx])) / u128::from(SHADOW_RATIO_SCALE))
                    .max(1) as usize
            };
            let wire = bulk_wire_bytes(body_bytes, extra_wire_bytes);
            pred_bytes[idx] = wire;

            let enc_outer_us = if raw_bytes < 1024 {
                0
            } else {
                let bpms = self.estimate_enc_bpms(idx, active_idx, raw_bytes, scratch);
                ((raw_bytes as u128 * 1_000) / u128::from(bpms.max(1_000))) as u64
            };
            let client_us = self.estimate_client_us(idx, active_idx, raw_bytes, serialize_us);
            let xfer_us = match estimated_bps {
                Some(bps) if bps > 0 => ((wire as u128 * 1_000_000) / u128::from(bps)) as u64,
                _ => 0,
            };
            pred_us[idx] = serialize_us
                .saturating_add(enc_outer_us)
                .saturating_add(client_us)
                .saturating_add(xfer_us);
        }
        (pred_bytes, pred_us)
    }

    /// Observe one encoded frame, optionally run one bounded idle micro-probe
    /// on `scratch.last_encoded_raw()`, and return a causal cost prediction.
    /// Never modifies `scratch` or streaming Zstd encoder state.
    pub fn observe_and_predict(
        &mut self,
        obs: ShadowFrameObs,
        scratch: &LiveCodecScratch,
    ) -> ShadowPrediction {
        if obs.raw_bytes == 0 {
            return ShadowPrediction::default();
        }
        self.ingest_receipt(obs.applied_frame, obs.client_process_us);
        self.frames_since_probe = self.frames_since_probe.saturating_add(1);
        self.bytes_since_probe = self.bytes_since_probe.saturating_add(obs.raw_bytes);
        let probe_bytes = self.maybe_run_probe(&obs, scratch.last_encoded_raw());

        let active_idx = shadow_tier_index(obs.active_tier);
        let (pred_bytes, pred_us) = self.predict_costs(
            obs.raw_bytes,
            active_idx,
            obs.extra_wire_bytes,
            obs.serialize_us,
            obs.estimated_bps,
            scratch,
        );

        let candidate = if obs.estimated_bps.is_some_and(|b| b > 0) {
            let mut best = 0usize;
            for idx in 1..3 {
                if pred_us[idx] < pred_us[best] {
                    best = idx;
                }
            }
            SHADOW_ALL_TIERS[best]
        } else {
            Compression::Lz4
        };

        self.update_hysteresis(pred_us, obs.raw_bytes, obs.estimated_bps);
        let recommended = self.recommended;
        self.update_live_ewmas(&obs, scratch);
        self.last_active_tier = obs.active_tier;
        if obs.raw_bytes >= 4 * 1024 {
            self.last_raw_bytes = obs.raw_bytes;
        }

        ShadowPrediction {
            recommended: Some(recommended),
            candidate: Some(candidate),
            pred_lz4_us: pred_us[0],
            pred_zstd1_us: pred_us[1],
            pred_zstd4_us: pred_us[2],
            pred_lz4_bytes: pred_bytes[0],
            pred_zstd1_bytes: pred_bytes[1],
            pred_zstd4_bytes: pred_bytes[2],
            probe_bytes,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    Motion { x: u16, y: u16 },
    Button { button: u8, down: bool },
    Key { code: u8, down: bool },
    ReleaseAll,
    SyncLocks { caps: bool, num: bool },
}

pub fn poll(stamp: Stamp, events: &[Input]) -> Result<Packet> {
    packet(POLL, stamp, &[], events)
}

fn packet(tag: u16, stamp: Stamp, prefix: &[u8], events: &[Input]) -> Result<Packet> {
    if stamp.epoch == 0 || events.len() > MAX_INPUT {
        return Err(Error::Limit);
    }
    let mut body = Vec::with_capacity(prefix.len() + events.len() * 5);
    body.extend(prefix);
    for e in events {
        match *e {
            Input::Motion { x, y } => {
                body.push(1);
                body.extend(x.to_le_bytes());
                body.extend(y.to_le_bytes());
            }
            Input::Button { button, down } if (1..=9).contains(&button) => {
                body.extend([2, button, u8::from(down)])
            }
            Input::Key { code, down } if code >= 8 => body.extend([3, code, u8::from(down)]),
            Input::ReleaseAll => body.push(4),
            Input::SyncLocks { caps, num } => body.extend([5, u8::from(caps), u8::from(num)]),
            _ => return Err(Error::Bounds),
        }
    }
    Ok(Packet {
        tag,
        flags: 0,
        stamp,
        body,
    })
}

pub fn parse_poll(p: &Packet, expected: Stamp, size: Size) -> Result<Vec<Input>> {
    if p.tag != POLL || p.flags != 0 || p.stamp != expected || expected.epoch == 0 {
        return Err(Error::Sequence);
    }
    parse_events(&p.body, size)
}

/// Per-attachment input sequence, independent of frame numbers. A geometry
/// change advances the revision even when a later resize restores the same
/// dimensions. A refused resize must leave it untouched.
pub struct InputStream {
    next: Stamp,
    revision: u64,
}

impl InputStream {
    pub fn new(epoch: u64) -> Self {
        Self {
            next: Stamp { epoch, frame: 1 },
            revision: 0,
        }
    }

    pub fn resized(&mut self) -> Result<()> {
        self.revision = self.revision.checked_add(1).ok_or(Error::Sequence)?;
        Ok(())
    }

    fn advance(&mut self) -> Result<()> {
        self.next.frame = self.next.frame.checked_add(1).ok_or(Error::Sequence)?;
        Ok(())
    }

    pub fn encode(&mut self, events: &[Input]) -> Result<Packet> {
        if events.is_empty() {
            return Err(Error::Length);
        }
        let p = packet(INPUT, self.next, &self.revision.to_le_bytes(), events)?;
        self.advance()?;
        Ok(p)
    }

    pub fn decode(&mut self, p: &Packet, size: Size) -> Result<Vec<Input>> {
        if p.tag != INPUT || p.flags != 0 || p.stamp != self.next || self.next.epoch == 0 {
            return Err(Error::Sequence);
        }
        if p.body.len() <= 8 || p.body.len() > 8 + 5 * MAX_INPUT {
            return Err(Error::Length);
        }
        if p.body[..8] != self.revision.to_le_bytes() {
            return Err(Error::Sequence);
        }
        let events = parse_events(&p.body[8..], size)?;
        self.advance()?;
        Ok(events)
    }
}

fn parse_events(mut bytes: &[u8], size: Size) -> Result<Vec<Input>> {
    let mut out = Vec::new();
    while !bytes.is_empty() {
        if out.len() == MAX_INPUT {
            return Err(Error::Limit);
        }
        let (event, rest) = match bytes {
            [1, x0, x1, y0, y1, tail @ ..] => {
                let x = u16::from_le_bytes([*x0, *x1]);
                let y = u16::from_le_bytes([*y0, *y1]);
                if u32::from(x) >= size.w || u32::from(y) >= size.h {
                    return Err(Error::Bounds);
                }
                (Input::Motion { x, y }, tail)
            }
            [2, b @ 1..=9, d @ 0..=1, tail @ ..] => (
                Input::Button {
                    button: *b,
                    down: *d == 1,
                },
                tail,
            ),
            [3, c @ 8..=255, d @ 0..=1, tail @ ..] => (
                Input::Key {
                    code: *c,
                    down: *d == 1,
                },
                tail,
            ),
            [4, tail @ ..] => (Input::ReleaseAll, tail),
            [5, c @ 0..=1, n @ 0..=1, tail @ ..] => (
                Input::SyncLocks {
                    caps: *c == 1,
                    num: *n == 1,
                },
                tail,
            ),
            _ => return Err(Error::Unsupported),
        };
        bytes = rest;
        out.push(event);
    }
    Ok(out)
}

pub fn idle(stamp: Stamp) -> Packet {
    Packet {
        tag: IDLE,
        flags: 0,
        stamp,
        body: vec![],
    }
}

fn should_row_delta(frame: &Frame) -> bool {
    let mut sampled_channels = 0usize;
    let mut flat_channels = 0usize;
    let mut smooth_channels = 0usize;
    let mut patches = 0usize;
    for op in &frame.ops {
        let Op::Patch { rect, bgra, .. } = op else {
            continue;
        };
        let Ok(pixels) = rect.size.pixels() else {
            continue;
        };
        if bgra.len() != pixels * 4 || rect.size.w < 8 || bgra.len() < 4096 {
            continue;
        }
        patches += 1;
        let stride = rect.size.w as usize * 4;
        let rows = rect.size.h as usize;
        let probes = rows.min(8);
        let span = (rect.size.w as usize).min(64) * 4;
        for s in 0..probes {
            let y = (2 * s + 1) * rows / (2 * probes);
            let row = &bgra[y * stride..y * stride + span];
            for i in 4..span {
                if i & 3 == 3 {
                    continue; // alpha is constant 255
                }
                sampled_channels += 1;
                let diff = row[i].wrapping_sub(row[i - 4]);
                if diff == 0 {
                    flat_channels += 1;
                    smooth_channels += 1;
                } else if diff.wrapping_add(4) <= 8 {
                    smooth_channels += 1;
                }
            }
        }
        if patches >= 4 {
            break;
        }
    }
    // Enable horizontal differencing only when gradual transitions / AA edges
    // account for a clear margin beyond already-identical adjacent pixels.
    sampled_channels >= 96 && smooth_channels > flat_channels + sampled_channels / 16
}

/// Per-frame client decode timing breakdown (populated only when
/// `LiveCodecScratch::set_decode_timing(true)` is enabled).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DecodeTiming {
    pub decompress_us: u64,
    pub xeda_us: u64,
    pub body_us: u64,
    pub xeda_tiles: u32,
    pub lz4_blocks_parallel: bool,
}

#[inline]
fn elapsed_us(start: Option<std::time::Instant>) -> u64 {
    start.map_or(0, |t| {
        t.elapsed().as_micros().min(u128::from(u64::MAX)) as u64
    })
}

/// Reusable buffers, image-codec scratch arenas, and Zstd contexts for live
/// frame encoding and decoding.
#[derive(Default)]
pub struct LiveCodecScratch {
    frame_buf: Vec<u8>,
    compress_buf: Vec<u8>,
    decode_buf: Vec<u8>,
    lz4_dec_in: Vec<u8>,
    lz4_block_bufs: [Vec<u8>; MAX_BLOCKS],
    image_pool: Vec<Vec<u8>>,
    image_enc: Option<xb_image_codec::EncoderScratch>,
    image_dec: Option<xb_image_codec::DecoderScratch>,
    zstd_enc_l1: Option<zstd_native::Compressor>,
    zstd_enc_l4: Option<zstd_native::Compressor>,
    zstd_dec: Option<zstd_native::Decompressor>,
    zstd_stream_enc_l1: Option<zstd_native::StreamEncoder>,
    zstd_stream_enc_l4: Option<zstd_native::StreamEncoder>,
    zstd_stream_dec: Option<zstd_native::StreamDecoder>,
    stream_tier: Option<Compression>,
    dec_stream_ready: bool,
    allow_lz4_blocks: bool,
    allow_lz4_fine_blocks: bool,
    disable_lz4_pool: bool,
    parallel_lz4_decode: bool,
    encode_timing: bool,
    last_encode_times_us: (u64, u64),
    last_encode_meta: (usize, u8),
    decode_timing: bool,
    last_decode_timing: DecodeTiming,
}

impl LiveCodecScratch {
    pub fn new() -> Self {
        Self::default()
    }

    /// Call only after negotiating the viewer's end-to-end capabilities.
    pub fn set_lz4_blocks(&mut self, enabled: bool) {
        self.allow_lz4_blocks = enabled;
    }

    /// Enable fine-grained (`256 KiB` min) LZ4 blocks for `512 KiB..6 MiB` frames.
    /// Call only after negotiating `FEAT_LZ4_FINE_BLOCKS`.
    pub fn set_lz4_fine_blocks(&mut self, enabled: bool) {
        self.allow_lz4_fine_blocks = enabled;
    }

    /// Toggle the persistent worker pool for `LZ4_BLOCKS` (enabled by default).
    pub fn set_lz4_pool(&mut self, enabled: bool) {
        self.disable_lz4_pool = !enabled;
    }

    /// Toggle bounded parallel decompression of negotiated `LZ4_BLOCKS` frames.
    /// Disabled by default; opt-in for A/B testing.
    pub fn set_parallel_lz4_decode(&mut self, enabled: bool) {
        self.parallel_lz4_decode = enabled;
    }

    pub fn parallel_lz4_decode(&self) -> bool {
        self.parallel_lz4_decode
    }

    /// Enable or disable per-encode `(serialize_image_us, outer_compress_us)` timing.
    pub fn set_encode_timing(&mut self, enabled: bool) {
        self.encode_timing = enabled;
        if !enabled {
            self.last_encode_times_us = (0, 0);
            self.last_encode_meta = (0, 0);
        }
    }

    /// Returns `(serialize_image_us, outer_compress_us)` from the most recent encode call.
    pub fn encode_times_us(&self) -> (u64, u64) {
        self.last_encode_times_us
    }

    /// Returns `(raw_frame_bytes, lz4_blocks)` from the most recent encode call
    /// when `set_encode_timing(true)` is enabled (`lz4_blocks == 0` for
    /// uncompressed/Zstd, `1` for single-block LZ4, `2..=6` for `LZ4_BLOCKS`).
    pub fn encode_meta(&self) -> (usize, u8) {
        self.last_encode_meta
    }

    /// Read-only view of the most recently serialized raw frame buffer before
    /// outer compression, used for bounded idle shadow sampling.
    pub fn last_encoded_raw(&self) -> &[u8] {
        &self.frame_buf
    }

    /// Enable or disable per-decode outer-decompression / XEDA / body timing.
    pub fn set_decode_timing(&mut self, enabled: bool) {
        self.decode_timing = enabled;
        if !enabled {
            self.last_decode_timing = DecodeTiming::default();
            if let Some(dec) = self.image_dec.as_mut() {
                dec.set_timing(false);
            }
        }
    }

    /// Returns the timing breakdown from the most recent decode call.
    pub fn decode_timing(&self) -> DecodeTiming {
        self.last_decode_timing
    }

    pub fn clear(&mut self) {
        self.frame_buf.clear();
        self.compress_buf.clear();
        self.decode_buf.clear();
        self.image_pool.clear();
        if let Some(enc) = self.zstd_stream_enc_l1.as_mut() {
            enc.reset();
        }
        if let Some(enc) = self.zstd_stream_enc_l4.as_mut() {
            enc.reset();
        }
        if let Some(dec) = self.zstd_stream_dec.as_mut() {
            dec.reset();
        }
        self.stream_tier = None;
        self.dec_stream_ready = false;
    }

    /// Return a single raw pixel buffer back into this scratch arena.
    pub fn recycle_bytes(&mut self, buf: Vec<u8>) {
        if self.image_pool.len() < 4 && buf.len() >= 4096 {
            self.image_pool.push(buf);
        }
    }

    /// Return decoded patch/scroll pixel buffers from a consumed `Frame` back
    /// into this scratch arena so subsequent frames reuse allocated pages
    /// without per-frame kernel zero-page faults.
    pub fn recycle(&mut self, frame: Frame) {
        for op in frame.ops {
            if self.image_pool.len() >= 4 {
                break;
            }
            let buf = match op {
                Op::Patch { bgra, .. } => bgra,
                Op::Scroll(scroll) => scroll.into_data(),
                Op::UpdateLayer { data, .. } | Op::PreviewPatch { data, .. } => data,
                _ => continue,
            };
            if buf.len() >= 4096 {
                self.image_pool.push(buf);
            }
        }
    }
}

pub fn encode_live(frame: &Frame) -> Result<Packet> {
    encode_live_with(frame, false)
}

pub fn encode_live_with(frame: &Frame, xeda: bool) -> Result<Packet> {
    encode_live_with_compression(frame, xeda, Compression::Lz4)
}

pub fn encode_live_with_compression(
    frame: &Frame,
    xeda: bool,
    compression: Compression,
) -> Result<Packet> {
    let mut scratch = LiveCodecScratch::default();
    encode_live_with_scratch(frame, xeda, compression, &mut scratch)
}

fn make_stream_encoder(level: i32) -> zstd_native::StreamEncoder {
    let mut enc = zstd_native::StreamEncoder::new(level);
    let _ = enc.set_window_log(ZSTD_STREAM_WINDOW_LOG);
    enc
}

fn make_stream_decoder() -> zstd_native::StreamDecoder {
    let mut dec = zstd_native::StreamDecoder::new();
    dec.set_window_log_max(ZSTD_STREAM_WINDOW_LOG);
    dec
}

fn encode_stateless_with_tag(
    tag: u16,
    frame: &Frame,
    xeda: bool,
    compression: Compression,
    scratch: &mut LiveCodecScratch,
) -> Result<Packet> {
    let ser_t0 = scratch.encode_timing.then(std::time::Instant::now);
    let want_delta = compression != Compression::Lz4 && should_row_delta(frame);
    let used_delta = super::codec::encode_frame_options_into(
        frame,
        xeda,
        want_delta,
        &mut scratch.frame_buf,
        &mut scratch.image_enc,
    )?;
    let raw_len = scratch.frame_buf.len();
    if raw_len < 1024 {
        if used_delta {
            super::codec::encode_frame_options_into(
                frame,
                xeda,
                false,
                &mut scratch.frame_buf,
                &mut scratch.image_enc,
            )?;
        }
        if scratch.encode_timing {
            scratch.last_encode_times_us = (elapsed_us(ser_t0), 0);
            scratch.last_encode_meta = (scratch.frame_buf.len(), 0);
        }
        return Ok(Packet {
            tag,
            flags: 0,
            stamp: frame.stamp,
            body: scratch.frame_buf.clone(),
        });
    }
    let mut ser_us = elapsed_us(ser_t0);
    let cmp_t0 = scratch.encode_timing.then(std::time::Instant::now);
    if compression == Compression::Lz4
        && matches!(tag, super::codec::FRAME | super::codec::FRAME_SLICE)
        && let Some((block, flags)) = select_block_size(
            raw_len,
            scratch.allow_lz4_blocks,
            scratch.allow_lz4_fine_blocks,
        )
        && std::thread::available_parallelism().is_ok_and(|n| n.get() >= 2)
    {
        let (pkt, blocks) = match pack_blocks(
            &mut scratch.frame_buf,
            block,
            &mut scratch.lz4_block_bufs,
            !scratch.disable_lz4_pool,
        ) {
            Some(body) => (
                Packet {
                    tag,
                    flags,
                    stamp: frame.stamp,
                    body,
                },
                raw_len.div_ceil(block) as u8,
            ),
            None => (
                Packet {
                    tag,
                    flags: 0,
                    stamp: frame.stamp,
                    body: scratch.frame_buf.clone(),
                },
                0u8,
            ),
        };
        enforce_lz4_scratch_budget(true, &mut scratch.lz4_dec_in, &mut scratch.lz4_block_bufs);
        if scratch.encode_timing {
            scratch.last_encode_times_us = (ser_us, elapsed_us(cmp_t0));
            scratch.last_encode_meta = (raw_len, blocks);
        }
        return Ok(pkt);
    }
    match compression {
        Compression::Lz4 => {
            let max_out = lz4_flex::block::get_maximum_output_size(raw_len);
            if scratch.compress_buf.len() < 4 + max_out {
                scratch.compress_buf.resize(4 + max_out, 0);
            }
            scratch.compress_buf[..4].copy_from_slice(&(raw_len as u32).to_le_bytes());
            if let Ok(written) =
                lz4_flex::block::compress_into(&scratch.frame_buf, &mut scratch.compress_buf[4..])
                && 4 + written < raw_len
            {
                if scratch.encode_timing {
                    scratch.last_encode_times_us = (ser_us, elapsed_us(cmp_t0));
                    scratch.last_encode_meta = (raw_len, 1);
                }
                return Ok(Packet {
                    tag,
                    flags: LZ4,
                    stamp: frame.stamp,
                    body: scratch.compress_buf[..4 + written].to_vec(),
                });
            }
        }
        Compression::Zstd1 | Compression::Zstd4 => {
            let enc = if compression == Compression::Zstd4 {
                scratch
                    .zstd_enc_l4
                    .get_or_insert_with(|| zstd_native::Compressor::new(4))
            } else {
                scratch
                    .zstd_enc_l1
                    .get_or_insert_with(|| zstd_native::Compressor::new(1))
            };
            // Only keep compressed output when strictly smaller than raw_len.
            scratch.compress_buf.resize(raw_len - 1, 0);
            scratch.compress_buf[..4].copy_from_slice(&(raw_len as u32).to_le_bytes());
            if let Ok(written) =
                enc.compress_to_slice(&scratch.frame_buf, &mut scratch.compress_buf[4..])
                && 4 + written < raw_len
            {
                if scratch.encode_timing {
                    scratch.last_encode_times_us = (ser_us, elapsed_us(cmp_t0));
                    scratch.last_encode_meta = (raw_len, 0);
                }
                return Ok(Packet {
                    tag,
                    flags: ZSTD | if used_delta { ROW_DELTA } else { 0 },
                    stamp: frame.stamp,
                    body: scratch.compress_buf[..4 + written].to_vec(),
                });
            } else if used_delta {
                // Never emit ROW_DELTA without a shrinking compressed frame.
                let cmp_us = elapsed_us(cmp_t0);
                let re_t0 = scratch.encode_timing.then(std::time::Instant::now);
                super::codec::encode_frame_options_into(
                    frame,
                    xeda,
                    false,
                    &mut scratch.frame_buf,
                    &mut scratch.image_enc,
                )?;
                if scratch.encode_timing {
                    ser_us = ser_us.saturating_add(elapsed_us(re_t0));
                    scratch.last_encode_times_us = (ser_us, cmp_us);
                    scratch.last_encode_meta = (scratch.frame_buf.len(), 0);
                }
                return Ok(Packet {
                    tag,
                    flags: 0,
                    stamp: frame.stamp,
                    body: scratch.frame_buf.clone(),
                });
            }
        }
    }
    if scratch.encode_timing {
        scratch.last_encode_times_us = (ser_us, elapsed_us(cmp_t0));
        scratch.last_encode_meta = (raw_len, 0);
    }
    Ok(Packet {
        tag,
        flags: 0,
        stamp: frame.stamp,
        body: scratch.frame_buf.clone(),
    })
}

pub fn encode_live_with_scratch(
    frame: &Frame,
    xeda: bool,
    compression: Compression,
    scratch: &mut LiveCodecScratch,
) -> Result<Packet> {
    encode_stateless_with_tag(super::codec::FRAME, frame, xeda, compression, scratch)
}

fn encode_streaming_with_tag(
    tag: u16,
    frame: &Frame,
    xeda: bool,
    compression: Compression,
    force_reset: bool,
    scratch: &mut LiveCodecScratch,
) -> Result<Packet> {
    if compression == Compression::Lz4 {
        scratch.stream_tier = None;
        return encode_stateless_with_tag(tag, frame, xeda, compression, scratch);
    }
    let ser_t0 = scratch.encode_timing.then(std::time::Instant::now);
    let want_delta = should_row_delta(frame);
    let used_delta = super::codec::encode_frame_options_into(
        frame,
        xeda,
        want_delta,
        &mut scratch.frame_buf,
        &mut scratch.image_enc,
    )?;
    let raw_len = scratch.frame_buf.len();
    if raw_len < 1024 {
        scratch.stream_tier = None;
        if used_delta {
            super::codec::encode_frame_options_into(
                frame,
                xeda,
                false,
                &mut scratch.frame_buf,
                &mut scratch.image_enc,
            )?;
        }
        if scratch.encode_timing {
            scratch.last_encode_times_us = (elapsed_us(ser_t0), 0);
            scratch.last_encode_meta = (scratch.frame_buf.len(), 0);
        }
        return Ok(Packet {
            tag,
            flags: 0,
            stamp: frame.stamp,
            body: scratch.frame_buf.clone(),
        });
    }
    let mut ser_us = elapsed_us(ser_t0);
    let cmp_t0 = scratch.encode_timing.then(std::time::Instant::now);

    let need_reset = force_reset || scratch.stream_tier != Some(compression);
    let enc = if compression == Compression::Zstd4 {
        scratch
            .zstd_stream_enc_l4
            .get_or_insert_with(|| make_stream_encoder(4))
    } else {
        scratch
            .zstd_stream_enc_l1
            .get_or_insert_with(|| make_stream_encoder(1))
    };
    if need_reset {
        enc.reset();
        let _ = enc.set_window_log(ZSTD_STREAM_WINDOW_LOG);
    }

    // Only keep compressed output when strictly smaller than raw_len.
    let limit = raw_len - 1;
    scratch.compress_buf.resize(limit, 0);
    scratch.compress_buf[..4].copy_from_slice(&(raw_len as u32).to_le_bytes());
    let mut in_off = 0usize;
    let mut out_off = 4usize;
    let mut fit = true;
    loop {
        let Ok(p) = enc.compress(
            &scratch.frame_buf[in_off..],
            &mut scratch.compress_buf[out_off..],
            zstd_native::EndOp::Flush,
        ) else {
            fit = false;
            break;
        };
        in_off += p.read;
        out_off += p.written;
        if in_off == raw_len && p.remaining == 0 {
            break;
        }
        if out_off >= limit || (p.read == 0 && p.written == 0) {
            fit = false;
            break;
        }
    }

    if fit && out_off < raw_len {
        scratch.stream_tier = Some(compression);
        let mut flags = ZSTD | ZSTD_STREAM;
        if need_reset {
            flags |= ZSTD_STREAM_RESET;
        }
        if used_delta {
            flags |= ROW_DELTA;
        }
        if scratch.encode_timing {
            scratch.last_encode_times_us = (ser_us, elapsed_us(cmp_t0));
            scratch.last_encode_meta = (raw_len, 0);
        }
        return Ok(Packet {
            tag,
            flags,
            stamp: frame.stamp,
            body: scratch.compress_buf[..out_off].to_vec(),
        });
    }

    // Incompressible or exceeded raw_len: reset stream state so the next
    // Zstd frame emits ZSTD_STREAM_RESET and stays synchronized with the decoder.
    enc.reset();
    scratch.stream_tier = None;
    let cmp_us = elapsed_us(cmp_t0);
    if used_delta {
        let re_t0 = scratch.encode_timing.then(std::time::Instant::now);
        super::codec::encode_frame_options_into(
            frame,
            xeda,
            false,
            &mut scratch.frame_buf,
            &mut scratch.image_enc,
        )?;
        if scratch.encode_timing {
            ser_us = ser_us.saturating_add(elapsed_us(re_t0));
        }
    }
    if scratch.encode_timing {
        scratch.last_encode_times_us = (ser_us, cmp_us);
        scratch.last_encode_meta = (scratch.frame_buf.len(), 0);
    }
    Ok(Packet {
        tag,
        flags: 0,
        stamp: frame.stamp,
        body: scratch.frame_buf.clone(),
    })
}

/// Encode a reliable live frame using a bounded 512 KiB (`window_log = 19`)
/// sliding-window Zstd stream when `compression` is `Zstd1` or `Zstd4`.
///
/// The stream resets automatically on `reset_stream`, `frame.base == 0`, or
/// tier changes, emitting `ZSTD | ZSTD_STREAM | ZSTD_STREAM_RESET`. Subsequent
/// frames flush-continue (`EndOp::Flush`) with `ZSTD | ZSTD_STREAM`. If a
/// frame is too small (`< 1024` bytes) or incompressible (`>= raw_len`), it is
/// emitted uncompressed (`flags = 0`) and `stream_tier` is cleared so the next
/// Zstd-compressed frame cleanly resets both encoder and decoder.
pub fn encode_live_streaming_with_scratch(
    frame: &Frame,
    xeda: bool,
    compression: Compression,
    reset_stream: bool,
    scratch: &mut LiveCodecScratch,
) -> Result<Packet> {
    encode_streaming_with_tag(
        super::codec::FRAME,
        frame,
        xeda,
        compression,
        reset_stream || frame.base == 0,
        scratch,
    )
}

/// Encode one slice of a multi-slice reliable update (`tag` must be
/// `FRAME_SLICE` for leading slices or `FRAME` for the final committing slice).
/// Pass `force_reset = true` on slice `0` when resetting the Zstd stream (including
/// `base == 0`), and `force_reset = false` on slices `1..K` so adjacent bands
/// share the 512 KiB sliding-window Zstd dictionary across slice boundaries.
pub fn encode_live_slice_streaming_with_scratch(
    tag: u16,
    frame: &Frame,
    xeda: bool,
    compression: Compression,
    force_reset: bool,
    scratch: &mut LiveCodecScratch,
) -> Result<Packet> {
    if !matches!(tag, super::codec::FRAME_SLICE | super::codec::FRAME) {
        return Err(Error::Unsupported);
    }
    encode_streaming_with_tag(tag, frame, xeda, compression, force_reset, scratch)
}

/// Encode a droppable ephemeral `PREVIEW_FRAME` (`tag = 4`). Every op must be
/// `Op::PreviewPatch`; always uses stateless LZ4/Zstd and never touches the
/// streaming Zstd encoder context.
pub fn encode_preview_live_with_scratch(
    frame: &Frame,
    xeda: bool,
    compression: Compression,
    scratch: &mut LiveCodecScratch,
) -> Result<Packet> {
    if !frame
        .ops
        .iter()
        .all(|op| matches!(op, Op::PreviewPatch { .. }))
    {
        return Err(Error::Unsupported);
    }
    encode_stateless_with_tag(
        super::codec::PREVIEW_FRAME,
        frame,
        xeda,
        compression,
        scratch,
    )
}

pub fn decode_live(p: &Packet) -> Result<Frame> {
    let mut scratch = LiveCodecScratch::default();
    decode_live_with_scratch(p, &mut scratch)
}

fn decode_with_tag(
    p: &Packet,
    expected_tag: u16,
    allow_stream: bool,
    scratch: &mut LiveCodecScratch,
) -> Result<Frame> {
    if p.tag != expected_tag {
        return Err(Error::Unsupported);
    }
    if scratch.decode_timing {
        let dec = scratch
            .image_dec
            .get_or_insert_with(xb_image_codec::DecoderScratch::new);
        dec.set_timing(true);
        dec.reset_stats();
    }
    if p.flags == 0 {
        let body_t0 = scratch.decode_timing.then(std::time::Instant::now);
        let frame = super::codec::decode_frame_body(
            p.stamp,
            &p.body,
            false,
            &mut scratch.image_dec,
            &mut scratch.image_pool,
        )?;
        if scratch.decode_timing {
            let xeda = scratch
                .image_dec
                .as_ref()
                .map(xb_image_codec::DecoderScratch::stats);
            scratch.last_decode_timing = DecodeTiming {
                decompress_us: 0,
                xeda_us: xeda.map_or(0, |s| s.decode_us),
                body_us: elapsed_us(body_t0),
                xeda_tiles: xeda.map_or(0, |s| s.tiles),
                lz4_blocks_parallel: false,
            };
        }
        return Ok(frame);
    }
    let allowed = if allow_stream {
        CODEC_MASK | ROW_DELTA | ZSTD_STREAM | ZSTD_STREAM_RESET | LZ4_BLOCKS | LZ4_FINE_BLOCKS
    } else {
        CODEC_MASK | ROW_DELTA
    };
    if p.flags & !allowed != 0 {
        return Err(Error::Unsupported);
    }
    let codec = p.flags & CODEC_MASK;
    let row_delta = p.flags & ROW_DELTA != 0;
    let stream = p.flags & ZSTD_STREAM != 0;
    let stream_reset = p.flags & ZSTD_STREAM_RESET != 0;
    if !matches!(codec, LZ4 | ZSTD)
        || (p.flags & LZ4_BLOCKS != 0 && codec != LZ4)
        || (p.flags & LZ4_FINE_BLOCKS != 0 && p.flags & LZ4_BLOCKS == 0)
        || (row_delta && codec != ZSTD)
        || (stream && codec != ZSTD)
        || (stream_reset && !stream)
    {
        return Err(Error::Unsupported);
    }
    if stream && !stream_reset && !scratch.dec_stream_ready {
        return Err(Error::Reset);
    }
    let mut r = Reader::new(&p.body);
    let len = r.u32()? as usize;
    if !(20..=MAX_BODY).contains(&len) || p.body.len() >= len {
        if stream {
            scratch.dec_stream_ready = false;
        }
        return Err(Error::Limit);
    }
    let payload = &p.body[4..];
    if payload.is_empty() {
        if stream {
            scratch.dec_stream_ready = false;
        }
        return Err(Error::Length);
    }
    // Preserve high-water initialized length so repeated frames skip memset(0)
    // before the decompressor overwrites `&mut decode_buf[..len]`.
    if scratch.decode_buf.len() < len {
        scratch.decode_buf.resize(len, 0);
    }
    let out = &mut scratch.decode_buf[..len];
    let decomp_t0 = scratch.decode_timing.then(std::time::Instant::now);
    let mut lz4_blocks_parallel = false;
    match codec {
        LZ4 if p.flags & LZ4_BLOCKS != 0 => {
            let fine = p.flags & LZ4_FINE_BLOCKS != 0;
            lz4_blocks_parallel = unpack_blocks(
                payload,
                out,
                fine,
                scratch.parallel_lz4_decode,
                !scratch.disable_lz4_pool,
                &mut scratch.lz4_dec_in,
                &mut scratch.lz4_block_bufs,
            )?;
        }
        LZ4 => {
            let expanded =
                lz4_flex::block::decompress_into(payload, out).map_err(|_| Error::Length)?;
            if expanded != len {
                return Err(Error::Length);
            }
        }
        ZSTD if stream => {
            let dec = scratch
                .zstd_stream_dec
                .get_or_insert_with(make_stream_decoder);
            if stream_reset {
                if !payload.starts_with(&ZSTD_MAGIC) {
                    scratch.dec_stream_ready = false;
                    dec.reset();
                    return Err(Error::Unsupported);
                }
                dec.reset();
                scratch.dec_stream_ready = true;
            }
            let mut in_off = 0usize;
            let mut out_off = 0usize;
            while in_off < payload.len() || out_off < len {
                let Ok(progress) = dec.decode(&payload[in_off..], &mut out[out_off..]) else {
                    scratch.dec_stream_ready = false;
                    dec.reset();
                    return Err(Error::Length);
                };
                in_off += progress.read;
                out_off += progress.written;
                if progress.read == 0 && progress.written == 0 {
                    scratch.dec_stream_ready = false;
                    dec.reset();
                    return Err(Error::Length);
                }
                if out_off == len && in_off < payload.len() {
                    scratch.dec_stream_ready = false;
                    dec.reset();
                    return Err(Error::Limit);
                }
            }
            if out_off != len || in_off != payload.len() {
                scratch.dec_stream_ready = false;
                dec.reset();
                return Err(Error::Length);
            }
        }
        ZSTD => {
            if !payload.starts_with(&ZSTD_MAGIC) {
                return Err(Error::Unsupported);
            }
            if zstd_native::frame_compressed_size(payload) != Ok(payload.len())
                || zstd_native::content_size(payload) != Ok(Some(len as u64))
            {
                return Err(Error::Length);
            }
            let dec = scratch
                .zstd_dec
                .get_or_insert_with(zstd_native::Decompressor::new);
            let expanded = dec
                .decompress_to_slice(payload, out)
                .map_err(|_| Error::Length)?;
            if expanded != len {
                return Err(Error::Length);
            }
        }
        _ => unreachable!(),
    }
    let decompress_us = elapsed_us(decomp_t0);
    let body_t0 = scratch.decode_timing.then(std::time::Instant::now);
    let frame = super::codec::decode_frame_body(
        p.stamp,
        out,
        row_delta,
        &mut scratch.image_dec,
        &mut scratch.image_pool,
    )?;
    if scratch.decode_timing {
        let xeda = scratch
            .image_dec
            .as_ref()
            .map(xb_image_codec::DecoderScratch::stats);
        scratch.last_decode_timing = DecodeTiming {
            decompress_us,
            xeda_us: xeda.map_or(0, |s| s.decode_us),
            body_us: elapsed_us(body_t0),
            xeda_tiles: xeda.map_or(0, |s| s.tiles),
            lz4_blocks_parallel,
        };
    }
    Ok(frame)
}

pub fn decode_live_with_scratch(p: &Packet, scratch: &mut LiveCodecScratch) -> Result<Frame> {
    decode_with_tag(p, super::codec::FRAME, true, scratch)
}

/// Decode a reliable progressive `FRAME_SLICE` (`tag = 5`), advancing streaming
/// Zstd state identically to `FRAME` (`tag = 1`).
pub fn decode_live_slice_with_scratch(p: &Packet, scratch: &mut LiveCodecScratch) -> Result<Frame> {
    decode_with_tag(p, super::codec::FRAME_SLICE, true, scratch)
}

/// Decode a droppable ephemeral `PREVIEW_FRAME` (`tag = 4`). Rejects streaming
/// flags and any non-`Op::PreviewPatch` op; never touches streaming Zstd state.
pub fn decode_preview_live_with_scratch(
    p: &Packet,
    scratch: &mut LiveCodecScratch,
) -> Result<Frame> {
    let frame = decode_with_tag(p, super::codec::PREVIEW_FRAME, false, scratch)?;
    if !frame
        .ops
        .iter()
        .all(|op| matches!(op, Op::PreviewPatch { .. }))
    {
        return Err(Error::Unsupported);
    }
    Ok(frame)
}

/// At most one cursor update may precede the response to a Poll. The frame
/// header names the previously confirmed image, not a new drawing transaction.
pub const CURSOR: u16 = 34;
pub const CURSOR_LIMIT: u16 = 256;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CursorShape {
    pub width: u16,
    pub height: u16,
    pub xhot: u16,
    pub yhot: u16,
    pub argb: Vec<u32>,
}
impl CursorShape {
    pub fn check(&self) -> Result<()> {
        if self.width == 0
            && self.height == 0
            && self.xhot == 0
            && self.yhot == 0
            && self.argb.is_empty()
        {
            return Ok(());
        }
        if self.width > CURSOR_LIMIT
            || self.height > CURSOR_LIMIT
            || self.xhot >= self.width
            || self.yhot >= self.height
        {
            return Err(Error::Bounds);
        }
        if self.argb.len() != usize::from(self.width) * usize::from(self.height) {
            return Err(Error::Length);
        }
        Ok(())
    }
    pub fn packet(&self, stamp: Stamp) -> Result<Packet> {
        self.check()?;
        if stamp.epoch == 0 {
            return Err(Error::Sequence);
        }
        let mut body = Vec::with_capacity(8 + self.argb.len() * 4);
        for n in [self.width, self.height, self.xhot, self.yhot] {
            body.extend(n.to_le_bytes());
        }
        for value in &self.argb {
            body.extend(value.to_le_bytes());
        }
        Ok(Packet {
            tag: CURSOR,
            flags: 0,
            stamp,
            body,
        })
    }
    pub fn parse(p: &Packet, previous: Stamp) -> Result<Self> {
        if p.tag != CURSOR || p.stamp != previous || previous.epoch == 0 || p.flags != 0 {
            return Err(Error::Sequence);
        }
        let mut r = Reader::new(&p.body);
        let (width, height, xhot, yhot) = (r.u16()?, r.u16()?, r.u16()?, r.u16()?);
        if width > CURSOR_LIMIT || height > CURSOR_LIMIT {
            return Err(Error::Bounds);
        }
        let n = usize::from(width) * usize::from(height);
        let argb = r
            .take(4 * n)?
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&b| u32::from_le_bytes(b))
            .collect();
        r.end()?;
        let shape = Self {
            width,
            height,
            xhot,
            yhot,
            argb,
        };
        shape.check()?;
        Ok(shape)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssistEntry {
    pub name: String,
    pub access: control::ShadowAccess,
    pub is_admin: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AssistNotice {
    pub viewers: Vec<AssistEntry>,
}

impl AssistNotice {
    pub fn check(&self) -> Result<()> {
        if self.viewers.len() > MAX_ASSISTANTS {
            return Err(Error::Limit);
        }
        for entry in &self.viewers {
            if entry.name.is_empty()
                || entry.name.len() > 64
                || entry.name.chars().any(char::is_control)
            {
                return Err(Error::Length);
            }
        }
        Ok(())
    }

    pub fn packet(&self, stamp: Stamp) -> Result<Packet> {
        self.check()?;
        if stamp.epoch == 0 {
            return Err(Error::Sequence);
        }
        let mut body = Vec::with_capacity(1 + self.viewers.len() * 16);
        body.push(self.viewers.len() as u8);
        for v in &self.viewers {
            body.push(v.access as u8);
            body.push(u8::from(v.is_admin));
            body.push(v.name.len() as u8);
            body.extend(v.name.as_bytes());
        }
        Ok(Packet {
            tag: ASSIST,
            flags: 0,
            stamp,
            body,
        })
    }

    pub fn parse(p: &Packet, previous: Stamp) -> Result<Self> {
        if p.tag != ASSIST || p.stamp != previous || previous.epoch == 0 || p.flags != 0 {
            return Err(Error::Sequence);
        }
        let mut r = Reader::new(&p.body);
        let n = r.take(1)?[0] as usize;
        if n > MAX_ASSISTANTS {
            return Err(Error::Limit);
        }
        let mut viewers = Vec::with_capacity(n);
        for _ in 0..n {
            let access = control::ShadowAccess::read(&mut r)?;
            let admin_flag = r.take(1)?[0];
            if admin_flag > 1 {
                return Err(Error::Unsupported);
            }
            let len = r.take(1)?[0] as usize;
            if !(1..=64).contains(&len) {
                return Err(Error::Length);
            }
            let name = std::str::from_utf8(r.take(len)?)
                .map_err(|_| Error::Unsupported)?
                .to_owned();
            if name.chars().any(char::is_control) {
                return Err(Error::Unsupported);
            }
            viewers.push(AssistEntry {
                name,
                access,
                is_admin: admin_flag == 1,
            });
        }
        r.end()?;
        Ok(Self { viewers })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_stream_prefix_exhausts_buffered_512k_prefix_before_target_decode() {
        // Construct > 576 KiB of compressible data where StreamDecoder buffers
        // hundreds of KiB internally if callers only check `!rem.is_empty()`.
        let mut raw = Vec::with_capacity(640 * 1024);
        let mut st = 0x1234_5678_9abc_def0u64;
        for blk in 0..(640 * 1024 / 32) {
            if blk % 4 != 0 {
                let pat = ((blk % 17) as u64).wrapping_mul(0x0102_0304_0506_0708);
                for _ in 0..4 {
                    raw.extend_from_slice(&pat.to_le_bytes());
                }
            } else {
                for _ in 0..4 {
                    st = st
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    raw.extend_from_slice(&st.to_le_bytes());
                }
            }
        }
        let (prefix, target) = select_probe_window(&raw);
        assert_eq!(prefix.len(), SHADOW_MAX_PREFIX_BYTES);
        assert_eq!(target.len(), SHADOW_MAX_PROBE_BYTES);

        let mut probe = ShadowProbeScratch::new();
        for level in [1, 4] {
            let enc = if level == 4 {
                &mut probe.zstd_l4
            } else {
                &mut probe.zstd_l1
            };
            enc.reset();
            enc.set_window_log(ZSTD_STREAM_WINDOW_LOG).unwrap();
            let np = flush_stream_chunk(enc, prefix, &mut probe.prefix_cmp_buf).unwrap();
            let nt = flush_stream_chunk(enc, target, &mut probe.out_buf).unwrap();
            assert!(nt < target.len());

            probe.zstd_dec.reset();
            assert!(drain_stream_prefix(
                &mut probe.zstd_dec,
                &probe.prefix_cmp_buf[..np],
                prefix.len(),
                &mut probe.dec_buf,
            ));
            assert!(decode_stream_chunk(
                &mut probe.zstd_dec,
                &probe.out_buf[..nt],
                &mut probe.dec_buf[..target.len()],
            ));
            assert_eq!(
                &probe.dec_buf[..target.len()],
                target,
                "level {level} decoded prefix tail instead of target"
            );
        }
    }

    #[test]
    fn asynchronous_input_rejects_gaps_replays_and_prior_geometry() {
        let mut tx = InputStream::new(5);
        let mut rx = InputStream::new(5);
        let size = Size { w: 600, h: 400 };
        let events = [
            Input::Motion { x: 480, y: 100 },
            Input::Button {
                button: 9,
                down: true,
            },
        ];
        assert!(tx.encode(&[]).is_err());
        assert!(tx.encode(&[Input::ReleaseAll; MAX_INPUT + 1]).is_err());
        let first = tx.encode(&events).unwrap();
        let second = tx.encode(&[Input::ReleaseAll]).unwrap();
        assert_eq!(rx.decode(&second, size), Err(Error::Sequence));
        assert_eq!(
            rx.decode(&first, Size { w: 480, h: 400 }),
            Err(Error::Bounds)
        );
        assert_eq!(rx.decode(&first, size).unwrap(), events);
        assert_eq!(rx.decode(&first, size), Err(Error::Sequence));
        assert_eq!(
            InputStream::new(6).decode(&first, size),
            Err(Error::Sequence)
        );
        assert_eq!(rx.decode(&second, size).unwrap(), [Input::ReleaseAll]);
        let mut old = tx.encode(&events).unwrap();
        rx.resized().unwrap();
        rx.resized().unwrap();
        assert_eq!(rx.decode(&old, size), Err(Error::Sequence));
        old.body[..8].copy_from_slice(&2u64.to_le_bytes());
        old.body.push(3);
        assert!(rx.decode(&old, size).is_err());
        old.body.pop();
        assert_eq!(rx.decode(&old, size).unwrap(), events);
    }

    fn synthetic_compressible_6mib() -> Vec<u8> {
        let len = 6 * 1024 * 1024;
        let mut raw = Vec::with_capacity(len);
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        while raw.len() < len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let run = 8 + ((state as usize) % 24);
            let value = ((state >> 24) & 0x3f) as u8;
            let take = run.min(len - raw.len());
            raw.extend(std::iter::repeat_n(value, take));
        }
        raw
    }

    static TEST_LZ4_GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn parallel_lz4_gate_falls_back_to_serial_when_busy() {
        let _test_guard = TEST_LZ4_GATE.lock().unwrap_or_else(|e| e.into_inner());
        let mut raw = synthetic_compressible_6mib();
        let block = block_size(raw.len()).expect("6 MiB should split into blocks");
        let mut bufs: [Vec<u8>; MAX_BLOCKS] = std::array::from_fn(|_| Vec::new());
        let mut dec_in = Vec::new();
        let body =
            pack_blocks(&mut raw, block, &mut bufs, true).expect("synthetic payload must compress");
        let payload = &body[4..];
        let mut out = vec![0u8; raw.len()];

        let mut guards = Vec::new();
        while let Some(slot) = try_parallel_slot() {
            guards.push(slot);
        }
        assert!(!guards.is_empty());

        let used_parallel =
            unpack_blocks(payload, &mut out, false, true, true, &mut dec_in, &mut bufs).unwrap();
        assert!(!used_parallel, "busy gate must fall back to serial");
        assert_eq!(out, raw);

        drop(guards);
        assert!(
            ACTIVE_PARALLEL_LZ4_DECODES.load(std::sync::atomic::Ordering::Acquire)
                <= MAX_PARALLEL_LZ4_DECODES
        );

        out.fill(0);
        let _ =
            unpack_blocks(payload, &mut out, false, true, true, &mut dec_in, &mut bufs).unwrap();
        assert_eq!(out, raw);
        assert!(
            ACTIVE_PARALLEL_LZ4_DECODES.load(std::sync::atomic::Ordering::Acquire)
                <= MAX_PARALLEL_LZ4_DECODES
        );
    }

    #[test]
    #[ignore]
    fn bench_lz4_blocks_serial_vs_parallel() {
        let mut raw = synthetic_compressible_6mib();
        let block = block_size(raw.len()).expect("6 MiB should split into blocks");
        let count = raw.len().div_ceil(block);
        let mut bufs: [Vec<u8>; MAX_BLOCKS] = std::array::from_fn(|_| Vec::new());
        let mut dec_in = Vec::new();
        let body =
            pack_blocks(&mut raw, block, &mut bufs, true).expect("synthetic payload must compress");
        let payload = &body[4..];
        let mut out = vec![0u8; raw.len()];

        let mut measure = |parallel: bool| -> (u64, u64, bool) {
            let mut ran_parallel = false;
            for _ in 0..5 {
                ran_parallel |= unpack_blocks(
                    payload,
                    &mut out,
                    false,
                    parallel,
                    true,
                    &mut dec_in,
                    &mut bufs,
                )
                .unwrap();
            }
            let mut samples = Vec::with_capacity(50);
            for _ in 0..50 {
                let t0 = std::time::Instant::now();
                ran_parallel |= unpack_blocks(
                    payload,
                    &mut out,
                    false,
                    parallel,
                    true,
                    &mut dec_in,
                    &mut bufs,
                )
                .unwrap();
                samples.push(t0.elapsed().as_micros() as u64);
            }
            assert_eq!(out, raw);
            samples.sort_unstable();
            let median = samples[samples.len() / 2];
            let p90 = samples[(samples.len() * 9) / 10];
            (median, p90, ran_parallel)
        };

        let avail = std::thread::available_parallelism().map_or(1, |n| n.get());
        let (ser_med, ser_p90, ser_par) = measure(false);
        let (par_med, par_p90, par_par) = measure(true);
        println!(
            "avail={avail} blocks={count} body={} raw={} serial_med_us={ser_med} serial_p90_us={ser_p90} serial_ran_parallel={ser_par} parallel_med_us={par_med} parallel_p90_us={par_p90} parallel_ran_parallel={par_par}",
            body.len(),
            raw.len(),
        );
    }

    #[test]
    fn pooled_unpack_enforces_capacity_budget_and_keeps_out_clean_on_short_block() {
        let _test_guard = TEST_LZ4_GATE.lock().unwrap_or_else(|e| e.into_inner());
        // 34 MiB (> 32 MiB retention cap), 6 blocks, last block valid LZ4 but 1 B short.
        let total = 34 * 1024 * 1024;
        let block = block_size(total).expect("34 MiB splits into 6 blocks");
        let last_len = total - 5 * block;
        let full_chunk = vec![0x5au8; block];
        let short_last = lz4_flex::block::compress(&vec![0x5au8; last_len - 1]);
        let full_comp = lz4_flex::block::compress(&full_chunk);
        assert!(full_comp.len() < block && short_last.len() < last_len);

        let mut payload = Vec::new();
        for _ in 0..5 {
            payload.extend_from_slice(&(full_comp.len() as u32).to_le_bytes());
            payload.extend_from_slice(&full_comp);
        }
        payload.extend_from_slice(&(short_last.len() as u32).to_le_bytes());
        payload.extend_from_slice(&short_last);

        let mut out = vec![0xabu8; total];
        let mut dec_in = Vec::new();
        let mut bufs: [Vec<u8>; MAX_BLOCKS] = std::array::from_fn(|_| Vec::new());
        let can_pool = std::thread::available_parallelism().is_ok_and(|n| n.get() >= 2)
            && lz4_worker_pool().workers >= 1;
        let err = unpack_blocks(
            &payload,
            &mut out,
            false,
            true,
            true,
            &mut dec_in,
            &mut bufs,
        );
        assert_eq!(err.unwrap_err(), Error::Length);
        if can_pool {
            assert!(
                out.iter().all(|&b| b == 0xab),
                "pooled unpack must not mutate out when a later block decompresses short"
            );
        }
        assert_eq!(total_block_cap(&bufs), 0);
        assert_eq!(dec_in.capacity(), 0);

        // Actual Vec capacity growth across 18 MiB -> 22 MiB must also stay bounded.
        let mut raw_18 = vec![0x33u8; 18 * 1024 * 1024];
        let block_18 = block_size(raw_18.len()).unwrap();
        let _ = pack_blocks(&mut raw_18, block_18, &mut bufs, true).unwrap();
        assert!(total_block_cap(&bufs) <= MAX_RETAINED_BLOCK_BYTES);

        let mut raw_22 = vec![0x44u8; 22 * 1024 * 1024];
        let block_22 = block_size(raw_22.len()).unwrap();
        let body_22 = pack_blocks(&mut raw_22, block_22, &mut bufs, true).unwrap();
        assert!(total_block_cap(&bufs) <= MAX_RETAINED_BLOCK_BYTES);

        let mut out_22 = vec![0u8; raw_22.len()];
        let ran_par = unpack_blocks(
            &body_22[4..],
            &mut out_22,
            false,
            true,
            true,
            &mut dec_in,
            &mut bufs,
        )
        .unwrap();
        if can_pool {
            assert!(ran_par, "expected valid 22 MiB frame to use pooled decode");
        }
        assert_eq!(out_22, raw_22);
        assert!(
            dec_in.capacity().saturating_add(total_block_cap(&bufs)) <= MAX_RETAINED_BLOCK_BYTES
        );

        // Oversized 42 MiB literal payload must evict both block_bufs and dec_in.
        let total_42 = 42 * 1024 * 1024;
        let block_42 = block_size(total_42).unwrap();
        let mut payload_42 = Vec::with_capacity(total_42 + 24);
        for i in 0..6 {
            let len = if i == 5 {
                total_42 - 5 * block_42
            } else {
                block_42
            };
            payload_42.extend_from_slice(&(len as u32).to_le_bytes());
            payload_42.extend(std::iter::repeat_n(0x7eu8, len));
        }
        let mut out_42 = vec![0u8; total_42];
        let _ = unpack_blocks(
            &payload_42,
            &mut out_42,
            false,
            true,
            true,
            &mut dec_in,
            &mut bufs,
        )
        .unwrap();
        assert_eq!(total_block_cap(&bufs), 0);
        assert_eq!(dec_in.capacity(), 0);
    }

    #[test]
    fn mixed_decode_then_encode_enforces_combined_lz4_scratch_budget() {
        let _test_guard = TEST_LZ4_GATE.lock().unwrap_or_else(|e| e.into_inner());
        let mut scratch = LiveCodecScratch::new();
        scratch.set_lz4_blocks(true);
        scratch.set_parallel_lz4_decode(true);

        // Decode a 2048x1536 UpdateLayer (~10 MiB pseudo-random + white tail).
        let dec_size = Size { w: 2048, h: 1536 };
        let mut dec_bgra = vec![255u8; dec_size.pixels().unwrap() * 4];
        let mut state = 0x243f_6a88_85a3_08d3u64;
        for b in &mut dec_bgra[..10 * 1024 * 1024] {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *b = (state >> 24) as u8;
        }
        let f_dec = Frame {
            stamp: Stamp { epoch: 1, frame: 1 },
            base: 0,
            size: dec_size,
            ops: vec![Op::UpdateLayer {
                layer: Handle {
                    id: 1,
                    generation: 1,
                },
                rect: dec_size.full(),
                data: dec_bgra,
            }],
        };
        let mut enc_only = LiveCodecScratch::new();
        enc_only.set_lz4_blocks(true);
        let pkt_dec =
            encode_live_with_scratch(&f_dec, false, Compression::Lz4, &mut enc_only).unwrap();
        assert_eq!(
            decode_live_with_scratch(&pkt_dec, &mut scratch).unwrap(),
            f_dec
        );

        // Reuse the same scratch to encode a 2560x2560 white UpdateLayer.
        let enc_size = Size { w: 2560, h: 2560 };
        let f_enc = Frame {
            stamp: Stamp { epoch: 1, frame: 2 },
            base: 0,
            size: enc_size,
            ops: vec![Op::UpdateLayer {
                layer: Handle {
                    id: 1,
                    generation: 2,
                },
                rect: enc_size.full(),
                data: vec![255u8; enc_size.pixels().unwrap() * 4],
            }],
        };
        let pkt_enc =
            encode_live_with_scratch(&f_enc, false, Compression::Lz4, &mut scratch).unwrap();
        assert_eq!(decode_live(&pkt_enc).unwrap(), f_enc);
        let combined = scratch
            .lz4_dec_in
            .capacity()
            .saturating_add(total_block_cap(&scratch.lz4_block_bufs));
        assert!(
            combined <= MAX_RETAINED_BLOCK_BYTES,
            "combined LZ4 scratch capacity {combined} exceeded {MAX_RETAINED_BLOCK_BYTES}"
        );
    }
}

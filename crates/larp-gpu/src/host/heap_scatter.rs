//! The fed graphics heap's copies as one compute scatter (`LARP_HEAP_SCATTER`,
//! on unless `0`/`off`).
//!
//! L17/L18: every frame in the world sends 13,000-24,000 pieces of the fed
//! heap (`crate::heapfeed`) as as many `CopyBufferRegion`s on the copy
//! queue, recorded on the title's render thread (19-34% of its samples).
//! The pieces are scattered over the heap (heap adjacency alone joins ~6%)
//! and ~4,000 of them a frame overlap an earlier piece of the same send.
//! Joining across gaps is not safe: shaders write the heap's card buffer.
//!
//! So: the send's pieces, in the order given (their bytes' order, as the
//! copy queue ran them), are made disjoint on the CPU, a later piece's
//! bytes winning ([`trim`]); the disjoint parts go into upload memory as a
//! list of jobs ([`jobs`]) and one compute list copies every byte of them
//! (one dispatch per upload buffer the bytes are in). Each byte of the heap
//! ends with what the last copy of it would have left: the same bytes as
//! the copies, in fewer calls.
//!
//! Ordering, the same as the copy queue's:
//! - the scatter queue (a compute queue of its own) runs a send's list only
//!   behind everything the copy queue was sent before it (it waits for the
//!   copy queue's fence, signalled behind this send's other copies), and
//!   the copy queue runs nothing sent after a scatter before it
//!   ([`copy_queue_behind`]): one timeline, as when the heap's copies were
//!   on the copy queue, last in their send;
//! - each scatter list is one `ExecuteCommandLists` with a fence signal of
//!   its own: a later send's writes land after an earlier one's, as the
//!   copy queue's lists did;
//! - every host submission from this one on goes behind it
//!   ([`behind`], called where [`super::Host::behind_copies`] puts the queue
//!   behind the copy queue): no shader of the title reads the bytes before
//!   they land, and submission `number` finishes only after its scatter.
//! - like the copy queue, nothing orders the scatter behind the title's
//!   earlier GPU work: the title's own rule for its CPU writes (what lists
//!   still to run depend on, it does not rewrite) holds as it did.
//!
//! The upload memory read (the heap's staging arenas, buffers of their own)
//! is the caller's to keep until `number` has finished, as for the copy
//! queue; the job lists are this module's ([`JOB_STAGING`], [`LISTS`]).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{Interface, s};

use super::{CopyClass, CopyRef, Host};

/// Whether the fed heap's copies go as a scatter (default on).
pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    crate::perf_flags::env_bool(&ON, "LARP_HEAP_SCATTER", "fed heap copies as one compute scatter")
}

/// A piece's bytes that no later piece of its send writes: `len` bytes at
/// `dst` of the heap's card buffer from `src` of source `source`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Part {
    pub(super) source: usize,
    pub(super) dst: u64,
    pub(super) src: u64,
    pub(super) len: u64,
}

/// `pieces` (source, dst, src, len), in the order they were taken, as
/// disjoint parts: of each piece, the bytes no later piece writes. Returns
/// them (in heap order) and the bytes left out.
///
/// L19 (run of December 9): the first version kept the covered bytes in a
/// `Spans` B-tree, one insert and merge per piece from the last back; at
/// 15,000-26,000 pieces a send that was ~25% of the render thread's
/// samples (`Spans::add`, `find_leaf_edges_spanning_range`,
/// `BTreeMap::insert`), as much as the `CopyBufferRegion`s it replaced.
/// Now one sort and one sweep: at each boundary in heap order the piece
/// taken last among those holding the byte wins, up to the next start or
/// its end; a heap of the open pieces by order taken.
pub(super) fn trim(pieces: &[(usize, u64, u64, u64)]) -> (Vec<Part>, u64) {
    let total: u64 = pieces.iter().map(|p| p.3).sum();
    // (dst, order taken) in one word: one radix sort of plain integers.
    // Offsets past 40 bits or more than 2^24 pieces take the general sort.
    let packable = pieces.len() < (1 << 24) && pieces.iter().all(|p| p.1 < (1 << 40));
    let mut keys: Vec<u64> = Vec::with_capacity(pieces.len());
    let mut order: Vec<u32> = Vec::with_capacity(pieces.len());
    if packable {
        keys.extend(pieces.iter().enumerate().filter(|(_, p)| p.3 != 0).map(|(i, p)| (p.1 << 24) | i as u64));
        radix_sort(&mut keys);
        order.extend(keys.iter().map(|&k| (k & 0xff_ffff) as u32));
    } else {
        order.extend((0..pieces.len() as u32).filter(|&i| pieces[i as usize].3 != 0));
        order.sort_by_key(|&i| (pieces[i as usize].1, i));
    }
    let mut parts: Vec<Part> = Vec::with_capacity(order.len());
    let mut kept = 0u64;
    let mut emit = |parts: &mut Vec<Part>, i: u32, x: u64, to: u64| {
        let (source, dst, src, _) = pieces[i as usize];
        let from = src + (x - dst);
        match parts.last_mut() {
            Some(last) if last.source == source && last.dst + last.len == x && last.src + last.len == from => {
                last.len += to - x;
            }
            _ => parts.push(Part { source, dst: x, src: from, len: to - x }),
        }
        kept += to - x;
    };
    // Clusters in heap order: pieces each starting before the furthest end
    // of those before it. A cluster of one overlaps nothing (most of them).
    let mut c = 0usize;
    let mut open: std::collections::BinaryHeap<(u32, u64)> = std::collections::BinaryHeap::new();
    while c < order.len() {
        let first = pieces[order[c] as usize];
        let mut reach = first.1 + first.3;
        let mut e = c + 1;
        while e < order.len() && pieces[order[e] as usize].1 < reach {
            let p = pieces[order[e] as usize];
            reach = reach.max(p.1 + p.3);
            e += 1;
        }
        if e == c + 1 {
            emit(&mut parts, order[c], first.1, first.1 + first.3);
            c = e;
            continue;
        }
        // Overlapping: at each boundary the piece taken last among those
        // holding the byte wins, up to the next start or its end.
        open.clear();
        let mut k = c;
        let mut x = first.1;
        while x < reach {
            while k < e && pieces[order[k] as usize].1 <= x {
                let p = pieces[order[k] as usize];
                open.push((order[k], p.1 + p.3));
                k += 1;
            }
            while open.peek().is_some_and(|&(_, end)| end <= x) {
                open.pop();
            }
            // Inside a cluster some open piece holds every byte up to `reach`.
            let Some(&(i, end)) = open.peek() else { break };
            let to = if k < e { end.min(pieces[order[k] as usize].1) } else { end };
            emit(&mut parts, i, x, to);
            x = to;
        }
        c = e;
    }
    (parts, total - kept)
}

/// `keys` sorted, least significant 11 bits first, skipping digits all keys
/// share.
fn radix_sort(keys: &mut Vec<u64>) {
    if keys.len() < 2 {
        return;
    }
    let all_or = keys.iter().fold(0u64, |a, &k| a | k);
    let all_and = keys.iter().fold(!0u64, |a, &k| a & k);
    let differ = all_or ^ all_and;
    let mut other = vec![0u64; keys.len()];
    let mut shift = 0u32;
    while shift < 64 {
        if (differ >> shift) & 0x7ff != 0 {
            let mut count = [0usize; 2048];
            for &k in keys.iter() {
                count[((k >> shift) & 0x7ff) as usize] += 1;
            }
            let mut at = 0usize;
            for n in count.iter_mut() {
                let here = *n;
                *n = at;
                at += here;
            }
            for &k in keys.iter() {
                let d = ((k >> shift) & 0x7ff) as usize;
                other[count[d]] = k;
                count[d] += 1;
            }
            std::mem::swap(keys, &mut other);
        }
        shift += 11;
    }
}

/// A job's bytes at most: a group of 64 threads copies one job.
const JOB: u64 = 4096;
/// Groups in x of one dispatch at most (the rest go in y).
const GROUPS_X: u32 = 65_535;

/// One dispatch's jobs: those of source `source`, `count` of them from job
/// `first`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Batch {
    pub(super) source: usize,
    pub(super) first: u32,
    pub(super) count: u32,
}

/// `parts` as jobs of three words (dst, src, len), each at most [`JOB`]
/// bytes and none crossing a multiple of [`JOB`] in the heap, grouped by
/// source. `None` where an offset does not fit 32 bits.
pub(super) fn jobs(parts: &mut [Part]) -> Option<(Vec<u32>, Vec<Batch>)> {
    // [`trim`] gives parts in heap order: then one counting pass by source
    // (a send reads a few arenas) keeps that order inside each source.
    let sources = parts.iter().map(|p| p.source).max().map_or(0, |m| m + 1);
    if sources <= 256 && parts.is_sorted_by_key(|p| p.dst) {
        let mut at = vec![0usize; sources + 1];
        for p in parts.iter() {
            at[p.source + 1] += 1;
        }
        for k in 1..=sources {
            at[k] += at[k - 1];
        }
        let copy = parts.to_vec();
        for p in copy {
            parts[at[p.source]] = p;
            at[p.source] += 1;
        }
    } else {
        parts.sort_unstable_by_key(|p| (p.source, p.dst));
    }
    let mut words = Vec::with_capacity(parts.len() * 3 + parts.len() / 2);
    let mut batches: Vec<Batch> = Vec::new();
    for p in parts.iter() {
        if p.dst + p.len >= u64::from(u32::MAX) || p.src + p.len >= u64::from(u32::MAX) {
            return None;
        }
        let mut at = p.dst;
        let end = p.dst + p.len;
        while at < end {
            let next = ((at / JOB) + 1) * JOB;
            let to = next.min(end);
            words.extend([at as u32, (p.src + (at - p.dst)) as u32, (to - at) as u32]);
            let index = (words.len() / 3 - 1) as u32;
            match batches.last_mut() {
                Some(b) if b.source == p.source => b.count += 1,
                _ => batches.push(Batch { source: p.source, first: index, count: 1 }),
            }
            at = to;
        }
    }
    Some((words, batches))
}

// Structured word buffers through root descriptors, as `crate::indirect`'s
// clamp: no `ByteAddressBuffer` methods or embedded root signature.
const SOURCE: &str = r#"
cbuffer Batch : register(b0) {
    uint first;
    uint count;
};
StructuredBuffer<uint> jobs : register(t0);
StructuredBuffer<uint> src : register(t1);
RWStructuredBuffer<uint> dst : register(u0);

[numthreads(64, 1, 1)]
void main(uint3 g : SV_GroupID, uint t : SV_GroupIndex) {
    uint j = g.y * 65535u + g.x;
    if (j >= count) {
        return;
    }
    uint at = (first + j) * 3u;
    uint d = jobs[at];
    uint s = jobs[at + 1u];
    uint n = jobs[at + 2u];
    uint end = d + n;
    uint w1 = (end + 3u) >> 2;
    for (uint w = (d >> 2) + t; w < w1; w += 64u) {
        uint b0 = max(w * 4u, d);
        uint b1 = min(w * 4u + 4u, end);
        if (b0 == w * 4u && b1 == w * 4u + 4u) {
            // A whole word: no other job writes it.
            uint sa = b0 - d + s;
            uint sh = (sa & 3u) * 8u;
            uint v = src[sa >> 2];
            if (sh != 0u) {
                // The four bytes cross into the next word, inside the piece.
                v = (v >> sh) | (src[(sa >> 2) + 1u] << (32u - sh));
            }
            dst[w] = v;
        } else {
            // Part of a word: its other bytes may be another job's.
            uint mask = 0u;
            uint v = 0u;
            for (uint b = b0; b < b1; b++) {
                uint k = (b & 3u) * 8u;
                uint a = b - d + s;
                mask |= 0xffu << k;
                v |= ((src[a >> 2] >> ((a & 3u) * 8u)) & 0xffu) << k;
            }
            uint was;
            InterlockedAnd(dst[w], ~mask, was);
            InterlockedOr(dst[w], v, was);
        }
    }
}
"#;

struct Scatter {
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Scatter {}
// SAFETY: as above.
unsafe impl Sync for Scatter {}

static SCATTER: OnceLock<Option<Scatter>> = OnceLock::new();

fn scatter(host: &Host) -> Option<&'static Scatter> {
    SCATTER
        .get_or_init(|| match make(&host.device) {
            Ok(s) => {
                tracing::info!("fed heap scatter: made");
                Some(s)
            }
            Err(e) => {
                tracing::warn!(error = %e, "fed heap scatter: not made, its copies stay on the copy queue");
                None
            }
        })
        .as_ref()
}

fn compile() -> windows::core::Result<ID3DBlob> {
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: the source and names live through the call; out pointers ours.
    let compiled = unsafe {
        D3DCompile(
            SOURCE.as_ptr().cast(),
            SOURCE.len(),
            s!("heap_scatter"),
            None,
            None,
            s!("main"),
            s!("cs_5_1"),
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(e) = compiled {
        if let Some(errors) = errors {
            // SAFETY: the blob's own bytes.
            let text = unsafe {
                std::slice::from_raw_parts(errors.GetBufferPointer().cast::<u8>(), errors.GetBufferSize())
            };
            tracing::warn!("fed heap scatter: its shader did not compile: {}", String::from_utf8_lossy(text));
        }
        return Err(e);
    }
    code.ok_or_else(windows::core::Error::empty)
}

/// Constants b0 (two words: first job, jobs), SRVs t0 (jobs) and t1
/// (source), UAV u0 (the heap's card buffer).
const ROOT_CONSTANTS: u32 = 0;
const ROOT_JOBS: u32 = 1;
const ROOT_SOURCE: u32 = 2;
const ROOT_DST: u32 = 3;

fn pipeline(device: &ID3D12Device) -> windows::core::Result<(ID3D12RootSignature, ID3D12PipelineState)> {
    let code = compile()?;
    let root = super::root_signature_from_params(
        device,
        &[
            super::root_param_constants(0, 2),
            super::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_SRV, 0),
            super::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_SRV, 1),
            super::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 0),
        ],
    )?;
    // SAFETY: the blob's own bytes; the root signature lives through the call.
    let pso = unsafe {
        let bytes = std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize());
        device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root),
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() },
            ..Default::default()
        })?
    };
    Ok((root, pso))
}

fn make(device: &ID3D12Device) -> windows::core::Result<Scatter> {
    let (root, pso) = pipeline(device)?;
    // SAFETY: plain object creation.
    let (queue, fence) = unsafe {
        // `LARP_SIDE_QUEUES_HIGH`: high priority (scheduling only).
        let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_COMPUTE,
            Priority: crate::perf_flags::side_queue_priority(),
            ..Default::default()
        })?;
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        (queue, fence)
    };
    super::name(&queue, || "larp fed heap scatter queue".into());
    super::name(&fence, || "larp fed heap scatter fence".into());
    Ok(Scatter { queue, fence, root, pso })
}

/// The scatter fence's value signalled behind the last scatter list.
static SENT: AtomicU64 = AtomicU64::new(0);
/// The copy queue's fence value the scatter queue was last told to wait for.
static WAITED_COPY: AtomicU64 = AtomicU64::new(0);
/// The scatter fence's value the copy queue was last told to wait for.
static COPY_WAITED: AtomicU64 = AtomicU64::new(0);
/// The scatter fence's value each host queue was last told to wait for.
static WAITED: Mutex<[u64; 2]> = Mutex::new([0; 2]);

/// `LARP_SCATTER_UNCHAINED=1` (L37, default off): the copy queue and the
/// scatter queue are ordered against each other only where their work
/// shares a buffer, instead of always (one timeline, as when the heap's
/// copies were the copy queue's).
///
/// What each queue touches: a scatter reads upload memory of its own (the
/// heap's staging arenas, its job lists) and writes one card buffer, the
/// fed heap's ([`takes`]: all of a send's heap copies go to one buffer;
/// `crate::heapfeed`'s is made once, placed over a heap of its own, so no
/// other buffer aliases it). The copy queue reads upload memory and
/// writes the card buffers its copies name. So a copy-queue list that
/// names none of the buffers a scatter wrote ([`DSTS`]), and has no heap
/// copy (a send the scatter left on the copy queue), cannot race a
/// scatter: neither writes what the other reads or writes. Such lists go
/// to the copy queue without the wait for earlier scatters
/// ([`before_copy_queue`]), and a scatter waits for the copy queue only
/// when a list sent there since its last such wait named one of those
/// buffers or a heap copy ([`COPY_TOUCHED`]), or before any was known.
///
/// Kept as they are: every host queue still waits for both the copy queue
/// and every scatter sent so far before its next submission
/// (`Host::behind_copies`, [`behind`]), so no shader of the title reads
/// either queue's bytes before they land, and submission `number` finishes
/// only after both (lifetimes of the upload memory and lists unchanged).
/// The copy queue still waits for the tiles' mappings. Each queue keeps
/// its own order. Only the needless wait between the two side queues goes,
/// so a scatter no longer queues behind unrelated buffer-object copies and
/// the next copies no longer queue behind it.
///
/// Clean to flip (`LARP_AB`): while off, the buffers scatters write are
/// noted all the same and every copy-queue list counts as one that touched
/// them, so the first scatter after it is turned on waits for what was sent
/// before.
pub(super) fn unchained() -> bool {
    static ON: larp_core::live::Live = larp_core::live::Live::new("LARP_SCATTER_UNCHAINED");
    ON.on()
}

/// The card buffers a scatter was given to write (raw interface pointers),
/// noted before the send's other copies go to the copy queue ([`takes`]).
static DSTS: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// Whether a list sent to the copy queue since the scatter queue last waited
/// for it named a buffer of [`DSTS`] or held a heap copy. True at the start:
/// nothing is known yet.
static COPY_TOUCHED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Since the last frame line, with [`unchained`]: copy-queue sends that
/// went without the wait for earlier scatters, and scatters that went
/// without the wait for the copy queue.
static UNCHAINED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Whether copies `(to, from, heap class)` touch a scatter's buffer of
/// `dsts`: a heap copy, or a buffer of `dsts` read or written. With no
/// scatter buffer known yet, yes.
pub(super) fn copies_touch(dsts: &[usize], copies: impl IntoIterator<Item = (usize, usize, bool)>) -> bool {
    if dsts.is_empty() {
        return true;
    }
    copies.into_iter().any(|(to, from, heap)| heap || dsts.contains(&to) || dsts.contains(&from))
}

/// Ahead of a list of `copies` going to the copy queue (under the
/// submission lock): the copy queue goes behind every scatter sent so far
/// ([`copy_queue_behind`]), unless [`unchained`] and the copies touch no
/// scatter's buffer ([`copies_touch`]); where they do, the next scatter
/// waits for the copy queue.
pub(super) fn before_copy_queue(host: &Host, copies: &[CopyRef<'_>]) {
    if !unchained() {
        COPY_TOUCHED.store(true, Ordering::Relaxed);
        copy_queue_behind(host);
        return;
    }
    let touch = {
        let dsts = DSTS.lock().unwrap_or_else(|e| e.into_inner());
        copies_touch(
            &dsts,
            copies.iter().map(|c| (c.to.as_raw() as usize, c.from.as_raw() as usize, matches!(c.class, CopyClass::Heap))),
        )
    };
    if touch {
        COPY_TOUCHED.store(true, Ordering::Relaxed);
        copy_queue_behind(host);
    } else {
        UNCHAINED[0].fetch_add(1, Ordering::Relaxed);
    }
}

/// Whether the scatter about to be sent (under the submission lock) waits
/// for the copy queue: always, unless [`unchained`]; then only where a list
/// sent there since the last such wait touched a scatter's buffer
/// ([`COPY_TOUCHED`], cleared here: the wait covers every list sent so far).
fn copy_wait_wanted() -> bool {
    if !unchained() {
        return true;
    }
    let wanted = COPY_TOUCHED.swap(false, Ordering::Relaxed);
    if !wanted {
        UNCHAINED[1].fetch_add(1, Ordering::Relaxed);
    }
    wanted
}

/// Notes `dst` as a buffer a scatter writes ([`DSTS`]).
fn note_dst(dst: &ID3D12Resource) {
    let raw = dst.as_raw() as usize;
    let mut dsts = DSTS.lock().unwrap_or_else(|e| e.into_inner());
    if !dsts.contains(&raw) {
        dsts.push(raw);
    }
}

/// Since the last frame line: sends, pieces in, parts out, bytes written,
/// bytes left out (a later piece wrote them), jobs, dispatches, sends left
/// on the copy queue (no scatter made, or an offset past 32 bits).
pub(super) static COUNTS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
const SENDS: usize = 0;
const PIECES: usize = 1;
const PARTS: usize = 2;
const BYTES: usize = 3;
const TRIMMED: usize = 4;
const JOBS: usize = 5;
const DISPATCHES: usize = 6;
pub(super) const FALLBACKS: usize = 7;

/// The job lists' upload memory: cut and written under its lock by the
/// submitting thread; an arena is used again once the submissions that
/// took it have finished.
static JOB_STAGING: Mutex<crate::staging::Staging> =
    Mutex::new(crate::staging::Staging::new("upload memory of the fed heap scatter's jobs", |_, _| {}));

/// The scatter queue's lists, each with the submission it went ahead of,
/// its allocator's lease and a job list that was a buffer of its own: used
/// again, the rest dropped, once that submission has finished.
type ScatterList = (u64, Option<crate::allocators::Lease>, ID3D12GraphicsCommandList, Option<ID3D12Resource>);
static LISTS: Mutex<Vec<ScatterList>> = Mutex::new(Vec::new());

fn list(host: &Host) -> Option<(crate::allocators::Lease, ID3D12GraphicsCommandList)> {
    let finished = super::finished();
    let mut dropped = Vec::new();
    let kept = {
        let mut pool = LISTS.lock().unwrap_or_else(|e| e.into_inner());
        for (_, lease, _, own) in pool.iter_mut().filter(|(n, ..)| *n <= finished) {
            dropped.push((lease.take(), own.take()));
        }
        pool.iter().position(|(n, ..)| *n <= finished).map(|i| pool.swap_remove(i).2)
    };
    drop(dropped);
    let list = match kept {
        Some(list) => list,
        None => host.closed_list(crate::allocators::COMPUTE)?,
    };
    match crate::submitzones::host(|| crate::allocators::open(crate::allocators::COMPUTE, &list)) {
        Ok(lease) => Some((lease, list)),
        Err(e) => {
            tracing::warn!(error = %e, "fed heap scatter: no list");
            None
        }
    }
}

/// The heap copies of `copies` (class `Heap`) can go as a scatter: on,
/// made, and all to one buffer. Counted where not.
pub(super) fn takes(host: &Host, copies: &[CopyRef<'_>]) -> bool {
    if !on() {
        return false;
    }
    let mut to = None;
    for c in copies.iter().filter(|c| matches!(c.class, CopyClass::Heap)) {
        match to {
            None => to = Some(c.to.as_raw()),
            Some(t) if t != c.to.as_raw() => {
                COUNTS[FALLBACKS].fetch_add(1, Ordering::Relaxed);
                return false;
            }
            Some(_) => {}
        }
    }
    if to.is_none() {
        return false;
    }
    if scatter(host).is_none() {
        COUNTS[FALLBACKS].fetch_add(1, Ordering::Relaxed);
        return false;
    }
    // Before the send's other copies go to the copy queue (they are checked
    // against it, [`before_copy_queue`]).
    if let Some(c) = copies.iter().find(|c| matches!(c.class, CopyClass::Heap)) {
        note_dst(c.to);
    }
    true
}

/// Ahead of submission `number`'s lists, under the submission lock and
/// after the send's other copies went to the copy queue: the heap's copies
/// `heap` (all of class `Heap`, to one buffer, in the order taken) as one
/// scatter list. `false`, with nothing sent, where an offset does not fit
/// the jobs' words: the caller sends them on the copy queue.
pub(super) fn send(host: &Host, number: u64, heap: &[&CopyRef<'_>]) -> bool {
    let _zone = larp_tracy::zone!("heap_scatter");
    let Some(sc) = scatter(host) else { return false };
    let Some(first) = heap.first() else { return true };
    if async_on() {
        return send_async(host, number, heap);
    }
    let dst = first.to;
    let pieces: Vec<(usize, u64, u64, u64)> = heap.iter().enumerate().map(|(i, c)| (i, c.at, c.offset, c.len)).collect();
    let (mut parts, trimmed) = trim(&pieces);
    // Key parts by their source buffer, not by piece, so one dispatch
    // takes every part of an arena.
    let mut sources: Vec<&ID3D12Resource> = Vec::new();
    for p in &mut parts {
        let from = heap[p.source].from;
        p.source = match sources.iter().position(|s| s.as_raw() == from.as_raw()) {
            Some(k) => k,
            None => {
                sources.push(from);
                sources.len() - 1
            }
        };
    }
    let Some((words, batches)) = jobs(&mut parts) else {
        COUNTS[FALLBACKS].fetch_add(1, Ordering::Relaxed);
        return false;
    };
    let bytes: u64 = parts.iter().map(|p| p.len).sum();
    COUNTS[SENDS].fetch_add(1, Ordering::Relaxed);
    COUNTS[PIECES].fetch_add(heap.len() as u64, Ordering::Relaxed);
    COUNTS[PARTS].fetch_add(parts.len() as u64, Ordering::Relaxed);
    COUNTS[BYTES].fetch_add(bytes, Ordering::Relaxed);
    COUNTS[TRIMMED].fetch_add(trimmed, Ordering::Relaxed);
    if batches.is_empty() {
        return true;
    }
    // The job list in upload memory, taken by `number`.
    let len = (words.len() * 4) as u64;
    let piece = {
        let mut made = None;
        loop {
            let cut = JOB_STAGING.lock().unwrap_or_else(|e| e.into_inner()).cut_from(len, &mut made);
            match cut {
                Ok(piece) => break piece,
                Err(want) => match want.make() {
                    Some(m) => made = Some(m),
                    None => super::fail(format_args!("no upload memory for the fed heap scatter's jobs")),
                },
            }
        }
    };
    // SAFETY: the piece's mapping holds `len` bytes, written only here.
    unsafe { std::ptr::copy_nonoverlapping(words.as_ptr().cast::<u8>(), piece.data, len as usize) };
    JOB_STAGING.lock().unwrap_or_else(|e| e.into_inner()).taken(piece.arena, number);
    let own = piece.arena.is_none().then(|| piece.buffer.clone());

    // Behind everything the copy queue was sent so far (with
    // `LARP_SCATTER_UNCHAINED`, only where it touched a scatter's buffer).
    host.signal_copies();
    let copied = host.copy_sent.load(Ordering::Acquire);
    if copy_wait_wanted() && copied > WAITED_COPY.load(Ordering::Relaxed) {
        WAITED_COPY.store(copied, Ordering::Relaxed);
        // SAFETY: a plain query; our queue and the copy queue's fence, at a
        // value whose signal is on the copy queue.
        if unsafe { host.copy_fence.GetCompletedValue() } < copied
            && let Err(e) = unsafe { sc.queue.Wait(&host.copy_fence, copied) }
        {
            super::fail(format_args!("the scatter queue could not be told to wait for the copy queue ({e})"));
        }
    }

    let Some((lease, list)) = list(host) else {
        super::fail(format_args!("no list for the fed heap scatter"));
    };
    let value = SENT.load(Ordering::Relaxed) + 1;
    // SAFETY: `list` is open on this thread's compute allocator; the job
    // list, the sources and the heap's card buffer stay alive until
    // `number` has finished, which runs behind this list ([`behind`]).
    let sent = unsafe {
        crate::submitzones::host(|| -> windows::core::Result<()> {
            record(
                &list,
                (&sc.root, &sc.pso),
                piece.buffer.GetGPUVirtualAddress() + piece.offset,
                dst.GetGPUVirtualAddress(),
                &batches,
                |k| sources[k].GetGPUVirtualAddress(),
            );
            list.Close()?;
            sc.queue.ExecuteCommandLists(&[Some(list.cast()?)]);
            sc.queue.Signal(&sc.fence, value)?;
            Ok(())
        })
    };
    if let Err(e) = sent {
        super::fail(format_args!("the fed heap scatter could not be sent ({e})"));
    }
    SENT.store(value, Ordering::Release);
    lease.closed();
    LISTS.lock().unwrap_or_else(|e| e.into_inner()).push((number, Some(lease), list, own));
    COUNTS[JOBS].fetch_add((words.len() / 3) as u64, Ordering::Relaxed);
    COUNTS[DISPATCHES].fetch_add(batches.len() as u64, Ordering::Relaxed);
    true
}

/// `LARP_HEAP_SCATTER_ASYNC` (on unless `0`/`off`): a send's trim, jobs,
/// job upload, list and `ExecuteCommandLists` are done by a thread of its
/// own ([`worker`]) instead of the submitting thread.
///
/// L25 (run of December 9, capture B): the graphics queue stood idle 11.6%
/// of the steady seconds, all of it "the CPU had not sent the next
/// submission", all on the title's submitting thread; in those gaps that
/// thread ran two thirds of the time, and [`send`] was its largest part
/// (with its own `ExecuteCommandLists`, 18.6% of the thread, ~1.5 ms a
/// frame over ~7.4 sends). Its work now runs beside the rest of the
/// submission (the copy queue's runs, the sparse and card-before stages,
/// the lists' own `ExecuteCommandLists`).
///
/// The same ordering as [`send`]'s:
/// - the scatter fence's value is taken here, under the submission lock,
///   in send order ([`SENT`]), and the worker takes the sends in that order
///   (one channel, one thread): the scatter queue's lists and signals go
///   in the same order, each value signalled once and rising;
/// - the copy queue's fence value the scatter must wait for is read here,
///   after [`Host::signal_copies`] (as [`send`] does), and the worker puts
///   that wait on the scatter queue before the list;
/// - [`behind`] and [`copy_queue_behind`] put their queues behind the
///   value taken here: a queue `Wait` for a value not yet signalled is
///   allowed, and the queue runs nothing after it until the worker's
///   signal. No CPU waits for the scatter fence (it is only polled), and
///   the worker takes no lock a CPU wait for a submission holds.
///   No cycle: the scatter waits only for copy-queue values signalled
///   before its value was taken; the copy queue waits for it only behind
///   those.
/// - an offset past 32 bits: the check here is on the pieces, whose parts
///   are within them ([`fits`]), so the worker's [`jobs`] cannot refuse a
///   send this one let through; one it would refuse goes on the copy queue
///   from here, as [`send`]'s refusal does.
/// - lifetimes: the job takes its own references to the destination and
///   every source; its upload memory and list are kept until `number` has
///   finished, which runs behind the scatter, as in [`send`].
pub(super) fn async_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    crate::perf_flags::env_bool(&ON, "LARP_HEAP_SCATTER_ASYNC", "fed heap scatter prepared and sent by a thread of its own")
}

/// No byte of a non-empty piece lies past what a job's words hold: then
/// [`jobs`] takes every part [`trim`] makes of them (each lies within its
/// piece, at the same distance from the piece's start in the heap and in
/// its source).
pub(super) fn fits(pieces: &[(usize, u64, u64, u64)]) -> bool {
    pieces
        .iter()
        .filter(|p| p.3 != 0)
        .all(|p| p.1 + p.3 < u64::from(u32::MAX) && p.2 + p.3 < u64::from(u32::MAX))
}

/// One send for the worker: pieces as [`trim`] takes them, but each
/// piece's first field its source's index in `sources`.
struct Job {
    number: u64,
    value: u64,
    copied: u64,
    dst: ID3D12Resource,
    sources: Vec<ID3D12Resource>,
    pieces: Vec<(usize, u64, u64, u64)>,
}
// SAFETY: D3D12 resources are free-threaded; the job is moved, not shared.
unsafe impl Send for Job {}

static WORKER: OnceLock<Mutex<std::sync::mpsc::Sender<Job>>> = OnceLock::new();

fn worker() -> &'static Mutex<std::sync::mpsc::Sender<Job>> {
    WORKER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<Job>();
        let spawned = std::thread::Builder::new().name("larp-heap-scatter".into()).spawn(move || {
            // The submission's lists wait on the card for this thread's
            // signal: as urgent as the title's submitting thread.
            // SAFETY: plain calls on this thread.
            unsafe {
                use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL};
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
            }
            while let Ok(job) = rx.recv() {
                let sent = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(job)));
                if sent.is_err() {
                    super::fail(format_args!("the fed heap scatter's thread panicked"));
                }
            }
        });
        if let Err(e) = spawned {
            super::fail(format_args!("the fed heap scatter's thread could not be started ({e})"));
        }
        Mutex::new(tx)
    })
}

fn send_async(host: &Host, number: u64, heap: &[&CopyRef<'_>]) -> bool {
    let mut sources: Vec<ID3D12Resource> = Vec::new();
    let mut last: Option<(*mut std::ffi::c_void, usize)> = None;
    let mut pieces: Vec<(usize, u64, u64, u64)> = Vec::with_capacity(heap.len());
    for c in heap {
        let raw = c.from.as_raw();
        let k = match last {
            Some((r, k)) if r == raw => k,
            _ => {
                let k = match sources.iter().position(|s| s.as_raw() == raw) {
                    Some(k) => k,
                    None => {
                        sources.push(c.from.clone());
                        sources.len() - 1
                    }
                };
                last = Some((raw, k));
                k
            }
        };
        pieces.push((k, c.at, c.offset, c.len));
    }
    if !fits(&pieces) {
        COUNTS[FALLBACKS].fetch_add(1, Ordering::Relaxed);
        return false;
    }
    // Behind everything the copy queue was sent so far (with
    // `LARP_SCATTER_UNCHAINED`, only where it touched a scatter's buffer:
    // else no value, which the worker waits for as none).
    host.signal_copies();
    let copied = if copy_wait_wanted() { host.copy_sent.load(Ordering::Acquire) } else { 0 };
    let value = SENT.load(Ordering::Relaxed) + 1;
    let job = Job { number, value, copied, dst: heap[0].to.clone(), sources, pieces };
    if worker().lock().unwrap_or_else(|e| e.into_inner()).send(job).is_err() {
        super::fail(format_args!("the fed heap scatter's thread is gone"));
    }
    SENT.store(value, Ordering::Release);
    true
}

/// The worker's part of a send: what [`send`] does from its trim on, the
/// signal made whether or not the send wrote any byte (its value was taken).
fn run(job: Job) {
    let Some(host) = crate::host::host() else {
        super::fail(format_args!("the fed heap scatter: no host"));
    };
    let Some(sc) = SCATTER.get().and_then(Option::as_ref) else {
        super::fail(format_args!("the fed heap scatter: a send with no scatter"));
    };
    let Job { number, value, copied, dst, sources, pieces } = job;
    let (mut parts, trimmed) = trim(&pieces);
    let Some((words, batches)) = jobs(&mut parts) else {
        super::fail(format_args!("the fed heap scatter: an offset past 32 bits after the check"));
    };
    let bytes: u64 = parts.iter().map(|p| p.len).sum();
    COUNTS[SENDS].fetch_add(1, Ordering::Relaxed);
    COUNTS[PIECES].fetch_add(pieces.len() as u64, Ordering::Relaxed);
    COUNTS[PARTS].fetch_add(parts.len() as u64, Ordering::Relaxed);
    COUNTS[BYTES].fetch_add(bytes, Ordering::Relaxed);
    COUNTS[TRIMMED].fetch_add(trimmed, Ordering::Relaxed);
    if copied > WAITED_COPY.load(Ordering::Relaxed) {
        WAITED_COPY.store(copied, Ordering::Relaxed);
        // SAFETY: a plain query; our queue and the copy queue's fence, at a
        // value whose signal is on the copy queue.
        if unsafe { host.copy_fence.GetCompletedValue() } < copied
            && let Err(e) = unsafe { sc.queue.Wait(&host.copy_fence, copied) }
        {
            super::fail(format_args!("the scatter queue could not be told to wait for the copy queue ({e})"));
        }
    }
    if batches.is_empty() {
        // SAFETY: our queue and fence.
        if let Err(e) = unsafe { sc.queue.Signal(&sc.fence, value) } {
            super::fail(format_args!("the fed heap scatter could not be signalled ({e})"));
        }
        return;
    }
    let len = (words.len() * 4) as u64;
    let piece = {
        let mut made = None;
        loop {
            let cut = JOB_STAGING.lock().unwrap_or_else(|e| e.into_inner()).cut_from(len, &mut made);
            match cut {
                Ok(piece) => break piece,
                Err(want) => match want.make() {
                    Some(m) => made = Some(m),
                    None => super::fail(format_args!("no upload memory for the fed heap scatter's jobs")),
                },
            }
        }
    };
    // SAFETY: the piece's mapping holds `len` bytes, written only here.
    unsafe { std::ptr::copy_nonoverlapping(words.as_ptr().cast::<u8>(), piece.data, len as usize) };
    JOB_STAGING.lock().unwrap_or_else(|e| e.into_inner()).taken(piece.arena, number);
    let own = piece.arena.is_none().then(|| piece.buffer.clone());
    let Some((lease, list)) = list(host) else {
        super::fail(format_args!("no list for the fed heap scatter"));
    };
    // SAFETY: as in [`send`]; the job holds the sources and the destination,
    // and the caller keeps them until `number` has finished.
    let sent = unsafe {
        crate::submitzones::host(|| -> windows::core::Result<()> {
            record(
                &list,
                (&sc.root, &sc.pso),
                piece.buffer.GetGPUVirtualAddress() + piece.offset,
                dst.GetGPUVirtualAddress(),
                &batches,
                |k| sources[k].GetGPUVirtualAddress(),
            );
            list.Close()?;
            sc.queue.ExecuteCommandLists(&[Some(list.cast()?)]);
            sc.queue.Signal(&sc.fence, value)?;
            Ok(())
        })
    };
    if let Err(e) = sent {
        super::fail(format_args!("the fed heap scatter could not be sent ({e})"));
    }
    lease.closed();
    LISTS.lock().unwrap_or_else(|e| e.into_inner()).push((number, Some(lease), list, own));
    COUNTS[JOBS].fetch_add((words.len() / 3) as u64, Ordering::Relaxed);
    COUNTS[DISPATCHES].fetch_add(batches.len() as u64, Ordering::Relaxed);
}

/// Records the scatter of `batches` into the open `list`: the jobs at
/// `jobs`, the heap's card buffer at `dst`, batch `b`'s bytes in the buffer
/// at `source(b.source)`. The parts are disjoint: no barrier between the
/// dispatches.
///
/// # Safety
/// `list` is an open compute or direct list; the addresses are of live
/// buffers (the jobs and sources readable, `dst` a UAV buffer) holding
/// every byte the jobs name.
unsafe fn record(
    list: &ID3D12GraphicsCommandList,
    (root, pso): (&ID3D12RootSignature, &ID3D12PipelineState),
    jobs: u64,
    dst: u64,
    batches: &[Batch],
    source: impl Fn(usize) -> u64,
) {
    // SAFETY: the caller's.
    unsafe {
        list.SetComputeRootSignature(root);
        list.SetPipelineState(pso);
        list.SetComputeRootShaderResourceView(ROOT_JOBS, jobs);
        list.SetComputeRootUnorderedAccessView(ROOT_DST, dst);
        for b in batches {
            list.SetComputeRootShaderResourceView(ROOT_SOURCE, source(b.source));
            list.SetComputeRoot32BitConstants(ROOT_CONSTANTS, 2, [b.first, b.count].as_ptr().cast(), 0);
            list.Dispatch(b.count.min(GROUPS_X), b.count.div_ceil(GROUPS_X), 1);
        }
    }
}

/// Host queue `queue` runs nothing sent to it from here on before every
/// scatter sent so far. Called where the queue goes behind the copy queue
/// (`Host::behind_copies`), under the submission lock.
pub(super) fn behind(host: &Host, queue: usize) {
    let value = SENT.load(Ordering::Acquire);
    if value == 0 {
        return;
    }
    let Some(sc) = SCATTER.get().and_then(Option::as_ref) else { return };
    let mut waited = WAITED.lock().unwrap_or_else(|e| e.into_inner());
    if value <= waited[queue] {
        return;
    }
    waited[queue] = value;
    // SAFETY: a plain query.
    if unsafe { sc.fence.GetCompletedValue() } >= value {
        return;
    }
    // SAFETY: our queue and the scatter fence, at a value signalled on the
    // scatter queue.
    if let Err(e) = unsafe { host.queues[queue].Wait(&sc.fence, value) } {
        super::fail(format_args!("a host queue could not be told to wait for the fed heap scatter ({e})"));
    }
}

/// The copy queue runs nothing sent to it from here on before every
/// scatter sent so far. Called before lists go to the copy queue.
pub(super) fn copy_queue_behind(host: &Host) {
    let value = SENT.load(Ordering::Acquire);
    if value <= COPY_WAITED.load(Ordering::Relaxed) {
        return;
    }
    let Some(sc) = SCATTER.get().and_then(Option::as_ref) else { return };
    COPY_WAITED.store(value, Ordering::Relaxed);
    // SAFETY: a plain query.
    if unsafe { sc.fence.GetCompletedValue() } >= value {
        return;
    }
    // SAFETY: the copy queue and the scatter fence, at a value signalled on
    // the scatter queue.
    if let Err(e) = unsafe { host.copy_queue.Wait(&sc.fence, value) } {
        super::fail(format_args!("the copy queue could not be told to wait for the fed heap scatter ({e})"));
    }
}

/// The frame line's part: per frame, what the scatter did.
pub(super) fn line(frames: f64) -> Option<String> {
    let c: [u64; 8] = std::array::from_fn(|i| COUNTS[i].swap(0, Ordering::Relaxed));
    if c.iter().all(|&v| v == 0) {
        return None;
    }
    let n = |v: u64| v as f64 / frames;
    let mut text = format!(
        "the fed heap scatter per frame: {:.1} sends, {:.0} pieces in, {:.0} parts out ({:.2} MB, {:.2} MB left out \
         as later pieces wrote it), {:.0} jobs, {:.1} dispatches; {:.1} sends left on the copy queue",
        n(c[SENDS]),
        n(c[PIECES]),
        n(c[PARTS]),
        c[BYTES] as f64 / 1e6 / frames,
        c[TRIMMED] as f64 / 1e6 / frames,
        n(c[JOBS]),
        n(c[DISPATCHES]),
        n(c[FALLBACKS]),
    );
    if UNCHAINED.iter().any(|u| u.load(Ordering::Relaxed) > 0) {
        let u: [u64; 2] = std::array::from_fn(|i| UNCHAINED[i].swap(0, Ordering::Relaxed));
        text.push_str(&format!(
            "; waits between the side queues left out (LARP_SCATTER_UNCHAINED): copy-queue lists not behind the \
             scatters {:.1}, scatters not behind the copy queue {:.1}",
            n(u[0]),
            n(u[1]),
        ));
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A small deterministic generator (no crate for it here).
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    #[test]
    fn copies_touch_a_scatter_buffer_by_either_end_or_a_heap_copy() {
        // Nothing known yet: yes.
        assert!(copies_touch(&[], [(1, 2, false)]));
        assert!(copies_touch(&[], []));
        let dsts = [7usize];
        assert!(!copies_touch(&dsts, []));
        assert!(!copies_touch(&dsts, [(1, 2, false), (3, 4, false)]));
        assert!(copies_touch(&dsts, [(1, 2, false), (7, 4, false)]), "writes the heap's buffer");
        assert!(copies_touch(&dsts, [(1, 7, false)]), "reads the heap's buffer");
        assert!(copies_touch(&dsts, [(1, 2, true)]), "a heap copy left on the copy queue");
    }

    /// `LARP_SCATTER_UNCHAINED`'s ordering against the chained one: sends of
    /// buffer copies (some into the heap's buffer, some heap copies left on
    /// the copy queue) and scatters, the waits between the two queues made by
    /// the same rules as [`before_copy_queue`] and [`copy_wait_wanted`], run
    /// in random orders the waits and each queue's own order allow. Every
    /// order leaves every buffer as the submission order does.
    #[test]
    fn unchained_side_queues_leave_every_buffer_as_the_chained_order() {
        const BUFFERS: usize = 4; // buffer 0 is the heap's
        const BYTES: usize = 16;
        #[derive(Clone)]
        struct Op {
            scatter: bool,
            writes: Vec<(usize, usize, u8)>,
            after: Vec<usize>,
        }
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        for _ in 0..400 {
            // The program, in submission order, with its waits.
            let mut ops: Vec<Op> = Vec::new();
            let mut dsts: Vec<usize> = Vec::new();
            let mut touched = true;
            let mut value = 1u8;
            for _ in 0..(2 + rng.below(10)) {
                let heap_send = rng.below(3) != 0;
                let scatter_taken = heap_send && rng.below(5) != 0;
                if scatter_taken && !dsts.contains(&0) {
                    dsts.push(0); // [`takes`] notes it before the send's copies
                }
                // The send's copies on the copy queue: (to, from, heap class).
                let mut copies: Vec<(usize, usize, bool)> = Vec::new();
                let mut writes = Vec::new();
                for _ in 0..rng.below(4) {
                    let to = rng.below(BUFFERS as u64) as usize;
                    copies.push((to, 100, false));
                    writes.push((to, rng.below(BYTES as u64) as usize, value));
                    value = value.wrapping_add(1);
                }
                if heap_send && !scatter_taken {
                    copies.push((0, 101, true));
                    writes.push((0, rng.below(BYTES as u64) as usize, value));
                    value = value.wrapping_add(1);
                }
                if !copies.is_empty() {
                    let mut after = Vec::new();
                    if copies_touch(&dsts, copies.iter().copied()) {
                        touched = true;
                        after.extend((0..ops.len()).filter(|&i| ops[i].scatter));
                    }
                    ops.push(Op { scatter: false, writes, after });
                }
                if scatter_taken {
                    let mut after = Vec::new();
                    if std::mem::replace(&mut touched, false) {
                        after.extend((0..ops.len()).filter(|&i| !ops[i].scatter));
                    }
                    let writes = (0..1 + rng.below(3))
                        .map(|_| {
                            let w = (0, rng.below(BYTES as u64) as usize, value);
                            value = value.wrapping_add(1);
                            w
                        })
                        .collect();
                    ops.push(Op { scatter: true, writes, after });
                }
            }
            let run = |order: &[usize]| {
                let mut mem = [[0u8; BYTES]; BUFFERS];
                for &i in order {
                    for &(b, k, v) in &ops[i].writes {
                        mem[b][k] = v;
                    }
                }
                mem
            };
            let chained = run(&(0..ops.len()).collect::<Vec<_>>());
            for _ in 0..20 {
                // Each queue in its own order; the other queue's lists only
                // behind the waits.
                let mut done = vec![false; ops.len()];
                let mut order = Vec::new();
                while order.len() < ops.len() {
                    let ready: Vec<usize> = [false, true]
                        .into_iter()
                        .filter_map(|q| (0..ops.len()).find(|&i| !done[i] && ops[i].scatter == q))
                        .filter(|&i| ops[i].after.iter().all(|&a| done[a]))
                        .collect();
                    let i = ready[rng.below(ready.len() as u64) as usize];
                    done[i] = true;
                    order.push(i);
                }
                assert_eq!(run(&order), chained, "order {order:?}");
            }
        }
    }

    /// The heap as the copies leave it, one after the other.
    fn sequential(heap: usize, sources: &[Vec<u8>], pieces: &[(usize, u64, u64, u64)]) -> Vec<u8> {
        let mut out = vec![0xEEu8; heap];
        for &(s, d, o, l) in pieces {
            for k in 0..l {
                out[(d + k) as usize] = sources[s][(o + k) as usize];
            }
        }
        out
    }

    /// The heap as the parts leave it, in any order, each byte once.
    fn by_parts(heap: usize, sources: &[Vec<u8>], parts: &[Part]) -> Vec<u8> {
        let mut out = vec![0xEEu8; heap];
        let mut written = vec![false; heap];
        for p in parts {
            for k in 0..p.len {
                let at = (p.dst + k) as usize;
                assert!(!written[at], "byte {at} written twice");
                written[at] = true;
                out[at] = sources[p.source][(p.src + k) as usize];
            }
        }
        out
    }

    /// What the shader does with the jobs, word by word (whole words
    /// stored, part words masked), each job's words in any order.
    fn by_jobs(heap: usize, sources: &[Vec<u8>], words: &[u32], batches: &[Batch]) -> Vec<u8> {
        let mut dst: Vec<u32> = vec![0xEEEE_EEEE; heap.div_ceil(4)];
        let mut stored = vec![false; dst.len()];
        let word = |s: &Vec<u8>, i: usize| -> u32 {
            let b = |k: usize| u32::from(*s.get(4 * i + k).unwrap_or(&0));
            b(0) | b(1) << 8 | b(2) << 16 | b(3) << 24
        };
        for b in batches {
            let src = &sources[b.source];
            for j in b.first..b.first + b.count {
                let (d, s, n) = (words[3 * j as usize], words[3 * j as usize + 1], words[3 * j as usize + 2]);
                assert!(n > 0 && u64::from(n) <= JOB);
                assert_eq!(u64::from(d) / JOB, (u64::from(d) + u64::from(n) - 1) / JOB, "a job crosses a multiple of JOB");
                let end = d + n;
                for w in (d >> 2)..end.div_ceil(4) {
                    let b0 = (w * 4).max(d);
                    let b1 = (w * 4 + 4).min(end);
                    if b0 == w * 4 && b1 == w * 4 + 4 {
                        assert!(!stored[w as usize], "whole word {w} stored twice");
                        stored[w as usize] = true;
                        let sa = b0 - d + s;
                        let sh = (sa & 3) * 8;
                        let mut v = word(src, (sa >> 2) as usize);
                        if sh != 0 {
                            // Reads only inside the source (the next word
                            // holds a byte of the piece).
                            assert!(((sa >> 2) + 1) as usize * 4 < src.len());
                            v = (v >> sh) | (word(src, ((sa >> 2) + 1) as usize) << (32 - sh));
                        }
                        dst[w as usize] = v;
                    } else {
                        let (mut mask, mut v) = (0u32, 0u32);
                        for b in b0..b1 {
                            let k = (b & 3) * 8;
                            let a = b - d + s;
                            mask |= 0xff << k;
                            v |= ((word(src, (a >> 2) as usize) >> ((a & 3) * 8)) & 0xff) << k;
                        }
                        dst[w as usize] = (dst[w as usize] & !mask) | (v & mask);
                    }
                }
            }
        }
        dst.iter().flat_map(|w| w.to_le_bytes()).take(heap).collect()
    }

    fn check(heap: usize, sources: &[Vec<u8>], pieces: &[(usize, u64, u64, u64)]) {
        let want = sequential(heap, sources, pieces);
        let (mut parts, trimmed) = trim(pieces);
        let total: u64 = pieces.iter().map(|p| p.3).sum();
        let kept: u64 = parts.iter().map(|p| p.len).sum();
        assert_eq!(kept + trimmed, total);
        // Bytes no piece writes stay as they were in both.
        assert_eq!(by_parts(heap, sources, &parts), want, "parts differ from the copies in order: {pieces:?}");
        let (words, batches) = jobs(&mut parts).expect("offsets fit");
        assert_eq!(by_jobs(heap, sources, &words, &batches), want, "jobs differ from the copies in order");
    }

    #[test]
    fn fits_lets_through_only_sends_jobs_take_whole() {
        let mut rng = Rng(0xD1B5_4A32_D192_ED03);
        let edge = u64::from(u32::MAX);
        for _ in 0..20_000 {
            let n = 1 + rng.below(6) as usize;
            let pieces: Vec<(usize, u64, u64, u64)> = (0..n)
                .map(|_| {
                    let len = rng.below(9);
                    let near = |r: &mut Rng| if r.below(3) == 0 { edge - r.below(16) } else { r.below(1 << 20) };
                    (rng.below(2) as usize, near(&mut rng).saturating_sub(len), near(&mut rng).saturating_sub(len), len)
                })
                .collect();
            let (mut parts, _) = trim(&pieces);
            let taken = jobs(&mut parts).is_some();
            if fits(&pieces) {
                assert!(taken, "fits let through a send jobs refuses: {pieces:?}");
            }
        }
        assert!(!fits(&[(0, edge - 4, 0, 4)]));
        assert!(!fits(&[(0, 0, edge - 2, 4)]));
        assert!(fits(&[(0, edge - 4, 0, 3)]));
        // Empty pieces leave no part: never a reason to refuse.
        assert!(fits(&[(0, edge + 10, edge + 10, 0)]));
    }

    #[test]
    fn pieces_keyed_by_source_write_what_pieces_keyed_by_piece_write() {
        // `send` trims with each piece's own index and maps parts to sources
        // after; `run` trims with each piece's source index (parts of one
        // source may then join). Both leave the heap as the copies in order.
        let mut rng = Rng(0x94D0_49BB_1331_11EB);
        for _ in 0..2000 {
            let heap = 64 + rng.below(3000) as usize;
            let nsrc = 1 + rng.below(3) as usize;
            let sources: Vec<Vec<u8>> = (0..nsrc).map(|_| (0..heap + 128).map(|_| rng.next() as u8).collect()).collect();
            let n = rng.below(60) as usize;
            let by_source: Vec<(usize, u64, u64, u64)> = (0..n)
                .map(|_| {
                    let s = rng.below(nsrc as u64) as usize;
                    let len = rng.below(200).min(heap as u64);
                    let dst = rng.below(heap as u64 - len + 1);
                    // Often the next bytes of the source too: parts that join.
                    let src = if rng.below(2) == 0 { dst } else { rng.below(heap as u64 + 128 - len + 1) };
                    (s, dst, src, len)
                })
                .collect();
            let want = sequential(heap, &sources, &by_source);
            let (mut a, _) = trim(&by_source);
            let (wa, ba) = jobs(&mut a).expect("offsets fit");
            assert_eq!(by_jobs(heap, &sources, &wa, &ba), want);
            let by_piece: Vec<(usize, u64, u64, u64)> = by_source.iter().enumerate().map(|(i, p)| (i, p.1, p.2, p.3)).collect();
            let (mut b, _) = trim(&by_piece);
            for p in &mut b {
                p.source = by_source[p.source].0;
            }
            let (wb, bb) = jobs(&mut b).expect("offsets fit");
            assert_eq!(by_jobs(heap, &sources, &wb, &bb), want);
        }
    }

    /// The submitting thread's part of a send at L25's scale (~1,270
    /// pieces a send, 7.4 sends a frame), synchronous against with the
    /// worker: the worker's part off that thread. Run with `--ignored
    /// --nocapture`.
    #[test]
    #[ignore = "timing"]
    fn send_cpu_time_on_the_submitting_thread() {
        let mut rng = Rng(11);
        let mut pieces = Vec::new();
        let mut at = 0u64;
        for _ in 0..1270 {
            let len = 64 + rng.below(4000);
            if rng.below(5) == 0 {
                at = rng.below(180 << 20);
            }
            pieces.push((rng.below(8) as usize, at, rng.below(32 << 20), len));
            at += len;
        }
        let rounds = 2000;
        let t = std::time::Instant::now();
        for _ in 0..rounds {
            let by_piece: Vec<(usize, u64, u64, u64)> = pieces.iter().enumerate().map(|(i, p)| (i, p.1, p.2, p.3)).collect();
            let (mut parts, _) = trim(std::hint::black_box(&by_piece));
            for q in &mut parts {
                q.source = pieces[q.source].0;
            }
            std::hint::black_box(jobs(&mut parts));
        }
        let sync_us = t.elapsed().as_secs_f64() * 1e6 / f64::from(rounds);
        let t = std::time::Instant::now();
        for _ in 0..rounds {
            let mut sources: Vec<usize> = Vec::new();
            let mut v: Vec<(usize, u64, u64, u64)> = Vec::with_capacity(pieces.len());
            for p in std::hint::black_box(&pieces) {
                let k = sources.iter().position(|&s| s == p.0).unwrap_or_else(|| {
                    sources.push(p.0);
                    sources.len() - 1
                });
                v.push((k, p.1, p.2, p.3));
            }
            std::hint::black_box(fits(&v));
            std::hint::black_box(v);
        }
        let async_us = t.elapsed().as_secs_f64() * 1e6 / f64::from(rounds);
        println!("a send's trim and jobs: {sync_us:.1} us on the submitting thread; with the worker: {async_us:.1} us there (the list, its upload and ExecuteCommandLists also leave it)");
    }

    #[test]
    fn trim_keeps_the_later_piece_of_each_byte() {
        let sources: Vec<Vec<u8>> = (0..3u8).map(|s| (0..200u32).map(|i| (i as u8).wrapping_mul(7) ^ (s * 85)).collect()).collect();
        // Identical, nested, partial (both sides), touching, zero-length.
        check(64, &sources, &[(0, 4, 0, 16), (1, 4, 50, 16)]);
        check(64, &sources, &[(0, 0, 0, 40), (1, 10, 3, 5)]);
        check(64, &sources, &[(1, 10, 3, 5), (0, 0, 0, 40)]);
        check(64, &sources, &[(0, 0, 1, 20), (1, 13, 9, 20)]);
        check(64, &sources, &[(0, 13, 1, 20), (1, 0, 9, 20)]);
        check(64, &sources, &[(0, 0, 1, 10), (1, 10, 9, 10), (2, 20, 0, 0)]);
        check(64, &sources, &[(2, 7, 0, 0), (0, 0, 0, 64), (2, 3, 0, 0)]);
        check(64, &sources, &[(0, 5, 3, 30), (1, 9, 0, 3), (2, 20, 7, 4), (0, 1, 100, 50)]);
    }

    #[test]
    fn trim_and_jobs_match_the_copies_in_order_at_random() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        for round in 0..3000 {
            let heap = 64 + rng.below(if round % 10 == 0 { 20_000 } else { 600 }) as usize;
            let nsrc = 1 + rng.below(4) as usize;
            let sources: Vec<Vec<u8>> = (0..nsrc)
                .map(|_| {
                    let len = heap + 64 + rng.below(64) as usize;
                    (0..len).map(|_| rng.next() as u8).collect()
                })
                .collect();
            let n = rng.below(40) as usize;
            let mut pieces = Vec::with_capacity(n);
            for _ in 0..n {
                let s = rng.below(nsrc as u64) as usize;
                let len = match rng.below(6) {
                    0 => 0,
                    1 => 1 + rng.below(4),
                    _ => rng.below((heap as u64 / 2).max(1)),
                };
                let dst = rng.below(heap as u64 - len + 1);
                let src = rng.below(sources[s].len() as u64 - len + 1);
                pieces.push((s, dst, src, len));
                // Sometimes the same span again, or one inside it.
                if rng.below(5) == 0 && len > 0 {
                    let inner = rng.below(len + 1);
                    let skip = rng.below(len - inner + 1);
                    let s2 = rng.below(nsrc as u64) as usize;
                    let src2 = rng.below(sources[s2].len() as u64 - inner + 1);
                    pieces.push((s2, dst + skip, src2, inner));
                }
            }
            check(heap, &sources, &pieces);
        }
    }

    #[test]
    fn trim_matches_the_copies_in_order_at_frame_scale() {
        // As a frame's send: thousands of pieces, mostly adjacent runs,
        // some rewriting bytes of earlier ones.
        let mut rng = Rng(0x2545_F491_4F6C_DD1D);
        for _ in 0..20 {
            let heap = 1 << 20;
            let sources: Vec<Vec<u8>> =
                (0..3).map(|_| (0..heap + 4096).map(|_| rng.next() as u8).collect()).collect();
            let mut pieces = Vec::new();
            let mut at = 0u64;
            for _ in 0..4000 {
                let len = 1 + rng.below(512);
                if rng.below(4) == 0 || at + len > heap as u64 {
                    at = rng.below(heap as u64 - len);
                }
                let s = rng.below(3) as usize;
                pieces.push((s, at, rng.below(heap as u64), len));
                at += len;
            }
            check(heap, &sources, &pieces);
        }
    }

    #[test]
    #[ignore = "timing only"]
    fn trim_time_at_frame_scale() {
        let mut rng = Rng(7);
        let mut pieces = Vec::new();
        let mut at = 0u64;
        for _ in 0..22_000 {
            let len = 64 + rng.below(4000);
            if rng.below(5) == 0 {
                at = rng.below(180 << 20);
            }
            pieces.push((rng.below(8) as usize, at, rng.below(32 << 20), len));
            at += len;
        }
        let t = std::time::Instant::now();
        for _ in 0..50 {
            std::hint::black_box(trim(std::hint::black_box(&pieces)));
        }
        let new_ms = t.elapsed().as_secs_f64() * 20.0;
        let mut keys: Vec<u64> = pieces.iter().enumerate().map(|(i, p)| (p.1 << 24) | i as u64).collect();
        let t3 = std::time::Instant::now();
        for _ in 0..50 {
            let mut k = keys.clone();
            radix_sort(&mut k);
            std::hint::black_box(&k);
        }
        println!("radix alone: {:.3} ms", t3.elapsed().as_secs_f64() * 20.0);
        let (parts, trimmed) = trim(&pieces);
        let mut sorted: Vec<(u64, u64)> = pieces.iter().map(|p| (p.1, p.1 + p.3)).collect();
        sorted.sort_unstable();
        let (mut clusters, mut biggest, mut size, mut reach) = (0, 0, 0, 0u64);
        for &(a, b) in &sorted {
            if a >= reach { clusters += 1; size = 0; }
            size += 1; biggest = biggest.max(size); reach = reach.max(b);
        }
        println!("parts {} trimmed {} clusters {} biggest {}", parts.len(), trimmed, clusters, biggest);
        let t4 = std::time::Instant::now();
        for _ in 0..50 {
            let mut p = parts.iter().map(|p| Part { source: p.source, dst: p.dst, src: p.src & 0xffff_fff, len: p.len }).collect::<Vec<_>>();
            std::hint::black_box(jobs(&mut p));
        }
        println!("jobs: {:.3} ms", t4.elapsed().as_secs_f64() * 20.0);
        keys.sort_unstable();
        let mut old = super::super::Spans::default();
        let mut scratch = Vec::new();
        let t2 = std::time::Instant::now();
        for _ in 0..50 {
            old.0.clear();
            for &(_, d, _, l) in pieces.iter().rev() {
                old.add(d, d + l, &mut scratch);
            }
        }
        println!("trim: {new_ms:.3} ms a send of 22,000; the B-tree's adds alone: {:.3} ms", t2.elapsed().as_secs_f64() * 20.0);
    }

    #[test]
    fn jobs_split_at_multiples_of_job_and_group_by_source() {
        let mut parts = vec![
            Part { source: 1, dst: 100, src: 3, len: 2 * JOB },
            Part { source: 0, dst: JOB - 1, src: 0, len: 2 },
            Part { source: 1, dst: 9 * JOB, src: 0, len: JOB },
        ];
        let (words, batches) = jobs(&mut parts).unwrap();
        assert_eq!(batches, vec![Batch { source: 0, first: 0, count: 2 }, Batch { source: 1, first: 2, count: 4 }]);
        assert_eq!(&words[..6], &[(JOB - 1) as u32, 0, 1, JOB as u32, 1, 1]);
        assert!(jobs(&mut [Part { source: 0, dst: u64::from(u32::MAX) - 1, src: 0, len: 4 }]).is_none());
    }

    #[test]
    fn scatter_shader_compiles() {
        compile().expect("the scatter shader compiles");
    }

    #[test]
    #[ignore = "requires a D3D12 device"]
    fn scatter_matches_the_copies_in_order_on_hardware() {
        use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
        use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};

        let mut device: Option<ID3D12Device> = None;
        // SAFETY: plain device creation on the default adapter.
        unsafe { D3D12CreateDevice(None, windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0, &mut device) }
            .expect("D3D12CreateDevice failed");
        let device = device.unwrap();
        let (root, pso) = pipeline(&device).expect("scatter pipeline");
        // A mapped buffer the card reads and writes.
        let shared = |bytes: u64| -> (ID3D12Resource, *mut u8) {
            let heap = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_CUSTOM,
                CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
                MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: bytes,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                ..Default::default()
            };
            let mut buf: Option<ID3D12Resource> = None;
            let mut ptr = std::ptr::null_mut();
            // SAFETY: plain creation and mapping.
            unsafe {
                device
                    .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut buf)
                    .expect("CreateCommittedResource");
                let b = buf.unwrap();
                b.Map(0, None, Some(&mut ptr)).expect("Map");
                (b, ptr.cast())
            }
        };
        // SAFETY: plain queue, list and fence use, waited for before reading.
        let queue: ID3D12CommandQueue = unsafe {
            device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_COMPUTE, ..Default::default() })
        }
        .unwrap();
        let fence: ID3D12Fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.unwrap();
        let alloc: ID3D12CommandAllocator =
            unsafe { device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COMPUTE) }.unwrap();
        let mut rng = Rng(0xD1B5_4A32_D192_ED03);
        for round in 1..=40u64 {
            const HEAP: usize = 1 << 20;
            let nsrc = 1 + rng.below(3) as usize;
            let src_len = HEAP + 4096;
            let sources: Vec<(ID3D12Resource, Vec<u8>)> = (0..nsrc)
                .map(|_| {
                    let (b, p) = shared(src_len as u64);
                    let bytes: Vec<u8> = (0..src_len).map(|_| rng.next() as u8).collect();
                    // SAFETY: inside the mapping.
                    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, src_len) };
                    (b, bytes)
                })
                .collect();
            let model: Vec<Vec<u8>> = sources.iter().map(|(_, v)| v.clone()).collect();
            let mut pieces = Vec::new();
            for _ in 0..(1 + rng.below(3000)) {
                let s = rng.below(nsrc as u64) as usize;
                let len = match rng.below(8) {
                    0 => 0,
                    1..=3 => 1 + rng.below(16),
                    4 | 5 => rng.below(1024),
                    _ => rng.below(20_000),
                };
                let dst = rng.below(HEAP as u64 - len + 1);
                let src = rng.below(src_len as u64 - len + 1);
                pieces.push((s, dst, src, len));
            }
            let (dst_buf, dst_p) = shared(HEAP as u64);
            let before: Vec<u8> = (0..HEAP).map(|_| rng.next() as u8).collect();
            // SAFETY: inside the mapping.
            unsafe { std::ptr::copy_nonoverlapping(before.as_ptr(), dst_p, HEAP) };
            let mut want = before.clone();
            for &(s, d, o, l) in &pieces {
                want[d as usize..(d + l) as usize].copy_from_slice(&model[s][o as usize..(o + l) as usize]);
            }
            let (mut parts, _) = trim(&pieces);
            let (words, batches) = jobs(&mut parts).unwrap();
            let (jobs_buf, jobs_p) = shared((words.len() * 4).max(16) as u64);
            // SAFETY: inside the mapping.
            unsafe { std::ptr::copy_nonoverlapping(words.as_ptr().cast::<u8>(), jobs_p, words.len() * 4) };
            // SAFETY: as above; the buffers live until the fence is reached.
            unsafe {
                alloc.Reset().unwrap();
                let list: ID3D12GraphicsCommandList =
                    device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COMPUTE, &alloc, None).unwrap();
                record(
                    &list,
                    (&root, &pso),
                    jobs_buf.GetGPUVirtualAddress(),
                    dst_buf.GetGPUVirtualAddress(),
                    &batches,
                    |k| sources[k].0.GetGPUVirtualAddress(),
                );
                list.Close().unwrap();
                queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
                queue.Signal(&fence, round).unwrap();
                let event = CreateEventW(None, false, false, None).unwrap();
                fence.SetEventOnCompletion(round, event).unwrap();
                WaitForSingleObject(event, INFINITE);
                let _ = windows::Win32::Foundation::CloseHandle(event);
                assert_eq!(device.GetDeviceRemovedReason(), Ok(()));
                let got = std::slice::from_raw_parts(dst_p, HEAP);
                if let Some(at) = (0..HEAP).find(|&i| got[i] != want[i]) {
                    panic!("round {round}: byte {at} is {:#x}, the copies leave {:#x}", got[at], want[at]);
                }
            }
        }
    }
}

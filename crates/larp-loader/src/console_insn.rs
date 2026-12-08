//! Instructions of the console's processor that the host's may lack, done in
//! software.
//!
//! The title was compiled for the console's processor (Zen 2) and uses some
//! of its instructions that other processors do not have: `clzero`, `rdpru`,
//! `monitorx` and `mwaitx`, SSE4a's `extrq` and `insertq`, and `rdpid` and
//! `clwb`, which older processors lack. On a host without one, the
//! instruction raises an illegal-instruction exception; [`emulate`], called
//! by the crate's vectored handler on the faulting thread, does its work on
//! the thread's context and steps over it. Everything else is left to the
//! caller (`ud2`, the title's own trap, among it).
//!
//! The handler runs very often: the title zeroes memory with a `clzero` loop
//! all through a frame, one exception per 64-byte line. So that loop is
//! recognised and done whole in one exception, and Windows is asked as little
//! as possible. Whether memory may be written is asked once per region and
//! remembered per thread ([`Regions`]): a `VirtualQuery` walks the pages of
//! the region it answers for and takes milliseconds in the title's large
//! heaps. Whether the page after the faulting instruction's may be read, once
//! per instruction address ([`Answers`]). Nothing on the path of every
//! exception allocates or blocks.
//!
//! The decoding, the bit-field arithmetic and the loop's arithmetic touch no
//! Windows interface; the rest is compiled for Windows only.

use iced_x86::{Code, Decoder, DecoderError, DecoderOptions, OpKind, Register};
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
#[cfg(windows)]
use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, FlushInstructionCache, M128A};
#[cfg(windows)]
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
    PAGE_EXECUTE_WRITECOPY, PAGE_GUARD, PAGE_NOCACHE, PAGE_READONLY, PAGE_READWRITE,
    PAGE_WRITECOMBINE, PAGE_WRITECOPY, VirtualProtect, VirtualQuery,
};
#[cfg(windows)]
use windows_sys::Win32::System::Performance::QueryPerformanceCounter;
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessorNumber};

/// The host's page size: the faulting instruction's page is readable, the
/// next one need not be.
const PAGE: u64 = 0x1000;
/// The line `clzero` zeroes.
const LINE: u64 = 64;
/// The bytes decoded at `Rip`: the zeroing loop's four instructions at their
/// longest (15 bytes each).
const WINDOW: usize = 64;
/// The most bytes one exception zeroes in a loop; the loop resumes with the
/// next exception.
const ZERO_BUDGET: u64 = 1 << 30;
/// The answers a remembered region gives before it is forgotten, so that a
/// region freed or protected meanwhile does not stay writable for long.
const REGION_USES: u32 = 4096;
/// The lengths a `clwb` with a memory operand can have.
const CLWB_LEN: std::ops::RangeInclusive<u64> = 4..=15;
/// The bytes left in the faulting instruction's page from which the caller
/// tells a `clwb` (it reads no further than the page).
const CALLER_READS: u64 = 15;
/// The emulated count from which every power of two is reported.
const REPORT_FROM: u64 = 1 << 16;

/// The arithmetic flags in RFLAGS.
const CF: u32 = 1 << 0;
const PF: u32 = 1 << 2;
const AF: u32 = 1 << 4;
const ZF: u32 = 1 << 6;
const SF: u32 = 1 << 7;
const OF: u32 = 1 << 11;
const ARITHMETIC: u32 = CF | PF | AF | ZF | SF | OF;

/// The instructions handled, by what they do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    /// `clzero`; with an address-size prefix the address is EAX.
    Clzero {
        addr32: bool,
    },
    /// The title's zeroing loop at `Rip`: `clzero` (64-bit address), `add rax,
    /// 40h`, `cmp rax, limit`, `jb` back to the `clzero`. `limit` is a general
    /// register's number.
    ZeroLoop {
        limit: usize,
        /// The lengths of its `add` and `cmp` ([`patch_zero_loop`]).
        add_len: u8,
        cmp_len: u8,
    },
    Rdpru,
    /// `rdpid`, into the general register of this number.
    Rdpid {
        reg: usize,
    },
    Monitorx,
    Mwaitx,
    /// `clwb`. `plain`: encoded as the caller's own handling knows it (`66`,
    /// a REX prefix or none, `0F AE`).
    Clwb {
        plain: bool,
    },
    /// SSE4a `extrq` on XMM register `dst`.
    Extrq {
        dst: usize,
        field: Field,
    },
    /// SSE4a `insertq` of XMM register `src`'s low bits into `dst`.
    Insertq {
        dst: usize,
        src: usize,
        field: Field,
    },
    /// A short jump where an instruction faulted: another thread put it over
    /// a `clwb` ([`jump_over`]) after this one faulted on it, so the thread
    /// resumes at the same address. Only the jump that function writes
    /// counts: two bytes, to the end of an instruction a `clwb` can be.
    Replaced,
}

/// Where an `extrq` or `insertq` takes its field's length and index from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    /// The two immediates, length first.
    Immediate { len: u8, index: u8 },
    /// The source register: its low quadword for `extrq`, its high one for
    /// `insertq` (see [`field_of`]).
    Register(usize),
}

impl Op {
    /// The name in the log, and the bit that says it was logged once.
    fn kind(self) -> (&'static str, u32) {
        match self {
            Op::Clzero { .. } => ("clzero", 1 << 0),
            Op::ZeroLoop { .. } => ("clzero loop", 1 << 1),
            Op::Rdpru => ("rdpru", 1 << 2),
            Op::Rdpid { .. } => ("rdpid", 1 << 3),
            Op::Monitorx => ("monitorx", 1 << 4),
            Op::Mwaitx => ("mwaitx", 1 << 5),
            Op::Clwb { .. } => ("clwb", 1 << 6),
            Op::Extrq { .. } => ("extrq", 1 << 7),
            Op::Insertq { .. } => ("insertq", 1 << 8),
            Op::Replaced => ("replaced clwb", 1 << 9),
        }
    }
}

/// What the bytes at an address are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Decoded {
    /// None: nothing of this module's.
    op: Option<Op>,
    /// The address after the instruction, or after the loop's `jb`.
    next: u64,
    /// The bytes ended before the answer was certain: the instruction at
    /// the address, or the loop that may follow a `clzero`, runs past them.
    short: bool,
}

/// What the bytes at `ip` are, decoded in 64-bit mode.
fn classify(bytes: &[u8], ip: u64) -> Decoded {
    let mut decoder = Decoder::with_ip(64, bytes, ip, DecoderOptions::NONE);
    let ins = decoder.decode();
    let short = decoder.last_error() == DecoderError::NoMoreBytes;
    let next = ins.next_ip();
    let xmm = |i: u32| xmm_number(ins.op_register(i));
    let op = match ins.code() {
        Code::Clzeroq => match zero_loop(&mut decoder, ip) {
            Tail::Loop {
                limit,
                end,
                add_len,
                cmp_len,
            } => {
                return Decoded {
                    op: Some(Op::ZeroLoop {
                        limit,
                        add_len,
                        cmp_len,
                    }),
                    next: end,
                    short: false,
                };
            }
            Tail::Not => Some(Op::Clzero { addr32: false }),
            Tail::Short => {
                return Decoded {
                    op: Some(Op::Clzero { addr32: false }),
                    next,
                    short: true,
                };
            }
        },
        Code::Clzerod => Some(Op::Clzero { addr32: true }),
        Code::Rdpru => Some(Op::Rdpru),
        Code::Rdpid_r64 => gpr_number(ins.op0_register()).map(|reg| Op::Rdpid { reg }),
        Code::Monitorxq | Code::Monitorxd => Some(Op::Monitorx),
        Code::Mwaitx => Some(Op::Mwaitx),
        Code::Clwb_m8 if ins.op0_kind() == OpKind::Memory => Some(Op::Clwb {
            plain: matches!(
                bytes,
                [0x66, 0x0f, 0xae, ..] | [0x66, 0x40..=0x4f, 0x0f, 0xae, ..]
            ),
        }),
        Code::Extrq_xmm_imm8_imm8 => xmm(0).map(|dst| Op::Extrq {
            dst,
            field: Field::Immediate {
                len: ins.immediate8(),
                index: ins.immediate8_2nd(),
            },
        }),
        Code::Extrq_xmm_xmm => match (xmm(0), xmm(1)) {
            (Some(dst), Some(src)) => Some(Op::Extrq {
                dst,
                field: Field::Register(src),
            }),
            _ => None,
        },
        Code::Insertq_xmm_xmm_imm8_imm8 => match (xmm(0), xmm(1)) {
            (Some(dst), Some(src)) => Some(Op::Insertq {
                dst,
                src,
                field: Field::Immediate {
                    len: ins.immediate8(),
                    index: ins.immediate8_2nd(),
                },
            }),
            _ => None,
        },
        Code::Insertq_xmm_xmm => match (xmm(0), xmm(1)) {
            (Some(dst), Some(src)) => Some(Op::Insertq {
                dst,
                src,
                field: Field::Register(src),
            }),
            _ => None,
        },
        Code::Jmp_rel8_64
            if ins.len() == 2 && CLWB_LEN.contains(&ins.near_branch_target().wrapping_sub(ip)) =>
        {
            Some(Op::Replaced)
        }
        _ => None,
    };
    Decoded { op, next, short }
}

/// What follows a `clzero`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tail {
    /// The zeroing loop, with its limit register's number and the address
    /// after its `jb`.
    Loop {
        limit: usize,
        end: u64,
        add_len: u8,
        cmp_len: u8,
    },
    Not,
    /// The bytes end before the loop could be told from other code.
    Short,
}

/// Whether the instructions after the `clzero` at `at` (the decoder is past
/// it) are the rest of the zeroing loop.
fn zero_loop(decoder: &mut Decoder<'_>, at: u64) -> Tail {
    // Each step decodes one instruction and checks it; the bytes running out
    // at any step leave the answer open.
    let mut next = || {
        let ins = decoder.decode();
        (decoder.last_error() != DecoderError::NoMoreBytes).then_some(ins)
    };
    let Some(add) = next() else {
        return Tail::Short;
    };
    let adds = matches!(
        add.code(),
        Code::Add_rm64_imm8 | Code::Add_rm64_imm32 | Code::Add_RAX_imm32
    ) && add.op0_kind() == OpKind::Register
        && add.op0_register() == Register::RAX
        && add.try_immediate(1).is_ok_and(|v| v == LINE);
    if !adds {
        return Tail::Not;
    }
    let Some(cmp) = next() else {
        return Tail::Short;
    };
    let limit = match cmp.code() {
        Code::Cmp_rm64_r64 | Code::Cmp_r64_rm64
            if cmp.op0_kind() == OpKind::Register
                && cmp.op1_kind() == OpKind::Register
                && cmp.op0_register() == Register::RAX
                && cmp.op1_register() != Register::RAX =>
        {
            gpr_number(cmp.op1_register())
        }
        _ => None,
    };
    let Some(limit) = limit else { return Tail::Not };
    let Some(jb) = next() else { return Tail::Short };
    if matches!(jb.code(), Code::Jb_rel8_64 | Code::Jb_rel32_64) && jb.near_branch_target() == at {
        Tail::Loop {
            limit,
            end: jb.next_ip(),
            add_len: add.len() as u8,
            cmp_len: cmp.len() as u8,
        }
    } else {
        Tail::Not
    }
}

/// A 64-bit general register's number in the encoding (RAX 0 to R15 15).
fn gpr_number(reg: Register) -> Option<usize> {
    reg.is_gpr64().then(|| reg.number())
}

/// An XMM register's number, for the 16 a context holds.
fn xmm_number(reg: Register) -> Option<usize> {
    (reg.is_xmm() && reg.number() < 16).then(|| reg.number())
}

/// The mask of a field of this length (six bits; 0 means 64).
fn field_mask(len: u8) -> u64 {
    match len & 63 {
        0 => u64::MAX,
        n => (1 << n) - 1,
    }
}

/// `extrq`: the field of `value` at `index`, moved down to bit 0 and
/// zero-extended. A field that runs past bit 63 gives the bits up to 63.
fn extrq(value: u64, len: u8, index: u8) -> u64 {
    (value >> (index & 63)) & field_mask(len)
}

/// `insertq`: `dst` with its field at `index` replaced by the low bits of
/// `src`. The bits of a field that would run past bit 63 are dropped.
fn insertq(dst: u64, src: u64, len: u8, index: u8) -> u64 {
    let mask = field_mask(len);
    let at = index & 63;
    (dst & !(mask << at)) | ((src & mask) << at)
}

/// A field's length and index as a register holds them: bits 5:0 and 13:8
/// of the quadword (`extrq`'s source's low one, `insertq`'s source's high
/// one).
fn field_of(control: u64) -> (u8, u8) {
    ((control & 63) as u8, ((control >> 8) & 63) as u8)
}

/// The arithmetic flags of `cmp a, b` (of `a - b`).
fn cmp_flags(a: u64, b: u64) -> u32 {
    let r = a.wrapping_sub(b);
    let mut flags = 0;
    if a < b {
        flags |= CF;
    }
    if (r as u8).count_ones().is_multiple_of(2) {
        flags |= PF;
    }
    if (a ^ b ^ r) & 0x10 != 0 {
        flags |= AF;
    }
    if r == 0 {
        flags |= ZF;
    }
    if r >> 63 != 0 {
        flags |= SF;
    }
    if ((a ^ b) & (a ^ r)) >> 63 != 0 {
        flags |= OF;
    }
    flags
}

/// A stretch of the zeroing loop's iterations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Run {
    /// Iterations run, 1 or more.
    iterations: u64,
    /// RAX after them.
    rax: u64,
    /// The arithmetic flags of the last one's `cmp`.
    flags: u32,
    /// That `cmp` found RAX below the limit: the loop goes on.
    more: bool,
}

/// The loop's next iterations from `rax`, `max` (1 or more) at most, as the
/// processor runs them: iteration k zeroes the line of `rax + 64k`, then
/// compares `rax + 64(k + 1)` with `limit`, going on while it is below. The
/// lines zeroed are the `iterations` lines from `rax`'s.
fn zero_loop_run(rax: u64, limit: u64, max: u64) -> Run {
    let start = u128::from(rax);
    let line = u128::from(LINE);
    // The iteration whose `cmp` first finds RAX not below, counted without
    // wrapping. RAX cannot wrap before it (a wrap passes every limit), only
    // at it: then the wrapped value is compared, as the processor does, and
    // the loop may go on from there.
    let until_end = (u128::from(limit).saturating_sub(start))
        .div_ceil(line)
        .max(1);
    let iterations = until_end.min(u128::from(max.max(1)));
    let after = (start + line * iterations) as u64;
    Run {
        iterations: iterations as u64,
        rax: after,
        flags: cmp_flags(after, limit),
        more: after < limit,
    }
}

/// Writable regions Windows named, remembered by a thread.
#[derive(Debug, Clone, Copy)]
struct Regions {
    /// Start, end, answers left (0: the slot is empty).
    slots: [(u64, u64, u32); 4],
    /// The slot the next region takes.
    next: usize,
}

impl Regions {
    const EMPTY: Regions = Regions {
        slots: [(0, 0, 0); 4],
        next: 0,
    };

    /// The end of a remembered region that holds `at`; each answer is one of
    /// the region's [`REGION_USES`].
    fn find(&mut self, at: u64) -> Option<u64> {
        let slot = self
            .slots
            .iter_mut()
            .find(|(start, end, uses)| *uses > 0 && *start <= at && at < *end)?;
        slot.2 -= 1;
        Some(slot.1)
    }

    fn remember(&mut self, start: u64, end: u64) {
        let i = self
            .slots
            .iter()
            .position(|s| s.2 == 0)
            .unwrap_or(self.next % self.slots.len());
        if let Some(slot) = self.slots.get_mut(i) {
            *slot = (start, end, REGION_USES);
        }
        self.next = (i + 1) % self.slots.len();
    }
}

/// Answers Windows gave a thread about the page after an instruction's: the
/// instruction's address, and whether that page is readable.
#[derive(Debug, Clone, Copy)]
struct Answers {
    slots: [Option<(u64, bool)>; 4],
    next: usize,
}

impl Answers {
    const EMPTY: Answers = Answers {
        slots: [None; 4],
        next: 0,
    };

    fn get(&self, at: u64) -> Option<bool> {
        self.slots
            .iter()
            .flatten()
            .find(|(a, _)| *a == at)
            .map(|(_, readable)| *readable)
    }

    fn put(&mut self, at: u64, readable: bool) {
        let i = self.next % self.slots.len();
        if let Some(slot) = self.slots.get_mut(i) {
            *slot = Some((at, readable));
        }
        self.next = (i + 1) % self.slots.len();
    }
}

#[cfg(windows)]
thread_local! {
    static REGIONS: std::cell::Cell<Regions> = const { std::cell::Cell::new(Regions::EMPTY) };
    static ANSWERS: std::cell::Cell<Answers> = const { std::cell::Cell::new(Answers::EMPTY) };
}

/// Exceptions handled (diagnostics).
#[cfg(windows)]
static EMULATED: AtomicU64 = AtomicU64::new(0);
/// Questions to Windows about memory (diagnostics).
#[cfg(windows)]
static QUERIES: AtomicU64 = AtomicU64::new(0);
/// Bytes the zeroing loops zeroed (diagnostics).
#[cfg(windows)]
static ZEROED: AtomicU64 = AtomicU64::new(0);
/// The kinds of [`Op`] logged once, by [`Op::kind`]'s bits.
#[cfg(windows)]
static LOGGED: AtomicU32 = AtomicU32::new(0);
/// A thread is replacing a `clwb` (see [`jump_over`]).
#[cfg(windows)]
static REPLACING: AtomicBool = AtomicBool::new(false);

/// Does the work of the instruction at `ctx.Rip` if it is one the console's
/// processor has and this one may lack. Returns -1
/// (`EXCEPTION_CONTINUE_EXECUTION`) when it did, `ctx` then holding the
/// state the instruction would have left; 0 when it did not, `ctx`
/// unchanged.
///
/// # Safety
/// `ctx` is the faulting thread's context, from the exception being dispatched.
#[cfg(windows)]
pub(crate) unsafe fn emulate(ctx: &mut CONTEXT) -> i32 {
    let rip = ctx.Rip;
    let mut bytes = [0u8; WINDOW];
    let room = (PAGE - (rip & (PAGE - 1))).min(WINDOW as u64) as usize;
    // SAFETY: `room` bytes from `Rip` stay inside its page, which the
    // processor fetched the instruction from.
    unsafe { std::ptr::copy_nonoverlapping(rip as *const u8, bytes.as_mut_ptr(), room) };
    let mut decoded = classify(bytes.get(..room).unwrap_or(&[]), rip);
    if decoded.short && room < WINDOW && next_page_readable(rip) {
        // SAFETY: the rest of the window lies in the page after `Rip`'s,
        // which Windows said is readable.
        unsafe { std::ptr::copy_nonoverlapping(rip as *const u8, bytes.as_mut_ptr(), WINDOW) };
        decoded = classify(&bytes, rip);
    }
    let Some(op) = decoded.op else {
        // Another thread replaced a wait instruction here ([`patch_wait`])
        // after this one faulted on it: the thread runs what is there now.
        return if was_patched(rip) { -1 } else { 0 };
    };
    // SAFETY: forwarded from the caller.
    if !unsafe { apply(ctx, op, decoded.next) } {
        return 0;
    }
    let (name, bit) = op.kind();
    if LOGGED.fetch_or(bit, Relaxed) & bit == 0 {
        tracing::debug!(
            at = format_args!("{rip:#x}"),
            "console instruction: emulating {name}"
        );
    }
    let count = EMULATED.fetch_add(1, Relaxed) + 1;
    if count >= REPORT_FROM && count.is_power_of_two() {
        tracing::debug!(
            emulated = count,
            memory_queries = QUERIES.load(Relaxed),
            zeroed_mib = ZEROED.load(Relaxed) >> 20,
            "console instructions"
        );
    }
    -1
}

/// Does `op`'s work on `ctx`, `next` the address after it. False when it
/// cannot be done (memory that may not be written), `ctx` then unchanged.
///
/// # Safety
/// As [`emulate`].
#[cfg(windows)]
unsafe fn apply(ctx: &mut CONTEXT, op: Op, next: u64) -> bool {
    match op {
        Op::Clzero { addr32 } => {
            let address = if addr32 {
                ctx.Rax & 0xffff_ffff
            } else {
                ctx.Rax
            };
            let line = address & !(LINE - 1);
            if writable_end(line).is_none() {
                return false;
            }
            // SAFETY: the line lies in a region Windows said is writable
            // (lines are aligned, regions are whole pages).
            unsafe { std::ptr::write_bytes(line as *mut u8, 0, LINE as usize) };
        }
        Op::ZeroLoop {
            limit,
            add_len,
            cmp_len,
        } => {
            let Some(limit_value) = gpr(ctx, limit).map(|r| *r) else {
                return false;
            };
            let site = ctx.Rip;
            // SAFETY: forwarded from the caller.
            let done = unsafe { zero(ctx, limit_value, next) };
            if done && patches_zero_loops() {
                // SAFETY: `site` is the title's code where this loop's
                // `clzero` just faulted; its bytes up to `next` were read.
                unsafe { patch_zero_loop(site, limit, add_len, cmp_len, next) };
            }
            return done;
        }
        Op::Rdpru => {
            // MPERF and APERF; any other register reads as zero.
            let value = if ctx.Rcx as u32 <= 1 {
                let mut count = 0i64;
                // SAFETY: writes the counter to a local.
                unsafe { QueryPerformanceCounter(&mut count) };
                count as u64
            } else {
                0
            };
            ctx.Rax = value & 0xffff_ffff;
            ctx.Rdx = value >> 32;
        }
        Op::Rdpid { reg } => {
            // SAFETY: no arguments; reads the thread's processor number.
            let processor = unsafe { GetCurrentProcessorNumber() };
            let Some(r) = gpr(ctx, reg) else { return false };
            *r = u64::from(processor);
        }
        Op::Monitorx | Op::Mwaitx => {
            if next.wrapping_sub(ctx.Rip) == 3 && patches_waits() {
                // SAFETY: the instruction's 3 bytes, which the processor
                // fetched; the page stays mapped (the title's code).
                let insn = unsafe { std::ptr::read_unaligned(ctx.Rip as *const [u8; 3]) };
                // SAFETY: `ctx.Rip` is the title's code, where this
                // instruction just faulted.
                unsafe { patch_wait(ctx.Rip, insn) };
            }
            if op == Op::Mwaitx {
                std::hint::spin_loop();
            }
        }
        Op::Clwb { plain } => {
            let len = next.saturating_sub(ctx.Rip) as usize;
            // SAFETY: the instruction's bytes, which the processor fetched.
            let replaced = unsafe { jump_over(ctx.Rip, len) };
            // One that stays faults at every execution, and the title
            // writes whole buffers back with a loop of them: the caller
            // does such a loop in one exception, so it is left to the
            // caller wherever the caller knows it: in its plain encoding,
            // with enough of the page left for the caller to read.
            if !replaced && plain && PAGE - (ctx.Rip & (PAGE - 1)) >= CALLER_READS {
                return false;
            }
        }
        Op::Extrq { dst, field } => {
            // SAFETY: an exception's context carries the XMM registers.
            let xmm = unsafe { &mut ctx.Anonymous.FltSave.XmmRegisters };
            let (len, index) = match field {
                Field::Immediate { len, index } => (len, index),
                Field::Register(src) => match xmm.get(src) {
                    Some(s) => field_of(s.Low),
                    None => return false,
                },
            };
            let Some(d) = xmm.get_mut(dst) else {
                return false;
            };
            *d = M128A {
                Low: extrq(d.Low, len, index),
                High: 0,
            };
        }
        Op::Insertq { dst, src, field } => {
            // SAFETY: as above.
            let xmm = unsafe { &mut ctx.Anonymous.FltSave.XmmRegisters };
            let Some(&s) = xmm.get(src) else { return false };
            let (len, index) = match field {
                Field::Immediate { len, index } => (len, index),
                Field::Register(_) => field_of(s.High as u64),
            };
            let Some(d) = xmm.get_mut(dst) else {
                return false;
            };
            *d = M128A {
                Low: insertq(d.Low, s.Low, len, index),
                High: 0,
            };
        }
        Op::Replaced => return true,
    }
    ctx.Rip = next;
    true
}

/// The zeroing loop at `ctx.Rip`, `end` the address after its `jb`: runs
/// it to its end, region by region, or until a line that may not be written
/// or [`ZERO_BUDGET`]; then `Rip` stays at the `clzero` and the loop goes on
/// from there (with a fault of the processor's own at a line it may not
/// write). False when not even the first line may be written.
///
/// # Safety
/// As [`emulate`].
#[cfg(windows)]
unsafe fn zero(ctx: &mut CONTEXT, limit: u64, end: u64) -> bool {
    let mut rax = ctx.Rax;
    let mut flags = None;
    let mut zeroed = 0u64;
    let mut done = false;
    while zeroed < ZERO_BUDGET {
        let line = rax & !(LINE - 1);
        let Some(region_end) = writable_end(line) else {
            break;
        };
        let fits = region_end.saturating_sub(line) / LINE;
        let run = zero_loop_run(rax, limit, fits.min((ZERO_BUDGET - zeroed) / LINE));
        let bytes = run.iterations * LINE;
        // SAFETY: `run.iterations` lines from `line`'s, which fit in the
        // writable region that holds it.
        unsafe { std::ptr::write_bytes(line as *mut u8, 0, bytes as usize) };
        zeroed += bytes;
        rax = run.rax;
        flags = Some(run.flags);
        if !run.more {
            done = true;
            break;
        }
    }
    let Some(flags) = flags else { return false };
    ZEROED.fetch_add(zeroed, Relaxed);
    ctx.Rax = rax;
    ctx.EFlags = (ctx.EFlags & !ARITHMETIC) | flags;
    if done {
        ctx.Rip = end;
    }
    true
}

/// The general register of this number in `ctx`.
#[cfg(windows)]
fn gpr(ctx: &mut CONTEXT, number: usize) -> Option<&mut u64> {
    Some(match number {
        0 => &mut ctx.Rax,
        1 => &mut ctx.Rcx,
        2 => &mut ctx.Rdx,
        3 => &mut ctx.Rbx,
        4 => &mut ctx.Rsp,
        5 => &mut ctx.Rbp,
        6 => &mut ctx.Rsi,
        7 => &mut ctx.Rdi,
        8 => &mut ctx.R8,
        9 => &mut ctx.R9,
        10 => &mut ctx.R10,
        11 => &mut ctx.R11,
        12 => &mut ctx.R12,
        13 => &mut ctx.R13,
        14 => &mut ctx.R14,
        15 => &mut ctx.R15,
        _ => return None,
    })
}

/// What Windows says of the region that holds `at`.
#[cfg(windows)]
fn query(at: u64) -> Option<MEMORY_BASIC_INFORMATION> {
    QUERIES.fetch_add(1, Relaxed);
    // SAFETY: the structure is plain data, which VirtualQuery fills.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<MEMORY_BASIC_INFORMATION>();
    // SAFETY: asks about an address, any address, into a local.
    (unsafe { VirtualQuery(at as *const _, &mut info, size) } != 0).then_some(info)
}

/// The end of the writable region that holds `at`, or None if `at` may not
/// be written. Writable: committed, read-write or execute-read-write (a
/// caching modifier aside; a guard page is not). Asks Windows only when the
/// thread remembers no such region.
#[cfg(windows)]
fn writable_end(at: u64) -> Option<u64> {
    let remembered = REGIONS.try_with(|r| {
        let mut regions = r.get();
        let end = regions.find(at);
        r.set(regions);
        end
    });
    if let Ok(Some(end)) = remembered {
        return Some(end);
    }
    let info = query(at)?;
    let protect = info.Protect & !(PAGE_NOCACHE | PAGE_WRITECOMBINE);
    if info.State != MEM_COMMIT || (protect != PAGE_READWRITE && protect != PAGE_EXECUTE_READWRITE)
    {
        return None;
    }
    let start = info.BaseAddress as u64;
    let end = start.saturating_add(info.RegionSize as u64);
    let _ = REGIONS.try_with(|r| {
        let mut regions = r.get();
        regions.remember(start, end);
        r.set(regions);
    });
    Some(end)
}

/// Whether the page after the one holding `rip` is readable, asked once per
/// address and thread.
#[cfg(windows)]
fn next_page_readable(rip: u64) -> bool {
    if let Ok(Some(readable)) = ANSWERS.try_with(|a| a.get().get(rip)) {
        return readable;
    }
    let page = (rip & !(PAGE - 1)).wrapping_add(PAGE);
    let readable = query(page).is_some_and(|info| {
        let readable = [
            PAGE_READONLY,
            PAGE_READWRITE,
            PAGE_WRITECOPY,
            PAGE_EXECUTE_READ,
            PAGE_EXECUTE_READWRITE,
            PAGE_EXECUTE_WRITECOPY,
        ];
        info.State == MEM_COMMIT
            && info.Protect & PAGE_GUARD == 0
            && readable.contains(&(info.Protect & 0xff))
    });
    let _ = ANSWERS.try_with(|a| {
        let mut answers = a.get();
        answers.put(rip, readable);
        a.set(answers);
    });
    readable
}

/// Puts a short jump to the next instruction over the first two bytes of
/// the `len`-byte instruction at `at`, so that a `clwb` there does not fault
/// again. Another thread may be running the same code, so the two bytes
/// change in one atomic store, which it sees whole or not at all (one that
/// faulted before it finds the jump and resumes: [`Op::Replaced`]); that
/// needs them inside one aligned 8-byte word, as they are at seven addresses
/// of eight. One thread replaces at a time, so that each gives the page back
/// the protection it found. False where any of this cannot be had: the
/// instruction is as it was.
///
/// # Safety
/// `len` bytes at `at` are code of the process.
#[cfg(windows)]
unsafe fn jump_over(at: u64, len: usize) -> bool {
    let word = at & !7;
    let shift = 8 * (at - word);
    // `EB rel8`: the displacement counts from the jump's end.
    let Some(Ok(displacement)) = len.checked_sub(2).map(i8::try_from) else {
        return false;
    };
    if shift > 48 {
        return false;
    }
    if REPLACING.swap(true, std::sync::atomic::Ordering::Acquire) {
        return false;
    }
    let jump = (0xeb | u64::from(displacement as u8) << 8) << shift;
    let mask = 0xffff << shift;
    let mut old = 0;
    // SAFETY: an aligned word of code, made writable while it changes and
    // given its protection back; the store is atomic, so a thread running
    // the code sees the old instruction or the jump.
    let replaced = unsafe {
        let writable = VirtualProtect(word as *const _, 8, PAGE_EXECUTE_READWRITE, &mut old) != 0;
        if writable {
            let cell = AtomicU64::from_ptr(word as *mut u64);
            let _ = cell.fetch_update(Relaxed, Relaxed, |v| Some((v & !mask) | jump));
            VirtualProtect(word as *const _, 8, old, &mut old);
            FlushInstructionCache(GetCurrentProcess(), at as *const _, 2);
        }
        writable
    };
    REPLACING.store(false, std::sync::atomic::Ordering::Release);
    replaced
}

/// `monitorx` and `mwaitx` without a prefix.
const MONITORX: [u8; 3] = [0x0f, 0x01, 0xfa];
const MWAITX: [u8; 3] = [0x0f, 0x01, 0xfb];
/// What takes their place ([`patch_wait`]): a 3-byte no-op for `monitorx`,
/// `pause` and a no-op for `mwaitx`; where only two bytes can change in one
/// store, a short jump over the instruction (`EB 01`).
const MONITORX_PATCH: [u8; 3] = [0x0f, 0x1f, 0x00];
const MWAITX_PATCH: [u8; 3] = [0xf3, 0x90, 0x90];
const JUMP_OVER_3: [u8; 2] = [0xeb, 0x01];

/// Whether `monitorx` and `mwaitx` are replaced in place the first time they
/// fault (`LARP_PATCH_WAITS`, off unless set). On a processor without them
/// (every Intel one) each pass of a wait loop of the title's that uses them
/// is two exceptions, through every vectored handler of the process, and the
/// emulation waits for nothing either: `monitorx` arms nothing that a
/// program can see, and `mwaitx` may return at any time for any reason, so
/// `pause` (or nothing) is a correct `mwaitx`. Registers and flags are as
/// the instructions leave them (they change none). The idea comes from the
/// avatarmanz fork's `PATCH_WAITS`; this is written anew for this tree.
#[cfg(windows)]
fn patches_waits() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = larp_core::switch::on("LARP_PATCH_WAITS");
        if on {
            tracing::info!(
                "console instructions: monitorx and mwaitx are replaced in place at their first fault (LARP_PATCH_WAITS)"
            );
        }
        on
    })
}

/// The aligned 8-byte `word` of code with the wait instruction `insn` (its
/// three bytes as read) at byte `offset` of it replaced: `None` where `insn`
/// is not `monitorx` or `mwaitx`, the word does not hold its bytes there,
/// or not even two of them lie in the word. The word unchanged where it
/// holds the replacement already (another thread's).
fn wait_patched(word: u64, offset: usize, insn: [u8; 3]) -> Option<u64> {
    let patch = match insn {
        MONITORX => MONITORX_PATCH,
        MWAITX => MWAITX_PATCH,
        _ => return None,
    };
    let mut bytes = word.to_le_bytes();
    let (here, new): (&[u8], &[u8]) = if offset + 3 <= 8 {
        (&insn[..], &patch[..])
    } else if offset + 2 == 8 {
        (&insn[..2], &JUMP_OVER_3[..])
    } else {
        return None;
    };
    let range = offset..offset + here.len();
    if &bytes[range.clone()] == new {
        return Some(word);
    }
    if &bytes[range.clone()] != here {
        return None;
    }
    bytes[range].copy_from_slice(new);
    Some(u64::from_le_bytes(bytes))
}

/// Addresses where a wait instruction was (or is being) replaced, so that a
/// thread that faulted on the old bytes and finds new ones resumes there
/// ([`emulate`]). 0: a free slot. Full, nothing more is replaced.
#[cfg(windows)]
static PATCHED: [AtomicU64; 512] = [const { AtomicU64::new(0) }; 512];
/// Wait instructions replaced so far.
#[cfg(windows)]
static PATCHED_COUNT: AtomicU64 = AtomicU64::new(0);

#[cfg(windows)]
fn was_patched(at: u64) -> bool {
    at != 0 && PATCHED.iter().any(|slot| slot.load(std::sync::atomic::Ordering::Acquire) == at)
}

/// Takes a slot of [`PATCHED`] for `at`: false when they are all taken.
#[cfg(windows)]
fn note_patched(at: u64) -> bool {
    use std::sync::atomic::Ordering::AcqRel;
    PATCHED.iter().any(|slot| match slot.compare_exchange(0, at, AcqRel, std::sync::atomic::Ordering::Acquire) {
        Ok(_) => true,
        Err(there) => there == at,
    })
}

/// Replaces the wait instruction `insn` at `at` in one atomic store of the
/// aligned word that holds it ([`wait_patched`]): a thread running the code
/// sees the old instruction (and faults, and finds the new one: [`emulate`])
/// or the new one. One thread replaces at a time ([`REPLACING`], shared
/// with [`jump_over`]); one that finds it taken leaves it to the next
/// fault. False where nothing was replaced.
///
/// # Safety
/// `at` is code of the process, which stays mapped, where `insn` faulted.
#[cfg(windows)]
unsafe fn patch_wait(at: u64, insn: [u8; 3]) -> bool {
    let word = at & !7;
    let offset = (at - word) as usize;
    if offset + 2 > 8 {
        // Not even a jump over it lies in one word ([`wait_patched`]).
        return false;
    }
    if !note_patched(at) {
        return false;
    }
    if REPLACING.swap(true, std::sync::atomic::Ordering::Acquire) {
        return false;
    }
    let mut old = 0;
    // SAFETY: an aligned word of code, made writable while it changes and
    // given its protection back; the store is atomic.
    let replaced = unsafe {
        let writable = VirtualProtect(word as *const _, 8, PAGE_EXECUTE_READWRITE, &mut old) != 0;
        let mut done = false;
        if writable {
            let cell = AtomicU64::from_ptr(word as *mut u64);
            done = cell.fetch_update(Relaxed, Relaxed, |v| wait_patched(v, offset, insn)).is_ok();
            VirtualProtect(word as *const _, 8, old, &mut old);
            FlushInstructionCache(GetCurrentProcess(), word as *const _, 8);
        }
        done
    };
    REPLACING.store(false, std::sync::atomic::Ordering::Release);
    if replaced {
        let n = PATCHED_COUNT.fetch_add(1, Relaxed) + 1;
        if n.is_power_of_two() {
            tracing::debug!(at = format_args!("{at:#x}"), replaced = n, "console instructions: wait instructions replaced in place");
        }
    }
    replaced
}

// ---------------------------------------------------------------------------
// LARP_PATCH_ZERO_LOOPS: the zeroing loop, run by host code instead of one
// exception per run of it.
// ---------------------------------------------------------------------------

/// `clzero` (64-bit address): what the loop's first two bytes must be when
/// they are replaced.
const CLZERO: [u8; 3] = [0x0f, 0x01, 0xfc];
/// `jmp $`: holds a thread that reaches the loop while its first bytes are
/// being replaced, until the jump to the stub is whole.
const SPIN: [u8; 2] = [0xeb, 0xfe];
/// The most bytes a stub takes (it takes 115 at most: 83 plus 32 of `add`
/// and `cmp`).
const STUB_SLOT: usize = 128;
/// The executable memory stubs are carved from, one block near the code.
const STUB_CHUNK: u64 = 64 * 1024;
/// Allocation granularity on Windows.
#[cfg(windows)]
const GRANULE: u64 = 64 * 1024;

/// The register a stub may use, pushed and popped around its work: neither
/// RAX (the loop's address) nor the loop's limit.
fn zero_loop_scratch(limit: usize) -> u8 {
    [7u8, 6, 2]
        .into_iter()
        .find(|&r| usize::from(r) != limit)
        .unwrap_or(7)
}

/// `rel32` of a jump whose next instruction is at `next`, to `to`.
fn rel32(next: u64, to: u64) -> Option<i32> {
    i32::try_from(to.wrapping_sub(next) as i64).ok()
}

/// The host stub for the zeroing loop whose `add rax, 40h` and `cmp rax,
/// limit` are `add_cmp` (their bytes as the title has them, position
/// independent: register and immediate operands only), placed at `at`,
/// returning to `end` (the address after the loop's `jb`). It does what the
/// loop does: the same lines zeroed, RAX and the arithmetic flags as the
/// loop's last `cmp` leaves them, every other register as it was:
///
/// ```text
///         push S
/// top:    mov  S, rax
///         and  S, -64           ; the line clzero zeroes
///         mov  qword [S+0], 0   ; ... eight stores, the 64-byte line
///         add  rax, 40h         ; the title's own bytes
///         cmp  rax, limit       ; the title's own bytes
///         jb   top
///         pop  S                ; flags untouched
///         jmp  end
/// ```
///
/// `S` is [`zero_loop_scratch`]. Plain stores, where `clzero`'s are weakly
/// ordered: a stronger order than the title asked for, never a weaker one.
/// The push writes 8 bytes below RSP, which the x64 ABI leaves to anyone
/// (no red zone). None when the stub cannot reach `end` or does not fit.
fn zero_loop_stub(add_cmp: &[u8], scratch: u8, at: u64, end: u64) -> Option<([u8; STUB_SLOT], usize)> {
    fn put(code: &mut [u8; STUB_SLOT], n: &mut usize, bytes: &[u8]) -> Option<()> {
        code.get_mut(*n..*n + bytes.len())?.copy_from_slice(bytes);
        *n += bytes.len();
        Some(())
    }
    let s = scratch & 7;
    let mut code = [0u8; STUB_SLOT];
    let mut n = 0usize;
    put(&mut code, &mut n, &[0x50 | s])?;
    let top = n;
    put(&mut code, &mut n, &[0x48, 0x89, 0xc0 | s])?;
    put(&mut code, &mut n, &[0x48, 0x83, 0xe0 | s, 0xc0])?;
    for k in 0..8u8 {
        put(&mut code, &mut n, &[0x48, 0xc7, 0x40 | s, k * 8, 0, 0, 0, 0])?;
    }
    put(&mut code, &mut n, add_cmp)?;
    let back = i8::try_from(top as i64 - (n as i64 + 2)).ok()?;
    put(&mut code, &mut n, &[0x72, back as u8])?;
    put(&mut code, &mut n, &[0x58 | s])?;
    let jump = rel32(at.wrapping_add(n as u64 + 5), end)?;
    put(&mut code, &mut n, &[0xe9])?;
    put(&mut code, &mut n, &jump.to_le_bytes())?;
    Some((code, n))
}

/// The 5-byte `jmp stub` that takes the place of the `clzero` at `site`.
fn site_jump(site: u64, stub: u64) -> Option<[u8; 5]> {
    let r = rel32(site.wrapping_add(5), stub)?.to_le_bytes();
    Some([0xe9, r[0], r[1], r[2], r[3]])
}

/// `word` (an aligned 8-byte word of code) with `new` at byte `offset`, if
/// it holds `old` there; unchanged if it holds `new` already.
fn word_swapped(word: u64, offset: usize, old: [u8; 2], new: [u8; 2]) -> Option<u64> {
    let mut bytes = word.to_le_bytes();
    let here = bytes.get_mut(offset..offset + 2)?;
    if here == new {
        return Some(word);
    }
    if here != old {
        return None;
    }
    here.copy_from_slice(&new);
    Some(u64::from_le_bytes(bytes))
}

/// Whether a block of [`STUB_CHUNK`] bytes at `base` is reachable by a
/// rel32 jump from `site` and can jump back to `end`.
fn chunk_reaches(base: u64, site: u64, end: u64) -> bool {
    rel32(site.wrapping_add(5), base).is_some()
        && rel32(site.wrapping_add(5), base + STUB_CHUNK).is_some()
        && rel32(base, end).is_some()
        && rel32(base + STUB_CHUNK, end).is_some()
}

/// Whether the title's zeroing loops are replaced, at their first fault, by
/// a jump to a host stub that does the same work (`LARP_PATCH_ZERO_LOOPS`,
/// off unless set). On a processor without `clzero` (every Intel one) each
/// run of such a loop is an exception through every vectored handler of the
/// process, and the title runs them all through a frame.
#[cfg(windows)]
fn patches_zero_loops() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = larp_core::switch::on("LARP_PATCH_ZERO_LOOPS");
        if on {
            tracing::info!(
                "console instructions: clzero loops are replaced at their first fault by a jump to a host zeroing stub (LARP_PATCH_ZERO_LOOPS)"
            );
        }
        on
    })
}

/// Blocks of executable memory stubs are carved from: base, and bytes used.
/// Touched only by the thread holding [`REPLACING`].
#[cfg(windows)]
static STUB_BASES: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
#[cfg(windows)]
static STUB_USED: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
/// Zeroing loops replaced so far.
#[cfg(windows)]
static ZERO_LOOPS_PATCHED: AtomicU64 = AtomicU64::new(0);

/// A free block of [`STUB_CHUNK`] bytes within reach of `site` and `end`,
/// committed execute-read; 0 when none can be had. Walks the address space
/// region by region up from `site`, then down, while in reach.
#[cfg(windows)]
fn alloc_near(site: u64, end: u64) -> u64 {
    use windows_sys::Win32::System::Memory::{MEM_FREE, MEM_RESERVE, VirtualAlloc};
    let try_at = |base: u64| -> u64 {
        // SAFETY: asks for fresh memory at a free address; nothing is there.
        let p = unsafe {
            VirtualAlloc(base as *const _, STUB_CHUNK as usize, MEM_RESERVE | MEM_COMMIT, PAGE_EXECUTE_READ)
        };
        p as u64
    };
    let mut at = site;
    for _ in 0..65536 {
        let Some(info) = query(at) else { break };
        let start = info.BaseAddress as u64;
        let stop = start.saturating_add(info.RegionSize as u64);
        if info.State == MEM_FREE {
            let base = start.div_ceil(GRANULE) * GRANULE;
            if base + STUB_CHUNK <= stop {
                if !chunk_reaches(base, site, end) {
                    break;
                }
                let p = try_at(base);
                if p != 0 {
                    return p;
                }
            }
        }
        if stop <= at {
            break;
        }
        at = stop;
    }
    let mut at = site;
    for _ in 0..65536 {
        let Some(info) = query(at) else { break };
        let start = info.BaseAddress as u64;
        let stop = start.saturating_add(info.RegionSize as u64);
        if info.State == MEM_FREE && stop >= STUB_CHUNK {
            let base = ((stop - STUB_CHUNK) / GRANULE) * GRANULE;
            if base >= start {
                if !chunk_reaches(base, site, end) {
                    break;
                }
                let p = try_at(base);
                if p != 0 {
                    return p;
                }
            }
        }
        if start == 0 {
            break;
        }
        at = start - 1;
    }
    0
}

/// A [`STUB_SLOT`] of executable memory within reach of `site` and `end`.
#[cfg(windows)]
fn stub_slot(site: u64, end: u64) -> Option<u64> {
    for (base, used) in STUB_BASES.iter().zip(&STUB_USED) {
        let b = base.load(Relaxed);
        if b == 0 {
            let fresh = alloc_near(site, end);
            if fresh == 0 {
                return None;
            }
            base.store(fresh, Relaxed);
            used.store(STUB_SLOT as u64, Relaxed);
            return Some(fresh);
        }
        let u = used.load(Relaxed);
        if u + STUB_SLOT as u64 <= STUB_CHUNK && chunk_reaches(b, site, end) {
            used.store(u + STUB_SLOT as u64, Relaxed);
            return Some(b + u);
        }
    }
    None
}

/// Replaces the zeroing loop at `site` (its `clzero`, which faulted, then
/// `add` of `add_len` bytes, `cmp` of `cmp_len`, `jb` back, `end` after
/// it) by a jump to a host stub ([`zero_loop_stub`]). Only the five bytes
/// from `site` change (the `clzero` and the start of the `add`); a loop
/// entered at its `cmp` (a rotated loop) still runs: its `jb` goes to
/// `site`, and so to the stub.
///
/// Threads may be running the code. The five bytes change in three steps,
/// each made visible to every processor of the process before the next
/// (`FlushProcessWriteBuffers`, an interrupt on each, which serialises it):
/// the first two become `jmp $` in one atomic store (a thread that reaches
/// them waits there); the last three are written (nothing runs them now);
/// the first two become the jump's in one atomic store. A thread that
/// faulted on the `clzero` and finds new bytes resumes at `site`
/// ([`was_patched`]). One thread replaces at a time ([`REPLACING`]). False
/// where nothing was replaced (the bytes are as they were).
///
/// # Safety
/// `site` is code of the process, which stays mapped, where the zeroing
/// loop's `clzero` faulted, and `end` follows its `jb`.
#[cfg(windows)]
unsafe fn patch_zero_loop(site: u64, limit: usize, add_len: u8, cmp_len: u8, end: u64) -> bool {
    use windows_sys::Win32::System::Threading::FlushProcessWriteBuffers;
    let word = site & !7;
    let offset = (site - word) as usize;
    // The first two bytes in one aligned word; the five in one page.
    if offset > 6 || (site & (PAGE - 1)) > PAGE - 5 || was_patched(site) {
        return false;
    }
    let body = usize::from(add_len) + usize::from(cmp_len);
    let span = end.wrapping_sub(site);
    if body > 32 || (span != 3 + body as u64 + 2 && span != 3 + body as u64 + 6) {
        return false;
    }
    if REPLACING.swap(true, std::sync::atomic::Ordering::Acquire) {
        return false;
    }
    let done = 'patch: {
        let mut add_cmp = [0u8; 32];
        // SAFETY: the loop's bytes, which were just decoded from the code.
        unsafe { std::ptr::copy_nonoverlapping((site + 3) as *const u8, add_cmp.as_mut_ptr(), body) };
        let Some(stub) = stub_slot(site, end) else { break 'patch false };
        let Some((code, len)) = zero_loop_stub(&add_cmp[..body], zero_loop_scratch(limit), stub, end) else {
            break 'patch false;
        };
        let Some(jump) = site_jump(site, stub) else { break 'patch false };
        let mut old = 0;
        // SAFETY: the stub's slot, memory of this module's own; made
        // writable while it is written, then execute-read again.
        unsafe {
            if VirtualProtect(stub as *const _, len, PAGE_READWRITE, &mut old) == 0 {
                break 'patch false;
            }
            std::ptr::copy_nonoverlapping(code.as_ptr(), stub as *mut u8, len);
            VirtualProtect(stub as *const _, len, PAGE_EXECUTE_READ, &mut old);
            FlushInstructionCache(GetCurrentProcess(), stub as *const _, len);
        }
        if !note_patched(site) {
            break 'patch false;
        }
        // SAFETY: an aligned word and the three bytes after it of the
        // title's code, in one page, made writable while they change and
        // given their protection back.
        unsafe {
            if VirtualProtect(site as *const _, 5, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
                break 'patch false;
            }
            let cell = AtomicU64::from_ptr(word as *mut u64);
            let first = [CLZERO[0], CLZERO[1]];
            let spun = cell
                .fetch_update(Relaxed, Relaxed, |v| word_swapped(v, offset, first, SPIN))
                .is_ok();
            if spun {
                FlushInstructionCache(GetCurrentProcess(), site as *const _, 5);
                FlushProcessWriteBuffers();
                for (i, b) in jump.iter().enumerate().skip(2) {
                    std::ptr::write_volatile((site + i as u64) as *mut u8, *b);
                }
                FlushInstructionCache(GetCurrentProcess(), site as *const _, 5);
                FlushProcessWriteBuffers();
                let _ = cell.fetch_update(Relaxed, Relaxed, |v| word_swapped(v, offset, SPIN, [jump[0], jump[1]]));
                FlushInstructionCache(GetCurrentProcess(), site as *const _, 5);
                FlushProcessWriteBuffers();
            }
            VirtualProtect(site as *const _, 5, old, &mut old);
            spun
        }
    };
    REPLACING.store(false, std::sync::atomic::Ordering::Release);
    if done {
        let n = ZERO_LOOPS_PATCHED.fetch_add(1, Relaxed) + 1;
        if n.is_power_of_two() {
            tracing::debug!(
                at = format_args!("{site:#x}"),
                replaced = n,
                "console instructions: zeroing loops replaced by host stubs"
            );
        }
    }
    done
}

#[cfg(test)]
mod zero_loop_patch_tests {
    use super::*;
    use iced_x86::{Decoder, DecoderOptions, Mnemonic};

    /// `add rax, 40h` then `cmp rax, <limit>`.
    fn add_cmp(limit: u8) -> Vec<u8> {
        vec![
            0x48,
            0x83,
            0xc0,
            0x40,
            0x48 | ((limit >> 3) << 2),
            0x39,
            0xc0 | ((limit & 7) << 3),
        ]
    }

    #[test]
    fn scratch_is_never_rax_or_the_limit() {
        for limit in 1..16 {
            let s = zero_loop_scratch(limit);
            assert_ne!(usize::from(s), limit);
            assert_ne!(s, 0);
            assert!(s < 8, "no REX needed");
        }
    }

    #[test]
    fn the_loop_bytes_are_recognised_with_their_lengths() {
        // clzero; add rax,40h; cmp rax,rcx; jb back to the clzero
        let mut code = CLZERO.to_vec();
        code.extend(add_cmp(1));
        code.extend([0x72, 0xf4]);
        let d = classify(&code, 0x1000);
        assert_eq!(
            d.op,
            Some(Op::ZeroLoop {
                limit: 1,
                add_len: 4,
                cmp_len: 3
            })
        );
        assert_eq!(d.next, 0x1000 + 12);
    }

    #[test]
    fn the_stub_decodes_to_the_loop() {
        let at = 0x7ff6_0000_0000u64;
        let end = 0x7ff6_1234_5678u64;
        for limit in [1usize, 2, 7, 8, 15] {
            let s = zero_loop_scratch(limit);
            let (code, len) = zero_loop_stub(&add_cmp(limit as u8), s, at, end).expect("fits");
            let mut dec = Decoder::with_ip(64, &code[..len], at, DecoderOptions::NONE);
            let ins: Vec<_> = dec.iter().collect();
            let names: Vec<_> = ins.iter().map(|i| i.mnemonic()).collect();
            let mut want = vec![Mnemonic::Push, Mnemonic::Mov, Mnemonic::And];
            want.extend([Mnemonic::Mov; 8]);
            want.extend([Mnemonic::Add, Mnemonic::Cmp, Mnemonic::Jb, Mnemonic::Pop, Mnemonic::Jmp]);
            assert_eq!(names, want, "limit {limit}");
            assert_eq!(ins[13].near_branch_target(), at + 1, "jb goes to top");
            assert_eq!(ins[15].near_branch_target(), end, "jmp goes back");
            assert_eq!(ins[0].op0_register().number(), usize::from(s));
            assert_eq!(ins[14].op0_register().number(), usize::from(s));
            for (k, i) in ins[3..11].iter().enumerate() {
                assert_eq!(i.memory_displacement64(), 8 * k as u64);
                assert_eq!(i.memory_base().number(), usize::from(s));
                assert_eq!(i.immediate(1), 0);
            }
        }
    }

    #[test]
    fn the_site_jump_goes_to_the_stub() {
        let site = 0x1_4000_1003u64;
        let stub = 0x1_3fff_0000u64;
        let j = site_jump(site, stub).expect("reach");
        let i = Decoder::with_ip(64, &j, site, DecoderOptions::NONE).decode();
        assert_eq!((i.mnemonic(), i.len(), i.near_branch_target()), (Mnemonic::Jmp, 5, stub));
        assert_eq!(site_jump(0, 1 << 40), None, "out of reach");
        let spin = Decoder::with_ip(64, &SPIN, site, DecoderOptions::NONE).decode();
        assert_eq!(spin.near_branch_target(), site, "spins in place");
    }

    #[test]
    fn the_word_swap_checks_what_it_replaces() {
        let word = u64::from_le_bytes([0xcc, 0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40]);
        let spun = word_swapped(word, 1, [0x0f, 0x01], SPIN).expect("clzero there");
        assert_eq!(spun.to_le_bytes(), [0xcc, 0xeb, 0xfe, 0xfc, 0x48, 0x83, 0xc0, 0x40]);
        assert_eq!(word_swapped(spun, 1, [0x0f, 0x01], SPIN), Some(spun), "kept");
        assert_eq!(word_swapped(word, 2, [0x0f, 0x01], SPIN), None, "not there");
        assert_eq!(word_swapped(word, 7, [0x0f, 0x01], SPIN), None, "out of the word");
    }

    #[test]
    fn chunks_must_reach_both_ways() {
        assert!(chunk_reaches(0x1_0000_0000, 0x1_0010_0000, 0x1_0010_000c));
        assert!(!chunk_reaches(0x9_0000_0000, 0x1_0010_0000, 0x1_0010_000c));
    }

    /// Runs the stub on real memory and compares with the loop's model.
    #[cfg(windows)]
    #[test]
    fn the_stub_zeroes_what_the_loop_zeroes() {
        use windows_sys::Win32::System::Memory::{MEM_RELEASE, MEM_RESERVE, VirtualAlloc, VirtualFree};

        #[repr(C, align(64))]
        struct Buf([u8; 4096]);

        // SAFETY: fresh memory of this test's own.
        let exec = unsafe {
            VirtualAlloc(std::ptr::null(), 4096, MEM_RESERVE | MEM_COMMIT, PAGE_EXECUTE_READWRITE)
        } as u64;
        assert_ne!(exec, 0);
        for limit_reg in [2u8, 7, 8] {
            for (from, to) in [(0u64, 64 * 10), (5, 64 * 10 + 3), (128, 64), (64, 64 * 63), (0, 0)] {
                let mut buf = Box::new(Buf([0xaa; 4096]));
                let base = buf.0.as_mut_ptr() as u64;
                let (start, limit) = (base + 64 + from, base + 64 + to);
                // push rdi; push rsi; mov rax, rcx; mov <limit>, rdx
                let mut code = vec![0x57, 0x56, 0x48, 0x89, 0xc8];
                code.extend([0x48 | (limit_reg >> 3), 0x89, 0xc0 | (2 << 3) | (limit_reg & 7)]);
                let stub_at = exec + code.len() as u64;
                let scratch = zero_loop_scratch(usize::from(limit_reg));
                let (_, len) = zero_loop_stub(&add_cmp(limit_reg), scratch, stub_at, stub_at).expect("size");
                let end = stub_at + len as u64;
                let (stub, len) = zero_loop_stub(&add_cmp(limit_reg), scratch, stub_at, end).expect("fits");
                code.extend(&stub[..len]);
                // pop rsi; pop rdi; ret
                code.extend([0x5e, 0x5f, 0xc3]);
                // SAFETY: executable memory of this test's own, then called as
                // `extern "win64" fn(u64, u64) -> u64` (rcx, rdx -> rax).
                let rax = unsafe {
                    std::ptr::copy_nonoverlapping(code.as_ptr(), exec as *mut u8, code.len());
                    FlushInstructionCache(GetCurrentProcess(), exec as *const _, code.len());
                    let f: extern "win64" fn(u64, u64) -> u64 = std::mem::transmute(exec as usize);
                    f(start, limit)
                };
                let run = zero_loop_run(start, limit, u64::MAX);
                assert_eq!(rax, run.rax, "rax, reg {limit_reg} {from}..{to}");
                let first = (start & !63) - base;
                let last = first + run.iterations * 64;
                for (i, b) in buf.0.iter().enumerate() {
                    let i = i as u64;
                    let want = if (first..last).contains(&i) { 0 } else { 0xaa };
                    assert_eq!(*b, want, "byte {i}, reg {limit_reg} {from}..{to}");
                }
            }
        }
        // SAFETY: the memory allocated above.
        unsafe { VirtualFree(exec as *mut _, 0, MEM_RELEASE) };
    }
}

#[cfg(test)]
mod wait_patch_tests {
    use super::*;

    fn word_with(offset: usize, insn: &[u8]) -> u64 {
        let mut bytes = [0xccu8; 8];
        bytes[offset..offset + insn.len()].copy_from_slice(insn);
        u64::from_le_bytes(bytes)
    }

    #[test]
    fn mwaitx_becomes_pause_and_nop_where_it_fits() {
        for offset in 0..=5 {
            let word = word_with(offset, &MWAITX);
            let new = wait_patched(word, offset, MWAITX).expect("fits");
            assert_eq!(new, word_with(offset, &MWAITX_PATCH), "offset {offset}");
        }
    }

    #[test]
    fn monitorx_becomes_a_three_byte_nop() {
        let word = word_with(2, &MONITORX);
        assert_eq!(wait_patched(word, 2, MONITORX), Some(word_with(2, &MONITORX_PATCH)));
    }

    #[test]
    fn two_bytes_left_in_the_word_take_a_jump_over() {
        let word = word_with(6, &MWAITX[..2]);
        assert_eq!(wait_patched(word, 6, MWAITX), Some(word_with(6, &JUMP_OVER_3)));
    }

    #[test]
    fn one_byte_left_in_the_word_is_left_alone() {
        let word = word_with(7, &MWAITX[..1]);
        assert_eq!(wait_patched(word, 7, MWAITX), None);
    }

    #[test]
    fn other_bytes_are_never_changed() {
        let word = word_with(1, &[0x0f, 0x01, 0xf9]);
        assert_eq!(wait_patched(word, 1, MWAITX), None, "bytes in memory are not the instruction");
        assert_eq!(wait_patched(word, 1, [0x0f, 0x01, 0xf9]), None, "not a wait instruction");
    }

    #[test]
    fn a_word_already_replaced_is_kept() {
        let done = word_with(3, &MWAITX_PATCH);
        assert_eq!(wait_patched(done, 3, MWAITX), Some(done));
        let jumped = word_with(6, &JUMP_OVER_3);
        assert_eq!(wait_patched(jumped, 6, MONITORX), Some(jumped));
    }

    #[test]
    fn the_replacements_are_what_they_say() {
        use iced_x86::{Decoder, DecoderOptions, Mnemonic};
        let one = |bytes: &[u8]| Decoder::with_ip(64, bytes, 0, DecoderOptions::NONE).decode();
        let nop = one(&MONITORX_PATCH);
        assert_eq!((nop.mnemonic(), nop.len()), (Mnemonic::Nop, 3));
        let pause = one(&MWAITX_PATCH);
        assert_eq!((pause.mnemonic(), pause.len()), (Mnemonic::Pause, 2));
        let jump = one(&JUMP_OVER_3);
        assert_eq!((jump.mnemonic(), jump.near_branch_target()), (Mnemonic::Jmp, 3));
        assert_eq!(one(&MWAITX).code(), Code::Mwaitx);
        assert_eq!(one(&MONITORX).code(), Code::Monitorxq);
    }
}

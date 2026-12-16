//! A machine-code JIT execution engine.
//!
//! [`FastCpuEngine`](super::FastCpuEngine) proved that decoding Thumb into an IR
//! and caching it by block is *not* enough to beat the reference interpreter —
//! the per-operation ALU/flag/memory work dominates, and interpreting that IR
//! costs the same as interpreting the original instructions. This engine removes
//! that cost by **compiling each basic block to native code**: the block's
//! [`FastOp`]s become a straight run of host instructions operating on a flat
//! guest register array ([`JitCtx`]), with guest memory reached through small
//! `extern` helpers (see `jit_extern`) that share the interpreter's page table and fault
//! semantics. A prototype of this shape ran the hot sprite-blit loop ~19x faster
//! than the interpreter.
//!
//! Instruction *selection* is shared across host architectures via the reused
//! [`decode`] frontend; only the *encoding* is per-arch (`x64`, `aarch64`).
//! Anything the compiler declines (exotic Thumb, ARM mode, SVC, multi-register
//! transfers) ends the block, and the engine falls back to a real
//! `arm32_cpu::Cpu` step for that one instruction — so the engine is correct by
//! construction and merely faster on the hot paths. Correctness is pinned by
//! differential tests against `Arm32CpuEngine`.
//!
//! Where there is no machine-code backend - the `jit` feature is off, or the
//! host is neither x86-64 nor AArch64, as on a 32-bit ARM handset - the same
//! engine runs with `interp`, which keeps each block as its decoded ops and
//! runs those. It is slower than native code, but each instruction is still
//! decoded once rather than on every step, and the block cache and the
//! answered `svc`s work the same; the differential tests run against it
//! whenever the JIT is not built.

use alloc::{boxed::Box, collections::BTreeMap, format};

use arm32_cpu::{Cpu, Mode, reg, util::bit::BitUtilExt};

use wie_util::{Result, WieError};

use super::arm32_cpu::EmulatedMemory;
use super::fast::{Decoded, FastOp, decode, ends_trace};
use crate::engine::{ArmEngine, ArmRegister, EngineRunResult, MemoryPermission, SvcIntrinsic};

mod arm_frontend;
use arm_frontend::{ArmOp, arm_ends_trace, decode_arm};

// The backend turns a decoded trace into something `run` can call: native code
// where the JIT is built for the host, and otherwise the decoded ops themselves,
// run by `interp` - so a host without the JIT still decodes each instruction
// once, keeps the block cache, and answers the intrinsic calls.
#[cfg(all(feature = "jit", target_arch = "x86_64"))]
mod x64;
#[cfg(all(feature = "jit", target_arch = "x86_64"))]
use x64 as backend;
#[cfg(all(feature = "jit", target_arch = "aarch64"))]
mod aarch64;
#[cfg(all(feature = "jit", target_arch = "aarch64"))]
use aarch64 as backend;
#[cfg(not(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64"))))]
mod interp;
#[cfg(not(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64"))))]
use interp as backend;

/// Longest straight-line run compiled into one block.
const MAX_BLOCK_LEN: usize = 256;

const CACHE_SLOTS: usize = 1 << 13;
const CACHE_MASK: u32 = (CACHE_SLOTS - 1) as u32;

/// Most blocks kept aside per instruction set once pushed out of their slot.
/// Each compiled block holds an executable mapping of its own, at least a
/// page, so this bounds what a title with more hot code than this can pin:
/// past it, a block pushed out is dropped and compiled again when next
/// reached, as before. 제노니아2's whole field, every block it ever runs, is
/// some seven thousand.
const SPILL_MAX: usize = CACHE_SLOTS;

/// Granularity of self-modifying-code tracking, as `log2(bytes)`. A store into a
/// region that holds compiled code invalidates every block, so this must be fine
/// enough that a title's data/stack writes do not alias its code: at the guest's
/// own 4 KiB page size, code and data (which the loader maps in separate pages)
/// no longer collide. A coarse 64 KiB granularity made a hot render loop whose
/// stack shared the code's 64 KiB region flush and recompile the whole cache on
/// every store, collapsing throughput to interpreter levels.
const CODE_PAGE_BITS: u32 = 12;
/// One flag per `2^CODE_PAGE_BITS` bytes of the 32-bit address space.
const CODE_PAGE_COUNT: usize = 1 << (32 - CODE_PAGE_BITS);

/// Flat guest state a compiled block operates on. `#[repr(C)]` with a fixed
/// layout the code generator hard-codes offsets into (see `backend::off`).
#[repr(C)]
pub(crate) struct JitCtx {
    /// r0..r15; r15 is PC. Offset 0.
    pub regs: [u32; 16],
    /// CPSR (only NZCV and the mode/T bits matter here). Offset 64.
    pub cpsr: u32,
    /// Address of the last memory fault. Offset 68.
    pub fault_addr: u32,
    /// Non-zero if a memory access faulted. Offset 72.
    pub faulted: u32,
    /// Non-zero if a store hit a page holding cached code (self-modifying code).
    /// Offset 76.
    pub smc: u32,
    /// Guest memory (borrowed from the engine for the duration of a run).
    /// Offset 80.
    pub mem: *mut EmulatedMemory,
    /// Per-`2^CODE_PAGE_BITS`-region "has cached code" flags, for SMC detection.
    /// Offset 88.
    pub code_pages: *const bool,
    /// Remaining instruction budget for this run. Compiled traces decrement it
    /// per basic block and yield to the dispatcher when it reaches zero; the
    /// dispatcher reads the delta back as the retired-instruction count.
    /// Offset 96.
    pub budget: i32,
    /// Scratch word for compiled code needing a value to survive helper calls
    /// (the base address of an ldm/stm, whose base register may be overwritten
    /// mid-transfer). Offset 100.
    pub scratch: u32,
    /// Base of the guest page table: an array of one `*const u8` per 64 KiB of
    /// address space (null = unmapped), indexed by `addr >> 16`. Compiled code
    /// reads it to service the common in-bounds, aligned load/store inline
    /// instead of calling a helper. Offset 104.
    pub pages: *const *const u8,
    /// Addresses of the stores that hit a code page in the current block (see
    /// `smc`), so the dispatcher can invalidate only the block(s) that actually
    /// cover them. A multi-register store (`push`/`stm`) writes several distinct
    /// words before its single SMC check, so more than one is buffered. `smc_n`
    /// is how many are valid; `smc_n > SMC_ADDR_MAX` means the buffer overflowed
    /// and the dispatcher flushes everything. Only the Rust helpers touch these,
    /// so the code generator needs no offsets for them.
    pub smc_addrs: [u32; SMC_ADDR_MAX],
    pub smc_n: u32,
}

/// Capacity of `JitCtx::smc_addrs`: enough for the widest multi-register store
/// (`push`/`pop`/`ldm`/`stm`, at most 16 registers).
pub(crate) const SMC_ADDR_MAX: usize = 16;

impl JitCtx {
    fn new() -> Self {
        JitCtx {
            regs: [0; 16],
            cpsr: 0,
            fault_addr: 0,
            faulted: 0,
            smc: 0,
            mem: core::ptr::null_mut(),
            code_pages: core::ptr::null(),
            budget: 0,
            scratch: 0,
            pages: core::ptr::null(),
            smc_addrs: [0; SMC_ADDR_MAX],
            smc_n: 0,
        }
    }
}

/// Exit codes a compiled block returns in the host return register. The low bits
/// carry the reason; the block always leaves `regs[15]` at the next PC.
pub(crate) mod exit {
    /// Ran to the block's end / a branch; continue at `regs[15]`.
    pub const CONTINUE: u32 = 0;
    /// A memory access faulted (`faulted`/`fault_addr` set).
    pub const FAULT: u32 = 1;
    /// A store hit a code page; flush and re-compile from `regs[15]`.
    pub const SMC: u32 = 2;
}

/// A compiled block plus the metadata the dispatcher needs.
struct CompiledBlock {
    code: backend::Code,
    /// Guest PC just past the block (for the end-in-block check).
    end_pc: u32,
}

#[derive(Default)]
struct Slot {
    gen_tag: u32,
    pc: u32,
    block: Option<CompiledBlock>,
}

/// A block cache with every slot empty, built on the heap: an unoptimised
/// build would assemble the array on the stack first, and two of them are more
/// than a test thread's stack holds.
fn empty_cache() -> Box<[Slot; CACHE_SLOTS]> {
    let slots: Box<[Slot]> = (0..CACHE_SLOTS).map(|_| Slot::default()).collect();
    let Ok(cache) = slots.try_into() else {
        unreachable!("built with CACHE_SLOTS slots")
    };
    cache
}

/// Reasons the JIT declines an instruction and falls back to the interpreter,
/// for the fallback profile. Order matches `FALLBACK_NAMES`.
const FALLBACK_NAMES: [&str; 13] = [
    "shift",        // 0: LSL/LSR/ASR immediate
    "shift-by-reg", // 1: ALU LSL/LSR/ASR/ROR by register
    "adc",          // 2
    "sbc",          // 3
    "mul",          // 4
    "ldrsb/ldrsh",  // 5: signed halfword transfers
    "bx/blx",       // 6
    "push/pop",     // 7
    "ldm/stm",      // 8
    "bl/b.w",       // 9: long / wide branches
    "svc",          // 10
    "other",        // 11: undefined, hints, …
    "arm-mode",     // 12: guest running in ARM state (the JIT is Thumb-only)
];

/// `FALLBACK_NAMES` index for ARM-state execution.
const ARM_MODE: usize = 12;
const NUM_FALLBACK: usize = FALLBACK_NAMES.len();

/// Classify why the instruction at `inst` is not JIT-compilable, as an index
/// into `FALLBACK_NAMES`.
fn fallback_category(inst: u16) -> usize {
    match decode(inst, 0) {
        Some(Decoded::Straight(op)) | Some(Decoded::Terminator(op)) => match op {
            FastOp::Shift { .. } => 0,
            FastOp::AluOp { op, .. } => match op {
                0x2 | 0x3 | 0x4 | 0x7 => 1,
                0x5 => 2,
                0x6 => 3,
                0xD => 4,
                _ => 11,
            },
            FastOp::HwSgnXfer { .. } => 5,
            _ => 11,
        },
        None => {
            let i = inst as u32;
            if i & 0xff00 == 0x4700 {
                6 // BX/BLX
            } else if i & 0xf600 == 0xb400 {
                7 // PUSH/POP
            } else if i & 0xf000 == 0xc000 {
                8 // LDMIA/STMIA
            } else if i & 0xf000 == 0xf000 || i & 0xf800 == 0xe800 {
                9 // BL / BLX / B.W
            } else if i & 0xff00 == 0xdf00 {
                10 // SVC
            } else {
                11
            }
        }
    }
}

/// Puts `block` in `slot` as the block at `pc`, spilling the one there into
/// `spilled` when it is still of this generation rather than dropping it.
fn install(slot: &mut Slot, spilled: &mut BTreeMap<u32, CompiledBlock>, generation: u32, pc: u32, block: CompiledBlock) {
    if let Some(old) = slot.block.take()
        && slot.gen_tag == generation
        && slot.pc != pc
        && spilled.len() < SPILL_MAX
    {
        spilled.insert(slot.pc, old);
    }

    slot.gen_tag = generation;
    slot.pc = pc;
    slot.block = Some(block);
}

/// Drops the spilled blocks starting in `[lo, hi)` that reach past `from`.
/// Returns whether any was dropped.
fn drop_spilled(spilled: &mut BTreeMap<u32, CompiledBlock>, lo: u32, hi: u32, from: u32) -> bool {
    let stale: alloc::vec::Vec<u32> = spilled
        .range(lo..hi)
        .filter(|(_, block)| from < block.end_pc)
        .map(|(&pc, _)| pc)
        .collect();
    for pc in &stale {
        spilled.remove(pc);
    }

    !stale.is_empty()
}

pub struct JitEngine {
    cpu: Cpu,
    mem: Box<EmulatedMemory>,
    ctx: Box<JitCtx>,
    cache: Box<[Slot; CACHE_SLOTS]>,
    /// Compiled ARM (A32) blocks, kept apart from the Thumb `cache` so a PC that
    /// is only ever one ISA never aliases the other.
    arm_cache: Box<[Slot; CACHE_SLOTS]>,
    /// Compiled blocks pushed out of their slot by another block that hashes
    /// to it, by start PC, so the next visit takes the block back rather than
    /// compiling it again. A title's hot code is spread wider than the cache's
    /// reach, so blocks a fixed distance apart share a slot and take turns in it
    /// every frame: 제노니아2's field ran 15-20 thousand compiles a second this
    /// way - each one an executable mapping made and unmade - and spent most of
    /// its time on them. Everything here is of the current generation; a flush
    /// empties it, and an invalidation takes out what it covers.
    spilled: BTreeMap<u32, CompiledBlock>,
    /// The same for `arm_cache`.
    arm_spilled: BTreeMap<u32, CompiledBlock>,
    generation: u32,
    code_pages: Box<[bool]>,
    /// Per-category count of interpreter fallbacks, and the running total, for
    /// the periodic fallback profile (see `note_fallback`).
    fallbacks: [u64; NUM_FALLBACK],
    fallback_total: u64,
    /// Count of full block-cache flushes (ambiguous multi-address SMC), and of
    /// precise single-block invalidations, for the periodic profile. A store that
    /// hits a code page but lands on data (the common false alarm) bumps neither.
    smc_flushes: u64,
    smc_invalidations: u64,
    /// Histogram of the un-compilable Thumb opcodes that land in the catch-all
    /// `other` category, keyed by the instruction's high byte (`inst >> 8`),
    /// which selects the Thumb opcode group. When `other` dominates the profile
    /// this pinpoints the exact instruction the compiler should learn next,
    /// without another guess-and-check round trip on device.
    other_hist: [u64; 256],
    /// Histogram of why an ARM-state instruction was declined by `decode_arm`,
    /// keyed by [`arm_decline_category`]. LGT titles run entirely in ARM state,
    /// so when `arm-mode` dominates the profile this names the exact ARM op class
    /// the compiler should learn next (e.g. halfword transfers, multiply).
    arm_decline_hist: [u64; NUM_ARM_DECLINE],
    /// The `svc`s this engine answers itself, by address. See
    /// [`JitEngine::run_intrinsic`].
    intrinsics: BTreeMap<u32, SvcIntrinsic>,
    /// What an intrinsic copy goes through, kept so a copy does not clear a
    /// buffer first.
    copy_buffer: Box<[u8]>,
}

/// ARM decline reasons, ordered to match [`arm_decline_category`].
const ARM_DECLINE_NAMES: [&str; 9] = [
    "hw-xfer",     // 0: LDRH/STRH/LDRSB/LDRSH (halfword & signed transfers)
    "mul",         // 1: MUL/MLA
    "mul-long",    // 2: UMULL/SMULL/…
    "psr",         // 3: MRS/MSR
    "swp",         // 4: SWP/SWPB
    "clz",         // 5: CLZ
    "pc-operand",  // 6: data-proc / transfer using r15 as operand or dest
    "uncond-ext",  // 7: cond==0xF extension space
    "swi/cop/und", // 8: SVC, coprocessor, undefined
];
const NUM_ARM_DECLINE: usize = ARM_DECLINE_NAMES.len();

/// Classify why `decode_arm` declined `inst` (an ARM-state word), as an index
/// into [`ARM_DECLINE_NAMES`]. Mirrors the `None` arms of `decode_arm`.
fn arm_decline_category(inst: u32) -> usize {
    let cond = (inst >> 28) & 0xf;
    let m = |mask: u32, test: u32| inst & mask == test;
    if m(0x0fff_0ff0, 0x016f_0f10) {
        return 5; // CLZ
    }
    if m(0x0fb0_0ff0, 0x0100_0090) {
        return 4; // SWP
    }
    if m(0x0fb0_0000, 0x0320_0000) || m(0x0f90_0ff0, 0x0100_0000) {
        return 3; // MSR imm / MRS,MSR reg
    }
    if m(0x0fc0_00f0, 0x0000_0090) {
        return 1; // Multiply
    }
    if m(0x0f80_00f0, 0x0080_0090) {
        return 2; // MulLong
    }
    if m(0x0e40_0f90, 0x0000_0090) || m(0x0e40_0090, 0x0040_0090) {
        return 0; // halfword / signed transfers
    }
    if cond == 0xf {
        return 7; // unconditional extension space
    }
    // Data-processing / single-transfer that decode_arm declines only for a
    // PC-relative operand or destination (the encodings it otherwise accepts).
    if m(0x0e00_0010, 0x0000_0000)
        || m(0x0e00_0090, 0x0000_0010)
        || m(0x0e00_0000, 0x0200_0000)
        || m(0x0e00_0000, 0x0400_0000)
        || m(0x0e00_0010, 0x0600_0000)
    {
        return 6;
    }
    8 // SWI, coprocessor, undefined, other
}

// The raw pointers in `JitCtx` are refreshed at the start of every `run` and
// only used during it, so the engine is safe to move between threads (it always
// lives behind a mutex in `ArmCoreInner`).
unsafe impl Send for JitEngine {}

impl JitEngine {
    pub fn new() -> Self {
        JitEngine {
            cpu: Cpu::new(),
            mem: Box::new(EmulatedMemory::new()),
            ctx: Box::new(JitCtx::new()),
            cache: empty_cache(),
            arm_cache: empty_cache(),
            spilled: BTreeMap::new(),
            arm_spilled: BTreeMap::new(),
            generation: 1,
            // Heap-built (a 1 MiB array must not go through the stack).
            code_pages: alloc::vec![false; CODE_PAGE_COUNT].into_boxed_slice(),
            fallbacks: [0; NUM_FALLBACK],
            fallback_total: 0,
            other_hist: [0; 256],
            arm_decline_hist: [0; NUM_ARM_DECLINE],
            intrinsics: BTreeMap::new(),
            copy_buffer: alloc::vec![0; crate::stdlib::COPY_CHUNK].into_boxed_slice(),
            smc_flushes: 0,
            smc_invalidations: 0,
        }
    }

    /// Record one interpreter fallback in `category` and, at coarse milestones,
    /// log the top reasons so on-device profiling shows which instructions to
    /// teach the compiler next.
    fn record_fallback(&mut self, category: usize) {
        self.fallbacks[category] += 1;
        self.fallback_total += 1;
        crate::JIT_FALLBACKS.fetch_add(1, ::core::sync::atomic::Ordering::Relaxed);
        if self.fallback_total.is_power_of_two() && self.fallback_total >= 1 << 16 {
            let mut idx: [usize; NUM_FALLBACK] = core::array::from_fn(|i| i);
            idx.sort_unstable_by_key(|&i| core::cmp::Reverse(self.fallbacks[i]));
            let mut top = alloc::string::String::new();
            for &i in idx.iter().take(6) {
                if self.fallbacks[i] == 0 {
                    break;
                }
                use core::fmt::Write;
                let _ = write!(top, "{}={} ", FALLBACK_NAMES[i], self.fallbacks[i]);
            }
            // When the catch-all `other` bucket is significant, name the Thumb
            // opcode groups behind it (by high byte) so the next log says exactly
            // which instruction to teach the compiler.
            let mut other_top = alloc::string::String::new();
            if self.fallbacks[11] > 0 {
                let mut hi: [usize; 256] = core::array::from_fn(|i| i);
                hi.sort_unstable_by_key(|&i| core::cmp::Reverse(self.other_hist[i]));
                use core::fmt::Write;
                for &h in hi.iter().take(4) {
                    if self.other_hist[h] == 0 {
                        break;
                    }
                    let _ = write!(other_top, " {:#04x}xx={}", h, self.other_hist[h]);
                }
            }
            // When ARM-state fallbacks dominate, name the declined ARM op classes
            // so the next log says which ARM instruction to teach the compiler.
            let mut arm_top = alloc::string::String::new();
            if self.fallbacks[ARM_MODE] > 0 {
                let mut ai: [usize; NUM_ARM_DECLINE] = core::array::from_fn(|i| i);
                ai.sort_unstable_by_key(|&i| core::cmp::Reverse(self.arm_decline_hist[i]));
                use core::fmt::Write;
                for &i in ai.iter().take(4) {
                    if self.arm_decline_hist[i] == 0 {
                        break;
                    }
                    let _ = write!(arm_top, " {}={}", ARM_DECLINE_NAMES[i], self.arm_decline_hist[i]);
                }
            }

            tracing::info!(
                "[jit] {} fallbacks (smc-flushes={} inval={}); top: {}{}{}",
                self.fallback_total,
                self.smc_flushes,
                self.smc_invalidations,
                top.trim_end(),
                if other_top.is_empty() {
                    alloc::string::String::new()
                } else {
                    alloc::format!("; other:{other_top}")
                },
                if arm_top.is_empty() {
                    alloc::string::String::new()
                } else {
                    alloc::format!("; arm:{arm_top}")
                },
            );
        }
    }

    /// Classify and record a Thumb-mode fallback for the instruction at `pc`.
    fn note_fallback(&mut self, pc: u32) {
        let inst = self.mem.peek_u16(pc).unwrap_or(0);
        let category = fallback_category(inst);
        if category == 11 {
            self.other_hist[(inst >> 8) as usize] += 1;
        }
        self.record_fallback(category);
    }

    fn flush_blocks(&mut self) {
        self.smc_flushes += 1;
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            for slot in self.cache.iter_mut() {
                *slot = Slot::default();
            }
            for slot in self.arm_cache.iter_mut() {
                *slot = Slot::default();
            }
            self.generation = 1;
        }
        self.spilled.clear();
        self.arm_spilled.clear();
        self.code_pages.fill(false);
    }

    /// Handle a store that flagged a code page (`exit::SMC`). If two distinct
    /// addresses were flagged in the run the culprit is ambiguous, so flush
    /// everything; otherwise invalidate only the block(s) actually covering the
    /// written address — a store to data that merely shares a page with code
    /// (the common case) then invalidates nothing and the hot blocks survive.
    fn handle_smc(&mut self) {
        let n = self.ctx.smc_n as usize;
        if n > SMC_ADDR_MAX {
            self.flush_blocks();
            return;
        }
        // Precisely invalidate the block(s) covering each flagged store. A store
        // to data that merely shares a page with code matches nothing and leaves
        // the hot blocks intact; this is the common case for a `push`/`stm` to a
        // stack that happens to sit in the code's page.
        let addrs = self.ctx.smc_addrs;
        let mut any = false;
        for &addr in &addrs[..n] {
            any |= self.invalidate_at(addr);
        }
        if any {
            self.smc_invalidations += 1;
        }
    }

    /// Invalidate every cached block whose compiled instruction range contains
    /// `addr`. Returns whether any block was dropped. Only block starts within one
    /// maximum block span before `addr` can cover it, so the search is bounded.
    fn invalidate_at(&mut self, addr: u32) -> bool {
        let cur_gen = self.generation;
        let mut hit = false;

        // A Thumb block is at most `MAX_BLOCK_LEN` ops, and an op is up to 4
        // bytes (the 32-bit `bl`/`blx`), so its byte span is bounded by
        // `MAX_BLOCK_LEN * 4`; any block covering `addr` starts within that span.
        let mut pc = (addr.saturating_sub(MAX_BLOCK_LEN as u32 * 4)) & !1;
        while pc <= addr {
            let idx = Self::slot_index(pc);
            let slot = &self.cache[idx];
            if slot.gen_tag == cur_gen && slot.pc == pc && slot.block.as_ref().is_some_and(|b| addr < b.end_pc) {
                self.cache[idx] = Slot::default();
                hit = true;
            }
            pc = pc.wrapping_add(2);
        }

        // ARM blocks span at most `MAX_BLOCK_LEN` 4-byte ops.
        let mut pc = (addr.saturating_sub(MAX_BLOCK_LEN as u32 * 4)) & !3;
        while pc <= addr {
            let idx = Self::slot_index(pc);
            let slot = &self.arm_cache[idx];
            if slot.gen_tag == cur_gen && slot.pc == pc && slot.block.as_ref().is_some_and(|b| addr < b.end_pc) {
                self.arm_cache[idx] = Slot::default();
                hit = true;
            }
            pc = pc.wrapping_add(4);
        }

        let lo = addr.saturating_sub(MAX_BLOCK_LEN as u32 * 4);
        hit |= drop_spilled(&mut self.spilled, lo, addr.saturating_add(1), addr);
        hit |= drop_spilled(&mut self.arm_spilled, lo, addr.saturating_add(1), addr);

        hit
    }

    /// Invalidate every cached block that overlaps the byte range
    /// `[start, start+len)`, for a host-side write into guest memory. Fast-
    /// rejects when no page the range touches holds compiled code — the usual
    /// case, since almost every such write (a syscall filling a framebuffer, a
    /// copy, a file read) lands in data, not code.
    fn invalidate_range(&mut self, start: u32, len: usize) {
        if len == 0 {
            return;
        }
        let end = start.saturating_add(len as u32);
        let first_pg = (start >> CODE_PAGE_BITS) as usize;
        let last_pg = ((end - 1) >> CODE_PAGE_BITS) as usize;
        if !(first_pg..=last_pg).any(|p| self.code_pages.get(p).copied().unwrap_or(false)) {
            return;
        }

        let cur_gen = self.generation;
        // A block overlapping the range starts at most one block span before it.
        let lo = start.saturating_sub(MAX_BLOCK_LEN as u32 * 4);

        let mut pc = lo & !1;
        while pc < end {
            let idx = Self::slot_index(pc);
            let slot = &self.cache[idx];
            if slot.gen_tag == cur_gen && slot.pc == pc && slot.block.as_ref().is_some_and(|b| start < b.end_pc) {
                self.cache[idx] = Slot::default();
            }
            pc = pc.wrapping_add(2);
        }

        let mut pc = lo & !3;
        while pc < end {
            let idx = Self::slot_index(pc);
            let slot = &self.arm_cache[idx];
            if slot.gen_tag == cur_gen && slot.pc == pc && slot.block.as_ref().is_some_and(|b| start < b.end_pc) {
                self.arm_cache[idx] = Slot::default();
            }
            pc = pc.wrapping_add(4);
        }

        drop_spilled(&mut self.spilled, lo, end, start);
        drop_spilled(&mut self.arm_spilled, lo, end, start);
    }

    #[inline(always)]
    fn slot_index(pc: u32) -> usize {
        ((pc >> 1) & CACHE_MASK) as usize
    }

    /// Decode the block at `pc` into `FastOp`s. `None` if the first instruction
    /// is not fast-decodable (caller falls back).
    fn decode_block(&self, start: u32) -> Option<(alloc::vec::Vec<FastOp>, u32)> {
        let mut ops = alloc::vec::Vec::new();
        let mut pc = start;
        while ops.len() < MAX_BLOCK_LEN {
            let inst = self.mem.peek_u16(pc)?;
            match decode(inst, pc) {
                Some(Decoded::Straight(op)) => {
                    ops.push(op);
                    pc = pc.wrapping_add(2);
                }
                Some(Decoded::Terminator(op)) => {
                    ops.push(op);
                    pc = pc.wrapping_add(2);
                    // A conditional branch has a fall-through path, so keep
                    // decoding linearly (its target is linked inside the trace if
                    // in range). An unconditional branch has no fall-through.
                    if matches!(op, FastOp::Branch { .. }) {
                        break;
                    }
                }
                None => {
                    // The shared frontend declined it; try the JIT-only
                    // control-flow ops (push/pop, bx/blx, bl) before giving up.
                    match self.decode_cf(inst, pc) {
                        Some((op, len)) => {
                            ops.push(op);
                            pc = pc.wrapping_add(len);
                            if ends_trace(&op) {
                                break;
                            }
                        }
                        None => break,
                    }
                }
            }
        }
        if ops.is_empty() {
            return None;
        }
        Some((ops, pc))
    }

    /// Decode the control-flow Thumb ops the shared frontend declines, into their
    /// JIT-only `FastOp` variants, returning the op and its byte length (2, or 4
    /// for the 32-bit long branch). `None` if still not compilable, so the caller
    /// ends the trace and single-steps it in the interpreter.
    fn decode_cf(&self, inst: u16, pc: u32) -> Option<(FastOp, u32)> {
        let i = inst as u32;
        // BX/BLX register (HiRegBx op 3): H1 (bit 7) is the link bit, the source
        // register is (H2:Rs) = bit6<<3 | bits[5:3].
        if i & 0xff00 == 0x4700 {
            let link = i.get_bit(7) == 1;
            let rm = ((i.get_bit(6) * 8) + i.extract(3, 3)) as u8;
            return Some((FastOp::BranchExchange { link, rm }, 2));
        }
        // MOV PC, Rm (HiRegBx op 2 with destination PC): a computed branch that
        // stays in Thumb (target `rm & !1`, no interworking). Destination is PC
        // (H1=1, Rd=7); source rm = (H2:Rs). rm==PC is degenerate and left to the
        // interpreter. The shared frontend declines every crd==PC hi-reg form.
        if i & 0xff00 == 0x4600 {
            let rm = ((i.get_bit(6) * 8) + i.extract(3, 3)) as u8;
            let crd = ((i.get_bit(7) * 8) + i.extract(0, 3)) as u8;
            if crd == 15 && rm != 15 {
                return Some((FastOp::MovPc { rm, add: 0 }, 2));
            }
            return None;
        }
        // ADD PC, Rm (HiRegBx op 0 with destination PC): the same computed
        // branch, from the PC the instruction reads. A `switch` compiled to a
        // jump table enters it this way - 메이플스토리 Live runs one in its
        // frame loop, and it was most of the instructions the JIT gave back to
        // the interpreter.
        if i & 0xff00 == 0x4400 {
            let rm = ((i.get_bit(6) * 8) + i.extract(3, 3)) as u8;
            let crd = ((i.get_bit(7) * 8) + i.extract(0, 3)) as u8;
            if crd == 15 && rm != 15 {
                return Some((FastOp::MovPc { rm, add: pc.wrapping_add(4) }, 2));
            }
            return None;
        }
        // PUSH/POP.
        if i & 0xf600 == 0xb400 {
            return Some((
                FastOp::PushPop {
                    load: i.get_bit(11) == 1,
                    extra: i.get_bit(8) == 1,
                    rlist: i.extract(0, 8) as u8,
                },
                2,
            ));
        }
        // LDMIA/STMIA (BlockXfer).
        if i & 0xf000 == 0xc000 {
            return Some((
                FastOp::BlockXfer {
                    load: i.get_bit(11) == 1,
                    rb: i.extract(8, 3) as u8,
                    rlist: i.extract(0, 8) as u8,
                },
                2,
            ));
        }
        // Long branch (BL / BLX immediate). A 32-bit instruction: this is only
        // the prefix halfword; the suffix selects the form. The Thumb-2 wide-
        // branch (B.W) forms are left to the interpreter.
        if i & 0xf800 == 0xf000 {
            let inst2 = self.mem.peek_u16(pc.wrapping_add(2))? as u32;
            let offset_hi = i.extract(0, 11);
            let offset_lo = inst2.extract(0, 11);
            let base = pc.wrapping_add(4).wrapping_add((offset_hi << 12).sign_extend(23));
            let ret = pc.wrapping_add(4) | 1;
            if inst2 & 0xf800 == 0xf800 {
                // BL: stay in Thumb.
                let target = base.wrapping_add(offset_lo << 1);
                return Some((
                    FastOp::BranchLink {
                        exchange: false,
                        target,
                        ret,
                    },
                    4,
                ));
            } else if inst2 & 0xf801 == 0xe800 {
                // BLX: switch to ARM (target word-aligned, Thumb bit cleared).
                let target = base.wrapping_add(offset_lo << 1) & !3;
                return Some((FastOp::BranchLink { exchange: true, target, ret }, 4));
            }
            return None;
        }
        None
    }

    /// Ensure a compiled block for `pc` occupies its cache slot. Returns `false`
    /// if the instruction there cannot start a compiled block (caller falls
    /// back for one instruction).
    fn ensure_block(&mut self, pc: u32) -> bool {
        let idx = Self::slot_index(pc);
        if self.cache[idx].gen_tag == self.generation && self.cache[idx].pc == pc && self.cache[idx].block.is_some() {
            return true;
        }
        if let Some(block) = self.spilled.remove(&pc) {
            install(&mut self.cache[idx], &mut self.spilled, self.generation, pc, block);
            return true;
        }
        let Some((ops, end_pc)) = self.decode_block(pc) else {
            return false;
        };
        let Some((code, compiled_ops)) = backend::compile_block(&ops, pc) else {
            return false;
        };
        // `compiled_ops` may be shorter than `ops` if the compiler stopped early
        // at an op it declined; recompute the real end PC.
        let end_pc = if compiled_ops == ops.len() {
            end_pc
        } else {
            pc.wrapping_add(2 * compiled_ops as u32)
        };
        crate::BLOCK_COMPILES.fetch_add(1, ::core::sync::atomic::Ordering::Relaxed);
        self.code_pages[(pc >> CODE_PAGE_BITS) as usize] = true;
        install(
            &mut self.cache[idx],
            &mut self.spilled,
            self.generation,
            pc,
            CompiledBlock { code, end_pc },
        );
        true
    }

    /// Decode the ARM block at `start` into `ArmOp`s. `None` if the first
    /// instruction is not compilable (caller falls back). ARM instructions are a
    /// fixed 4 bytes, and the trace ends after the first terminator.
    fn decode_arm_block(&self, start: u32) -> Option<(alloc::vec::Vec<ArmOp>, u32)> {
        let mut ops = alloc::vec::Vec::new();
        let mut pc = start;
        while ops.len() < MAX_BLOCK_LEN {
            let inst = self.mem.load_u32(pc)?;
            match decode_arm(inst, pc) {
                Some(op) => {
                    ops.push(op);
                    pc = pc.wrapping_add(4);
                    if arm_ends_trace(&op) {
                        break;
                    }
                }
                None => break,
            }
        }
        if ops.is_empty() {
            return None;
        }
        Some((ops, pc))
    }

    /// Ensure a compiled ARM block for `pc` occupies its cache slot. `false` if
    /// the instruction there cannot start a compiled ARM block.
    fn ensure_arm_block(&mut self, pc: u32) -> bool {
        let idx = Self::slot_index(pc);
        if self.arm_cache[idx].gen_tag == self.generation && self.arm_cache[idx].pc == pc && self.arm_cache[idx].block.is_some() {
            return true;
        }
        if let Some(block) = self.arm_spilled.remove(&pc) {
            install(&mut self.arm_cache[idx], &mut self.arm_spilled, self.generation, pc, block);
            return true;
        }
        let Some((ops, end_pc)) = self.decode_arm_block(pc) else {
            return false;
        };
        let Some((code, compiled_ops)) = backend::compile_arm_block(&ops, pc) else {
            return false;
        };
        let end_pc = if compiled_ops == ops.len() {
            end_pc
        } else {
            pc.wrapping_add(4 * compiled_ops as u32)
        };
        crate::BLOCK_COMPILES.fetch_add(1, ::core::sync::atomic::Ordering::Relaxed);
        self.code_pages[(pc >> CODE_PAGE_BITS) as usize] = true;
        install(
            &mut self.arm_cache[idx],
            &mut self.arm_spilled,
            self.generation,
            pc,
            CompiledBlock { code, end_pc },
        );
        true
    }

    /// Copy the flat working registers into the interpreter CPU. In the
    /// User/System bank this is a slice copy (r0..r15 at raw[0..16], CPSR at
    /// raw[16]); other banks use the per-register path. Fast because it runs on
    /// every interpreter fallback.
    fn store_back(&mut self, mode: Mode) {
        if self.cpu.cur_bank() == 0 {
            let dst = self.cpu.raw_regs_mut();
            dst[0..16].copy_from_slice(&self.ctx.regs);
            dst[16] = self.ctx.cpsr;
        } else {
            self.cpu.reg_set(mode, reg::CPSR, self.ctx.cpsr);
            for i in 0..16 {
                self.cpu.reg_set(mode, i as u8, self.ctx.regs[i]);
            }
        }
    }

    fn load_regs(&mut self, mode: Mode) {
        if self.cpu.cur_bank() == 0 {
            let src = self.cpu.raw_regs();
            self.ctx.regs.copy_from_slice(&src[0..16]);
            self.ctx.cpsr = src[16];
        } else {
            for i in 0..16 {
                self.ctx.regs[i] = self.cpu.reg_get(mode, i as u8);
            }
            self.ctx.cpsr = self.cpu.reg_get(mode, reg::CPSR);
        }
    }

    /// Answers an intrinsic `svc` from the registers its stub was entered with,
    /// the way the platform's handler for it would, and says whether it did. A
    /// copy takes `r0` as the destination, `r1` as the source or the fill byte
    /// and `r2` as the length; the rest read and answer in `r0` - see
    /// [`SvcIntrinsic`]. One that would read what is not mapped is declined, for
    /// the handler to report.
    ///
    /// The copy goes a chunk at a time through the same size of buffer as
    /// [`crate::stdlib::mem_copy`], so a `memcpy` over ranges that overlap
    /// comes out exactly as it does there. A range that is not wholly mapped is
    /// left alone, for the handler to report the way it always has; checking
    /// before writing anything means a declined call has not half happened.
    fn run_intrinsic(&mut self, kind: SvcIntrinsic) -> bool {
        if matches!(kind, SvcIntrinsic::SpriteRle | SvcIntrinsic::SpriteRleClipped) {
            return self.run_sprite_blit(kind);
        }

        let [dst, source, len] = [self.ctx.regs[0], self.ctx.regs[1], self.ctx.regs[2]];

        // A word wherever it is, aligned or not, or `None` where nothing is
        // mapped.
        let word = |mem: &EmulatedMemory, address: u32| {
            let mut bytes = [0u8; 4];
            mem.read_range(address, 4, &mut bytes).ok().map(|_| u32::from_le_bytes(bytes))
        };

        // The ones that only read, and answer in r0.
        let answer = match kind {
            SvcIntrinsic::Field { offset, if_null } => Some(if dst == 0 {
                Some(if_null)
            } else {
                word(&self.mem, dst.wrapping_add(offset))
            }),
            SvcIntrinsic::Constant(value) => Some(Some(value)),
            SvcIntrinsic::Identity => Some(Some(dst)),
            SvcIntrinsic::ImageSize { width, height } => Some(match (dst, source) {
                (0, _) => Some(0),
                (_, 4) => word(&self.mem, dst.wrapping_add(width)),
                (_, 5) => word(&self.mem, dst.wrapping_add(height)),
                _ => None,
            }),
            SvcIntrinsic::Rgb565 => {
                let pixel = (((dst as u8 as u32) >> 3) << 11) | (((source as u8 as u32) >> 2) << 5) | ((len as u8 as u32) >> 3);
                Some(Some(pixel))
            }
            SvcIntrinsic::Rgb565Unpack => {
                let pointers = [source, len, self.ctx.regs[3]];
                if !pointers.iter().all(|&at| at.checked_add(4).is_some() && self.mem.is_mapped(at, 4)) {
                    return false;
                }

                let raw = dst & 0xffff;
                let components = [((raw >> 11) & 0x1f, 31), ((raw >> 5) & 0x3f, 63), (raw & 0x1f, 31)];
                for (&at, (value, max)) in pointers.iter().zip(components) {
                    let _ = self.mem.write_range(at, &((value * 255 + max / 2) / max).to_le_bytes());
                    self.invalidate_range(at, 4);
                }

                Some(Some(dst))
            }
            SvcIntrinsic::FramebufferPointer { screen_at, rows_at, if_null } => Some(if dst == 0 {
                Some(if_null)
            } else {
                // The framebuffer's own fields have to be there; the two
                // globals read as zero when they are not, as the handler reads
                // them.
                word(&self.mem, dst.wrapping_add(0x10))
                    .zip(word(&self.mem, dst.wrapping_add(8)))
                    .map(|(buf, bpl)| {
                        let lead = if word(&self.mem, screen_at).unwrap_or(0) == dst {
                            word(&self.mem, rows_at).unwrap_or(0).wrapping_mul(bpl)
                        } else {
                            0
                        };
                        buf.wrapping_sub(lead)
                    })
            }),
            _ => None,
        };
        if let Some(answer) = answer {
            let Some(value) = answer else {
                return false;
            };
            self.ctx.regs[0] = value;
            crate::INTRINSIC_CALLS.fetch_add(1, ::core::sync::atomic::Ordering::Relaxed);

            return true;
        }

        if len == 0 {
            return true;
        }

        let mapped = |mem: &EmulatedMemory, address: u32| address.checked_add(len).is_some() && mem.is_mapped(address, len as usize);
        if !mapped(&self.mem, dst) || (kind != SvcIntrinsic::Set && !mapped(&self.mem, source)) {
            return false;
        }

        match kind {
            // Mapped, as checked above, so this cannot fail.
            SvcIntrinsic::Set => {
                let _ = self.mem.fill_range(dst, len as usize, source as u8);
            }
            _ => {
                // Only `memmove` with the destination inside the source runs
                // from the back, as `crate::stdlib::mem_move` does.
                let backwards = kind == SvcIntrinsic::Move && dst > source && dst - source < len;
                let buf = &mut self.copy_buffer[..];
                let chunk_size = buf.len();
                let mut done = 0;
                while done < len {
                    let chunk = ((len - done) as usize).min(chunk_size);
                    let offset = if backwards { len - done - chunk as u32 } else { done };
                    let _ = self.mem.read_range(source + offset, chunk, &mut buf[..chunk]);
                    let _ = self.mem.write_range(dst + offset, &buf[..chunk]);
                    done += chunk as u32;
                }
            }
        }

        // A write over compiled code drops it, as any host-side write does.
        self.invalidate_range(dst, len as usize);
        crate::INTRINSIC_CALLS.fetch_add(1, ::core::sync::atomic::Ordering::Relaxed);

        true
    }

    /// A sprite blit drawn straight into guest memory. One that would touch
    /// what is not mapped is declined, for the handler to draw again and
    /// report; the pixels drawn before that are the ones it draws first.
    fn run_sprite_blit(&mut self, kind: SvcIntrinsic) -> bool {
        let regs = [self.ctx.regs[0], self.ctx.regs[1], self.ctx.regs[2], self.ctx.regs[3]];
        let sp = self.ctx.regs[13];
        let mem = &self.mem;
        let Some(blit) = crate::sprite_blit::Blit::from_entry(kind, regs, |offset| mem.load_u32(sp.wrapping_add(offset)).filter(|_| sp & 3 == 0))
        else {
            return false;
        };

        let Ok((low, high)) = blit.run(&mut *self.mem) else {
            return false;
        };

        // A write over compiled code drops it, as any host-side write does.
        self.invalidate_range(low, (high - low) as usize);
        crate::INTRINSIC_CALLS.fetch_add(1, ::core::sync::atomic::Ordering::Relaxed);

        true
    }

    fn read_svc_result(&mut self) -> Result<EngineRunResult> {
        let lr = self.cpu.reg_get(Mode::Supervisor, reg::LR);
        let spsr = self.cpu.reg_get(Mode::Supervisor, reg::SPSR);
        let svc_address = lr.checked_sub(2).ok_or(WieError::InvalidMemoryAccess(lr))?;
        let mut svc_bytes = [0u8; 2];
        self.mem.read_range(svc_address, 2, &mut svc_bytes)?;
        let instruction = u16::from_le_bytes(svc_bytes);
        if instruction & 0xff00 != 0xdf00 {
            return Err(WieError::FatalError(format!("Invalid Thumb SVC instruction {instruction:#06x}")));
        }
        Ok(EngineRunResult::Svc {
            category: instruction as u32 & 0xff,
            lr,
            spsr,
        })
    }
}

impl ArmEngine for JitEngine {
    fn run(&mut self, end: u32, count: u32) -> Result<EngineRunResult> {
        struct Batch(u64);
        impl Drop for Batch {
            fn drop(&mut self) {
                crate::EXECUTED_INSTRUCTIONS.fetch_add(self.0, ::core::sync::atomic::Ordering::Relaxed);
            }
        }
        let mut batch = Batch(0);
        let mut budget = count as u64;

        let mut mode = self.cpu.mode();
        self.load_regs(mode);

        // Point the context at this engine's memory / SMC flags for the run.
        self.ctx.mem = &mut *self.mem as *mut EmulatedMemory;
        self.ctx.code_pages = self.code_pages.as_ptr();
        self.ctx.pages = self.mem.pages_base();

        let result = loop {
            let pc = self.ctx.regs[15];

            if pc == 0x08 && (self.ctx.cpsr & 0x1f) == 0x13 {
                self.store_back(mode);
                return self.read_svc_result();
            }
            if pc < 0x1000 {
                break Err(WieError::InvalidMemoryAccess(pc));
            }
            if pc == end {
                break Ok(EngineRunResult::End);
            }
            if budget == 0 {
                break Ok(EngineRunResult::CountExhausted);
            }

            // A bounded instruction trace, when something has armed one. A
            // compiled block runs a whole run of instructions as native code and
            // cannot report the ones inside it, so an armed probe takes the
            // interpreter instead - one instruction per turn of this loop, which
            // is what the trace needs. It is off unless armed, which is a
            // relaxed load of a static.
            // The probe needs to see one instruction at a time, and a compiled
            // block runs a whole run of them without passing through anything
            // that could report on them - neither the branches it took nor the
            // writes it made. So while it is watching anything, this declines
            // its blocks and interprets.
            let mut interpret = wie_backend::probe::is_armed();
            if interpret {
                wie_backend::probe::observe(pc);
            } else if wie_backend::probe::is_watching() {
                wie_backend::probe::reached_with(pc, &self.ctx.regs);
                interpret = wie_backend::probe::is_armed();
            }

            if wie_backend::probe::is_write_watching() {
                // So a watched write can name the instruction that made it.
                wie_backend::probe::at(pc);
                interpret = true;
            }

            let thumb = self.ctx.cpsr & (1 << 5) != 0;

            if !thumb {
                // ARM state. Prefer a compiled ARM block; when the instruction
                // here is not compilable, run the interpreter until it reaches one
                // (or Thumb, or a stop), syncing once around that batch instead of
                // per instruction.
                let arm_jit = !interpret && self.ensure_arm_block(pc);
                let end_in_block = arm_jit && {
                    let b = self.arm_cache[Self::slot_index(pc)].block.as_ref().unwrap();
                    end > pc && end < b.end_pc
                };

                if arm_jit && !end_in_block {
                    crate::PC_SAMPLES[(pc >> 16) as usize].fetch_add(1, ::core::sync::atomic::Ordering::Relaxed);
                    self.ctx.faulted = 0;
                    self.ctx.smc = 0;
                    self.ctx.smc_n = 0;
                    let start_budget = budget.min(i32::MAX as u64) as i32;
                    self.ctx.budget = start_budget;
                    let reason = {
                        let block = self.arm_cache[Self::slot_index(pc)].block.as_ref().unwrap();
                        backend::run_block(&block.code, &mut self.ctx)
                    };
                    let retired = (start_budget - self.ctx.budget).max(0) as u64;
                    batch.0 += retired;
                    budget = budget.saturating_sub(retired);
                    match reason {
                        exit::CONTINUE => {}
                        exit::FAULT => break Err(WieError::InvalidMemoryAccess(self.ctx.fault_addr)),
                        exit::SMC => self.handle_smc(),
                        other => break Err(WieError::FatalError(format!("bad JIT exit {other}"))),
                    }
                    continue;
                }

                // Interpreter path for uncompiled ARM (or an `end` inside the
                // compiled block). `yield_to_jit` is off in the end-in-block case
                // so a single step makes progress instead of bouncing back to the
                // JIT it just declined.
                let yield_to_jit = !end_in_block && !interpret;
                self.store_back(mode);
                let outcome: Option<Result<EngineRunResult>> = loop {
                    let apc = self.cpu.reg_get(Mode::User, reg::PC);
                    let acpsr = self.cpu.reg_get(Mode::User, reg::CPSR);
                    if apc == 0x08 && (acpsr & 0x1f) == 0x13 {
                        return self.read_svc_result();
                    }
                    if apc < 0x1000 {
                        break Some(Err(WieError::InvalidMemoryAccess(apc)));
                    }
                    if apc == end {
                        break Some(Ok(EngineRunResult::End));
                    }
                    if budget == 0 {
                        break Some(Ok(EngineRunResult::CountExhausted));
                    }
                    if acpsr & (1 << 5) != 0 {
                        break None; // back in Thumb; resume the JIT
                    }
                    if yield_to_jit && self.mem.load_u32(apc).is_some_and(|w| decode_arm(w, apc).is_some()) {
                        break None; // a compilable ARM op starts here; let the JIT take it
                    }
                    if let Some(word) = self.mem.load_u32(apc) {
                        self.arm_decline_hist[arm_decline_category(word)] += 1;
                    }
                    self.record_fallback(ARM_MODE);
                    let mut wrapper = self.mem.as_arm32cpu_memory();
                    let ok = self.cpu.step(&mut wrapper);
                    let mem_err = wrapper.memory_error();
                    batch.0 += 1;
                    budget = budget.saturating_sub(1);
                    if !ok {
                        let mut bytes = [0u8; 4];
                        let _ = self.mem.read_range(apc, 4, &mut bytes);
                        let opcode = u32::from_le_bytes(bytes);
                        break Some(Err(WieError::FatalError(format!(
                            "Undefined instruction at {apc:#x}: opcode {opcode:#010x}"
                        ))));
                    }
                    if let Some(addr) = mem_err {
                        break Some(Err(WieError::InvalidMemoryAccess(addr)));
                    }
                    if !yield_to_jit {
                        // Single-step mode: stop after exactly one instruction.
                        break None;
                    }
                };
                mode = self.cpu.mode();
                self.load_regs(mode);
                match outcome {
                    Some(r) => break r,
                    None => continue,
                }
            }

            // `end` mid-block: fall back to single-stepping so we stop exactly at
            // it. In normal control flow `end` is a return sentinel reached only
            // at block starts, so this is the rare path.
            let can_jit = !interpret && thumb && self.ensure_block(pc) && {
                let b = self.cache[Self::slot_index(pc)].block.as_ref().unwrap();
                !(end > pc && end < b.end_pc)
            };

            if can_jit {
                crate::PC_SAMPLES[(pc >> 16) as usize].fetch_add(1, ::core::sync::atomic::Ordering::Relaxed);
                self.ctx.faulted = 0;
                self.ctx.smc = 0;
                self.ctx.smc_n = 0;
                // The compiled trace decrements `budget` per basic block and
                // yields when it reaches zero, so the delta is the retired count.
                let start_budget = budget.min(i32::MAX as u64) as i32;
                self.ctx.budget = start_budget;
                let reason = {
                    let block = self.cache[Self::slot_index(pc)].block.as_ref().unwrap();
                    backend::run_block(&block.code, &mut self.ctx)
                };
                let retired = (start_budget - self.ctx.budget).max(0) as u64;
                batch.0 += retired;
                budget = budget.saturating_sub(retired);
                match reason {
                    exit::CONTINUE => {}
                    exit::FAULT => break Err(WieError::InvalidMemoryAccess(self.ctx.fault_addr)),
                    exit::SMC => self.handle_smc(),
                    other => break Err(WieError::FatalError(format!("bad JIT exit {other}"))),
                }
            } else {
                // A Thumb `SVC` is the platform-call trampoline the game hits on
                // every syscall — by far the hottest fallback. Rather than enter
                // the interpreter for it (which takes the exception, switching to
                // the supervisor bank and forcing a slow banked re-sync both in
                // and back out, plus an extra loop iteration to notice PC==0x08),
                // produce the supervisor result directly. The only architectural
                // effect the async handler consumes is {category, return address,
                // saved CPSR}; `run_function` overwrites PC/CPSR from those before
                // resuming, and `store_back` keeps r0..r14 (the call arguments)
                // synced via the fast slice copy. This is exactly what the
                // interpreter path yields, minus the round-trip.
                if let Some(hw) = self.mem.load_u16(pc)
                    && hw & 0xff00 == 0xdf00
                {
                    // A call this engine answers itself carries on at the stub's
                    // `bx lr`, without leaving `run`.
                    if let Some(&kind) = self.intrinsics.get(&pc)
                        && self.run_intrinsic(kind)
                    {
                        self.ctx.regs[15] = pc.wrapping_add(2);
                        batch.0 += 1;
                        budget = budget.saturating_sub(1);
                        continue;
                    }

                    self.store_back(mode);
                    return Ok(EngineRunResult::Svc {
                        category: (hw & 0xff) as u32,
                        lr: pc.wrapping_add(2),
                        spsr: self.ctx.cpsr,
                    });
                }

                // Fallback: one interpreter step on the real CPU.
                self.note_fallback(pc);
                self.store_back(mode);
                let mut wrapper = self.mem.as_arm32cpu_memory();
                let ok = self.cpu.step(&mut wrapper);
                let mem_err = wrapper.memory_error();
                mode = self.cpu.mode();
                self.load_regs(mode);
                if !ok {
                    let mut bytes = [0u8; 4];
                    let _ = self.mem.read_range(pc, 4, &mut bytes);
                    let opcode = u32::from_le_bytes(bytes);
                    break Err(WieError::FatalError(format!("Undefined instruction at {pc:#x}: opcode {opcode:#010x}")));
                }
                batch.0 += 1;
                budget = budget.saturating_sub(1);
                if let Some(addr) = mem_err {
                    break Err(WieError::InvalidMemoryAccess(addr));
                }
            }
        };

        self.store_back(mode);
        result
    }

    fn reg_write(&mut self, r: ArmRegister, value: u32) {
        if r == ArmRegister::PC && value % 2 == 1 {
            self.cpu.reg_set(Mode::User, r.into_armv4t(), value - 1);
            let cpsr = self.cpu.reg_get(Mode::User, reg::CPSR);
            self.cpu.reg_set(Mode::User, reg::CPSR, cpsr | (1 << 5));
            return;
        }
        self.cpu.reg_set(Mode::User, r.into_armv4t(), value);
    }

    fn reg_read(&self, r: ArmRegister) -> u32 {
        self.cpu.reg_get(Mode::User, r.into_armv4t())
    }

    fn mem_map(&mut self, address: u32, size: usize, _permission: MemoryPermission) {
        self.mem.map(address, size);
        self.flush_blocks();
    }

    fn mem_write(&mut self, address: u32, data: &[u8]) -> Result<()> {
        self.mem.write_range(address, data)?;
        // A host-side write (loader, or a syscall handler filling guest memory)
        // only needs to drop blocks it actually overwrites. Flushing everything
        // here made every memory-writing syscall recompile the whole cache.
        self.invalidate_range(address, data.len());
        Ok(())
    }

    fn mem_read(&mut self, address: u32, size: usize, result: &mut [u8]) -> Result<usize> {
        self.mem.read_range(address, size, result)
    }

    fn is_mapped(&self, address: u32, size: usize) -> bool {
        self.mem.is_mapped(address, size)
    }

    fn set_svc_intrinsic(&mut self, svc_address: u32, kind: SvcIntrinsic) {
        self.intrinsics.insert(svc_address, kind);
    }
}

// ---------------------------------------------------------------------------
// Memory helpers called from compiled code. All take the context pointer so a
// fault or SMC hit can be recorded. They mirror `engine::fast::Ctx`'s accessors
// (alignment, fault addresses) exactly so the JIT and interpreter agree.
// ---------------------------------------------------------------------------

/// Evaluate an ARM condition code against CPSR, reusing the interpreter's exact
/// logic so compiled conditional branches match bit-for-bit.
// The AArch64 backend tests conditions with the host's own flags.
/// Defines a function compiled code calls, in the convention the code
/// generators emit their calls in: System V on x86-64 - which on Windows is not
/// the platform's own, so it has to be named - and the platform's on AArch64.
#[cfg(target_arch = "x86_64")]
macro_rules! jit_extern {
    ($(#[$meta:meta])* $vis:vis unsafe fn $($rest:tt)*) => {
        $(#[$meta])* $vis unsafe extern "sysv64" fn $($rest)*
    };
    ($(#[$meta:meta])* $vis:vis fn $($rest:tt)*) => {
        $(#[$meta])* $vis extern "sysv64" fn $($rest)*
    };
}

#[cfg(not(target_arch = "x86_64"))]
macro_rules! jit_extern {
    ($(#[$meta:meta])* $vis:vis unsafe fn $($rest:tt)*) => {
        $(#[$meta])* $vis unsafe extern "C" fn $($rest)*
    };
    ($(#[$meta:meta])* $vis:vis fn $($rest:tt)*) => {
        $(#[$meta])* $vis extern "C" fn $($rest)*
    };
}

jit_extern! {
#[cfg_attr(not(all(feature = "jit", target_arch = "x86_64")), allow(dead_code))]
pub(crate) fn jit_cond_met(cond: u32, cpsr: u32) -> u32 {
    arm32_cpu::util::arm::cond_met(cond, cpsr) as u32
}
}

jit_extern! {
/// Barrel-shifter for ARM operand2 / load-store register offset. `reg_shift` is
/// the ARM `r` bit (1 = shift amount from a register, 0 = immediate); `amount` is
/// the resolved shift amount (immediate, or `rs & 0xff`). Reuses the
/// interpreter's `arg_shift`/`arg_shift0` so the shifted value and its carry-out
/// match bit-for-bit. Returns the value in the low 32 bits, carry in bit 32.
pub(crate) fn jit_arm_shift(val: u32, shift_type: u32, amount: u32, reg_shift: u32, c_in: u32) -> u64 {
    use arm32_cpu::util::arm::{arg_shift, arg_shift0};
    let (v, carry) = if reg_shift == 0 && amount == 0 {
        arg_shift0(val, shift_type, c_in)
    } else if amount != 0 {
        arg_shift(val, amount, shift_type)
    } else {
        (val, c_in)
    };
    (v as u64) | ((carry as u64) << 32)
}
}

jit_extern! {
/// Register-amount shift for the Thumb ALU LSL/LSR/ASR/ROR-by-register ops
/// (`AluOp` 0x2/0x3/0x4/0x7). Mirrors `engine::fast`'s `exec_straight` exactly: a
/// zero shift (low 8 bits of the amount register) leaves the value and carry
/// untouched, otherwise the interpreter's own `arg_shift` applies. Returns the
/// result in the low 32 bits and the new carry (0/1) in bit 32, so a single
/// return register carries both.
pub(crate) fn jit_alu_shift(val: u32, amount: u32, shift_type: u32, c_in: u32) -> u64 {
    let shift = amount & 0xff;
    let (res, new_c) = if shift == 0 {
        (val, c_in)
    } else {
        arm32_cpu::util::arm::arg_shift(val, shift, shift_type)
    };
    (res as u64) | ((new_c as u64) << 32)
}
}

jit_extern! {
/// MUL / MLA, and the long forms UMULL / SMULL / UMLAL / SMLAL.
///
/// The whole word is handed over and decoded here, because what this has to
/// reproduce is the interpreter's own arm - the two forms differ in their
/// flags in a way that is easy to get subtly wrong. `Multiply` keeps V and
/// clears C; `MulLong` clears both, takes Z from all sixty four bits and N
/// from the top of the high word.
///
/// Compiled code reaches this instead of leaving the trace for one interpreted
/// step. A 데빌메이크라이 capture put 99.9% of every JIT fallback on these
/// two - 261,864 of 262,144 - because a title doing fixed point arithmetic
/// multiplies constantly.
///
/// The decode refuses r15 in any field ([`arm_frontend::ArmOp::Multiply`]), so
/// nothing here reads or writes the PC.
///
/// SAFETY: `ctx` points at a live `JitCtx` (guaranteed by `run`).
pub(crate) unsafe fn jit_arm_multiply(ctx: *mut JitCtx, inst: u32) {
    use arm32_cpu::util::arm::build_flags;

    let ctx = unsafe { &mut *ctx };
    let reg = |r: u32| ctx.regs[(r & 15) as usize];
    let bits = |off: u32, len: u32| (inst >> off) & ((1 << len) - 1);
    let bit = |off: u32| (inst >> off) & 1;

    let s = bit(20);
    let rs = reg(bits(8, 4));
    let rm = reg(bits(0, 4));

    // Bit 23 separates the long forms from MUL/MLA.
    if bit(23) == 0 {
        let accumulate = bit(21);
        let rd = bits(16, 4) as usize;
        let rn = reg(bits(12, 4));

        let res = rm.wrapping_mul(rs).wrapping_add(if accumulate == 0 { 0 } else { rn });
        ctx.regs[rd] = res;

        if s == 1 {
            let v = (ctx.cpsr >> 28) & 1;
            let flags = build_flags(v, 0, (res == 0) as u32, res >> 31);
            ctx.cpsr = (ctx.cpsr & !(0xf << 28)) | (flags << 28);
        }

        return;
    }

    let unsigned = bit(22);
    let accumulate = bit(21);
    let rdhi = bits(16, 4) as usize;
    let rdlo = bits(12, 4) as usize;
    let carried = (u64::from(ctx.regs[rdhi]) << 32) | u64::from(ctx.regs[rdlo]);

    let res: u64 = if unsigned == 0 {
        let prod = u64::from(rs) * u64::from(rm);
        prod.wrapping_add(if accumulate == 0 { 0 } else { carried })
    } else {
        let prod = i64::from(rs as i32) * i64::from(rm as i32);
        prod.wrapping_add(if accumulate == 0 { 0 } else { carried as i64 }) as u64
    };

    let hi = (res >> 32) as u32;
    ctx.regs[rdhi] = hi;
    ctx.regs[rdlo] = res as u32;

    if s == 1 {
        let flags = build_flags(0, 0, (res == 0) as u32, hi >> 31);
        ctx.cpsr = (ctx.cpsr & !(0xf << 28)) | (flags << 28);
    }
}
}

jit_extern! {
/// SAFETY: `ctx` points at a live `JitCtx` whose `mem`/`code_pages` are valid for
/// the duration of the call (guaranteed by `run`).
pub(crate) unsafe fn jit_load8(ctx: *mut JitCtx, addr: u32) -> u32 {
    let ctx = unsafe { &mut *ctx };
    let mem = unsafe { &*ctx.mem };
    match mem.load_u8(addr) {
        Some(v) => v as u32,
        None => {
            ctx.faulted = 1;
            ctx.fault_addr = addr;
            0
        }
    }
}
}

jit_extern! {
pub(crate) unsafe fn jit_load16(ctx: *mut JitCtx, addr: u32) -> u32 {
    let ctx = unsafe { &mut *ctx };
    let mem = unsafe { &*ctx.mem };
    match mem.load_u16(addr) {
        Some(v) => v as u32,
        None => {
            ctx.faulted = 1;
            ctx.fault_addr = addr;
            0
        }
    }
}
}

jit_extern! {
pub(crate) unsafe fn jit_load32(ctx: *mut JitCtx, addr: u32) -> u32 {
    let ctx = unsafe { &mut *ctx };
    let mem = unsafe { &*ctx.mem };
    let a = addr & !3;
    match mem.load_u32(a) {
        Some(v) => {
            if a == addr {
                v
            } else {
                v.rotate_right((addr & 3) * 8)
            }
        }
        None => {
            ctx.faulted = 1;
            ctx.fault_addr = a;
            0
        }
    }
}
}

#[inline(always)]
unsafe fn note_store(ctx: &mut JitCtx, addr: u32) {
    // Flag a store into a page that holds compiled blocks. It only *might* be
    // self-modifying code: the page also holds data, so the dispatcher confirms
    // by checking whether `addr` actually falls in a compiled block's byte range.
    // Record the address for that precise check. Two distinct flagged addresses
    // in one run (`smc == 2`) leave the exact culprit ambiguous, so the
    // dispatcher then flushes everything.
    if !ctx.code_pages.is_null() {
        let page = (addr >> CODE_PAGE_BITS) as usize;
        if unsafe { *ctx.code_pages.add(page) } {
            ctx.smc = 1;
            let n = ctx.smc_n as usize;
            if n < SMC_ADDR_MAX {
                ctx.smc_addrs[n] = addr;
            }
            // Saturates past the buffer; the dispatcher reads `smc_n > MAX` as
            // "overflowed, flush everything" (a store op wider than 16 words,
            // which the ARM/Thumb encodings cannot produce, so never in practice).
            ctx.smc_n += 1;
        }
    }
}

jit_extern! {
pub(crate) unsafe fn jit_store8(ctx: *mut JitCtx, addr: u32, val: u32) {
    let ctx = unsafe { &mut *ctx };
    let mem = unsafe { &mut *ctx.mem };
    if mem.store_u8(addr, val as u8).is_none() {
        ctx.faulted = 1;
        ctx.fault_addr = addr;
    } else {
        unsafe { note_store(ctx, addr) };
    }
}
}

jit_extern! {
pub(crate) unsafe fn jit_store16(ctx: *mut JitCtx, addr: u32, val: u32) {
    let ctx = unsafe { &mut *ctx };
    let mem = unsafe { &mut *ctx.mem };
    if mem.store_u16(addr, val as u16).is_none() {
        ctx.faulted = 1;
        ctx.fault_addr = addr;
    } else {
        unsafe { note_store(ctx, addr) };
    }
}
}

jit_extern! {
pub(crate) unsafe fn jit_store32(ctx: *mut JitCtx, addr: u32, val: u32) {
    let ctx = unsafe { &mut *ctx };
    let mem = unsafe { &mut *ctx.mem };
    let a = addr & !3;
    if mem.store_u32(a, val).is_none() {
        ctx.faulted = 1;
        ctx.fault_addr = a;
    } else {
        unsafe { note_store(ctx, a) };
    }
}
}

#[cfg(test)]
mod tests {
    extern crate std;

    use alloc::vec;
    use alloc::vec::Vec;

    use super::super::fast::{Decoded, decode};
    use super::JitEngine;
    use crate::engine::{Arm32CpuEngine, ArmEngine, ArmRegister, EngineRunResult, MemoryPermission, SvcIntrinsic};

    const CODE: u32 = 0x1000;
    const DATA: u32 = 0x0010_0000;
    const DATA_SIZE: usize = 0x0010_0000;

    fn reg_of(i: usize) -> ArmRegister {
        use ArmRegister::*;
        [R0, R1, R2, R3, R4, R5, R6, R7, R8, SB, SL, FP, IP, SP, LR, PC][i]
    }

    #[derive(PartialEq, Eq, Debug)]
    enum Outcome {
        End,
        CountExhausted,
        Svc(u32),
        Fault(u32),
        Fatal,
    }

    fn outcome(r: super::Result<EngineRunResult>) -> Outcome {
        match r {
            Ok(EngineRunResult::End) => Outcome::End,
            Ok(EngineRunResult::CountExhausted) => Outcome::CountExhausted,
            Ok(EngineRunResult::Svc { category, .. }) => Outcome::Svc(category),
            Err(wie_util::WieError::InvalidMemoryAccess(a)) => Outcome::Fault(a),
            Err(_) => Outcome::Fatal,
        }
    }

    fn setup<E: ArmEngine>(mut e: E, code: &[u8], regs: &[u32; 15]) -> E {
        e.mem_map(0, 0x10000, MemoryPermission::ReadExecute);
        e.mem_map(DATA, DATA_SIZE, MemoryPermission::ReadWrite);
        e.mem_write(CODE, code).unwrap();
        for (i, &v) in regs.iter().enumerate() {
            e.reg_write(reg_of(i), v);
        }
        e.reg_write(ArmRegister::PC, CODE | 1);
        e
    }

    fn snapshot<E: ArmEngine>(e: &E) -> [u32; 17] {
        let mut s = [0u32; 17];
        for (i, slot) in s.iter_mut().enumerate().take(16) {
            *slot = e.reg_read(reg_of(i));
        }
        s[16] = e.reg_read(ArmRegister::Cpsr);
        s
    }

    fn drive<E: ArmEngine>(mut e: E, end: u32, count: u32) -> (Outcome, [u32; 17], Vec<u8>) {
        let out = loop {
            match e.run(end, count) {
                Ok(EngineRunResult::CountExhausted) => continue,
                other => break outcome(other),
            }
        };
        let regs = snapshot(&e);
        let mut mem = vec![0u8; DATA_SIZE];
        e.mem_read(DATA, DATA_SIZE, &mut mem).unwrap();
        (out, regs, mem)
    }

    fn assert_same(code: &[u8], regs: &[u32; 15], end: u32) {
        let (jo, jr, jm) = drive(setup(JitEngine::new(), code, regs), end, 37);
        let (so, sr, sm) = drive(setup(Arm32CpuEngine::new(), code, regs), end, 37);
        assert_eq!(so, jo, "outcome differs (interp {so:?} vs jit {jo:?})");
        if sr != jr {
            for i in 0..17 {
                if sr[i] != jr[i] {
                    panic!("reg[{i}] differs: interp {:#010x} vs jit {:#010x}", sr[i], jr[i]);
                }
            }
        }
        assert!(sm == jm, "data memory differs between engines");
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn u16(&mut self) -> u16 {
            self.next() as u16
        }
        fn u32(&mut self) -> u32 {
            self.next() as u32
        }
    }

    #[test]
    #[ignore = "debug helper"]
    fn jit_debug_find_bug() {
        const OPS: usize = 40;
        for seed in 1..=2000u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let mut code = Vec::with_capacity(OPS * 2);
            while code.len() < OPS * 2 {
                let w = rng.u16();
                let pc = CODE + code.len() as u32;
                if let Some(Decoded::Straight(_)) = decode(w, pc) {
                    code.extend_from_slice(&w.to_le_bytes());
                }
            }
            let mut regs = [0u32; 15];
            for (i, r) in regs.iter_mut().enumerate().take(13) {
                *r = match rng.u32() & 3 {
                    0 => DATA + (rng.u32() & 0x3ff) * 4 + (i as u32) * 4,
                    1 => rng.u32() & 0xff,
                    2 => DATA + 0xfff8 + (rng.u32() & 0xf),
                    _ => rng.u32(),
                };
            }
            regs[13] = DATA + 0x8000;
            for k in 1..=OPS {
                let end = CODE + (k as u32) * 2;
                let (jo, jr, _) = drive(setup(JitEngine::new(), &code, &regs), end, 1_000_000);
                let (so, sr, _) = drive(setup(Arm32CpuEngine::new(), &code, &regs), end, 1_000_000);
                if jo != so || jr != sr {
                    let w = u16::from_le_bytes([code[(k - 1) * 2], code[(k - 1) * 2 + 1]]);
                    std::eprintln!("seed {seed}: diverges at op #{} word {w:#06x}; outcome interp {so:?} jit {jo:?}", k - 1);
                    for i in 0..17 {
                        if jr[i] != sr[i] {
                            std::eprintln!("  reg[{i}] interp {:#010x} jit {:#010x}", sr[i], jr[i]);
                        }
                    }
                    return;
                }
            }
        }
        std::eprintln!("no divergence found");
    }

    /// Assemble Thumb halfwords into a little-endian byte program.
    fn thumb(words: &[u16]) -> Vec<u8> {
        let mut v = Vec::with_capacity(words.len() * 2);
        for &w in words {
            v.extend_from_slice(&w.to_le_bytes());
        }
        v
    }

    /// Assemble ARM words into a little-endian byte program.
    fn arm(words: &[u32]) -> Vec<u8> {
        let mut v = Vec::with_capacity(words.len() * 4);
        for &w in words {
            v.extend_from_slice(&w.to_le_bytes());
        }
        v
    }

    /// Like `setup`, but enter in ARM state (PC even, T bit clear).
    fn setup_arm<E: ArmEngine>(mut e: E, code: &[u8], regs: &[u32; 15]) -> E {
        e.mem_map(0, 0x10000, MemoryPermission::ReadExecute);
        e.mem_map(DATA, DATA_SIZE, MemoryPermission::ReadWrite);
        e.mem_write(CODE, code).unwrap();
        for (i, &v) in regs.iter().enumerate() {
            e.reg_write(reg_of(i), v);
        }
        e.reg_write(ArmRegister::PC, CODE);
        e
    }

    fn assert_same_arm(code: &[u8], regs: &[u32; 15], end: u32) {
        let (jo, jr, jm) = drive(setup_arm(JitEngine::new(), code, regs), end, 37);
        let (so, sr, sm) = drive(setup_arm(Arm32CpuEngine::new(), code, regs), end, 37);
        assert_eq!(so, jo, "outcome differs (interp {so:?} vs jit {jo:?})");
        if sr != jr {
            for i in 0..17 {
                if sr[i] != jr[i] {
                    panic!("reg[{i}] differs: interp {:#010x} vs jit {:#010x}", sr[i], jr[i]);
                }
            }
        }
        assert!(sm == jm, "data memory differs between engines");
    }

    #[test]
    fn jit_arm_then_thumb() {
        // ARM: mov r0,#0x42; add r1,r0,#1; bx r2 -> Thumb: movs r3,#0x55; b next.
        // Exercises the ARM batch, the ARM->Thumb handoff into compiled code, and
        // the final register sync.
        let mut code = arm(&[0xe3a00042, 0xe2801001, 0xe12fff12, 0xe1a00000]);
        code.extend_from_slice(&thumb(&[0x2355, B_NEXT]));
        let mut regs = [0u32; 15];
        regs[2] = (CODE + 0x10) | 1; // Thumb target for bx r2
        regs[13] = DATA + 0x8000;
        assert_same_arm(&code, &regs, CODE + 0x14);
    }

    /// ADC and SBC carry the C flag in and out, so a chain of them is how a
    /// Thumb title does 64-bit arithmetic. The JIT used to decline both and hand
    /// every one to the interpreter - a million of them in eight seconds, on
    /// 에스테반루크's opening - so what matters is that compiling them keeps the
    /// interpreter's answer, flags included.
    #[test]
    fn jit_thumb_adc_sbc_match_the_interpreter() {
        // adcs r0, r1 ; sbcs r2, r3 ; adcs r4, r5 ; sbcs r6, r7
        let code = thumb(&[0x4148, 0x419a, 0x41ec, 0x41be]);

        // Every interesting carry-in/carry-out corner: a pair that carries out,
        // one that does not, a borrow, and the signed-overflow edges.
        for regs in [
            [0xffff_ffff, 1, 0, 0, 0x7fff_ffff, 1, 0, 0, 0, 0, 0, 0, 0, DATA + 0x8000, 0],
            [0, 0, 0, 1, 0x8000_0000, 0x8000_0000, 5, 5, 0, 0, 0, 0, 0, DATA + 0x8000, 0],
            [
                0x1234_5678,
                0x8765_4321,
                0xffff_ffff,
                0xffff_ffff,
                1,
                0xffff_ffff,
                0x8000_0000,
                1,
                0,
                0,
                0,
                0,
                0,
                DATA + 0x8000,
                0,
            ],
        ] {
            assert_same(&code, &regs, CODE + 8);
        }
    }

    /// The 64-bit add and subtract a title actually writes: the low halves set
    /// the carry, the high halves take it. Wrong carry plumbing shows up here as
    /// a high word off by one, which a single instruction in isolation hides.
    #[test]
    fn jit_thumb_carry_chains_a_64_bit_add_and_subtract() {
        // adds r0, r0, r2 ; adcs r1, r3   (r1:r0 += r3:r2)
        // subs r4, r4, r6 ; sbcs r5, r7   (r5:r4 -= r7:r6)
        let code = thumb(&[0x1880, 0x4159, 0x1ba4, 0x41bd]);

        for regs in [
            // low halves carry into the high ones
            [0xffff_ffff, 0, 1, 0, 0, 1, 1, 0, 0, 0, 0, 0, 0, DATA + 0x8000, 0],
            // they do not
            [1, 0, 1, 0, 9, 1, 1, 0, 0, 0, 0, 0, 0, DATA + 0x8000, 0],
            // the subtract borrows all the way out
            [0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, DATA + 0x8000, 0],
        ] {
            assert_same(&code, &regs, CODE + 8);
        }
    }

    #[test]
    fn jit_arm_fault() {
        // ARM ldr r0,[r5] with r5 unmapped: both engines must fault identically.
        let code = arm(&[0xe5950000]);
        let mut regs = [0u32; 15];
        regs[5] = 0x0005_0000; // unmapped
        regs[13] = DATA + 0x8000;
        assert_same_arm(&code, &regs, CODE + 0x100);
    }

    #[test]
    fn jit_arm_pc_operands() {
        // The compiler's PC idioms, folded to immediates by the frontend, must
        // match the interpreter exactly:
        //   mov lr, pc      (call return address)
        //   add r0, pc, #4  (ADR)
        //   sub r1, pc, #8
        //   add r2, r3, pc  (PC as the register operand)
        //   orr r4, pc, #1  (Thumb-target tagging)
        let code = arm(&[0xe1a0e00f, 0xe28f0004, 0xe24f1008, 0xe083200f, 0xe38f4001]);
        let mut regs = [0u32; 15];
        regs[3] = 0x100;
        regs[13] = DATA + 0x8000;
        assert_same_arm(&code, &regs, CODE + 20);
    }

    #[test]
    fn jit_arm_half_xfer() {
        // Store then load back as halfword / signed halfword / signed byte, both
        // immediate and register offset, pre and post index. r0's low half has
        // the sign bit set so sign extension is exercised.
        let code = arm(&[
            0xe1c100b0, // strh  r0, [r1]
            0xe1d120b0, // ldrh  r2, [r1]
            0xe1d130f0, // ldrsh r3, [r1]
            0xe1d140d0, // ldrsb r4, [r1]
            0xe18150b2, // strh  r5, [r1, r2]   (register offset)
            0xe19160b2, // ldrh  r6, [r1, r2]
            0xe0d170b2, // ldrh  r7, [r1], r2   (post-index, writeback)
            0xe1e180b4, // strh  r8, [r1, #4]!  (pre-index writeback)
        ]);
        let mut regs = [0u32; 15];
        regs[0] = 0x0000_8234;
        regs[1] = DATA + 0x40;
        regs[5] = 0x0000_55aa;
        regs[8] = 0x0000_1357;
        regs[13] = DATA + 0x8000;
        assert_same_arm(&code, &regs, CODE + 32);
    }

    #[test]
    fn jit_arm_half_xfer_unaligned_faults_match() {
        // A halfword transfer ignores address bit 0, so an odd base accesses the
        // aligned-down address - and an unmapped one faults there. Both engines
        // must agree on that fault address.
        let code = arm(&[0xe0f2e1f9]); // ldrsh lr, [r2], #25 (post-index)
        let mut regs = [0u32; 15];
        regs[2] = 0x5883_a79b; // odd, unmapped
        regs[13] = DATA + 0x8000;
        assert_same_arm(&code, &regs, CODE + 4);
    }

    #[test]
    fn jit_arm_pc_relative_branch() {
        // add pc, pc, #8 folds to a constant branch (mov pc, #target). Landing
        // pad after the skipped word sets r0 so the outcome is observable.
        // CODE+0: add pc,pc,#8 -> pc = CODE+8+8 = CODE+16; CODE+16: mov r0,#0x11.
        let code = arm(&[0xe28ff008, 0xe1a00000, 0xe1a00000, 0xe1a00000, 0xe3a00011]);
        let mut regs = [0u32; 15];
        regs[13] = DATA + 0x8000;
        assert_same_arm(&code, &regs, CODE + 20);
    }

    #[test]
    fn jit_arm_loop_to_end() {
        // A short ARM loop that decrements r0 and branches back, then reaches the
        // `end` breakpoint via fall-through. Exercises repeated ARM stepping and
        // exact stop-at-end inside the batch.
        // CODE+0: subs r0,r0,#1 (0xe2500001); CODE+4: bne CODE+0 (0x1afffffd).
        let code = arm(&[0xe2500001, 0x1afffffd]);
        let mut regs = [0u32; 15];
        regs[0] = 5;
        regs[13] = DATA + 0x8000;
        assert_same_arm(&code, &regs, CODE + 8);
    }

    #[test]
    fn jit_thumb_svc_fast_path() {
        // A compiled Thumb op followed by an `SVC`: the block runs `movs r0,#7`
        // and the JIT hands the syscall back directly instead of round-tripping
        // through the interpreter's exception entry. The result the async handler
        // consumes must match the architectural exception exactly.
        // CODE+0: movs r0,#7 (0x2007); CODE+2: svc #0x2a (0xdf2a).
        let code = thumb(&[0x2007, 0xdf2a]);
        let mut e = setup(JitEngine::new(), &code, &[0u32; 15]);
        let result = loop {
            match e.run(0, 1_000_000) {
                Ok(EngineRunResult::CountExhausted) => continue,
                other => break other.unwrap(),
            }
        };
        match result {
            EngineRunResult::Svc { category, lr, spsr } => {
                assert_eq!(category, 0x2a, "category is the SVC immediate");
                assert_eq!(lr, CODE + 4, "return address is the halfword past the SVC");
                assert_ne!(spsr & 0x20, 0, "saved CPSR keeps the Thumb bit");
            }
            _ => panic!("expected SVC from the fast path"),
        }
        // The op before the SVC is retired and its result visible to the handler.
        assert_eq!(e.reg_read(ArmRegister::R0), 7);
    }

    /// Operand pairs whose `cmp` leaves every combination of N, Z, C and V that
    /// a subtraction can.
    const FLAG_PAIRS: [(u32, u32); 7] = [
        (0, 0),
        (1, 0),
        (0, 1),
        (0x8000_0000, 1),
        (0x7fff_ffff, 0xffff_ffff),
        (0x8000_0000, 0x8000_0000),
        (5, 3),
    ];

    #[test]
    fn every_thumb_condition_branches_as_the_interpreter_does() {
        for cond in 0..14u16 {
            // cmp r0, r1; b<cond> +8; movs r2,#1; b +10; movs r2,#2; b . to the end.
            let code = thumb(&[0x4288, 0xd001 | (cond << 8), 0x2201, 0xe000, 0x2202, B_NEXT]);
            for (left, right) in FLAG_PAIRS {
                let mut regs = [0u32; 15];
                regs[0] = left;
                regs[1] = right;
                regs[13] = DATA + 0x8000;
                assert_same(&code, &regs, CODE + 12);
            }
        }
    }

    #[test]
    fn every_arm_condition_executes_as_the_interpreter_does() {
        for cond in 0..14u32 {
            // cmp r0, r1; mov<cond> r2, #1; b to the end, so the block stops
            // there and is compiled rather than stepped.
            let code = arm(&[0xe150_0001, (cond << 28) | 0x03a0_2001, 0xeaff_ffff]);
            for (left, right) in FLAG_PAIRS {
                let mut regs = [0u32; 15];
                regs[0] = left;
                regs[1] = right;
                regs[13] = DATA + 0x8000;
                assert_same_arm(&code, &regs, CODE + 12);
            }
        }
    }

    /// Runs `code` to `end` on the JIT, failing on anything but reaching it.
    fn run_to_end(e: &mut JitEngine, end: u32) {
        loop {
            match e.run(end, 1_000_000) {
                Ok(EngineRunResult::CountExhausted) => continue,
                Ok(EngineRunResult::End) => return,
                Ok(EngineRunResult::Svc { category, .. }) => panic!("svc {category:#x} left the engine"),
                Err(error) => panic!("{error:?}"),
            }
        }
    }

    #[test]
    fn an_intrinsic_svc_is_answered_without_leaving_run() {
        // CODE+0: svc #5; CODE+2: movs r3, #9; CODE+4: b . to CODE+6 = end.
        let code = thumb(&[0xdf05, 0x2309, B_NEXT]);
        let mut regs = [0u32; 15];
        regs[0] = DATA + 0x100;
        regs[1] = DATA;
        regs[2] = 6;
        regs[13] = DATA + 0x8000;
        let mut e = setup(JitEngine::new(), &code, &regs);
        e.mem_write(DATA, &[1, 2, 3, 4, 5, 6, 7]).unwrap();
        e.set_svc_intrinsic(CODE, SvcIntrinsic::Copy);

        run_to_end(&mut e, CODE + 6);

        let mut copied = [0u8; 7];
        e.mem_read(DATA + 0x100, 7, &mut copied).unwrap();
        assert_eq!(copied, [1, 2, 3, 4, 5, 6, 0]);
        // It went on past the svc, with the destination still in r0.
        assert_eq!(e.reg_read(ArmRegister::R3), 9);
        assert_eq!(e.reg_read(ArmRegister::R0), DATA + 0x100);
    }

    /// A sprite stream with every kind of code the blitter reads: transparent
    /// skips, runs, an empty run, row breaks and the end mark.
    fn sprite_codes() -> Vec<u8> {
        let push = |codes: &mut Vec<u8>, code: u16| codes.extend_from_slice(&code.to_le_bytes());
        let mut codes = Vec::new();
        for row in 0..7u16 {
            push(&mut codes, row % 3);
            push(&mut codes, 0x8000 | (5 + row));
            for index in 0..(5 + row) {
                codes.push((row * 31 + index * 7) as u8);
            }
            push(&mut codes, 2);
            push(&mut codes, 0x8000);
            push(&mut codes, 0x8003);
            codes.extend_from_slice(&[0xff, 0x00, 0x80]);
            push(&mut codes, 0xfffe);
        }
        push(&mut codes, 0xffff);
        codes
    }

    /// Draws `codes` with the title's own routine and with the native blit,
    /// checks both leave the same screen and the same callee registers, and
    /// says whether they drew anything.
    fn assert_blit_matches(routine: &[u8], kind: SvcIntrinsic, clip: Option<[u32; 4]>) -> bool {
        const END: u32 = CODE + 0x400;
        const PALETTE: u32 = DATA;
        const CODES: u32 = DATA + 0x1000;
        const SCREEN: u32 = DATA + 0x4000;
        const SCREEN_BYTES: usize = 0x2000;
        const STACK: u32 = DATA + 0x8000;

        let mut regs = [0u32; 15];
        regs[0] = SCREEN + 0x40;
        regs[1] = CODES;
        regs[2] = PALETTE;
        regs[3] = 24;
        regs[4] = 0x4444;
        regs[5] = 0x5555;
        regs[6] = 0x6666;
        regs[7] = 0x7777;
        regs[13] = STACK;
        regs[14] = END | 1;

        let palette: Vec<u8> = (0..256u32).flat_map(|i| ((i * 0x9e37) as u16 | 1).to_le_bytes()).collect();
        let stack: Vec<u8> = clip.unwrap_or_default().iter().flat_map(|w| w.to_le_bytes()).collect();

        let draw = |code: &[u8], intrinsic: bool| {
            let mut e = setup(JitEngine::new(), code, &regs);
            // System mode, as the core runs a title's code in - the routine
            // pushes, and the stack it pushes on is that mode's.
            let cpsr = e.reg_read(ArmRegister::Cpsr);
            e.reg_write(ArmRegister::Cpsr, (cpsr & !0x3f) | 0x1f | 0x20);
            e.reg_write(ArmRegister::SP, STACK);
            e.reg_write(ArmRegister::LR, END | 1);
            e.mem_write(PALETTE, &palette).unwrap();
            e.mem_write(CODES, &sprite_codes()).unwrap();
            e.mem_write(SCREEN, &[0xaa; SCREEN_BYTES]).unwrap();
            e.mem_write(STACK, &stack).unwrap();
            if intrinsic {
                e.set_svc_intrinsic(CODE, kind);
            }
            run_to_end(&mut e, END);

            let mut screen = vec![0u8; SCREEN_BYTES];
            e.mem_read(SCREEN, SCREEN_BYTES, &mut screen).unwrap();
            let kept = [ArmRegister::R4, ArmRegister::R5, ArmRegister::R6, ArmRegister::R7, ArmRegister::SP].map(|r| e.reg_read(r));
            (screen, kept)
        };

        let (theirs, their_regs) = draw(routine, false);
        let (ours, our_regs) = draw(&crate::sprite_blit::ENTRY, true);
        assert_eq!(ours, theirs);
        assert_eq!(our_regs, their_regs);

        theirs.iter().any(|&b| b != 0xaa)
    }

    #[test]
    fn the_native_sprite_blit_draws_what_the_titles_routine_draws() {
        assert!(assert_blit_matches(crate::sprite_blit::PLAIN, SvcIntrinsic::SpriteRle, None));
        // Inside, across each edge, then below the sprite and right of it,
        // where nothing is drawn.
        let clips = [
            [0, 64, 0, 64],
            [3, 4, 2, 3],
            [0u32.wrapping_sub(2), 6, 0, 7],
            [6, 100, 5, 1],
            [0, 64, 9, 4],
            [40, 8, 0, 64],
        ];
        let drawn = clips.map(|clip| assert_blit_matches(crate::sprite_blit::CLIPPED, SvcIntrinsic::SpriteRleClipped, Some(clip)));
        assert_eq!(drawn, [true, true, true, true, false, false]);
    }

    #[test]
    fn memset_and_memmove_intrinsics_match_the_library_routines() {
        let code = thumb(&[0xdf05, B_NEXT]);

        // memset fills with the low byte of r1.
        let mut regs = [0u32; 15];
        regs[0] = DATA + 0x10;
        regs[1] = 0x1ab;
        regs[2] = 3;
        regs[13] = DATA + 0x8000;
        let mut e = setup(JitEngine::new(), &code, &regs);
        e.set_svc_intrinsic(CODE, SvcIntrinsic::Set);
        run_to_end(&mut e, CODE + 4);
        let mut filled = [0u8; 4];
        e.mem_read(DATA + 0x10, 4, &mut filled).unwrap();
        assert_eq!(filled, [0xab, 0xab, 0xab, 0]);

        // memmove with the destination inside the source copies from the back.
        let mut regs = [0u32; 15];
        regs[0] = DATA + 2;
        regs[1] = DATA;
        regs[2] = 4;
        regs[13] = DATA + 0x8000;
        let mut e = setup(JitEngine::new(), &code, &regs);
        e.mem_write(DATA, &[1, 2, 3, 4, 5, 6]).unwrap();
        e.set_svc_intrinsic(CODE, SvcIntrinsic::Move);
        run_to_end(&mut e, CODE + 4);
        let mut moved = [0u8; 6];
        e.mem_read(DATA, 6, &mut moved).unwrap();
        assert_eq!(moved, [1, 2, 1, 2, 3, 4]);
    }

    /// Calls longer than a copy chunk, across a 64KiB page boundary, and
    /// overlapping either way, leave memory as the byte-at-a-time routines do.
    #[test]
    fn long_intrinsic_calls_across_pages_match_the_library_routines() {
        let code = thumb(&[0xdf05, B_NEXT]);
        let pattern: Vec<u8> = (0..0x6000u32).map(|i| (i * 31 + i / 251) as u8).collect();
        // Destination, source and length, all relative to DATA.
        let cases = [
            (SvcIntrinsic::Set, 0xfff3, 0x15a, 0x2345),
            (SvcIntrinsic::Copy, 0xe001, 0x1_3007, 0x2ffd),
            (SvcIntrinsic::Move, 0xf00b, 0xe000, 0x3333),
            (SvcIntrinsic::Move, 0xe000, 0xf00b, 0x3333),
        ];

        for (kind, dst, source, len) in cases {
            let mut regs = [0u32; 15];
            regs[0] = DATA + dst;
            regs[1] = if kind == SvcIntrinsic::Set { source } else { DATA + source };
            regs[2] = len;
            regs[13] = DATA + 0x8_0000;
            let mut e = setup(JitEngine::new(), &code, &regs);
            e.mem_write(DATA + 0xd000, &pattern).unwrap();
            e.mem_write(DATA + 0x1_3000, &pattern).unwrap();
            e.set_svc_intrinsic(CODE, kind);
            run_to_end(&mut e, CODE + 4);

            let mut expected = alloc::vec![0u8; 0x2_0000];
            expected[0xd000..0x13000].copy_from_slice(&pattern);
            expected[0x1_3000..0x1_9000].copy_from_slice(&pattern);
            let (dst, source, len) = (dst as usize, source as usize, len as usize);
            match kind {
                SvcIntrinsic::Set => expected[dst..dst + len].fill(source as u8),
                _ => expected.copy_within(source..source + len, dst),
            }

            let mut memory = alloc::vec![0u8; 0x2_0000];
            e.mem_read(DATA, memory.len(), &mut memory).unwrap();
            assert!(memory == expected, "{kind:?} {dst:#x} {source:#x} {len:#x}");
        }
    }

    /// Runs one intrinsic `svc` with `regs` and hands back r0.
    fn answer(kind: SvcIntrinsic, setup_memory: &[(u32, u32)], regs: [u32; 3]) -> u32 {
        let code = thumb(&[0xdf05, B_NEXT]);
        let mut all = [0u32; 15];
        all[..3].copy_from_slice(&regs);
        all[13] = DATA + 0x8000;
        let mut e = setup(JitEngine::new(), &code, &all);
        for &(address, value) in setup_memory {
            e.mem_write(address, &value.to_le_bytes()).unwrap();
        }
        e.set_svc_intrinsic(CODE, kind);
        run_to_end(&mut e, CODE + 4);

        e.reg_read(ArmRegister::R0)
    }

    #[test]
    fn the_answering_intrinsics_read_what_their_handlers_read() {
        let field = SvcIntrinsic::Field {
            offset: 4,
            if_null: u32::MAX,
        };
        assert_eq!(answer(field, &[(DATA + 4, 320)], [DATA, 0, 0]), 320);
        assert_eq!(answer(field, &[], [0, 0, 0]), u32::MAX);

        // A constant, whatever is in the argument registers.
        assert_eq!(answer(SvcIntrinsic::Constant(16), &[], [0x4100_0000, 320, 7]), 16);
        assert_eq!(answer(SvcIntrinsic::Identity, &[], [DATA, 320, 7]), DATA);

        // An image's width and height; the null image is 0.
        let size = SvcIntrinsic::ImageSize { width: 4, height: 8 };
        assert_eq!(answer(size, &[(DATA + 4, 176), (DATA + 8, 208)], [DATA, 4, 0]), 176);
        assert_eq!(answer(size, &[(DATA + 4, 176), (DATA + 8, 208)], [DATA, 5, 0]), 208);
        assert_eq!(answer(size, &[], [0, 4, 0]), 0);

        // White, and a colour whose low bits each channel drops.
        assert_eq!(answer(SvcIntrinsic::Rgb565, &[], [0xff, 0xff, 0xff]), 0xffff);
        assert_eq!(answer(SvcIntrinsic::Rgb565, &[], [0x1ff, 0x07, 0x10]), 0xf822);

        // And back: r0 is kept, and each component is rounded to 0..=255.
        let code = thumb(&[0xdf05, B_NEXT]);
        let mut regs = [0u32; 15];
        regs[..4].copy_from_slice(&[0xf822, DATA, DATA + 4, DATA + 8]);
        regs[13] = DATA + 0x8000;
        let mut e = setup(JitEngine::new(), &code, &regs);
        e.set_svc_intrinsic(CODE, SvcIntrinsic::Rgb565Unpack);
        run_to_end(&mut e, CODE + 4);
        let mut unpacked = [0u8; 12];
        e.mem_read(DATA, 12, &mut unpacked).unwrap();
        let word = |i: usize| u32::from_le_bytes(unpacked[i * 4..i * 4 + 4].try_into().unwrap());
        assert_eq!((e.reg_read(ArmRegister::R0), word(0), word(1), word(2)), (0xf822, 255, 4, 16));

        // Not the screen: the buffer as it is. The screen: less its leading rows.
        let pointer = SvcIntrinsic::FramebufferPointer {
            screen_at: DATA + 0x100,
            rows_at: DATA + 0x104,
            if_null: u32::MAX,
        };
        let framebuffer = [(DATA + 8, 480), (DATA + 0x10, 0x4000_1000), (DATA + 0x104, 20)];
        assert_eq!(answer(pointer, &framebuffer, [DATA, 0, 0]), 0x4000_1000);
        let mut screen = framebuffer.to_vec();
        screen.push((DATA + 0x100, DATA));
        assert_eq!(answer(pointer, &screen, [DATA, 0, 0]), 0x4000_1000 - 20 * 480);
        assert_eq!(answer(pointer, &[], [0, 0, 0]), u32::MAX);
    }

    #[test]
    fn an_intrinsic_over_unmapped_memory_is_left_to_the_handler() {
        let code = thumb(&[0xdf05, B_NEXT]);
        let mut regs = [0u32; 15];
        regs[0] = 0x5000_0000; // unmapped
        regs[1] = DATA;
        regs[2] = 4;
        regs[13] = DATA + 0x8000;
        let mut e = setup(JitEngine::new(), &code, &regs);
        e.set_svc_intrinsic(CODE, SvcIntrinsic::Copy);

        match e.run(CODE + 4, 1_000_000) {
            Ok(EngineRunResult::Svc { category, lr, .. }) => {
                assert_eq!(category, 5);
                assert_eq!(lr, CODE + 2);
            }
            _ => panic!("expected the svc to reach the handler"),
        }
    }

    // `0xe7ff` is `b .` to the following halfword: a trailing one gives a trace a
    // clean block boundary exactly at `end`, so the ops before it are actually
    // JIT-compiled rather than single-stepped by the end-in-block guard.
    const B_NEXT: u16 = 0xe7ff;

    /// Runs the Thumb code at `at` to the halfword `len` bytes on and says what
    /// it left in `r0`.
    fn run_at(e: &mut JitEngine, at: u32, len: u32) -> u32 {
        e.reg_write(ArmRegister::PC, at | 1);
        loop {
            match e.run(at + len, 1_000_000) {
                Ok(EngineRunResult::CountExhausted) => continue,
                other => assert_eq!(outcome(other), Outcome::End),
            }
            break;
        }
        e.reg_read(ArmRegister::R0)
    }

    /// Two blocks a cache's reach apart share a slot. The one pushed out is kept
    /// and taken back on its next visit rather than compiled again - and still
    /// dropped when the code it was compiled from is written over.
    #[test]
    fn a_block_pushed_out_of_its_slot_is_kept_until_its_code_changes() {
        const OTHER: u32 = CODE + (super::CACHE_SLOTS as u32) * 2;
        assert_eq!(JitEngine::slot_index(CODE), JitEngine::slot_index(OTHER));

        // movs r0,#1; b next - and movs r0,#2; b next a slot's reach on.
        let mut e = setup(JitEngine::new(), &thumb(&[0x2001, B_NEXT]), &[0u32; 15]);
        e.mem_write(OTHER, &thumb(&[0x2002, B_NEXT])).unwrap();

        assert_eq!(run_at(&mut e, CODE, 4), 1);
        assert_eq!(run_at(&mut e, OTHER, 4), 2);
        assert!(e.spilled.contains_key(&CODE));

        // Back again: taken out of the spill, and the other one goes in.
        assert_eq!(run_at(&mut e, CODE, 4), 1);
        assert!(e.spilled.contains_key(&OTHER));
        assert!(!e.spilled.contains_key(&CODE));

        // The spilled block's code is rewritten - movs r0,#3 - and the next
        // visit runs what is there now.
        e.mem_write(OTHER, &thumb(&[0x2003])).unwrap();
        assert!(!e.spilled.contains_key(&OTHER));
        assert_eq!(run_at(&mut e, OTHER, 4), 3);
    }

    #[test]
    fn jit_mov_pc_register() {
        // mov pc, r2 (HiRegBx op 2, dest PC): a computed branch that, unlike bx,
        // does not interwork — target is r2 & !1 and execution stays in Thumb.
        // The target here is even, so a wrongly-cleared Thumb bit would diverge.
        let code = thumb(&[
            0x4697, // CODE+0: mov pc, r2
            0x0000, 0x0000, 0x0000, // padding to CODE+8
            0x2011, // CODE+8: movs r0, #0x11
            B_NEXT, // CODE+10 -> CODE+12
        ]);
        let mut regs = [0u32; 15];
        regs[2] = CODE + 8; // even target: mov pc masks bit 0 and keeps Thumb
        regs[13] = DATA + 0x8000;
        assert_same(&code, &regs, CODE + 12);
    }

    #[test]
    fn jit_add_pc_register() {
        // add pc, r2 (HiRegBx op 0, dest PC): a jump table's entry, from the PC
        // the add reads (its own address plus four). r2 = 4 lands on CODE+8.
        let code = thumb(&[
            0x4497, // CODE+0: add pc, r2
            0x0000, 0x0000, 0x0000, // padding to CODE+8
            0x2011, // CODE+8: movs r0, #0x11
            B_NEXT, // CODE+10 -> CODE+12
        ]);
        let mut regs = [0u32; 15];
        regs[2] = 4;
        regs[13] = DATA + 0x8000;
        assert_same(&code, &regs, CODE + 12);
    }

    #[test]
    fn jit_mov_pc_register_odd_target() {
        // Same, but the target register carries a set low bit; mov pc masks it off
        // (result identical to the even case) rather than interworking.
        let code = thumb(&[
            0x469f, // CODE+0: mov pc, r3
            0x0000, 0x0000, 0x0000, // padding to CODE+8
            0x2011, // CODE+8: movs r0, #0x11
            B_NEXT, // CODE+10 -> CODE+12
        ]);
        let mut regs = [0u32; 15];
        regs[3] = (CODE + 8) | 1;
        regs[13] = DATA + 0x8000;
        assert_same(&code, &regs, CODE + 12);
    }

    #[test]
    fn jit_self_modifying_code() {
        // A counted loop patches its own first instruction, then re-enters the
        // block at that start. The compiler must invalidate the stale block so the
        // re-entry runs the patched instruction; without invalidation it would
        // keep running the pre-patch `adds r0, #1`. Differential against the
        // interpreter (which never caches): with correct invalidation both give
        // r0 = 1 + 0x10 + 0x10 = 0x21; a miss yields r0 = 3.
        let code = thumb(&[
            0x3001, // CODE+0: adds r0, #1     (patched -> adds r0, #0x10)
            0x6011, // CODE+2: str r1, [r2]    (r2 = CODE; rewrites CODE+0)
            0x3c01, // CODE+4: subs r4, #1
            0xd1fb, // CODE+6: bne CODE+0
            B_NEXT, // CODE+8: b CODE+10 (exit) — keeps the loop block a full JIT block
        ]);
        let mut regs = [0u32; 15];
        regs[1] = 0x6011_3010; // low: adds r0,#0x10 at CODE+0; high: str unchanged at CODE+2
        regs[2] = CODE; // patch target = block start
        regs[4] = 3; // iteration count
        regs[13] = DATA + 0x8000;
        // `end` at CODE+10 (a block boundary), so the loop body runs as a compiled
        // block rather than being single-stepped — which is what exercises the
        // stale-block invalidation.
        assert_same(&code, &regs, CODE + 10);
    }

    #[test]
    fn jit_host_write_invalidates_code() {
        // A host-side `mem_write` (loader / syscall handler) into a region that
        // holds a compiled block must drop it, so a later run sees the new bytes.
        fn go<E: ArmEngine>(mut e: E) -> u32 {
            e.mem_map(0, 0x10000, MemoryPermission::ReadExecute);
            e.mem_map(DATA, DATA_SIZE, MemoryPermission::ReadWrite);
            let end = CODE + 4;
            e.mem_write(CODE, &thumb(&[0x2011, B_NEXT])).unwrap(); // movs r0,#0x11 ; b end
            let run_to_end = |e: &mut E| {
                for _ in 0..1000 {
                    match e.run(end, 1000) {
                        Ok(EngineRunResult::CountExhausted) => continue,
                        _ => break,
                    }
                }
            };
            e.reg_write(ArmRegister::PC, CODE | 1);
            run_to_end(&mut e); // compiles + caches the block; r0 = 0x11
            e.mem_write(CODE, &thumb(&[0x2022])).unwrap(); // host patches -> movs r0,#0x22
            e.reg_write(ArmRegister::PC, CODE | 1);
            run_to_end(&mut e); // must recompile from the patched byte
            e.reg_read(ArmRegister::R0)
        }
        assert_eq!(go(JitEngine::new()), go(Arm32CpuEngine::new()));
        assert_eq!(go(JitEngine::new()), 0x22);
    }

    #[test]
    fn jit_push_into_code_page_is_not_smc() {
        // A `push` whose stack sits in the same page as code writes several words
        // to code-page addresses, flagging SMC for each. None overlap a compiled
        // block's instruction bytes, so nothing must be invalidated and execution
        // must match the interpreter. This exercises the multi-address SMC buffer.
        let code = thumb(&[
            0xb407, // CODE+0: push {r0,r1,r2}  (three code-page stack writes)
            0x2342, // CODE+2: movs r3, #0x42
            B_NEXT, // CODE+4 -> CODE+6
        ]);
        let mut regs = [0u32; 15];
        regs[0] = 0x1111;
        regs[1] = 0x2222;
        regs[2] = 0x3333;
        regs[13] = CODE + 0x800; // stack in the code's 64 KiB region, above the code
        assert_same(&code, &regs, CODE + 6);
    }

    #[test]
    fn jit_push_pop_roundtrip() {
        // push {r0,r1}; pop {r2,r3}; b next
        let code = thumb(&[0xb403, 0xbc0c, B_NEXT]);
        let mut regs = [0u32; 15];
        regs[0] = 0x1111_2222;
        regs[1] = 0x3333_4444;
        regs[13] = DATA + 0x8000;
        assert_same(&code, &regs, CODE + code.len() as u32);
    }

    #[test]
    fn jit_push_pop_many() {
        // push {r0,r2,r4,r7,lr}; pop {r1,r3,r5,r6,pc}. The pop's pc lands on the
        // movs below (set via lr), which then branches to end.
        let code = thumb(&[
            0xb495,                // push {r0,r2,r4,r7,lr}
            0xbc00 | 0x100 | 0x6a, // pop {r1,r3,r5,r6,pc} = 0xbdea
            0x0000,
            0x0000, // padding at CODE+4, CODE+6
            0x2055, // CODE+8: movs r0, #0x55
            B_NEXT, // CODE+10 -> CODE+12
        ]);
        let mut regs = [0u32; 15];
        for (i, r) in regs.iter_mut().enumerate().take(13) {
            *r = 0x1000_0000u32.wrapping_add((i as u32) * 0x11);
        }
        regs[14] = (CODE + 8) | 1; // lr -> the movs (Thumb)
        regs[13] = DATA + 0x8000;
        assert_same(&code, &regs, CODE + 12);
    }

    #[test]
    fn jit_pop_pc_return() {
        // push {r0}; pop {pc} (jumps to r0); ...; movs r1; b next.
        let code = thumb(&[
            0xb401, // CODE+0: push {r0}
            0xbd00, // CODE+2: pop {pc}
            0x0000, 0x0000, 0x0000, // padding to CODE+8
            0x2155, // CODE+8: movs r1, #0x55
            B_NEXT, // CODE+10 -> CODE+12
        ]);
        let mut regs = [0u32; 15];
        regs[0] = (CODE + 8) | 1; // return address (Thumb)
        regs[13] = DATA + 0x8000;
        assert_same(&code, &regs, CODE + 12);
    }

    #[test]
    fn jit_bl_bx_call_return() {
        // bl func; movs r1; b next  |  func: movs r0; bx lr
        let code = thumb(&[
            0xf000, 0xf806, // CODE+0: bl CODE+0x10
            0x2133, // CODE+4: movs r1, #0x33
            B_NEXT, // CODE+6 -> CODE+8 (end)
            0x0000, 0x0000, 0x0000, 0x0000, // CODE+8..0xe padding
            0x2042, // CODE+0x10: movs r0, #0x42
            0x4770, // CODE+0x12: bx lr
        ]);
        let mut regs = [0u32; 15];
        regs[13] = DATA + 0x8000;
        assert_same(&code, &regs, CODE + 8);
    }

    #[test]
    fn jit_bx_register() {
        // bx r2 (jumps to r2); ...; movs r0; b next
        let code = thumb(&[
            0x4710, // CODE+0: bx r2
            0x0000, 0x0000, 0x0000, // padding to CODE+8
            0x2011, // CODE+8: movs r0, #0x11
            B_NEXT, // CODE+10 -> CODE+12
        ]);
        let mut regs = [0u32; 15];
        regs[2] = (CODE + 8) | 1; // Thumb target
        regs[13] = DATA + 0x8000;
        assert_same(&code, &regs, CODE + 12);
    }

    #[test]
    fn jit_ldm_stm_roundtrip() {
        // stmia r6!,{r0,r1,r2}; ldmia r7!,{r3,r4,r5}; b next (r6,r7 share a base).
        let code = thumb(&[0xc607, 0xcf38, B_NEXT]);
        let mut regs = [0u32; 15];
        regs[0] = 0x1111_1111;
        regs[1] = 0x2222_2222;
        regs[2] = 0x3333_3333;
        regs[6] = DATA + 0x100;
        regs[7] = DATA + 0x100;
        regs[13] = DATA + 0x8000;
        assert_same(&code, &regs, CODE + code.len() as u32);
    }

    #[test]
    fn jit_stm_base_in_list() {
        // stmia r0!,{r0,r1}: r0 is the lowest reg, so slot 0 stores the original
        // base, not the written-back value.
        let code = thumb(&[0xc003, B_NEXT]);
        let mut regs = [0u32; 15];
        regs[0] = DATA + 0x200;
        regs[1] = 0x9999_9999;
        regs[13] = DATA + 0x8000;
        assert_same(&code, &regs, CODE + code.len() as u32);
    }

    #[test]
    fn jit_ldm_base_in_list() {
        // Seed memory with stmia r5!,{r2,r3}, then ldmia r0!,{r0,r1} where r0 is
        // both base and in the list: the loaded value must win over writeback.
        let code = thumb(&[0xc50c, 0xc803, B_NEXT]);
        let mut regs = [0u32; 15];
        regs[0] = DATA + 0x300;
        regs[5] = DATA + 0x300;
        regs[2] = 0x0abc_0abc;
        regs[3] = 0x0def_0def;
        regs[13] = DATA + 0x8000;
        assert_same(&code, &regs, CODE + code.len() as u32);
    }

    #[test]
    fn jit_stm_fault() {
        // stmia r6!,{r0,r1} onto an unmapped base: writeback still happens and
        // both engines fault at the same (last) address.
        let code = thumb(&[0xc603, B_NEXT]);
        let mut regs = [0u32; 15];
        regs[0] = 0xdead_beef;
        regs[1] = 0xfeed_face;
        regs[6] = 0x0005_0000; // unmapped
        regs[13] = DATA + 0x8000;
        assert_same(&code, &regs, CODE + code.len() as u32);
    }

    #[test]
    fn jit_push_fault() {
        // push {r0,r1} onto an unmapped stack: both engines must fault at the
        // same address with the same post-instruction register state.
        let code = thumb(&[0xb403, B_NEXT]);
        let mut regs = [0u32; 15];
        regs[0] = 0xaaaa_aaaa;
        regs[1] = 0xbbbb_bbbb;
        regs[13] = 0x0005_0000; // unmapped
        assert_same(&code, &regs, CODE + code.len() as u32);
    }

    // `b .+4` (branch to the following ARM instruction): gives an ARM trace a
    // clean end so the ops before it are JIT-compiled.
    const B_NEXT_ARM: u32 = 0xeaff_ffff;

    #[test]
    fn jit_arm_bl_return() {
        // bl func; mov r1,#0x33; b next | func: mov r0,#0x42; mov pc,lr
        let code = arm(&[
            0xeb00_0002, // CODE+0: bl CODE+0x10
            0xe3a0_1033, // CODE+4: mov r1,#0x33
            B_NEXT_ARM,  // CODE+8 -> CODE+0xC (end)
            0x0000_0000, // CODE+0xC pad
            0xe3a0_0042, // CODE+0x10: mov r0,#0x42
            0xe1a0_f00e, // CODE+0x14: mov pc,lr
        ]);
        let mut regs = [0u32; 15];
        regs[13] = DATA + 0x8000;
        assert_same_arm(&code, &regs, CODE + 0xc);
    }

    #[test]
    fn jit_arm_conditional() {
        // movs r0,#0 (Z=1); addeq r1 (taken); addne r2 (skipped); b next
        let code = arm(&[0xe3b0_0000, 0x0281_1001, 0x1282_2001, B_NEXT_ARM]);
        let mut regs = [0u32; 15];
        regs[1] = 0x10;
        regs[2] = 0x20;
        regs[13] = DATA + 0x8000;
        assert_same_arm(&code, &regs, CODE + 0x10);
    }

    #[test]
    fn jit_arm_stm_ldm_pc_return() {
        // stmfd sp!,{r4,lr}; ldmfd sp!,{r4,pc} (returns to lr); mov r5; b next
        let code = arm(&[
            0xe92d_4010, // CODE+0: stmfd sp!,{r4,lr}
            0xe8bd_8010, // CODE+4: ldmfd sp!,{r4,pc}
            0x0000_0000, // CODE+8 pad
            0x0000_0000, // CODE+0xC pad
            0xe3a0_5055, // CODE+0x10: mov r5,#0x55
            B_NEXT_ARM,  // CODE+0x14 -> CODE+0x18
        ]);
        let mut regs = [0u32; 15];
        regs[4] = 0xaaaa_aaaa;
        regs[14] = CODE + 0x10; // return address (ARM)
        regs[13] = DATA + 0x8000;
        assert_same_arm(&code, &regs, CODE + 0x18);
    }

    #[test]
    fn jit_arm_ldm_pc_returns_to_a_thumb_caller_in_thumb() {
        // An ARM function's `pop {r4, pc}` to an odd return address goes on in
        // Thumb (ARMv5T): 크림슨하트's array constructor at 0x1dd2c4, called
        // through `bx r7` from Thumb, returned this way and its caller ran on in
        // ARM until it faulted.
        let mut code = arm(&[
            0xe926_0090, // CODE+0: stmfd r6!,{r4,r7}
            0xe8b6_8010, // CODE+4: ldmfd r6!,{r4,pc}
            0x0000_0000, // CODE+8 pad
            0x0000_0000, // CODE+0xC pad
        ]);
        code.extend_from_slice(&0x2555u16.to_le_bytes()); // CODE+0x10: movs r5,#0x55 (Thumb)
        code.extend_from_slice(&0xe7ffu16.to_le_bytes()); // CODE+0x12: b CODE+0x14 (Thumb)
        let mut regs = [0u32; 15];
        regs[4] = 0xaaaa_aaaa;
        regs[7] = (CODE + 0x10) | 1; // return address (Thumb)
        regs[6] = DATA + 0x8000;
        regs[13] = DATA + 0x8000;
        assert_same_arm(&code, &regs, CODE + 0x14);

        let (outcome, after, _) = drive(setup_arm(JitEngine::new(), &code, &regs), CODE + 0x14, 37);
        assert_eq!(outcome, Outcome::End);
        assert_eq!(after[5], 0x55, "the Thumb caller ran");
        assert_ne!(after[16] & (1 << 5), 0, "in Thumb");
    }

    #[test]
    fn jit_arm_halfword_multiplies_and_doublewords_match_the_interpreter() {
        // The ARMv5TE words in the data-processing space: compiled as the
        // compare they look like, 크림슨하트's `smulbb` index stayed as it was.
        let code = arm(&[
            0xe160_0281, // smulbb r0, r1, r2
            0xe100_3281, // smlabb r0, r1, r2, r3 (overwrites r0)
            0xe160_02e1, // smultt r0, r1, r2
            0xe144_3281, // smlalbb r3, r4, r1, r2
            0xe102_6051, // qadd r6, r1, r2
            0xe1c7_80f0, // strd r8, r9, [r7]
            0xe1c7_a0d0, // ldrd r10, r11, [r7]
            B_NEXT_ARM,
        ]);
        let mut regs = [0u32; 15];
        regs[1] = 0xfffe_0003;
        regs[2] = 0x0005_fffc;
        regs[3] = 100;
        regs[7] = DATA + 0x200;
        regs[8] = 0x1234_5678;
        regs[9] = 0x9abc_def0;
        regs[13] = DATA + 0x8000;
        assert_same_arm(&code, &regs, CODE + 0x20);

        let (outcome, after, _) = drive(setup_arm(JitEngine::new(), &code, &regs), CODE + 0x20, 37);
        assert_eq!(outcome, Outcome::End);
        assert_eq!((after[10], after[11]), (0x1234_5678, 0x9abc_def0));
        assert_eq!(after[5], 0, "r5 untouched");
    }

    #[test]
    fn jit_arm_ldr_str() {
        // str r0,[r4]; ldr r1,[r4]; str r2,[r4,#4]!; ldr r3,[r4],#-4; b next
        let code = arm(&[
            0xe584_0000, // str r0,[r4]
            0xe594_1000, // ldr r1,[r4]
            0xe5a4_2004, // str r2,[r4,#4]!  (pre, wb)
            0xe414_3004, // ldr r3,[r4],#-4  (post, down)
            B_NEXT_ARM,
        ]);
        let mut regs = [0u32; 15];
        regs[0] = 0x1234_5678;
        regs[2] = 0x9abc_def0;
        regs[4] = DATA + 0x400;
        regs[13] = DATA + 0x8000;
        assert_same_arm(&code, &regs, CODE + 0x14);
    }

    #[test]
    fn jit_arm_transfers_off_the_fast_path_match_the_interpreter() {
        // A misaligned word load rotates, byte and halfword transfers land where
        // they should, and a store into the code's own page is checked for
        // self-modification - every case the inline path hands to a helper,
        // next to the ones it takes itself.
        let code = arm(&[
            0xe594_1001, // ldr   r1, [r4, #1]     (misaligned: rotated)
            0xe5c4_0009, // strb  r0, [r4, #9]
            0xe5d4_2009, // ldrb  r2, [r4, #9]
            0xe1c4_00be, // strh  r0, [r4, #14]
            0xe1d4_30be, // ldrh  r3, [r4, #14]
            0xe1d4_50fe, // ldrsh r5, [r4, #14]
            0xe585_0000, // str   r0, [r5]          (r5 -> the code page)
            0xe594_6000, // ldr   r6, [r4]
            B_NEXT_ARM,
        ]);
        let mut regs = [0u32; 15];
        regs[0] = 0x8765_43a1;
        regs[4] = DATA + 0x400;
        regs[13] = DATA + 0x8000;
        assert_same_arm(&code, &regs, CODE + 0x24);

        // The store into the code page, with r5 pointing there from the start.
        let code = arm(&[0xe585_0000, 0xe1a0_0000, B_NEXT_ARM]);
        let mut regs = [0u32; 15];
        regs[0] = 0xe1a0_0000;
        regs[5] = CODE + 0x400;
        regs[13] = DATA + 0x8000;
        assert_same_arm(&code, &regs, CODE + 0xc);
    }

    #[test]
    fn every_arm_immediate_shift_and_its_carry_match_the_interpreter() {
        for ty in 0..4u32 {
            for amount in [0u32, 1, 2, 15, 31] {
                // cmp r3, r4 (to set the carry going in); movs r2, r1, <ty> #amount;
                // b to the end.
                let code = arm(&[0xe153_0004, 0xe1b0_2001 | (amount << 7) | (ty << 5), 0xeaff_ffff]);
                for value in [0x8000_0001u32, 0x7fff_fffe, 0, 0xffff_ffff] {
                    for (left, right) in [(1u32, 0u32), (0, 1)] {
                        let mut regs = [0u32; 15];
                        regs[1] = value;
                        regs[3] = left;
                        regs[4] = right;
                        regs[13] = DATA + 0x8000;
                        assert_same_arm(&code, &regs, CODE + 12);
                    }
                }
            }
        }
    }

    #[test]
    fn jit_arm_fuzz_straight_line() {
        use super::arm_frontend::{arm_ends_trace, decode_arm};
        // Random AL-condition ARM ops the JIT compiles (data-processing, single
        // and block transfers), run linearly to a trailing branch that ends the
        // block exactly at `end` so the trace is compiled rather than
        // single-stepped. Any divergence from the interpreter fails.
        const OPS: usize = 40;
        const B_NEXT_ARM: u32 = 0xeaff_ffff; // b .+4 (the following instruction)
        for seed in 1..=3000u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let mut words: Vec<u32> = Vec::with_capacity(OPS + 1);
            while words.len() < OPS {
                let w = (rng.u32() & 0x0fff_ffff) | 0xe000_0000; // force cond = AL
                let pc = CODE + (words.len() as u32) * 4;
                if let Some(op) = decode_arm(w, pc)
                    && !arm_ends_trace(&op)
                {
                    words.push(w);
                }
            }
            words.push(B_NEXT_ARM);
            let mut code = Vec::with_capacity(words.len() * 4);
            for w in &words {
                code.extend_from_slice(&w.to_le_bytes());
            }
            let mut regs = [0u32; 15];
            for (i, r) in regs.iter_mut().enumerate().take(13) {
                *r = match rng.u32() & 3 {
                    0 => DATA + (rng.u32() & 0x3ff) * 4 + (i as u32) * 4,
                    1 => rng.u32() & 0xff,
                    2 => DATA + 0xfff8 + (rng.u32() & 0xf),
                    _ => rng.u32(),
                };
            }
            regs[13] = DATA + 0x8000;
            let end = CODE + (words.len() as u32) * 4;
            assert_same_arm(&code, &regs, end);
        }
    }

    #[test]
    fn jit_fuzz_straight_line() {
        const OPS: usize = 40;
        for seed in 1..=2000u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let mut code = Vec::with_capacity(OPS * 2);
            while code.len() < OPS * 2 {
                let w = rng.u16();
                let pc = CODE + code.len() as u32;
                if let Some(Decoded::Straight(_)) = decode(w, pc) {
                    code.extend_from_slice(&w.to_le_bytes());
                }
            }
            let mut regs = [0u32; 15];
            for (i, r) in regs.iter_mut().enumerate().take(13) {
                *r = match rng.u32() & 3 {
                    0 => DATA + (rng.u32() & 0x3ff) * 4 + (i as u32) * 4,
                    1 => rng.u32() & 0xff,
                    2 => DATA + 0xfff8 + (rng.u32() & 0xf),
                    _ => rng.u32(),
                };
            }
            regs[13] = DATA + 0x8000;
            let end = CODE + (OPS as u32) * 2;
            assert_same(&code, &regs, end);
        }
    }

    /// MUL and MLA against the interpreter, with and without the S bit.
    ///
    /// The JIT used to decline every multiply: 데빌메이크라이 put 99.9% of all
    /// its fallbacks on them. Compiling them has to leave the arithmetic and
    /// the flags exactly where the interpreter left them, which is the whole
    /// point of these.
    #[test]
    fn jit_arm_multiply_matches_the_interpreter() {
        let code = arm(&[
            0xe0000291, // mul   r0, r1, r2
            0xe0100291, // muls  r0, r1, r2
            0xe0203291, // mla   r0, r1, r2, r3
            0xe0303291, // mlas  r0, r1, r2, r3
        ]);
        let mut regs = [0u32; 15];
        regs[1] = 0xdead_beef;
        regs[2] = 0x0001_2345;
        regs[3] = 0x7fff_ffff;
        regs[13] = DATA + 0x8000;
        assert_same_arm(&code, &regs, CODE + 16);
    }

    /// The S bit on MUL keeps V and clears C, where the long forms clear both.
    /// A run that starts with every flag set is what tells the two apart.
    #[test]
    fn jit_arm_multiply_flags_match_from_all_flags_set() {
        let code = arm(&[
            0xe3a00000, // mov  r0, #0
            0xe3500000, // cmp  r0, #0        (sets Z, and C)
            0xe0100291, // muls r0, r1, r2    -> result zero: Z set, C cleared, V kept
            0xe2a04000, // adc  r4, r0, #0    (reads C back out)
        ]);
        let mut regs = [0u32; 15];
        regs[1] = 0x8000_0000;
        regs[2] = 0x0000_0000;
        regs[13] = DATA + 0x8000;
        assert_same_arm(&code, &regs, CODE + 16);
    }

    /// The four long forms, signed and unsigned, accumulating and not.
    #[test]
    fn jit_arm_multiply_long_matches_the_interpreter() {
        let code = arm(&[
            0xe0810392, // umull r0, r1, r2, r3
            0xe0910392, // umulls r0, r1, r2, r3
            0xe0c10392, // smull r0, r1, r2, r3
            0xe0d10392, // smulls r0, r1, r2, r3
        ]);
        let mut regs = [0u32; 15];
        regs[2] = 0xffff_fffe; // -2 signed, huge unsigned: the two differ
        regs[3] = 0x0000_0003;
        regs[13] = DATA + 0x8000;
        assert_same_arm(&code, &regs, CODE + 16);
    }

    /// The accumulating long forms read the destination pair back in, so what
    /// they carry matters as much as what they multiply.
    #[test]
    fn jit_arm_multiply_long_accumulate_matches_the_interpreter() {
        let code = arm(&[
            0xe0a10392, // umlal r0, r1, r2, r3
            0xe0b10392, // umlals r0, r1, r2, r3
            0xe0e10392, // smlal r0, r1, r2, r3
            0xe0f10392, // smlals r0, r1, r2, r3
        ]);
        let mut regs = [0u32; 15];
        regs[0] = 0xffff_ffff; // the low half carries, so the add crosses words
        regs[1] = 0x0000_0001;
        regs[2] = 0x8000_0000;
        regs[3] = 0x0000_0002;
        regs[13] = DATA + 0x8000;
        assert_same_arm(&code, &regs, CODE + 16);
    }

    /// A multiply whose condition fails writes nothing - not the destination,
    /// not the flags.
    #[test]
    fn jit_arm_multiply_respects_its_condition() {
        let code = arm(&[
            0xe3a00001, // mov   r0, #1
            0xe3500000, // cmp   r0, #0     -> NE
            0x00100291, // muleq r0, r1, r2 (not taken)
            0x10100291, // mulne r0, r1, r2 (taken)
        ]);
        let mut regs = [0u32; 15];
        regs[1] = 0x0000_1234;
        regs[2] = 0x0000_0010;
        regs[13] = DATA + 0x8000;
        assert_same_arm(&code, &regs, CODE + 16);
    }

    /// A multiply naming r15 is left to the interpreter rather than compiled,
    /// and the two must still agree on what it did.
    #[test]
    fn jit_arm_multiply_naming_pc_matches_the_interpreter() {
        let code = arm(&[
            0xe000029f, // mul r0, pc, r2   (rm == 15)
            0xe1a00000, // nop
        ]);
        let mut regs = [0u32; 15];
        regs[2] = 0x0000_0003;
        regs[13] = DATA + 0x8000;
        assert_same_arm(&code, &regs, CODE + 8);
    }

    /// The point of all this: a multiply is compiled rather than handed back.
    /// The frontend answering `Some` is what stops the trace exiting for one
    /// interpreted step, which is where the fallbacks were going.
    #[test]
    fn jit_arm_multiply_is_compiled_not_declined() {
        use super::arm_frontend::decode_arm;

        for inst in [
            0xe0000291u32, // mul
            0xe0100291,    // muls
            0xe0203291,    // mla
            0xe0810392,    // umull
            0xe0d10392,    // smulls
            0xe0a10392,    // umlal
            0xe0f10392,    // smlals
        ] {
            assert!(decode_arm(inst, CODE).is_some(), "{inst:#010x} was declined");
        }

        // Still declined: r15 anywhere, and the unconditional space.
        for inst in [
            0xe000029fu32, // mul r0, pc, r2
            0xe081039fu32, // umull with rm == 15
            0xe08f0392u32, // umull with rdhi == 15
            0xf0000291u32, // cond 0xf is not a multiply
        ] {
            assert!(decode_arm(inst, CODE).is_none(), "{inst:#010x} should be left alone");
        }
    }
}

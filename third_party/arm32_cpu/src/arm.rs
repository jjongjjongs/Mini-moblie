use log::*;

use crate::util::arm::*;
use crate::util::bit::{combine64, split64, BitUtilExt};

use crate::exception::Exception;
use crate::mode::Mode;
use crate::reg::{self, cpsr, Reg};
use crate::{Cpu, Memory};

#[derive(Clone, Copy, PartialEq, Debug)]
enum Instruction {
    BranchEx, // Branch (and link, for BLX) and exchange (i.e. switch to THUMB)
    Branch,
    Clz,
    DspMultiply,   // ARMv5TE SMLAxy, SMLAWy, SMULWy, SMLALxy, SMULxy
    SaturatingAdd, // ARMv5TE QADD, QSUB, QDADD, QDSUB
    DataProc0,
    DataProc1,
    DataProc2,
    PsrImm,
    PsrReg,
    Multiply,
    MulLong,
    SingleXferI, // Single data transfer, immediate offset
    SingleXferR, // Single data transfer, register offset
    HwSgnXferR,  // Halfword and signed, register offset
    HwSgnXferI,  // Halfword and signed, immediate offset
    BlockXfer,
    Swap,
    SoftwareInt,
    CoprocReg,
    Undefined,
}

const INST_MATCH_ORDER: [Instruction; 21] = [
    Instruction::Branch,
    Instruction::BranchEx,
    Instruction::Clz,
    Instruction::Swap,
    Instruction::PsrImm,
    Instruction::PsrReg,
    Instruction::DspMultiply,
    Instruction::SaturatingAdd,
    Instruction::DataProc0,
    Instruction::DataProc1,
    Instruction::DataProc2,
    Instruction::Multiply,
    Instruction::MulLong,
    Instruction::SingleXferI,
    Instruction::SingleXferR,
    Instruction::HwSgnXferR,
    Instruction::HwSgnXferI,
    Instruction::BlockXfer,
    Instruction::SoftwareInt,
    Instruction::CoprocReg,
    Instruction::Undefined,
];

impl Instruction {
    #[inline]
    #[rustfmt::skip]
    fn pattern(self) -> (u32, u32) {
        use self::Instruction::*;
        match self {
            BranchEx    => (0x0fff_ffd0, 0x012f_ff10),
            Branch      => (0x0e00_0000, 0x0a00_0000),
            Clz         => (0x0fff_0ff0, 0x016f_0f10),
            DspMultiply => (0x0f90_0090, 0x0100_0080),
            SaturatingAdd => (0x0f90_0ff0, 0x0100_0050),
            DataProc0   => (0x0e00_0010, 0x0000_0000),
            DataProc1   => (0x0e00_0090, 0x0000_0010),
            DataProc2   => (0x0e00_0000, 0x0200_0000),
            PsrImm      => (0x0fb0_0000, 0x0320_0000),
            PsrReg      => (0x0f90_0ff0, 0x0100_0000),
            Multiply    => (0x0fc0_00f0, 0x0000_0090),
            MulLong     => (0x0f80_00f0, 0x0080_0090),
            SingleXferI => (0x0e00_0000, 0x0400_0000),
            SingleXferR => (0x0e00_0010, 0x0600_0000),
            HwSgnXferR  => (0x0e40_0f90, 0x0000_0090),
            HwSgnXferI  => (0x0e40_0090, 0x0040_0090),
            BlockXfer   => (0x0e00_0000, 0x0800_0000),
            Swap        => (0x0fb0_0ff0, 0x0100_0090),
            SoftwareInt => (0x0f00_0000, 0x0f00_0000),
            CoprocReg   => (0x0f00_0010, 0x0e00_0010),
            Undefined   => (0x0000_0000, 0x0000_0000),
        }
    }

    fn decode(inst: u32) -> Instruction {
        for typ in INST_MATCH_ORDER.iter() {
            let (mask, test) = typ.pattern();
            if inst.mask_match(mask, test) {
                return *typ;
            }
        }
        Instruction::Undefined
    }
}

impl Cpu {
    /// Executes one instruction and returns whether the CPU should continue
    /// executing.
    pub(crate) fn execute_arm(&mut self, mmu: &mut impl Memory) -> bool {
        let pc = self.reg[reg::PC];
        let inst = mmu.r32(pc);
        let inst_type = self::Instruction::decode(inst);

        let cond = inst.extract(28, 4);
        let cpsr = self.reg[reg::CPSR];

        {
            let cflags = cpsr.extract(28, 4);
            trace!(
                "ARM: pc: {:#010x}, inst: {:#010x}, cond: {:#04x}, cflags: {:04b}",
                pc,
                inst,
                cond,
                cflags
            );
            let inst_type = Instruction::decode(inst);
            trace!("Instruction: {:?}", inst_type);
        }

        self.reg[reg::PC] = self.reg[reg::PC].wrapping_add(4);

        if !cond_met(cond, cpsr) {
            trace!("cond not met");
            return true;
        }

        use self::Instruction::*;
        match inst_type {
            BranchEx => {
                let rn = inst.extract(0, 4) as Reg;
                let new_pc = self.reg[rn];
                // BLX (register) is BX with bit 5 set: it also links, to the
                // word after itself. The target is read first, so `blx lr`
                // still goes where lr pointed.
                if inst.get_bit(5) != 0 {
                    self.reg[reg::LR] = pc.wrapping_add(4);
                }
                self.reg[reg::PC] = new_pc & !1u32;
                // maybe switch to thumb mode
                self.reg[reg::CPSR] |= new_pc.get_bit(0) << cpsr::T;
            }
            Branch => {
                let offset = inst.extract(0, 24);
                // Shift up to sign extend
                // shift right by 6 (instead of 8) to multiply by 4
                let s_offset = ((offset << 8) as i32 >> 6) as u32;

                if cond == 0b1111 {
                    // blx
                    let h = inst.get_bit(24);

                    let s_offset = s_offset | (h << 1);

                    self.reg[reg::PC] = pc.wrapping_add(s_offset).wrapping_add(8);
                    self.reg[reg::LR] = pc.wrapping_add(4);
                    self.reg[reg::CPSR] |= 1 << cpsr::T;
                } else {
                    let l = inst.get_bit(24);

                    self.reg[reg::PC] = pc.wrapping_add(s_offset).wrapping_add(8);
                    if l != 0 {
                        self.reg[reg::LR] = pc.wrapping_add(4);
                    }
                }
            }
            Clz => {
                let rm = inst.extract(0, 4) as Reg;
                let rd = inst.extract(12, 4) as Reg;

                if rm == reg::PC || rd == reg::PC {
                    return false;
                }

                self.reg[rd] = self.reg[rm].leading_zeros();
            }
            DspMultiply => {
                // The ARMv5TE signed multiplies on halfwords. Read as the
                // data-processing word they would otherwise fall into, a
                // `smulbb` left its destination as it was: 크림슨하트 indexes
                // its equipment table with one (0x11a07c) and looked up an
                // item that was not there.
                let rd = inst.extract(16, 4) as Reg;
                let rn = inst.extract(12, 4) as Reg;
                let rs = inst.extract(8, 4) as Reg;
                let rm = inst.extract(0, 4) as Reg;
                if [rd, rn, rs, rm].contains(&reg::PC) {
                    return false;
                }

                let half = |value: u32, top: bool| -> i32 {
                    if top {
                        (value >> 16) as i16 as i32
                    } else {
                        value as i16 as i32
                    }
                };
                let x = inst.get_bit(5) != 0;
                let y = inst.get_bit(6) != 0;
                let (m, s_) = (self.reg[rm], self.reg[rs]);

                match inst.extract(21, 2) {
                    // SMLAxy: Rd = Rm.x * Rs.y + Rn, Q on overflow.
                    0b00 => {
                        let product = half(m, x) * half(s_, y);
                        let (sum, overflow) = product.overflowing_add(self.reg[rn] as i32);
                        self.reg[rd] = sum as u32;
                        if overflow {
                            self.reg[reg::CPSR] |= 1 << 27;
                        }
                    }
                    // SMLAWy (x clear) and SMULWy (x set): the top 32 bits of
                    // the 48-bit Rm * Rs.y.
                    0b01 => {
                        let product = ((m as i32 as i64 * half(s_, y) as i64) >> 16) as i32;
                        if x {
                            self.reg[rd] = product as u32;
                        } else {
                            let (sum, overflow) = product.overflowing_add(self.reg[rn] as i32);
                            self.reg[rd] = sum as u32;
                            if overflow {
                                self.reg[reg::CPSR] |= 1 << 27;
                            }
                        }
                    }
                    // SMLALxy: RdHi:RdLo += Rm.x * Rs.y.
                    0b10 => {
                        let accumulator = combine64(self.reg[rd], self.reg[rn]) as i64;
                        let sum = accumulator.wrapping_add((half(m, x) * half(s_, y)) as i64);
                        let (hi, lo) = split64(sum as u64);
                        self.reg[rd] = hi;
                        self.reg[rn] = lo;
                    }
                    // SMULxy: Rd = Rm.x * Rs.y.
                    _ => {
                        self.reg[rd] = (half(m, x) * half(s_, y)) as u32;
                    }
                }
            }
            SaturatingAdd => {
                let rn = inst.extract(16, 4) as Reg;
                let rd = inst.extract(12, 4) as Reg;
                let rm = inst.extract(0, 4) as Reg;
                if [rd, rn, rm].contains(&reg::PC) {
                    return false;
                }

                let mut saturated = false;
                let mut saturate = |value: i64| -> i32 {
                    if value > i32::MAX as i64 {
                        saturated = true;
                        i32::MAX
                    } else if value < i32::MIN as i64 {
                        saturated = true;
                        i32::MIN
                    } else {
                        value as i32
                    }
                };
                let m = self.reg[rm] as i32 as i64;
                let n = self.reg[rn] as i32 as i64;
                let result = match inst.extract(21, 2) {
                    0b00 => saturate(m + n),
                    0b01 => saturate(m - n),
                    0b10 => {
                        let doubled = saturate(2 * n) as i64;
                        saturate(m + doubled)
                    }
                    _ => {
                        let doubled = saturate(2 * n) as i64;
                        saturate(m - doubled)
                    }
                };
                self.reg[rd] = result as u32;
                if saturated {
                    self.reg[reg::CPSR] |= 1 << 27;
                }
            }
            DataProc0 | DataProc1 | DataProc2 => {
                let i = inst.get_bit(25);
                let s = inst.get_bit(20);
                let r = inst.get_bit(4);

                let c = cpsr.get_bit(cpsr::C);
                let v = cpsr.get_bit(cpsr::V);

                let opcode = inst.extract(21, 4);

                let rn = inst.extract(16, 4) as Reg;
                let rd = inst.extract(12, 4) as Reg;

                // Three modes:
                let (valm, shift_carry) = if inst_type == DataProc0 || inst_type == DataProc1 {
                    debug_assert!((r == 1) == (inst_type == DataProc1));
                    let rm = inst.extract(0, 4) as Reg;
                    let shift_type = inst.extract(5, 2);

                    let shift = if inst_type == DataProc0 {
                        inst.extract(7, 5)
                    } else {
                        let rs = inst.extract(8, 4) as Reg;
                        debug_assert!(rs <= 14u8);

                        self.reg[rs] & 0xffu32
                    };

                    let valm = self.reg[rm].wrapping_add(((rm == reg::PC) as u32) * (4 + 4 * r));

                    if r == 0 && shift == 0 {
                        arg_shift0(valm, shift_type, c)
                    } else if shift != 0 {
                        arg_shift(valm, shift, shift_type)
                    } else {
                        // [Rs] == 0, so we do nothing
                        (valm, c)
                    }
                } else {
                    let shift = inst.extract(8, 4) * 2;
                    let imm = inst.extract(0, 8);
                    imm.shift_ror(shift)
                };

                let valn = self.reg[rn].wrapping_add(if rn == reg::PC {
                    4 + 4 * (i == 0 && r == 1) as u32
                } else {
                    0
                });

                // execute the instruction now
                let (res, new_v, new_c) = match opcode {
                    0x0 /* AND */ |
                    0x8 /* TST */ => (valn & valm, v, shift_carry),
                    0x1 /* EOR */ |
                    0x9 /* TEQ */ => (valn ^ valm, v, shift_carry),
                    0x2 /* SUB */ |
                    0xA /* CMP */ => valn.sub_flags(valm, 0),
                    0x3 /* RSB */ => valm.sub_flags(valn, 0),
                    0x4 /* ADD */ |
                    0xB /* CMN */ => valn.add_flags(valm, 0),
                    0x5 /* ADC */ => valn.add_flags(valm, c),
                    0x6 /* SBC */ => valn.sub_flags(valm, 1-c),
                    0x7 /* RSC */ => valm.sub_flags(valn, 1-c),
                    0xC /* ORR */ => (valn | valm, v, shift_carry),
                    0xD /* MOV */ => (valm, v, shift_carry),
                    0xE /* BIC */ => (valn & !valm, v, shift_carry),
                    0xF /* MVN */ => (!valm, v, shift_carry),
                    _ => unreachable!(),
                };

                if s == 1 {
                    if rd != reg::PC {
                        let new_z = (res == 0) as u32;
                        let new_n = res.is_neg() as u32;
                        let new_flags = build_flags(new_v, new_c, new_z, new_n);
                        self.reg[reg::CPSR] = self.reg[reg::CPSR].set_bit(28, 4, new_flags);
                    } else {
                        self.reg[reg::CPSR] = self.reg[reg::SPSR];
                        self.reg.update_bank();
                    }
                }

                match opcode {
                    0x8..=0xB => (), // no writeback
                    _ => self.reg[rd] = res,
                }
            }
            PsrImm | PsrReg => {
                let p = inst.get_bit(22);
                let rs = if p == 0 { reg::CPSR } else { reg::SPSR };

                let op = inst.get_bit(21);

                if op == 0 {
                    // Move psr to rd
                    let rd = inst.extract(12, 4) as Reg;
                    self.reg[rd] = self.reg[rs];
                } else {
                    let i = inst.get_bit(25);
                    let f = inst.get_bit(19);
                    let c = inst.get_bit(16);

                    // user mode can't change the control bits
                    let ctrl = ((self.reg.mode() != Mode::User) as u32) * c;

                    let mask = 0xf000_0000 * f + 0x0000_00ff * ctrl;

                    let val = if i == 0 {
                        let rm = inst.extract(0, 4) as Reg;
                        self.reg[rm]
                    } else {
                        let rot = inst.extract(8, 4) * 2;
                        let imm = inst.extract(0, 8);
                        imm.rotate_right(rot)
                    };

                    let cur = self.reg[rs];
                    self.reg[rs] = (cur & !mask) | val & mask;
                    if rs == reg::CPSR {
                        self.reg.update_bank();
                    }
                };
            }
            Multiply => {
                let a = inst.get_bit(21);
                let s = inst.get_bit(20);

                let rd = inst.extract(16, 4) as Reg;
                let rn = inst.extract(12, 4) as Reg;
                let rs = inst.extract(8, 4) as Reg;
                let rm = inst.extract(0, 4) as Reg;

                let res = self.reg[rm]
                    .wrapping_mul(self.reg[rs])
                    .wrapping_add(if a == 0 { 0 } else { self.reg[rn] });

                self.reg[rd] = res;

                if s == 1 {
                    let v = cpsr.get_bit(cpsr::V);
                    let new_z = (res == 0) as u32;
                    let new_n = res.get_bit(31);
                    let new_flags = build_flags(v, 0, new_z, new_n);

                    self.reg[reg::CPSR] = self.reg[reg::CPSR].set_bit(28, 4, new_flags);
                }
            }
            MulLong => {
                let u = inst.get_bit(22);
                let a = inst.get_bit(21);
                let s = inst.get_bit(20);

                let rdhi = inst.extract(16, 4) as Reg;
                let rdlo = inst.extract(12, 4) as Reg;
                let rs = inst.extract(8, 4) as Reg;
                let rm = inst.extract(0, 4) as Reg;

                let res: u64 = if u == 0 {
                    let vs = self.reg[rs];
                    let vm = self.reg[rm];

                    let prod = (vs as u64) * (vm as u64);
                    prod.wrapping_add(if a == 0 {
                        0u64
                    } else {
                        combine64(self.reg[rdhi], self.reg[rdlo])
                    })
                } else {
                    let vs = self.reg[rs] as i32;
                    let vm = self.reg[rm] as i32;

                    let prod = (vs as i64) * (vm as i64);
                    prod.wrapping_add(if a == 0 {
                        0i64
                    } else {
                        combine64(self.reg[rdhi], self.reg[rdlo]) as i64
                    }) as u64
                };

                let (reshi, reslo) = split64(res);
                self.reg[rdhi] = reshi;
                self.reg[rdlo] = reslo;

                if s != 0 {
                    let new_z = (res == 0) as u32;
                    let new_n = reshi.get_bit(31);
                    let new_flags = build_flags(0, 0, new_z, new_n);

                    self.reg[reg::CPSR] = self.reg[reg::CPSR].set_bit(28, 4, new_flags);
                }
            }
            SingleXferI | SingleXferR => {
                let p = inst.get_bit(24);
                let u = inst.get_bit(23);
                let b = inst.get_bit(22);
                let w = inst.get_bit(21);
                let l = inst.get_bit(20);

                let rn = inst.extract(16, 4) as Reg;
                let rd = inst.extract(12, 4) as Reg;

                let offset = if inst_type == SingleXferI {
                    inst.extract(0, 12)
                } else {
                    // We use the same logic here as for DataProc0
                    let shift = inst.extract(7, 5);
                    let shift_type = inst.extract(5, 2);

                    let rm = inst.extract(0, 4) as Reg;

                    let valm = self.reg[rm];

                    let (shifted, _) = if shift == 0 {
                        let c = cpsr.get_bit(cpsr::C);
                        arg_shift0(valm, shift_type, c)
                    } else {
                        arg_shift(valm, shift, shift_type)
                    };
                    shifted
                };

                let base = self.reg[rn].wrapping_add(((rn == reg::PC) as u32) * 4);
                let post_addr = if u == 0 {
                    base.wrapping_sub(offset)
                } else {
                    base.wrapping_add(offset)
                };

                let addr = if p == 0 { base } else { post_addr };

                if l == 0 {
                    // store
                    let val = self.reg[rd].wrapping_add(((rd == reg::PC) as u32) * 8);
                    if b == 0 {
                        // force alignment of the store
                        mmu.w32(addr, val);
                    } else {
                        mmu.w8(addr, val as u8);
                    };
                } else {
                    let loaded = if b == 0 {
                        mmu.r32(addr)
                    } else {
                        mmu.r8(addr) as u32
                    };

                    if rd == reg::PC {
                        // `ldr pc, [...]` interworks on ARMv5T+: bit 0 of the
                        // loaded value selects Thumb and is cleared from the
                        // branch target. This is how the firmware's ELF PLT
                        // reaches an (odd) Thumb import trampoline.
                        self.reg[reg::CPSR] = (self.reg[reg::CPSR] & !(1u32 << cpsr::T))
                            | (loaded.get_bit(0) << cpsr::T);
                        self.reg[rd] = loaded & !1u32;
                    } else {
                        self.reg[rd] = loaded;
                    }
                };

                // post-indexing implies writeback
                // make sure we don't overwrite rd if it was a load
                if (p == 0 || w == 1) && (rd != rn || l == 0) {
                    self.reg[rn] = post_addr;
                }
            }
            HwSgnXferR | HwSgnXferI => {
                let p = inst.get_bit(24);
                let u = inst.get_bit(23);
                let w = inst.get_bit(21);
                let l = inst.get_bit(20);

                let s = inst.get_bit(6);
                let h = inst.get_bit(5);

                let rn = inst.extract(16, 4) as Reg;
                let rd = inst.extract(12, 4) as Reg;

                let offset = if inst_type == HwSgnXferR {
                    let rn = inst.extract(0, 4) as Reg;
                    self.reg[rn]
                } else {
                    (inst.extract(8, 4) << 4) | inst.extract(0, 4)
                };

                let base = self.reg[rn].wrapping_add(((rn == reg::PC) as u32) * 4);
                let post_addr = if u == 0 {
                    base.wrapping_sub(offset)
                } else {
                    base.wrapping_add(offset)
                };

                let addr = if p == 0 { base } else { post_addr };

                if l == 0 && s == 1 {
                    // ARMv5TE LDRD (h clear) and STRD (h set): Rd and Rd+1,
                    // a doubleword at a word-aligned address. Read as a
                    // halfword store, an `ldrd` loaded nothing and an `strd`
                    // wrote half of one register.
                    let rd2 = (rd + 1) & 0xf;
                    let addr = addr & !3;
                    if h == 0 {
                        let (low, high) = (mmu.r32(addr), mmu.r32(addr.wrapping_add(4)));
                        self.reg[rd] = low;
                        self.reg[rd2] = high;
                    } else {
                        mmu.w32(addr, self.reg[rd]);
                        mmu.w32(addr.wrapping_add(4), self.reg[rd2]);
                    }
                } else if l == 0 {
                    // store
                    debug_assert!(s == 0 && h == 1);
                    let val = self.reg[rd].wrapping_add(((rd == reg::PC) as u32) * 8);
                    mmu.w16(addr & !1, val as u16);
                } else {
                    self.reg[rd] = match (s, h) {
                        (0, 0) /* SWP */ => unreachable!(),
                        (0, 1) /* halfword load */  => mmu.r16(addr & !1) as u32,
                        (1, 0) /* signed byte */    => mmu.r8(addr) as i8 as u32,
                        (1, 1) /* signed half */    => mmu.r16(addr & !1) as i16 as u32,
                        _ => unreachable!()
                    };
                };

                // post-indexing implies writeback
                // make sure we don't overwrite rd if it was a load
                // An LDRD that loads its own base keeps what it loaded.
                let loads_base = l == 0 && s == 1 && h == 0 && (rd == rn || ((rd + 1) & 0xf) == rn);
                if (p == 0 || w == 1) && (rd != rn || l == 0) && !loads_base {
                    self.reg[rn] = post_addr;
                }
            }
            BlockXfer => {
                let p = inst.get_bit(24);
                let u = inst.get_bit(23);
                let s = inst.get_bit(22);
                let w = inst.get_bit(21);
                let l = inst.get_bit(20);

                let rn = inst.extract(16, 4) as Reg;

                let reglist = inst.extract(0, 16);

                // FIXME: implement S bit correctly
                // FIXME: if reglist is empty apparently theres weird behaviour
                //        ignore this for now
                let total = reglist.count_ones();

                let orig_base = self.reg[rn];
                let base = orig_base;

                let post_addr = if u == 0 {
                    base.wrapping_sub(total * 4)
                } else {
                    base.wrapping_add(total * 4)
                };

                let addr = if u == 0 { post_addr } else { base };

                // If we are going up, and pre-incrementing,
                // or going down, and post-decrementing,
                // then we will be using the range [addr+4, addr+total*4+4]
                let pre_incr = (p == u) as u32;

                let mut rem = reglist;
                if s == 0 || (rem & (1 << reg::PC)) != 0 {
                    if w == 1 {
                        self.reg[rn] = post_addr;
                    }

                    for i in 0..16 {
                        if rem == 0 {
                            break;
                        }
                        let r = rem.trailing_zeros() as Reg;
                        let idx_addr = addr.wrapping_add((i + pre_incr) * 4);
                        if l == 0 {
                            // store
                            let val = if r == reg::PC {
                                pc.wrapping_add(12)
                            } else if r == rn && w == 1 && i == 0 {
                                orig_base
                            } else {
                                self.reg[r]
                            };
                            mmu.w32(idx_addr, val);
                        } else {
                            // load
                            let loaded = mmu.r32(idx_addr);
                            self.reg[r] = loaded;
                            if r == reg::PC && s == 1 {
                                self.reg[reg::CPSR] = self.reg[reg::SPSR];
                                self.reg.update_bank();
                            } else if r == reg::PC {
                                // `ldm ..., {..., pc}` interworks on ARMv5T+,
                                // as `ldr pc` does: an ARM function's
                                // `pop {r3, pc}` back to a Thumb caller (an odd
                                // return address) continues in Thumb.
                                self.reg[reg::CPSR] = (self.reg[reg::CPSR] & !(1u32 << cpsr::T))
                                    | (loaded.get_bit(0) << cpsr::T);
                                self.reg[reg::PC] = loaded & !1u32;
                            }
                        };
                        rem -= 1u32 << r;
                    }
                } else {
                    for i in 0..16 {
                        if rem == 0 {
                            break;
                        }
                        let r = rem.trailing_zeros() as Reg;
                        let idx_addr = addr.wrapping_add((i + pre_incr) * 4);
                        if l == 0 {
                            // store
                            let val = self.reg.get(0, r);
                            mmu.w32(idx_addr, val);
                        } else {
                            // load
                            let val = mmu.r32(idx_addr);
                            self.reg.set(0, r, val);
                        };
                        rem -= 1u32 << r;
                    }
                }
            }
            Swap => {
                let b = inst.get_bit(22);

                let rn = inst.extract(16, 4) as Reg;
                let rd = inst.extract(12, 4) as Reg;
                let rm = inst.extract(0, 4) as Reg;

                // If it is not a byte operation then force word align
                let addr = self.reg[rn] & !((1 - b) * 3);

                let val = match b {
                    0 => mmu.r32(addr),
                    1 => mmu.r8(addr) as u32,
                    _ => unreachable!(),
                };
                let oval = self.reg[rm];
                match b {
                    0 => mmu.w32(addr, oval),
                    1 => mmu.w8(addr, oval as u8),
                    _ => unreachable!(),
                };

                self.reg[rd] = val;
            }
            SoftwareInt => {
                self.exception(Exception::Software);
            }
            CoprocReg => {
                let cpopc = inst.extract(21, 3);
                let d = inst.get_bit(20);
                let cn = inst.extract(16, 4);
                let rd = inst.extract(12, 4) as Reg;
                let pn = inst.extract(8, 4);
                let cpinf = inst.extract(5, 3);
                let cm = inst.extract(0, 4);

                if d == 0 {
                    info!(
                        "Writing {:010x?} to P{},C{},C{},{}, cpinfo {}, mode: {:?}",
                        self.reg[rd],
                        pn,
                        cn,
                        cm,
                        cpopc,
                        cpinf,
                        self.mode()
                    );
                } else {
                    info!(
                        "Reading to R{} from P{},C{},C{},{}, cpinfo {}, mode: {:?}",
                        rd,
                        pn,
                        cn,
                        cm,
                        cpopc,
                        cpinf,
                        self.mode()
                    );
                    self.reg[rd] = 0;
                }
            }
            Undefined => return false,
        };

        true
    }
}

#[cfg(test)]
mod test {
    use super::*;
    #[test]
    #[rustfmt::skip]
    fn test_decode() {
        use super::Instruction::*;

        macro_rules! check (
            ($inst: expr, $val: expr) => {
                assert_eq!($inst, Instruction::decode($val));
            }
        );
        check!(BranchEx,    0xE12F_FF1C);
        check!(BranchEx,    0xE12F_FF32);
        check!(Branch,      0xEB00_00F8);
        check!(Clz,         0xE16F_6F12);
        check!(DataProc0,   0xE1A0_816C);
        check!(DataProc1,   0xE092_3011);
        check!(DataProc1,   0xC092_3011);
        check!(DataProc2,   0xE2A2_3AFF);
        check!(PsrImm,      0x1329_F000);
        check!(PsrReg,      0xE10F_A000);
        check!(Multiply,    0x8004_0393);
        check!(MulLong,     0xE083_4192);
        check!(SingleXferI, 0x85C6_7011);
        check!(SingleXferR, 0xB796_5100);
        check!(HwSgnXferR,  0xE10B_00B1);
        check!(HwSgnXferI,  0xE1EB_10B4);
        check!(BlockXfer,   0xE8BF_8006);
        check!(Swap,        0xE10D_1090);
        check!(SoftwareInt, 0xEF00_0000);
        check!(Undefined,   0xE7DE_AD10);
    }

    /// `ldr pc, [...]` must interwork on ARMv5T+: an odd loaded value switches
    /// to Thumb (clearing bit 0), an even one stays ARM. This is the path an ELF
    /// PLT takes to reach a Thumb import trampoline.
    fn ldr_pc_lands_at(target: u32) -> (u32, bool) {
        use crate::ExampleMem;

        // ldr pc, [pc, #0] = 0xE59FF000. In ARM, [pc,#0] here reads word at 8.
        let mut data = [0u8; 12];
        data[0..4].copy_from_slice(&0xE59F_F000u32.to_le_bytes());
        data[8..12].copy_from_slice(&target.to_le_bytes());

        let mut mmu = ExampleMem::new_with_data(&data);
        let mut cpu = Cpu::new();
        cpu.reg_set(Mode::User, reg::PC, 0x00);
        cpu.reg_set(Mode::User, reg::CPSR, 0x10);

        cpu.step(&mut mmu);

        (cpu.reg_get(Mode::User, reg::PC), cpu.thumb_mode())
    }

    #[test]
    fn ldr_pc_interworks_to_thumb_on_odd_target() {
        let (pc, thumb) = ldr_pc_lands_at(0x0000_0201);
        assert_eq!(pc, 0x0000_0200, "bit 0 is cleared from the branch target");
        assert!(thumb, "an odd loaded value selects Thumb");
    }

    /// Runs one ARM word with r0..r4 set as given, over 0x20 bytes of memory
    /// whose words from 0x10 are `memory`; the registers and memory after.
    fn run_one(inst: u32, regs: [u32; 5], memory: [u32; 4]) -> ([u32; 5], [u32; 4], bool) {
        use crate::ExampleMem;

        let mut data = [0u8; 0x20];
        data[0..4].copy_from_slice(&inst.to_le_bytes());
        for (i, word) in memory.iter().enumerate() {
            data[0x10 + 4 * i..0x14 + 4 * i].copy_from_slice(&word.to_le_bytes());
        }

        let mut mmu = ExampleMem::new_with_data(&data);
        let mut cpu = Cpu::new();
        cpu.reg_set(Mode::User, reg::PC, 0x00);
        cpu.reg_set(Mode::User, reg::CPSR, 0x10);
        for (r, value) in regs.iter().enumerate() {
            cpu.reg_set(Mode::User, r as Reg, *value);
        }

        cpu.step(&mut mmu);

        let regs = core::array::from_fn(|r| cpu.reg_get(Mode::User, r as Reg));
        let memory = core::array::from_fn(|i| mmu.r32(0x10 + 4 * i as u32));
        let q = cpu.reg_get(Mode::User, reg::CPSR).get_bit(27) != 0;
        (regs, memory, q)
    }

    #[test]
    fn the_halfword_multiplies_take_the_halves_they_name() {
        // r1 = (-2 << 16) | 3, r2 = (5 << 16) | -4 (0xfffc).
        let (a, b) = (0xfffe_0003, 0x0005_fffc);
        let regs = [0, a, b, 100, 0];

        // smulbb r0, r1, r2: 3 * -4.
        assert_eq!(run_one(0xE160_0281, regs, [0; 4]).0[0], -12i32 as u32);
        // smultb r0, r1, r2: -2 * -4.
        assert_eq!(run_one(0xE160_02A1, regs, [0; 4]).0[0], 8);
        // smultt r0, r1, r2: -2 * 5.
        assert_eq!(run_one(0xE160_02E1, regs, [0; 4]).0[0], -10i32 as u32);
        // smlabb r0, r1, r2, r3: 3 * -4 + 100.
        assert_eq!(run_one(0xE100_3281, regs, [0; 4]).0[0], 88);
        // smulwb r0, r1, r2: (a * -4) >> 16.
        assert_eq!(
            run_one(0xE120_02A1, regs, [0; 4]).0[0],
            ((a as i32 as i64 * -4) >> 16) as u32
        );
        // smlawt r0, r1, r2, r3: ((a * 5) >> 16) + 100.
        assert_eq!(
            run_one(0xE120_32C1, regs, [0; 4]).0[0],
            (((a as i32 as i64 * 5) >> 16) + 100) as u32
        );
        // smlalbb r3, r4, r1, r2: r4:r3 (0:100) + 3 * -4.
        let after = run_one(0xE144_3281, regs, [0; 4]).0;
        assert_eq!((after[4], after[3]), (0, 88));
    }

    #[test]
    fn the_saturating_adds_stop_at_the_ends_and_set_q() {
        let regs = [0, 0x7fff_fff0, 0x20, 0, 0];

        // qadd r0, r1, r2 saturates.
        assert_eq!(
            run_one(0xE102_0051, regs, [0; 4]),
            ([i32::MAX as u32, 0x7fff_fff0, 0x20, 0, 0], [0; 4], true)
        );
        // qsub r0, r1, r2 does not.
        let (after, _, q) = run_one(0xE122_0051, regs, [0; 4]);
        assert_eq!((after[0], q), (0x7fff_ffd0, false));
        // qdadd r0, r1, r2 and qdsub r0, r1, r2 double r2 first.
        assert_eq!(run_one(0xE142_0051, [0, 1, 0x20, 0, 0], [0; 4]).0[0], 0x41);
        assert_eq!(
            run_one(0xE162_0051, [0, 1, 0x20, 0, 0], [0; 4]).0[0],
            -63i32 as u32
        );
    }

    #[test]
    fn a_doubleword_moves_two_registers() {
        // ldrd r2, r3, [r4]
        let (after, _, _) = run_one(
            0xE1C4_20D0,
            [0, 0, 0, 0, 0x10],
            [0x1111_1111, 0x2222_2222, 0, 0],
        );
        assert_eq!((after[2], after[3]), (0x1111_1111, 0x2222_2222));

        // strd r2, r3, [r4, #8]
        let (_, memory, _) = run_one(0xE1C4_20F8, [0, 0, 0xaaaa_aaaa, 0xbbbb_bbbb, 0x10], [0; 4]);
        assert_eq!(memory, [0, 0, 0xaaaa_aaaa, 0xbbbb_bbbb]);
    }

    /// `ldmfd sp!, {r3, pc}` interworks as `ldr pc` does.
    fn ldm_pc_lands_at(target: u32) -> (u32, bool) {
        use crate::ExampleMem;

        // ldmfd sp!, {r3, pc} = 0xE8BD8008, with sp at 0x10 holding r3 and pc.
        let mut data = [0u8; 0x18];
        data[0..4].copy_from_slice(&0xE8BD_8008u32.to_le_bytes());
        data[0x14..0x18].copy_from_slice(&target.to_le_bytes());

        let mut mmu = ExampleMem::new_with_data(&data);
        let mut cpu = Cpu::new();
        cpu.reg_set(Mode::User, reg::PC, 0x00);
        cpu.reg_set(Mode::User, reg::CPSR, 0x10);
        cpu.reg_set(Mode::User, reg::SP, 0x10);

        cpu.step(&mut mmu);

        (cpu.reg_get(Mode::User, reg::PC), cpu.thumb_mode())
    }

    #[test]
    fn ldm_pc_interworks_to_thumb_on_odd_target() {
        let (pc, thumb) = ldm_pc_lands_at(0x0000_0201);
        assert_eq!(pc, 0x0000_0200, "bit 0 is cleared from the return address");
        assert!(thumb, "an odd return address selects Thumb");
    }

    #[test]
    fn ldm_pc_stays_arm_on_even_target() {
        let (pc, thumb) = ldm_pc_lands_at(0x0000_0200);
        assert_eq!(pc, 0x0000_0200);
        assert!(!thumb, "an even return address stays in ARM");
    }

    #[test]
    fn ldr_pc_stays_arm_on_even_target() {
        let (pc, thumb) = ldr_pc_lands_at(0x0000_0200);
        assert_eq!(pc, 0x0000_0200);
        assert!(!thumb, "an even loaded value stays in ARM");
    }

    macro_rules! emutest {
        ($name:ident, $mem_checks: expr) => {
            #[test]
            fn $name() {
                use crate::ExampleMem;

                let prog = include_bytes!(concat!("../tests/data/", stringify!($name), ".bin"));
                let mut mmu = ExampleMem::new_with_data(prog);
                let mut cpu = Cpu::new();
                cpu.reg_set(Mode::User, reg::PC, 0x00);
                cpu.reg_set(Mode::User, reg::CPSR, 0x10);

                while cpu.step(&mut mmu) {}

                for &(addr, val) in ($mem_checks).iter() {
                    assert_eq!(val, mmu.r32(addr), "addr: {:#010x}", addr);
                }
            }
        };
    }

    emutest!(emutest_arm0, [(0x100, 5), (0x104, 0)]);
    emutest!(emutest_arm1, [(0x100, 5), (0x104, 5), (0x108, 5)]);
    emutest!(
        emutest_arm2,
        [(0x100, 6), (0x104, 0x2000_00e1), (0x108, 0xe100_001c)]
    );
    emutest!(emutest_arm3, [(0x100, 64)]);
    emutest!(
        emutest_arm4,
        [
            (0x100, 6),
            (0x104, 0x2000_00e1),
            (0x108, 0xe100_001c),
            (0x10c, 6),
            (0x110, 6 * 0x100),
        ]
    );
    emutest!(
        emutest_arm5,
        [(0x100, 0xf000), (0x104, 0xfff0), (0x108, 0x104)]
    );
    emutest!(
        emutest_arm6,
        [
            (0x1f4, 0xa),
            (0x1f8, 0xc),
            (0x1fc, 0x10),
            (0x200, 6),
            (0x204, 0x200),
        ]
    );
    emutest!(emutest_arm7, [(0x1fc, 1), (0x200, 1), (0x204, 0x200)]);
    emutest!(emutest_arm8, [(0x200, 10), (0x204, 83)]);
    emutest!(emutest_arm9, [(0x200, 55), (0x204, 66), (0x208, 77)]);
    emutest!(emutest_arm10, [(0x100, 24)]);
}

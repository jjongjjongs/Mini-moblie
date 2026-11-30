use alloc::{boxed::Box, collections::BTreeSet, format, string::String, vec, vec::Vec};
use core::{
    mem::{offset_of, size_of},
    pin::Pin,
};
use jvm::{ClassInstance, Jvm, runtime::JavaLangString};

use wie_backend::System;
use wie_core_arm::{Allocator, ArmCore, EmulatedFunction, ResultWriter, SvcId};
use wie_jvm_support::JvmSupport;
use wie_util::{ByteWrite, Result, WieError, read_generic, read_null_terminated_string_bytes, read_null_terminated_table, write_generic};

use java_constants::{FieldAccessFlags, MethodAccessFlags};
use jvm::{JavaType, JavaValue};
use wipi_types::ktf::{
    ExeInterface, ExeInterfaceFunctions, InitParam0, InitParam1, InitParam3, InitParam4, WipiExe,
    java::{JavaClass, JavaClassDescriptor, JavaFieldDefinition, JavaMethodDefinition},
};

use crate::{
    adf::parse_bss_size,
    emulator::IMAGE_BASE,
    runtime::{
        SVC_CATEGORY_INIT, SVC_CATEGORY_MODULE, SVC_CATEGORY_MODULE_CLASS, SVC_CATEGORY_MODULE_JUMP, SVC_CATEGORY_WIPIC,
        java::{
            interface::{
                get_field, get_java_method, get_wipi_jb_interface, java_array_new, java_check_type, java_class_load, java_new, java_throw,
                java_throw_instance, jb_monitor_enter, jb_monitor_exit, map_wide_jump_result,
            },
            jvm_support::{JavaMethodResult, JavaVtable, KtfJvmSupport},
        },
        svc_ids::{InitSvcId, WIPICKernelMethodId, WIPICTableId},
        wipi_c::{interface::get_wipic_knl_interface, register_wipic_svc_handler},
    },
};

pub fn register_init_svc_handler(core: &mut ArmCore, jvm: &Jvm) -> Result<()> {
    core.register_svc_handler(SVC_CATEGORY_MODULE, handle_module_svc, jvm)?;
    core.register_svc_handler(SVC_CATEGORY_MODULE_CLASS, handle_module_class_svc, &())?;
    core.register_svc_handler(SVC_CATEGORY_MODULE_JUMP, handle_module_jump_svc, jvm)?;
    core.register_svc_handler(SVC_CATEGORY_INIT, handle_init_svc, jvm)
}

/// How many slots `MNInterface` is handed out with.
///
/// A guess, and deliberately a loud one: the slots below are the ones a title
/// has asked for, and every other slot answers with a warning naming itself
/// and its arguments, so the next one says what it is in a single run.
const MODULE_INTERFACE_SLOTS: u32 = 256;

/// How many words the host-function table a module's `fn_init` takes is
/// made with. `InitParam4` names the first twelve; titles built on the 2009
/// toolchain reach past them, as far as `+0x50`.
const INIT_PARAM_4_SLOTS: u32 = 24;

/// The word of that table, at `+0x50`, a title asks an object's class of.
const INIT_PARAM_4_OBJECT_CLASS: u32 = 0x50 / size_of::<u32>() as u32;

/// The supervisor-call ids the words of that table no one has named answer
/// to, offset by the word's index - see `unnamed_init_slot`.
const INIT_PARAM_4_UNNAMED: u32 = 0x100;

/// `MNInterface`'s throw, at `+0x20`, which takes the name of the class to
/// throw and a word the module leaves zero.
const MODULE_JAVA_THROW: u32 = 0x20 / size_of::<u32>() as u32;

/// `MNInterface`'s instantiate, at `+0x38`, which takes the class to make one
/// of and answers the instance, or zero.
const MODULE_JAVA_NEW: u32 = 0x38 / size_of::<u32>() as u32;

/// `MNInterface`'s array make, at `+0x3c`, which takes the array's own class
/// and a length - `java_array_new`, the same call the ordinary module makes,
/// which reads the element out of the class's name.
const MODULE_ARRAY_NEW: u32 = 0x3c / size_of::<u32>() as u32;

/// `MNInterface`'s array class, at `+0x6c`, which takes what an array is to be
/// an array of and answers the class [`MODULE_ARRAY_NEW`] takes. A module asks
/// for this one only where the element is a class: an array of primitives
/// names its element by its letter, and goes straight to the make.
const MODULE_ARRAY_CLASS: u32 = 0x6c / size_of::<u32>() as u32;

/// `MNInterface`'s array make of many dimensions, at `+0x74`, which takes the
/// array's own class and how many dimensions to fill in.
///
/// The lengths are not in registers: the stub that reaches this runtime pushes
/// them and leaves the stack it pushed them on in the VM context, because it
/// steps onto the runtime's stack before calling. 텐가이 asks for
/// `new short[2][12]` this way - two dimensions, `0x14` and `0xa` at one of
/// its call sites - and then reads `enemyType[0][0]` straight away, so filling
/// only the outer one leaves it dereferencing a null.
const MODULE_ARRAY_NEW_OF_CLASS: u32 = 0x74 / size_of::<u32>() as u32;

/// An array of `dimensions` dimensions, each filled with the next.
async fn module_multi_array_new(core: &mut ArmCore, jvm: &Jvm, ptr_class: u32, dimensions: u32) -> Result<u32> {
    let saved_stack: u32 = read_generic(core, core.save_context().fp + VM_CONTEXT_SAVED_STACK)?;

    let mut lengths = Vec::with_capacity(dimensions as usize);
    for dimension in 0..dimensions {
        let length: u32 = read_generic(core, saved_stack + dimension * size_of::<u32>() as u32)?;
        lengths.push(length);
    }

    let name = KtfJvmSupport::class_from_raw(core, ptr_class).name()?;
    let element = name
        .strip_prefix('[')
        .ok_or_else(|| WieError::FatalError(format!("a module asked for an array of {name}, which is not an array class")))?;

    tracing::trace!("module array {name} {lengths:?}");

    let array = module_array_of(jvm, element, &lengths).await?;

    Ok(KtfJvmSupport::class_instance_raw(&array))
}

/// What [`module_array_of`] answers, boxed because it calls itself.
type ModuleArray<'a> = Pin<Box<dyn Future<Output = Result<Box<dyn ClassInstance>>> + Send + 'a>>;

/// An array of `element`, `lengths[0]` long, each of its elements an array of
/// the next length, down to the last length given.
///
/// Every dimension the module pushed is filled - the stub pushes as many as
/// the source names. 월드오브드래곤 makes `monsterImage` as
/// `new int[14][8][4]` in its static initializer and writes
/// `monsterImage[0][0][0]` first thing in `inIt`, so stopping at the second
/// left a null where the `int[4]` goes and the title died on a
/// `NullPointerException` before its first frame.
fn module_array_of<'a>(jvm: &'a Jvm, element: &'a str, lengths: &'a [u32]) -> ModuleArray<'a> {
    Box::pin(async move {
        let mut array = match jvm.instantiate_array(element, lengths[0] as _).await {
            Ok(x) => x,
            Err(e) => return Err(JvmSupport::to_wie_err(jvm, e).await),
        };

        let rest = &lengths[1..];
        if rest.is_empty() {
            return Ok(array);
        }

        let inner = element
            .strip_prefix('[')
            .ok_or_else(|| WieError::FatalError(format!("a module asked for {} dimensions of [{element}", lengths.len())))?;

        for index in 0..lengths[0] as usize {
            let sub = module_array_of(jvm, inner, rest).await?;

            if let Err(e) = jvm.store_array(&mut array, index, [JavaValue::Object(Some(sub))]).await {
                return Err(JvmSupport::to_wie_err(jvm, e).await);
            }
        }

        Ok(array)
    })
}

/// `MNInterface`'s primitive array make, at `+0x70`, which takes a type and a
/// length. The type is where that type's letter sits in `InitParam3` - the
/// table of them the ordinary module is handed at `fn_init` - so 텐가이 asks
/// for an array of `0x28`, which is where `int` is.
const MODULE_PRIMITIVE_ARRAY_NEW: u32 = 0x70 / size_of::<u32>() as u32;

/// The letter `java_array_new` takes for the type `InitParam3` keeps at
/// `offset`.
fn module_primitive_element(offset: u32) -> Result<u32> {
    let letter = match offset as usize {
        x if x == offset_of!(InitParam3, boolean) => b'Z',
        x if x == offset_of!(InitParam3, char) => b'C',
        x if x == offset_of!(InitParam3, float) => b'F',
        x if x == offset_of!(InitParam3, double) => b'D',
        x if x == offset_of!(InitParam3, byte) => b'B',
        x if x == offset_of!(InitParam3, short) => b'S',
        x if x == offset_of!(InitParam3, int) => b'I',
        x if x == offset_of!(InitParam3, long) => b'J',
        _ => return Err(WieError::FatalError(format!("a module asked for an array of whatever is at {offset:#x}"))),
    };

    Ok(letter as u32)
}

/// The class of an array of `ptr_class`.
async fn module_array_class(core: &mut ArmCore, jvm: &Jvm, ptr_class: u32) -> Result<u32> {
    let class = KtfJvmSupport::class_from_raw(core, ptr_class);
    let element = class.name()?;

    // `[I` is an array of `I`; `[Ljava/lang/String;` is an array of that class.
    //
    // A one-letter name is not always a primitive. 2007프로야구's classes are
    // named `g`, `h`, `l` and so on, and its own image spells an array of `g`
    // as `[Lg;`. Taken as a primitive, `g` became `[g`, which the array class
    // definition folds to `[G` - a descriptor with no such letter - and the
    // first `new g[6]` panicked on it. A real class has a parent, as every class
    // but `java/lang/Object` does, so a one-letter name with one is a class.
    let primitive = element.len() == 1 && class.parent_class()?.is_none();
    let name = if element.starts_with('[') || primitive {
        format!("[{element}")
    } else {
        format!("[L{element};")
    };

    match jvm.resolve_class(&name).await {
        Ok(x) => KtfJvmSupport::class_definition_raw(&*x.definition),
        Err(e) => Err(JvmSupport::to_wie_err(jvm, e).await),
    }
}

/// `MNInterface`'s class of an object, at `+0x44`.
///
/// Read the way the module reads it - out of the object's first field, which
/// carries its vtable's index - because that is all some of these objects
/// carry. A string constant lives in the module's own image, one word for the
/// pointer to its fields and the fields behind it, with no room for the class
/// pointer this runtime's own objects keep.
const MODULE_OBJECT_CLASS: u32 = 0x44 / size_of::<u32>() as u32;

/// The class of `ptr_instance`, however its object was made.
///
/// `JavaClassInstance` answers this for both kinds - the word beside the
/// fields where an object of this runtime's own making has one, and the
/// vtable index in the first field for an object that a module's image
/// carries.
fn module_object_class(core: &mut ArmCore, ptr_instance: u32) -> Result<u32> {
    Ok(KtfJvmSupport::class_instance_from_raw(core, ptr_instance).class()?.ptr_raw)
}

/// `MNInterface`'s type test, at `+0x48`, which takes a class and an object.
///
/// The module asks this before it stores into an array of objects, and throws
/// `ArrayStoreException` on a no. Walking the object's own class up its
/// parents and the interfaces each names answers it - see
/// `JavaClassDefinition::is_assignable_to`.
const MODULE_IS_INSTANCE: u32 = 0x48 / size_of::<u32>() as u32;

/// Whether `ptr_instance` is one of `ptr_class`.
fn module_is_instance(core: &mut ArmCore, ptr_class: u32, ptr_instance: u32) -> Result<u32> {
    if ptr_instance == 0 {
        return Ok(0);
    }

    // Where the class comes out of an array's record, an array this runtime
    // made of anything but objects leaves it zero - there is no class to name.
    // Nothing is known against the store, so it is allowed.
    if ptr_class == 0 {
        return Ok(1);
    }

    let instance_class = module_object_class(core, ptr_instance)?;
    if KtfJvmSupport::class_from_raw(core, instance_class).is_assignable_to(ptr_class)? {
        return Ok(1);
    }

    let instance_name = KtfJvmSupport::class_from_raw(core, instance_class).name()?;
    let class_name = KtfJvmSupport::class_from_raw(core, ptr_class).name()?;
    tracing::debug!("{instance_name} ({instance_class:#x}) is not a {class_name} ({ptr_class:#x})");

    Ok(0)
}

/// `MNInterface`'s class initializer, at `+0x60`.
///
/// The module asks for this before it touches a class's statics, and only
/// where the class's own record does not already carry
/// [`CLASS_INITIALIZED`] - which is the flag this runtime writes into every
/// class it makes itself, so only the module's own classes ever reach here.
const MODULE_ENSURE_INITIALIZED: u32 = 0x60 / size_of::<u32>() as u32;

/// The bit a `JavaClass` carries once its initializer has run.
const CLASS_INITIALIZED: u16 = 8;

/// Runs a module class's initializer, if the JVM has not run it already.
///
/// The JVM's own initialization is what runs it: this is a class it knows,
/// registered through `fn_get_class`, and asking it again while it is
/// running - which is where the module asks from, inside `<clinit>` itself -
/// answers without running anything a second time.
async fn module_ensure_initialized(core: &mut ArmCore, jvm: &mut Jvm, ptr_class: u32) -> Result<u32> {
    let class = KtfJvmSupport::class_from_raw(core, ptr_class);
    let name = class.name()?;

    tracing::debug!("module class initializer for {name}");

    let resolved = match jvm.resolve_class(&name).await {
        Ok(x) => x,
        Err(e) => return Err(JvmSupport::to_wie_err(jvm, e).await),
    };

    if let Err(e) = jvm.ensure_initialized(&resolved).await {
        return Err(JvmSupport::to_wie_err(jvm, e).await);
    }

    let mut raw: JavaClass = read_generic(core, ptr_class)?;
    raw.unk_flag |= CLASS_INITIALIZED;
    write_generic(core, ptr_class, raw)?;

    Ok(0)
}

/// `MNInterface`'s method lookup, at `+0x64`, which takes a class and a full
/// name - descriptor and name in one string - and answers the method.
const MODULE_GET_METHOD: u32 = 0x64 / size_of::<u32>() as u32;

/// `MNInterface`'s field lookup, at `+0x54`, which takes a class and a full
/// name - descriptor and name in one string - and answers the field, the same
/// record [`get_field`] hands the ordinary module. 테일즈판타지 and its sequel
/// reach for `System.out` this way in their first constructor, and a zero back
/// was read as the field not being there and thrown as `java.lang.Error`.
const MODULE_GET_FIELD: u32 = 0x54 / size_of::<u32>() as u32;

/// `MNInterface`'s class load, at `+0x40`.
///
/// The module's own resolver reads a class reference cell, and where the cell
/// holds an index rather than an address - the same `(index << 1) | 1` a
/// class's parent carries, see [`import_index`] - it takes the name the
/// constant pool keeps at that index and asks for it here, with a word of its
/// own stack to put the class in. Which is `java_class_load`, the call the
/// ordinary module makes for the same thing.
const MODULE_CLASS_LOAD: u32 = 0x40 / size_of::<u32>() as u32;

/// Where a native module's `MNInterface` slot goes in the WIPI C tables.
///
/// O2JAM (`0103034A`) is a relocated module of C, not of compiled Java: it
/// asks for the same `MNInterface` by name, but reads it as one long table of
/// WIPI C, each API in a run of its own. Its veneers reach as far as slot 235.
///
/// From 32 on is the graphics table in its own order - its flush routine
/// (`0x10b154`) is `MC_grpInitContext` (37), `MC_grpGetPixelFromRGB` (54),
/// `MC_grpSetContext` (38), `MC_grpGetScreenFrameBuffer(0)` (34),
/// `MC_grpCopyFrameBuffer` (44) and `MC_grpFlushLcd` (53) in turn, which is
/// graphics 5, 22, 6, 2, 12 and 21. Below 32 are the kernel calls it uses: its
/// frame timer is defined (9), armed for ten milliseconds from its own
/// callback (10) and dropped on exit (11); 27 takes no argument and answers 64
/// bits, the current time; 28 is handed a name, a buffer and its size; and 0 is
/// handed a string, the log. 160 to 170 are the file calls and 173 to 186
/// with 228 and 229 its sound, served from a table of their own (see
/// `WIPICTableId::NativeModule`).
///
/// Its socket calls (116 to 152) and the rest are not known well enough to be
/// served, and answer zero.
fn native_module_target(slot: u32) -> Option<u32> {
    const GRAPHICS: core::ops::Range<u32> = 32..96;
    const FILES: core::ops::RangeInclusive<u32> = 160..=170;
    const SOUND: [u32; 10] = [173, 174, 177, 182, 183, 184, 185, 186, 228, 229];

    if GRAPHICS.contains(&slot) {
        return Some(WIPICTableId::Graphics.function_id((slot - GRAPHICS.start) as u16));
    }
    if FILES.contains(&slot) || SOUND.contains(&slot) {
        return Some(WIPICTableId::NativeModule.function_id(slot as u16));
    }

    let kernel = match slot {
        0 => WIPICKernelMethodId::Printk,
        9 => WIPICKernelMethodId::DefTimer,
        10 => WIPICKernelMethodId::SetTimer,
        11 => WIPICKernelMethodId::UnsetTimer,
        27 => WIPICKernelMethodId::CurrentTime,
        28 => WIPICKernelMethodId::GetSystemProperty,
        _ => return None,
    };

    Some(WIPICTableId::Kernel.function_id(kernel as u16))
}

/// How many words the veneer a native module reached a slot through pushed.
///
/// Its calls go through a veneer that pushes the arguments the slot's address
/// is about to be loaded over and jumps to it. Up to slot 152 that is `r0`
/// alone (`push {r0}; ...; ldr r0, [r0, #off]; mov pc, r0`); from 159 on the
/// offset is too far for an immediate, so `r1` holds it and is pushed as well
/// (`push {r0, r1}; ...; ldr r1, =off; ldr r0, [r0, r1]`).
///
/// Which one it was is read off the veneer itself, found through the `bl` that
/// returns to `lr`. `r1` holding the slot's offset is not proof - O2JAM's
/// `printk` of a zero (`0x109af6`) has `r1` equal to slot 0's offset, and
/// taking that for the second form shifted its stack a word and returned it to
/// `0x8`. That test stays only for a call that did not come through a `bl`.
fn native_veneer_pushes(core: &ArmCore, slot: u32, lr: u32) -> Result<u32> {
    const PUSH_R0: u16 = 0xb401;
    const PUSH_R0_R1: u16 = 0xb403;

    let ret = lr & !1;
    let high: u16 = read_generic(core, ret - 4)?;
    let low: u16 = read_generic(core, ret - 2)?;
    if high & 0xf800 == 0xf000 && low & 0xf800 == 0xf800 {
        let offset = ((((high as u32 & 0x7ff) << 12) | ((low as u32 & 0x7ff) << 1)) << 9) as i32 >> 9;
        let veneer: u16 = read_generic(core, ret.wrapping_add(offset as u32))?;
        match veneer {
            PUSH_R0 => return Ok(1),
            PUSH_R0_R1 => return Ok(2),
            _ => {}
        }
    }

    let offset = slot * size_of::<u32>() as u32;
    Ok(if offset != 0 && core.read_param(1)? == offset { 2 } else { 1 })
}

/// A slot of `MNInterface` called the way a native module calls it.
///
/// `r0` is the slot itself and what the veneer pushed (see
/// [`native_veneer_pushes`]) is on the stack. That is put right, and the call
/// goes on to the WIPI C function the slot stands for - as a tail call, so its
/// own body answers and returns to the module's caller.
fn handle_native_module_svc(core: &mut ArmCore, id: SvcId) -> Result<()> {
    let (_, lr) = core.read_pc_lr()?;
    let first = core.pop_word()?;
    if native_veneer_pushes(core, id.0, lr)? == 2 {
        let second = core.pop_word()?;
        core.write_return_value(&[first, second])?;
    } else {
        core.write_return_value(&[first])?;
    }

    let Some(target) = native_module_target(id.0) else {
        tracing::warn!(
            "stub native MNInterface-{} ({first:#x}, {:#x}, {:#x}, {:#x}) from lr={lr:#x}",
            id.0,
            core.read_param(1)?,
            core.read_param(2)?,
            core.read_param(3)?
        );
        core.write_return_value(&[0])?;
        return core.set_next_pc(lr);
    };

    tracing::trace!("native MNInterface-{} as {target:#x} from lr={lr:#x}", id.0);

    let stub = core.make_svc_stub(SVC_CATEGORY_WIPIC, target)?;
    core.set_next_pc(stub)
}

/// A slot of `MNInterface`.
async fn handle_module_svc(core: &mut ArmCore, jvm: &mut Jvm, id: SvcId) -> Result<()> {
    // In a frame of its own, so what the call makes is released once it is
    // back in the title's hands - see `JavaMethodProxy::call`.
    let framed = jvm.try_push_native_frame(Vec::new());
    let result = handle_module_svc_framed(core, jvm, id).await;
    if framed {
        jvm.pop_frame();
    }

    result
}

async fn handle_module_svc_framed(core: &mut ArmCore, jvm: &mut Jvm, id: SvcId) -> Result<()> {
    // A native module reaches the slot with the slot's own address in `r0`;
    // nothing a compiled Java module hands over is that.
    if core.svc_stub_id(core.read_param(0)?) == Some((SVC_CATEGORY_MODULE, id.0)) {
        return handle_native_module_svc(core, id);
    }

    let (_, lr) = core.read_pc_lr()?;
    tracing::trace!(
        "MNInterface-{} ({:#x}, {:#x}, {:#x}, {:#x}) from lr={lr:#x}",
        id.0,
        core.read_param(0)?,
        core.read_param(1)?,
        core.read_param(2)?,
        core.read_param(3)?
    );

    match id.0 {
        MODULE_JAVA_THROW => EmulatedFunction::call(&java_throw, core, jvm).await?.write(core, lr),
        MODULE_JAVA_NEW => EmulatedFunction::call(&java_new, core, jvm).await?.write(core, lr),
        MODULE_CLASS_LOAD => EmulatedFunction::call(&java_class_load, core, jvm).await?.write(core, lr),
        MODULE_GET_METHOD => EmulatedFunction::call(&get_java_method, core, &mut ()).await?.write(core, lr),
        MODULE_GET_FIELD => EmulatedFunction::call(&get_field, core, &mut ()).await?.write(core, lr),
        MODULE_ENSURE_INITIALIZED => module_ensure_initialized(core, jvm, core.read_param(0)?).await?.write(core, lr),
        MODULE_ARRAY_NEW => EmulatedFunction::call(&java_array_new, core, jvm).await?.write(core, lr),
        MODULE_ARRAY_CLASS => module_array_class(core, jvm, core.read_param(0)?).await?.write(core, lr),
        MODULE_OBJECT_CLASS => module_object_class(core, core.read_param(0)?)?.write(core, lr),
        MODULE_IS_INSTANCE => {
            let (ptr_class, ptr_instance) = (core.read_param(0)?, core.read_param(1)?);

            module_is_instance(core, ptr_class, ptr_instance)?.write(core, lr)
        }
        MODULE_ARRAY_NEW_OF_CLASS => {
            let (ptr_class, dimensions) = (core.read_param(0)?, core.read_param(1)?);

            module_multi_array_new(core, jvm, ptr_class, dimensions).await?.write(core, lr)
        }
        MODULE_PRIMITIVE_ARRAY_NEW => {
            let element = module_primitive_element(core.read_param(0)?)?;
            let count = core.read_param(1)?;

            java_array_new(core, jvm, element, count).await?.write(core, lr)
        }
        _ => {
            let args = [core.read_param(0)?, core.read_param(1)?, core.read_param(2)?, core.read_param(3)?];

            tracing::warn!(
                "stub MNInterface-{} ({:#x}, {:#x}, {:#x}, {:#x}) from lr={lr:#x}",
                id.0,
                args[0],
                args[1],
                args[2],
                args[3]
            );

            0u32.write(core, lr)
        }
    }
}

/// What a relocated module keeps in `fp`, and what it keeps in there.
///
/// The module every other archive carries reaches the runtime through the
/// tables it was handed at `fn_init`. This one reaches it through `fp`, which
/// it never sets: its compiled code opens a `try` by writing a record of its
/// own stack into the word at `+0x2c` and chaining the old head behind it, and
/// steps onto the stack at `+0x34` whenever it calls into the runtime, putting
/// the stack it left in `+0x24`. Nothing hands that over, so it is made here.
///
/// One of these, not one per thread, which is only right while one thread runs
/// module code: the handler chain and the runtime stack are a thread's own.
/// 텐가이 has not got far enough to start a second.
///
/// The module's own words end at `0x40`; what this runtime keeps for itself
/// goes after them, where nothing the module compiles can reach.
const VM_CONTEXT_SIZE: u32 = 0x48;

/// The word the module keeps the head of its `try` chain in.
///
/// Its `try` prologue - StarCraft's is at image `+0x72`, and 텐가이 has the
/// same one - reads this word, puts the record it is building in its place and
/// chains what was there behind it:
///
/// ```text
/// ldr r3, [fp, #0x2c]     ; the try this one is nested inside
/// str r2, [fp, #0x2c]     ; and this one becomes the innermost
/// stm r2!, {r0, r1, r3}   ; method, receiver, the one it is nested inside
/// ```
///
/// A method's epilogue puts the old head back the same way, so the chain is
/// the module's alone and nothing but a throw has to read it.
const VM_CONTEXT_HANDLER: u32 = 0x2c;

/// A word the `try` prologue saves into its record and the unwind puts back.
///
/// Nothing here knows what the module keeps in it - every capture has it zero
/// - but the record saves it, which is what says it has to be restored.
const VM_CONTEXT_TRY_SAVED: u32 = 0x30;

/// Ours: the module's constant pool, so a `try` can be asked what it catches.
///
/// A catch class is a pool index until something resolves it, and the throw is
/// the first thing that ever reads one - long after the load that knew where
/// the pool was.
const VM_CONTEXT_POOL: u32 = 0x40;

/// Where a relocated module's `try` record keeps each thing, counted from the
/// record itself.
///
/// The prologue builds the whole of it, and that is where these come from:
///
/// ```text
/// stm r2!, {r0, r1, r3}   ; +0x00 method, +0x04 receiver, +0x08 the outer try
/// movs r0, #0
/// stm r2!, {r0}           ; +0x0c cleared
/// ldr r1, [r4, #0x30]
/// mov r3, sp
/// stm r2!, {r0, r1, r3}   ; +0x10 label, +0x14 the saved word, +0x18 sp
/// mov r3, lr
/// mov r4, ip
/// stm r2!, {r3, r4, r5, r6, r7}   ; +0x1c resume, +0x20 r4-r7
/// mov r1, r8
/// mov r3, sb
/// stm r2!, {r1, r3}       ; +0x30 r8, +0x34 sb
/// mov r3, sl
/// str r3, [r2, #4]        ; +0x3c sl - and +0x38 is left as it was
/// ```
///
/// `+0x38` is the word the prologue leaves alone because it is the catch
/// block's to read: what was thrown. 스틸암즈 opens its first-run save in
/// `ArmsMD.startApp`, and the catch block for the missing file starts
/// `ldr r5, [sp, #0x40]` - its record is at `sp + 8` - and hands that on as
/// the exception. With the throw written only to `+0x0c`, the block read the
/// zero there, called through it, and the game died of a
/// `NullPointerException` in its own `catch` before a frame was drawn.
/// `+0x0c` is written too, as it was before, since it is the prologue's to
/// clear and nothing has been seen to read it.
///
/// The label at `+0x10` is the one word the method keeps writing as it runs:
/// every protected region starts by storing its own number there, which is
/// what says where a throw came from.
const TRY_METHOD: u32 = 0x00;
const TRY_OUTER: u32 = 0x08;
const TRY_CLEARED: u32 = 0x0c;
const TRY_LABEL: u32 = 0x10;
const TRY_SAVED: u32 = 0x14;
const TRY_SP: u32 = 0x18;
const TRY_RESUME: u32 = 0x1c;
const TRY_R4: u32 = 0x20;
const TRY_R8: u32 = 0x30;
const TRY_SB: u32 = 0x34;
const TRY_EXCEPTION: u32 = 0x38;
const TRY_SL: u32 = 0x3c;

/// How far out a throw looks for a catch before the chain is called corrupt
/// rather than deep. The same bound the ordinary module's chain is walked with.
const MAX_MODULE_TRY_RECORDS: usize = 256;

/// The stack a module steps onto to call the runtime, whose top goes in
/// `+0x34`.
const VM_CONTEXT_STACK_SIZE: u32 = 0x10000;

/// The word the module leaves the stack it stepped off in, which is also
/// where the arguments a call could not fit in registers are. It writes it
/// itself, as it does `+0x2c` for the head of its handler chain, and both
/// start zero like the rest.
const VM_CONTEXT_SAVED_STACK: u32 = 0x24;

/// The word the module takes its runtime stack from.
const VM_CONTEXT_STACK: u32 = 0x34;

/// The word the module reads the JVM context from, which is where it finds a
/// vtable.
///
/// A virtual call reads the receiver's first field - the vtable index, shifted
/// up by five, which is how every KTF object here already carries it - adds it
/// to this word and reads `+0xc` of that, which is `InitParam2`'s table of
/// vtables. The same arithmetic `get_java_method` does for the ordinary
/// module when it is handed one of these instead of a class.
const VM_CONTEXT_JVM: u32 = 0x38;

/// Where the VM context keeps the module interface (`MNInterface`), at `+0x3c`.
///
/// The ordinary module reaches this interface through a global of its own, set
/// from what `get_interface` handed it. A relocated module reaches the very
/// same functions a second way - a run of thunks compiled into its image, each
/// `mov r0, fp; ldr r0, [r0, #0x3c]; ldr r0, [r0, #slot]; mov pc, r0`, so the
/// word here is the interface table and `+slot` is one of its entries. o2jam's
/// `Clet.startApp` walks straight into that run; left zero, the first thunk
/// jumps through `[0 + slot]` and faults on the low address the slot names.
const VM_CONTEXT_INTERFACE: u32 = 0x3c;

fn module_vm_context(core: &mut ArmCore, ptr_jvm_context: u32) -> Result<u32> {
    let context = Allocator::alloc(core, VM_CONTEXT_SIZE)?;
    for word in (0..VM_CONTEXT_SIZE).step_by(size_of::<u32>()) {
        write_generic(core, context + word, 0u32)?;
    }

    let stack = Allocator::alloc(core, VM_CONTEXT_STACK_SIZE)?;
    write_generic(core, context + VM_CONTEXT_STACK, stack + VM_CONTEXT_STACK_SIZE)?;
    write_generic(core, context + VM_CONTEXT_JVM, ptr_jvm_context)?;

    Ok(context)
}

/// Gives the running thread its own module VM context, where a relocated module
/// is loaded and the thread has none yet.
///
/// A relocated module reaches its stack and its `try` chain through the single
/// `fp` the title reserves at load. One `fp` is enough while one thread at a
/// time runs module code, but a title that starts a `java.lang.Thread` has two
/// that do - the new thread's `run` and the event loop or `startApp` it was
/// started from - and composing both onto one stack, with one handler chain,
/// trampled each other: 테일즈판타지 opened a `try` on its game thread, the
/// main thread's stack grew through the record it had just written, and the
/// throw that followed long-jumped into a method record read as code.
///
/// So each thread that runs module code is handed its own context: a fresh
/// stack and an empty `try` chain, over the same read-only parts the reserved
/// one carries - the constant pool, the interface table, the class records.
/// [`ArmCore::run_function`] uses it for this thread in place of the reserved
/// one, and it is freed when the thread ends. The main thread, which reserves
/// the title's `fp` only once it has loaded the module, has none here and keeps
/// using the reserved one; a module that does not reach the runtime through
/// `fp` reserves none, and nothing is done.
pub fn enter_module_thread(core: &mut ArmCore) -> Result<()> {
    let Some(main_context) = core.reserved_fp() else {
        return Ok(());
    };
    let Some(thread_id) = core.current_thread_id() else {
        return Ok(());
    };
    if core.thread_fp(thread_id).is_some() {
        return Ok(());
    }

    let ptr_jvm_context: u32 = read_generic(core, main_context + VM_CONTEXT_JVM)?;
    let pool: u32 = read_generic(core, main_context + VM_CONTEXT_POOL)?;
    let interface: u32 = read_generic(core, main_context + VM_CONTEXT_INTERFACE)?;

    let context = module_vm_context(core, ptr_jvm_context)?;
    write_generic(core, context + VM_CONTEXT_POOL, pool)?;
    write_generic(core, context + VM_CONTEXT_INTERFACE, interface)?;

    let stack_top: u32 = read_generic(core, context + VM_CONTEXT_STACK)?;
    core.free_with_thread(thread_id, stack_top - VM_CONTEXT_STACK_SIZE, VM_CONTEXT_STACK_SIZE);
    core.free_with_thread(thread_id, context, VM_CONTEXT_SIZE);
    core.set_thread_fp(thread_id, context);

    tracing::debug!("thread {thread_id} module VM context at {context:#x}");

    Ok(())
}

/// What a module method's `try` blocks catch.
///
/// The method record's exception-table word is an array of as many pointers as
/// it says it has, each to a record of four words: the first label of the
/// protected region, the first label past it, the label the catch block starts
/// at, and the class it catches. StarCraft's `Load_Data1` has two of them -
/// `[0x0e, 0x1d) -> 0x20` and `[0x76, 0x7a) -> 0x7d`, both catching the same
/// class - which is the `try` around the save it reads at startup.
fn module_exception_table(core: &mut ArmCore, ptr_method: u32) -> Result<Vec<(u32, u32, u32, u32)>> {
    let raw: JavaMethodDefinition = read_generic(core, ptr_method)?;

    let mut entries = Vec::with_capacity(raw.exception_table_count as usize);
    for index in 0..raw.exception_table_count as u32 {
        let ptr_entry: u32 = read_generic(core, raw.fn_body_native_or_exception_table + index * size_of::<u32>() as u32)?;

        entries.push((
            read_generic(core, ptr_entry)?,
            read_generic(core, ptr_entry + size_of::<u32>() as u32)?,
            read_generic(core, ptr_entry + 2 * size_of::<u32>() as u32)?,
            read_generic(core, ptr_entry + 3 * size_of::<u32>() as u32)?,
        ));
    }

    Ok(entries)
}

/// The name of the class a `try` catches.
///
/// A catch class sits in a table of its own rather than in a class record, so
/// the pass that resolves a module's imports never reaches one: it is still
/// the constant-pool index the compiler wrote. A real class record is read as
/// one, which is what a module catching a class of its own leaves here - and
/// the two are told apart the way every other module class reference is, by
/// the bit an index carries and an address cannot.
fn module_catch_name(core: &mut ArmCore, pool: u32, ptr_class: u32) -> Result<String> {
    let Some(index) = import_index(ptr_class) else {
        return KtfJvmSupport::class_from_raw(core, ptr_class).name();
    };

    let ptr_name: u32 = read_generic(core, pool + index * size_of::<u32>() as u32)?;
    let name_bytes = read_null_terminated_string_bytes(core, ptr_name)?;

    Ok(encoding_rs::EUC_KR.decode(&name_bytes).0.into_owned())
}

/// The `try` a relocated module has open that catches this, if it has one.
///
/// Answers the long jump back into it - the same unwind the ordinary module's
/// chain produces, so every caller that already knows how to resume one needs
/// no second path - or `None` when no `try` in the chain covers the throw.
///
/// The two chains are never both live: a module reaches this one through `fp`,
/// and only a relocated module is handed an `fp` to reach it through.
pub(crate) async fn module_unwind(core: &mut ArmCore, jvm: &Jvm, exception: &dyn ClassInstance, exception_raw: u32) -> Result<Option<WieError>> {
    let fp = core.save_context().fp;
    let pool: u32 = read_generic(core, fp + VM_CONTEXT_POOL)?;

    let mut record: u32 = read_generic(core, fp + VM_CONTEXT_HANDLER)?;
    let mut visited = Vec::new();

    while record != 0 {
        if visited.len() >= MAX_MODULE_TRY_RECORDS {
            return Err(WieError::FatalError(format!(
                "a module's try chain exceeds {MAX_MODULE_TRY_RECORDS} records"
            )));
        }
        if !record.is_multiple_of(4) {
            return Err(WieError::FatalError(format!("a module's try record at {record:#x} is not word-aligned")));
        }
        if visited.contains(&record) {
            return Err(WieError::FatalError(format!("a module's try chain cycles at {record:#x}")));
        }
        visited.push(record);

        let ptr_method: u32 = read_generic(core, record + TRY_METHOD)?;
        let label: u32 = read_generic(core, record + TRY_LABEL)?;

        for (from, to, target, ptr_class) in module_exception_table(core, ptr_method)? {
            // Half-open, as the ordinary module's table is: a region's own
            // last label is the first one after it.
            if label < from || label >= to {
                continue;
            }

            // No class at all catches anything, which is what a `finally`
            // leaves here.
            if ptr_class != 0 {
                let name = module_catch_name(core, pool, ptr_class)?;
                if !jvm.is_instance(exception, &name) {
                    continue;
                }
            }

            let frame_sp: u32 = read_generic(core, record + TRY_SP)?;
            let resume: u32 = read_generic(core, record + TRY_RESUME)?;

            tracing::debug!(
                "a module's try at {record:#x} catches at label {target:#x}, {} records out, frame {frame_sp:#x}",
                visited.len() - 1
            );

            // The records this unwound past are gone, so the one that caught
            // it is the innermost from here on - and the word its own prologue
            // saved goes back with it.
            let saved: u32 = read_generic(core, record + TRY_SAVED)?;
            write_generic(core, fp + VM_CONTEXT_TRY_SAVED, saved)?;
            write_generic(core, fp + VM_CONTEXT_HANDLER, record)?;

            // What the catch block reads, and where execution now is. Left as
            // it was, a throw from inside the catch block matches the entry
            // the block belongs to and jumps to its own first instruction
            // again, for as long as the run lasts.
            write_generic(core, record + TRY_CLEARED, exception_raw)?;
            write_generic(core, record + TRY_EXCEPTION, exception_raw)?;
            write_generic(core, record + TRY_LABEL, target)?;

            return Ok(Some(WieError::JavaExceptionUnwind {
                context_base: record,
                target,
                next_pc: resume,
                frame_sp,
            }));
        }

        record = read_generic(core, record + TRY_OUTER)?;
    }

    Ok(None)
}

/// An exception a module's own call answered with, as the error to propagate.
///
/// The `try` that catches it when one does; the exception itself when none
/// does, which ends the run with the Java stack trace, exactly as it ends for
/// a module that never opened a `try`.
async fn module_exception(core: &mut ArmCore, jvm: &Jvm, exception_raw: u32) -> WieError {
    let exception = KtfJvmSupport::class_instance_from_raw(core, exception_raw);

    match module_unwind(core, jvm, &exception, exception_raw).await {
        Ok(Some(unwind)) => unwind,
        Ok(None) => WieError::JavaException(exception_raw),
        Err(error) => error,
    }
}

/// Puts a caught frame's registers back, so its catch block can run.
///
/// The `try` prologue saved the frame it opened in the record; the label the
/// catch block starts at is not restored but passed, because a compiled method
/// dispatches on what it gets back from that prologue - resuming is returning
/// from the call the frame was interrupted in, with the target in `r0`.
///
/// `fp` is not restored because it never moves: it is the module's context.
/// Neither is `+0x38` of the record, which holds the exception, not a register.
fn module_restore_frame(core: &mut ArmCore, record: u32) -> Result<()> {
    let mut registers = core.save_context();

    registers.sp = read_generic(core, record + TRY_SP)?;
    registers.r4 = read_generic(core, record + TRY_R4)?;
    registers.r5 = read_generic(core, record + TRY_R4 + size_of::<u32>() as u32)?;
    registers.r6 = read_generic(core, record + TRY_R4 + 2 * size_of::<u32>() as u32)?;
    registers.r7 = read_generic(core, record + TRY_R4 + 3 * size_of::<u32>() as u32)?;
    registers.r8 = read_generic(core, record + TRY_R8)?;
    registers.sb = read_generic(core, record + TRY_SB)?;
    registers.sl = read_generic(core, record + TRY_SL)?;

    core.restore_context(&registers);

    Ok(())
}

/// What a resumed catch block is re-entered with.
///
/// An ordinary module resumes through a restore function of its own, which
/// takes the saved registers and the label it is to continue at. A relocated
/// module has no such function - its `try` record *is* the saved registers -
/// so they go back here and the label is all its own resume address takes.
///
/// Putting them back here rather than in a stub of this runtime's own is not a
/// shortcut. A stub runs on the guest stack, and the stack pointer a caught
/// frame is resumed from sits directly on that frame's saved return address -
/// so the one word such a stub pushes is the word the frame returns through,
/// and the frame returns into its own method record.
pub(crate) fn module_unwound_arguments(core: &mut ArmCore, context_base: u32, target: u32) -> Result<Vec<u32>> {
    if core.reserved_fp().is_none() {
        return Ok(vec![context_base, target]);
    }

    module_restore_frame(core, context_base)?;

    Ok(vec![target])
}

/// The jump table's first two entries, which are the module's method calls:
/// the ordinary one, and the one it takes when the method's own record says
/// the method is native.
const MODULE_INVOKE: u32 = 0;
const MODULE_INVOKE_NATIVE: u32 = 1;

/// The jump table's third and fourth entries: the two ends of a `synchronized`
/// block, with the object to lock in `r0`.
///
/// Both are reached through a pair of stubs - one that takes the reference
/// already resolved and one that resolves a constant-pool index first, for a
/// `synchronized` on a class rather than an instance - and both hand on the
/// resolved pointer. 대박돈까스 died on the first of them before it had drawn
/// anything: its `startApp` takes a lock around the screen it is setting, and
/// the module's own compiled shape says what the pair is. `0x10556e` pushes a
/// `try` handler, `0x105574` jumps slot 2 with the object, the field stores
/// follow, and `0x10560e` jumps slot 3 with the same object - a handler that
/// releases the lock on the way out is what a `synchronized` block compiles to,
/// and nothing else needs one.
///
/// Neither answer is read: the module's own code carries on with the object it
/// already had.
const MODULE_MONITOR_ENTER: u32 = 2;
const MODULE_MONITOR_EXIT: u32 = 3;

/// The jump table's fifth entry, which a compiled method calls from inside a
/// loop with whatever its registers happen to hold and whose answer it never
/// reads - a place for the runtime to do something, and there is nothing this
/// runtime needs to do there.
const MODULE_POLL: u32 = 4;

/// The jump table's sixth entry: the start of a `synchronized` block, the
/// other way in. The object to lock is in `r0`, as it is for slot 2.
///
/// This was taken for an array bounds failure once, and answered with an
/// `ArrayIndexOutOfBoundsException`. The modules say otherwise. In
/// 2007프로야구 (KTF `010100A2`) both calls to it, `0x106fb4` and `0x1108d8`,
/// load an object, keep it in a stack slot, jump here with it, and later
/// jump slot 3 with the same object from that slot. 테일즈 판타지
/// (`010281D2`) has the same shape at `0x1039fa` and `0x103afe`, each closed
/// by a slot 3 call at `0x103a2e` and `0x103b24`. That is a lock taken and
/// released, and an exception thrown from the middle of it is what stopped
/// 2007프로야구's game thread at its first step. The bounds check in
/// 2007프로야구's module, `0x105e3c`, unwinds through its own handler chain and
/// never comes here.
const MODULE_MONITOR_ENTER_AGAIN: u32 = 5;

/// How many words the module leaves on the stack when it jumps.
///
/// Its call sites put the first three arguments in `r1`, `r2` and `r3` and the
/// rest on the stack, the way its own compiled methods read them - see
/// 텐가이's `TengaiCard.keyNotify(II)Z`, which takes its receiver from `r1`.
/// The stub that reaches this runtime pushes `r2` and `r3` on the way, because
/// resolving the method reference it was given costs those two registers. It
/// never puts them back: whatever serves the jump takes them off the stack
/// itself, which is why the module's own return path adds eight to the stack
/// pointer.
const MODULE_JUMP_PUSHED: u32 = 2;

/// A method call a relocated module made.
///
/// `r0` is the method record, resolved by the stub that jumped here, and the
/// arguments are as [`MODULE_JUMP_PUSHED`] describes. What answers is the
/// method's own entry point, which every method already has two of - one
/// reading its arguments from registers, one from a block - so this picks the
/// one the module's own flag test picked and hands the arguments over the way
/// that entry point reads them.
async fn module_invoke(core: &mut ArmCore, jvm: &Jvm, native: bool) -> Result<JavaMethodResult> {
    let ptr_method = core.read_param(0)?;
    let raw: JavaMethodDefinition = read_generic(core, ptr_method)?;

    let mut registers = core.save_context();
    let entry_sp = registers.sp;

    let name = KtfJvmSupport::read_name(core, raw.ptr_name)?;
    tracing::trace!("module invoke {name} on {:#x}", core.read_param(1)?);

    // A `long` or a `double` comes back in `r0` and `r1` together, and the
    // module reads both. Handing back `r0` alone left `r1` as whatever the
    // call was entered with: 2007프로야구 takes `currentTimeMillis()` off its
    // frame deadline, got a high word that was the receiver it called on, and
    // put its game thread to sleep for `0x710027adfffffe3f` milliseconds on
    // the Gamevil logo.
    let wide = returns_wide(&name.descriptor);

    // The two the stub pushed, and then whatever the call site left above them.
    let argument = |core: &mut ArmCore, index: usize| -> Result<u32> {
        match index {
            0 => core.read_param(1),
            _ => read_generic(core, entry_sp + (index as u32 - 1) * size_of::<u32>() as u32),
        }
    };

    registers.sp = entry_sp + MODULE_JUMP_PUSHED * size_of::<u32>() as u32;
    core.restore_context(&registers);

    // What the caller had, to put back after a round that resumed a catch
    // block. Entering one means loading that block's own frame into the
    // registers, and `run_function` hands back the registers it was entered
    // with rather than the ones the caller had - so without this the caller
    // carries on with the caught frame's stack pointer under it.
    let caller = core.save_context();

    let result = if native {
        let words = method_argument_words(&name.descriptor, MethodAccessFlags::from_bits_truncate(raw.access_flags));

        let arguments = Allocator::alloc(core, words * size_of::<u32>() as u32)?;
        for index in 0..words {
            let word = argument(core, index as usize)?;
            write_generic(core, arguments + index * size_of::<u32>() as u32, word)?;
        }

        // A native method's own record names the entry to jump to at
        // `fn_body_native_or_exception_table`. The ordinary module fills that in
        // from its `fn_init` - for a platform native it is the runtime's stub,
        // and for one of the module's own it is a little trampoline that hands
        // the argument block to the method's block-argument entry. A relocated
        // module has no `fn_init`, so its own native methods reach here with
        // that word still zero while `fn_body` already holds that entry.
        // o2jam's `Clet.startClet`/`paintClet` are exactly this.
        //
        // The trampoline only ever passes the block along in `r0`, so calling
        // `fn_body` with the block there is what it would have done. The block
        // is the same one the platform path builds - the receiver first, then
        // the arguments - which is the layout the entry reads, its first
        // argument at `[r0 + 4]`.
        let result = if raw.fn_body_native_or_exception_table == 0 {
            core.run_function::<u64>(raw.fn_body, &[arguments]).await
        } else {
            core.run_function::<u64>(raw.fn_body_native_or_exception_table, &[0, arguments]).await
        };

        Allocator::free(core, arguments, words * size_of::<u32>() as u32)?;

        result
    } else {
        // Only the three the entry point takes in registers: the rest are on
        // the stack already, where it reads them, and passing them again would
        // put a second copy above them.
        let arguments = [0, argument(core, 0)?, argument(core, 1)?, argument(core, 2)?];

        core.run_function::<u64>(raw.fn_body, &arguments).await
    };

    // A method this runtime implements throws by answering its caller, because
    // the caller it was given is this runtime rather than guest code. The
    // caller here *is* guest code, so the throw becomes the module's own: the
    // `try` it has open is the one that catches it.
    let mut result = match result {
        Err(WieError::JavaException(exception)) => Err(module_exception(core, jvm, exception).await),
        result => result,
    };

    // A catch block belonging to the frame this call is running has to be
    // entered *inside* this call, the way `run_with_unwind` enters one for the
    // ordinary module. The method above is running in a guest call of its own,
    // and its epilogue ends that call by returning to the address that started
    // it; resumed a level out instead, the frame runs to its end and then ends
    // its caller's call rather than its own, and the caller carries on with a
    // return address that was never meant for it.
    //
    // `entry_sp` is where this call was entered, so a frame saved above it
    // belongs to a caller that has not returned yet: that unwind travels on,
    // and the next call out asks the same question of its own entry.
    while let Err(WieError::JavaExceptionUnwind {
        context_base,
        target,
        next_pc,
        frame_sp,
    }) = result
    {
        if frame_sp > entry_sp {
            result = Err(WieError::JavaExceptionUnwind {
                context_base,
                target,
                next_pc,
                frame_sp,
            });
            break;
        }

        let arguments = module_unwound_arguments(core, context_base, target)?;
        let resumed = core.run_function::<u64>(next_pc, &arguments).await;

        // Not after a fault: the registers it faulted with are what the dump
        // is read from.
        if matches!(
            resumed,
            Ok(_) | Err(WieError::JavaException(_)) | Err(WieError::JavaExceptionUnwind { .. })
        ) {
            core.restore_context(&caller);
        }

        result = match resumed {
            Err(WieError::JavaException(exception)) => Err(module_exception(core, jvm, exception).await),
            result => result,
        };
    }

    map_wide_jump_result(entry_sp, result, wide)
}

/// Whether a method of this descriptor answers in two words.
fn returns_wide(descriptor: &str) -> bool {
    descriptor.ends_with(")J") || descriptor.ends_with(")D")
}

/// How many words a call of this descriptor puts in registers and on the
/// stack, the receiver included unless the method is static.
fn method_argument_words(descriptor: &str, access_flags: MethodAccessFlags) -> u32 {
    let parsed = JavaType::parse(descriptor);
    let (parameters, _) = parsed.as_method();

    let receiver = if access_flags.contains(MethodAccessFlags::STATIC) { 0 } else { 1 };

    parameters.iter().fold(receiver, |words, parameter| {
        words + if matches!(parameter, JavaType::Long | JavaType::Double) { 2 } else { 1 }
    })
}

/// An entry of the table a relocated module tail-jumps through.
///
/// See [`crate::module::RelocatedModule::jump_table`]. What each one is, from
/// where the module jumps to it:
///
/// | slot | jumped to after                                  |
/// |------|--------------------------------------------------|
/// | 0    | a method reference resolved, receiver in `r1`     |
/// | 1    | the same, for a method whose flags took the other branch |
/// | 2    | a class reference resolved                        |
/// | 3    | a class reference resolved, the other of the pair  |
/// | 4    | a frame popped                                    |
/// | 5    | an array index found out of bounds                |
async fn handle_module_jump_svc(core: &mut ArmCore, jvm: &mut Jvm, id: SvcId) -> Result<()> {
    // In a frame of its own, so what the call makes is released once it is
    // back in the title's hands - see `JavaMethodProxy::call`.
    let framed = jvm.try_push_native_frame(Vec::new());
    let result = handle_module_jump_svc_framed(core, jvm, id).await;
    if framed {
        jvm.pop_frame();
    }

    result
}

async fn handle_module_jump_svc_framed(core: &mut ArmCore, jvm: &mut Jvm, id: SvcId) -> Result<()> {
    let (_, lr) = core.read_pc_lr()?;

    match id.0 {
        MODULE_INVOKE => return module_invoke(core, jvm, false).await?.write(core, lr),
        MODULE_INVOKE_NATIVE => return module_invoke(core, jvm, true).await?.write(core, lr),
        MODULE_MONITOR_ENTER => return jb_monitor_enter(core, jvm, core.read_param(0)?).await?.write(core, lr),
        MODULE_MONITOR_EXIT => return jb_monitor_exit(core, jvm, core.read_param(0)?).await?.write(core, lr),
        MODULE_POLL => return 0u32.write(core, lr),
        MODULE_MONITOR_ENTER_AGAIN => return jb_monitor_enter(core, jvm, core.read_param(0)?).await?.write(core, lr),
        _ => (),
    }

    let args = [core.read_param(0)?, core.read_param(1)?, core.read_param(2)?, core.read_param(3)?];

    // Nothing answers the rest yet, and answering nothing is not an answer: the
    // module jumped, so whatever is here is the rest of its call. Say which one
    // it was and stop, rather than return a zero it will branch through.
    Err(WieError::FatalError(format!(
        "module jump {} ({:#x}, {:#x}, {:#x}, {:#x}) from lr={lr:#x} is not served yet. See wie_ktf::module.",
        id.0, args[0], args[1], args[2], args[3]
    )))
}

/// A relocated module's `fn_get_class`, which this runtime writes for it.
///
/// The ordinary module hands out a function of its own that answers a
/// `JavaClass` for a name. A relocated one has no such function - it has a
/// class table, in its module descriptor - so the table is read here and
/// handed back through a stub that looks like the function the rest of this
/// runtime already asks. The descriptor's address rides in the stub's own SVC
/// id, so there is no state to keep beside it.
///
/// The table is 텐가이's `JavaClass` records, the same ones
/// `KtfJvmSupport::class_from_raw` reads: each bucket holds one, whose first
/// word is its own address plus four - the mark this runtime already tests for
/// in `get_java_method`. Its 22 classes land in 22 of its 32 buckets, so a
/// bucket holding more than one has not been seen; the scan takes whatever a
/// bucket holds and compares the name.
async fn handle_module_class_svc(core: &mut ArmCore, _: &mut (), id: SvcId) -> Result<()> {
    let (_, lr) = core.read_pc_lr()?;
    let ptr_name = core.read_param(0)?;

    let name_bytes = read_null_terminated_string_bytes(core, ptr_name)?;
    let name = encoding_rs::EUC_KR.decode(&name_bytes).0;

    let class = module_class_by_name(core, id.0, &name)?;
    tracing::debug!("module class {name} -> {class:#x}");

    class.write(core, lr)
}

/// Whether a word where a class should be is an import instead.
///
/// A resolved one is a `JavaClass` address, and those are word aligned. An
/// unresolved one is the index the module's constant pool names it at,
/// shifted up and marked with the bit an address never has: 텐가이's
/// `java/lang/Object` is `pool[0x25]`, written `0x4b`.
fn import_index(value: u32) -> Option<u32> {
    (value & 1 != 0).then_some(value >> 1)
}

/// Every class a module descriptor's table holds.
fn module_classes(core: &mut ArmCore, descriptor: u32) -> Result<Vec<u32>> {
    let buckets: u32 = read_generic(core, descriptor)?;
    let bucket_count: u32 = read_generic(core, descriptor + 2 * size_of::<u32>() as u32)?;

    let mut classes = Vec::new();
    for bucket in 0..bucket_count {
        let ptr_class: u32 = read_generic(core, buckets + bucket * size_of::<u32>() as u32)?;
        if ptr_class != 0 {
            classes.push(ptr_class);
        }
    }

    Ok(classes)
}

/// Puts each of a module's classes behind the fields of its parent.
///
/// A class's field records name offsets into its own block only - 텐가이's
/// `Tengai` keeps its three at 0, 4 and 8 and calls that twelve bytes - and
/// where the parent's fields go is not the module's to decide: the parent is
/// this runtime's class, whose own layout it cannot know. The ordinary module
/// settles that inside `fn_init`, reading the parent's size out of the record
/// this runtime handed it and moving its own fields behind it. A relocated one
/// has no `fn_init`, and it reads the offsets back out of these records
/// whenever it touches a field, so moving them here is the same answer.
///
/// A parent in this module is moved first, so what it says about its size is
/// the whole of it by the time a child asks.
fn rebase_module_class_fields(core: &mut ArmCore, descriptor: u32, ptr_class: u32, done: &mut BTreeSet<u32>) -> Result<u16> {
    let class: JavaClass = read_generic(core, ptr_class)?;
    let mut class_descriptor: JavaClassDescriptor = read_generic(core, class.ptr_descriptor)?;

    if done.contains(&ptr_class) {
        return Ok(class_descriptor.fields_size);
    }
    done.insert(ptr_class);

    let parent_size = if class_descriptor.ptr_parent_class != 0 {
        rebase_module_class_fields(core, descriptor, class_descriptor.ptr_parent_class, done)?
    } else {
        0
    };

    // A class of this runtime's own is already laid out behind its parent, and
    // its records are shared with every other title. Only a module's are moved.
    if !module_classes(core, descriptor)?.contains(&ptr_class) {
        return Ok(class_descriptor.fields_size);
    }

    let name = KtfJvmSupport::class_from_raw(core, ptr_class).name()?;

    // An array class keeps its element type where another keeps its fields.
    if !name.starts_with('[') && class_descriptor.ptr_fields_or_element_type != 0 {
        for ptr_field in read_null_terminated_table(core, class_descriptor.ptr_fields_or_element_type)? {
            let mut field: JavaFieldDefinition = read_generic(core, ptr_field)?;

            // A static keeps its value in that word, not an offset. What it
            // keeps there before the class's initializer has run is the
            // compiler's own: 텐가이's `TengaiClient.SERVER_IP` holds
            // `0x579fa20`, which is no address in this image and no object.
            // A static of a reference type starts as null, and the
            // initializer - which the module asks for before it reads one -
            // puts the real thing there.
            if FieldAccessFlags::from_bits_truncate(field.access_flags as u16).contains(FieldAccessFlags::STATIC) {
                let descriptor = KtfJvmSupport::read_name(core, field.ptr_name)?.descriptor.clone();

                if descriptor.starts_with('L') || descriptor.starts_with('[') {
                    field.offset_or_value = 0;
                    write_generic(core, ptr_field, field)?;
                }

                continue;
            }

            if parent_size != 0 {
                field.offset_or_value += parent_size as u32;
                write_generic(core, ptr_field, field)?;
            }
        }
    }

    class_descriptor.fields_size += parent_size;
    write_generic(core, class.ptr_descriptor, class_descriptor)?;

    tracing::debug!(
        "{name} keeps its fields behind {parent_size:#x}, so it is {:#x}",
        class_descriptor.fields_size
    );

    Ok(class_descriptor.fields_size)
}

/// Gives each of a module's classes the vtable its own records do not carry.
///
/// The ordinary module builds these inside `fn_init` and hands them over with
/// the class; a relocated one ships `0` where the vtable goes, and its
/// compiled code dispatches through `InitParam2`'s table of them - the
/// receiver's own first field says which one. So they are built here, the same
/// way this runtime builds one for a class of its own, which also writes each
/// method the index its callers read back out of the method record.
fn build_module_vtables(core: &mut ArmCore, descriptor: u32) -> Result<()> {
    for ptr_class in module_classes(core, descriptor)? {
        let class = KtfJvmSupport::class_from_raw(core, ptr_class);

        // An array class has no methods of its own, and the word another class
        // keeps its method table in holds its element type.
        if class.name()?.starts_with('[') {
            continue;
        }

        let vtable = JavaVtable::new(core, &class)?;

        write_generic(core, ptr_class + 3 * size_of::<u32>() as u32, vtable.ptr_raw)?;
        write_generic(core, ptr_class + 4 * size_of::<u32>() as u32, vtable.len()? as u16)?;
    }

    Ok(())
}

/// Turns a relocated module's imports into the classes they name.
///
/// This is the step the ordinary module makes for itself: its `fn_init` walks
/// its own imports and calls back through `java_class_load` for each one,
/// which resolves the name and writes the class's address where the module
/// kept the name. A relocated module has no `fn_init` - wfeature makes the
/// step for it, beside the entry - so it is made here, out of the same two
/// things: the constant pool, and `Jvm::resolve_class`.
///
/// What carries an import is a class's parent, and an array class's element
/// type - which sits in the word another class keeps its fields in. Both hold
/// a class whose image is not this one: `java/lang/Object`,
/// `org/kwis/msp/lcdui/Jlet`, `java/lang/Thread`. A class of this module's own
/// is already an address, written when the image was relocated.
async fn resolve_module_imports(core: &mut ArmCore, jvm: &Jvm, descriptor: u32, pool: u32) -> Result<()> {
    for ptr_class in module_classes(core, descriptor)? {
        let class: JavaClass = read_generic(core, ptr_class)?;
        let mut class_descriptor: JavaClassDescriptor = read_generic(core, class.ptr_descriptor)?;
        let name_bytes = read_null_terminated_string_bytes(core, class_descriptor.ptr_name)?;
        let name = encoding_rs::EUC_KR.decode(&name_bytes).0.into_owned();

        let mut resolved = false;

        // `java/lang/Object` has no parent, and nothing is waiting for it.
        if let Some(index) = import_index(class_descriptor.ptr_parent_class) {
            class_descriptor.ptr_parent_class = module_import(core, jvm, pool, index, &name, "parent").await?;
            resolved = true;
        }

        if name.starts_with('[')
            && let Some(index) = import_index(class_descriptor.ptr_fields_or_element_type)
        {
            class_descriptor.ptr_fields_or_element_type = module_import(core, jvm, pool, index, &name, "element type").await?;
            resolved = true;
        }

        if resolved {
            write_generic(core, class.ptr_descriptor, class_descriptor)?;
        }
    }

    Ok(())
}

/// The class a module's constant pool names at `index`, as an address the
/// module can hold.
async fn module_import(core: &mut ArmCore, jvm: &Jvm, pool: u32, index: u32, class: &str, what: &str) -> Result<u32> {
    let ptr_name: u32 = read_generic(core, pool + index * size_of::<u32>() as u32)?;
    let name_bytes = read_null_terminated_string_bytes(core, ptr_name)?;
    let name = encoding_rs::EUC_KR.decode(&name_bytes).0.into_owned();

    let resolved = match jvm.resolve_class(&name).await {
        Ok(x) => KtfJvmSupport::class_definition_raw(&*x.definition)?,
        Err(e) => {
            let reason = JvmSupport::to_wie_err(jvm, e).await;

            return Err(WieError::FatalError(format!(
                "{class} imports {name} as its {what}, which did not load: {reason}"
            )));
        }
    };

    tracing::trace!("{class}'s {what} is pool[{index:#x}] {name} at {resolved:#x}");

    Ok(resolved)
}

/// Walks a module descriptor's class table for `name`.
fn module_class_by_name(core: &mut ArmCore, descriptor: u32, name: &str) -> Result<u32> {
    for ptr_class in module_classes(core, descriptor)? {
        let class: JavaClass = read_generic(core, ptr_class)?;
        let descriptor: JavaClassDescriptor = read_generic(core, class.ptr_descriptor)?;
        let class_name = read_null_terminated_string_bytes(core, descriptor.ptr_name)?;

        if encoding_rs::EUC_KR.decode(&class_name).0 == name {
            return Ok(ptr_class);
        }
    }

    Ok(0)
}

/// The interface a relocated module asks for by name.
///
/// 텐가이's entry asks for this one and nothing else, stores what it is given
/// in a global of its own and answers zero - success - only if it was given
/// something. So the address has to be real even before what is behind it is
/// known. See `crate::module`.
fn get_module_interface(core: &mut ArmCore) -> Result<u32> {
    let address = Allocator::alloc(core, MODULE_INTERFACE_SLOTS * size_of::<u32>() as u32)?;

    for slot in 0..MODULE_INTERFACE_SLOTS {
        let stub = core.make_svc_stub(SVC_CATEGORY_MODULE, slot)?;
        write_generic(core, address + slot * size_of::<u32>() as u32, stub)?;
    }

    Ok(address)
}

async fn handle_init_svc(core: &mut ArmCore, jvm: &mut Jvm, id: SvcId) -> Result<()> {
    // In a frame of its own, so what the call makes is released once it is
    // back in the title's hands - see `JavaMethodProxy::call`.
    let framed = jvm.try_push_native_frame(Vec::new());
    let result = handle_init_svc_framed(core, jvm, id).await;
    if framed {
        jvm.pop_frame();
    }

    result
}

async fn handle_init_svc_framed(core: &mut ArmCore, jvm: &mut Jvm, id: SvcId) -> Result<()> {
    let (_, lr) = core.read_pc_lr()?;

    if id.0 >= INIT_PARAM_4_UNNAMED {
        return unnamed_init_slot(core, id.0 - INIT_PARAM_4_UNNAMED, lr);
    }

    match InitSvcId::try_from(id)? {
        InitSvcId::GetInterface => get_interface(core, core.read_param(0)?).await?.write(core, lr),
        InitSvcId::JavaThrow => EmulatedFunction::call(&java_throw, core, jvm).await?.write(core, lr),
        InitSvcId::JavaThrowInstance => EmulatedFunction::call(&java_throw_instance, core, jvm).await?.write(core, lr),
        InitSvcId::JavaCheckType => EmulatedFunction::call(&java_check_type, core, jvm).await?.write(core, lr),
        InitSvcId::JavaNew => EmulatedFunction::call(&java_new, core, jvm).await?.write(core, lr),
        InitSvcId::JavaArrayNew => EmulatedFunction::call(&java_array_new, core, jvm).await?.write(core, lr),
        InitSvcId::JavaClassLoad => EmulatedFunction::call(&java_class_load, core, jvm).await?.write(core, lr),
        InitSvcId::Alloc => EmulatedFunction::call(&alloc, core, &mut ()).await?.write(core, lr),
        InitSvcId::ObjectClass => EmulatedFunction::call(&object_class, core, &mut ()).await?.write(core, lr),
        InitSvcId::MarkObject => EmulatedFunction::call(&mark_object, core, &mut ()).await?.write(core, lr),
        InitSvcId::StringToBytes => EmulatedFunction::call(&string_to_bytes, core, jvm).await?.write(core, lr),
    }
}

pub async fn load_native(
    core: &mut ArmCore,
    system: &mut System,
    jvm: &Jvm,
    filename: &str,
    data: &[u8],
    ptr_jvm_context: u32,
    ptr_jvm_exception_context: u32,
) -> Result<ExeInterfaceFunctions> {
    let bss_size = parse_bss_size(filename)?;

    // Which of the two kinds of module this is. See `crate::module`. A
    // relocated one names this same bss in its header; that match is what tells
    // it from an ordinary module, so the parse takes it.
    let relocated = crate::module::RelocatedModule::parse(data, bss_size);

    core.load(data, IMAGE_BASE, data.len() + bss_size as usize)?;

    // Patterns target instruction encodings, which the guest self-rebase at
    // IMAGE_BASE+1 doesn't rewrite — so installing here is sound and skips a
    // re-scan after relocation. Hash-matched entries take priority over
    // hash-less generic ones; only one entry is installed because each install
    // claims fresh SVC categories from a fixed base and they would collide.
    //
    // The scan range covers the whole loaded image because KTF binaries don't
    // expose a code/metadata boundary at this point. Safety relies on the
    // patterns being long enough (and `{exit_b}` strict enough) that a
    // metadata-region collision is implausible; tighten patterns rather than
    // narrow the range if that ever becomes false.
    wie_core_arm::install_binary_patches(core, data, &[(IMAGE_BASE, data.len() as u32)])?;

    // Past the image and its bss, which `load` mapped in whole pages.
    let past_image = IMAGE_BASE + (data.len() + bss_size as usize).next_multiple_of(0x1000) as u32;
    super::maple_live::install_warehouse_cap(core, system.aid(), past_image)?;
    super::oz::install_local_fights(core, system, jvm, past_image)?;

    register_wipic_svc_handler(core, system, jvm)?;
    register_init_svc_handler(core, jvm)?;

    tracing::debug!("Loaded at {IMAGE_BASE:#x}, size {:#x}, bss {bss_size:#x}", data.len());

    let ptr_param_0 = Allocator::alloc(core, size_of::<InitParam0>() as u32)?;
    write_generic(core, ptr_param_0, InitParam0 { unk: 0 })?;

    let ptr_param_1 = Allocator::alloc(core, size_of::<InitParam1>() as u32)?;
    write_generic(core, ptr_param_1, InitParam1 { ptr_jvm_exception_context })?;

    let param_3 = InitParam3 {
        unk1: 0,
        unk2: 0,
        unk3: 0,
        unk4: 0,
        boolean: b'Z' as u32,
        char: b'C' as u32,
        float: b'F' as u32,
        double: b'D' as u32,
        byte: b'B' as u32,
        short: b'S' as u32,
        int: b'I' as u32,
        long: b'J' as u32,
    };

    let ptr_param_3 = Allocator::alloc(core, size_of::<InitParam3>() as u32)?;
    write_generic(core, ptr_param_3, param_3)?;

    let param_4 = InitParam4 {
        fn_get_interface: core.make_svc_stub(SVC_CATEGORY_INIT, InitSvcId::GetInterface)?,
        fn_java_throw: core.make_svc_stub(SVC_CATEGORY_INIT, InitSvcId::JavaThrow)?,
        // The throw that takes an object rather than a class name; see
        // `java_throw_instance`. It is what a `throw` in a title's own source
        // compiles to, so every title that raises an exception of its own needs
        // it - 주타이쿤2 died on the zero this word used to be.
        unk1: core.make_svc_stub(SVC_CATEGORY_INIT, InitSvcId::JavaThrowInstance)?,
        unk2: core.make_svc_stub(SVC_CATEGORY_INIT, INIT_PARAM_4_UNNAMED + 3)?,
        fn_java_check_type: core.make_svc_stub(SVC_CATEGORY_INIT, InitSvcId::JavaCheckType)?,
        fn_java_new: core.make_svc_stub(SVC_CATEGORY_INIT, InitSvcId::JavaNew)?,
        fn_java_array_new: core.make_svc_stub(SVC_CATEGORY_INIT, InitSvcId::JavaArrayNew)?,
        // Called on each object a static field holds, by a routine of the
        // module's own that marks what it can reach for the handset's
        // collector. Nothing here calls that routine; see `mark_object`.
        unk6: core.make_svc_stub(SVC_CATEGORY_INIT, InitSvcId::MarkObject)?,
        fn_java_class_load: core.make_svc_stub(SVC_CATEGORY_INIT, InitSvcId::JavaClassLoad)?,
        unk7: core.make_svc_stub(SVC_CATEGORY_INIT, INIT_PARAM_4_UNNAMED + 9)?,
        // A string into a byte buffer - see `string_to_bytes`.
        unk8: core.make_svc_stub(SVC_CATEGORY_INIT, InitSvcId::StringToBytes)?,
        fn_alloc: core.make_svc_stub(SVC_CATEGORY_INIT, InitSvcId::Alloc)?,
    };

    // The table runs on past `InitParam4`. The words after it are read by
    // titles built on the 2009 toolchain - 놈4, 디펜스히어로, 원조낚시광3,
    // 미니파이터, 컴투스프로야구2010 - and made with this one at its twelve
    // words, the first of them took a heap word beyond its end for the
    // function that answers an object's class, and jumped to whatever that
    // word held.
    let ptr_param_4 = Allocator::alloc(core, INIT_PARAM_4_SLOTS * size_of::<u32>() as u32)?;
    write_generic(core, ptr_param_4, param_4)?;
    for slot in (size_of::<InitParam4>() / size_of::<u32>()) as u32..INIT_PARAM_4_SLOTS {
        let stub = if slot == INIT_PARAM_4_OBJECT_CLASS {
            core.make_svc_stub(SVC_CATEGORY_INIT, InitSvcId::ObjectClass)?
        } else {
            core.make_svc_stub(SVC_CATEGORY_INIT, INIT_PARAM_4_UNNAMED + slot)?
        };
        write_generic(core, ptr_param_4 + slot * size_of::<u32>() as u32, stub)?;
    }

    // The ordinary module opens with a stub of its own that rebases the image
    // and answers with a `WipiExe`, and takes the bss size. A relocated one is
    // rebased here instead and names its entry in its header; what it takes is
    // a pointer to the host's own functions, the first of which it calls to
    // ask for an interface by name.
    let (entry, argument) = match &relocated {
        Some(module) => {
            module.relocate(core, data, IMAGE_BASE)?;
            module.rebase_module_fields(core, data, IMAGE_BASE)?;

            let jumps = module.base(IMAGE_BASE) + module.jump_table(data)?;
            for slot in 0..crate::module::RelocatedModule::JUMP_TABLE_ENTRIES {
                let stub = core.make_svc_stub(SVC_CATEGORY_MODULE_JUMP, slot)?;
                write_generic(core, jumps + slot * size_of::<u32>() as u32, stub)?;
            }

            // Both ways the module reaches its context: `fp` for the code that
            // was handed it, and the word at `+0x20` for the code that reads it
            // out of the image - a method's epilogue puts the handler chain
            // back through that one.
            let vm_context = module_vm_context(core, ptr_jvm_context)?;
            let pool = module.base(IMAGE_BASE) + module.constant_pool(data)?;
            write_generic(core, vm_context + VM_CONTEXT_POOL, pool)?;
            let interface = get_module_interface(core)?;
            write_generic(core, vm_context + VM_CONTEXT_INTERFACE, interface)?;
            core.reserve_fp(vm_context);
            write_generic(
                core,
                module.base(IMAGE_BASE) + crate::module::RelocatedModule::VM_CONTEXT_OFFSET as u32,
                vm_context,
            )?;

            tracing::debug!("{filename}: jump table at {jumps:#x}, VM context at {vm_context:#x}");

            let entry = module.entry(data, IMAGE_BASE)?;
            tracing::debug!(
                "Relocated {filename} at {:#x}: {} relocations, bss {:#x}, entry {entry:#x}",
                module.base(IMAGE_BASE),
                module.relocations,
                module.bss_size
            );

            (entry, ptr_param_4)
        }
        None => (IMAGE_BASE + 1, bss_size),
    };

    let entry_result = core.run_function::<u32>(entry, &[argument]).await?;

    // The two kinds answer differently. The ordinary module hands back its
    // `WipiExe`, whose `ExeInterface` carries the functions below. A relocated
    // one answers zero - "the interface I asked for was there" - and keeps
    // what it built in its module descriptor, so the one function the rest of
    // this runtime asks of a module, `fn_get_class`, is written for it here.
    if let Some(module) = &relocated {
        if entry_result != 0 {
            return Err(WieError::FatalError(format!("{filename} refused to start: {entry_result:#x}")));
        }

        let descriptor = module.base(IMAGE_BASE) + module.descriptor(data)?;
        let classes: u32 = read_generic(core, descriptor + size_of::<u32>() as u32)?;
        tracing::debug!("{filename} started: module descriptor at {descriptor:#x}, {classes} classes");

        // A class's parent is an address once the module's imports are
        // resolved, and the index its constant pool names it at before that.
        // The ordinary module resolves them inside `fn_init`, calling back
        // through `java_class_load`. A relocated one has no `fn_init` to
        // call, so the same step is made here.
        let pool = module.base(IMAGE_BASE) + module.constant_pool(data)?;
        resolve_module_imports(core, jvm, descriptor, pool).await?;

        let mut rebased = BTreeSet::new();
        for ptr_class in module_classes(core, descriptor)? {
            rebase_module_class_fields(core, descriptor, ptr_class, &mut rebased)?;
        }

        build_module_vtables(core, descriptor)?;

        return Ok(ExeInterfaceFunctions {
            unk1: 0,
            unk2: 0,
            fn_init: 0,
            fn_get_default_dll: 0,
            fn_get_class: core.make_svc_stub(SVC_CATEGORY_MODULE_CLASS, descriptor)?,
            fn_unk2: 0,
            fn_unk3: 0,
        });
    }

    let wipi_exe = entry_result;
    tracing::debug!("Got wipi_exe {wipi_exe:#x}");

    let wipi_exe: WipiExe = read_generic(core, wipi_exe)?;
    let exe_interface: ExeInterface = read_generic(core, wipi_exe.ptr_exe_interface)?;
    let exe_interface_functions: ExeInterfaceFunctions = read_generic(core, exe_interface.ptr_functions)?;

    tracing::debug!("Call init at {:#x}", exe_interface_functions.fn_init);
    let result = core
        .run_function::<u32>(
            exe_interface_functions.fn_init,
            &[ptr_param_0, ptr_param_1, ptr_jvm_context, ptr_param_3, ptr_param_4],
        )
        .await?;

    if result != 0 {
        return Err(WieError::FatalError(format!("Init failed with code {result:#x}")));
    }

    // call init
    let result = core.run_function::<u32>(wipi_exe.fn_init, &[]).await?;
    if result != 0 {
        return Err(WieError::FatalError(format!("wipi init failed with code {result:#x}")));
    }

    Ok(exe_interface_functions)
}

async fn get_interface(core: &mut ArmCore, ptr_name: u32) -> Result<u32> {
    tracing::trace!("get_interface({ptr_name:#x})");

    let name = String::from_utf8(read_null_terminated_string_bytes(core, ptr_name)?).unwrap();

    match name.as_str() {
        "WIPIC_knlInterface" => get_wipic_knl_interface(core),
        "WIPI_JBInterface" => get_wipi_jb_interface(core),
        "MNInterface" => get_module_interface(core),
        _ => {
            tracing::warn!("Unknown {name}");

            Ok(0)
        }
    }
}

/// A word of the host-function table nothing has been found to answer. It
/// says which one was reached and answers zero, rather than leave the title to
/// jump to whatever a word past the table's end happened to hold.
fn unnamed_init_slot(core: &mut ArmCore, slot: u32, lr: u32) -> Result<()> {
    tracing::warn!(
        "Unnamed init function +{:#x} ({:#x}, {:#x}, {:#x}) from lr={lr:#x}",
        slot * size_of::<u32>() as u32,
        core.read_param(0)?,
        core.read_param(1)?,
        core.read_param(2)?
    );

    0u32.write(core, lr)
}

/// `+0x50`: the class record of an object. A title's compiled virtual call
/// takes the vtable out of what this answers (`+0xc`), and its `checkcast`
/// hands it on to `java_check_type`.
async fn object_class(core: &mut ArmCore, _: &mut (), ptr_instance: u32) -> Result<u32> {
    tracing::trace!("object_class({ptr_instance:#x})");

    if ptr_instance == 0 {
        tracing::warn!("object_class(null)");

        return Ok(0);
    }

    Ok(KtfJvmSupport::class_instance_from_raw(core, ptr_instance).class()?.ptr_raw)
}

/// `+0x1c`: marks an object reachable for the handset's collector. The module
/// calls it from a routine of its own that walks its static fields, which the
/// handset's collector calls and this runtime never does; it has its own
/// collector, which finds those fields itself.
async fn mark_object(_: &mut ArmCore, _: &mut (), ptr_instance: u32) -> Result<u32> {
    tracing::trace!("mark_object({ptr_instance:#x})");

    Ok(0)
}

/// `+0x28`: a string's text into `buffer`, as the handset's bytes, ending in a
/// zero within `size` bytes. The module turns the arguments its Java side was
/// started with into a C `argv` this way, sizing each buffer to the string's
/// length and one more.
async fn string_to_bytes(core: &mut ArmCore, jvm: &mut Jvm, ptr_string: u32, buffer: u32, size: u32) -> Result<u32> {
    tracing::trace!("string_to_bytes({ptr_string:#x}, {buffer:#x}, {size})");

    if ptr_string == 0 || size == 0 {
        return Ok(0);
    }

    let instance: Box<dyn ClassInstance> = Box::new(KtfJvmSupport::class_instance_from_raw(core, ptr_string));
    let text = match JavaLangString::to_rust_string(jvm, &instance).await {
        Ok(x) => x,
        Err(x) => return Err(JvmSupport::to_wie_err(jvm, x).await),
    };
    let bytes = encoding_rs::EUC_KR.encode(&text).0;
    let length = bytes.len().min(size as usize - 1);

    core.write_bytes(buffer, &bytes[..length])?;
    write_generic(core, buffer + length as u32, 0u8)?;

    Ok(length as u32)
}

async fn alloc(core: &mut ArmCore, _: &mut (), a0: u32) -> Result<u32> {
    tracing::trace!("alloc({a0})");

    Allocator::alloc(core, a0)
}

#[cfg(test)]
mod tests {
    use wie_core_arm::ArmCore;
    use wie_util::write_generic;

    use crate::runtime::svc_ids::{WIPICGraphicsMethodId, WIPICKernelMethodId, WIPICTableId};

    use super::{native_module_target, native_veneer_pushes};

    const CODE: u32 = 0x100000;

    /// A `bl` at `CODE` to a veneer at `CODE + 0x100` that begins `push`;
    /// answers the `lr` the call leaves.
    fn call_through(core: &mut ArmCore, push: u16) -> u32 {
        core.map(CODE, 0x1000).unwrap();
        // bl +0xfc from CODE + 4: the high half carries bits 22-12, the low half 11-1.
        write_generic(core, CODE, 0xf000u16).unwrap();
        write_generic(core, CODE + 2, 0xf800u16 | (0xfc >> 1)).unwrap();
        write_generic(core, CODE + 0x100, push).unwrap();

        (CODE + 4) | 1
    }

    #[test]
    fn a_two_word_veneer_is_read_off_its_push() {
        let mut core = ArmCore::new(false, None).unwrap();
        let lr = call_through(&mut core, 0xb403);
        core.write_return_value(&[0, 0x1234]).unwrap();

        assert_eq!(native_veneer_pushes(&core, 232, lr).unwrap(), 2);
    }

    #[test]
    fn a_zero_handed_to_slot_zero_is_not_taken_for_its_offset() {
        // O2JAM's `printk` of a zero: `r1` is 0, which is slot 0's offset, and
        // the veneer pushed `r0` alone.
        let mut core = ArmCore::new(false, None).unwrap();
        let lr = call_through(&mut core, 0xb401);
        core.write_return_value(&[0, 0]).unwrap();

        assert_eq!(native_veneer_pushes(&core, 0, lr).unwrap(), 1);
    }

    #[test]
    fn native_slots_land_on_the_functions_o2jam_uses_them_as() {
        assert_eq!(
            native_module_target(34),
            Some(WIPICTableId::Graphics.function_id(WIPICGraphicsMethodId::GetScreenFramebuffer))
        );
        assert_eq!(
            native_module_target(53),
            Some(WIPICTableId::Graphics.function_id(WIPICGraphicsMethodId::FlushLcd))
        );
        assert_eq!(
            native_module_target(10),
            Some(WIPICTableId::Kernel.function_id(WIPICKernelMethodId::SetTimer))
        );
        assert_eq!(native_module_target(160), Some(WIPICTableId::NativeModule.function_id(160u16)));
        assert_eq!(native_module_target(6), None);
        assert_eq!(native_module_target(173), Some(WIPICTableId::NativeModule.function_id(173u16)));
        assert_eq!(native_module_target(175), None);
    }
}

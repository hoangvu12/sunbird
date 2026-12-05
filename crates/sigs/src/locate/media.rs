//! What paints a message's pictures on Desktop.
//!
//! Every raster image ends in GPUI's `Window::paint_image` (`Img`, emoji in
//! text runs, custom elements).
//!
//! `paint_image` builds the same `PolychromeSprite` as `paint_emoji`, which
//! loads the literal `"Callback above only errors or returns Some"`, so it is
//! the busiest caller of one of `paint_emoji`'s callees that takes seven
//! arguments and reads a byte (`grayscale`) from the last.

use iced_x86::{
   Decoder,
   DecoderOptions,
   FlowControl,
   Instruction,
   Mnemonic,
   OpKind,
   Register,
};

use crate::{
   Found,
   index::{
      Func,
      Index,
      Isa,
      Op,
      flow,
   },
   locate::{
      image::ImgBuilders,
      stack_arity,
   },
};

/// The string `paint_glyph` and `paint_emoji` panic with.
const SPRITE_PANIC: &[u8] = b"Callback above only errors or returns Some";

/// `paint_image`'s arguments: window, bounds, clip bounds, corner radii, the
/// image, its frame and `grayscale`.
pub const PAINT_IMAGE_ARGS: usize = 7;

/// Callers `paint_image` had on Windows 2498 (ten), with room for drift.
const MIN_PAINT_IMAGE_CALLERS: usize = 4;

/// `drop_in_place`, size, align, then `ElementObject`'s methods in declaration
/// order: `inner_element`, `request_layout`, `prepaint`, `paint`,
/// `layout_as_root`.
const VTABLE_WORDS: usize = 8;
const INNER_ELEMENT: usize = 3;
const REQUEST_LAYOUT: usize = 4;
const PAINT: usize = 6;
const LAYOUT_AS_ROOT: usize = 7;

/// Where `AnyElement` keeps its vtable pointer, after the arena flag and the
/// element pointer.
const ANY_ELEMENT_VTABLE: i64 = 0x10;

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct MediaPaint {
   /// `Window::paint_image(&mut self, bounds: &Bounds, clip: &Bounds, radii:
   /// &Corners, data: Arc<RenderImage>, frame: usize, grayscale: bool)`.
   pub paint_image:    usize,
   pub div:            ElementVtable,
   pub img:            ElementVtable,
   /// Where a `Drawable<Img>` keeps the `Img`'s `ImageSource`.
   pub img_source:     usize,
   /// The `ImageSource` tags (a word at its start) whose `SharedString`
   /// follows 8 bytes in: `Resource::Uri` and `Resource::Embedded`.
   pub string_sources: [u64; 2],
}

/// A `Drawable<E>`'s `dyn ElementObject` vtable.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct ElementVtable {
   pub table:   usize,
   /// Its length in bytes.
   pub len:     usize,
   /// Byte offset of `paint(&mut self, &mut Window, &mut App)` in it.
   pub paint:   usize,
   /// Where the element sits in its `Drawable`.
   pub element: usize,
}

/// Everything above, from GPUI's `Div::into_any_element` and the `Img`
/// builders. Only x86-64 builds are read.
pub fn media_paint(ix: &Index<'_>, div_into_any: usize, img: &ImgBuilders) -> Found<MediaPaint> {
   if !matches!(ix.isa, Isa::X86_64 { .. }) {
      return Err("media paint is read on x86-64 only".to_owned());
   }
   let div = element_vtable(ix, div_into_any)?;
   let img_vtable = element_vtable(ix, img.into_any)?;
   let (source, string_sources) = img_source(ix, img.new)?;
   if source + 32 > img.size {
      return Err(format!("Img source {source:#x} is past its size {:#x}", img.size));
   }
   Ok(MediaPaint {
      paint_image: paint_image(ix)?,
      div,
      img: img_vtable,
      img_source: img_vtable.element + source,
      string_sources,
   })
}

fn decode(ix: &Index<'_>, func: &Func<'_>) -> Found<Vec<Instruction>> {
   let bytes = ix
      .image
      .read(func.start, func.end - func.start)
      .ok_or_else(|| format!("{:#x} is unreadable", func.start))?;
   Ok(Decoder::with_ip(64, bytes, func.start as u64, DecoderOptions::NONE)
      .into_iter()
      .collect())
}

fn paint_image(ix: &Index<'_>) -> Found<usize> {
   /// Callees shared this widely are allocators and panics, not scene inserts.
   const MAX_SHARED: usize = 16;
   let painters = ix.literal(SPRITE_PANIC);
   let painter_starts = painters.iter().map(|func| func.start).collect::<Vec<_>>();
   if painter_starts.is_empty() {
      return Err("no sprite painter loads its panic".to_owned());
   }
   let mut candidates = Vec::new();
   for painter in painters.iter() {
      for callee in painter.calls() {
         let Ok(callee) = ix.func(callee) else {
            continue;
         };
         let callers = callee.callers();
         if callers.iter().count() > MAX_SHARED {
            continue;
         }
         for caller in callers.iter() {
            if painter_starts.contains(&caller.start)
               || stack_arity(ix, caller) != Some(PAINT_IMAGE_ARGS)
               || !reads_stack_byte(ix, caller, PAINT_IMAGE_ARGS - 1)
            {
               continue;
            }
            candidates.push((caller.start, caller.callers().iter().count()));
         }
      }
   }
   candidates.sort_unstable();
   candidates.dedup();
   candidates.sort_by_key(|&(_, callers)| std::cmp::Reverse(callers));
   match candidates[..] {
      [(start, callers), ..]
         if callers >= MIN_PAINT_IMAGE_CALLERS
            && candidates.get(1).is_none_or(|&(_, next)| next < callers) =>
      {
         Ok(start)
      },
      _ => Err(format!("paint_image candidates: {candidates:x?}")),
   }
}

fn reads_stack_byte(ix: &Index<'_>, func: &Func<'_>, arg: usize) -> bool {
   let Isa::X86_64 { win64 } = ix.isa else {
      return false;
   };
   let registers = (0..16).take_while(|&n| ix.isa.arg(n).is_some()).count();
   let Some(slot) = arg.checked_sub(registers) else {
      return false;
   };
   // Above the return address, and on Win64 the callee's 32-byte home space.
   let first: isize = if win64 { 0x28 } else { 8 };
   let Ok(slot) = isize::try_from(slot * 8) else {
      return false;
   };
   let mut found = false;
   flow::walk(ix.isa, &func.steps(), |_, step, vals| {
      if let Op::Load {
         base,
         offset,
         size: 1,
         ..
      } = step.op
         && let flow::Val::Stack(at) = vals[usize::from(base)]
      {
         found |= at + offset == first + slot;
      }
   });
   found
}

/// The vtable an `into_any_element` (or the `AnyElement::new` it calls) puts
/// in the `AnyElement` it returns, checked to hold `ElementObject`'s methods
/// in the order [`PAINT`] assumes.
fn element_vtable(ix: &Index<'_>, into_any: usize) -> Found<ElementVtable> {
   let start = follow_jump(ix, into_any);
   let func = ix.func(start)?;
   let mut tables = vtables_stored(ix, &func)?;
   if tables.is_empty() {
      for callee in func.calls() {
         if let Ok(callee) = ix.func(follow_jump(ix, callee)) {
            tables.extend(vtables_stored(ix, &callee)?);
         }
      }
   }
   let table = crate::only(tables, &format!("element vtables {into_any:#x} stores"))?;
   check_vtable(ix, table)
}

fn vtables_stored(ix: &Index<'_>, func: &Func<'_>) -> Found<Vec<usize>> {
   let code = decode(ix, func)?;
   Ok(code
      .windows(2)
      .filter_map(|pair| {
         let [load, store] = pair else { return None };
         let is_lea = load.mnemonic() == Mnemonic::Lea && load.is_ip_rel_memory_operand();
         let stores = store.mnemonic() == Mnemonic::Mov
            && store.op0_kind() == OpKind::Memory
            && store.op1_kind() == OpKind::Register
            && store.op1_register() == load.op0_register()
            && store.memory_base() != Register::RSP
            && store.memory_base() != Register::RBP
            && store.memory_index() == Register::None
            && store.memory_displacement64() == ANY_ELEMENT_VTABLE as u64;
         (is_lea && stores)
            .then(|| usize::try_from(load.ip_rel_memory_address()).ok())
            .flatten()
            .filter(|&table| !ix.image.is_code(table))
      })
      .collect())
}

fn follow_jump(ix: &Index<'_>, start: usize) -> usize {
   ix.image
      .read(start, 16)
      .map(|bytes| Decoder::with_ip(64, bytes, start as u64, DecoderOptions::NONE).decode())
      .filter(|insn| insn.flow_control() == FlowControl::UnconditionalBranch)
      .and_then(|insn| usize::try_from(insn.near_branch_target()).ok())
      .filter(|&target| ix.image.is_code(target))
      .unwrap_or(start)
}

fn check_vtable(ix: &Index<'_>, table: usize) -> Found<ElementVtable> {
   let words = (0..VTABLE_WORDS)
      .map(|n| ix.image.read_usize(table + n * 8))
      .collect::<Option<Vec<_>>>()
      .ok_or_else(|| format!("vtable {table:#x} is unreadable"))?;
   let (size, align) = (words[1], words[2]);
   if size == 0 || size > 0x10000 || !align.is_power_of_two() || align > 16 {
      return Err(format!("vtable {table:#x} holds size {size:#x}, align {align:#x}"));
   }
   if let Some(at) = (INNER_ELEMENT..VTABLE_WORDS).find(|&n| !ix.image.is_code(words[n])) {
      return Err(format!("vtable {table:#x} slot {at} is no code"));
   }
   let element = inner_element(ix, words[INNER_ELEMENT])
      .ok_or_else(|| format!("vtable {table:#x} opens with no inner_element"))?;
   let request_layout = follow_jump(ix, words[REQUEST_LAYOUT]);
   let lays_out = ix
      .func(follow_jump(ix, words[LAYOUT_AS_ROOT]))
      .is_ok_and(|func| func.calls().contains(&request_layout));
   if !lays_out {
      return Err(format!("vtable {table:#x}'s layout_as_root skips request_layout"));
   }
   if !forwards_three(ix, words[PAINT]) {
      return Err(format!("vtable {table:#x}'s paint takes no (self, window, cx)"));
   }
   Ok(ElementVtable {
      table,
      len: VTABLE_WORDS * 8,
      paint: PAINT * 8,
      element,
   })
}

fn inner_element(ix: &Index<'_>, at: usize) -> Option<usize> {
   let bytes = ix.image.read(at, 24)?;
   let code = Decoder::with_ip(64, bytes, at as u64, DecoderOptions::NONE)
      .into_iter()
      .take(3)
      .collect::<Vec<_>>();
   let [first, second, third] = &code[..] else {
      return None;
   };
   let element = match first.mnemonic() {
      Mnemonic::Mov
         if first.op0_register() == Register::RAX && first.op1_register() == Register::RCX =>
      {
         0
      },
      Mnemonic::Lea
         if first.op0_register() == Register::RAX
            && first.memory_base() == Register::RCX
            && first.memory_index() == Register::None =>
      {
         usize::try_from(first.memory_displacement64()).ok()?
      },
      _ => return None,
   };
   let any = second.mnemonic() == Mnemonic::Lea
      && second.op0_register() == Register::RDX
      && second.is_ip_rel_memory_operand();
   (any && third.mnemonic() == Mnemonic::Ret).then_some(element)
}

/// Whether the method at `at` hands its three arguments on one register up,
/// `mov r9, r8; mov r8, rdx; mov rdx, rcx`, as a unit-returning wrapper over
/// `Drawable::paint` does to make room for that call's return slot.
fn forwards_three(ix: &Index<'_>, at: usize) -> bool {
   const HEAD: usize = 8;
   let Some(bytes) = ix.image.read(at, HEAD * 15) else {
      return false;
   };
   let moves = Decoder::with_ip(64, bytes, at as u64, DecoderOptions::NONE)
      .into_iter()
      .take(HEAD)
      .take_while(|insn| !matches!(insn.flow_control(), FlowControl::Call | FlowControl::Return))
      .filter(|insn| insn.mnemonic() == Mnemonic::Mov && insn.op1_kind() == OpKind::Register)
      .map(|insn| (insn.op0_register(), insn.op1_register()))
      .collect::<Vec<_>>();
   [
      (Register::R9, Register::R8),
      (Register::R8, Register::RDX),
      (Register::RDX, Register::RCX),
   ]
   .iter()
   .all(|pair| moves.contains(pair))
}

fn img_source(ix: &Index<'_>, new: usize) -> Found<(usize, [u64; 2])> {
   let func = ix.func(new)?;
   let code = decode(ix, &func)?;
   // `img` keeps its return slot (`rcx`) and the string (`rdx`, `r8`) in
   // other registers before its first call.
   let mut out = Register::RCX;
   let (mut ptr, mut len) = (Register::RDX, Register::R8);
   for (index, insn) in code.iter().enumerate() {
      if insn.mnemonic() == Mnemonic::Mov
         && insn.op0_kind() == OpKind::Register
         && insn.op1_kind() == OpKind::Register
      {
         let (to, from) = (insn.op0_register(), insn.op1_register());
         if from == Register::RCX {
            out = to;
         } else if from == Register::RDX {
            ptr = to;
         } else if from == Register::R8 {
            len = to;
         }
      }
      if insn.flow_control() != FlowControl::Call {
         continue;
      }
      let before = &code[index.saturating_sub(4)..index];
      let passes = |arg: Register, held: Register| {
         before.iter().any(|insn| {
            insn.mnemonic() == Mnemonic::Mov
               && insn.op0_register() == arg
               && insn.op1_kind() == OpKind::Register
               && insn.op1_register() == held
         })
      };
      let into = before.iter().rev().find(|insn| {
         insn.mnemonic() == Mnemonic::Lea && insn.op0_register() == Register::RCX
      });
      if passes(Register::RDX, ptr)
         && passes(Register::R8, len)
         && let Some(into) = into
         && matches!(into.memory_base(), Register::RSP | Register::RBP)
      {
         let slot = into.memory_displacement64().cast_signed();
         let mut held = Vec::<(Register, usize)>::new();
         let mut copied = None::<usize>;
         for insn in &code[index + 1..] {
            if insn.op0_kind() == OpKind::Register
               && insn.op0_register().is_xmm()
               && insn.op1_kind() == OpKind::Memory
               && insn.memory_base() == into.memory_base()
            {
               let at = insn.memory_displacement64().cast_signed() - slot;
               held.retain(|&(reg, _)| reg != insn.op0_register());
               if let Ok(at @ 0..32) = usize::try_from(at) {
                  held.push((insn.op0_register(), at));
               }
            } else if insn.op0_kind() == OpKind::Memory
               && insn.memory_base() == out
               && insn.op1_kind() == OpKind::Register
               && let Some(&(_, at)) = held.iter().find(|&&(reg, _)| reg == insn.op1_register())
               && let Some(source) = usize::try_from(insn.memory_displacement64())
                  .ok()
                  .and_then(|to| to.checked_sub(at))
            {
               copied = Some(copied.map_or(source, |found| found.min(source)));
            }
         }
         let source = copied.ok_or("img copies no ImageSource into its result")?;
         let convert = usize::try_from(insn.near_branch_target())
            .map_err(|_| "img's string conversion has no target")?;
         return Ok((source, string_tags(ix, convert)?));
      }
   }
   Err("img converts no string into an ImageSource".to_owned())
}

fn string_tags(ix: &Index<'_>, convert: usize) -> Found<[u64; 2]> {
   let func = ix.func(convert)?;
   let code = decode(ix, &func)?;
   let out = code
      .iter()
      .take(24)
      .find(|insn| {
         insn.mnemonic() == Mnemonic::Mov
            && insn.op1_kind() == OpKind::Register
            && insn.op1_register() == Register::RCX
            && insn.op0_kind() == OpKind::Register
      })
      .map_or(Register::RCX, Instruction::op0_register);
   let stores = code
      .iter()
      .filter(|insn| {
         insn.mnemonic() == Mnemonic::Mov
            && insn.op0_kind() == OpKind::Memory
            && insn.memory_base() == out
            && insn.memory_index() == Register::None
            && insn.memory_displacement64() == 0
            && insn.op1_kind() == OpKind::Register
            && insn.op1_register() == Register::RAX
      })
      .map(Instruction::ip)
      .collect::<Vec<_>>();
   let tag_of = |insn: &Instruction| match insn.mnemonic() {
      Mnemonic::Xor
         if insn.op0_register() == Register::EAX && insn.op1_register() == Register::EAX =>
      {
         Some(0)
      },
      Mnemonic::Mov if insn.op0_register() == Register::EAX => insn.try_immediate(1).ok(),
      _ => None,
   };
   let mut tags = code
      .windows(2)
      .filter_map(|pair| {
         let [set, next] = pair else { return None };
         let reaches = stores.contains(&next.ip())
            || (next.flow_control() == FlowControl::UnconditionalBranch
               && stores.contains(&next.near_branch_target()));
         reaches.then(|| tag_of(set)).flatten()
      })
      .collect::<Vec<_>>();
   tags.sort_unstable();
   tags.dedup();
   match tags[..] {
      [first, second] => Ok([first, second]),
      _ => Err(format!("ImageSource string tags: {tags:?}")),
   }
}

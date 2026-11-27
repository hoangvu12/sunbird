//! The server rail's virtual list, so a rail row that changed height can be
//! measured again.
//!
//! The rail lays its items out in mana's `VirtualList`. In its measured mode
//! the list measures a row once, marks it measured, and keeps that height
//! until the row's key is invalidated, so a Home row that grows after its
//! first layout keeps its old height and the growth is drawn under the next
//! rows. `RailModel` holds the list's `Rc<RefCell<VirtualListState>>` in a
//! field it clones into the `rail-list` element on every render, and its rows
//! are the rail's items by index.
//!
//! The state's height update, which traces `row height changed`, decrements a
//! count of unmeasured rows as it marks one measured. The state's
//! `invalidate(key)` is the one other small function of the list that
//! increments that count, and a two-argument method takes the `RefCell`'s
//! mutable borrow around it. Another method borrows the state shared to copy
//! out the row at an index, a 16-byte `Option` whose key is its first word.

use std::collections::HashSet;

use phoenix_hook::{
   image::Image,
   x86::Line,
};

use super::{
   call_index,
   callee,
   callees,
   callers,
   function_code,
   lea_refs,
};
use crate::{
   Found,
   one,
};

const LIST_ID: &[u8] = b"rail-list";
const HEIGHT_TRACE: &[u8] = b"row height changed";
/// Lines before the `rail-list` load the handle is cloned in.
const CLONE_REACH: usize = 32;
/// Callees with more callers than this are shared helpers, not list code.
const MAX_CALLERS: usize = 64;
/// The largest the state's `invalidate` and its methods are expected to be.
const INVALIDATE_MAX: usize = 0x600;
const METHOD_MAX: usize = 0x80;
const SHARED_BORROW_LIMIT: &str = "7FFFFFFFFFFFFFFFh";

/// See the module docs.
#[derive(Clone, Copy, Debug)]
pub struct RailList {
   /// `RailModel`'s offset of the list's `Rc<RefCell<VirtualListState>>`.
   pub handle:     usize,
   /// The offset of the `RefCell`'s borrow flag in the `Rc`'s allocation.
   pub borrow:     usize,
   /// `(out: *mut [u64; 2], handle: *const Rc, index) -> out`, the row at
   /// `index`, borrowing the state shared.
   pub row_at:     usize,
   /// Where the row's `Option` tag sits, and its `None` value.
   pub row_tag:    usize,
   pub row_none:   u8,
   /// `(handle: *const Rc, key: u64)`, borrowing the state mutably to mark
   /// the row with `key` unmeasured.
   pub invalidate: usize,
}

pub fn rail_list(image: &Image<'_>) -> Found<RailList> {
   let handle = handle_field(image)?;
   let anchors = image.find_bytes(HEIGHT_TRACE);
   let mut updates = anchors
      .iter()
      .flat_map(|&anchor| lea_refs(image, anchor))
      .filter_map(|lea| image.function_bounds(lea))
      .collect::<Vec<_>>();
   updates.sort_unstable();
   updates.dedup();
   let (start, end) = one("virtual list height update", &updates)?;
   let update = decode(image, start, "virtual list height update")?;
   let counters = update
      .iter()
      .filter_map(|line| line.text.strip_prefix("dec qword ptr "))
      .filter_map(base_disp)
      .filter(|&(_, disp)| disp >= 0x100)
      .map(|(_, disp)| disp)
      .collect::<HashSet<_>>()
      .into_iter()
      .collect::<Vec<_>>();
   let counter = one("virtual list unmeasured count", &counters)?;

   let index = call_index(image);
   let list_code = callees(image, start, end)
      .into_iter()
      .filter(|&callee| index.sites(callee).take(MAX_CALLERS + 1).count() <= MAX_CALLERS)
      .collect::<Vec<_>>();
   let near = |func: usize, max: usize| {
      image
         .function_bounds(func)
         .is_some_and(|(from, to)| func == from && to - from <= max)
   };

   let mut row_ats = list_code
      .iter()
      .flat_map(|&get| {
         callers(image, get)
            .into_iter()
            .filter(|&method| near(method, METHOD_MAX))
            .filter(move |&method| copies_row(image, method, get))
      })
      .collect::<Vec<_>>();
   row_ats.sort_unstable();
   row_ats.dedup();
   let row_at = one("virtual list row at", &row_ats)?;
   let (row_tag, row_none) = row_tag(image, row_at)?;

   let mut cores = list_code
      .iter()
      .flat_map(|&shared| callers(image, shared))
      .filter(|&func| func != start && near(func, INVALIDATE_MAX))
      .filter(|&func| {
         decode(image, func, "").is_ok_and(|lines| {
            lines.iter().any(|line| {
               line
                  .text
                  .strip_prefix("inc qword ptr ")
                  .and_then(base_disp)
                  .is_some_and(|(_, disp)| disp == counter)
            })
         })
      })
      .collect::<Vec<_>>();
   cores.sort_unstable();
   cores.dedup();
   let core = one("virtual list invalidate", &cores)?;
   let mut wrappers = callers(image, core)
      .into_iter()
      .filter(|&func| near(func, METHOD_MAX))
      .filter_map(|func| Some((func, borrows_mut(image, func, core)?)))
      .collect::<Vec<_>>();
   wrappers.sort_unstable();
   wrappers.dedup();
   let (invalidate, borrow) = one("virtual list invalidate method", &wrappers)?;
   Ok(RailList {
      handle,
      borrow,
      row_at,
      row_tag,
      row_none,
      invalidate,
   })
}

/// The `RailModel` field cloned right before the `rail-list` element is
/// built: `mov r, [model + field]` and `inc qword ptr [r]`.
fn handle_field(image: &Image<'_>) -> Found<usize> {
   let ids = image.find_bytes(LIST_ID);
   let sites = ids
      .iter()
      .flat_map(|&id| lea_refs(image, id))
      .collect::<Vec<_>>();
   let site = one("rail-list load", &sites)?;
   let (render, _) = image
      .function_bounds(site)
      .ok_or("rail render has no unwind entry")?;
   let lines = decode(image, render, "rail render")?;
   let at = lines
      .iter()
      .position(|line| line.addr == site)
      .ok_or("rail-list load not decoded")?;
   let before = &lines[at.saturating_sub(CLONE_REACH)..at];
   before
      .iter()
      .enumerate()
      .rev()
      .find_map(|(pos, line)| {
         let (dst, src) = line.text.strip_prefix("mov ")?.split_once(',')?;
         let (_, field) = base_disp(src)?;
         let bumped = format!("inc qword ptr [{dst}]");
         before[pos + 1..]
            .iter()
            .take(3)
            .any(|next| next.text == bumped)
            .then_some(field)
      })
      .ok_or_else(|| "rail list handle clone not found".to_owned())
}

/// Whether `method` takes the state's shared borrow and passes the state's
/// row runs to `get`: `add rdx, runs` right before the call.
fn copies_row(image: &Image<'_>, method: usize, get: usize) -> bool {
   let Ok(lines) = decode(image, method, "") else {
      return false;
   };
   let shared = lines
      .iter()
      .any(|line| line.text.ends_with(SHARED_BORROW_LIMIT) && line.text.starts_with("mov "));
   shared
      && lines.iter().enumerate().any(|(at, line)| {
         callee(image, line) == Some(get)
            && lines[at.saturating_sub(3)..at]
               .iter()
               .any(|before| before.text.starts_with("add rdx,"))
      })
}

/// The tag test callers make on the row `row_at` copied out:
/// `cmp byte ptr [out + tag], none`.
fn row_tag(image: &Image<'_>, row_at: usize) -> Found<(usize, u8)> {
   let mut tags = call_index(image)
      .sites(row_at)
      .filter_map(|site| {
         let (func, _) = image.function_bounds(site)?;
         let lines = decode(image, func, "").ok()?;
         let at = lines.iter().position(|line| line.addr == site)?;
         lines[at + 1..].iter().take(3).find_map(|line| {
            let (operand, value) = line.text.strip_prefix("cmp byte ptr ")?.split_once(',')?;
            let (_, tag) = base_disp(operand)?;
            Some((tag, value.parse::<u8>().ok()?))
         })
      })
      .collect::<Vec<_>>();
   tags.sort_unstable();
   tags.dedup();
   let (tag, none) = one("virtual list row tag", &tags)?;
   if tag >= 16 {
      return Err(format!("virtual list row tag at {tag:#x} is past the row"));
   }
   Ok((tag, none))
}

/// The borrow flag offset if `func` takes `(handle, key)` and calls `core`
/// under the mutable borrow: `cmp qword ptr [r+flag],0`, then storing -1
/// there, and nothing read from a third argument.
fn borrows_mut(image: &Image<'_>, func: usize, core: usize) -> Option<usize> {
   let lines = decode(image, func, "").ok()?;
   if lines
      .iter()
      .any(|line| line.text.contains("r8") || line.text.contains("r9"))
   {
      return None;
   }
   let flag = lines.iter().find_map(|line| {
      let operand = line
         .text
         .strip_prefix("cmp qword ptr ")?
         .strip_suffix(",0")?;
      Some(base_disp(operand)?.1)
   })?;
   let taken = lines.iter().any(|line| {
      line
         .text
         .strip_prefix("mov qword ptr ")
         .and_then(|rest| rest.strip_suffix(",0FFFFFFFFFFFFFFFFh"))
         .and_then(base_disp)
         .is_some_and(|(_, disp)| disp == flag)
   });
   let calls = lines.iter().any(|line| callee(image, line) == Some(core));
   (taken && calls).then_some(flag)
}

fn decode(image: &Image<'_>, func: usize, name: &str) -> Found<Vec<Line>> {
   let code = function_code(image, func, name)?;
   Ok(phoenix_hook::x86::disasm(code, func, usize::MAX))
}

/// `[base+disp]` as `disasm` prints it, like `[r12+2F8h]`.
fn base_disp(operand: &str) -> Option<(&str, usize)> {
   let inner = operand.strip_prefix('[')?.strip_suffix(']')?;
   let (base, disp) = inner.split_once('+')?;
   if !base.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
      return None;
   }
   let disp = disp.strip_suffix('h').map_or_else(
      || disp.parse().ok(),
      |hex| usize::from_str_radix(hex, 16).ok(),
   )?;
   Some((base, disp))
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn reads_fields() {
      assert_eq!(base_disp("[r12+2F8h]"), Some(("r12", 0x2F8)));
      assert_eq!(base_disp("[rax+10h]"), Some(("rax", 0x10)));
      assert_eq!(base_disp("[rax+8]"), Some(("rax", 8)));
      assert_eq!(base_disp("[rax]"), None);
      assert_eq!(base_disp("[rcx+rdx*8]"), None);
   }
}

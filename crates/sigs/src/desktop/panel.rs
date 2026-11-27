//! Where plugin buttons join the user panel's mute and deafen buttons.
//!
//! One function builds each of the two buttons, loading the `user-panel-mute`
//! and `user-panel-deafen` element ids. A small function calls it twice and
//! returns both as `[AnyElement; 2]`, mute first, and the panel render calls
//! that once, handing the pair on to the panel's row as an array iterator. A
//! detour on that call can replace the mute button with a row holding the
//! plugin buttons and the mute button.

use phoenix_hook::{
   image::Image,
   x86::{
      Abi,
      Line,
      Slot,
   },
};

use super::{
   call_index,
   callee,
   function_code,
   hookable,
   loader_of,
   slot_of,
};
use crate::{
   Found,
   one,
};

const MUTE_ID: &[u8] = b"user-panel-mute";
const DEAFEN_ID: &[u8] = b"user-panel-deafen";
/// How many lines before the call its stacked arguments are stored in.
const ARG_LINES: usize = 24;
/// How many lines after the call the pair is handed on in.
const ITER_LINES: usize = 24;

/// The panel render's call of the function returning its mute and deafen
/// buttons.
#[derive(Clone, Copy, Debug)]
pub struct UserPanel {
   /// The call, `(sret, ..) -> [AnyElement; 2]`.
   pub site:  usize,
   /// The function it reaches.
   pub pair:  usize,
   /// Its integer arguments, the return pointer included.
   pub args:  usize,
   /// The panel render.
   pub panel: usize,
}

/// The user panel's mute and deafen buttons, see the module docs.
pub fn user_panel(image: &Image<'_>) -> Found<UserPanel> {
   let button = loader_of(image, "user panel mute button", MUTE_ID)?;
   if loader_of(image, "user panel deafen button", DEAFEN_ID)? != button {
      return Err("user panel mute and deafen come from different builders".to_owned());
   }
   let index = call_index(image);
   let builds = index.sites(button).collect::<Vec<_>>();
   let mut pairs = builds
      .iter()
      .filter_map(|&site| Some(image.function_bounds(site)?.0))
      .collect::<Vec<_>>();
   pairs.dedup();
   if builds.len() != 2 {
      return Err(format!("user panel buttons built {} times", builds.len()));
   }
   let pair = one("user panel button pair", &pairs)?;
   let sites = index.sites(pair).collect::<Vec<_>>();
   let site = one("user panel button pair call", &sites)?;
   let panel = image
      .function_bounds(site)
      .ok_or("user panel render has no unwind entry")?
      .0;
   let code = function_code(image, panel, "user panel render")?;
   let lines = phoenix_hook::x86::disasm(code, panel, usize::MAX);
   let at = lines
      .iter()
      .position(|line| line.addr == site)
      .ok_or("user panel button pair call not decoded")?;
   let call = &lines[at];
   if callee(image, call) != Some(pair) || !hookable(image, call) {
      return Err("user panel button pair call cannot be hooked".to_owned());
   }
   let abi = Abi::of(image);
   let args = arg_count(&lines[at.saturating_sub(ARG_LINES)..at], abi)
      .ok_or("user panel button pair arguments not decoded")?;
   let after = &lines[at + 1..lines.len().min(at + 1 + ITER_LINES)];
   if !after.iter().any(holds_two) {
      return Err("user panel button pair is not handed on as two elements".to_owned());
   }
   Ok(UserPanel {
      site,
      pair,
      args,
      panel,
   })
}

/// The integer arguments a call takes, from the stack slots stored before it:
/// every register, then each slot stored in a row from the first.
fn arg_count(before: &[Line], abi: Abi) -> Option<usize> {
   let stored = before
      .iter()
      .filter_map(|line| {
         let operand = line.text.strip_prefix("mov ")?.split(',').next()?;
         let operand = operand
            .strip_prefix("qword ptr ")
            .or_else(|| operand.strip_prefix("byte ptr "))
            .unwrap_or(operand);
         slot_of(operand, "rsp")
      })
      .collect::<Vec<_>>();
   let regs = abi.arg_regs().len();
   let stacked = (regs..regs + stored.len())
      .take_while(|&index| {
         matches!(abi.arg_slot(index), Slot::Stack(slot)
            if usize::try_from(slot).is_ok_and(|slot| stored.contains(&slot)))
      })
      .count();
   (stacked > 0 || stored.is_empty()).then_some(regs + stacked)
}

/// `mov qword ptr [r+8],2`, the end of the array iterator over the pair.
fn holds_two(line: &Line) -> bool {
   line
      .text
      .strip_prefix("mov qword ptr [")
      .and_then(|text| text.strip_suffix("+8],2"))
      .is_some_and(|base| base.bytes().all(|byte| byte.is_ascii_alphanumeric()))
}

#[cfg(test)]
mod tests {
   use super::*;

   fn line(text: &str) -> Line {
      Line {
         addr:   0,
         len:    0,
         text:   text.to_owned(),
         target: None,
      }
   }

   #[test]
   fn counts_stacked_arguments() {
      let before = [
         line("mov [rsp+30h],r15"),
         line("mov [rsp+28h],r12"),
         line("mov [rsp+20h],rdx"),
         line("lea rcx,[rbp+0B80h]"),
      ];
      assert_eq!(arg_count(&before, Abi::Win64), Some(7));
      assert_eq!(arg_count(&before[1..], Abi::Win64), Some(6));
      assert_eq!(arg_count(&before[3..], Abi::Win64), Some(4));
      assert_eq!(arg_count(&before[..1], Abi::Win64), None);
   }

   #[test]
   fn sees_the_pair_iterator() {
      assert!(holds_two(&line("mov qword ptr [r8+8],2")));
      assert!(!holds_two(&line("mov qword ptr [r8+10h],2")));
      assert!(!holds_two(&line("mov qword ptr [r8+8],3")));
   }
}

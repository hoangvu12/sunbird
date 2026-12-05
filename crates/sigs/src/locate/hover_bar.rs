//! The message hover bar, the row of buttons over the hovered message.

use crate::{
   Found,
   index::{
      Func,
      Index,
      Op,
      Reg,
      Step,
      flow,
   },
   locate::stack_arity,
   one,
};

const BUTTONS_EVERY_BAR_HAS: [&str; 4] = ["react", "edit", "reply", "more"];
const QUICK_REACTIONS_LIST_REACH: usize = 4;

/// `hover_bar(props, cx, flag) -> node`, the hovered message's button bar.
///
/// The message body builder calls it with a copy of the bar's props on its
/// stack. Writing a button's `hide` to its props byte leaves the button out.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HoverBar {
   pub builder:         usize,
   /// Arguments with stack ones, or `None` when it reads none off the stack.
   pub args:            Option<usize>,
   pub buttons:         Vec<Button>,
   /// The props byte that shows the quick reactions while it holds 1.
   pub quick_reactions: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Button {
   /// The id Discord names the button by, like `react` or `more`.
   pub id:   String,
   pub flag: usize,
   pub hide: u8,
}

struct Read {
   at:     usize,
   reg:    Reg,
   offset: usize,
   size:   u8,
}

/// The builder, the one function loading the `msg-bar-` element id prefix.
///
/// It copies its props pointer to a saved register, then adds each button
/// through an adder taking the button's props byte:
///
/// ```text
/// mov dl, [rsi + flag]; lea r8, [..]; mov rcx, rax; call add_react
/// ```
///
/// Publish takes its byte in `r8b` and hides at 2 instead of 0. An adder, or
/// the function it forwards to, names its button with a lowercase literal it
/// passes as `(ptr, len)` in the second and third argument registers.
pub fn hover_bar(ix: &Index<'_>) -> Found<HoverBar> {
   let builder = ix.literal(b"msg-bar-").one("hover bar builder")?;
   let props = ix.isa.arg(0).ok_or("ISA has no arg0 register")?;
   let steps = builder.steps();
   let mut reads = Vec::new();
   let mut at = 0;
   flow::follow(ix.isa, &steps, props, |step, holds| {
      if let Op::Load {
         reg,
         base,
         offset,
         size,
      } = step.op
         && holds(base)
         && let Ok(offset) = usize::try_from(offset)
      {
         reads.push(Read {
            at,
            reg,
            offset,
            size,
         });
      }
      at += 1;
   });

   let mut buttons = Vec::<Button>::new();
   for (adder, read) in flag_calls(ix, &steps, &reads)? {
      let Some(id) = button_id(ix, adder) else {
         continue;
      };
      let hide = hidden_at(ix, adder, read.reg)?;
      if !buttons.iter().any(|button| button.id == id) {
         buttons.push(Button {
            id,
            flag: read.offset,
            hide,
         });
      }
   }
   if let Some(missing) = BUTTONS_EVERY_BAR_HAS
      .iter()
      .find(|&&id| !buttons.iter().any(|button| button.id == id))
   {
      return Err(format!(
         "hover bar {builder:?} adds no {missing} button, only {buttons:?}"
      ));
   }

   let lists = reads
      .iter()
      .filter(|flag| {
         flag.size == 1
            && reads.iter().any(|ptr| {
               ptr.size == 8
                  && (flag.at + 1..=flag.at + QUICK_REACTIONS_LIST_REACH).contains(&ptr.at)
                  && reads.iter().any(|len| {
                     len.size == 8
                        && len.offset == ptr.offset + 8
                        && (flag.at + 1..=flag.at + QUICK_REACTIONS_LIST_REACH).contains(&len.at)
                  })
            })
      })
      .map(|flag| flag.offset)
      .collect::<Vec<_>>();
   Ok(HoverBar {
      builder: builder.start,
      args: stack_arity(ix, &builder),
      buttons,
      quick_reactions: one("hover bar quick reactions flag", &lists)?,
   })
}

fn flag_calls<'r>(
   ix: &Index<'_>,
   steps: &[Step],
   reads: &'r [Read],
) -> Found<Vec<(usize, &'r Read)>> {
   let args = [1, 2].map(|n| ix.isa.arg(n));
   let mut since = 0;
   let mut found = Vec::new();
   for (at, step) in steps.iter().enumerate() {
      let Op::Call(target) = step.op else {
         continue;
      };
      let flag = reads.iter().rev().find(|read| {
         (since..at).contains(&read.at)
            && read.size == 1
            && args.contains(&Some(read.reg))
            && steps[read.at + 1..at]
               .iter()
               .all(|step| step.writes & 1 << read.reg == 0)
      });
      found.extend(flag.map(|flag| (target, flag)));
      since = at + 1;
   }
   if found.is_empty() {
      return Err("hover bar passes no props byte to a call".into());
   }
   Ok(found)
}

fn button_id(ix: &Index<'_>, adder: usize) -> Option<String> {
   let func = ix.func(adder).ok()?;
   let mut ids = literal_args(ix, &func);
   if ids.is_empty() {
      ids = func
         .calls()
         .into_iter()
         .filter_map(|callee| ix.func(callee).ok())
         .flat_map(|callee| literal_args(ix, &callee))
         .collect();
   }
   ids.sort_unstable();
   ids.dedup();
   match <[String; 1]>::try_from(ids) {
      Ok([id]) => Some(id),
      Err(_) => None,
   }
}

fn literal_args(ix: &Index<'_>, func: &Func<'_>) -> Vec<String> {
   let (Some(ptr_reg), Some(len_reg)) = (ix.isa.arg(1), ix.isa.arg(2)) else {
      return Vec::new();
   };
   let mut ptr = None;
   let mut len = None;
   let mut found = Vec::new();
   for step in func.steps() {
      match step.op {
         Op::Addr { reg, target } if reg == ptr_reg => ptr = Some(target),
         Op::Imm { reg, value } if reg == len_reg => len = Some(value),
         Op::Call(_) => {
            if let (Some(ptr), Some(len)) = (ptr, len.and_then(|len| usize::try_from(len).ok()))
               && let Some(bytes) = ix.image.read(ptr, len)
               && bytes
                  .iter()
                  .all(|&byte| byte.is_ascii_lowercase() || byte == b'-')
               && !bytes.is_empty()
            {
               found.extend(std::str::from_utf8(bytes).ok().map(str::to_owned));
            }
            ptr = None;
            len = None;
         },
         _ => {
            if step.writes & 1 << ptr_reg != 0 {
               ptr = None;
            }
            if step.writes & 1 << len_reg != 0 {
               len = None;
            }
         },
      }
   }
   found
}

/// The value that hides a button whose byte arrives in `reg`. Adders taking
/// it as a value compare it to their hiding value first, and the others show
/// at 1 through the pointer their wrapper passes.
fn hidden_at(ix: &Index<'_>, adder: usize, reg: Reg) -> Found<u8> {
   const OPENING: usize = 24;
   let head = ix.func(adder)?.head(OPENING);
   let value = head.iter().find_map(|step| {
      match step.op {
         Op::Cmp { reg: tested, value } if tested == reg => Some(value),
         _ => None,
      }
   });
   value.map_or(Ok(0), |value| {
      u8::try_from(value).map_err(|_| format!("hover bar adder {adder:#x} tests {value:#x}"))
   })
}

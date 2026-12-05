//! The right-click menus of guild channels, threads, DMs and group DMs, which
//! a plugin row joins right after Mark As Read.

use std::collections::HashMap;

use crate::{
   Found,
   index::{
      Func,
      Index,
      Isa,
      Op,
      Value,
      flow::{
         self,
         Val,
      },
   },
   locate::stack_arity,
   one,
};

/// A menu builder and how many words of arguments a hook on it takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Builder {
   pub addr: usize,
   pub args: usize,
}

/// Where the DM menu's input holds `Option<ChannelId>`, set on a DM row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DmInput {
   /// The argument holding `&input`.
   pub arg:        usize,
   /// The word that is 1 when `channel_id` holds the DM's channel.
   pub channel:    usize,
   pub channel_id: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ChannelMenus {
   /// `fn(out: &mut Vec<MenuItem>, channel_id, bool, cx) -> &mut Vec<MenuItem>`
   /// for guild text channels, categories and threads. Item 0 is Mark As Read
   /// (Mark Unread on a thread), and the list is empty for an unknown channel.
   pub guild:    Builder,
   /// `fn(out: &mut Vec<MenuItem>, channel_id, cx)` for a group DM. Item 0 is
   /// Mark As Read.
   pub group_dm: Builder,
   /// The user menu, `fn(out: &mut Vec<MenuItem>, user_id, _, _, &input, _,
   /// _)`. On a DM row it carries the channel and an item with id
   /// `mark-channel-read`.
   pub dm:       Builder,
   pub dm_input: DmInput,
}

pub fn channel_menus(ix: &Index<'_>) -> Found<ChannelMenus> {
   if ix.isa != (Isa::X86_64 { win64: true }) {
      return Err("channel menus read Win64 copies only".to_owned());
   }
   let guild = loading(ix, "guild channel menu", &[
      b"COLLAPSE_ALL_CATEGORIES",
      b"MARK_AS_READ",
   ])?;
   let group_dm = loading(ix, "group DM menu", &[
      b"LEAVE_GROUP_DM",
      b"EDIT_GDM",
      b"MARK_AS_READ",
   ])?;
   let dm = loading(ix, "DM menu", &[b"mark-channel-read"])?;
   let dm_input = dm_input(ix, &dm)?;
   Ok(ChannelMenus {
      guild: builder(ix, &guild),
      group_dm: builder(ix, &group_dm),
      dm: builder(ix, &dm),
      dm_input,
   })
}

fn register_args(ix: &Index<'_>) -> usize {
   (0..16).take_while(|&n| ix.isa.arg(n).is_some()).count()
}

fn builder(ix: &Index<'_>, func: &Func<'_>) -> Builder {
   Builder {
      addr: func.start,
      args: stack_arity(ix, func).unwrap_or_else(|| register_args(ix)),
   }
}

fn loading<'ix>(ix: &'ix Index<'_>, what: &str, needles: &[&[u8]]) -> Found<Func<'ix>> {
   let mut funcs = needles.iter().map(|needle| ix.literal(needle));
   let first = funcs.next().ok_or("no literal to look for")?;
   funcs.fold(first, |both, next| both.and(&next)).one(what)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Word {
   Imm(u64),
   Pointer(isize),
   Arg,
   Other,
}

fn dm_input(ix: &Index<'_>, dm: &Func<'_>) -> Found<DmInput> {
   const FIRST_STACK_ARG: isize = 0x20;
   const INPUT_SIZE: isize = 0x100;
   let sp = usize::from(ix.isa.sp());
   let args = register_args(ix);
   let arg_regs = (0..args).filter_map(|n| ix.isa.arg(n)).collect::<Vec<_>>();
   if stack_arity(ix, dm).is_none_or(|arity| arity <= args) {
      return Err("DM menu reads no stack argument".to_owned());
   }
   let mut found = Vec::new();
   for caller in dm.callers() {
      let steps = caller.steps();
      let mut stored = HashMap::<isize, Word>::new();
      flow::walk(ix.isa, &steps, |_, step, regs| {
         match step.op {
            Op::Store {
               value,
               base,
               offset,
               size: 8,
            } => {
               let Val::Stack(at) = regs[usize::from(base)] else {
                  return;
               };
               let word = match value {
                  Value::Imm(imm) => Word::Imm(imm),
                  Value::Reg(reg) => {
                     match regs[usize::from(reg)] {
                        Val::Stack(to) => Word::Pointer(to),
                        Val::Unknown if arg_regs.contains(&reg) => Word::Arg,
                        _ => Word::Other,
                     }
                  },
               };
               stored.insert(at + offset, word);
            },
            Op::Call(target) if target == dm.start => {
               let Val::Stack(at) = regs[sp] else {
                  return;
               };
               let Some(&Word::Pointer(input)) = stored.get(&(at + FIRST_STACK_ARG)) else {
                  return;
               };
               found.extend((0..INPUT_SIZE).step_by(8).filter(|&field| {
                  stored.get(&(input + field)) == Some(&Word::Imm(1))
                     && stored.get(&(input + field + 8)) == Some(&Word::Arg)
               }));
            },
            _ => {},
         }
      });
   }
   found.sort_unstable();
   found.dedup();
   let channel =
      usize::try_from(one("DM menu channel field", &found)?).map_err(|err| err.to_string())?;
   Ok(DmInput {
      arg: args,
      channel,
      channel_id: channel + 8,
   })
}

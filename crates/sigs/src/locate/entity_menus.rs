//! The user, server and role context menu builders, which plugin items join
//! next to [`super::menu::message_context_menu`]'s.
//!
//! Each builder returns its `Vec<MenuItem>` through the return slot and takes
//! what the menu is about in its first argument. Only argument registers are
//! read from a hooked call, so a builder whose arguments moved would hand
//! plugins wrong ids rather than touch memory, and the checks here refuse one
//! whose head no longer reads them the way the runtime does.

use crate::{
   Found,
   index::{
      Func,
      Index,
      Isa,
      Op,
   },
   locate::stack_arity,
};

/// A menu builder and how many words of arguments a detour on it forwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Builder {
   pub addr: usize,
   pub args: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EntityMenus {
   /// `fn(out, user_id, guild: Option<GuildId>, &input, _, _)` in
   /// `nav/menus/user.rs`. Every user menu of the chat, member list, DMs and
   /// voice funnels into it. `Option<GuildId>` arrives as a register pair: its
   /// tag in argument 2, the id in argument 3.
   pub user:       Builder,
   /// The direct calls of `user`. A menu on another surface may hook its
   /// entry, so plugin items join at its calls instead.
   pub user_calls: Vec<usize>,
   /// `fn(out, guild_id, bool, cx)` in `nav/menus/guild.rs`, a server icon's
   /// menu.
   pub guild:      Builder,
   /// `fn(out, &RoleId)`, the closure building a role pill's menu.
   pub role:       Builder,
}

const HEAD: usize = 160;

pub fn entity_menus(ix: &Index<'_>) -> Found<EntityMenus> {
   if ix.isa != (Isa::X86_64 { win64: true }) {
      return Err("entity menus read Win64 copies only".to_owned());
   }
   let user = loading(ix, "user menu", &[b"guild channel user menu", b"mark-channel-read"])?;
   if !keeps_arg(ix, &user, 1) || !tests_low_bit(ix, &user, 2) {
      return Err("user menu no longer takes (user, Option<guild>)".to_owned());
   }
   let user_calls = ix.call_sites(user.start);
   let direct = user_calls.iter().all(|&site| {
      ix.function(site).is_some_and(|caller| {
         caller
            .steps()
            .iter()
            .any(|step| step.at == site && step.op == Op::Call(user.start))
      })
   });
   if user_calls.is_empty() || !direct {
      return Err("user menu is reached by more than direct calls".to_owned());
   }
   let guild = loading(ix, "guild menu", &[
      b"Mark As Read",
      b"Invite to Server",
      b"Leave Server",
   ])?;
   if !keeps_arg(ix, &guild, 1) {
      return Err("guild menu no longer keeps its guild id".to_owned());
   }
   let role = role_menu(ix)?;
   Ok(EntityMenus {
      user: builder(ix, &user),
      user_calls,
      guild: builder(ix, &guild),
      role: builder(ix, &role),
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

fn keeps_arg(ix: &Index<'_>, func: &Func<'_>, index: usize) -> bool {
   let Some(arg) = ix.isa.slot_arg(index - 1) else {
      return false;
   };
   func
      .head(HEAD)
      .iter()
      .any(|step| matches!(step.op, Op::Move { src, .. } if src == arg))
}

fn tests_low_bit(ix: &Index<'_>, func: &Func<'_>, index: usize) -> bool {
   const LOW_BYTES: [&str; 4] = ["cl", "dl", "r8b", "r9b"];
   let Some(name) = ix.isa.slot_arg(index - 1).and_then(|reg| {
      let at = [1, 2, 8, 9].iter().position(|&known| known == reg)?;
      Some(LOW_BYTES[at])
   }) else {
      return false;
   };
   let Some(code) = ix.image.read(func.start, func.size()) else {
      return false;
   };
   let test = format!("test {name},1");
   phoenix_hook::x86::disasm(code, func.start, HEAD)
      .iter()
      .any(|line| line.text == test)
}

/// The closure building a role pill's menu: the one small caller of the small
/// Copy Role ID item, which reads the role id out of its environment for it
/// (`mov arg1, [env]`).
fn role_menu<'ix>(ix: &'ix Index<'_>) -> Found<Func<'ix>> {
   const SMALL: usize = 0x100;
   let item = ix
      .literal(b"Copy Role ID")
      .filter(|func| func.size() < SMALL)
      .one("Copy Role ID item")?;
   let menu = item
      .callers()
      .filter(|func| func.size() < SMALL)
      .one("role menu")?;
   let calls = menu.calls();
   if calls.iter().filter(|&&callee| callee == item.start).count() != 1 {
      return Err("role menu builds more than the Copy Role ID item".to_owned());
   }
   let Some(env) = ix.isa.slot_arg(0) else {
      return Err("ISA has no argument registers".to_owned());
   };
   let steps = menu.head(HEAD);
   let kept = steps.iter().find_map(|step| {
      match step.op {
         Op::Move { dst, src } if src == env => Some(dst),
         _ => None,
      }
   });
   let reads_env = kept.is_some_and(|kept| {
      steps.iter().any(|step| {
         matches!(step.op, Op::Load { reg, base, offset: 0, size: 8 } if reg == env && base == kept)
      })
   });
   if !reads_env {
      return Err("role menu no longer reads its role id from its environment".to_owned());
   }
   Ok(menu)
}

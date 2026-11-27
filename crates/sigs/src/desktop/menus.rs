//! The user, server, channel and role context menu builders, which plugin
//! items join next to [`super::message_context_menu`]'s.
//!
//! Each builder returns its `Vec<MenuItem>` through the hidden return pointer,
//! which its callers hand straight to the menu's finalizer, and takes what the
//! menu is about in its first argument. Only argument registers are read from a
//! hooked call, so a builder whose arguments moved hands plugins wrong ids
//! rather than touching memory.

use std::collections::HashSet;

use phoenix_hook::{
   image::Image,
   pattern::Pattern,
   x86::{
      self,
      Abi,
      Register,
   },
};

use super::{
   Prologue,
   callers,
   function_code,
   lea_refs_many,
   prologues,
   straight_calls,
};
use crate::{
   Found,
   one,
};

/// A context menu builder, `fn(sret: &mut Vec<MenuItem>, target, ..)`, and
/// the entry [`Image::hook_entry`] displaces.
#[derive(Clone, Copy)]
pub struct MenuBuilder {
   pub build_fn: usize,
   pub prologue: Prologue,
}

/// Win64 entry of a small closure: four pushes, `sub rsp, imm32` and
/// `lea rbp, [rsp + disp32]`.
const SMALL_FRAME: Prologue = Prologue {
   pattern: Pattern::new("55 56 57 53 48 81 EC ?? ?? ?? ?? 48 8D AC 24 ?? ?? ?? ??"),
   len:     19,
};

/// The functions with a `lea` of a copy of `label` as a whole literal.
/// Discord packs a label with its i18n key and element id back to back, so
/// a copy is where the bytes start, not a NUL-terminated string.
fn loaders(image: &Image<'_>, label: &[u8]) -> HashSet<usize> {
   let copies = image.find_bytes(label);
   lea_refs_many(image, &copies)
      .into_values()
      .flatten()
      .filter_map(|site| Some(image.function_bounds(site)?.0))
      .collect()
}

/// The one function loading every label in `labels`.
fn loading_all(image: &Image<'_>, what: &str, labels: &[&[u8]]) -> Found<usize> {
   let mut common: Option<HashSet<usize>> = None;
   for label in labels {
      let found = loaders(image, label);
      common = Some(match common {
         Some(common) => common.intersection(&found).copied().collect(),
         None => found,
      });
   }
   let mut found = common.unwrap_or_default().into_iter().collect::<Vec<_>>();
   found.sort_unstable();
   one(what, &found)
}

/// The hookable entry at `func`, from the prologues the runtime displaces.
fn entry(image: &Image<'_>, func: usize, what: &str) -> Found<MenuBuilder> {
   let known = prologues(image);
   let small = matches!(Abi::of(image), Abi::Win64).then_some(SMALL_FRAME);
   [Some(known.row), Some(known.frame), small]
      .into_iter()
      .flatten()
      .find(|prologue| prologue.at(image, func))
      .map(|prologue| {
         MenuBuilder {
            build_fn: func,
            prologue,
         }
      })
      .ok_or_else(|| format!("{what} prologue changed"))
}

/// A register's name as the disassembler prints it.
fn name(register: Register) -> String {
   format!("{register:?}").to_lowercase()
}

/// The low byte of an argument register, as the disassembler prints it.
const fn low_byte(register: Register) -> Option<&'static str> {
   Some(match register {
      Register::RCX => "cl",
      Register::RDX => "dl",
      Register::RSI => "sil",
      Register::RDI => "dil",
      Register::R8 => "r8b",
      Register::R9 => "r9b",
      _ => return None,
   })
}

/// The first `count` instructions of `func`, as text.
fn head(image: &Image<'_>, func: usize, count: usize, what: &str) -> Found<Vec<String>> {
   let code = function_code(image, func, what)?;
   Ok(x86::disasm(code, func, count)
      .into_iter()
      .map(|line| line.text)
      .collect())
}

/// Whether `lines` keep argument `index` (`mov dst, arg`), as a builder does
/// with the id it is built for before its first call clobbers it. The
/// `__chkstk` probe of a large frame (`mov eax, size; call`) keeps them.
fn keeps_arg(lines: &[String], abi: Abi, index: usize) -> bool {
   let arg = name(abi.arg(index));
   let first_call = lines
      .iter()
      .enumerate()
      .position(|(at, line)| {
         line.starts_with("call ")
            && !at
               .checked_sub(1)
               .and_then(|before| lines.get(before))
               .is_some_and(|before| before.starts_with("mov eax,"))
      })
      .unwrap_or(lines.len());
   lines[..first_call]
      .iter()
      .any(|line| line.starts_with("mov ") && line.rsplit(',').next() == Some(arg.as_str()))
}

/// `fn user_menu(sret, user_id, guild_id: Option<GuildId>, ..)` in
/// `nav/menus/user.rs`.
///
/// Every user context menu of the chat, member list and DMs funnels into it.
/// Its span is named for the one string it loads.
///
/// `Option<GuildId>` arrives as a register pair, the tag in the second
/// argument (`test r8b, 1`) and the id in the third.
pub fn user_context_menu(image: &Image<'_>) -> Found<MenuBuilder> {
   let func = loading_all(image, "user menu", &[b"guild channel user menu"])?;
   let found = entry(image, func, "user menu")?;
   let abi = Abi::of(image);
   let lines = head(image, func, 120, "user menu")?;
   let tag = low_byte(abi.arg(2)).ok_or("user menu guild tag register")?;
   if !keeps_arg(&lines, abi, 1) || !lines.iter().any(|line| *line == format!("test {tag},1")) {
      return Err("user menu no longer takes (user, Option<guild>)".to_owned());
   }
   Ok(found)
}

/// `fn guild_menu(sret, guild_id, ..)` in `nav/menus/guild.rs`, the server
/// icon's menu: the one builder with Mark As Read, Invite to Server and
/// Leave Server.
pub fn guild_context_menu(image: &Image<'_>) -> Found<MenuBuilder> {
   let func = loading_all(image, "guild menu", &[
      b"Mark As Read",
      b"Invite to Server",
      b"Leave Server",
   ])?;
   let found = entry(image, func, "guild menu")?;
   if !keeps_arg(&head(image, func, 40, "guild menu")?, Abi::of(image), 1) {
      return Err("guild menu no longer keeps its guild id".to_owned());
   }
   Ok(found)
}

/// `fn channel_menu(sret, channel_id, ..)` in `nav/menus/channel.rs`, the
/// sidebar channel's menu, which hands channels that are not favorites to
/// the plain channel and category menu with the same arguments.
pub fn channel_context_menu(image: &Image<'_>) -> Found<MenuBuilder> {
   let func = loading_all(image, "channel menu", &[
      b"Open Chat",
      b"Remove from Favorites",
   ])?;
   let found = entry(image, func, "channel menu")?;
   if !keeps_arg(&head(image, func, 40, "channel menu")?, Abi::of(image), 1) {
      return Err("channel menu no longer keeps its channel id".to_owned());
   }
   Ok(found)
}

/// The closure building a role pill's menu, `fn(sret, &{ role_id })`: the
/// one small caller of the Copy Role ID item, which reads the role id out of
/// its environment (`mov arg1, [env]`) for it.
pub fn role_context_menu(image: &Image<'_>) -> Found<MenuBuilder> {
   const SMALL: usize = 0x100;
   let small = |func: usize| {
      image
         .function_bounds(func)
         .is_some_and(|(start, end)| start == func && end - start < SMALL)
   };
   let mut items = loaders(image, b"Copy Role ID")
      .into_iter()
      .filter(|&func| small(func))
      .collect::<Vec<_>>();
   items.sort_unstable();
   let item = one("Copy Role ID item", &items)?;
   let mut closures = callers(image, item)
      .into_iter()
      .filter(|&func| small(func))
      .collect::<Vec<_>>();
   closures.sort_unstable();
   let func = one("role menu", &closures)?;
   let found = entry(image, func, "role menu")?;
   let calls = straight_calls(image, func);
   if calls.len() != 3 || calls[1].1 != item {
      return Err("role menu builds more than the Copy Role ID item".to_owned());
   }
   let arg = name(Abi::of(image).arg(1));
   let lines = head(image, func, 40, "role menu")?;
   let reads_env = lines.iter().any(|line| {
      line
         .strip_prefix(&format!("mov {arg},["))
         .and_then(|rest| rest.strip_suffix(']'))
         .is_some_and(|base| base.chars().all(|c| c.is_ascii_alphanumeric()))
   });
   if !reads_env {
      return Err("role menu no longer reads its role id from its environment".to_owned());
   }
   Ok(found)
}

/// A search result's menu, and where its message keeps the ids.
#[derive(Clone, Copy)]
pub struct SearchMenu {
   pub builder: MenuBuilder,
   /// `[message+id]` is the message id, `[message+channel]` its channel.
   pub id:      usize,
   pub channel: usize,
}

/// How many register copies [`loaded_from`] follows back to a load.
const MAX_COPIES: usize = 4;

/// `fn message_search(sret, message: &Message, ..)` in the search crate's
/// `nav/menus/message_search.rs`, the menu of a search result, which does not
/// go through [`super::message_context_menu`]: the one builder with Copy
/// Author ID.
///
/// Copy Message ID's item is built with the message id, which the builder
/// loads from its message argument; the channel id is the field after it.
pub fn search_message_menu(image: &Image<'_>) -> Found<SearchMenu> {
   const WHAT: &str = "search message menu";
   let func = loading_all(image, WHAT, &[b"Copy Author ID", b"Copy Message ID"])?;
   let builder = entry(image, func, WHAT)?;
   let abi = Abi::of(image);
   let code = function_code(image, func, WHAT)?;
   let lines = x86::disasm(code, func, usize::MAX);
   let labels = image.find_bytes(b"Copy Message ID");
   let label = lines
      .iter()
      .position(|line| {
         line.text.starts_with("lea ") && line.target.is_some_and(|at| labels.contains(&at))
      })
      .ok_or("search message menu Copy Message ID not decoded")?;
   // The label's lookup, then the item's constructor taking the id.
   let calls = (label..lines.len())
      .filter(|&at| lines[at].text.starts_with("call "))
      .take(2)
      .collect::<Vec<_>>();
   let [lookup, ctor] = calls[..] else {
      return Err("search message menu Copy Message ID item not decoded".to_owned());
   };
   let id_arg = format!("mov {},", name(abi.arg(2)));
   let passed = (lookup..ctor)
      .rev()
      .find_map(|at| lines[at].text.strip_prefix(&id_arg))
      .ok_or("search message menu message id argument not decoded")?;
   let (load, base, id) = loaded_from(&lines, ctor, passed, abi)
      .ok_or("search message menu message id load not decoded")?;
   let message = name(abi.arg(1));
   match last_write(&lines, load, &base, abi) {
      Some((_, source)) if source == message => {},
      _ => return Err("search message menu reads its id from something else".to_owned()),
   }
   let channel = id + 8;
   let reads_channel = lines.iter().any(|line| {
      line
         .text
         .strip_prefix("mov ")
         .and_then(|text| text.split_once(','))
         .and_then(|(_, operand)| super::slot_of(operand, &base))
         == Some(channel)
   });
   if !reads_channel {
      return Err("search message menu does not read the channel after the id".to_owned());
   }
   Ok(SearchMenu {
      builder,
      id,
      channel,
   })
}

/// The last line before `before` writing `register` whole, and what it moves.
///
/// Only a plain `mov register,source` with no call clobbering a volatile
/// `register` after it counts. Straight-line order, as the builder's argument
/// loads come before any branch.
fn last_write<'a>(
   lines: &'a [x86::Line],
   before: usize,
   register: &str,
   abi: Abi,
) -> Option<(usize, &'a str)> {
   let volatile = abi.volatile().iter().any(|&reg| name(reg) == register);
   for at in (0..before).rev() {
      let text = lines[at].text.as_str();
      if volatile && text.starts_with("call ") {
         return None;
      }
      let (mnemonic, operands) = text.split_once(' ').unwrap_or((text, ""));
      let (dest, source) = operands.split_once(',').unwrap_or((operands, ""));
      if dest == register {
         return (mnemonic == "mov").then_some((at, source));
      }
   }
   None
}

/// Where the `[base+disp]` `register` holds at `before` was loaded, through
/// register copies: the load's line, `base` and `disp`.
fn loaded_from(
   lines: &[x86::Line],
   before: usize,
   register: &str,
   abi: Abi,
) -> Option<(usize, String, usize)> {
   let mut register = register.to_owned();
   let mut before = before;
   for _ in 0..MAX_COPIES {
      let (at, source) = last_write(lines, before, &register, abi)?;
      if let Some(inner) = source.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
         let (base, _) = inner.split_once('+')?;
         return Some((at, base.to_owned(), super::slot_of(source, base)?));
      }
      if !source.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
         return None;
      }
      register = source.to_owned();
      before = at;
   }
   None
}

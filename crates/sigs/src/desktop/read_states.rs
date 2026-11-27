//! Discord's own Mark As Read for servers, which plugins call to mark many
//! servers read the way a server folder's menu does.
//!
//! The server menu's Mark As Read item holds an `Rc<dyn Fn(&ClickEvent, &mut
//! Window, &mut Context<_>)>` around the guild id. Its `call` asks a session
//! helper for the window's account, `fn(cx) -> (usize, usize)` in RAX:RDX,
//! which reads only `[cx]` (`&mut App`) and `[cx+8]` (the entity it renders
//! for, falling back to the current account), then tail-calls
//! `fn(guild, account.0, account.1, app)`. That boxes the id into a
//! one-element `Vec<GuildId>` with Discord's allocator and calls
//! `fn(&mut Vec<GuildId>, false, account.0, account.1, app)` in
//! `nav/menus.rs`, which a server folder's Mark As Read also calls with every
//! server in the folder. It takes the vec by value and spawns the acking on
//! the app's foreground executor.

use phoenix_hook::{
   image::Image,
   x86::Line,
};

use super::{
   callee,
   function_code,
   guild_context_menu,
   straight_calls,
};
use crate::{
   Found,
   one,
};

const MARK_AS_READ: &[u8] = b"Mark As Read";
/// The source file the bulk mark's panic locations name.
const SOURCE: &[u8] = b"menus.rs";
/// `Rc<GuildId>`'s vtable: no drop, then size and align 8.
const ID_SIZE: usize = 8;
/// Longest the session helper runs: a call and a tail jump.
const SMALL: usize = 0x40;
/// Lines before the bulk mark's call that set its arguments.
const ARG_REACH: usize = 8;

/// Discord's bulk Mark As Read and what calling it needs.
#[derive(Clone, Copy, Debug)]
pub struct MarkGuildsRead {
   /// `fn(cx: &Context<_>) -> (usize, usize)`, the window's account.
   pub account: usize,
   /// `fn(guilds: &mut Vec<GuildId>, bool, account.0, account.1, app: &mut
   /// App)`, taking the vec.
   pub mark:    usize,
   /// `alloc(align, size)`, the allocator `mark` frees the vec with.
   pub alloc:   usize,
}

fn decode(image: &Image<'_>, func: usize, name: &str) -> Found<Vec<Line>> {
   let code = function_code(image, func, name)?;
   Ok(phoenix_hook::x86::disasm(code, func, usize::MAX))
}

/// The lines of `lines` before the one at `addr`.
fn before(lines: &[Line], addr: usize) -> &[Line] {
   let end = lines
      .iter()
      .position(|line| line.addr == addr)
      .unwrap_or(lines.len());
   &lines[..end]
}

/// The `Rc<dyn Fn>` vtable the item constructor `func` stores: no drop, an
/// 8-byte value, and `call_mut` and `call` the same code. Returns `call`.
fn closure_call(image: &Image<'_>, func: usize) -> Found<usize> {
   let word = |at: usize| image.read_usize(at).unwrap_or(0);
   let mut found = decode(image, func, "Mark As Read item")?
      .iter()
      .filter(|line| line.text.starts_with("lea "))
      .filter_map(|line| line.target)
      .filter(|&table| !image.is_code(table))
      .filter(|&table| {
         word(table) == 0
            && word(table + 8) == ID_SIZE
            && word(table + 16) == ID_SIZE
            && (3..6).all(|slot| image.is_code(word(table + slot * 8)))
            && word(table + 32) == word(table + 40)
      })
      .map(|table| word(table + 40))
      .collect::<Vec<_>>();
   found.dedup();
   one("Mark As Read handler", &found)
}

/// The guild menu's Mark As Read handler, down to the bulk mark it ends in.
pub fn mark_guilds_read(image: &Image<'_>) -> Found<MarkGuildsRead> {
   let menu = guild_context_menu(image)?.build_fn;
   let lines = decode(image, menu, "guild menu")?;
   let labels = image.find_bytes(MARK_AS_READ);
   let label = lines
      .iter()
      .position(|line| {
         line.text.starts_with("lea ") && line.target.is_some_and(|at| labels.contains(&at))
      })
      .ok_or("guild menu loads no Mark As Read")?;
   // The label's lookup, then the item's constructor.
   let item = lines[label..]
      .iter()
      .filter_map(|line| callee(image, line))
      .nth(1)
      .ok_or("guild menu builds no Mark As Read item")?;
   let [(_, build)] = straight_calls(image, item)[..] else {
      return Err("Mark As Read item constructor changed".to_owned());
   };
   let handler = closure_call(image, build)?;

   let [(_, account), (_, mark_one)] = straight_calls(image, handler)[..] else {
      return Err("Mark As Read handler no longer asks for the account and marks".to_owned());
   };
   let handler_lines = decode(image, handler, "Mark As Read handler")?;
   // The account helper gets the handler's context, and the mark its `[cx]`.
   if !handler_lines.iter().any(|line| line.text == "mov rcx,r9")
      || !handler_lines
         .iter()
         .any(|line| line.text.starts_with("mov r9,["))
   {
      return Err("Mark As Read handler no longer passes its context".to_owned());
   }
   if image
      .function_bounds(account)
      .is_none_or(|(start, end)| start != account || end - start > SMALL)
   {
      return Err("account helper changed".to_owned());
   }

   let [(alloc_site, alloc), (mark_site, mark)] = straight_calls(image, mark_one)[..] else {
      return Err("single server mark no longer allocates and calls the bulk mark".to_owned());
   };
   let one_lines = decode(image, mark_one, "single server mark")?;
   let sized = before(&one_lines, alloc_site);
   if !["mov ecx,8", "mov edx,8"]
      .iter()
      .all(|want| sized.iter().any(|line| line.text == *want))
   {
      return Err("single server mark no longer allocates one id".to_owned());
   }
   let passes_false = before(&one_lines, mark_site)
      .iter()
      .rev()
      .take(ARG_REACH)
      .any(|line| line.text == "xor edx,edx");
   if !passes_false {
      return Err("single server mark no longer passes false".to_owned());
   }

   let from_menus = decode(image, mark, "bulk mark")?.iter().any(|line| {
      line.text.starts_with("lea ")
         && line.target.is_some_and(|location| {
            let file = image.read_usize(location).unwrap_or(0);
            let len = image.read_usize(location + 8).unwrap_or(0);
            len < 0x200
               && image
                  .read(file, len)
                  .is_some_and(|path| path.ends_with(SOURCE))
         })
   });
   if !from_menus {
      return Err("bulk mark no longer lives in nav/menus.rs".to_owned());
   }
   Ok(MarkGuildsRead {
      account,
      mark,
      alloc,
   })
}

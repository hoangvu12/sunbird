//! Where the message box's `:` autocomplete ranks emojis.
//!
//! libdiscord's emoji search (`client/src/ops/autocomplete.rs`, shared by the
//! `:` and `+:` autocompletes) scores every emoji the query matches into a
//! `Vec<ScoredEmoji>` and hands it to a small function that sorts it by score
//! and truncates it to the caller's limit, skipping the truncation for a limit
//! of 0. The survivors become the rows. The runtime hooks that function, and
//! the search around it for the query and the channel.

use phoenix_hook::{
   pattern::Pattern,
   x86::{
      self,
      Line,
   },
};

use crate::{
   Found,
   index::{
      Index,
      Isa,
   },
   locate::stack_arity,
   one,
};

/// Win64 `sort_and_truncate(&mut Vec<T>, limit)`: sort the slice, then
/// `if limit != 0 { vec.truncate(limit) }`.
const RANK: Pattern = Pattern::new(
   "56 57 48 83 EC 28 48 89 D6 48 89 CF 48 8B 49 08 48 8B 57 10 4C 8D 0D ?? ?? ?? ?? 4C 8D 44 24 \
    27 E8 ?? ?? ?? ?? 48 85 F6 74 0C 48 89 F9 48 89 F2 E8",
);
const RANK_TRUNCATE_REL32: usize = 49;
/// `Vec<T>::truncate(&mut self, len)` up to the `imul` by `T`'s size.
const TRUNCATE: Pattern = Pattern::new("48 8B 41 10 48 29 D0 73 01 C3 4C 6B C2");
/// `ScoredEmoji`'s size, and where it keeps what the runtime reads:
/// `name: String` first, `score: f64`, then the kind, [`KIND_NO_GUILD`],
/// [`KIND_GUILD`] or a Unicode emoji's 2.
pub const SCORED_SIZE: usize = 0x50;
pub const SCORE: usize = 0x18;
pub const KIND: usize = 0x20;
pub const KIND_NO_GUILD: u64 = 0;
pub const KIND_GUILD: u64 = 1;
pub const KIND_UNICODE: u64 = 2;
const UNICODE: &str = "2";
/// A guild emoji's guild id.
pub const GUILD: usize = 0x28;
/// A custom emoji's id and its animated flag.
pub const ID: usize = 0x40;
pub const ANIMATED: usize = 0x48;
/// The search's words of arguments, which its detour forwards.
pub const SEARCH_ARGS: usize = 9;
const LOOKUP_LINES: usize = 80;

/// The emoji ranking, the search calling it, and how the search finds the
/// channel's guild.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EmojiAutocomplete {
   /// `sort_and_truncate(&mut Vec<ScoredEmoji>, limit)`.
   pub rank:          usize,
   /// `Vec<ScoredEmoji>::truncate(&mut vec, len)`, which drops what it cuts.
   pub truncate:      usize,
   /// `search(sret, cache, channel_id, query_ptr, query_len, ..)`, nine
   /// words of arguments.
   pub search:        usize,
   /// `get(&cache.channels, &channel_id) -> Option<&Option<GuildId>>`, and the
   /// map's offset in the cache, when the search's lookup decoded.
   pub channel_guild: Option<(usize, usize)>,
}

/// Locates the ranking from its shape and the size of what it truncates, and
/// checks the search builds the entries the runtime reads.
pub fn emoji_autocomplete(ix: &Index<'_>) -> Found<EmojiAutocomplete> {
   if ix.isa != (Isa::X86_64 { win64: true }) {
      return Err("the emoji ranking reads Win64 copies only".to_owned());
   }
   let image = ix.image;
   let ranks = image
      .scan(RANK)
      .into_iter()
      .filter_map(|rank| {
         let at = rank + RANK_TRUNCATE_REL32;
         let rel = i32::from_le_bytes(image.read(at, 4)?.try_into().ok()?);
         let truncate = (at + 4).checked_add_signed(isize::try_from(rel).ok()?)?;
         let head = image.read(truncate, 14)?;
         (TRUNCATE.find_in(head).first() == Some(&0) && usize::from(head[13]) == SCORED_SIZE)
            .then_some((rank, truncate))
      })
      .collect::<Vec<_>>();
   let (rank, truncate) = one("emoji ranking", &ranks)?;
   if ix.call_sites(rank).len() != 1 {
      return Err("emoji ranking is not called once".to_owned());
   }
   let search = ix.func(rank)?.callers().one("emoji search")?;
   if stack_arity(ix, &search).is_some_and(|arity| arity > SEARCH_ARGS) {
      return Err(format!(
         "emoji search at {:#x} takes more than {SEARCH_ARGS} arguments",
        search.start
      ));
   }
   let code = image
      .read(search.start, search.size())
      .ok_or("emoji search is unmapped")?;
   let lines = x86::disasm(code, search.start, usize::MAX);
   if !builds_entries(&lines) {
      return Err(format!(
         "emoji search at {:#x} does not build the entries as read",
         search.start
      ));
   }
   Ok(EmojiAutocomplete {
      rank,
      truncate,
      search: search.start,
      channel_guild: channel_lookup(&lines),
   })
}

fn hex_disp(text: &str) -> Option<usize> {
   usize::from_str_radix(text.strip_suffix('h')?, 16).ok()
}

fn signed_slot(operand: &str, base: &str) -> Option<isize> {
   let inner = operand.strip_prefix('[')?.strip_suffix(']')?;
   let rest = inner.strip_prefix(base)?;
   if let Some(disp) = rest.strip_prefix('+') {
      isize::try_from(hex_disp(disp)?).ok()
   } else {
      isize::try_from(hex_disp(rest.strip_prefix('-')?)?)
         .ok()
         .map(|disp| -disp)
   }
}

fn builds_entries(lines: &[Line]) -> bool {
   let stored = |line: &Line| -> Option<(isize, String)> {
      let rest = line.text.strip_prefix("mov ")?;
      let rest = rest.strip_prefix("qword ptr ").unwrap_or(rest);
      let (operand, value) = rest.split_once(',')?;
      Some((signed_slot(operand, "rbp")?, value.to_owned()))
   };
   let unicode = lines.iter().enumerate().find_map(|(at, line)| {
      let (kind, value) = stored(line)?;
      (value == UNICODE && line.text.starts_with("mov qword ptr ")).then_some((at, kind))
   });
   let Some((at, kind)) = unicode else {
      return false;
   };
   let entry = kind - KIND.cast_signed();
   let slot = |offset: usize| entry + offset.cast_signed();
   let has_score = lines[at.saturating_sub(12)..at].iter().any(|line| {
      line
         .text
         .strip_prefix("movq ")
         .and_then(|rest| rest.split_once(','))
         .is_some_and(|(operand, value)| {
            value.starts_with("xmm") && signed_slot(operand, "rbp") == Some(slot(SCORE))
         })
   });
   let id = lines
      .iter()
      .any(|line| stored(line).is_some_and(|(at, value)| at == slot(ID) && value.starts_with('r')));
   let animated = lines.iter().any(|line| {
      stored(line).is_some_and(|(at, value)| at == slot(ANIMATED) && is_byte_register(&value))
   });
   has_score && id && animated
}

fn is_byte_register(name: &str) -> bool {
   matches!(
      name,
      "al" | "bl" | "cl" | "dl" | "sil" | "dil" | "bpl" | "spl"
   ) || name
      .strip_prefix('r')
      .and_then(|rest| rest.strip_suffix('b'))
      .is_some_and(|number| number.parse::<u8>().is_ok_and(|n| (8..16).contains(&n)))
}

fn channel_lookup(lines: &[Line]) -> Option<(usize, usize)> {
   let head = &lines[..lines.len().min(LOOKUP_LINES)];
   let channel = head.iter().find_map(|line| {
      let operand = line.text.strip_prefix("mov ")?.strip_suffix(",r8")?;
      signed_slot(operand, "rbp")
   })?;
   let passes_key = |line: &Line| {
      line
         .text
         .strip_prefix("lea rdx,")
         .and_then(|operand| signed_slot(operand, "rbp"))
         == Some(channel)
   };
   head.iter().enumerate().find_map(|(at, line)| {
      let map = line
         .text
         .strip_prefix("lea rcx,[r")?
         .split_once('+')?
         .1
         .strip_suffix(']')
         .and_then(hex_disp)?;
      let rest = &head[at + 1..head.len().min(at + 5)];
      let call = rest
         .iter()
         .position(|line| line.text.starts_with("call "))?;
      if !rest[..call].iter().any(passes_key) {
         return None;
      }
      let get = rest[call].target?;
      let after = &head[(at + 2 + call).min(head.len())..head.len().min(at + 10 + call)];
      let reads = |field: &str| after.iter().any(|line| line.text.ends_with(field));
      (reads(",[rax]") && reads(",[rax+8]")).then_some((get, map))
   })
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn byte_registers() {
      for name in ["al", "dil", "r12b", "r8b"] {
         assert!(is_byte_register(name), "{name}");
      }
      for name in ["rax", "r12", "r12d", "eax", "r7b"] {
         assert!(!is_byte_register(name), "{name}");
      }
   }

   #[test]
   fn slots() {
      assert_eq!(signed_slot("[rbp+118h]", "rbp"), Some(0x118));
      assert_eq!(signed_slot("[rbp-50h]", "rbp"), Some(-0x50));
      assert_eq!(signed_slot("[rsp+8]", "rbp"), None);
   }
}

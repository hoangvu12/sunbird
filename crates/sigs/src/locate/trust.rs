//! The two checks a clicked link passes before Discord warns about it, in the
//! `markup` crate's link classifier.
//!
//! The classifier opens a link unless one of them objects: a URL to a
//! download Discord distrusts gets the "Potential Dangerous Download"
//! dialog, and a website whose domain is not trusted gets "Leaving Discord".

use phoenix_hook::x86::{
   self,
   Line,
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

/// Entries of `markup/src/masked_link.rs`' built-in trusted domains, a
/// `&[&str]` table: the first two, and one further on that the URL
/// classifier's own lists of Discord hosts lack.
const FIRST_TRUSTED: &[u8] = b"discord.gg";
const SECOND_TRUSTED: &[u8] = b"discord.gift";
const SPOTIFY: &[u8] = b"open.spotify.com";
/// Hosts `markup/src/suspicious_download.rs` compares as 8-byte immediates.
const BITBUCKET: &[u8] = b"bitbucke";
const GITHUB: &[u8] = b"github.c";
/// `Option`'s `None` in the download check's result, the niche in its first
/// word.
const NONE: &str = "0FFFFFFFFFFFFFFFFh";

fn win64(ix: &Index<'_>) -> Found<()> {
   if ix.isa == (Isa::X86_64 { win64: true }) {
      Ok(())
   } else {
      Err("the link checks read Win64 copies only".to_owned())
   }
}

fn registers_only(ix: &Index<'_>, func: usize, what: &str) -> Found<usize> {
   stack_arity(ix, &ix.func(func)?).map_or(Ok(func), |arity| {
      Err(format!("{what} at {func:#x} takes {arity} arguments"))
   })
}

fn decode(ix: &Index<'_>, func: usize, what: &str) -> Found<Vec<Line>> {
   let func = ix.func(func)?;
   let code = ix
      .image
      .read(func.start, func.size())
      .ok_or_else(|| format!("{what} is unmapped"))?;
   Ok(x86::disasm(code, func.start, usize::MAX))
}

fn call_shapes(ix: &Index<'_>, func: usize, before: usize) -> Vec<(Vec<String>, String)> {
   ix.call_sites(func)
      .into_iter()
      .filter_map(|site| {
         let caller = ix.function(site)?;
         let lines = decode(ix, caller.start, "a caller").ok()?;
         let at = lines.iter().position(|line| line.addr == site)?;
         let after = lines[at + 1..]
            .iter()
            .map(|line| line.text.clone())
            .find(|text| text != "nop")?;
         let lead = lines[at.saturating_sub(before)..at]
            .iter()
            .map(|line| line.text.clone())
            .collect();
         Some((lead, after))
      })
      .collect()
}

fn functions_of(ix: &Index<'_>, sites: impl IntoIterator<Item = usize>) -> Vec<usize> {
   let mut found = sites
      .into_iter()
      .filter_map(|site| Some(ix.function(site)?.start))
      .collect::<Vec<_>>();
   found.sort_unstable();
   found.dedup();
   found
}

/// `fn is_trusted_domain(ctx, host: &str) -> bool`: the built-in list, the
/// host Discord runs on, or a domain the user chose to trust. The one caller
/// of the function reading the built-in list's table.
///
/// Every caller tests its `bool` in `al`.
pub fn trusted_domain(ix: &Index<'_>) -> Found<usize> {
   win64(ix)?;
   let entry_at = |slot: usize, text: &[u8]| {
      let ptr = ix.image.read_usize(slot)?;
      let len = ix.image.read_usize(slot + 8)?;
      (len == text.len() && ix.image.read(ptr, len)? == text).then_some(())
   };
   let mut tables = ix
      .text(FIRST_TRUSTED)
      .into_iter()
      .flat_map(|string| ix.image.pointers_to(string))
      .filter(|&slot| entry_at(slot, FIRST_TRUSTED).is_some())
      .filter(|&slot| entry_at(slot + 16, SECOND_TRUSTED).is_some())
      .filter(|&slot| (2..8).any(|at| entry_at(slot + at * 16, SPOTIFY).is_some()))
      .filter(|&slot| !ix.loads_of(slot..slot + 1).is_empty())
      .collect::<Vec<_>>();
   tables.sort_unstable();
   tables.dedup();
   let table = one("trusted domain table", &tables)?;
   let readers = functions_of(ix, ix.loads_of(table..table + 1).into_iter().map(|(site, _)| site));
   let builtin = one("built-in trusted domain check", &readers)?;
   let checks = functions_of(ix, ix.call_sites(builtin));
   let func = one("trusted domain check", &checks)?;
   let shapes = call_shapes(ix, func, 0);
   if shapes.is_empty() || shapes.iter().any(|(_, after)| after != "test al,al") {
      return Err(format!(
         "trusted domain check at {func:#x} no longer answers a bool"
      ));
   }
   registers_only(ix, func, "trusted domain check")
}

fn imm64_holders(ix: &Index<'_>, text: &[u8]) -> Vec<usize> {
   let image = ix.image;
   functions_of(
      ix,
      image.find_bytes(text).into_iter().filter(|&at| {
         at.checked_sub(2)
            .and_then(|op| image.read(op, 2))
            .is_some_and(|op| op[0] & 0xF8 == 0x48 && op[1] & 0xF8 == 0xB8)
      }),
   )
}

/// `fn suspicious_download(sret: &mut Option<String>, url: &str)`, which
/// names the file a URL downloads when Discord warns about it, sparing
/// GitHub, GitLab and Bitbucket.
///
/// Its caller points the first argument at a slot and compares the slot's
/// first word with `None` right after, and the check writes `None` through
/// its first argument on its own.
pub fn suspicious_download(ix: &Index<'_>) -> Found<usize> {
   win64(ix)?;
   let github = imm64_holders(ix, GITHUB);
   let found = imm64_holders(ix, BITBUCKET)
      .into_iter()
      .filter(|func| github.contains(func))
      .collect::<Vec<_>>();
   let func = one("suspicious download check", &found)?;
   let shapes = call_shapes(ix, func, 6);
   let compared = |(lead, after): &(Vec<String>, String)| {
      lead.iter().rev().find_map(|line| {
         let slot = line.strip_prefix("lea rcx,")?;
         Some(*after == format!("cmp qword ptr {slot},{NONE}"))
      }) == Some(true)
   };
   if shapes.len() != 1 || !shapes.iter().all(compared) {
      return Err(format!(
         "suspicious download check at {func:#x} has {} callers, or one no longer tests None",
         shapes.len()
      ));
   }
   let lines = decode(ix, func, "suspicious download check")?;
   let writes_none = lines
      .iter()
      .take(40)
      .filter_map(|line| line.text.strip_prefix("mov ")?.strip_suffix(",rcx"))
      .any(|kept| {
         let store = format!("mov qword ptr [{kept}],{NONE}");
         lines.iter().any(|line| line.text == store)
      });
   if !writes_none {
      return Err(format!(
         "suspicious download check at {func:#x} no longer writes None itself"
      ));
   }
   registers_only(ix, func, "suspicious download check")
}

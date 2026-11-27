//! The two checks a clicked link passes before Discord warns about it, in the
//! `markup` crate's link classifier.
//!
//! The classifier opens a link unless one of them objects: a URL to a
//! download Discord distrusts gets the "Potential Dangerous Download"
//! dialog, and a website whose domain is not trusted gets "Leaving Discord".

use phoenix_hook::{
   image::Image,
   pattern::Pattern,
   x86::{
      self,
      Abi,
      Line,
   },
};

use super::{
   Prologue,
   call_index,
   function_code,
   lea_refs,
   reg_name,
};
use crate::{
   Found,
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
/// What [`Image::hook_entry`] overwrites with its jump.
const JUMP_LEN: usize = 14;
/// `Option`'s `None` in the download check's result, the niche in its first
/// word.
const NONE: &str = "0FFFFFFFFFFFFFFFFh";

/// A function the runtime replaces the answer of.
#[derive(Clone, Copy)]
pub struct Check {
   pub func:     usize,
   pub prologue: Prologue,
}

/// The entry instructions covering the jump, as a pattern of their exact
/// bytes. Only pushes, `sub rsp` and frame `lea`/`mov`s qualify, which run the
/// same from a trampoline.
fn entry(image: &Image<'_>, func: usize, what: &str) -> Found<Check> {
   let code = function_code(image, func, what)?;
   let mut len = 0;
   for line in x86::disasm(code, func, 8) {
      if len >= JUMP_LEN {
         break;
      }
      let text = line.text.as_str();
      let framing = text.starts_with("push ")
         || text.starts_with("sub rsp,")
         || text.starts_with("lea rbp,[rsp")
         || text.starts_with("mov rbp,rsp");
      if !framing {
         return Err(format!("{what} at {func:#x} opens with `{text}`"));
      }
      len += line.len;
   }
   let head = code
      .get(..len)
      .filter(|_| len >= JUMP_LEN && x86::relocatable(&code[..len], func))
      .ok_or_else(|| format!("{what} at {func:#x} has a short prologue"))?;
   let hex = head
      .iter()
      .map(|byte| format!("{byte:02X}"))
      .collect::<Vec<_>>()
      .join(" ");
   // Two short patterns a process, built once at startup.
   let pattern = Pattern::leak(hex).ok_or_else(|| format!("{what} prologue makes no pattern"))?;
   Ok(Check {
      func,
      prologue: Prologue { pattern, len },
   })
}

/// The instructions around each call to `func`: up to `before` lines leading
/// to it and the first one after it that is not a `nop`.
fn call_shapes(image: &Image<'_>, func: usize, before: usize) -> Vec<(Vec<String>, String)> {
   call_index(image)
      .sites(func)
      .filter_map(|site| {
         let start = image.function_bounds(site)?.0;
         let code = image.read(start, site - start + 0x20)?;
         let lines = x86::disasm(code, start, usize::MAX);
         let at = lines.iter().position(|line| line.addr == site)?;
         let after = lines[at + 1..]
            .iter()
            .map(|line: &Line| line.text.clone())
            .find(|text| text != "nop")?;
         let lead = lines[at.saturating_sub(before)..at]
            .iter()
            .map(|line| line.text.clone())
            .collect();
         Some((lead, after))
      })
      .collect()
}

/// `fn is_trusted_domain(ctx, host: &str) -> bool`: the built-in list, the
/// host Discord runs on, or a domain the user chose to trust. The one caller
/// of the function reading the built-in list's table.
///
/// Every caller tests its `bool` in `al`.
pub fn trusted_domain(image: &Image<'_>) -> Found<Check> {
   let entry_at = |slot: usize, text: &[u8]| {
      let ptr = image.read_usize(slot)?;
      let len = image.read_usize(slot + 8)?;
      (len == text.len() && image.read(ptr, len)? == text).then_some(())
   };
   let mut tables = image
      .find_bytes(FIRST_TRUSTED)
      .into_iter()
      .flat_map(|string| image.pointers_to(string))
      .filter(|&slot| entry_at(slot, FIRST_TRUSTED).is_some())
      .filter(|&slot| entry_at(slot + 16, SECOND_TRUSTED).is_some())
      .filter(|&slot| (2..8).any(|at| entry_at(slot + at * 16, SPOTIFY).is_some()))
      .filter(|&slot| !lea_refs(image, slot).is_empty())
      .collect::<Vec<_>>();
   tables.sort_unstable();
   tables.dedup();
   let table = one("trusted domain table", &tables)?;
   let mut readers = lea_refs(image, table)
      .into_iter()
      .filter_map(|lea| Some(image.function_bounds(lea)?.0))
      .collect::<Vec<_>>();
   readers.sort_unstable();
   readers.dedup();
   let builtin = one("built-in trusted domain check", &readers)?;
   let mut checks = call_index(image)
      .sites(builtin)
      .filter_map(|site| Some(image.function_bounds(site)?.0))
      .collect::<Vec<_>>();
   checks.sort_unstable();
   checks.dedup();
   let func = one("trusted domain check", &checks)?;
   let shapes = call_shapes(image, func, 0);
   if shapes.is_empty() || shapes.iter().any(|(_, after)| after != "test al,al") {
      return Err(format!(
         "trusted domain check at {func:#x} no longer answers a bool"
      ));
   }
   entry(image, func, "trusted domain check")
}

/// The functions holding a `mov r64, imm64` of `text`.
fn imm64_holders(image: &Image<'_>, text: &[u8]) -> Vec<usize> {
   let mut found = image
      .find_bytes(text)
      .into_iter()
      .filter(|&at| {
         at.checked_sub(2)
            .and_then(|op| image.read(op, 2))
            .is_some_and(|op| op[0] & 0xF8 == 0x48 && op[1] & 0xF8 == 0xB8)
      })
      .filter_map(|at| Some(image.function_bounds(at)?.0))
      .collect::<Vec<_>>();
   found.sort_unstable();
   found.dedup();
   found
}

/// `fn suspicious_download(sret: &mut Option<String>, url: &str)`, which
/// names the file a URL downloads when Discord warns about it, sparing
/// GitHub, GitLab and Bitbucket.
///
/// Its caller points the first argument at a slot and compares the slot's
/// first word with `None` right after, and the check writes `None` through
/// its first argument on its own.
pub fn suspicious_download(image: &Image<'_>) -> Found<Check> {
   let github = imm64_holders(image, GITHUB);
   let found = imm64_holders(image, BITBUCKET)
      .into_iter()
      .filter(|func| github.contains(func))
      .collect::<Vec<_>>();
   let func = one("suspicious download check", &found)?;
   let abi = Abi::of(image);
   let sret = reg_name(abi.arg(0));
   let shapes = call_shapes(image, func, 6);
   let compared = |(lead, after): &(Vec<String>, String)| {
      lead.iter().rev().find_map(|line| {
         let slot = line.strip_prefix(&format!("lea {sret},"))?;
         Some(*after == format!("cmp qword ptr {slot},{NONE}"))
      }) == Some(true)
   };
   if shapes.len() != 1 || !shapes.iter().all(compared) {
      return Err(format!(
         "suspicious download check at {func:#x} has {} callers, or one no longer tests None",
         shapes.len()
      ));
   }
   let code = function_code(image, func, "suspicious download check")?;
   let lines = x86::disasm(code, func, usize::MAX);
   let writes_none = lines
      .iter()
      .take(40)
      .filter_map(|line| {
         line
            .text
            .strip_prefix("mov ")?
            .strip_suffix(&format!(",{sret}"))
      })
      .any(|kept| {
         let store = format!("mov qword ptr [{kept}],{NONE}");
         lines.iter().any(|line| line.text == store)
      });
   if !writes_none {
      return Err(format!(
         "suspicious download check at {func:#x} no longer writes None itself"
      ));
   }
   entry(image, func, "suspicious download check")
}

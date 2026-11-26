//! Where plugin buttons join the chat header's toolbar and the composer's
//! buttons.
//!
//! Both rows are a `gpui::Div` built by value through a chain of small
//! wrappers, one per button, each `row.when(cond, |row| row.child(button))`:
//! `(sret, row, cond, &env) -> Div`. The wrapper calls the button's builder,
//! which moves the row into `sret` and adds the button when `*env.0` holds.
//! The builder is the one function loading the button's element id or label,
//! and its wrapper is called once, from the row's render function, so that
//! call hands a detour the finished row right after that button, shown or not.
//!
//! Their icons are Discord's own, from the bundle of `icons/*.svg` Mana draws
//! its icons from, [`bundled_icons`].

use phoenix_hook::{
   image::Image,
   x86::{
      Abi,
      Line,
      Register,
   },
};

use super::{
   Frame,
   call_index,
   callers,
   function_code,
   hex_disp,
   hookable,
   loader_of,
   prologues,
   reg_name,
   slot_of,
};
use crate::{
   Found,
   one,
};

/// The toolbar's member list button, the last button before the overflow.
const MEMBERS_BUTTON: &[u8] = b"tb-members";
/// The sticker button's label, the button left of the emoji button.
const STICKER_BUTTON: &[u8] = b"Open sticker picker";
/// Wrappers move the row and the closure's captures into place and call the
/// builder; anything larger is not one.
const MAX_WRAPPER: usize = 0x80;
/// An icon Phoenix has as `ic_mana_angle_brackets` too.
const BUNDLED_ICON: &[u8] = b"icons/AngleBrackets.svg";
const ICON_PREFIX: &[u8] = b"icons/";
/// A bundle record: path pointer, path length and index.
const RECORD: usize = 24;

/// The paths of the icons Discord bundles, like `icons/ImageSpoiler.svg`.
///
/// Their bundle sorts records `{path ptr, path len, index}` like the one
/// [`super::asset_load`] ends at; the one pointing at [`BUNDLED_ICON`] is
/// among them, and the bundle runs as far as records hold icon paths.
pub fn bundled_icons(image: &Image<'_>) -> Found<Vec<String>> {
   let record = |slot: usize| {
      let ptr = image.read_usize(slot)?;
      let len = image.read_usize(slot + 8)?;
      let index = image.read_usize(slot + 16)?;
      let path = image
         .read(ptr, len)
         .filter(|_| (ICON_PREFIX.len() + 5..=200).contains(&len))?;
      (path.starts_with(ICON_PREFIX)
         && path.ends_with(b".svg")
         && path
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/._-".contains(byte)))
      .then(|| (String::from_utf8_lossy(path).into_owned(), index))
   };
   // The index numbers the icons' contents, counting up from 0 by one as new
   // content shows up, so an icon sharing an earlier one's content repeats
   // its index. That tells the bundle from other tables pointing at the paths.
   let walk = |start: usize| {
      let mut next = 0;
      (start..)
         .step_by(RECORD)
         .map_while(|slot| {
            let (path, index) = record(slot).filter(|&(_, index)| index <= next)?;
            next = next.max(index + 1);
            Some((slot, path))
         })
         .collect::<Vec<_>>()
   };
   let mut bundles = image
      .find_bytes(BUNDLED_ICON)
      .into_iter()
      .flat_map(|string| image.pointers_to(string))
      .filter(|&slot| image.read_usize(slot + 8) == Some(BUNDLED_ICON.len()))
      .filter_map(|slot| {
         let mut first = slot;
         while let Some(previous) = first.checked_sub(RECORD)
            && record(previous).is_some()
         {
            first = previous;
         }
         (first..=slot).step_by(RECORD).find_map(|start| {
            let bundle = walk(start);
            bundle
               .last()
               .is_some_and(|&(end, _)| end > slot)
               .then_some((start, bundle))
         })
      })
      .collect::<Vec<_>>();
   bundles.sort_unstable_by_key(|&(start, _)| start);
   bundles.dedup_by_key(|&mut (start, _)| start);
   let mut icons = bundles
      .into_iter()
      .flat_map(|(_, bundle)| bundle.into_iter().map(|(_, path)| path))
      .collect::<Vec<_>>();
   icons.sort_unstable();
   icons.dedup();
   if icons.len() < 2 {
      return Err(format!("{} bundled icons", icons.len()));
   }
   Ok(icons)
}

/// A row of buttons built through `when` wrappers, and the call after which
/// plugin buttons join it.
#[derive(Clone, Copy, Debug)]
pub struct ButtonRow {
   /// The function rendering the row.
   pub render:   usize,
   /// The one call of the wrapper, `(sret, row, cond, &env) -> Div`.
   pub site:     usize,
   /// The wrapper the call reaches.
   pub wrapper:  usize,
   /// The bytes the builder moves the row by, the `Div`'s size.
   pub div_size: usize,
}

/// The chat header's toolbar, and the header render taking the channel.
#[derive(Clone, Copy, Debug)]
pub struct HeaderToolbar {
   pub row:          ButtonRow,
   /// `[frame+slot]` keeps the render's `Option<ChannelId>` tag, the id
   /// after it. The render takes them as its third and fourth arguments.
   pub channel_slot: usize,
}

/// The composer's buttons, right after the sticker button.
pub fn composer_buttons(image: &Image<'_>) -> Found<ButtonRow> {
   button_row(image, "composer sticker button", STICKER_BUTTON)
}

/// The chat header's toolbar, right after the member list button.
///
/// The header render opens like `MessageRow::render`, and stores its
/// `Option<ChannelId>` arguments next to each other before testing the tag
/// against `Some`.
pub fn header_toolbar(image: &Image<'_>) -> Found<HeaderToolbar> {
   let row = button_row(image, "toolbar member list button", MEMBERS_BUTTON)?;
   if !prologues(image).row.at(image, row.render) {
      return Err("header render prologue changed".to_owned());
   }
   let abi = Abi::of(image);
   let code = function_code(image, row.render, "header render")?;
   let lines = phoenix_hook::x86::disasm(code, row.render, 64);
   let channel_slot =
      option_args(&lines, abi).ok_or("header render channel arguments not decoded")?;
   let base = Frame::of(abi).base();
   let tests_some = |line: &Line| {
      line
         .text
         .strip_prefix("cmp dword ptr ")
         .and_then(|text| text.strip_suffix(",1"))
         .and_then(|operand| slot_of(operand, &base))
         == Some(channel_slot)
   };
   if !phoenix_hook::x86::disasm(code, row.render, 400)
      .iter()
      .any(tests_some)
   {
      return Err("header render does not test its channel".to_owned());
   }
   Ok(HeaderToolbar { row, channel_slot })
}

/// The slot `mov [frame+slot], arg2; mov [frame+slot+8], arg3` stores the
/// third and fourth arguments in.
fn option_args(lines: &[Line], abi: Abi) -> Option<usize> {
   let base = Frame::of(abi).base();
   let store = |line: &Line, register: Register| {
      let operand = line
         .text
         .strip_prefix("mov ")?
         .strip_suffix(&format!(",{}", reg_name(register)))?;
      slot_of(operand, &base)
   };
   lines.windows(2).find_map(|pair| {
      let tag = store(&pair[0], abi.arg(2))?;
      (store(&pair[1], abi.arg(3))? == tag + 8).then_some(tag)
   })
}

/// The row the button loading `anchor` is added to.
fn button_row(image: &Image<'_>, what: &str, anchor: &[u8]) -> Found<ButtonRow> {
   let abi = Abi::of(image);
   let builder = loader_of(image, what, anchor)?;
   let code = function_code(image, builder, what)?;
   let lines = phoenix_hook::x86::disasm(code, builder, 48);
   if !tests_env_flag(&lines, abi) {
      return Err(format!("{what} does not test its condition"));
   }
   let div_size = moved_size(&lines).ok_or_else(|| format!("{what} row move not found"))?;
   let wrappers = callers(image, builder).into_iter().collect::<Vec<_>>();
   let wrapper = one(&format!("{what} wrapper"), &wrappers)?;
   let (start, end) = image
      .function_bounds(wrapper)
      .ok_or_else(|| format!("{what} wrapper has no unwind entry"))?;
   if start != wrapper || end - start > MAX_WRAPPER {
      return Err(format!("{what} wrapper is {:#x} bytes", end - start));
   }
   let sites = call_index(image).sites(wrapper).collect::<Vec<_>>();
   let site = one(&format!("{what} wrapper call"), &sites)?;
   let call = image
      .read(site, 6)
      .or_else(|| image.read(site, 5))
      .map(|code| phoenix_hook::x86::disasm(code, site, 1))
      .and_then(|lines| lines.into_iter().next())
      .ok_or_else(|| format!("{what} wrapper call not decoded"))?;
   if !hookable(image, &call) {
      return Err(format!("{what} wrapper call cannot be hooked"));
   }
   let render = image
      .function_bounds(site)
      .ok_or_else(|| format!("{what} row render has no unwind entry"))?
      .0;
   Ok(ButtonRow {
      render,
      site,
      wrapper,
      div_size,
   })
}

/// Whether the builder opens by reading the closure's first capture, `&bool`,
/// from its third argument: `mov r, [arg2]; cmp byte ptr [r], 0`.
fn tests_env_flag(lines: &[Line], abi: Abi) -> bool {
   let load = format!(",[{}]", reg_name(abi.arg(2)));
   lines.windows(2).any(|pair| {
      pair[0].text.starts_with("mov ")
         && pair[0].text.ends_with(&load)
         && pair[0]
            .text
            .strip_prefix("mov ")
            .and_then(|text| text.split(',').next())
            .is_some_and(|reg| pair[1].text == format!("cmp byte ptr [{reg}],0"))
   })
}

/// The count of the first `mov ecx, n` before a `rep movsb`, the row's move.
fn moved_size(lines: &[Line]) -> Option<usize> {
   let copy = lines
      .iter()
      .position(|line| line.text.starts_with("rep movsb"))?;
   lines[copy.saturating_sub(4)..copy]
      .iter()
      .rev()
      .find_map(|line| hex_disp(line.text.strip_prefix("mov ecx,")?))
}

//! `SUNBIRD_DISABLE`: hook groups left out at startup, so a crash can be
//! bisected between launches without plugins or a rebuild. A comma or space
//! separated list of [`Group`] names and the aliases in [`ALIASES`], read once
//! when [`crate::prepare`] starts. The access gate, the settings pages and the
//! restart hook always go in.

use std::sync::OnceLock;

/// A hook family that can be left out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
   /// `modal.rs`: Sunbird's dialogs and `Workspace::render_overlays`.
   Modal,
   /// The message context menu (upstream).
   MessageMenu,
   /// The user, server, channel, role and search menus.
   Menus,
   /// Message accessories on `MessageRow::render`, with the body tint.
   Accessories,
   /// Only the message body tint.
   BodyTint,
   /// Header decorations, with their text.
   Headers,
   /// Only the header text spans (icons stay).
   HeaderText,
   /// Member list decorations, with their guild.
   Members,
   /// Only the member row's `guildId` read.
   MembersGuild,
   Rail,
   /// Header, composer and user panel buttons.
   Buttons,
   /// Only the user panel's mute and deafen pair.
   Panel,
   /// The asset loader answering plugin and `res://` icons.
   Icons,
   Message,
   Composer,
   Counts,
   Badges,
   Emoji,
   RelativeTime,
   Trust,
   /// The DM call idle timeout.
   CallIdle,
   /// The AFK move and disconnect.
   Afk,
   Autocomplete,
   ReadStates,
   Staff,
   GatewaySend,
   /// The HTTP transport hooks behind `phoenix.discord` and the optimistic
   /// delete.
   Http,
   /// The plugin runtime itself: hooks still go in, no plugin runs.
   Runtime,
}

const NAMES: [(&str, Group); 28] = [
   ("modal", Group::Modal),
   ("message-menu", Group::MessageMenu),
   ("menus", Group::Menus),
   ("accessories", Group::Accessories),
   ("body-tint", Group::BodyTint),
   ("headers", Group::Headers),
   ("header-text", Group::HeaderText),
   ("members", Group::Members),
   ("members-guild", Group::MembersGuild),
   ("rail", Group::Rail),
   ("buttons", Group::Buttons),
   ("panel", Group::Panel),
   ("icons", Group::Icons),
   ("message", Group::Message),
   ("composer", Group::Composer),
   ("counts", Group::Counts),
   ("badges", Group::Badges),
   ("emoji", Group::Emoji),
   ("relative-time", Group::RelativeTime),
   ("trust", Group::Trust),
   ("call-idle", Group::CallIdle),
   ("afk", Group::Afk),
   ("autocomplete", Group::Autocomplete),
   ("read-states", Group::ReadStates),
   ("staff", Group::Staff),
   ("gateway-send", Group::GatewaySend),
   ("http", Group::Http),
   ("runtime", Group::Runtime),
];

/// Names standing for several groups. `fork` is what this fork adds over
/// upstream; `all`, parsed apart, is every group but [`Group::Runtime`].
const ALIASES: [(&str, &[Group]); 2] = [
   ("tweaks", &[
      Group::RelativeTime,
      Group::Trust,
      Group::CallIdle,
      Group::Afk,
   ]),
   ("fork", &[
      Group::Menus,
      Group::BodyTint,
      Group::HeaderText,
      Group::MembersGuild,
      Group::Rail,
      Group::Buttons,
      Group::RelativeTime,
      Group::Trust,
      Group::CallIdle,
      Group::Afk,
      Group::Autocomplete,
      Group::ReadStates,
   ]),
];

/// Groups that also leave out the narrower ones inside them.
const PARENTS: [(Group, Group); 4] = [
   (Group::BodyTint, Group::Accessories),
   (Group::HeaderText, Group::Headers),
   (Group::MembersGuild, Group::Members),
   (Group::Panel, Group::Buttons),
];

static OFF: OnceLock<u64> = OnceLock::new();

const fn bit(group: Group) -> u64 {
   1 << group as u32
}

/// The bits `list` names, and the names it didn't recognize.
fn parse(list: &str) -> (u64, Vec<&str>) {
   let mut off = 0;
   let mut unknown = Vec::new();
   for name in list
      .split(|c: char| c == ',' || c.is_whitespace())
      .map(str::trim)
      .filter(|name| !name.is_empty())
   {
      let name_is = |known: &str| known.eq_ignore_ascii_case(name);
      if let Some(&(_, group)) = NAMES.iter().find(|(known, _)| name_is(known)) {
         off |= bit(group);
      } else if name_is("all") {
         off |= NAMES
            .iter()
            .filter(|(_, group)| *group != Group::Runtime)
            .fold(0, |all, &(_, group)| all | bit(group));
      } else if let Some((_, groups)) = ALIASES.iter().find(|(known, _)| name_is(known)) {
         off |= groups.iter().fold(0, |all, &group| all | bit(group));
      } else {
         unknown.push(name);
      }
   }
   (off, unknown)
}

/// Reads `SUNBIRD_DISABLE` and logs what it leaves out. Later calls keep the
/// first reading.
pub fn init() {
   OFF.get_or_init(|| {
      let Some(list) = std::env::var_os("SUNBIRD_DISABLE") else {
         return 0;
      };
      let list = list.to_string_lossy();
      let (off, unknown) = parse(&list);
      if !unknown.is_empty() {
         let known = NAMES
            .iter()
            .map(|(name, _)| *name)
            .chain(ALIASES.iter().map(|(name, _)| *name))
            .chain(["all"])
            .collect::<Vec<_>>();
         log::warn!(
            "SUNBIRD_DISABLE: unknown {unknown:?}, known: {}",
            known.join(",")
         );
      }
      let named = NAMES
         .iter()
         .filter(|&&(_, group)| off & bit(group) != 0)
         .map(|(name, _)| *name)
         .collect::<Vec<_>>();
      log::warn!("SUNBIRD_DISABLE: leaving out {}", named.join(","));
      off
   });
}

/// Whether `group`, or a group containing it, was left out.
pub fn off(group: Group) -> bool {
   let off = OFF.get().copied().unwrap_or(0);
   off & bit(group) != 0
      || PARENTS
         .iter()
         .any(|&(child, parent)| child == group && off & bit(parent) != 0)
}

/// Logs that `group` was left out and returns whether it was.
pub fn skip(group: Group, what: &str) -> bool {
   let skipped = off(group);
   if skipped {
      log::warn!("SUNBIRD_DISABLE: {what} left out");
   }
   skipped
}

#[cfg(test)]
mod tests {
   use super::{
      Group,
      bit,
      parse,
   };

   #[test]
   fn parses_names_aliases_and_unknowns() {
      let (off, unknown) = parse("rail, Icons tweaks,,nope");
      for group in [
         Group::Rail,
         Group::Icons,
         Group::RelativeTime,
         Group::Trust,
         Group::CallIdle,
         Group::Afk,
      ] {
         assert_ne!(off & bit(group), 0, "{group:?}");
      }
      assert_eq!(off & bit(Group::Buttons), 0);
      assert_eq!(unknown, ["nope"]);
   }

   #[test]
   fn all_keeps_the_runtime() {
      let (off, _) = parse("all");
      assert_eq!(off & bit(Group::Runtime), 0);
      assert_ne!(off & bit(Group::Modal), 0);
      assert_ne!(off & bit(Group::Http), 0);
   }
}

use std::{
   cell::RefCell,
   collections::{
      HashMap,
      HashSet,
   },
};

use sunbird::plugin::{
   discord::{
      Endpoint,
      Method,
      Pattern,
      Request as DiscordRequest,
      Response,
      Route,
   },
   discord_write::intercept_responses,
   entities::{
      Body,
      Message,
      MessageFlags,
   },
   gateway::{
      Filter,
      Payload,
      Subscription,
      subscribe,
   },
   json::Value,
   host::{
      current_user,
      defer,
      now,
      running_on,
      sleep,
   },
   log::{
      Level,
      write,
   },
   rewrite::{
      enqueue,
      intercept,
      set_raw_json,
   },
   settings::{
      Kind,
      Select,
      Spec,
      SwitchSpec,
   },
   storage,
   types::{
      Icon,
      Platform,
      Snowflake,
   },
   ui::{
      Action,
      ActionPlace,
      ChannelAction,
      Choice,
      Decorator,
      KeptRows,
      MessageAction,
      MessageSurface,
      Mounted,
      Tab,
      add_channel_action,
      add_message_action_at,
      decorate,
      open_tabs,
      time_of_day,
      toast,
      trim_message_rows,
   },
};
use exports::sunbird::plugin::message_decoration_handler::{
   MessageDecoration,
   MessageStyle,
   MessageVersion,
};
use sunbird_sdk::{
   Api,
   Decoration,
   Event,
   MessageRow,
};

#[derive(sunbird_sdk::Settings)]
struct Options {
   #[setting(
      key = "keepDeleted",
      title = "Keep deleted messages",
      description = "Keep deleted messages, in red",
      default = true
   )]
   keep_deleted:         bool,
   #[setting(
      key = "keepEdits",
      title = "Keep edit history",
      description = "Keep earlier versions of edited messages",
      default = true
   )]
   keep_edits:           bool,
   #[setting(
      key = "inlineEdits",
      title = "Show edits inline",
      description = "Show earlier versions above edited messages",
      default = true
   )]
   inline_edits:         bool,
   #[setting(
      key = "keepAttachments",
      title = "Keep removed attachments",
      description = "Leave attachments an edit took off the message in place",
      default = true
   )]
   keep_attachments:     bool,
   #[setting(
      key = "ignoreBots",
      title = "Ignore bots",
      description = "Skip messages sent by bots",
      default = true
   )]
   ignore_bots:          bool,
   #[setting(
      key = "ignoreSelf",
      title = "Ignore my messages",
      description = "Skip edits and deletes of messages you sent",
      default = false
   )]
   ignore_self:          bool,
   #[setting(
      key = "ignoreUsers",
      title = "Ignored users",
      description = "User IDs separated by commas or spaces",
      default = ""
   )]
   ignore_users:         String,
   #[setting(
      key = "ignoreChannels",
      title = "Ignored channels",
      description = "Channel IDs separated by commas or spaces",
      default = ""
   )]
   ignore_channels:      String,
   #[setting(
      key = "ignoreGuilds",
      title = "Ignored servers",
      description = "Server IDs separated by commas or spaces",
      default = ""
   )]
   ignore_guilds:        String,
   #[setting(
      key = "keepAcrossRestarts",
      title = "Keep history across restarts",
      description = "Save deleted messages and edit history on this device. Turning it off erases \
                     what was saved",
      default = false
   )]
   keep_across_restarts: bool,
   #[setting(
      key = "daysToKeep",
      title = "Days to keep saved history",
      description = "0 keeps it until newer history pushes it out",
      default = 30.0
   )]
   days_to_keep:         f64,
   #[setting(
      key = "deleteStyle",
      title = "Deleted message style",
      description = "How deleted messages look",
      default = DeleteStyle::Text
   )]
   delete_style:         DeleteStyle,
}

#[derive(Clone, Copy, PartialEq, Eq, sunbird_sdk::Choice)]
enum DeleteStyle {
   #[choice(value = "text", label = "Red text")]
   Text,
   #[choice(value = "overlay", label = "Red overlay")]
   Overlay,
}

#[derive(Clone, Copy, PartialEq, Eq, sunbird_sdk::Tag)]
enum Hook {
   Message,
   Create,
   Update,
   Delete,
   Bulk,
   Ready,
   MessagesGet,
   DeleteConfirm,
   Restore,
   ViewHistory,
   ToggleHighlight,
   ClearHistory,
   Trim,
   ClearChannel,
   Guild,
   Channel,
}

const LIMIT: usize = 8192;
const CHANGES_LIMIT: usize = 50;
const RESTORE_DELAY_MS: u32 = 300;
const SAVED: &str = "history:";
const SAVED_LIMIT: usize = 512;
const SAVED_CHARS: usize = 1_000_000;
const DAY: u64 = 86_400_000;

#[derive(Clone, Debug, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct AttachmentData {
   id:       u64,
   filename: String,
}

#[derive(Clone, Debug, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct Change {
   text:    String,
   removed: bool,
   at:      u64,
}

#[derive(Clone, Debug, Default, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct Entry {
   #[json(default)]
   content:             String,
   #[json(default)]
   attachments:         Vec<AttachmentData>,
   #[json(default)]
   changes:             Vec<Change>,
   #[json(default)]
   removed_attachments: Vec<u64>,
   deleted_at:          Option<u64>,
   channel:             Option<u64>,
   guild:               Option<u64>,
   author:              Option<u64>,
   #[json(default)]
   bot:                 bool,
   message:             Option<String>,
   #[json(default)]
   pre_edited:          bool,
}

#[derive(Clone, Debug, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct SavedRow {
   id:                  u64,
   content:             String,
   attachments:         Vec<AttachmentData>,
   changes:             Vec<Change>,
   #[json(default)]
   removed_attachments: Vec<u64>,
   deleted_at:          Option<u64>,
   channel:             Option<u64>,
   guild:               Option<u64>,
   author:              Option<u64>,
   #[json(default)]
   bot:                 bool,
   message:             Option<String>,
   #[json(default)]
   pre_edited:          bool,
}

thread_local! {
   static STATE: RefCell<State> = RefCell::new(State::new());
   static HOOKS: RefCell<Vec<Subscription>> = const { RefCell::new(Vec::new()) };
   static INTERCEPTORS: RefCell<Vec<sunbird::plugin::discord::Interceptor>> = const { RefCell::new(Vec::new()) };
   static MENUS: RefCell<(Vec<Action>, Vec<Mounted>)> = const { RefCell::new((Vec::new(), Vec::new())) };
   static UNHIGHLIGHTED: RefCell<HashSet<u64>> = RefCell::new(HashSet::new());
   static MESSAGE: RefCell<Option<Decorator>> = const { RefCell::new(None) };
   static PARENTS: RefCell<HashMap<u64, u64>> = RefCell::new(HashMap::new());
   /// Messages the ignore settings skipped when they arrived, which a delete
   /// carries no author or flags to recognize.
   static SKIPPED: RefCell<HashSet<u64>> = RefCell::new(HashSet::new());
}

struct State {
   seen:    HashMap<u64, Entry>,
   account: Option<u64>,
}

impl State {
   fn slot(&mut self, id: u64) -> &mut Entry {
      if !self.seen.contains_key(&id)
         && self.seen.len() >= LIMIT
         && let Some(oldest) = self.seen.keys().next().copied()
      {
         self.seen.remove(&oldest);
      }
      self.seen.entry(id).or_default()
   }

   fn new() -> State {
      State {
         seen:    HashMap::new(),
         account: None,
      }
   }
}

fn excluded_id(list: &str, id: Option<u64>) -> bool {
   id.is_some_and(|id| {
      let id = id.to_string();
      list.split(|c: char| c == ',' || c.is_ascii_whitespace())
         .any(|value| value == id)
   })
}

fn excluded(
   options: &Options,
   author: Option<u64>,
   channel: Option<u64>,
   guild: Option<u64>,
   bot: bool,
) -> bool {
   (options.ignore_bots && bot)
      || excluded_id(&options.ignore_users, author)
      || excluded_id(&options.ignore_channels, channel)
      || excluded_id(&options.ignore_channels, channel.and_then(parent))
      || excluded_id(&options.ignore_guilds, guild)
}

fn parent(channel: u64) -> Option<u64> {
   PARENTS.with_borrow(|parents| parents.get(&channel).copied())
}

fn learn_parents(channels: Vec<Value>) -> usize {
   PARENTS.with_borrow_mut(|parents| {
      let mut learned = 0;
      for channel in channels {
         let Some(id) = channel.get("id").and_then(|id| id.unsigned()) else {
            continue;
         };
         match channel.get("parent_id").and_then(|parent| parent.unsigned()) {
            Some(parent) => {
               parents.insert(id, parent);
               learned += 1;
            },
            None => {
               parents.remove(&id);
            },
         }
      }
      learned
   })
}

fn learn_guild_parents(guild: &Value) -> usize {
   ["channels", "threads"]
      .into_iter()
      .filter_map(|key| guild.get(key))
      .map(|list| learn_parents(list.items()))
      .sum()
}

fn skip(message: &Message) {
   let Some(id) = message.id() else {
      return;
   };
   SKIPPED.with_borrow_mut(|skipped| {
      if skipped.len() >= LIMIT {
         skipped.clear();
      }
      skipped.insert(id);
   });
}

/// Whether the ignore settings hide a kept entry, checked each time one is
/// shown, restored or saved so turning a setting on applies to what is already
/// kept. Under `ignoreSelf` an entry with no author stays, since it may be
/// someone else's.
fn excluded_entry(options: &Options, entry: &Entry, account: Option<u64>) -> bool {
   (options.ignore_self && (account.is_none() || entry.author == account))
      || excluded(options, entry.author, entry.channel, entry.guild, entry.bot)
}

fn ignored(options: &Options, message: &Message) -> bool {
   let author = message.author();
   message.flags().contains(MessageFlags::EPHEMERAL)
      || excluded(
         options,
         author.as_ref().and_then(|author| author.id()),
         message.channel(),
         message.guild(),
         author.is_some_and(|author| author.bot()),
      )
}

/// Whether `ignoreSelf` skips `author`'s message. Until the account is known
/// it skips every message rather than guess.
fn own(options: &Options, author: Option<u64>, account: Option<u64>) -> bool {
   options.ignore_self
      && !matches!((author, account), (Some(author), Some(account)) if author != account)
}

const UNUSED_FIELDS: [&str; 14] = [
   "referenced_message",
   "member",
   "mentions",
   "mention_roles",
   "mention_channels",
   "reactions",
   "interaction",
   "interaction_metadata",
   "components",
   "resolved",
   "thread",
   "application",
   "activity",
   "call",
];

const UNUSED_AUTHOR_FIELDS: [&str; 5] = [
   "avatar_decoration_data",
   "collectibles",
   "clan",
   "primary_guild",
   "display_name_styles",
];

/// A copy of the message without what a restore never draws. `message.json()`
/// is the live payload, so the fields come off a parsed copy.
fn slim_json(message: &Message, previous: Option<&str>) -> Option<String> {
   use sunbird::plugin::json::Value;

   let json = message.json();
   let copy = if let Some(copy) = previous.and_then(Value::parse) {
      // Gateway edits are partial. Keep the fields needed to restore the full message.
      for (key, value) in json.entries() {
         copy.set(&key, &value.to_text());
      }
      copy
   } else {
      Value::parse(&json.to_text())?
   };
   copy.get("timestamp")?.text()?;
   let author = copy.get("author")?;
   for key in UNUSED_FIELDS {
      copy.remove(key);
   }
   for key in UNUSED_AUTHOR_FIELDS {
      author.remove(key);
   }
   Some(copy.to_text())
}

fn edited_timestamp(snapshot: &str) -> Option<String> {
   let ts = sunbird::plugin::json::Value::parse(snapshot)?
      .get("edited_timestamp")?
      .text()?;
   if let Some(base) = ts.strip_suffix('Z') {
      Some(format!("{base}+00:00"))
   } else {
      Some(ts)
   }
}

fn sent_at(snapshot: &str) -> Option<u64> {
   iso_ms(&sunbird::plugin::json::Value::parse(snapshot)?.get("timestamp")?.text()?)
}

/// Milliseconds since the Unix epoch of an ISO 8601 time like Discord's
/// `2026-12-05T11:41:23.123000+00:00`.
fn iso_ms(text: &str) -> Option<u64> {
   let number = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
   let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
   let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
   let rest = text.get(19..)?;
   let (fraction, zone) = match rest.strip_prefix('.') {
      Some(after) => {
         after.split_at(after.find(|c: char| !c.is_ascii_digit()).unwrap_or(after.len()))
      },
      None => ("", rest),
   };
   let millis = format!("{fraction:0<3}").get(..3)?.parse::<i64>().ok()?;
   let offset = match zone {
      "" | "Z" => 0,
      _ => {
         let sign = match zone.get(..1)? {
            "+" => 1,
            "-" => -1,
            _ => return None,
         };
         sign * (zone.get(1..3)?.parse::<i64>().ok()? * 60 + zone.get(4..6)?.parse::<i64>().ok()?)
      },
   };
   let shifted_year = if month <= 2 { year - 1 } else { year };
   let era = shifted_year.div_euclid(400);
   let year_of_era = shifted_year - era * 400;
   let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
   let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
   let days = era * 146_097 + day_of_era - 719_468;
   let seconds = days * 86_400 + hour * 3600 + minute * 60 + second - offset * 60;
   u64::try_from(seconds * 1000 + millis).ok()
}

fn remember(message: &Message) -> bool {
   let (Some(id), Some(content), Some(snapshot)) =
      (message.id(), message.content(), slim_json(message, None))
   else {
      return false;
   };
   let user = message.author();
   let author = user.as_ref().and_then(|author| author.id());
   let options = Options::load();
   STATE.with_borrow_mut(|state| {
      if own(&options, author, state.account) {
         return false;
      }
      let entry = state.slot(id);
      if entry.message.is_none() && edited_timestamp(&snapshot).is_some() {
         entry.pre_edited = true;
      }
      if let Some(existing) = entry.message.as_deref()
         && (existing == snapshot || edited_timestamp(existing) > edited_timestamp(&snapshot))
      {
         return false;
      }
      entry.content = content;
      entry.attachments = message
         .attachments()
         .iter()
         .filter_map(|attachment| {
            Some(AttachmentData {
               id:       attachment.id()?,
               filename: attachment.filename().unwrap_or_default(),
            })
         })
         .collect();
      entry.channel = message.channel().or(entry.channel);
      entry.guild = message.guild().or(entry.guild);
      entry.author = author.or(entry.author);
      if let Some(user) = user {
         entry.bot = user.bot();
      }
      entry.message = Some(snapshot);
      has_history(entry)
   })
}

fn last_at(entry: &Entry) -> u64 {
   let mut at = entry.deleted_at.unwrap_or(0);
   for change in &entry.changes {
      at = at.max(change.at);
   }
   at
}

fn has_history(entry: &Entry) -> bool {
   entry.deleted_at.is_some() || !entry.changes.is_empty()
}

fn save() {
   read_account();
   let Some(account) = STATE.with_borrow(|state| state.account) else {
      return;
   };
   let options = Options::load();
   if !options.keep_across_restarts {
      return;
   }
   let oldest_kept = cutoff(&options);
   let mut rows = STATE.with_borrow(|state| {
      let mut rows = state
         .seen
         .iter()
         .filter(|(_, entry)| {
            has_history(entry) && last_at(entry) >= oldest_kept && !excluded_entry(&options, entry, state.account)
         })
         .map(|(id, entry)| {
            SavedRow {
               id:                  id.to_owned(),
               content:             entry.content.clone(),
               attachments:         entry.attachments.clone(),
               changes:             entry.changes.clone(),
               removed_attachments: entry.removed_attachments.clone(),
               deleted_at:          entry.deleted_at,
               channel:             entry.channel,
               guild:               entry.guild,
               author:              entry.author,
               bot:                 entry.bot,
               message:             entry.message.clone(),
               pre_edited:          entry.pre_edited,
            }
         })
         .collect::<Vec<_>>();
      // Deleted messages need their saved copies to stay visible after restarting.
      rows.sort_by_key(|row| (row.deleted_at.is_some(), last_at_row(row)));
      if rows.len() > SAVED_LIMIT {
         rows = rows.split_off(rows.len() - SAVED_LIMIT);
      }
      rows
   });
   while !rows.is_empty() && rows.to_json().len() > SAVED_CHARS {
      let drop = rows.len().div_ceil(8);
      rows.drain(..drop);
   }
   let key = format!("{SAVED}{account}");
   if rows.is_empty() {
      storage::delete(&key);
      return;
   }
   if let Err(err) = storage::set(&key, &rows.to_json()) {
      write(Level::Warn, &format!("saving history: {err}"));
   }
}

fn last_at_row(row: &SavedRow) -> u64 {
   let mut at = row.deleted_at.unwrap_or(0);
   for change in &row.changes {
      at = at.max(change.at);
   }
   at
}

fn erase() {
   for key in storage::keys() {
      if key.starts_with(SAVED) {
         storage::delete(&key);
      }
   }
}

fn cutoff(options: &Options) -> u64 {
   let days = if options.days_to_keep.is_finite() {
      options.days_to_keep.max(0.0).floor() as u64
   } else {
      30
   };
   if days > 0 {
      now().saturating_sub(days * DAY)
   } else {
      0
   }
}

fn bind(id: Option<u64>) {
   let Some(id) = id else {
      return;
   };
   let state = STATE.with_borrow_mut(|state| {
      if state.account == Some(id) {
         return None;
      }
      if state.account.is_some() {
         state.seen.clear();
      }
      state.account = Some(id);
      Some(())
   });
   if state.is_none() {
      return;
   }
   let options = Options::load();
   if !options.keep_across_restarts {
      return;
   }
   let key = format!("{SAVED}{id}");
   let Some(text) = storage::get(&key) else {
      return;
   };
   let Some(rows) = Vec::<SavedRow>::parse(&text) else {
      return;
   };
   let oldest_kept = cutoff(&options);
   STATE.with_borrow_mut(|state| {
      for row in rows {
         if state.seen.contains_key(&row.id) || last_at_row(&row) < oldest_kept {
            continue;
         }
         if !row.changes.iter().all(|change| change.at > 0) {
            continue;
         }
         let snapshot = row.message.as_deref().and_then(sunbird::plugin::json::Value::parse);
         let bot = row.bot || snapshot.as_ref()
            .and_then(|value| value.get("author")?.get("bot")?.boolean())
            .unwrap_or(false);
         if excluded(&options, row.author, row.channel, row.guild, bot) {
            continue;
         }
         let message = row.message.filter(|_| {
            snapshot.is_some_and(|value| value.get("id").and_then(|id| id.unsigned()) == Some(row.id))
         });
         state.seen.insert(row.id, Entry {
            content: row.content,
            attachments: row.attachments,
            changes: row.changes,
            removed_attachments: row.removed_attachments,
            deleted_at: row.deleted_at,
            channel: row.channel,
            guild: row.guild,
            author: row.author,
            bot,
            message,
            pre_edited: row.pre_edited,
         });
      }
   });
}

fn read_account() {
   bind(current_user());
}

fn ensure_account() {
   if STATE.with_borrow(|state| state.account.is_none()) {
      read_account();
   }
}

fn redraw(id: Option<u64>) {
   MESSAGE.with_borrow(|decorator| {
      if let Some(decorator) = decorator.as_ref() {
         decorator.invalidate(id);
      }
   });
}

fn restore_removed_attachments(
   original: Vec<Value>,
   mut current: Vec<Value>,
   gone: &[u64],
) -> Vec<Value> {
   let id = |item: &Value| item.get("id").and_then(|id| id.unsigned());
   let mut merged = Vec::with_capacity(original.len().max(current.len()));
   for item in original {
      let Some(item_id) = id(&item) else {
         continue;
      };
      if let Some(at) = current.iter().position(|kept| id(kept) == Some(item_id)) {
         merged.push(current.remove(at));
      } else if gone.contains(&item_id) {
         merged.push(item);
      }
   }
   merged.extend(current);
   merged
}

fn decoration(id: u64, entry: &Entry, options: &Options) -> Option<MessageDecoration> {
   let versions = if options.inline_edits {
      entry
         .changes
         .iter()
         .filter(|change| !change.removed)
         .map(|change| {
            MessageVersion {
               content:   change.text.clone(),
               edited_at: change.at,
            }
         })
         .collect()
   } else {
      Vec::new()
   };
   let highlighted = entry.deleted_at.is_some() && !plain(id);
   let style = match (highlighted, options.delete_style) {
      (false, _) => MessageStyle::Normal,
      (true, DeleteStyle::Text) => MessageStyle::DeletedText,
      (true, DeleteStyle::Overlay) => MessageStyle::DeletedOverlay,
   };
   let grayscale_media = highlighted;
   let grayscale_attachments =
      if options.keep_attachments { entry.removed_attachments.clone() } else { Vec::new() };
   let deleted = entry.deleted_at.is_some();
   (!versions.is_empty()
      || style != MessageStyle::Normal
      || grayscale_media
      || !grayscale_attachments.is_empty()
      || deleted)
   .then_some(MessageDecoration {
      versions,
      style,
      grayscale_media,
      grayscale_attachments,
      deleted,
   })
}

fn mark_deleted(id: u64, channel: Option<u64>, guild: Option<u64>) -> bool {
   if SKIPPED.with_borrow(|skipped| skipped.contains(&id)) {
      return false;
   }
   let options = Options::load();
   // Desktop draws the deleted mark on rows Phoenix loaded from its cache,
   // which never passed through this plugin, so it keeps those without an
   // author.
   let desktop = matches!(
      running_on(),
      Platform::Windows | Platform::Linux | Platform::Macos
   );
   let marked = STATE.with_borrow_mut(|state| {
      let (author, bot, channel, guild) = match state.seen.get(&id) {
         Some(entry) => {
            (
               entry.author,
               entry.bot,
               channel.or(entry.channel),
               guild.or(entry.guild),
            )
         },
         None if desktop => (None, false, channel, guild),
         None => return false,
      };
      if own(&options, author, state.account) || excluded(&options, author, channel, guild, bot) {
         return false;
      }
      let entry = state.slot(id);
      entry.channel = channel;
      entry.guild = guild;
      entry.deleted_at.get_or_insert_with(now);
      true
   });
   if marked {
      // Invalidation requests a redraw without queuing a synthetic gateway update.
      redraw(Some(id));
   }
   marked
}

fn clear_saved() {
   let ids = STATE.with_borrow_mut(|state| {
      let mut ids = Vec::new();
      for (id, entry) in state.seen.iter() {
         if has_history(entry) {
            ids.push(*id);
         }
      }
      for id in &ids {
         state.seen.remove(id);
      }
      ids
   });
   for &id in &ids {
      redraw(Some(id));
   }
   // `storage::delete` reports no disk failure, and `set` does.
   if let Some(account) = STATE.with_borrow(|state| state.account)
      && let Err(err) = storage::set(&format!("{SAVED}{account}"), "[]")
   {
      write(Level::Warn, &format!("clearing history: {err}"));
      toast("Couldn't clear the saved history");
      return;
   }
   toast("Cleared the saved history");
}

const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;
const UNLOGGED: &str = "This edit state was not logged so it can't be displayed.";

fn add_menus() -> Result<(), String> {
   let row = |label: &str, icon: Option<&str>, danger| {
      Choice {
         label: label.to_owned(),
         icon: icon.map(|icon| Icon::Mana(icon.to_owned())),
         danger,
      }
   };
   let at_end = |tag: Hook, priority, row| {
      add_message_action_at(
         tag.into(),
         &MessageAction {
            row,
            priority,
            conditional: true,
            children: Vec::new(),
         },
         ActionPlace::End,
      )
   };
   let mut actions = vec![
      at_end(
         Hook::ViewHistory,
         0,
         row("View Edit History", Some("PaperClock"), false),
      )?,
      at_end(
         Hook::ToggleHighlight,
         1,
         row("Toggle Deleted Highlight", Some("Eye"), false),
      )?,
      at_end(
         Hook::ClearHistory,
         2,
         row("Clear Message History", Some("ClockX"), true),
      )?,
   ];
   actions.extend(
      add_channel_action(Hook::ClearChannel.into(), &ChannelAction {
         row:         row("Clear Message Log", None, true),
         priority:    0,
         conditional: true,
      })
      .ok(),
   );
   let trims = trim_message_rows(Hook::Trim.into())
      .ok()
      .into_iter()
      .collect();
   MENUS.set((actions, trims));
   Ok(())
}

fn logged(id: u64) -> Option<Entry> {
   let options = Options::load();
   STATE.with_borrow(|state| {
      state
         .seen
         .get(&id)
         .filter(|entry| !excluded_entry(&options, entry, state.account))
         .cloned()
   })
}

fn plain(id: u64) -> bool {
   UNHIGHLIGHTED.with_borrow(|plain| plain.contains(&id))
}

fn view_history(id: u64) {
   let Some(entry) = logged(id) else {
      return;
   };
   let tabs = history_tabs(id, &entry);
   let newest = u32::try_from(tabs.len().saturating_sub(1)).unwrap_or(0);
   if let Err(err) = open_tabs("Message Edit History", &tabs, newest) {
      write(Level::Warn, &format!("opening the edit history: {err:?}"));
   }
}

fn history_tabs(id: u64, entry: &Entry) -> Vec<Tab> {
   let sent = entry
      .message
      .as_deref()
      .and_then(sent_at)
      .unwrap_or((id >> 22) + DISCORD_EPOCH_MS);
   let mut tabs = Vec::new();
   if entry.pre_edited {
      tabs.push(Tab {
         label:       time_of_day(sent),
         content:     String::new(),
         unavailable: Some(UNLOGGED.to_owned()),
      });
   }
   let label = |since: Option<u64>| since.map_or_else(|| "Earlier".to_owned(), time_of_day);
   let mut current_since = (!entry.pre_edited).then_some(sent);
   for edit in entry.changes.iter().filter(|change| !change.removed) {
      tabs.push(Tab {
         label:       label(current_since),
         content:     edit.text.clone(),
         unavailable: None,
      });
      current_since = Some(edit.at);
   }
   tabs.push(Tab {
      label:       label(current_since),
      content:     entry.content.clone(),
      unavailable: None,
   });
   tabs
}

fn without_files(message: &str, removed: &[&str]) -> Option<String> {
   let message = sunbird::plugin::json::Value::parse(message)?;
   let attachments = message.get("attachments")?.items();
   let count = attachments.len();
   let kept = attachments
      .into_iter()
      .filter(|attachment| {
         attachment
            .get("filename")
            .and_then(|name| name.text())
            .is_none_or(|name| !removed.contains(&name.as_str()))
      })
      .collect::<Vec<_>>();
   if kept.len() == count {
      return None;
   }
   message.set("attachments", &kept.to_json());
   Some(message.to_text())
}

fn clear_message(id: u64) {
   let Some(entry) = STATE.with_borrow_mut(|state| state.seen.remove(&id)) else {
      return;
   };
   UNHIGHLIGHTED.with_borrow_mut(|plain| plain.remove(&id));
   if entry.deleted_at.is_some() {
      if let Some(channel) = entry.channel {
         let guild = entry
            .guild
            .map(|guild| format!(",\"guild_id\":\"{guild}\""))
            .unwrap_or_default();
         let gone = format!("{{\"id\":\"{id}\",\"channel_id\":\"{channel}\"{guild}}}");
         if enqueue(Event::MessageDelete.name(), &gone).is_err() {
            write(Level::Warn, "Could not remove a cleared deleted message");
         }
      }
      redraw(Some(id));
      return;
   }
   let names = entry
      .changes
      .iter()
      .filter(|change| change.removed)
      .flat_map(|change| change.text.split(", "))
      .collect::<Vec<_>>();
   let current = entry
      .message
      .as_deref()
      .and_then(|message| without_files(message, &names));
   if let Some(current) = &current
      && enqueue(Event::MessageUpdate.name(), current).is_err()
   {
      write(
         Level::Warn,
         "Could not take removed attachments off a message",
      );
   }
   STATE.with_borrow_mut(|state| {
      *state.slot(id) = Entry {
         changes: Vec::new(),
         message: current.or(entry.message),
         pre_edited: false,
         ..entry
      };
   });
   redraw(Some(id));
}

fn clear_channel(channel: u64) {
   let ids = STATE.with_borrow(|state| {
      state
         .seen
         .iter()
         .filter(|(_, entry)| entry.channel == Some(channel) && has_history(entry))
         .map(|(id, _)| *id)
         .collect::<Vec<_>>()
   });
   for id in ids {
      clear_message(id);
   }
   save();
}

fn query_pairs(request: &DiscordRequest) -> Vec<(String, String)> {
   request.query.clone()
}

fn deleted_in(
   channel_id: u64,
   page: &[sunbird::plugin::json::Value],
   query: &[(String, String)],
) -> Vec<sunbird::plugin::json::Value> {
   let options = Options::load();
   if !options.keep_deleted {
      return Vec::new();
   }
   let limit = query
      .iter()
      .find(|(key, _)| key == "limit")
      .and_then(|(_, value)| value.parse::<usize>().ok())
      .unwrap_or(50);
   let full = page.len() >= limit;
   let span = page
      .iter()
      .filter_map(|message| message.get("id").and_then(|id| id.unsigned()))
      .collect::<Vec<_>>();
   let oldest = span.iter().copied().min();
   let newest = span.iter().copied().max();
   let before = query
      .iter()
      .find(|(key, _)| key == "before")
      .map(|(_, value)| value.clone());
   let after = query
      .iter()
      .find(|(key, _)| key == "after")
      .map(|(_, value)| value.clone());
   let around = query
      .iter()
      .find(|(key, _)| key == "around")
      .map(|(_, value)| value.clone());
   let mut low = if full { oldest } else { None };
   let mut high: Option<u64> = None;
   if let Some(after) = after {
      if let Ok(after) = after.parse::<u64>() {
         low = Some(after);
         high = if full { newest } else { None };
      }
   } else if let Some(before) = before {
      if let Ok(before) = before.parse::<u64>() {
         high = Some(before);
      }
   } else if around.is_some() {
      low = oldest;
      high = newest;
   }
   let shown = page
      .iter()
      .filter_map(|message| message.get("id").and_then(|id| id.unsigned()))
      .collect::<HashSet<_>>();
   STATE.with_borrow(|state| {
      state
         .seen
         .iter()
         .filter(|(id, entry)| {
            if entry.deleted_at.is_none() {
               return false;
            }
            if entry.channel != Some(channel_id) || excluded_entry(&options, entry, state.account) {
               return false;
            }
            if shown.contains(id) {
               return false;
            }
            let at = **id;
            (low.is_none() || at > low.unwrap()) && (high.is_none() || at < high.unwrap())
         })
         .filter_map(|(_, entry)| {
            entry
               .message
               .clone()
               .and_then(|text| sunbird::plugin::json::Value::parse(&text))
         })
         .collect()
   })
}

fn newest_first(
   a: &sunbird::plugin::json::Value,
   b: &sunbird::plugin::json::Value,
) -> std::cmp::Ordering {
   let a_id = a.get("id").and_then(|id| id.unsigned()).unwrap_or(0);
   let b_id = b.get("id").and_then(|id| id.unsigned()).unwrap_or(0);
   b_id.cmp(&a_id)
}

struct MessageLogger;

#[sunbird_sdk::plugin(
   grants: [rewrite, discord_write],
   description: "Keeps deleted messages and edit history",
   version: "0.5.0",
   author: "amaanq",
   tags: Hook,
   settings: Options,
)]
impl Plugin for MessageLogger {
   async fn init() -> Result<(), String> {
      let options = Options::load();
      if !options.keep_across_restarts {
         erase();
      }

      let all = Filter {
         channel: None,
         guild:   None,
         author:  None,
      };
      let mut hooks = vec![
         intercept(Hook::Create.into(), Event::MessageCreate.name(), all)?,
         intercept(Hook::Update.into(), Event::MessageUpdate.name(), all)?,
         intercept(Hook::Delete.into(), Event::MessageDelete.name(), all)?,
         intercept(Hook::Bulk.into(), Event::MessageDeleteBulk.name(), all)?,
         subscribe(Hook::Ready.into(), Event::Ready.name(), all)?,
         subscribe(Hook::Guild.into(), Event::GuildCreate.name(), all)?,
      ];
      for event in [
         Event::ChannelCreate.name(),
         Event::ChannelUpdate.name(),
         "THREAD_CREATE",
         "THREAD_UPDATE",
      ] {
         hooks.push(subscribe(Hook::Channel.into(), event, all)?);
      }
      MESSAGE.set(decorate(Hook::Message.into(), Decoration::Message.name(), 1).ok());

      let messages_get = intercept_responses(Hook::MessagesGet.into(), &Route {
         method:   Some(Method::Get),
         endpoint: Api::Messages.into(),
      });
      let delete_confirm = intercept_responses(Hook::DeleteConfirm.into(), &Route {
         method:   Some(Method::Delete),
         endpoint: Endpoint::Path(Pattern {
            prefix: "/channels/".to_owned(),
            suffix: None,
         }),
      });
      INTERCEPTORS.set(vec![messages_get, delete_confirm]);
      HOOKS.set(hooks);
      add_menus()?;

      define_settings();
      read_account();
      Ok(())
   }

   fn rewrite(tag: Hook, payload: &Payload) -> exports::sunbird::plugin::rewrite_handler::Verdict {
      use exports::sunbird::plugin::rewrite_handler::Verdict;
      ensure_account();
      match tag {
         Hook::Create => {
            let Some(message) = payload.message() else {
               return Verdict::Keep;
            };
            if ignored(&Options::load(), &message) {
               skip(&message);
            } else {
               remember(&message);
            }
            Verdict::Keep
         },
         Hook::Update => {
            let Some(message) = payload.message() else {
               return Verdict::Keep;
            };
            let Some(id) = message.id() else {
               return Verdict::Keep;
            };
            let Some(channel) = message.channel() else {
               return Verdict::Keep;
            };
            let Some(content) = message.content() else {
               return Verdict::Keep;
            };
            let options = Options::load();
            if ignored(&options, &message) {
               skip(&message);
               return Verdict::Keep;
            }
            let author = message.author().and_then(|author| author.id());
            let Some((old, author)) = STATE.with_borrow(|state| {
               let old = state.seen.get(&id);
               let author = author.or_else(|| old.and_then(|entry| entry.author));
               (!own(&options, author, state.account)).then(|| (old.cloned(), author))
            }) else {
               return Verdict::Keep;
            };
            // `own` already passed above.
            if old.as_ref().is_some_and(|entry| {
               excluded(&options, entry.author, entry.channel, entry.guild, entry.bot)
            }) {
               return Verdict::Keep;
            }
            let at = message
               .json()
               .get("edited_timestamp")
               .and_then(|edited| edited.text())
               .and_then(|edited| iso_ms(&edited))
               .unwrap_or_else(now);
            let mut removed = Vec::new();
            let mut gone = old
               .as_ref()
               .map(|entry| entry.removed_attachments.clone())
               .unwrap_or_default();
            if let Some(old) = &old {
               let kept = message
                  .attachments()
                  .iter()
                  .filter_map(|attachment| attachment.id())
                  .collect::<HashSet<_>>();
               for attachment in &old.attachments {
                  if !kept.contains(&attachment.id) && !gone.contains(&attachment.id) {
                     removed.push(attachment.clone());
                  }
               }
            }
            let mut changes = old
               .as_ref()
               .map(|entry| entry.changes.clone())
               .unwrap_or_default();
            let known = changes.len();
            if options.keep_edits
               && let Some(old) = &old
               && old.content != content
            {
               changes.push(Change {
                  text: old.content.clone(),
                  removed: false,
                  at,
               });
            }
            let keep_attachments = options.keep_attachments;
            let mut message = message;
            if keep_attachments {
               gone.extend(removed.iter().map(|attachment| attachment.id));
            }
            if keep_attachments && !gone.is_empty() {
               let original = old
                  .as_ref()
                  .and_then(|entry| entry.message.as_deref())
                  .and_then(Value::parse)
                  .and_then(|value| value.get("attachments"))
                  .map(|value| value.items())
                  .unwrap_or_default();
               let value = payload.json();
               let current = value
                  .get("attachments")
                  .map(|value| value.items())
                  .unwrap_or_default();
               let restored = restore_removed_attachments(original, current, &gone);
               value.set("attachments", &restored.to_json());
               if set_raw_json(payload, &value.to_text()).is_ok()
                  && let Some(rewritten) = payload.message()
               {
                  message = rewritten;
               }
            }
            if keep_attachments && !removed.is_empty() {
               changes.push(Change {
                  text: removed
                     .iter()
                     .map(|attachment| attachment.filename.clone())
                     .collect::<Vec<_>>()
                     .join(", "),
                  removed: true,
                  at,
               });
            }
            let changed = changes.len() != known;
            if changes.len() > CHANGES_LIMIT {
               changes.drain(..changes.len() - CHANGES_LIMIT);
            }
            STATE.with_borrow_mut(|state| {
               let entry = state.slot(id);
               entry.content = content;
               entry.attachments = message
                  .attachments()
                  .iter()
                  .filter_map(|attachment| {
                     Some(AttachmentData {
                        id:       attachment.id()?,
                        filename: attachment.filename().unwrap_or_default(),
                     })
                  })
                  .collect();
               entry.channel = Some(channel);
               entry.guild = message.guild().or(entry.guild);
               entry.author = author;
               if let Some(author) = message.author() {
                  entry.bot = author.bot();
               }
               entry.message = slim_json(&message, entry.message.as_deref());
               entry.changes = changes.clone();
               entry.pre_edited |= old.is_none();
               gone.retain(|id| entry.attachments.iter().any(|kept| kept.id == *id));
               entry.removed_attachments = gone;
            });
            if old.is_some() {
               redraw(Some(id));
            }
            if changed {
               save();
            }
            Verdict::Keep
         },
         Hook::Delete => {
            let Some(id) = payload.id() else {
               return Verdict::Keep;
            };
            if !Options::load().keep_deleted {
               return Verdict::Keep;
            }
            if mark_deleted(id, payload.channel(), payload.guild()) {
               save();
               Verdict::Drop
            } else {
               Verdict::Keep
            }
         },
         Hook::Bulk => {
            let bulk = payload.json();
            if !Options::load().keep_deleted {
               return Verdict::Keep;
            }
            let ids = bulk
               .get("ids")
               .map(|ids| ids.items())
               .unwrap_or_default()
               .iter()
               .filter_map(|id| id.unsigned())
               .collect::<Vec<_>>();
            let channel = bulk.get("channel_id").and_then(|id| id.unsigned());
            let guild = bulk.get("guild_id").and_then(|id| id.unsigned());
            let mut remaining = Vec::new();
            let mut marked = 0;
            for id in ids {
               if mark_deleted(id, channel, guild) {
                  marked += 1;
               } else {
                  remaining.push(id);
               }
            }
            if marked > 0 {
               save();
            }
            if remaining.is_empty() {
               return Verdict::Drop;
            }
            if marked > 0 {
               bulk.set("ids", &remaining.to_json());
               let _ = set_raw_json(payload, &bulk.to_text());
            }
            Verdict::Keep
         },
         _ => Verdict::Keep,
      }
   }

   async fn gateway_event(tag: Hook, payload: &Payload) {
      let json = payload.json();
      match tag {
         Hook::Ready => {
            read_account();
            let guilds = json.get("guilds").map(|guilds| guilds.items()).unwrap_or_default();
            let learned = guilds.iter().map(learn_guild_parents).sum::<usize>();
            write(
               Level::Info,
               &format!("{learned} channel parents from READY's {} servers", guilds.len()),
            );
         },
         Hook::Guild => {
            learn_guild_parents(&json);
         },
         Hook::Channel => {
            learn_parents(vec![json]);
         },
         _ => {},
      }
   }

   fn decorate_message(tag: Hook, id: Snowflake) -> Option<MessageDecoration> {
      if tag != Hook::Message {
         return None;
      }
      bind(current_user());
      let options = Options::load();
      STATE.with_borrow(|state| {
         state
            .seen
            .get(&id)
            .filter(|entry| !excluded_entry(&options, entry, state.account))
            .and_then(|entry| decoration(id, entry, &options))
      })
   }

   async fn history_pressed(tag: Hook, id: Snowflake) {
      if tag == Hook::Message {
         view_history(id);
      }
   }

   async fn discord_rewrite_response(
      tag: Hook,
      request: DiscordRequest,
      status: u16,
      body: &Body,
   ) -> Option<Response> {
      ensure_account();
      match tag {
         Hook::MessagesGet => {
            if !(200..300).contains(&status) {
               return None;
            }
            let text = body.text()?;
            let list = sunbird::plugin::json::Value::parse(&text)?;
            if list.kind() != sunbird::plugin::json::Kind::Array {
               return None;
            }
            let options = Options::load();
            let mut refreshed = false;
            for message in body.messages() {
               if ignored(&options, &message) {
                  skip(&message);
               } else {
                  refreshed |= remember(&message);
               }
            }
            if refreshed {
               save();
            }
            let page = list.items();
            if page.iter().any(|item| {
               item.get("id").and_then(|id| id.unsigned()).is_none()
                  || item.get("content").and_then(|content| content.text()).is_none()
            }) {
               return None;
            }
            let channel_id = request.channel.or_else(|| {
               request
                  .path
                  .split('?')
                  .next()
                  .and_then(|path| path.split('/').nth(2))
                  .and_then(|text| text.parse::<u64>().ok())
            })?;
            let kept = deleted_in(channel_id, &page, &query_pairs(&request));
            if kept.is_empty() {
               return None;
            }
            let mut merged = page;
            merged.extend(kept);
            merged.sort_by(newest_first);
            Some(Response {
               status,
               body: merged.to_json(),
            })
         },
         Hook::DeleteConfirm => {
            if !(200..300).contains(&status) || !Options::load().keep_deleted {
               return None;
            }
            let path = request.path.split('?').next().unwrap_or("");
            let parts = path.split('/').collect::<Vec<_>>();
            let channel_id = parts.get(2).and_then(|text| text.parse::<u64>().ok())?;
            let message_id = parts.get(4).and_then(|text| text.parse::<u64>().ok())?;
            if parts.len() != 5 {
               return None;
            }
            let message = STATE.with_borrow(|state| state.seen.get(&message_id).cloned())?;
            if message.channel != Some(channel_id)
               || message.message.is_none()
               || !mark_deleted(message_id, Some(channel_id), message.guild)
            {
               return None;
            }
            save();
            // Phoenix drops the message when it reads this 204, after the
            // handler returns, so the copy goes back once it has.
            defer(Hook::Restore.into(), message_id);
            None
         },
         _ => None,
      }
   }

   async fn deferred(tag: Hook, id: u64) {
      if !matches!(tag, Hook::Restore) {
         return;
      }
      sleep(RESTORE_DELAY_MS).await;
      let options = Options::load();
      if !options.keep_deleted {
         return;
      }
      let Some(restored) = STATE
         .with_borrow(|state| {
            let entry = state.seen.get(&id)?;
            (!excluded_entry(&options, entry, state.account))
               .then(|| entry.message.clone())
               .flatten()
         })
         .and_then(|message| sunbird::plugin::json::Value::parse(&message))
      else {
         return;
      };
      restored.set("nonce", "null");
      if enqueue(Event::MessageCreate.name(), &restored.to_text()).is_err() {
         write(Level::Warn, "Could not restore a deleted message");
      }
   }

   async fn setting_changed(key: OptionsKey, _settings: Options) {
      match key {
         OptionsKey::KeepAcrossRestarts => {
            if Options::load().keep_across_restarts {
               save();
            } else {
               erase();
            }
         },
         OptionsKey::DaysToKeep => save(),
         OptionsKey::KeepAttachments | OptionsKey::InlineEdits => redraw(None),
         OptionsKey::IgnoreSelf
         | OptionsKey::IgnoreBots
         | OptionsKey::IgnoreUsers
         | OptionsKey::IgnoreChannels
         | OptionsKey::IgnoreGuilds
         | OptionsKey::DeleteStyle => {
            redraw(None);
         },
         _ => {},
      }
   }

   async fn setting_pressed(key: String) {
      if key == "clearSaved" {
         clear_saved();
      }
   }

   fn action_visible(tag: Hook, message: &Message) -> bool {
      let Some(entry) = message.id().and_then(logged) else {
         return false;
      };
      match tag {
         Hook::ViewHistory => entry.changes.iter().any(|change| !change.removed),
         Hook::ToggleHighlight => entry.deleted_at.is_some(),
         Hook::ClearHistory => has_history(&entry),
         _ => false,
      }
   }

   async fn message_action(tag: Hook, _child: Option<u32>, message: &Message) {
      let Some(id) = message.id() else {
         return;
      };
      match tag {
         Hook::ViewHistory => view_history(id),
         Hook::ToggleHighlight => {
            UNHIGHLIGHTED.with_borrow_mut(|plain| {
               if !plain.remove(&id) {
                  plain.insert(id);
               }
            });
            redraw(Some(id));
         },
         Hook::ClearHistory => {
            clear_message(id);
            save();
         },
         _ => {},
      }
   }

   fn message_rows(_tag: Hook, surface: MessageSurface, message: &Message) -> KeptRows {
      if !message
         .id()
         .and_then(logged)
         .is_some_and(|entry| entry.deleted_at.is_some())
      {
         return KeptRows::All;
      }
      let rows: &[MessageRow] = match surface {
         MessageSurface::Menu => {
            &[
               MessageRow::CopyText,
               MessageRow::CopyLink,
               MessageRow::Tts,
               MessageRow::CopyId,
            ]
         },
         MessageSurface::HoverBar => &[MessageRow::More],
      };
      KeptRows::Only(rows.iter().map(|row| row.name().to_owned()).collect())
   }

   fn channel_action_visible(_tag: Hook, channel: u64) -> bool {
      let options = Options::load();
      STATE.with_borrow(|state| {
         state.seen.values().any(|entry| {
            entry.channel == Some(channel)
               && has_history(entry)
               && !excluded_entry(&options, entry, state.account)
         })
      })
   }

   async fn channel_action(_tag: Hook, channel: u64) {
      clear_channel(channel);
   }
}

fn define_settings() {
   let options = Options::load();
   let _ = options;
   sunbird::plugin::settings::define(&[
      Spec {
         key:         "keepDeleted".to_owned(),
         title:       "Keep deleted messages".to_owned(),
         description: Some("Keep deleted messages, in red".to_owned()),
         kind:        Kind::Switch(SwitchSpec {
            default: true,
            holds:   None,
         }),
      },
      Spec {
         key:         "keepEdits".to_owned(),
         title:       "Keep edit history".to_owned(),
         description: Some("Keep earlier versions of edited messages".to_owned()),
         kind:        Kind::Switch(SwitchSpec {
            default: true,
            holds:   None,
         }),
      },
      Spec {
         key:         "inlineEdits".to_owned(),
         title:       "Show edits inline".to_owned(),
         description: Some("Show earlier versions above edited messages".to_owned()),
         kind:        Kind::Switch(SwitchSpec {
            default: true,
            holds:   None,
         }),
      },
      Spec {
         key:         "keepAttachments".to_owned(),
         title:       "Keep removed attachments".to_owned(),
         description: Some("Leave attachments an edit took off the message in place".to_owned()),
         kind:        Kind::Switch(SwitchSpec {
            default: true,
            holds:   None,
         }),
      },
      Spec {
         key:         "ignoreBots".to_owned(),
         title:       "Ignore bots".to_owned(),
         description: Some("Skip messages sent by bots".to_owned()),
         kind:        Kind::Switch(SwitchSpec {
            default: true,
            holds:   None,
         }),
      },
      Spec {
         key:         "ignoreSelf".to_owned(),
         title:       "Ignore my messages".to_owned(),
         description: Some("Skip edits and deletes of messages you sent".to_owned()),
         kind:        Kind::Switch(SwitchSpec {
            default: false,
            holds:   None,
         }),
      },
      Spec {
         key:         "ignoreUsers".to_owned(),
         title:       "Ignored users".to_owned(),
         description: Some("User IDs separated by commas or spaces".to_owned()),
         kind:        Kind::Text(String::new()),
      },
      Spec {
         key:         "ignoreChannels".to_owned(),
         title:       "Ignored channels".to_owned(),
         description: Some("Channel IDs separated by commas or spaces".to_owned()),
         kind:        Kind::Text(String::new()),
      },
      Spec {
         key:         "ignoreGuilds".to_owned(),
         title:       "Ignored servers".to_owned(),
         description: Some("Server IDs separated by commas or spaces".to_owned()),
         kind:        Kind::Text(String::new()),
      },
      Spec {
         key:         "keepAcrossRestarts".to_owned(),
         title:       "Keep history across restarts".to_owned(),
         description: Some(
            "Save deleted messages and edit history on this device. Turning it off erases what \
             was saved"
               .to_owned(),
         ),
         kind:        Kind::Switch(SwitchSpec {
            default: false,
            holds:   None,
         }),
      },
      Spec {
         key:         "daysToKeep".to_owned(),
         title:       "Days to keep saved history".to_owned(),
         description: Some("0 keeps it until newer history pushes it out".to_owned()),
         kind:        Kind::Number(30.0),
      },
      Spec {
         key:         "deleteStyle".to_owned(),
         title:       "Deleted message style".to_owned(),
         description: Some("How deleted messages look".to_owned()),
         kind:        Kind::Select(Select {
            options: DeleteStyle::choices(),
            default: DeleteStyle::Text.as_str().to_owned(),
         }),
      },
      Spec {
         key:         "clearSaved".to_owned(),
         title:       "Clear saved history".to_owned(),
         description: None,
         kind:        Kind::Button(None),
      },
   ]);
}

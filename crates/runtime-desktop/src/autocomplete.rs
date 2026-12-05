use std::{
   cell::RefCell,
   collections::HashSet,
   panic::{
      self,
      AssertUnwindSafe,
   },
   sync::{
      Arc,
      LazyLock,
      Mutex,
      OnceLock,
      PoisonError,
      atomic::{
         AtomicBool,
         AtomicUsize,
         Ordering,
      },
   },
   time::{
      Duration,
      Instant,
   },
};

use phoenix_hook::{
   image::Image,
   x86,
};
use phoenix_runtime::store;
use phoenix_sigs::locate::autocomplete::{
   ANIMATED,
   GUILD,
   ID,
   KIND,
   KIND_GUILD,
   KIND_NO_GUILD,
   KIND_UNICODE,
   SCORED_SIZE,
};

/// `sort_and_truncate(&mut Vec<ScoredEmoji>, limit)`.
type RankFn = unsafe extern "C" fn(*mut RawVec, usize);
/// `Vec<ScoredEmoji>::truncate`.
type TruncateFn = unsafe extern "C" fn(*mut RawVec, usize);
/// `search(sret, cache, channel_id, query_ptr, query_len, ..)`: nine words,
/// the last four passed through untouched.
type SearchFn = unsafe extern "C" fn(
   *mut u8,
   *const u8,
   u64,
   *const u8,
   usize,
   usize,
   usize,
   usize,
   usize,
) -> *mut u8;
/// `get(&map, &channel_id) -> Option<&Option<GuildId>>`.
type ChannelFn = unsafe extern "C" fn(*const u8, *const u64) -> *const u64;

/// `Vec<T>` as rustc lays it out in Discord, `{cap, ptr, len}`.
#[repr(C)]
pub struct RawVec {
   cap: usize,
   ptr: *mut u8,
   len: usize,
}

struct Hooks {
   rank:     RankFn,
   truncate: TruncateFn,
   search:   SearchFn,
   channel:  Option<(ChannelFn, usize)>,
}

static HOOKS: OnceLock<Hooks> = OnceLock::new();
static INSTALLED: AtomicBool = AtomicBool::new(false);
static HANDLER_COUNT: AtomicUsize = AtomicUsize::new(0);
const ENGINE_WAIT: Duration = Duration::from_millis(30);
const MAX_CANDIDATES: usize = 2000;
const MAX_ENTRIES: usize = 200_000;
const FAVORITES_TTL: Duration = Duration::from_secs(30);
/// `FrecencyUserSettings.favorite_emojis`, and its `emojis` list.
const FAVORITE_EMOJIS: u64 = 5;
const FAVORITE_EMOJIS_LIST: u64 = 1;

/// What the running search ranks for.
pub struct Query {
   pub text:    String,
   pub channel: u64,
   pub guild:   Option<u64>,
}

thread_local! {
   static QUERY: RefCell<Option<Query>> = const { RefCell::new(None) };
}

/// One emoji the autocomplete matched.
pub struct Candidate {
   pub name:     String,
   pub id:       Option<u64>,
   pub animated: bool,
   pub guild:    Option<u64>,
   pub favorite: bool,
}

/// Locates and hooks the search and its ranking from [`crate::prepare`].
pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   let found = match crate::located::EMOJI_AUTOCOMPLETE.get(ix) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("emoji autocomplete: {err}, onEmojiAutocomplete is off");
         return;
      },
   };
   // SAFETY: runs before Discord's threads; the detours take the hooked
   // functions' arguments, which the locator counted, and it checked
   // `truncate` and `get` by their shape.
   let hooks = unsafe {
      let rank = crate::hook::<RankFn>(
         image,
         found.rank,
         rank_detour as *const () as usize,
         "emoji ranking",
      );
      let search = crate::hook::<SearchFn>(
         image,
         found.search,
         search_detour as *const () as usize,
         "emoji search",
      );
      rank.zip(search).map(|(rank, search)| {
         Hooks {
            rank,
            truncate: std::mem::transmute::<usize, TruncateFn>(found.truncate),
            search,
            channel: found
               .channel_guild
               .map(|(get, map)| (std::mem::transmute::<usize, ChannelFn>(get), map)),
         }
      })
   };
   if let Some(hooks) = hooks {
      let _ = HOOKS.set(hooks);
      INSTALLED.store(true, Ordering::Release);
      log::info!(
         "emoji autocomplete: hooked rank @ {:#x}, search @ {:#x}",
         found.rank,
         found.search
      );
   }
}

/// Whether the hooks are in, so the API exists.
pub fn installed() -> bool {
   INSTALLED.load(Ordering::Acquire)
}

/// Counts a handler in or out.
pub fn set_handlers(count: usize) {
   let before = HANDLER_COUNT.swap(count, Ordering::AcqRel);
   if before == 0 && count > 0 {
      refresh_favorites();
   }
}

extern "C" fn search_detour(
   sret: *mut u8,
   cache: *const u8,
   channel: u64,
   query: *const u8,
   query_len: usize,
   a: usize,
   b: usize,
   c: usize,
   d: usize,
) -> *mut u8 {
   let hooks = HOOKS.wait();
   if HANDLER_COUNT.load(Ordering::Acquire) > 0 {
      let text = read_text(query, query_len).unwrap_or_default();
      let guild = hooks.channel.and_then(|(get, map)| {
         // SAFETY: the search looks the channel up the same way with these
         // arguments before anything else.
         let entry = unsafe { get(cache.wrapping_add(map), &raw const channel) };
         if entry.is_null() {
            return None;
         }
         // SAFETY: a found entry is a live `Option<GuildId>`, tag then id.
         let (tag, id) = unsafe { (entry.cast::<u32>().read(), entry.add(1).read()) };
         (tag == 1).then_some(id)
      });
      QUERY.with_borrow_mut(|slot| {
         *slot = Some(Query {
            text,
            channel,
            guild,
         });
      });
   }
   // SAFETY: the trampoline runs the original search with Discord's
   // arguments.
   let out = unsafe { (hooks.search)(sret, cache, channel, query, query_len, a, b, c, d) };
   QUERY.with_borrow_mut(Option::take);
   out
}

extern "C" fn rank_detour(entries: *mut RawVec, limit: usize) {
   let hooks = HOOKS.wait();
   let query = QUERY.with_borrow_mut(Option::take);
   let Some(query) = query.filter(|_| HANDLER_COUNT.load(Ordering::Acquire) > 0) else {
      // SAFETY: the original with Discord's arguments.
      unsafe { (hooks.rank)(entries, limit) };
      return;
   };
   // SAFETY: sorts without truncating, as a limit of 0 does.
   unsafe { (hooks.rank)(entries, 0) };
   let kept = panic::catch_unwind(AssertUnwindSafe(|| reorder(entries, &query)))
      .ok()
      .flatten();
   if let Some(kept) = kept {
      // SAFETY: what `reorder` moved past `kept` is the dropped entries,
      // still owned by the `Vec`.
      unsafe { (hooks.truncate)(entries, kept) };
   }
   if limit != 0 {
      // SAFETY: Discord's own truncation.
      unsafe { (hooks.truncate)(entries, limit) };
   }
}

fn reorder(entries: *mut RawVec, query: &Query) -> Option<usize> {
   // SAFETY: Discord passes its live `Vec<ScoredEmoji>`.
   let vec = unsafe { &*entries };
   if vec.len == 0 || vec.len > MAX_ENTRIES || vec.len > vec.cap || vec.ptr.is_null() {
      return None;
   }
   let favorites = favorites();
   let shown = vec.len.min(MAX_CANDIDATES);
   let candidates = (0..shown)
      .map(|index| read_candidate(vec.ptr.wrapping_add(index * SCORED_SIZE), &favorites))
      .collect::<Option<Vec<_>>>()?;
   let engine = engine_within(ENGINE_WAIT)?;
   let order = crate::js::autocomplete::run(&engine, query, &candidates)?;
   drop(engine);
   let mut seen = vec![false; vec.len];
   let mut moved = Vec::with_capacity(vec.len);
   for index in order {
      if index < shown && !seen[index] {
         seen[index] = true;
         moved.push(index);
      }
   }
   moved.extend(shown..vec.len);
   let kept = moved.len();
   moved.extend((0..shown).filter(|&index| !seen[index]));
   permute(vec, &moved);
   Some(kept)
}

/// The engine if it frees up within `wait`, since the autocomplete runs on
/// Discord's UI thread and must not stall behind a busy plugin.
fn engine_within(
   wait: Duration,
) -> Option<std::sync::MutexGuard<'static, phoenix_runtime::js::Engine>> {
   let deadline = Instant::now() + wait;
   loop {
      if let Some(engine) = phoenix_runtime::try_engine() {
         return Some(engine);
      }
      if Instant::now() >= deadline {
         return None;
      }
      std::thread::sleep(Duration::from_millis(1));
   }
}

fn permute(vec: &RawVec, order: &[usize]) {
   let size = vec.len * SCORED_SIZE;
   // SAFETY: `vec.ptr` holds `vec.len` initialized entries.
   let bytes = unsafe { std::slice::from_raw_parts_mut(vec.ptr, size) };
   let before = bytes.to_vec();
   for (to, &from) in order.iter().enumerate() {
      bytes[to * SCORED_SIZE..(to + 1) * SCORED_SIZE]
         .copy_from_slice(&before[from * SCORED_SIZE..(from + 1) * SCORED_SIZE]);
   }
}

fn read_candidate(entry: *const u8, favorites: &HashSet<String>) -> Option<Candidate> {
   let word = |offset: usize| -> u64 {
      // SAFETY: inside one live `ScoredEmoji`.
      unsafe { entry.add(offset).cast::<u64>().read_unaligned() }
   };
   let cap = usize::try_from(word(0)).ok()?;
   let ptr = word(8) as *const u8;
   let len = usize::try_from(word(16)).ok()?;
   if len > cap {
      return None;
   }
   let name = read_text(ptr, len)?;
   let kind = word(KIND);
   let (id, animated, guild) = match kind {
      KIND_UNICODE => (None, false, None),
      KIND_GUILD | KIND_NO_GUILD => {
         // SAFETY: inside one live `ScoredEmoji`.
         let animated = unsafe { *entry.add(ANIMATED) } & 1 == 1;
         let guild = (kind == KIND_GUILD).then(|| word(GUILD));
         (Some(word(ID)), animated, guild)
      },
      _ => return None,
   };
   let favorite = id.map_or_else(
      || favorites.contains(&name),
      |id| favorites.contains(&id.to_string()),
   );
   Some(Candidate {
      name,
      id,
      animated,
      guild,
      favorite,
   })
}

fn read_text(ptr: *const u8, len: usize) -> Option<String> {
   if len == 0 {
      return Some(String::new());
   }
   if ptr.is_null() || len > 4096 {
      return None;
   }
   let bytes = x86::read_memory(ptr as usize, len).filter(|bytes| bytes.len() == len)?;
   String::from_utf8(bytes).ok()
}

struct Favorites {
   read:       Option<Instant>,
   emojis:     Arc<HashSet<String>>,
   refreshing: bool,
}

static FAVORITES: LazyLock<Mutex<Favorites>> = LazyLock::new(|| {
   Mutex::new(Favorites {
      read:       None,
      emojis:     Arc::default(),
      refreshing: false,
   })
});

fn favorites() -> Arc<HashSet<String>> {
   let favorites = FAVORITES.lock().unwrap_or_else(PoisonError::into_inner);
   let stale = favorites
      .read
      .is_none_or(|read| read.elapsed() > FAVORITES_TTL);
   let emojis = Arc::clone(&favorites.emojis);
   drop(favorites);
   if stale {
      refresh_favorites();
   }
   emojis
}

fn refresh_favorites() {
   {
      let mut favorites = FAVORITES.lock().unwrap_or_else(PoisonError::into_inner);
      if favorites.refreshing {
         return;
      }
      favorites.refreshing = true;
   }
   let spawned = std::thread::Builder::new()
      .name("sunbird-favorites".to_owned())
      .spawn(|| {
         let read = read_favorites();
         let mut favorites = FAVORITES.lock().unwrap_or_else(PoisonError::into_inner);
         favorites.refreshing = false;
         favorites.read = Some(Instant::now());
         match read {
            Ok(emojis) => favorites.emojis = Arc::new(emojis),
            Err(err) => log::warn!("emoji autocomplete: favorites: {err}"),
         }
      });
   if spawned.is_err() {
      FAVORITES
         .lock()
         .unwrap_or_else(PoisonError::into_inner)
         .refreshing = false;
   }
}

fn read_favorites() -> Result<HashSet<String>, String> {
   let state = phoenix_runtime::state().ok_or("phoenix has not started")?;
   let database = store::database(&state.files_dir()).map_err(|err| err.to_string())?;
   let rows = store::query(
      &database,
      "SELECT v FROM user_settings_proto WHERE k = 'settings.frecency'",
      &[],
   )
   .map_err(|err| err.to_string())?;
   let Some(store::Cell::Blob(proto)) = rows.first("v") else {
      return Ok(HashSet::new());
   };
   favorite_emojis(proto).ok_or_else(|| "settings.frecency does not decode".to_owned())
}

fn favorite_emojis(proto: &[u8]) -> Option<HashSet<String>> {
   let mut out = HashSet::new();
   for (field, value) in Fields(proto) {
      if field? == FAVORITE_EMOJIS
         && let Value::Bytes(list) = value
      {
         for (field, value) in Fields(list) {
            if field? == FAVORITE_EMOJIS_LIST
               && let Value::Bytes(emoji) = value
            {
               out.insert(str::from_utf8(emoji).ok()?.to_owned());
            }
         }
      }
   }
   Some(out)
}

enum Value<'a> {
   Number,
   Bytes(&'a [u8]),
}

struct Fields<'a>(&'a [u8]);

impl<'a> Iterator for Fields<'a> {
   type Item = (Option<u64>, Value<'a>);

   fn next(&mut self) -> Option<Self::Item> {
      if self.0.is_empty() {
         return None;
      }
      let failed = Some((None, Value::Number));
      let Some(key) = varint(&mut self.0) else {
         self.0 = &[];
         return failed;
      };
      let value = match key & 7 {
         0 => varint(&mut self.0).map(|_| Value::Number),
         1 => skip(&mut self.0, 8).map(|_| Value::Number),
         5 => skip(&mut self.0, 4).map(|_| Value::Number),
         2 => {
            varint(&mut self.0)
               .and_then(|len| usize::try_from(len).ok())
               .and_then(|len| skip(&mut self.0, len))
               .map(Value::Bytes)
         },
         _ => None,
      };
      let Some(value) = value else {
         self.0 = &[];
         return failed;
      };
      Some((Some(key >> 3), value))
   }
}

fn varint(bytes: &mut &[u8]) -> Option<u64> {
   let mut value = 0u64;
   for (index, &byte) in bytes.iter().enumerate().take(10) {
      value |= u64::from(byte & 0x7F) << (7 * index);
      if byte < 0x80 {
         *bytes = &bytes[index + 1..];
         return Some(value);
      }
   }
   None
}

fn skip<'a>(bytes: &mut &'a [u8], len: usize) -> Option<&'a [u8]> {
   let (taken, rest) = bytes.split_at_checked(len)?;
   *bytes = rest;
   Some(taken)
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn reads_favorite_emojis() {
      let proto = [
         0x0A, 0x02, 0x08, 0x01, 0x2A, 0x0C, 0x0A, 0x03, b'1', b'2', b'3', 0x0A, 0x05, b's', b'm',
         b'i', b'l', b'e', 0x09, 0, 0, 0, 0, 0, 0, 0, 0,
      ];
      let favorites = favorite_emojis(&proto).unwrap_or_default();
      assert!(favorites.contains("123") && favorites.contains("smile"));
      assert_eq!(favorites.len(), 2);
   }

   #[test]
   fn rejects_truncated() {
      assert!(favorite_emojis(&[0x2A, 0x0C, 0x0A]).is_none());
      assert!(favorite_emojis(&[0x2A, 0x80]).is_none());
   }
}

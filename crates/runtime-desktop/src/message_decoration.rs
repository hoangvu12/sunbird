use std::{
   collections::HashMap,
   sync::{
      Arc,
      LazyLock,
      Mutex,
      OnceLock,
      PoisonError,
      RwLock,
      mpsc,
   },
};

use phoenix_runtime::{
   Decoration,
   MessageDecoration,
};

use crate::{
   accessories::invalidate_discord_windows,
   cache::{
      BoundedCache,
      batch,
   },
};

const MAX_CACHE_ENTRIES: usize = 8192;
const MAX_TRACED: usize = 4096;

#[derive(Clone, PartialEq, Eq)]
enum Entry {
   Pending,
   Refreshing(Option<Arc<MessageDecoration>>),
   Ready(Option<Arc<MessageDecoration>>),
}

static CACHE: LazyLock<RwLock<BoundedCache<Entry>>> =
   LazyLock::new(|| RwLock::new(BoundedCache::new(MAX_CACHE_ENTRIES)));
static WORKER: OnceLock<mpsc::Sender<u64>> = OnceLock::new();
static TRACING: LazyLock<bool> =
   LazyLock::new(|| std::env::var_os("SUNBIRD_TRACE_BODIES").is_some_and(|value| value == "1"));
static TRACED: LazyLock<Mutex<HashMap<(&'static str, u64), String>>> =
   LazyLock::new(|| Mutex::new(HashMap::new()));

/// Logs `state` of message `id` at `site` when `SUNBIRD_TRACE_BODIES=1` and
/// it differs from what was last logged there.
pub fn trace(site: &'static str, id: u64, state: impl FnOnce() -> String) {
   if !tracing() {
      return;
   }
   let state = state();
   let mut traced = TRACED.lock().unwrap_or_else(PoisonError::into_inner);
   if traced.get(&(site, id)) == Some(&state) {
      return;
   }
   if traced.len() >= MAX_TRACED {
      traced.clear();
   }
   log::info!("trace bodies: {site} {id}: {state}");
   traced.insert((site, id), state);
}

pub fn tracing() -> bool {
   *TRACING
}

fn summary(decoration: Option<&MessageDecoration>) -> String {
   decoration.map_or_else(
      || "nothing".to_owned(),
      |decoration| {
         format!(
            "{} versions, {:?}, grayscale media {}, {} grayscale attachments",
            decoration.versions.len(),
            decoration.style,
            decoration.grayscale_media,
            decoration.grayscale_attachments.len()
         )
      },
   )
}

pub fn active() -> bool {
   phoenix_runtime::wasm_decorates(Decoration::Message)
}

/// How `message` draws, `None` while the plugins are first asked or when they
/// change nothing. Keeps the last answer while a refresh is pending.
pub fn of(message: u64) -> Option<Arc<MessageDecoration>> {
   if message == 0 || !active() {
      return None;
   }
   match CACHE.read().ok()?.get(message) {
      Some(Entry::Ready(decoration) | Entry::Refreshing(decoration)) => {
         trace("lookup", message, || format!("cached {}", summary(decoration.as_deref())));
         return decoration.clone();
      },
      Some(Entry::Pending) => {
         trace("lookup", message, || "pending".to_owned());
         return None;
      },
      None => {},
   }
   let mut cache = CACHE.write().ok()?;
   if !cache.contains_key(message) {
      cache.insert(message, Entry::Pending);
      drop(cache);
      trace("lookup", message, || "missed, asking".to_owned());
      let _ = worker().send(message);
   }
   None
}

pub fn redecorate(message: Option<u64>) {
   let Ok(mut cache) = CACHE.write() else {
      return;
   };
   let Some(id) = message else {
      cache.clear();
      drop(cache);
      invalidate_discord_windows();
      return;
   };
   let entry = match cache.get(id) {
      Some(Entry::Ready(decoration) | Entry::Refreshing(decoration)) => {
         Entry::Refreshing(decoration.clone())
      },
      Some(Entry::Pending) => Entry::Pending,
      None => return,
   };
   trace("redecorate", id, || {
      format!("asking again, pending {}", entry == Entry::Pending)
   });
   cache.insert(id, entry);
   drop(cache);
   if active() {
      let _ = worker().send(id);
   }
}

fn worker() -> &'static mpsc::Sender<u64> {
   WORKER.get_or_init(|| {
      let (tx, rx) = mpsc::channel::<u64>();
      let _ = std::thread::Builder::new()
         .name("sunbird-msg-decoration".to_owned())
         .spawn(move || {
            while let Ok(first) = rx.recv() {
               let mut changed = false;
               for id in batch(first, &rx) {
                  let Some((revision, drawn)) = CACHE.read().ok().and_then(|cache| {
                     let drawn = match cache.get(id)? {
                        Entry::Pending => None,
                        Entry::Refreshing(decoration) => decoration.clone(),
                        Entry::Ready(_) => return None,
                     };
                     Some((cache.revision(id)?, drawn))
                  }) else {
                     continue;
                  };
                  let decoration = Some(phoenix_runtime::wasm_decorate_message(id))
                     .filter(|decoration| *decoration != MessageDecoration::default())
                     .map(Arc::new);
                  let differs = decoration != drawn;
                  let answer = summary(decoration.as_deref());
                  let published = CACHE.write().is_ok_and(|mut cache| {
                     cache.replace_at(id, revision, Entry::Ready(decoration)).is_some()
                  });
                  trace("answer", id, || {
                     format!("{answer}, published {published}, changed {differs}")
                  });
                  changed |= published && differs;
               }
               if changed {
                  invalidate_discord_windows();
               }
            }
         });
      tx
   })
}

type EditableFn = unsafe extern "C" fn(message: *const u8, account: u64) -> bool;

static EDITABLE: OnceLock<EditableFn> = OnceLock::new();
static MESSAGE_ID: OnceLock<usize> = OnceLock::new();

pub fn install_edit_last_skips_deleted(
   image: &phoenix_hook::image::Image<'static>,
   ix: &crate::located::LazyIndex<'_>,
) {
   let (test, row) =
      match (crate::located::MESSAGE_EDITABLE.get(ix), crate::located::MESSAGE_ROW.get(ix)) {
         (Ok(test), Ok(row)) => (test, row),
         (Err(err), _) | (_, Err(err)) => {
            log::warn!("message editable: {err}, Up arrow edits kept deleted messages");
            return;
         },
      };
   let _ = MESSAGE_ID.set(row.message_id);
   // SAFETY: runs from `prepare` before Discord's threads; the locator checked
   // the test reads no stack argument, and the detour takes its two.
   if let Some(orig) = unsafe {
      crate::hook::<EditableFn>(
         image,
         test,
         editable_unless_deleted as *const () as usize,
         "message editable",
      )
   } {
      let _ = EDITABLE.set(orig);
   }
}

extern "C" fn editable_unless_deleted(message: *const u8, account: u64) -> bool {
   // SAFETY: Discord's arguments, forwarded.
   let editable = unsafe { EDITABLE.wait()(message, account) };
   let Some(&offset) = MESSAGE_ID.get().filter(|_| editable && !message.is_null()) else {
      return editable;
   };
   // SAFETY: the test reads this live message, which keeps its id here.
   let id = unsafe { message.add(offset).cast::<u64>().read_unaligned() };
   let deleted = of(id).is_some_and(|decoration| decoration.deleted);
   if deleted {
      trace("edit last", id, || "deleted, so Up arrow passes over it".to_owned());
   }
   !deleted
}

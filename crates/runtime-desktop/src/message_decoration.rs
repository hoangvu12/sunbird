use std::sync::{
   Arc,
   LazyLock,
   OnceLock,
   RwLock,
   mpsc,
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

#[derive(Clone, PartialEq, Eq)]
enum Entry {
   Pending,
   Refreshing(Option<Arc<MessageDecoration>>),
   Ready(Option<Arc<MessageDecoration>>),
}

static CACHE: LazyLock<RwLock<BoundedCache<Entry>>> =
   LazyLock::new(|| RwLock::new(BoundedCache::new(MAX_CACHE_ENTRIES)));
static WORKER: OnceLock<mpsc::Sender<u64>> = OnceLock::new();

fn active() -> bool {
   phoenix_runtime::wasm_decorates(Decoration::Message)
}

/// How `message` draws, `None` while the plugins are first asked or when they
/// change nothing. Keeps the last answer while a refresh is pending.
pub fn of(message: u64) -> Option<Arc<MessageDecoration>> {
   if message == 0 || !active() {
      return None;
   }
   match CACHE.read().ok()?.get(message) {
      Some(Entry::Ready(decoration) | Entry::Refreshing(decoration)) => return decoration.clone(),
      Some(Entry::Pending) => return None,
      None => {},
   }
   let mut cache = CACHE.write().ok()?;
   if !cache.contains_key(message) {
      cache.insert(message, Entry::Pending);
      drop(cache);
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
   let drawn = match cache.get(id) {
      Some(Entry::Ready(decoration) | Entry::Refreshing(decoration)) => decoration.clone(),
      Some(Entry::Pending) | None => return,
   };
   cache.insert(id, Entry::Refreshing(drawn));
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
                  let published = CACHE.write().is_ok_and(|mut cache| {
                     cache.replace_at(id, revision, Entry::Ready(decoration)).is_some()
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

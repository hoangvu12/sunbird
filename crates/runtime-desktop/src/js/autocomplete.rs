//! `phoenix.messages.onEmojiAutocomplete`, run by [`crate::autocomplete`].

use std::{
   collections::HashMap,
   sync::atomic::{
      AtomicU64,
      Ordering,
   },
};

use phoenix_runtime::js::Engine;
use rquickjs::{
   Array,
   CatchResultExt,
   Ctx,
   Exception,
   Function,
   Object,
   Value,
};

use super::Desktop;
use crate::autocomplete::{
   self,
   Candidate,
   Query,
};

pub fn on_emoji_autocomplete<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   function: Function<'js>,
) -> rquickjs::Result<Function<'js>> {
   static NEXT: AtomicU64 = AtomicU64::new(0);

   let id = NEXT.fetch_add(1, Ordering::Relaxed);
   let registry = ctx
      .userdata::<Desktop<'js>>()
      .ok_or_else(|| Exception::throw_internal(ctx, "no registry"))?;
   let mut handlers = registry.emoji_autocompletes.borrow_mut();
   handlers.push((id, plugin.to_owned(), function));
   autocomplete::set_handlers(handlers.len());
   drop(handlers);
   drop(registry);
   Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
      if let Some(registry) = ctx.userdata::<Desktop<'js>>() {
         let mut handlers = registry.emoji_autocompletes.borrow_mut();
         handlers.retain(|(existing, ..)| *existing != id);
         autocomplete::set_handlers(handlers.len());
      }
   })
}

/// Drops the handlers `name` registered.
pub fn unload(registry: &Desktop<'_>, name: &str) {
   let mut handlers = registry.emoji_autocompletes.borrow_mut();
   handlers.retain(|(_, plugin, _)| plugin != name);
   autocomplete::set_handlers(handlers.len());
}

/// Runs the handlers in turn, each on the list the one before returned. The
/// candidates' indexes in the order the last list holds them, or `None` when
/// no handler changed anything.
pub fn run(engine: &Engine, query: &Query, candidates: &[Candidate]) -> Option<Vec<usize>> {
   engine.with(|ctx| {
      let handlers = ctx.userdata::<Desktop<'_>>().map(|registry| {
         registry
            .emoji_autocompletes
            .borrow()
            .iter()
            .map(|(_, plugin, function)| (plugin.clone(), function.clone()))
            .collect::<Vec<_>>()
      })?;
      if handlers.is_empty() {
         return None;
      }
      let mut objects = HashMap::with_capacity(candidates.len());
      let mut list = Array::new(ctx.clone()).ok()?;
      for (index, candidate) in candidates.iter().enumerate() {
         let object = candidate_object(&ctx, candidate).ok()?;
         list.set(index, object.clone()).ok()?;
         objects.insert(object.into_value(), index);
      }
      let context = Object::new(ctx.clone()).ok()?;
      context.set("channelId", query.channel.to_string()).ok()?;
      context
         .set("guildId", query.guild.map(|guild| guild.to_string()))
         .ok()?;
      let mut changed = false;
      for (plugin, function) in handlers {
         match function
            .call::<_, Value<'_>>((query.text.as_str(), list.clone(), context.clone()))
            .catch(&ctx)
         {
            Ok(result) => {
               if let Some(next) = result.into_array() {
                  list = next;
                  changed = true;
               }
            },
            Err(err) => log::error!("[{plugin}] onEmojiAutocomplete: {err}"),
         }
      }
      changed.then(|| {
         list
            .iter::<Value<'_>>()
            .filter_map(|value| objects.get(&value.ok()?).copied())
            .collect()
      })
   })
}

fn candidate_object<'js>(ctx: &Ctx<'js>, candidate: &Candidate) -> rquickjs::Result<Object<'js>> {
   let object = Object::new(ctx.clone())?;
   object.set("name", candidate.name.as_str())?;
   if let Some(id) = candidate.id {
      object.set("id", id.to_string())?;
      object.set("animated", candidate.animated)?;
      object.set("guildId", candidate.guild.map(|guild| guild.to_string()))?;
   }
   object.set("favorite", candidate.favorite)?;
   Ok(object)
}

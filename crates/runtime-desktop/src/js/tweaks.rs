//! `phoenix.tweaks`: behaviour patches with no UI, one handle each, present
//! only when the patch installed on this build.
//!
//! `enable(options?)` returns a remover. A tweak stays on while any plugin
//! holds an enable, and its `apply` sees the options of every holder.

use std::sync::{
   Mutex,
   PoisonError,
   atomic::{
      AtomicU64,
      Ordering,
   },
};

use rquickjs::{
   Ctx,
   Function,
   Object,
   Value,
   function::Opt,
};

use crate::{
   call_idle,
   relative_time,
   trust,
};

struct Tweak {
   /// The handle's name under `phoenix.tweaks`.
   name:      &'static str,
   /// Whether its patch installed.
   available: fn() -> bool,
   /// Takes the options of every enable held, none once all are removed.
   apply:     fn(&[serde_json::Value]),
}

const TWEAKS: &[Tweak] = &[
   Tweak {
      name:      "dontRoundTimestamps",
      available: relative_time::available,
      apply:     |held| relative_time::floor(!held.is_empty()),
   },
   Tweak {
      name:      "alwaysTrust",
      available: trust::available,
      apply:     trust::apply,
   },
   Tweak {
      name:      "disableCallIdle",
      available: call_idle::available,
      apply:     |held| call_idle::keep(!held.is_empty()),
   },
];

/// An `enable` not yet removed.
struct Hold {
   id:      u64,
   plugin:  String,
   tweak:   usize,
   options: serde_json::Value,
}

static HELD: Mutex<Vec<Hold>> = Mutex::new(Vec::new());

/// Hands `tweak` the options its holds carry now.
fn sync(held: &[Hold], tweak: usize) {
   let options = held
      .iter()
      .filter(|hold| hold.tweak == tweak)
      .map(|hold| hold.options.clone())
      .collect::<Vec<_>>();
   (TWEAKS[tweak].apply)(&options);
}

fn release(keep: impl Fn(&Hold) -> bool) {
   let mut held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
   let mut touched = held
      .iter()
      .filter(|hold| !keep(hold))
      .map(|hold| hold.tweak)
      .collect::<Vec<_>>();
   held.retain(keep);
   touched.sort_unstable();
   touched.dedup();
   for tweak in touched {
      sync(&held, tweak);
   }
   drop(held);
}

/// `phoenix.tweaks` for `plugin`.
pub fn object<'js>(ctx: &Ctx<'js>, plugin: &str) -> rquickjs::Result<Object<'js>> {
   let tweaks = Object::new(ctx.clone())?;
   for (index, tweak) in TWEAKS.iter().enumerate() {
      if !(tweak.available)() {
         continue;
      }
      let handle = Object::new(ctx.clone())?;
      let owner = plugin.to_owned();
      handle.set(
         "enable",
         Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, options: Opt<Value<'js>>| enable(&ctx, &owner, index, options.0),
         )?,
      )?;
      tweaks.set(tweak.name, handle)?;
   }
   Ok(tweaks)
}

fn enable<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   tweak: usize,
   options: Option<Value<'js>>,
) -> rquickjs::Result<Function<'js>> {
   static NEXT: AtomicU64 = AtomicU64::new(0);

   let options = match options.filter(|options| !options.is_undefined()) {
      Some(options) => {
         ctx.json_stringify(options)?
            .map(|json| json.to_string())
            .transpose()?
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default()
      },
      None => serde_json::Value::Null,
   };
   let id = NEXT.fetch_add(1, Ordering::Relaxed);
   let mut held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
   held.push(Hold {
      id,
      plugin: plugin.to_owned(),
      tweak,
      options,
   });
   sync(&held, tweak);
   drop(held);
   Function::new(ctx.clone(), move || release(|hold| hold.id != id))
}

/// Drops the enables `plugin` holds.
pub fn unload(plugin: &str) {
   release(|hold| hold.plugin != plugin);
}

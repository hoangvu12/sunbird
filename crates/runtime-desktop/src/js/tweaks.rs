//! `phoenix.tweaks`: behaviour patches with no UI, one handle each, present
//! only where its patch installed. `enable(options?)` takes [`holds`] and
//! returns their remover, so a tweak stays on while any plugin holds it.

use rquickjs::{
   Ctx,
   Function,
   Object,
   function::Opt,
};

use crate::{
   holds::{
      self,
      Hold,
   },
   relative_time,
   trust,
};

/// `phoenix.tweaks` for `plugin`.
pub fn object<'js>(ctx: &Ctx<'js>, plugin: &str) -> rquickjs::Result<Object<'js>> {
   let tweaks = Object::new(ctx.clone())?;
   if relative_time::ready() {
      let owner = plugin.to_owned();
      tweaks.set(
         "dontRoundTimestamps",
         handle(ctx, move |ctx: Ctx<'js>, _: Opt<Object<'js>>| {
            enable(&ctx, &owner, &[Hold::RoundDown])
         })?,
      )?;
   }
   if trust::links_ready() || trust::files_ready() {
      let owner = plugin.to_owned();
      tweaks.set(
         "alwaysTrust",
         handle(ctx, move |ctx: Ctx<'js>, options: Opt<Object<'js>>| {
            let half = |name: &str| -> rquickjs::Result<bool> {
               Ok(match &options.0 {
                  Some(options) => options.get::<_, Option<bool>>(name)?.unwrap_or(true),
                  None => true,
               })
            };
            let wanted = [
               (half("links")?, Hold::TrustLinks),
               (half("files")?, Hold::TrustFiles),
            ];
            let holds = wanted
               .into_iter()
               .filter_map(|(on, hold)| on.then_some(hold))
               .collect::<Vec<_>>();
            enable(&ctx, &owner, &holds)
         })?,
      )?;
   }
   Ok(tweaks)
}

fn handle<'js>(
   ctx: &Ctx<'js>,
   enable: impl Fn(Ctx<'js>, Opt<Object<'js>>) -> rquickjs::Result<Function<'js>> + 'js,
) -> rquickjs::Result<Object<'js>> {
   let handle = Object::new(ctx.clone())?;
   handle.set("enable", Function::new(ctx.clone(), enable)?)?;
   Ok(handle)
}

fn enable<'js>(ctx: &Ctx<'js>, plugin: &str, holds: &[Hold]) -> rquickjs::Result<Function<'js>> {
   let taken = holds
      .iter()
      .filter_map(|&hold| holds::take(plugin, hold))
      .collect::<Vec<_>>();
   Function::new(ctx.clone(), move || {
      for &id in &taken {
         holds::release(id);
      }
   })
}

//! The desktop share of the `phoenix` object: `phoenix.ui` and message
//! accessories, and `phoenix.native` for the console.

pub mod native;
pub mod tweaks;
pub mod ui;

use std::{
   cell::RefCell,
   collections::HashMap,
};

use rquickjs::{
   Ctx,
   Function,
   JsLifetime,
   Object,
};

use crate::{
   accessories,
   autocomplete,
   context_menu::{
      self,
      MenuKind,
   },
   emoji,
   js::ui::{
      DesktopAccessory,
      DesktopAction,
      DesktopButton,
      DesktopMember,
      DesktopRailButton,
   },
   members::Place,
   rail,
};

/// What plugins registered with the desktop UI, kept in the runtime's userdata
/// next to the core's registry.
#[derive(Default)]
pub struct Desktop<'js> {
   /// `phoenix.ui.addMessageAccessory` callbacks.
   pub accessories:         RefCell<Vec<DesktopAccessory<'js>>>,
   /// `phoenix.ui.addMemberDecoration` callbacks.
   pub members:             RefCell<Vec<DesktopMember<'js>>>,
   /// `phoenix.ui.addMessageHeaderDecoration` callbacks.
   pub headers:             RefCell<Vec<DesktopMember<'js>>>,
   /// `phoenix.ui.addMessageAction` and `addContextMenuItem` callbacks.
   pub actions:             RefCell<Vec<DesktopAction<'js>>>,
   /// `phoenix.ui.menus` and its handles, made when the first plugin loads.
   #[expect(
      clippy::type_complexity,
      reason = "the object and the handles it holds"
   )]
   pub menus:               RefCell<Option<(Object<'js>, Vec<(MenuKind, Object<'js>)>)>>,
   /// Active `phoenix.ui.openPage` button callbacks, keyed by button ID.
   pub page_buttons:        RefCell<HashMap<u64, (u64, String, Function<'js>)>>,
   /// `phoenix.messages.onEmojiPick` handlers by id and plugin. Desktop has
   /// no picker presses to give them, only the unlock they turn on.
   pub emoji_pickers:       RefCell<Vec<(u64, String)>>,
   /// `phoenix.ui.addServerRailButton` press handlers.
   pub rail_buttons:        RefCell<Vec<DesktopRailButton<'js>>>,
   /// `phoenix.ui.addHeaderButton` and `addComposerButton` registrations.
   pub buttons:             RefCell<Vec<DesktopButton<'js>>>,
   /// `phoenix.messages.onEmojiAutocomplete` handlers by id and plugin.
   pub emoji_autocompletes: RefCell<Vec<(u64, String, Function<'js>)>>,
}

impl<'js> Desktop<'js> {
   /// The decorations `place` draws.
   pub const fn decorations(&self, place: Place) -> &RefCell<Vec<DesktopMember<'js>>> {
      match place {
         Place::Members => &self.members,
         Place::Headers => &self.headers,
      }
   }
}

// SAFETY: every field is bound to 'js, and Changed swaps exactly that lifetime.
unsafe impl<'js> JsLifetime<'js> for Desktop<'js> {
   type Changed<'to> = Desktop<'to>;
}

/// Drops the accessories, member decorations, context menu actions, open page
/// callbacks, emoji pick handlers, rail buttons and tweak enables `name`
/// registered and redraws Discord without them.
pub fn unload(ctx: &Ctx<'_>, name: &str) {
   tweaks::unload(name);
   let Some(registry) = ctx.userdata::<Desktop<'_>>() else {
      return;
   };
   let mut list = registry.accessories.borrow_mut();
   let before = list.len();
   list.retain(|entry| entry.plugin != name);
   if list.len() != before {
      accessories::set_active_count(list.len());
      accessories::clear_cache();
      accessories::invalidate_discord_windows();
   }
   drop(list);

   for place in [Place::Members, Place::Headers] {
      let mut decorations = registry.decorations(place).borrow_mut();
      let before = decorations.len();
      decorations.retain(|entry| entry.plugin != name);
      if decorations.len() != before {
         place.decorations().set_active_count(decorations.len());
         place.decorations().clear_cache();
         accessories::invalidate_discord_windows();
      }
   }

   let mut actions = registry.actions.borrow_mut();
   let before_actions = actions.len();
   actions.retain(|entry| entry.plugin != name);
   if actions.len() != before_actions {
      let meta = actions.iter().map(DesktopAction::meta).collect();
      context_menu::sync_actions(meta);
   }
   drop(actions);

   registry
      .page_buttons
      .borrow_mut()
      .retain(|_, (_, plugin, _)| plugin != name);

   let mut pickers = registry.emoji_pickers.borrow_mut();
   pickers.retain(|(_, plugin)| plugin != name);
   emoji::unlock(!pickers.is_empty());
   drop(pickers);

   let mut completes = registry.emoji_autocompletes.borrow_mut();
   completes.retain(|(_, plugin, _)| plugin != name);
   autocomplete::set_handlers(completes.len());
   drop(completes);

   let mut buttons = registry.rail_buttons.borrow_mut();
   let gone = buttons
      .iter()
      .filter(|entry| entry.plugin == name)
      .map(|entry| entry.id)
      .collect::<Vec<_>>();
   buttons.retain(|entry| entry.plugin != name);
   drop(buttons);
   rail::remove(&gone);

   let mut buttons = registry.buttons.borrow_mut();
   let before_buttons = buttons.len();
   buttons.retain(|entry| entry.plugin != name);
   if buttons.len() != before_buttons {
      crate::js::ui::sync_buttons(&buttons);
   }
}

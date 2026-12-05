//! `ui.add-message-action` and `ui.choose`: wasm plugins' rows in the
//! message long-press menu, and pickers.

use std::sync::{
   Arc,
   Mutex,
   Weak,
   atomic::{
      AtomicU64,
      Ordering,
   },
};

use futures::channel::oneshot;
use serde_json::Value as Json;
use wasmtime::component::{
   Accessor,
   HasSelf,
   Resource,
};

use crate::{
   ActionPlace,
   ChoiceSpec,
   Gesture,
   IconSpec,
   KeptRows,
   Surface,
   TapModifiers,
   WasmAction,
   wasm::{
      Guest,
      bindings::sunbird::plugin::ui,
      entities::{
         Doc,
         Lease,
      },
      imports::{
         icon_uri,
         refusal,
      },
      lock,
      session::Session,
   },
};

struct Registration {
   action:  WasmAction,
   session: Weak<Session>,
   tag:     u32,
}

static REGISTRATIONS: Mutex<Vec<Registration>> = Mutex::new(Vec::new());

/// A plugin's row, which it takes down when dropped.
pub struct Action(WasmAction);

impl Drop for Action {
   fn drop(&mut self) {
      lock(&REGISTRATIONS).retain(|registration| registration.action.id != self.0.id);
      if let Some(platform) = crate::platform() {
         platform.action_removed(&self.0);
      }
   }
}

impl ui::HostAction for Guest {
   fn drop(&mut self, action: Resource<Action>) -> wasmtime::Result<()> {
      self.table.delete(action)?;
      Ok(())
   }
}

impl Guest {
   /// `choice` for the platform, refused when its icon is on a host the
   /// plugin has no grant for.
   fn choice(&self, choice: ui::Choice) -> Result<ChoiceSpec, ui::UiError> {
      if choice
         .icon
         .as_ref()
         .and_then(icon_uri)
         .is_some_and(|uri| !self.plugin.permissions.image(uri))
      {
         return Err(ui::UiError::Refused);
      }
      Ok(ChoiceSpec {
         label:  choice.label,
         icon:   choice.icon.map(IconSpec::from),
         danger: choice.danger,
      })
   }

   pub(crate) fn add_action(
      &mut self,
      tag: u32,
      action: ui::MessageAction,
      place: ActionPlace,
   ) -> Result<Resource<Action>, ui::UiError> {
      static NEXT: AtomicU64 = AtomicU64::new(1);
      let platform = crate::platform().ok_or(ui::UiError::NotOnThisPlatform)?;
      if !platform.takes_actions(place) {
         return Err(ui::UiError::NotOnThisPlatform);
      }
      let action = WasmAction {
         id: NEXT.fetch_add(1, Ordering::Relaxed),
         plugin: self.plugin.name.clone(),
         row: self.choice(action.row)?,
         priority: action.priority,
         conditional: action.conditional,
         children: action
            .children
            .into_iter()
            .map(|child| self.choice(child))
            .collect::<Result<_, _>>()?,
         place,
      };
      let resource = self
         .table
         .push(Action(action.clone()))
         .map_err(|_| ui::UiError::Failed)?;
      lock(&REGISTRATIONS).push(Registration {
         action: action.clone(),
         session: self.session.clone(),
         tag,
      });
      platform.action_added(&action);
      Ok(resource)
   }

   pub(crate) fn add_channel_action(
      &mut self,
      tag: u32,
      action: ui::ChannelAction,
   ) -> Result<Resource<Action>, ui::UiError> {
      let action = ui::MessageAction {
         row:         action.row,
         priority:    action.priority,
         conditional: action.conditional,
         children:    Vec::new(),
      };
      self.add_action(tag, action, ActionPlace::Channel)
   }

   pub(crate) fn choices(&self, options: Vec<ui::Choice>) -> Result<Vec<ChoiceSpec>, ui::UiError> {
      options
         .into_iter()
         .map(|option| self.choice(option))
         .collect()
   }
}

impl<T: Send> ui::HostWithStore<T> for HasSelf<Guest> {
   async fn choose(
      accessor: &Accessor<T, Self>,
      title: Option<String>,
      message: Option<String>,
      options: Vec<ui::Choice>,
   ) -> Option<u32> {
      // A blocking hook holds up the thread that would draw the chooser, and
      // can't outlast its deadline waiting on the user anyway.
      let (blocking, options) = accessor.with(|mut access| {
         let guest = access.get();
         (guest.blocking, guest.choices(options))
      });
      if blocking {
         return None;
      }
      let options = options.ok()?;
      let platform = crate::platform()?;
      let (tx, rx) = oneshot::channel();
      // The platform waits on the user, so it waits on its own thread.
      std::thread::Builder::new()
         .name("sunbird-wasm-choose".to_owned())
         .spawn(move || {
            let picked = platform
               .choose(title.as_deref(), message.as_deref(), &options)
               .inspect_err(|refused| log::warn!("choose: {:?}", refusal(*refused)))
               .ok()
               .flatten();
            let _ = tx.send(picked);
         })
         .ok()?;
      rx.await.ok().flatten()
   }
}

/// The session and `tag` of action `id`.
fn registered(id: u64) -> Option<(Arc<Session>, u32)> {
   lock(&REGISTRATIONS)
      .iter()
      .find(|registration| registration.action.id == id)
      .and_then(|registration| Some((registration.session.upgrade()?, registration.tag)))
}

#[derive(Clone)]
struct Tap {
   id:       u64,
   session:  Weak<Session>,
   tag:      u32,
   modifier: Option<ui::TapModifier>,
}

static TAPS: Mutex<Vec<Tap>> = Mutex::new(Vec::new());

/// Holds the list while it turns the platform's double taps on, so a last
/// removal racing a first addition can't leave them off.
pub(crate) fn add_tap(
   id: u64,
   session: Weak<Session>,
   tag: u32,
   modifier: Option<ui::TapModifier>,
) -> Result<(), ui::UiError> {
   let platform = crate::platform().ok_or(ui::UiError::NotOnThisPlatform)?;
   let mut taps = lock(&TAPS);
   if taps.is_empty() {
      platform.double_taps(true).map_err(refusal)?;
   }
   taps.push(Tap {
      id,
      session,
      tag,
      modifier,
   });
   drop(taps);
   Ok(())
}

pub(crate) fn remove_tap(id: u64) {
   let mut taps = lock(&TAPS);
   taps.retain(|tap| tap.id != id);
   if taps.is_empty()
      && let Some(platform) = crate::platform()
   {
      let _ = platform.double_taps(false);
   }
}

#[must_use]
pub fn double_tapped(message: &str, modifiers: Option<TapModifiers>) -> Option<Gesture> {
   let taps = lock(&TAPS).clone();
   let lease = lease_of(message);
   let gesture = taps.into_iter().find_map(|tap| {
      if !accepts_modifier(tap.modifier, modifiers) {
         return None;
      }
      let session = tap.session.upgrade()?;
      let root = lease.root();
      session
         .blocking(async |accessor, exports| {
            let Some(handler) = exports.ui.as_ref() else {
               return Ok(None);
            };
            let message = accessor.with(|mut access| access.get().table.push(root))?;
            let borrowed = Resource::new_borrow(message.rep());
            let gesture = handler
               .call_double_tapped(accessor, tap.tag, borrowed)
               .await;
            accessor.with(|mut access| access.get().table.delete(message))?;
            gesture
         })
         .flatten()
   });
   lease.end();
   gesture.map(|gesture| {
      match gesture {
         ui::Gesture::Reply => Gesture::Reply,
         ui::Gesture::Edit => Gesture::Edit,
      }
   })
}

#[derive(Clone)]
struct Trim {
   id:      u64,
   session: Weak<Session>,
   tag:     u32,
}

static TRIMS: Mutex<Vec<Trim>> = Mutex::new(Vec::new());

pub(crate) fn add_trim(id: u64, session: Weak<Session>, tag: u32) -> Result<(), ui::UiError> {
   let platform = crate::platform().ok_or(ui::UiError::NotOnThisPlatform)?;
   let mut trims = lock(&TRIMS);
   if trims.is_empty() {
      platform.trims(true).map_err(refusal)?;
   }
   trims.push(Trim { id, session, tag });
   drop(trims);
   Ok(())
}

pub(crate) fn remove_trim(id: u64) {
   let mut trims = lock(&TRIMS);
   trims.retain(|trim| trim.id != id);
   if trims.is_empty()
      && let Some(platform) = crate::platform()
   {
      let _ = platform.trims(false);
   }
}

#[must_use]
pub fn kept_rows(surface: Surface, message: &str) -> KeptRows {
   let trims = lock(&TRIMS).clone();
   let surface = match surface {
      Surface::Menu => ui::MessageSurface::Menu,
      Surface::HoverBar => ui::MessageSurface::HoverBar,
   };
   let lease = lease_of(message);
   let mut kept = KeptRows::default();
   for trim in trims {
      let Some(session) = trim.session.upgrade() else {
         continue;
      };
      let root = lease.root();
      let answer = session.blocking(async |accessor, exports| {
         let Some(handler) = exports.menu.as_ref() else {
            return Ok(ui::KeptRows::All);
         };
         let message = accessor.with(|mut access| access.get().table.push(root))?;
         let borrowed = Resource::new_borrow(message.rep());
         let rows = handler
            .call_message_rows(accessor, trim.tag, surface, borrowed)
            .await;
         accessor.with(|mut access| access.get().table.delete(message))?;
         rows
      });
      match answer {
         Some(ui::KeptRows::Only(rows)) => {
            kept.only = Some(match kept.only {
               Some(only) => only.into_iter().filter(|row| rows.contains(row)).collect(),
               None => rows,
            });
         },
         Some(ui::KeptRows::Without(rows)) => kept.without.extend(rows),
         Some(ui::KeptRows::All) | None => {},
      }
   }
   lease.end();
   kept
}

#[must_use]
pub fn channel_visible(id: u64, channel: u64) -> bool {
   let Some((session, tag)) = registered(id) else {
      return false;
   };
   session
      .blocking(async |accessor, exports| {
         let Some(handler) = exports.menu.as_ref() else {
            return Ok(false);
         };
         handler
            .call_channel_action_visible(accessor, tag, channel)
            .await
      })
      .unwrap_or(false)
}

pub fn channel_press(id: u64, channel: u64) {
   let Some((session, tag)) = registered(id) else {
      return;
   };
   session.run(Box::new(move |accessor, instance| {
      Box::pin(async move {
         let Some(handler) = instance.menu.as_ref() else {
            return Ok(());
         };
         handler.call_on_channel_action(accessor, tag, channel).await
      })
   }));
}

const fn accepts_modifier(required: Option<ui::TapModifier>, held: Option<TapModifiers>) -> bool {
   match (required, held) {
      (Some(ui::TapModifier::Ctrl), Some(held)) => held.ctrl,
      (Some(ui::TapModifier::Shift), Some(held)) => held.shift,
      _ => true,
   }
}

fn lease_of(message: &str) -> Lease {
   let parsed = serde_json::from_str::<Json>(message).unwrap_or(Json::Null);
   Lease::new(&Doc::shared(parsed), false)
}

#[must_use]
pub fn visible(id: u64, message: &str) -> bool {
   let Some((session, tag)) = registered(id) else {
      return false;
   };
   let lease = lease_of(message);
   let root = lease.root();
   let shown = session.blocking(async |accessor, exports| {
      let Some(handler) = exports.ui.as_ref() else {
         return Ok(false);
      };
      let message = accessor.with(|mut access| access.get().table.push(root))?;
      let borrowed = Resource::new_borrow(message.rep());
      let shown = handler.call_action_visible(accessor, tag, borrowed).await;
      accessor.with(|mut access| access.get().table.delete(message))?;
      shown
   });
   lease.end();
   shown.unwrap_or(false)
}

pub fn press(id: u64, child: Option<u32>, message: &str) {
   let Some((session, tag)) = registered(id) else {
      return;
   };
   let lease = lease_of(message);
   session.run(Box::new(move |accessor, instance| {
      Box::pin(async move {
         let Some(handler) = instance.ui.as_ref() else {
            return Ok(());
         };
         let root = lease.root();
         let message = accessor.with(|mut access| access.get().table.push(root))?;
         let borrowed = Resource::new_borrow(message.rep());
         let pressed = handler
            .call_on_message_action(accessor, tag, child, borrowed)
            .await;
         accessor.with(|mut access| access.get().table.delete(message))?;
         lease.end();
         pressed
      })
   }));
}

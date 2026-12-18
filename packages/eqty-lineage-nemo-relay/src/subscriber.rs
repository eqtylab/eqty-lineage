//! The event subscriber.
//!
//! `ssi` turns on serde_json's `arbitrary_precision` for this whole cdylib, and under it `from_str`
//! cannot decode an `f64` behind `#[serde(flatten)]`, which every streamed LLM scope end carries.
//! The SDK decodes with `from_value`, which can; [`decode_event`] does the same for the tests.
//! An event the SDK cannot decode never reaches the handler.

use std::panic::{AssertUnwindSafe, catch_unwind};

use nemo_relay_plugin::{Event, PluginContext, Result};

/// What the handler is given for one event.
pub enum Delivery<'a> {
    Event(&'a Event),
    /// Handling panicked and the panic was contained.
    Panicked(Option<&'a Event>),
}

pub type Handler = Box<dyn Fn(Delivery<'_>) + Send + Sync>;

/// Decode one event as the SDK does: parse to a value first, then decode that.
pub fn decode_event(json: &str) -> Option<Event> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    serde_json::from_value(value).ok()
}

/// Register `handler` for every event. Dropping the registration drops the handler, which is
/// what flushes the mailbox when Relay closes the component.
pub fn register(ctx: &mut PluginContext<'_>, name: &str, handler: Handler) -> Result<()> {
    ctx.register_subscriber(name, move |event| {
        let handled = catch_unwind(AssertUnwindSafe(|| handler(Delivery::Event(event))));
        if handled.is_err() {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                handler(Delivery::Panicked(Some(event)))
            }));
        }
    })
}

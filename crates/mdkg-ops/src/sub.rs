//! A stream operation's subscription, in the shapes every interface
//! shares: what `next` gives ([`Item`]), what stops it from another thread
//! ([`Stopper`]), and its JSON form ([`Feed`]), which the registry's
//! [`crate::StreamHandler`] returns. The library builds the typed form,
//! `mdkg_api::sub::Subscription`, and the JSON form from it.

use std::sync::Arc;
use std::time::Instant;

use mdkg_format::Diagnostic;

use crate::Report;
use crate::wire::Event;

/// What a subscription's `next` gives.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Item<E> {
    /// The next event after the subscription's cursor.
    Event(E),
    /// Nothing new by the caller's deadline.
    Idle,
}

/// Stops one subscription from any thread: its `next` then returns `None`
/// at once, and every `next` after.
#[derive(Clone)]
pub struct Stopper(Arc<dyn Fn() + Send + Sync>);

impl Stopper {
    /// A stopper that runs `stop`.
    pub fn new(stop: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Arc::new(stop))
    }

    /// Stops the subscription.
    pub fn stop(&self) {
        (self.0)()
    }
}

impl std::fmt::Debug for Stopper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Stopper(..)")
    }
}

/// What opening a stream operation gives: its subscription in its JSON
/// form, or the refusal, with the JSON data a refusal may carry (where a
/// turn's output went, the earliest position still held).
pub type Opened = Result<Box<dyn Feed>, Report>;

/// A subscription in its JSON form: each event as its cursor and its JSON
/// text, the `id` and `data` SSE prints for it.
pub trait Feed: Send {
    /// The next event, blocking until one comes or `until`; `None` once
    /// stopped. An error ends the subscription.
    fn next(&mut self, until: Instant) -> Result<Option<Item<Event>>, Report<()>>;
    /// Where the subscription resumes: just after the last event `next`
    /// gave, or the cursor it was opened at; `None` for the start.
    fn cursor(&self) -> Option<&str>;
    /// What stops it from another thread.
    fn stopper(&self) -> Stopper;
    /// What it has to report since the last call (how it waits), each
    /// once.
    fn take_notes(&mut self) -> Vec<Diagnostic>;
}

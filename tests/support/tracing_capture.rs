//! A minimal `tracing` subscriber that counts events whose formatted message
//! contains a needle: a test that asserts a warning is emitted through
//! `tracing` installs it as the thread default for the call under test.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Counts the `tracing` events whose message contains `needle`.
pub struct WarningCapture {
    needle: String,
    count: AtomicUsize,
}

impl WarningCapture {
    /// A capture watching for `needle`, wrapped for
    /// [`tracing::subscriber::set_default`].
    #[must_use]
    pub fn new(needle: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            needle: needle.into(),
            count: AtomicUsize::new(0),
        })
    }

    /// The number of matching events seen so far.
    #[must_use]
    pub fn count(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }
}

struct MessageVisitor(String);

impl tracing::field::Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl tracing::Subscriber for WarningCapture {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        if visitor.0.contains(&self.needle) {
            self.count.fetch_add(1, Ordering::SeqCst);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
    fn clone_span(&self, id: &tracing::span::Id) -> tracing::span::Id {
        id.clone()
    }
}

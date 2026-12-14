//! A minimal `tracing` subscriber that counts events whose formatted message
//! contains a needle: a test that asserts a warning is emitted through
//! `tracing` installs it as the thread default via [`WarningCapture::install`].

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

/// Counts the `tracing` events whose message contains `needle`.
pub struct WarningCapture {
    needle: String,
    count: AtomicUsize,
}

impl WarningCapture {
    /// A capture watching for `needle`, wrapped for [`Self::install`].
    #[must_use]
    pub fn new(needle: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            needle: needle.into(),
            count: AtomicUsize::new(0),
        })
    }

    /// Install this capture as the current thread's default `tracing`
    /// subscriber and rebuild the process-global callsite interest cache.
    ///
    /// Keeps a process-wide no-op anchor `Dispatch` alive so `tracing-core`
    /// leaves its single-dispatcher fast path and checks all active
    /// dispatchers even when another thread hits an unregistered callsite
    /// without a subscriber installed.
    #[must_use]
    pub fn install(self: &Arc<Self>) -> tracing::subscriber::DefaultGuard {
        static ANCHOR: OnceLock<tracing::Dispatch> = OnceLock::new();
        let _ = ANCHOR
            .get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));
        let guard = tracing::subscriber::set_default(Arc::clone(self));
        tracing::callsite::rebuild_interest_cache();
        guard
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

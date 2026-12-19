//! A minimal `tracing` subscriber that counts events whose formatted message
//! contains a needle and records their structured fields: a test that asserts
//! a warning is emitted through `tracing` installs it as the thread default via
//! [`WarningCapture::install`].

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// A typed value recorded on a captured `tracing` event field.
#[allow(dead_code)] // Shared `#[path]` test support; not every test binary inspects fields.
#[derive(Clone, Debug, PartialEq)]
pub enum CapturedFieldValue {
    U64(u64),
    I64(i64),
    F64(f64),
    Bool(bool),
    Text(String),
}

/// One matching `tracing` event captured by [`WarningCapture`], with its
/// formatted message and every structured field recorded on the event.
#[allow(dead_code)] // Shared `#[path]` test support; not every test binary inspects fields.
#[derive(Clone, Debug, PartialEq)]
pub struct CapturedEvent {
    pub message: String,
    pub fields: BTreeMap<String, CapturedFieldValue>,
}

/// Counts the `tracing` events whose message contains `needle` and retains
/// matching events with their structured fields for inspection.
pub struct WarningCapture {
    needle: String,
    count: AtomicUsize,
    events: Mutex<Vec<CapturedEvent>>,
}

impl WarningCapture {
    /// A capture watching for `needle`, wrapped for [`Self::install`].
    #[must_use]
    pub fn new(needle: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            needle: needle.into(),
            count: AtomicUsize::new(0),
            events: Mutex::new(Vec::new()),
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

    /// Snapshot of every matching event seen so far, in emission order.
    #[allow(dead_code)] // Shared `#[path]` test support; not every test binary inspects fields.
    #[must_use]
    pub fn events(&self) -> Vec<CapturedEvent> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

struct EventVisitor {
    message: String,
    fields: BTreeMap<String, CapturedFieldValue>,
}

impl tracing::field::Visit for EventVisitor {
    fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
        self.fields
            .insert(field.name().to_string(), CapturedFieldValue::F64(value));
    }

    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        self.fields
            .insert(field.name().to_string(), CapturedFieldValue::I64(value));
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.fields
            .insert(field.name().to_string(), CapturedFieldValue::U64(value));
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        self.fields
            .insert(field.name().to_string(), CapturedFieldValue::Bool(value));
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.fields.insert(
                field.name().to_string(),
                CapturedFieldValue::Text(value.to_string()),
            );
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let formatted = format!("{value:?}");
        if field.name() == "message" {
            self.message = formatted;
        } else {
            self.fields.insert(
                field.name().to_string(),
                CapturedFieldValue::Text(formatted),
            );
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
        let mut visitor = EventVisitor {
            message: String::new(),
            fields: BTreeMap::new(),
        };
        event.record(&mut visitor);
        if visitor.message.contains(&self.needle) {
            self.count.fetch_add(1, Ordering::SeqCst);
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(CapturedEvent {
                    message: visitor.message,
                    fields: visitor.fields,
                });
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
    fn clone_span(&self, id: &tracing::span::Id) -> tracing::span::Id {
        id.clone()
    }
}

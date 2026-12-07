//! Test-only tracing-capture helpers shared by the crate's test modules.

use std::io::Write as IoWrite;
use std::sync::{Arc, Mutex};

use tracing_subscriber::fmt::MakeWriter;

/// A tracing writer capturing formatted events into a shared buffer, so a
/// test can assert on the events a resolver emits.
#[derive(Clone, Default)]
struct LogBuf(Arc<Mutex<Vec<u8>>>);

impl<'a> MakeWriter<'a> for LogBuf {
    type Writer = LogBufGuard;

    fn make_writer(&'a self) -> Self::Writer {
        LogBufGuard(self.0.clone())
    }
}

struct LogBufGuard(Arc<Mutex<Vec<u8>>>);

impl IoWrite for LogBufGuard {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log buffer mutex").write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.lock().expect("log buffer mutex").flush()
    }
}

/// Run `f` under a capturing subscriber at `level` and return the log text.
fn captured_logs(level: tracing::Level, f: impl FnOnce()) -> String {
    let buf = LogBuf::default();
    let subscriber = tracing_subscriber::fmt::Subscriber::builder()
        .with_max_level(level)
        .with_ansi(false)
        .with_writer(buf.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, f);
    let captured = buf.0.lock().expect("log buffer mutex").clone();
    String::from_utf8(captured).expect("log buffer is utf8")
}

/// Run `f` under a WARN-level capturing subscriber and return the captured
/// log text.
pub(crate) fn captured_warnings(f: impl FnOnce()) -> String {
    captured_logs(tracing::Level::WARN, f)
}

/// Run `f` under a DEBUG-level capturing subscriber and return the captured
/// log text.
pub(crate) fn captured_debug(f: impl FnOnce()) -> String {
    captured_logs(tracing::Level::DEBUG, f)
}

//! Bounded in-memory log history exposed to the authenticated admin panel.

use std::collections::VecDeque;
use std::fmt::{self, Write as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer};

const MAX_EVENTS: usize = 200;
const MAX_TARGET_BYTES: usize = 256;
const MAX_MESSAGE_BYTES: usize = 2048;

/// A tracing layer that shares bounded log history with the admin UI.
#[derive(Clone, Debug, Default)]
pub struct AdminLogs {
    enabled: Arc<AtomicBool>,
    entries: Arc<Mutex<VecDeque<AdminLogEntry>>>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct AdminLogEntry {
    pub(crate) timestamp_ms: u64,
    pub(crate) level: &'static str,
    pub(crate) target: &'static str,
    pub(crate) message: String,
}

impl AdminLogs {
    /// Enables or disables log capture without clearing the process-local history.
    pub(crate) fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
    }

    pub(crate) fn snapshot(&self) -> Vec<AdminLogEntry> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }
}

impl<S: Subscriber> Layer<S> for AdminLogs {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        if !self.enabled.load(Ordering::Acquire) {
            return;
        }
        let metadata = event.metadata();
        let mut visitor = EventVisitor::default();
        event.record(&mut visitor);
        let message = if visitor.message.0.is_empty() {
            visitor.fields.0
        } else {
            visitor.message.0
        };
        let entry = AdminLogEntry {
            timestamp_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX),
            level: metadata.level().as_str(),
            target: prefix(metadata.target(), MAX_TARGET_BYTES),
            message,
        };
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if entries.len() == MAX_EVENTS {
            entries.pop_front();
        }
        entries.push_back(entry);
    }
}

#[derive(Default)]
struct EventVisitor {
    message: BoundedText,
    fields: BoundedText,
}

impl Visit for EventVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        let _ = self.text_for(field).write_str(value);
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let _ = write!(self.text_for(field), "{value:?}");
    }
}

impl EventVisitor {
    fn text_for(&mut self, field: &Field) -> &mut BoundedText {
        if field.name() == "message" {
            &mut self.message
        } else {
            if !self.fields.0.is_empty() {
                let _ = self.fields.write_char(' ');
            }
            let _ = write!(self.fields, "{}=", field.name());
            &mut self.fields
        }
    }
}

#[derive(Default)]
struct BoundedText(String);

impl fmt::Write for BoundedText {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let clipped = prefix(text, MAX_MESSAGE_BYTES - self.0.len());
        self.0.push_str(clipped);
        if clipped.len() == text.len() {
            Ok(())
        } else {
            Err(fmt::Error)
        }
    }
}

fn prefix(value: &str, max_bytes: usize) -> &str {
    let mut end = value.len().min(max_bytes);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use notify_debouncer_mini::{new_debouncer, DebouncedEventKind};

/// Owns the debouncer; dropping it shuts down the watcher thread.
#[allow(dead_code)]
pub struct WatchHandle(notify_debouncer_mini::Debouncer<notify::RecommendedWatcher>);

pub fn setup_watcher() -> Option<(WatchHandle, Receiver<()>)> {
    let (tx, rx) = mpsc::channel();

    let mut debouncer = new_debouncer(
        Duration::from_millis(500),
        move |res: Result<Vec<notify_debouncer_mini::DebouncedEvent>, notify::Error>| {
            if let Ok(events) = res {
                if events
                    .iter()
                    .any(|event| event.kind == DebouncedEventKind::Any)
                {
                    let _ = tx.send(());
                }
            }
        },
    )
    .ok()?;

    debouncer
        .watcher()
        .watch(Path::new("."), notify::RecursiveMode::Recursive)
        .ok()?;

    Some((WatchHandle(debouncer), rx))
}

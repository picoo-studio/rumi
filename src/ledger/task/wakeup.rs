use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use tokio::sync::watch;

struct Entry {
    sender: watch::Sender<()>,
    waiters: usize,
}

type Registry = HashMap<PathBuf, HashMap<String, Entry>>;
static WAITERS: OnceLock<Mutex<Registry>> = OnceLock::new();

pub(crate) struct TaskChanges {
    data: PathBuf,
    id: String,
    receiver: watch::Receiver<()>,
}

impl TaskChanges {
    pub(crate) fn subscribe(data: &Path, id: &str) -> Self {
        let mut registry = WAITERS.get_or_init(Mutex::default).lock().unwrap();
        let entry = registry
            .entry(data.to_owned())
            .or_default()
            .entry(id.to_owned())
            .or_insert_with(|| Entry {
                sender: watch::Sender::new(()),
                waiters: 0,
            });
        entry.waiters += 1;
        Self {
            data: data.to_owned(),
            id: id.to_owned(),
            receiver: entry.sender.subscribe(),
        }
    }

    pub(crate) async fn changed(&mut self) {
        self.receiver
            .changed()
            .await
            .expect("task watcher retains its sender");
    }
}

impl Drop for TaskChanges {
    fn drop(&mut self) {
        let mut registry = WAITERS.get().unwrap().lock().unwrap();
        let tasks = registry.get_mut(&self.data).unwrap();
        let entry = tasks.get_mut(&self.id).unwrap();
        entry.waiters -= 1;
        if entry.waiters == 0 {
            tasks.remove(&self.id);
        }
        if tasks.is_empty() {
            registry.remove(&self.data);
        }
    }
}

pub(super) fn wake(data: &Path, id: &str) {
    let Some(registry) = WAITERS.get() else {
        return;
    };
    let registry = registry.lock().unwrap();
    if let Some(entry) = registry.get(data).and_then(|tasks| tasks.get(id)) {
        entry.sender.send_replace(());
    }
}

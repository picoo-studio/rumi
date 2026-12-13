use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use tokio::sync::watch;

type Subscriptions = HashMap<PathBuf, watch::Sender<()>>;
static TASK_COMPLETED: OnceLock<Mutex<Subscriptions>> = OnceLock::new();

pub(crate) struct TaskCompleted {
    data: PathBuf,
    receiver: watch::Receiver<()>,
}

impl TaskCompleted {
    pub(crate) fn subscribe(data: &Path) -> Self {
        let mut subscriptions = TASK_COMPLETED
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let receiver = subscriptions
            .entry(data.to_owned())
            .or_insert_with(|| watch::channel(()).0)
            .subscribe();
        Self {
            data: data.to_owned(),
            receiver,
        }
    }

    pub(crate) async fn changed(&mut self) -> bool {
        self.receiver.changed().await.is_ok()
    }
}

impl Drop for TaskCompleted {
    fn drop(&mut self) {
        let Some(subscriptions) = TASK_COMPLETED.get() else {
            return;
        };
        let mut subscriptions = subscriptions
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if subscriptions
            .get(&self.data)
            .is_some_and(|sender| sender.receiver_count() == 1)
        {
            subscriptions.remove(&self.data);
        }
    }
}

pub(crate) fn task_completed(data: &Path) {
    let Some(subscriptions) = TASK_COMPLETED.get() else {
        return;
    };
    if let Some(sender) = subscriptions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(data)
    {
        sender.send_replace(());
    }
}

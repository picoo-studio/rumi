use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionDecision {
    Allow,
    Deny,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserDecision {
    Allow,
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub asker: String,
    pub session_key: String,
    pub tool_name: String,
}

type Callback = Arc<
    dyn Fn(Request) -> Pin<Box<dyn Future<Output = UserDecision> + Send + 'static>> + Send + Sync,
>;

#[derive(Clone)]
pub struct Runtime {
    cb: Callback,
}

impl Runtime {
    pub fn new<F, Fut>(cb: F) -> Self
    where
        F: Fn(Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = UserDecision> + Send + 'static,
    {
        Self {
            cb: Arc::new(move |request| Box::pin(cb(request))),
        }
    }

    pub async fn request(&self, request: Request) -> UserDecision {
        (self.cb)(request).await
    }
}

fn sessions() -> &'static Mutex<HashMap<String, HashMap<String, SessionDecision>>> {
    static STORE: OnceLock<Mutex<HashMap<String, HashMap<String, SessionDecision>>>> =
        OnceLock::new();
    STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn decision(session_key: &str, tool_name: &str) -> Option<SessionDecision> {
    sessions().lock().ok().and_then(|store| {
        store
            .get(session_key)
            .and_then(|tools| tools.get(tool_name).copied())
    })
}

pub fn remember(session_key: &str, tool_name: &str, decision: SessionDecision) {
    if let Ok(mut store) = sessions().lock() {
        store
            .entry(session_key.to_string())
            .or_default()
            .insert(tool_name.to_string(), decision);
    }
}

pub fn authorized_tools(session_key: &str) -> HashSet<String> {
    sessions()
        .lock()
        .ok()
        .and_then(|store| store.get(session_key).cloned())
        .map(|tools| {
            tools
                .into_iter()
                .filter_map(|(name, decision)| {
                    if decision == SessionDecision::Allow {
                        Some(name)
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn clear_session(session_key: &str) {
    if let Ok(mut store) = sessions().lock() {
        store.remove(session_key);
    }
}

#[cfg(test)]
pub fn clear_all() {
    if let Ok(mut store) = sessions().lock() {
        store.clear();
    }
}

pub fn parse_user_decision(text: &str) -> Option<UserDecision> {
    let value = text.trim().to_ascii_lowercase();
    if matches!(
        value.as_str(),
        "y" | "yes" | "ok" | "allow" | "agree" | "同意" | "允许" | "加载" | "好" | "可以"
    ) {
        return Some(UserDecision::Allow);
    }
    if matches!(
        value.as_str(),
        "n" | "no" | "deny" | "reject" | "不同意" | "拒绝" | "不许" | "不要" | "不"
    ) {
        return Some(UserDecision::Deny);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_user_decision_works() {
        assert_eq!(parse_user_decision("同意"), Some(UserDecision::Allow));
        assert_eq!(parse_user_decision("reject"), Some(UserDecision::Deny));
        assert_eq!(parse_user_decision("maybe"), None);
    }

    #[test]
    fn decisions_are_scoped_by_session() {
        clear_all();
        remember("room", "rumi_aide", SessionDecision::Allow);
        remember("dm-a", "rumi_aide", SessionDecision::Deny);
        assert_eq!(decision("room", "rumi_aide"), Some(SessionDecision::Allow));
        assert_eq!(decision("dm-a", "rumi_aide"), Some(SessionDecision::Deny));
        clear_session("room");
        assert_eq!(decision("room", "rumi_aide"), None);
        assert_eq!(decision("dm-a", "rumi_aide"), Some(SessionDecision::Deny));
    }
}

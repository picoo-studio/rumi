use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub const MAX_FRAME: usize = 1024 * 1024;
pub const RUMI: &str = "rumi";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Room,
    Dm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Thinking,
    Streaming,
    Replace,
    /// Legacy. The hub does not store or fan this out. Not a chat line.
    Note,
    /// Legacy. The hub does not fan this out. Not a minute beat and not a chat line.
    Pulse,
    Done,
    Error,
    /// 这版不认识的阶段。忽略，不断线。
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Line {
    pub from: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ClientMsg {
    Join {
        name: String,
        token: String,
        /// Joining means this client's copilot can be @'d.
        #[serde(default)]
        agent: bool,
        /// This process owns the one rumi workspace and can apply @rumi edits.
        #[serde(default)]
        editor: bool,
    },
    Say {
        text: String,
        ask: bool,
        /// Whose copilot answers in the room. Empty means the sender.
        #[serde(default)]
        runner: Option<String>,
    },
    Dm {
        to: String,
        text: String,
        ask: bool,
    },
    Prog {
        job_id: String,
        scope: Scope,
        asker: String,
        to: Option<String>,
        phase: Phase,
        text: String,
    },
    Rename {
        name: String,
    },
    /// Workspace owner grants or revokes who may trigger @rumi edits.
    Grant {
        name: String,
        on: bool,
    },
    /// This client owns a named agent. Each name is its own copilot process.
    /// Kept across disconnect. Removed only by `/agent -名字`.
    Mount {
        name: String,
        on: bool,
    },
    /// Editor speaking as rumi. `to` is the asker being answered or notified.
    Rumi {
        to: String,
        text: String,
    },
    /// Drop the current column. `to` empty means the room; otherwise that DM.
    Clear {
        #[serde(default)]
        to: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ServerMsg {
    Ok {
        name: String,
        peers: Vec<String>,
        /// Peers whose mounted copilot is reachable.
        #[serde(default)]
        agents: Vec<String>,
        room: Vec<Hist>,
        dm: Vec<Hist>,
        /// Mounts this client owns. Restored after reconnect.
        #[serde(default)]
        owned: Vec<String>,
    },
    Err {
        message: String,
    },
    Presence {
        peers: Vec<String>,
        #[serde(default)]
        agents: Vec<String>,
    },
    Name {
        name: String,
    },
    Sys {
        text: String,
        ts: u64,
    },
    Msg {
        id: String,
        scope: Scope,
        from: String,
        to: Option<String>,
        text: String,
        ts: u64,
    },
    Job {
        job_id: String,
        scope: Scope,
        asker: String,
        to: Option<String>,
        text: String,
        transcript: Vec<Line>,
        /// Asker may trigger a code change, only after the text parses as an edit.
        #[serde(default)]
        edit: bool,
        /// This job speaks as rumi, not as the workspace owner.
        #[serde(default)]
        rumi: bool,
        /// Voice to answer as. Empty means the receiving client.
        #[serde(default)]
        voice: String,
        /// Where the other rumi turn is, if this job is the second slot.
        #[serde(default)]
        prior: String,
    },
    Prog {
        job_id: String,
        scope: Scope,
        asker: String,
        runner: String,
        to: Option<String>,
        phase: Phase,
        text: String,
        ts: u64,
    },
    /// Current column is gone. Room: `a` and `b` empty. DM: the two names.
    Cleared {
        scope: Scope,
        a: String,
        b: String,
    },
}

/// History entries. Finished answers and progress notes are both stored as Prog.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Hist {
    Sys {
        text: String,
        ts: u64,
    },
    Msg {
        id: String,
        scope: Scope,
        from: String,
        to: Option<String>,
        text: String,
        ts: u64,
    },
    Prog {
        job_id: String,
        scope: Scope,
        asker: String,
        runner: String,
        to: Option<String>,
        phase: Phase,
        text: String,
        ts: u64,
    },
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn nid() -> String {
    static N: AtomicU64 = AtomicU64::new(1);
    format!("{:x}-{:x}", now_ms(), N.fetch_add(1, Ordering::Relaxed))
}

pub fn valid_name(name: &str) -> bool {
    let n = name.chars().count();
    name != RUMI && (1..=24).contains(&n) && !name.chars().any(|c| c.is_whitespace() || c == '/')
}

/// Runner text for `/stop`. Hub treats this as cancel, not a copilot failure.
pub const STOPPED: &str = "已停止";

pub fn hhmm(ts: u64) -> String {
    let secs = (ts / 1000) as i64;
    let mut tm = libc_tm::zero();
    let ptr = unsafe { libc_tm::localtime_r(&secs, &mut tm) };
    if ptr.is_null() {
        return "--:--".into();
    }
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

pub fn stamp() -> String {
    let secs = (now_ms() / 1000) as i64;
    let mut tm = libc_tm::zero();
    let ptr = unsafe { libc_tm::localtime_r(&secs, &mut tm) };
    if ptr.is_null() {
        return "--".into();
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

mod libc_tm {
    #[repr(C)]
    pub struct Tm {
        pub tm_sec: i32,
        pub tm_min: i32,
        pub tm_hour: i32,
        pub tm_mday: i32,
        pub tm_mon: i32,
        pub tm_year: i32,
        pub tm_wday: i32,
        pub tm_yday: i32,
        pub tm_isdst: i32,
        pub tm_gmtoff: i64,
        pub tm_zone: *const i8,
    }

    pub fn zero() -> Tm {
        Tm {
            tm_sec: 0,
            tm_min: 0,
            tm_hour: 0,
            tm_mday: 0,
            tm_mon: 0,
            tm_year: 0,
            tm_wday: 0,
            tm_yday: 0,
            tm_isdst: 0,
            tm_gmtoff: 0,
            tm_zone: std::ptr::null(),
        }
    }

    extern "C" {
        pub fn localtime_r(clock: *const i64, result: *mut Tm) -> *mut Tm;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_rules() {
        assert!(valid_name("永杰"));
        assert!(valid_name("a"));
        assert!(!valid_name(""));
        assert!(!valid_name("a b"));
        assert!(!valid_name("a/b"));
    }

    #[test]
    fn unknown_phase_is_other() {
        let phase: Phase = serde_json::from_str("\"nope\"").unwrap();
        assert_eq!(phase, Phase::Other);
        let msg: ClientMsg = serde_json::from_str(
            r#"{"t":"prog","job_id":"x","scope":"room","asker":"a","to":null,"phase":"nope","text":"x"}"#,
        )
        .unwrap();
        assert!(matches!(
            msg,
            ClientMsg::Prog {
                phase: Phase::Other,
                ..
            }
        ));
    }

    #[test]
    fn clock_is_local() {
        let s = hhmm(now_ms());
        assert_eq!(s.len(), 5);
        assert!(s.as_bytes()[2] == b':');
    }

    #[test]
    fn client_msg_json_shape() {
        let join = ClientMsg::Join {
            name: "ada".into(),
            token: "secret".into(),
            agent: false,
            editor: false,
        };
        assert_eq!(
            serde_json::to_string(&join).unwrap(),
            r#"{"t":"join","name":"ada","token":"secret","agent":false,"editor":false}"#
        );
        let say = ClientMsg::Say {
            text: "hi".into(),
            ask: true,
            runner: None,
        };
        assert_eq!(
            serde_json::to_string(&say).unwrap(),
            r#"{"t":"say","text":"hi","ask":true,"runner":null}"#
        );
        let say_to = ClientMsg::Say {
            text: "hi".into(),
            ask: true,
            runner: Some("mac".into()),
        };
        assert_eq!(
            serde_json::to_string(&say_to).unwrap(),
            r#"{"t":"say","text":"hi","ask":true,"runner":"mac"}"#
        );
        let dm = ClientMsg::Dm {
            to: "bob".into(),
            text: "psst".into(),
            ask: false,
        };
        assert_eq!(
            serde_json::to_string(&dm).unwrap(),
            r#"{"t":"dm","to":"bob","text":"psst","ask":false}"#
        );
        let prog = ServerMsg::Prog {
            job_id: "j".into(),
            scope: Scope::Room,
            asker: "pixel".into(),
            runner: "mac".into(),
            to: None,
            phase: Phase::Thinking,
            text: "正在想".into(),
            ts: 2,
        };
        assert_eq!(
            serde_json::to_string(&prog).unwrap(),
            r#"{"t":"prog","job_id":"j","scope":"room","asker":"pixel","runner":"mac","to":null,"phase":"thinking","text":"正在想","ts":2}"#
        );
    }
}

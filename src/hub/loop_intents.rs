use std::{fs, io, path::Path};

use rumi_core::protocol::LoopIntent;
use serde::{Deserialize, Serialize};

use super::{Inner, ServerMsg};

const MAX_ACTIVE: usize = 40;

#[derive(Default, Deserialize, Serialize)]
struct Intents {
    pending: Vec<LoopIntent>,
    active: Vec<ActiveIntent>,
    rejected: Vec<LoopIntent>,
}

#[derive(Deserialize, Serialize)]
struct ActiveIntent {
    item: LoopIntent,
    approved_ms: u64,
}

impl Intents {
    fn directory(data: &Path) -> std::path::PathBuf {
        crate::mulling::storage_dir(data).join("loop-intents")
    }

    fn path(data: &Path, owner: &str) -> std::path::PathBuf {
        Self::directory(data).join(format!("{}.json", crate::sha256_hex(owner.as_bytes())))
    }

    fn load(data: &Path, owner: &str) -> Result<Self, String> {
        match fs::read(Self::path(data, owner)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| error.to_string()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error.to_string()),
        }
    }

    fn save(&self, data: &Path, owner: &str) -> Result<(), String> {
        let path = Self::path(data, owner);
        fs::create_dir_all(Self::directory(data)).map_err(|error| error.to_string())?;
        let tmp = path.with_extension("tmp");
        let bytes = serde_json::to_vec(self).map_err(|error| error.to_string())?;
        fs::write(&tmp, bytes)
            .and_then(|_| fs::rename(&tmp, &path))
            .map_err(|error| error.to_string())
    }

    fn review(&mut self, id: &str, approve: bool) -> Result<(), String> {
        let index = self
            .pending
            .iter()
            .position(|item| item.id == id)
            .ok_or("这项 Loop 意图已处理或不存在")?;
        if approve && self.active.len() >= MAX_ACTIVE {
            return Err("已启用的 Loop 意图达到上限".into());
        }
        let item = self.pending.remove(index);
        if approve {
            self.active.push(ActiveIntent {
                item,
                approved_ms: rumi_core::protocol::now_ms(),
            });
        } else {
            self.rejected.push(item);
        }
        Ok(())
    }
}

impl Inner {
    pub(super) fn send_loop_intents(&mut self, seat: &str, owner: &str) {
        self.send_to(
            seat,
            &ServerMsg::LoopIntents {
                result: Intents::load(&self.data, owner).map(|intents| intents.pending),
            },
        );
    }

    pub(super) fn review_loop_intent(&mut self, seat: &str, owner: &str, id: &str, approve: bool) {
        let result = (|| {
            let mut intents = Intents::load(&self.data, owner)?;
            intents.review(id, approve)?;
            intents.save(&self.data, owner)?;
            Ok::<_, String>(intents.pending)
        })();
        if let Ok(pending) = &result {
            self.publish_loop_intents(owner, pending);
        }
        self.send_to(
            seat,
            &ServerMsg::LoopIntentReviewed {
                id: id.into(),
                result,
            },
        );
    }

    fn publish_loop_intents(&mut self, owner: &str, pending: &[LoopIntent]) {
        let seats: Vec<_> = self
            .loop_subscribers
            .iter()
            .filter(|seat| self.person_of(seat) == owner)
            .cloned()
            .collect();
        let msg = ServerMsg::LoopIntents {
            result: Ok(pending.to_vec()),
        };
        for seat in seats {
            self.send_to(&seat, &msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_loop_intents_stay_at_the_same_disk_path() {
        let data =
            std::env::temp_dir().join(format!("rumi-mull-storage-{}", rumi_core::protocol::nid()));
        let dir = data.join("ruminations/loop-intents");
        let owner = "owner";
        let path = dir.join(format!("{}.json", crate::sha256_hex(owner.as_bytes())));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            &path,
            br#"{"pending":[{"id":"proposal","title":"Check","trigger":"When stuck","goal":"Check status","source_id":"first","evidence":"Feedback"}],"active":[],"rejected":[]}"#,
        )
        .unwrap();

        let mut intents = Intents::load(&data, owner).unwrap();
        intents.review("proposal", true).unwrap();
        intents.save(&data, owner).unwrap();

        let saved: Intents = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert!(saved.pending.is_empty());
        assert_eq!(saved.active[0].item.id, "proposal");
        fs::remove_dir_all(data).unwrap();
    }
}

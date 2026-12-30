use std::{collections::VecDeque, sync::Mutex};

use brender_core::models::StoredObject;

const MAX_RECENT_PICTURES: usize = 32;

type CacheEntry = ((String, String), Vec<u8>);

pub struct RecentPictures {
    entries: Mutex<VecDeque<CacheEntry>>,
}

impl Default for RecentPictures {
    fn default() -> Self {
        Self {
            entries: Mutex::new(VecDeque::with_capacity(MAX_RECENT_PICTURES)),
        }
    }
}

impl RecentPictures {
    pub fn put(&self, stored: &StoredObject, data: Vec<u8>) {
        let Ok(mut entries) = self.entries.lock() else {
            return;
        };
        let key = (stored.key.clone(), stored.generation.clone());
        if let Some(pos) = entries.iter().position(|(k, _)| *k == key) {
            entries.remove(pos);
        }
        entries.push_back((key, data));
        while entries.len() > MAX_RECENT_PICTURES {
            entries.pop_front();
        }
    }

    #[must_use]
    pub fn get(&self, stored: &StoredObject) -> Option<Vec<u8>> {
        let entries = self.entries.lock().ok()?;
        entries
            .iter()
            .find(|((key, gen_id), _)| key == &stored.key && gen_id == &stored.generation)
            .map(|(_, data)| data.clone())
    }
}

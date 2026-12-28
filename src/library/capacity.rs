use std::{collections::HashMap, sync::Arc, time::Instant};

use anyhow::{Result, ensure};

use super::{ACTIVE_LIMIT, Active, CapacityError, Entry, Library, METADATA_LIMIT};
use crate::{config::MIB, metainfo::Metadata};

const MAX_ACTIVE_META: usize = if crate::ROUTER_LITE { 2 } else { 64 } * MIB as usize;

struct Candidate<'a> {
    active: &'a Active,
    since: Instant,
    saved: bool,
}

/// Called with the entries write lock held through selection and removal.
/// The default library scan may close only saved, reopenable torrents.
fn idle_entries(items: &HashMap<String, Entry>, fifo: bool) -> Vec<Candidate<'_>> {
    let mut idle = Vec::new();
    for entry in items.values() {
        let Some(active) = &entry.active else {
            continue;
        };
        if !fifo && !entry.saved {
            continue;
        }
        // A pending magnet has one background resolver. It can be cancelled
        // under a user limit, but a caller waiting for it owns another Arc.
        let resolving = fifo && active.metadata.get().is_none() && !active.cancel.is_cancelled();
        if Arc::strong_count(active) != 1 + usize::from(resolving)
            || !active.idle()
            || active.metadata_in_use()
        {
            continue;
        }
        idle.push(Candidate {
            active,
            since: if fifo {
                active.activated
            } else {
                *active.touched.lock()
            },
            saved: entry.saved,
        });
    }
    idle.sort_unstable_by_key(|item| item.since);
    idle
}

fn detach(items: &mut HashMap<String, Entry>, hashes: Vec<String>) -> Vec<Arc<Active>> {
    let mut closing = Vec::new();
    for hash in hashes {
        if let Some(entry) = items.get_mut(&hash) {
            closing.extend(entry.deactivate());
            if !entry.saved {
                items.remove(&hash);
            }
        }
    }
    closing
}

impl Library {
    /// Called under the edit lock, both when activating and when a magnet
    /// supplies its metadata. Updating an existing slot needs no new slot.
    pub(super) async fn reserve_capacity(
        &self,
        hash: &str,
        addition: Option<&Metadata>,
    ) -> Result<()> {
        let settings = self.settings();
        let mut total = addition.map_or(0, Metadata::memory_bytes);
        let mut count = 0_usize;
        let mut existing = false;
        for entry in self.entries.read().values() {
            if let Some(active) = &entry.active {
                count += 1;
                if active.hash == hash {
                    existing = true;
                } else {
                    total += active.metadata_bytes();
                }
            }
        }
        let mut excess = if existing {
            0
        } else {
            (count + 1).saturating_sub(settings.active_torrent_limit())
        };
        if excess == 0 && total <= MAX_ACTIVE_META {
            return Ok(());
        }

        let closing = {
            let mut items = self.entries.write();
            let mut selected = Vec::new();
            for candidate in idle_entries(&items, settings.max_active_torrents != 0) {
                // Only an explicit slot limit may remove temporary entries.
                if candidate.active.hash == hash || (excess == 0 && !candidate.saved) {
                    continue;
                }
                if total > MAX_ACTIVE_META {
                    let bytes = candidate.active.metadata_bytes();
                    if excess == 0 && bytes == 0 {
                        continue;
                    }
                    total -= bytes;
                }
                excess = excess.saturating_sub(1);
                selected.push(candidate.active.hash.clone());
                if excess == 0 && total <= MAX_ACTIVE_META {
                    break;
                }
            }
            // Check both budgets before detaching anything.
            ensure!(excess == 0, CapacityError(ACTIVE_LIMIT));
            ensure!(total <= MAX_ACTIVE_META, CapacityError(METADATA_LIMIT));
            detach(&mut items, selected)
        };
        self.changed();
        for active in closing {
            active.close().await;
        }
        Ok(())
    }

    /// Apply a smaller limit immediately. Idle cleanup retries any slots
    /// that are still in use by readers or playback links.
    pub(super) fn trim_active(&self, limit: usize) -> Vec<Arc<Active>> {
        if limit == 0 {
            return Vec::new();
        }
        let mut items = self.entries.write();
        let count = items
            .values()
            .filter(|entry| entry.active.is_some())
            .count();
        if count <= limit {
            return Vec::new();
        }
        let selected = idle_entries(&items, true)
            .into_iter()
            .take(count - limit)
            .map(|item| item.active.hash.clone())
            .collect();
        detach(&mut items, selected)
    }
}

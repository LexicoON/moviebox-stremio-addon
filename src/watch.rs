//! Watch state inferred from Nuvio tracking events (`player` + `library` resources).
//! Used for smarter cache cleanup (purge finished content, keep anything still pending)
//! and to report concurrency (family profiles share the addon; requests carry no profile id).

use dashmap::DashMap;
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Number of playback sessions currently open (start/pause without stop).
pub static ACTIVE_PLAYERS: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Debug, Default)]
pub struct Progress {
    pub pos_ms: u64,
    pub dur_ms: u64,
    pub updated_at: u64,
    pub playing: bool,
    pub prewarmed: bool,
}

#[derive(Clone, Debug, Default)]
pub struct TitleState {
    pub in_library: bool,
    pub updated_at: u64,
    pub watched_title: bool,
    pub watched_videos: HashSet<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PurgeScope {
    /// Remove the cache of this exact video id (movie id or episode id).
    Video,
    /// Remove every cached episode/bundle of the series.
    Series,
}

#[derive(Default)]
pub struct WatchTracker {
    pub progress: DashMap<String, Progress>,
    pub titles: DashMap<String, TitleState>,
    /// video id -> (media type, last event unix)
    pub active: DashMap<String, (String, u64)>,
    /// last prewarm request per episode to avoid duplicate work
    prewarm_done: DashMap<String, u64>,
}

impl WatchTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Title id of a video id: series `tt123:1:2` -> `tt123`; movies stay as-is.
    pub fn title_of(media_type: &str, id: &str) -> String {
        if media_type == "series" {
            id.split(':').next().unwrap_or(id).to_string()
        } else {
            id.to_string()
        }
    }

    pub fn on_player(&self, media_type: &str, id: &str, action: &str, cur_ms: u64, dur_ms: u64, now: u64) {
        {
            let mut p = self.progress.entry(id.to_string()).or_default();
            if dur_ms > 0 {
                p.dur_ms = dur_ms;
            }
            if cur_ms > 0 || action == "stop" {
                p.pos_ms = cur_ms;
            }
            p.updated_at = now;
            match action {
                "start" => p.playing = true,
                "pause" => p.playing = false,
                "stop" => p.playing = false,
                _ => {}
            }
        }
        match action {
            "start" | "pause" => {
                self.active.insert(id.to_string(), (media_type.to_string(), now));
            }
            "stop" => {
                self.active.remove(id);
            }
            _ => {}
        }
        ACTIVE_PLAYERS.store(self.active.len(), Ordering::Relaxed);
    }

    pub fn take_prewarm_slot(&self, id: &str, now: u64) -> bool {
        if self.prewarm_done.contains_key(id) {
            return false;
        }
        self.prewarm_done.insert(id.to_string(), now);
        true
    }

    pub fn on_library(&self, media_type: &str, id: &str, action: &str, video_ids: &[String], now: u64) {
        let title = Self::title_of(media_type, id);
        let mut t = self.titles.entry(title).or_default();
        t.updated_at = now;
        match action {
            "libraryAdd" => t.in_library = true,
            "libraryRemove" => t.in_library = false,
            "watched" => {
                if video_ids.is_empty() {
                    t.watched_title = true;
                } else {
                    for v in video_ids {
                        t.watched_videos.insert(v.clone());
                    }
                }
            }
            "unwatched" => {
                if video_ids.is_empty() {
                    t.watched_title = false;
                } else {
                    for v in video_ids {
                        t.watched_videos.remove(v);
                    }
                }
            }
            _ => {}
        }
    }

    /// True if the title is saved in someone's library or has an unfinished episode/movie
    /// (2%..90%) touched in the last 30 days. Then its cache keeps the standard TTL.
    pub fn has_pending_for_title(&self, title_id: &str, now: u64) -> bool {
        if let Some(t) = self.titles.get(title_id) {
            if t.in_library {
                return true;
            }
        }
        let prefix = format!("{title_id}:");
        let cutoff = now.saturating_sub(30 * 86_400);
        for e in self.progress.iter() {
            let id = e.key();
            if !(id == title_id || id.starts_with(&prefix)) {
                continue;
            }
            let p = e.value();
            if p.updated_at < cutoff || p.dur_ms == 0 {
                continue;
            }
            let ratio = p.pos_ms as f64 / p.dur_ms as f64;
            if ratio > 0.02 && ratio < 0.9 {
                return true;
            }
        }
        false
    }

    fn is_completed(&self, video_id: &str) -> bool {
        self.progress
            .get(video_id)
            .map(|p| p.dur_ms > 0 && p.pos_ms.saturating_mul(10) >= p.dur_ms.saturating_mul(9))
            .unwrap_or(false)
    }

    /// Decide whether the cache of `video_id` (or its whole series) can be dropped now.
    /// Nothing is purged while someone is watching it, while the title is in a library, or
    /// while there is any pending progress anywhere in the title.
    pub fn decide_purge(&self, media_type: &str, video_id: &str, ctx: &str, now: u64) -> Option<PurgeScope> {
        if self.active.contains_key(video_id) {
            return None;
        }
        let title = Self::title_of(media_type, video_id);
        if self.has_pending_for_title(&title, now) {
            return None;
        }
        let t = self.titles.get(&title).map(|x| x.clone()).unwrap_or_default();
        if media_type == "movie" {
            let finished = self.is_completed(video_id)
                || t.watched_title
                || ctx == "watched"
                || ctx == "libraryRemove";
            return finished.then_some(PurgeScope::Video);
        }
        // series
        if ctx == "libraryRemove" {
            return Some(PurgeScope::Series);
        }
        if ctx == "watched" && !video_id.contains(':') {
            return Some(PurgeScope::Series);
        }
        let finished = self.is_completed(video_id) || t.watched_videos.contains(video_id);
        finished.then_some(PurgeScope::Video)
    }

    pub fn active_count(&self) -> usize {
        self.active.len()
    }

    /// Snapshot used by /health.
    pub fn snapshot(&self) -> serde_json::Value {
        let watching: Vec<serde_json::Value> = self
            .active
            .iter()
            .map(|e| {
                let (video_id, (media_type, ts)) = (e.key().clone(), e.value().clone());
                let p = self.progress.get(&video_id);
                serde_json::json!({
                    "id": video_id,
                    "type": media_type,
                    "since": ts,
                    "positionMs": p.as_ref().map(|x| x.pos_ms).unwrap_or(0),
                    "durationMs": p.as_ref().map(|x| x.dur_ms).unwrap_or(0),
                })
            })
            .collect();
        serde_json::json!({
            "activePlayers": self.active.len(),
            "watching": watching,
            "trackedVideos": self.progress.len(),
            "trackedTitles": self.titles.len(),
        })
    }

    /// Drop stale bookkeeping (events lost, app crashes).
    pub fn prune(&self, now: u64) {
        self.active.retain(|_, (_, ts)| now.saturating_sub(*ts) < 6 * 3600);
        ACTIVE_PLAYERS.store(self.active.len(), Ordering::Relaxed);
        let cutoff = now.saturating_sub(90 * 86_400);
        self.progress.retain(|_, p| p.updated_at >= cutoff);
        let pcut = now.saturating_sub(86_400);
        self.prewarm_done.retain(|_, ts| *ts >= pcut);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_movie_is_purged_unless_pending() {
        let w = WatchTracker::new();
        w.on_player("movie", "tt1", "start", 0, 100_000, 10);
        assert_eq!(w.decide_purge("movie", "tt1", "stop", 10), None);
        w.on_player("movie", "tt1", "stop", 99_000, 100_000, 20);
        assert_eq!(w.decide_purge("movie", "tt1", "stop", 20), Some(PurgeScope::Video));
        // someone has it in the library -> standard TTL
        w.on_library("movie", "tt1", "libraryAdd", &[], 30);
        assert_eq!(w.decide_purge("movie", "tt1", "stop", 30), None);
    }

    #[test]
    fn series_pending_protects_and_finished_episode_purges() {
        let w = WatchTracker::new();
        w.on_player("series", "tt2:1:1", "stop", 990_000, 1_000_000, 10);
        // no library, no pending -> the finished episode can be purged
        assert_eq!(w.decide_purge("series", "tt2:1:1", "stop", 10), Some(PurgeScope::Video));
        // another profile is mid-way through the next episode -> keep standard TTL
        w.on_player("series", "tt2:1:2", "pause", 300_000, 1_000_000, 20);
        assert_eq!(w.decide_purge("series", "tt2:1:1", "stop", 20), None);
        // active playback is never purged
        assert_eq!(w.decide_purge("series", "tt2:1:2", "stop", 20), None);
        w.on_player("series", "tt2:1:2", "stop", 300_000, 1_000_000, 30);
        // still unfinished -> standard TTL everywhere
        assert_eq!(w.decide_purge("series", "tt2:1:1", "stop", 30), None);
        // once the pending episode is finished too, the series can be purged
        w.on_player("series", "tt2:1:2", "stop", 990_000, 1_000_000, 35);
        assert_eq!(w.decide_purge("series", "tt2:1:2", "stop", 35), Some(PurgeScope::Video));
        assert_eq!(w.decide_purge("series", "tt2", "libraryRemove", 40), Some(PurgeScope::Series));
    }

    #[test]
    fn library_events_and_watched_lists() {
        let w = WatchTracker::new();
        w.on_library("series", "tt3", "watched", &["tt3:1:1".into(), "tt3:1:2".into()], 5);
        assert_eq!(w.decide_purge("series", "tt3:1:1", "watched", 5), Some(PurgeScope::Video));
        w.on_library("series", "tt3", "libraryAdd", &[], 6);
        assert_eq!(w.decide_purge("series", "tt3:1:2", "watched", 6), None);
        // unwatched clears the flag
        w.on_library("series", "tt3", "unwatched", &["tt3:1:1".into()], 7);
        assert_eq!(w.decide_purge("series", "tt3:1:1", "stop", 7), None);
    }

    #[test]
    fn active_players_tracking() {
        let w = WatchTracker::new();
        w.on_player("movie", "tt9", "start", 0, 100, 1);
        w.on_player("movie", "tt8", "start", 0, 100, 1);
        assert_eq!(w.active_count(), 2);
        w.on_player("movie", "tt9", "stop", 100, 100, 2);
        assert_eq!(w.active_count(), 1);
        w.prune(1 + 7 * 3600);
        assert_eq!(w.active_count(), 0);
    }
}

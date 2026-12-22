//! The state file and the one process that owns it.
//!
//! Hooks fire on every tool call, so a write marks the state dirty and a
//! flusher persists it at most every couple of seconds — atomically, via a
//! temp file and a rename. Acted-on tiles older than a week move to
//! `history/YYYY-MM.jsonl`, which only ever grows.

use crate::paths;
use crate::store::{Days, LocalDays, State, Tile, TIME_TRACKER};
use anyhow::{Context, Result};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

pub struct Db {
    dir: PathBuf,
    state: Mutex<State>,
    dirty: AtomicBool,
}

impl Db {
    pub fn open(dir: PathBuf) -> Result<Self> {
        Self::open_at(dir, chrono::Utc::now().timestamp_millis())
    }

    fn open_at(dir: PathBuf, now: i64) -> Result<Self> {
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let path = dir.join("state.json");
        let (mut state, saved): (State, Option<Vec<u8>>) = match std::fs::read(&path) {
            Ok(b) => (serde_json::from_slice(&b).with_context(|| format!("parsing {}", path.display()))?, Some(b)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (State::default(), None),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        // Lines from before notes existed are notes of kind done; they get
        // their ids here.
        let migrated = state.migrate();
        if saved.is_none() {
            state.time_tracker = TIME_TRACKER.to_string();
        }
        let switching = state.time_tracker != TIME_TRACKER;
        let db = Self { dir, state: Mutex::new(state), dirty: AtomicBool::new(migrated || switching) };
        if switching {
            db.switch_tracker(saved.as_deref(), now)?;
        }
        Ok(db)
    }

    fn switch_tracker(&self, saved: Option<&[u8]>, now: i64) -> Result<()> {
        let today = LocalDays.date(now);
        let Some(saved) = saved else { return Ok(()) };
        let mut backup = self.dir.join(format!("state.pre-{TIME_TRACKER}-{today}.json"));
        if backup.exists() {
            backup = self.dir.join(format!("state.pre-{TIME_TRACKER}-{today}-{now}.json"));
        }
        paths::write_private(&backup, saved).with_context(|| format!("backing up the state to {}", backup.display()))?;
        let first_day = week_start(&today);
        let tiles = self.write(|st| st.switch_tracker(&first_day, now));
        self.archive(&tiles)?;
        self.flush()?;
        tracing::info!("time tracker is now {TIME_TRACKER}: {} tiles before {first_day} archived, state backed up to {}", tiles.len(), backup.display());
        Ok(())
    }

    /// The data dir `state.json` lives in, which the reference index shares.
    pub fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    pub fn read<R>(&self, f: impl FnOnce(&State) -> R) -> R {
        f(&self.state.lock().expect("state lock"))
    }

    pub fn write<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        let r = f(&mut self.state.lock().expect("state lock"));
        self.dirty.store(true, Ordering::Release);
        r
    }

    /// A write that may change nothing: `f` says whether it did, and only
    /// then is the state marked dirty — a periodic pass with nothing to do
    /// leaves the file alone.
    pub fn update<R>(&self, f: impl FnOnce(&mut State) -> (R, bool)) -> R {
        let (r, changed) = f(&mut self.state.lock().expect("state lock"));
        if changed {
            self.dirty.store(true, Ordering::Release);
        }
        r
    }

    pub fn flush(&self) -> Result<()> {
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        let bytes = self.read(serde_json::to_vec_pretty)?;
        if let Err(e) = paths::write_private(&self.dir.join("state.json"), &bytes) {
            self.dirty.store(true, Ordering::Release);
            return Err(e);
        }
        Ok(())
    }

    pub fn archive(&self, tiles: &[Tile]) -> Result<()> {
        if tiles.is_empty() {
            return Ok(());
        }
        let hist = self.dir.join("history");
        std::fs::create_dir_all(&hist)?;
        for t in tiles {
            let month = t.date.get(..7).unwrap_or("unknown");
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(hist.join(format!("{month}.jsonl")))?;
            writeln!(f, "{}", serde_json::to_string(t)?)?;
        }
        Ok(())
    }
}

fn week_start(date: &str) -> String {
    use chrono::Datelike;
    chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .map(|d| (d - chrono::Days::new(d.weekday().num_days_from_monday() as u64)).to_string())
        .unwrap_or_else(|_| date.to_string())
}

pub fn open_default() -> Result<Db> {
    Db::open(paths::data_dir()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_state_from_before_the_tracker_switch_is_backed_up_then_switched_once() {
        let dir = std::env::temp_dir().join(format!("desk-db-{}", paths::random_hex(4).unwrap()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut st = State::default();
        let w = st.create_item("Bootload", None, 1);
        st.add_line(&w, "2026-10-22", "old work", "agent", 1);
        st.tile_mut(&w, "2026-10-22").status = crate::store::TileStatus::Approved;
        st.add_line(&w, "2026-10-27", "new work", "agent", 2);
        let mut old = serde_json::to_value(&st).unwrap();
        old.as_object_mut().unwrap().remove("time_tracker");
        old["harvest_logged"] = serde_json::json!({ "2026-10-22": [{ "id": 7, "account_id": 1, "project_id": 2, "task_id": 3, "client": "", "project": "", "task": "", "notes": "", "hours": 1.0 }] });
        old["tiles"][format!("{w}@2026-10-22")]["harvest_entry_id"] = serde_json::json!(7);
        old["tiles"][format!("{w}@2026-10-27")]["harvest"] = serde_json::json!({ "account_id": 1, "project_id": 2, "task_id": 3, "label": "C / P / T" });
        let bytes = serde_json::to_vec_pretty(&old).unwrap();
        std::fs::write(dir.join("state.json"), &bytes).unwrap();
        let wednesday_noon_utc = 1_793_188_800_000;
        let db = Db::open_at(dir.clone(), wednesday_noon_utc).unwrap();
        let backups = || std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().starts_with("state.pre-clockify-")).count();
        assert_eq!(std::fs::read(dir.join("state.pre-clockify-2026-10-28.json")).unwrap(), bytes);
        let saved = std::fs::read_to_string(dir.join("state.json")).unwrap();
        assert!(saved.contains("\"time_tracker\": \"clockify\"") && !saved.contains("harvest"), "{saved}");
        assert!(std::fs::read_to_string(dir.join("history/2026-10.jsonl")).unwrap().contains("old work"));
        assert_eq!(db.read(|s| s.tiles.keys().cloned().collect::<Vec<_>>()), vec![format!("{w}@2026-10-27")]);
        assert!(db.read(|s| s.tiles[&format!("{w}@2026-10-27")].target.is_none()));
        assert!(db.read(|s| s.notes[&w].iter().any(|l| l.text == "old work")));
        drop(db);
        Db::open_at(dir.clone(), wednesday_noon_utc + 86_400_000).unwrap();
        assert_eq!(backups(), 1, "a switched state is not switched again");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn state_survives_a_reopen_and_a_clean_flush_writes_nothing() {
        let dir = std::env::temp_dir().join(format!("desk-db-{}", paths::random_hex(4).unwrap()));
        let db = Db::open(dir.clone()).unwrap();
        db.flush().unwrap();
        assert!(!dir.join("state.json").exists());
        let id = db.write(|s| s.create_item("Bootload", None, 1));
        db.flush().unwrap();
        let again = Db::open(dir.clone()).unwrap();
        assert_eq!(again.read(|s| s.items[&id].title.clone()), "Bootload");
        std::fs::remove_dir_all(dir).unwrap();
    }
}

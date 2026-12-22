//! Bounded read-through chart model. Only committed SQLite snapshots feed
//! this cache; historical detail and attribution remain authoritative in SQL.
//! Chart workers may briefly share a bounded update, but never wait for
//! an unbounded cache operation or hold a database writer lock.
use super::damage_meter::{parse_log_time, relative_second, MomentumDamageBucket};
use rusqlite::{params, Connection, OptionalExtension};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, MutexGuard, TryLockError,
    },
    time::{Duration, Instant},
};

const MAX_FIGHTS: usize = 4;
const MAX_SEED_EVENTS: u64 = 100_000;
const MAX_DELTA_ID_SPAN: i64 = 50_000;
const MAX_FIGHT_BUCKETS: usize = 65_536;
const MAX_LOADOUTS: usize = 256;
const CACHE_WAIT: Duration = Duration::from_millis(15);

fn try_lock_briefly<T>(lock: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    let started = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(guard) => return Some(guard),
            Err(TryLockError::Poisoned(_)) => return None,
            Err(TryLockError::WouldBlock) if started.elapsed() < CACHE_WAIT => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(TryLockError::WouldBlock) => return None,
        }
    }
}

#[derive(Default)]
pub(super) struct LiveCombatModel {
    enabled: bool,
    entries: Mutex<VecDeque<Fight>>,
    rejected: Mutex<VecDeque<(i64, i64)>>,
    served: AtomicU64,
    fallback: AtomicU64,
    seeded: AtomicU64,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct LiveModelStats {
    pub(super) served: u64,
    pub(super) fallback: u64,
    pub(super) seeded: u64,
}

struct Metadata {
    character: String,
    started: String,
    cutoff: Option<String>,
    revision: i64,
    count: u64,
    damage: u64,
}

struct Group {
    at: String,
    attacker: Option<String>,
    damage: u64,
    count: u64,
    loadout: Option<i64>,
}

pub(super) struct GlobalProjection {
    pub(super) loadouts: Vec<i64>,
    pub(super) recent: Option<HashMap<String, u64>>,
}

struct Fight {
    id: i64,
    revision: i64,
    character: String,
    started: String,
    highwater: i64,
    count: u64,
    damage: u64,
    bucket_count: usize,
    fighters: BTreeMap<Option<String>, BTreeMap<u64, u64>>,
    momentum: BTreeMap<String, (u64, u64)>,
    loadouts: BTreeSet<i64>,
    canonical_recent: bool,
}

impl Fight {
    fn empty(id: i64, metadata: &Metadata) -> Self {
        Self {
            id,
            revision: metadata.revision,
            character: metadata.character.clone(),
            started: metadata.started.clone(),
            highwater: 0,
            count: 0,
            damage: 0,
            bucket_count: 0,
            fighters: BTreeMap::new(),
            momentum: BTreeMap::new(),
            loadouts: BTreeSet::new(),
            canonical_recent: canonical_second(&metadata.started),
        }
    }
    fn matches(&self, metadata: &Metadata) -> bool {
        self.revision == metadata.revision
            && self.character == metadata.character
            && self.started == metadata.started
    }
    fn add(&mut self, groups: Vec<Group>) -> Result<bool, String> {
        let start = parse_log_time(&self.started)?;
        for group in groups {
            let second = relative_second(&group.at, start)?;
            self.canonical_recent &= canonical_second(&group.at)
                && group.at >= self.started
                && group.attacker.as_ref().is_some_and(|name| name.is_ascii());
            if let Some(id) = group.loadout {
                self.loadouts.insert(id);
                if self.loadouts.len() > MAX_LOADOUTS {
                    return Ok(false);
                }
            }
            let attacker = group
                .attacker
                .as_ref()
                .map(|name| name.to_ascii_lowercase());
            let is_personal = group
                .attacker
                .as_deref()
                .is_none_or(|name| name.eq_ignore_ascii_case(&self.character));
            let buckets = self.fighters.entry(attacker).or_default();
            if !buckets.contains_key(&second) {
                self.bucket_count += 1;
                if self.bucket_count > MAX_FIGHT_BUCKETS {
                    return Ok(false);
                }
            }
            *buckets.entry(second).or_default() += group.damage;
            if !self.momentum.contains_key(&group.at) && self.momentum.len() >= MAX_FIGHT_BUCKETS {
                return Ok(false);
            }
            let momentum = self.momentum.entry(group.at).or_default();
            momentum.0 += group.damage;
            if is_personal {
                momentum.1 += group.damage;
            }
            self.count += group.count;
            self.damage += group.damage;
        }
        Ok(true)
    }

    fn meter(&self, names: &[String]) -> BTreeMap<u64, [u64; 6]> {
        let mut result = BTreeMap::<u64, [u64; 6]>::new();
        for (index, name) in names.iter().enumerate() {
            if let Some(buckets) = self.fighters.get(&Some(name.to_ascii_lowercase())) {
                for (second, damage) in buckets {
                    result.entry(*second).or_default()[index] += damage;
                }
            }
            if name.eq_ignore_ascii_case(&self.character) {
                if let Some(buckets) = self.fighters.get(&None) {
                    for (second, damage) in buckets {
                        result.entry(*second).or_default()[index] += damage;
                    }
                }
            }
        }
        result
    }
    fn momentum(&self, cutoff: Option<&str>) -> Vec<MomentumDamageBucket> {
        let Some(cutoff) = cutoff else {
            return Vec::new();
        };
        self.momentum
            .range(cutoff.to_owned()..)
            .map(|(at, (group, personal))| MomentumDamageBucket {
                happened_at: at.clone(),
                group_damage: *group,
                personal_damage: *personal,
            })
            .collect()
    }

    fn global_projection(&self, cutoff: &str, include_recent: bool) -> GlobalProjection {
        let recent = if include_recent && self.canonical_recent && canonical_second(cutoff) {
            let start = parse_log_time(&self.started).ok();
            start
                .and_then(|start| relative_second(cutoff, start).ok())
                .map(|second| {
                    self.fighters
                        .iter()
                        .filter_map(|(name, buckets)| {
                            let name = name.as_ref()?;
                            let damage = buckets
                                .range(second..)
                                .map(|(_, amount)| *amount)
                                .sum::<u64>();
                            (damage > 0).then(|| (name.clone(), damage))
                        })
                        .collect()
                })
        } else {
            None
        };
        GlobalProjection {
            loadouts: self.loadouts.iter().copied().collect(),
            recent,
        }
    }
}

fn canonical_second(value: &str) -> bool {
    value.len() == 19 && value.as_bytes()[10] == b' '
}

fn err(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn metadata(connection: &Connection, id: i64) -> Result<Option<Metadata>, String> {
    // Participant summaries are transactionally maintained on insert and
    // rebuilt on target correction. Their count and sum independently
    // validate the raw-event projection before it is ever used.
    connection.query_row(
        "SELECT e.character_name,e.started_at,datetime(e.last_damage_at,'-35 seconds'),
            COALESCE((SELECT revision FROM live_chart_revisions WHERE encounter_id=e.id),0),
            COALESCE((SELECT SUM(hit_count) FROM damage_participant_summaries WHERE encounter_id=e.id),0),
            COALESCE((SELECT SUM(total_damage) FROM damage_participant_summaries WHERE encounter_id=e.id),0)
         FROM damage_encounters e WHERE e.id=?1 AND e.outcome='active'",[id],|row|Ok(Metadata{
            character:row.get(0)?,started:row.get(1)?,cutoff:row.get(2)?,revision:row.get(3)?,count:row.get(4)?,damage:row.get(5)?,
         })).optional().map_err(err)
}

fn groups(
    connection: &Connection,
    id: i64,
    lower: Option<i64>,
    upper: i64,
) -> Result<Vec<Group>, String> {
    const INITIAL: &str = "SELECT happened_at,attacker_name,SUM(damage),COUNT(*),weapon_loadout_id FROM
        (SELECT happened_at,attacker_name,damage,weapon_loadout_id FROM damage_events WHERE encounter_id=?1 LIMIT ?2)
        GROUP BY happened_at,attacker_name COLLATE NOCASE,weapon_loadout_id";
    // Force a bounded rowid seek across only newly committed inserts instead
    // of seeking the encounter/time index and sorting all its previous hits.
    const DELTA: &str = "SELECT happened_at,attacker_name,SUM(damage),COUNT(*),weapon_loadout_id
        FROM damage_events NOT INDEXED WHERE encounter_id=?1 AND id>?2 AND id<=?3
        GROUP BY happened_at,attacker_name COLLATE NOCASE,weapon_loadout_id";
    let mut statement = connection
        .prepare(if lower.is_some() { DELTA } else { INITIAL })
        .map_err(err)?;
    let decode = |row: &rusqlite::Row<'_>| {
        Ok(Group {
            at: row.get(0)?,
            attacker: row.get(1)?,
            damage: row.get(2)?,
            count: row.get(3)?,
            loadout: row.get(4)?,
        })
    };
    let iterator = if let Some(lower) = lower {
        statement.query_map(params![id, lower, upper], decode)
    } else {
        statement.query_map(params![id, MAX_SEED_EVENTS + 1], decode)
    }
    .map_err(err)?;
    iterator.collect::<Result<Vec<_>, _>>().map_err(err)
}

impl LiveCombatModel {
    pub(super) fn from_environment() -> Self {
        Self::new(std::env::var_os("ELT_LIVE_COMBAT_MODEL").is_none_or(|v| v != "0"))
    }
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            ..Self::default()
        }
    }
    pub(super) fn enabled(&self) -> bool {
        self.enabled
    }
    pub(super) fn stats(&self) -> LiveModelStats {
        LiveModelStats {
            served: self.served.load(Ordering::Relaxed),
            fallback: self.fallback.load(Ordering::Relaxed),
            seeded: self.seeded.load(Ordering::Relaxed),
        }
    }
    fn reject(&self, id: i64, revision: i64) {
        if let Ok(mut rejected) = self.rejected.try_lock() {
            rejected.retain(|(known, _)| *known != id);
            if rejected.len() >= MAX_FIGHTS {
                rejected.pop_front();
            }
            rejected.push_back((id, revision));
        }
    }

    // The caller MUST provide the same SQLite read transaction used for its
    // other combat fields. A concurrent correction or commit cannot race the
    // cache metadata, id high-water and new row query.
    fn with_fight<T>(
        &self,
        connection: &Connection,
        id: i64,
        read: impl FnOnce(&Fight, &Metadata) -> T,
    ) -> Result<Option<T>, String> {
        if !self.enabled {
            return Ok(None);
        }
        let Some(metadata) = metadata(connection, id)? else {
            return Ok(None);
        };
        if self
            .rejected
            .try_lock()
            .map_or(true, |rejected| rejected.contains(&(id, metadata.revision)))
        {
            return Ok(None);
        }
        let upper: i64 = connection
            .query_row("SELECT COALESCE(MAX(id),0) FROM damage_events", [], |row| {
                row.get(0)
            })
            .map_err(err)?;
        let Some(mut entries) = try_lock_briefly(&self.entries) else {
            return Ok(None);
        };
        let previous = entries.iter().position(|entry| entry.id == id);
        if let Some(index) = previous {
            let entry = &entries[index];
            if entry.highwater >= upper
                && entry.matches(&metadata)
                && entry.count == metadata.count
                && entry.damage == metadata.damage
            {
                // Another reader already loaded the same fight content. A
                // greater global row ID alone does not change this fight.
                return Ok(Some(read(entry, &metadata)));
            }
        }
        if previous.is_some_and(|index| {
            entries[index].highwater > upper || entries[index].revision > metadata.revision
        }) {
            // An older reader cannot overwrite a later cached snapshot.
            return Ok(None);
        }
        let existing = previous.and_then(|index| entries.remove(index));
        let mut fight = if let Some(entry) = existing.filter(|entry| entry.matches(&metadata)) {
            entry
        } else {
            if metadata.count > MAX_SEED_EVENTS {
                return Ok(None);
            }
            let mut entry = Fight::empty(id, &metadata);
            if !entry.add(groups(connection, id, None, upper)?)? {
                self.reject(id, metadata.revision);
                return Ok(None);
            }
            entry.highwater = upper;
            self.seeded.fetch_add(1, Ordering::Relaxed);
            entry
        };
        if upper > fight.highwater {
            let next = upper.min(fight.highwater.saturating_add(MAX_DELTA_ID_SPAN));
            if !fight.add(groups(connection, id, Some(fight.highwater), next)?)? {
                self.reject(id, metadata.revision);
                return Ok(None);
            }
            fight.highwater = next;
            if next < upper {
                // A suspended viewer may resume far behind a long fight.
                // Retain its bounded progress, but never publish a partial
                // cached result. The next refresh continues from this ID.
                entries.push_back(fight);
                return Ok(None);
            }
        }
        if fight.count != metadata.count || fight.damage != metadata.damage {
            // Missing old summary coverage or an unexpected change means
            // use the existing authoritative SQL path.
            self.reject(id, metadata.revision);
            return Ok(None);
        }
        let value = read(&fight, &metadata);
        if entries.len() >= MAX_FIGHTS {
            entries.pop_front();
        }
        entries.push_back(fight);
        Ok(Some(value))
    }

    pub(super) fn meter_buckets(
        &self,
        connection: &Connection,
        id: i64,
        names: &[String],
    ) -> Result<Option<BTreeMap<u64, [u64; 6]>>, String> {
        let result = self.with_fight(connection, id, |fight, _| fight.meter(names));
        self.record_result(&result);
        result
    }
    pub(super) fn momentum(
        &self,
        connection: &Connection,
        id: i64,
    ) -> Result<Option<Vec<MomentumDamageBucket>>, String> {
        let result = self.with_fight(connection, id, |fight, metadata| {
            fight.momentum(metadata.cutoff.as_deref())
        });
        self.record_result(&result);
        result
    }
    pub(super) fn global_projection(
        &self,
        connection: &Connection,
        id: i64,
        cutoff: &str,
        include_recent: bool,
    ) -> Result<Option<GlobalProjection>, String> {
        let result = self.with_fight(connection, id, |fight, _| {
            fight.global_projection(cutoff, include_recent)
        });
        self.record_result(&result);
        result
    }
    fn record_result<T>(&self, result: &Result<Option<T>, String>) {
        let counter = if matches!(result, Ok(Some(_))) {
            &self.served
        } else {
            &self.fallback
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use anyhow::{Context, Result};
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition, WriteTransaction};

use crate::ipc;
use crate::paths::Context as AppContext;
use crate::status::AgentSession;
use crate::store::{Change, ListedSession, PluginSnapshot, ProviderStats, Store, TurnCounts};

const META: TableDefinition<&str, u64> = TableDefinition::new("meta");
const HOOKS: TableDefinition<&str, &[u8]> = TableDefinition::new("hooks");
const SNAPSHOTS: TableDefinition<&str, &[u8]> = TableDefinition::new("snapshots");
const REMOVED: TableDefinition<&str, u64> = TableDefinition::new("removed");
const HOSTED: TableDefinition<&str, &[u8]> = TableDefinition::new("hosted");
const MEMOS: TableDefinition<&str, &str> = TableDefinition::new("memos");
const TURNS: TableDefinition<&str, &[u8]> = TableDefinition::new("turns");
const DELEGATORS: TableDefinition<&str, &str> = TableDefinition::new("delegators");

const LAST_HEARTBEAT: &str = "last_heartbeat_ms";
const PREV_HEARTBEAT: &str = "previous_heartbeat_ms";

/// Self-contained incremental mutation payload committed in a single redb
/// write transaction outside the `Store` lock.
#[derive(Debug, Clone, Default)]
pub struct DbBatch {
    pub heartbeats: Option<(u64, Option<u64>)>,
    pub hooks_upsert: Vec<(String, AgentSession)>,
    pub hooks_remove: Vec<String>,
    pub hooks_prune_provider: Option<(String, BTreeSet<String>)>,
    pub snapshots_upsert: Vec<(String, PluginSnapshot)>,
    pub hosted_upsert: Vec<(String, BTreeSet<String>)>,
    pub turns_upsert: Vec<(String, TurnCounts)>,
    pub delegators_upsert: Vec<(String, String)>,
    pub removed_upsert: Vec<(String, u64)>,
    pub removed_delete: Vec<String>,
    pub memos_upsert: Vec<(String, String)>,
    pub memos_delete: Vec<String>,
}

impl DbBatch {
    pub fn is_empty(&self) -> bool {
        self.heartbeats.is_none()
            && self.hooks_upsert.is_empty()
            && self.hooks_remove.is_empty()
            && self.hooks_prune_provider.is_none()
            && self.snapshots_upsert.is_empty()
            && self.hosted_upsert.is_empty()
            && self.turns_upsert.is_empty()
            && self.delegators_upsert.is_empty()
            && self.removed_upsert.is_empty()
            && self.removed_delete.is_empty()
            && self.memos_upsert.is_empty()
            && self.memos_delete.is_empty()
    }
}

/// Full store snapshot committed in a single redb write transaction (startup,
/// legacy migration, or periodic retention prune).
#[derive(Debug, Clone)]
pub struct StoreSnapshot {
    pub last_heartbeat_ms: u64,
    pub previous_heartbeat_ms: Option<u64>,
    pub hooks: BTreeMap<String, BTreeMap<String, AgentSession>>,
    pub snapshots: BTreeMap<String, BTreeMap<String, PluginSnapshot>>,
    pub removed: BTreeMap<String, BTreeMap<String, u64>>,
    pub hosted: BTreeMap<String, BTreeSet<String>>,
    pub memos: BTreeMap<String, BTreeMap<String, String>>,
    pub turns: BTreeMap<String, BTreeMap<String, TurnCounts>>,
    pub delegators: BTreeMap<String, BTreeMap<String, String>>,
}

#[derive(Debug, Clone)]
pub enum DbWrite {
    Batch(Box<DbBatch>),
    Full(Box<StoreSnapshot>),
}

impl DbWrite {
    pub fn batch(batch: DbBatch) -> Self {
        Self::Batch(Box::new(batch))
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Self::Batch(batch) => batch.is_empty(),
            Self::Full(_) => false,
        }
    }
}

pub fn open(ctx: &AppContext) -> Result<Database> {
    std::fs::create_dir_all(&ctx.state_dir)
        .with_context(|| format!("create {}", ctx.state_dir.display()))?;
    let db = Database::create(ctx.db_path())
        .with_context(|| format!("open {}", ctx.db_path().display()))?;
    init_tables(&db)?;
    migrate_json(&db, ctx)?;
    Ok(db)
}

pub fn load(db: &Database) -> Result<Store> {
    let txn = db.begin_read().context("read redb")?;
    let mut store = Store::default();
    if let Ok(table) = txn.open_table(META) {
        if let Some(value) = table.get(LAST_HEARTBEAT)? {
            store.last_heartbeat_ms = value.value();
        }
        if let Some(value) = table.get(PREV_HEARTBEAT)? {
            let ms = value.value();
            if ms > 0 {
                store.previous_heartbeat_ms = Some(ms);
            }
        }
    }
    if let Ok(table) = txn.open_table(HOOKS) {
        for entry in table.iter()? {
            let (key, value) = entry?;
            let Some((provider, sid)) = split_key(key.value()) else {
                continue;
            };
            let session: AgentSession = serde_json::from_slice(value.value())?;
            store
                .hooks
                .entry(provider.to_string())
                .or_default()
                .insert(sid.to_string(), session);
        }
    }
    if let Ok(table) = txn.open_table(SNAPSHOTS) {
        for entry in table.iter()? {
            let (key, value) = entry?;
            let Some((provider, instance)) = split_key(key.value()) else {
                continue;
            };
            // Plugins re-report within seconds, so a row written by an older
            // schema is dropped rather than blocking startup.
            let Ok(snapshot) = serde_json::from_slice::<PluginSnapshot>(value.value()) else {
                continue;
            };
            store
                .snapshots
                .entry(provider.to_string())
                .or_default()
                .insert(instance.to_string(), snapshot);
        }
    }
    if let Ok(table) = txn.open_table(REMOVED) {
        for entry in table.iter()? {
            let (key, value) = entry?;
            let Some((provider, session_id)) = split_key(key.value()) else {
                continue;
            };
            store
                .removed
                .entry(provider.to_string())
                .or_default()
                .insert(session_id.to_string(), value.value());
        }
    }
    if let Ok(table) = txn.open_table(HOSTED) {
        for entry in table.iter()? {
            let (key, value) = entry?;
            let set: BTreeSet<String> = serde_json::from_slice(value.value())?;
            store.hosted.insert(key.value().to_string(), set);
        }
    }
    if let Ok(table) = txn.open_table(MEMOS) {
        for entry in table.iter()? {
            let (key, value) = entry?;
            let Some((provider, session_id)) = split_key(key.value()) else {
                continue;
            };
            store
                .memos
                .entry(provider.to_string())
                .or_default()
                .insert(session_id.to_string(), value.value().to_string());
        }
    }
    if let Ok(table) = txn.open_table(TURNS) {
        for entry in table.iter()? {
            let (key, value) = entry?;
            let Some((provider, session_id)) = split_key(key.value()) else {
                continue;
            };
            let counts: TurnCounts = serde_json::from_slice(value.value())?;
            store
                .turns
                .entry(provider.to_string())
                .or_default()
                .insert(session_id.to_string(), counts);
        }
    }
    if let Ok(table) = txn.open_table(DELEGATORS) {
        for entry in table.iter()? {
            let (key, value) = entry?;
            let Some((provider, session_id)) = split_key(key.value()) else {
                continue;
            };
            store
                .delegators
                .entry(provider.to_string())
                .or_default()
                .insert(session_id.to_string(), value.value().to_string());
        }
    }
    Ok(store)
}

pub fn load_from_path(ctx: &AppContext) -> Result<Store> {
    let path = ctx.db_path();
    if !path.exists() {
        return load_legacy_json(ctx);
    }
    let db = Database::open(&path).with_context(|| format!("open {}", path.display()))?;
    load(&db)
}

pub fn query_sessions(
    ctx: &AppContext,
    resumable: bool,
    idle: Option<Duration>,
) -> Result<Vec<ListedSession>> {
    let idle_ms = idle.map(|d| d.as_millis() as u64);
    if let Ok(sessions) = ipc::list(ctx, resumable, idle_ms) {
        return Ok(sessions);
    }
    let mut store = load_from_path(ctx)?;
    store.discover(ctx);
    let sessions = if resumable {
        store.resumable(idle)
    } else {
        store.active()
    };
    Ok(sessions)
}

pub fn query_all(ctx: &AppContext) -> Result<Vec<ListedSession>> {
    if let Ok(sessions) = ipc::list_all(ctx) {
        return Ok(sessions);
    }
    let mut store = load_from_path(ctx)?;
    store.discover(ctx);
    Ok(store.listed())
}

pub fn query_stored(ctx: &AppContext) -> Result<Vec<ListedSession>> {
    if let Ok(sessions) = ipc::list_stored(ctx) {
        return Ok(sessions);
    }
    let mut store = load_from_path(ctx)?;
    store.discover(ctx);
    Ok(store.stored())
}

pub fn query_stats(ctx: &AppContext) -> Result<Vec<ProviderStats>> {
    if let Ok(stats) = ipc::stats(ctx) {
        return Ok(stats);
    }
    let mut store = load_from_path(ctx)?;
    store.discover(ctx);
    Ok(store.stats())
}

pub fn mark_removed(ctx: &AppContext, provider: &str, session_id: &str) -> Result<()> {
    note_removal(ctx, provider, session_id, true)
}

/// Hides a session `resume` just launched, until its next report.
pub fn mark_resumed(ctx: &AppContext, provider: &str, session_id: &str) -> Result<()> {
    note_removal(ctx, provider, session_id, false)
}

fn note_removal(ctx: &AppContext, provider: &str, session_id: &str, manual: bool) -> Result<()> {
    if ipc::remove(ctx, provider, session_id, manual).is_ok() {
        return Ok(());
    }
    let db = open(ctx)?;
    let packed = crate::store::pack_removal(crate::store::now_ms(), manual);
    persist_removal(&db, provider, session_id, packed)
}

pub fn set_memo(ctx: &AppContext, provider: &str, session_id: &str, memo: &str) -> Result<()> {
    if ipc::memo(ctx, provider, session_id, memo).is_ok() {
        return Ok(());
    }
    let db = open(ctx)?;
    persist_memo(&db, provider, session_id, memo)
}

pub fn snapshot_all(store: &Store) -> StoreSnapshot {
    StoreSnapshot {
        last_heartbeat_ms: store.last_heartbeat_ms,
        previous_heartbeat_ms: store.previous_heartbeat_ms,
        hooks: store.hooks.clone(),
        snapshots: store.snapshots.clone(),
        removed: store.removed.clone(),
        hosted: store.hosted.clone(),
        memos: store.memos.clone(),
        turns: store.turns.clone(),
        delegators: store.delegators.clone(),
    }
}

pub fn batch_for_heartbeats(store: &Store) -> DbBatch {
    DbBatch {
        heartbeats: Some((store.last_heartbeat_ms, store.previous_heartbeat_ms)),
        ..DbBatch::default()
    }
}

pub fn batch_for_change(store: &Store, change: &Change) -> DbBatch {
    if !change.has_persistent_changes() {
        return DbBatch::default();
    }
    let mut batch = DbBatch {
        heartbeats: Some((store.last_heartbeat_ms, store.previous_heartbeat_ms)),
        ..DbBatch::default()
    };
    match change {
        Change::Hooks(delta) => {
            let provider = &delta.provider;
            if let Some(bucket) = store.hooks.get(provider) {
                for sid in &delta.upserted {
                    if let Some(session) = bucket.get(sid) {
                        batch
                            .hooks_upsert
                            .push((composite_key(provider, sid), session.clone()));
                    }
                }
                if delta.prune_stale {
                    let valid = bucket.keys().cloned().collect();
                    batch.hooks_prune_provider = Some((provider.clone(), valid));
                }
            } else if delta.prune_stale {
                batch.hooks_prune_provider = Some((provider.clone(), BTreeSet::new()));
            }
            for sid in &delta.removed {
                batch.hooks_remove.push(composite_key(provider, sid));
            }
            for sid in &delta.cleared_removed {
                batch.removed_delete.push(composite_key(provider, sid));
            }
        }
        Change::Snapshot(delta) => {
            let provider = &delta.provider;
            if delta.snapshot_changed
                && let Some(snapshot) = store
                    .snapshots
                    .get(provider)
                    .and_then(|bucket| bucket.get(&delta.instance))
            {
                batch
                    .snapshots_upsert
                    .push((composite_key(provider, &delta.instance), snapshot.clone()));
            }
            if delta.hosted_changed
                && let Some(set) = store.hosted.get(provider)
            {
                batch.hosted_upsert.push((provider.clone(), set.clone()));
            }
            if !delta.turns_changed.is_empty()
                && let Some(bucket) = store.turns.get(provider)
            {
                for sid in &delta.turns_changed {
                    if let Some(counts) = bucket.get(sid) {
                        batch
                            .turns_upsert
                            .push((composite_key(provider, sid), *counts));
                    }
                }
            }
            if !delta.delegators_changed.is_empty()
                && let Some(bucket) = store.delegators.get(provider)
            {
                for sid in &delta.delegators_changed {
                    if let Some(delegator) = bucket.get(sid) {
                        batch
                            .delegators_upsert
                            .push((composite_key(provider, sid), delegator.clone()));
                    }
                }
            }
            for sid in &delta.cleared_removed {
                batch.removed_delete.push(composite_key(provider, sid));
            }
        }
    }
    batch
}

pub fn batch_for_snapshots(store: &Store, keys: &[(String, String)]) -> DbBatch {
    let mut batch = DbBatch::default();
    for (provider, instance) in keys {
        if let Some(snapshot) = store
            .snapshots
            .get(provider)
            .and_then(|bucket| bucket.get(instance))
        {
            batch
                .snapshots_upsert
                .push((composite_key(provider, instance), snapshot.clone()));
        }
    }
    if !batch.snapshots_upsert.is_empty() {
        batch.heartbeats = Some((store.last_heartbeat_ms, store.previous_heartbeat_ms));
    }
    batch
}

pub fn batch_for_removal(provider: &str, session_id: &str, removed_at_ms: u64) -> DbBatch {
    let mut batch = DbBatch::default();
    batch
        .removed_upsert
        .push((composite_key(provider, session_id), removed_at_ms));
    batch
}

pub fn batch_for_memo(provider: &str, session_id: &str, memo: &str) -> DbBatch {
    let mut batch = DbBatch::default();
    let key = composite_key(provider, session_id);
    let normalized = crate::store::normalize_memo(memo);
    if normalized.is_empty() {
        batch.memos_delete.push(key);
    } else {
        batch.memos_upsert.push((key, normalized));
    }
    batch
}

pub fn commit_write(db: &Database, write: &DbWrite) -> Result<()> {
    match write {
        DbWrite::Batch(batch) => commit_batch(db, batch),
        DbWrite::Full(snapshot) => commit_snapshot(db, snapshot),
    }
}

pub fn commit_batch(db: &Database, batch: &DbBatch) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    let txn = db.begin_write().context("write redb")?;
    {
        if let Some((last, prev)) = batch.heartbeats {
            let mut meta = txn.open_table(META)?;
            meta.insert(LAST_HEARTBEAT, last)?;
            meta.insert(PREV_HEARTBEAT, prev.unwrap_or(0))?;
        }
        if !batch.hooks_upsert.is_empty()
            || !batch.hooks_remove.is_empty()
            || batch.hooks_prune_provider.is_some()
        {
            let mut table = txn.open_table(HOOKS)?;
            if let Some((provider, valid_sids)) = &batch.hooks_prune_provider {
                let (start, end) = prefix_range(provider);
                let mut stale = Vec::new();
                for entry in table.range(start.as_str()..end.as_str())? {
                    let (key, _) = entry?;
                    let key_str = key.value();
                    if !valid_sids.contains(&key_str[start.len()..]) {
                        stale.push(key_str.to_string());
                    }
                }
                for key in stale {
                    table.remove(key.as_str())?;
                }
            }
            for key in &batch.hooks_remove {
                table.remove(key.as_str())?;
            }
            for (key, session) in &batch.hooks_upsert {
                let bytes = serde_json::to_vec(session)?;
                table.insert(key.as_str(), bytes.as_slice())?;
            }
        }
        if !batch.snapshots_upsert.is_empty() {
            let mut table = txn.open_table(SNAPSHOTS)?;
            for (key, snapshot) in &batch.snapshots_upsert {
                let bytes = serde_json::to_vec(snapshot)?;
                table.insert(key.as_str(), bytes.as_slice())?;
            }
        }
        if !batch.hosted_upsert.is_empty() {
            let mut table = txn.open_table(HOSTED)?;
            for (provider, set) in &batch.hosted_upsert {
                let bytes = serde_json::to_vec(set)?;
                table.insert(provider.as_str(), bytes.as_slice())?;
            }
        }
        if !batch.turns_upsert.is_empty() {
            let mut table = txn.open_table(TURNS)?;
            for (key, counts) in &batch.turns_upsert {
                let bytes = serde_json::to_vec(counts)?;
                table.insert(key.as_str(), bytes.as_slice())?;
            }
        }
        if !batch.delegators_upsert.is_empty() {
            let mut table = txn.open_table(DELEGATORS)?;
            for (key, delegator) in &batch.delegators_upsert {
                table.insert(key.as_str(), delegator.as_str())?;
            }
        }
        if !batch.removed_upsert.is_empty() || !batch.removed_delete.is_empty() {
            let mut table = txn.open_table(REMOVED)?;
            for key in &batch.removed_delete {
                table.remove(key.as_str())?;
            }
            for (key, removed_at) in &batch.removed_upsert {
                table.insert(key.as_str(), *removed_at)?;
            }
        }
        if !batch.memos_upsert.is_empty() || !batch.memos_delete.is_empty() {
            let mut table = txn.open_table(MEMOS)?;
            for key in &batch.memos_delete {
                table.remove(key.as_str())?;
            }
            for (key, memo) in &batch.memos_upsert {
                table.insert(key.as_str(), memo.as_str())?;
            }
        }
    }
    txn.commit()?;
    Ok(())
}

#[cfg(test)]
pub fn persist_heartbeats(db: &Database, store: &Store) -> Result<()> {
    commit_batch(db, &batch_for_heartbeats(store))
}

#[cfg(test)]
pub fn persist_change(db: &Database, store: &Store, change: &Change) -> Result<()> {
    commit_batch(db, &batch_for_change(store, change))
}

pub fn persist_removal(
    db: &Database,
    provider: &str,
    session_id: &str,
    removed_at_ms: u64,
) -> Result<()> {
    commit_batch(db, &batch_for_removal(provider, session_id, removed_at_ms))
}

/// An empty memo deletes the row, mirroring [`Store::set_memo`].
pub fn persist_memo(db: &Database, provider: &str, session_id: &str, memo: &str) -> Result<()> {
    commit_batch(db, &batch_for_memo(provider, session_id, memo))
}

pub fn persist_all(db: &Database, store: &Store) -> Result<()> {
    let txn = db.begin_write().context("write redb")?;
    write_full_txn(
        &txn,
        store.last_heartbeat_ms,
        store.previous_heartbeat_ms,
        &store.hooks,
        &store.snapshots,
        &store.removed,
        &store.hosted,
        &store.memos,
        &store.turns,
        &store.delegators,
    )?;
    txn.commit()?;
    Ok(())
}

fn commit_snapshot(db: &Database, snapshot: &StoreSnapshot) -> Result<()> {
    let txn = db.begin_write().context("write redb")?;
    write_full_txn(
        &txn,
        snapshot.last_heartbeat_ms,
        snapshot.previous_heartbeat_ms,
        &snapshot.hooks,
        &snapshot.snapshots,
        &snapshot.removed,
        &snapshot.hosted,
        &snapshot.memos,
        &snapshot.turns,
        &snapshot.delegators,
    )?;
    txn.commit()?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_full_txn(
    txn: &WriteTransaction,
    last_heartbeat_ms: u64,
    previous_heartbeat_ms: Option<u64>,
    hooks: &BTreeMap<String, BTreeMap<String, AgentSession>>,
    snapshots: &BTreeMap<String, BTreeMap<String, PluginSnapshot>>,
    removed: &BTreeMap<String, BTreeMap<String, u64>>,
    hosted: &BTreeMap<String, BTreeSet<String>>,
    memos: &BTreeMap<String, BTreeMap<String, String>>,
    turns: &BTreeMap<String, BTreeMap<String, TurnCounts>>,
    delegators: &BTreeMap<String, BTreeMap<String, String>>,
) -> Result<()> {
    {
        let mut meta = txn.open_table(META)?;
        meta.insert(LAST_HEARTBEAT, last_heartbeat_ms)?;
        meta.insert(PREV_HEARTBEAT, previous_heartbeat_ms.unwrap_or(0))?;
    }
    sync_bytes_table(txn, HOOKS, hooks)?;
    sync_bytes_table(txn, SNAPSHOTS, snapshots)?;
    sync_u64_table(txn, REMOVED, removed)?;
    {
        let mut table = txn.open_table(HOSTED)?;
        let mut stale = Vec::new();
        for entry in table.iter()? {
            let (key, _) = entry?;
            if !hosted.contains_key(key.value()) {
                stale.push(key.value().to_string());
            }
        }
        for key in stale {
            table.remove(key.as_str())?;
        }
        for (provider, set) in hosted {
            let bytes = serde_json::to_vec(set)?;
            table.insert(provider.as_str(), bytes.as_slice())?;
        }
    }
    sync_str_table(txn, MEMOS, memos)?;
    sync_bytes_table(txn, TURNS, turns)?;
    sync_str_table(txn, DELEGATORS, delegators)?;
    Ok(())
}

fn sync_bytes_table<T: serde::Serialize>(
    txn: &WriteTransaction,
    def: TableDefinition<&str, &[u8]>,
    all: &BTreeMap<String, BTreeMap<String, T>>,
) -> Result<()> {
    let valid = composite_keys(all);
    let mut table = txn.open_table(def)?;
    let mut stale = Vec::new();
    for entry in table.iter()? {
        let (key, _) = entry?;
        if !valid.contains(key.value()) {
            stale.push(key.value().to_string());
        }
    }
    for key in stale {
        table.remove(key.as_str())?;
    }
    for (provider, bucket) in all {
        for (id, value) in bucket {
            let key = composite_key(provider, id);
            let bytes = serde_json::to_vec(value)?;
            table.insert(key.as_str(), bytes.as_slice())?;
        }
    }
    Ok(())
}

fn sync_u64_table(
    txn: &WriteTransaction,
    def: TableDefinition<&str, u64>,
    all: &BTreeMap<String, BTreeMap<String, u64>>,
) -> Result<()> {
    let valid = composite_keys(all);
    let mut table = txn.open_table(def)?;
    let mut stale = Vec::new();
    for entry in table.iter()? {
        let (key, _) = entry?;
        if !valid.contains(key.value()) {
            stale.push(key.value().to_string());
        }
    }
    for key in stale {
        table.remove(key.as_str())?;
    }
    for (provider, bucket) in all {
        for (id, value) in bucket {
            let key = composite_key(provider, id);
            table.insert(key.as_str(), *value)?;
        }
    }
    Ok(())
}

fn sync_str_table(
    txn: &WriteTransaction,
    def: TableDefinition<&str, &str>,
    all: &BTreeMap<String, BTreeMap<String, String>>,
) -> Result<()> {
    let valid = composite_keys(all);
    let mut table = txn.open_table(def)?;
    let mut stale = Vec::new();
    for entry in table.iter()? {
        let (key, _) = entry?;
        if !valid.contains(key.value()) {
            stale.push(key.value().to_string());
        }
    }
    for key in stale {
        table.remove(key.as_str())?;
    }
    for (provider, bucket) in all {
        for (id, value) in bucket {
            let key = composite_key(provider, id);
            table.insert(key.as_str(), value.as_str())?;
        }
    }
    Ok(())
}

fn composite_keys<T>(all: &BTreeMap<String, BTreeMap<String, T>>) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for (provider, bucket) in all {
        for id in bucket.keys() {
            keys.insert(composite_key(provider, id));
        }
    }
    keys
}

fn composite_key(provider: &str, id: &str) -> String {
    format!("{provider}\0{id}")
}

fn prefix_range(provider: &str) -> (String, String) {
    (format!("{provider}\0"), format!("{provider}\x01"))
}

fn init_tables(db: &Database) -> Result<()> {
    let txn = db.begin_write().context("write redb")?;
    {
        let _ = txn.open_table(META)?;
        let _ = txn.open_table(HOOKS)?;
        let _ = txn.open_table(SNAPSHOTS)?;
        let _ = txn.open_table(REMOVED)?;
        let _ = txn.open_table(HOSTED)?;
        let _ = txn.open_table(MEMOS)?;
        let _ = txn.open_table(TURNS)?;
        let _ = txn.open_table(DELEGATORS)?;
    }
    txn.commit()?;
    Ok(())
}

fn migrate_json(db: &Database, ctx: &AppContext) -> Result<()> {
    let json = ctx.json_legacy_path();
    if !json.exists() {
        return Ok(());
    }
    if has_heartbeat(db)? {
        let _ = std::fs::remove_file(&json);
        return Ok(());
    }
    let text =
        std::fs::read_to_string(&json).with_context(|| format!("read {}", json.display()))?;
    if !text.trim().is_empty() {
        let store: Store =
            serde_json::from_str(&text).with_context(|| format!("invalid {}", json.display()))?;
        persist_all(db, &store)?;
    }
    std::fs::remove_file(&json).ok();
    Ok(())
}

fn load_legacy_json(ctx: &AppContext) -> Result<Store> {
    let json = ctx.json_legacy_path();
    match std::fs::read_to_string(&json) {
        Ok(text) if text.trim().is_empty() => Ok(Store::default()),
        Ok(text) => {
            serde_json::from_str(&text).with_context(|| format!("invalid {}", json.display()))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Store::default()),
        Err(err) => Err(err).with_context(|| format!("read {}", json.display())),
    }
}

fn has_heartbeat(db: &Database) -> Result<bool> {
    let txn = db.begin_read()?;
    let Ok(table) = txn.open_table(META) else {
        return Ok(false);
    };
    Ok(table.get(LAST_HEARTBEAT)?.is_some())
}

fn split_key(key: &str) -> Option<(&str, &str)> {
    key.split_once('\0')
}

#[cfg(test)]
#[path = "db_tests.rs"]
mod tests;

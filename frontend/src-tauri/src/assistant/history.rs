// assistant/history.rs
//
// Collects what the assistant showed during a call (cards and Ask next
// questions) so the meeting save can keep it. The collector lives for a
// session: it resets when a new session opens, not when recording stops,
// so the save after stop still has the items.

use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};

use chrono::{DateTime, SecondsFormat, TimeZone, Utc};
use sqlx::SqlitePool;
use uuid::Uuid;

use super::ask_lane::AsksOut;
use super::ask_list::{AnswerHow, AnsweredItem, AskItem};
use super::lanes::{CardKind, CardOut};
use super::todo_list::{TodoItem, TodoOrigin, TodoOwner};
use crate::database::repositories::assistant_items::{AssistantItem, AssistantItemsRepository};
use crate::database::repositories::assistant_meta::AssistantMetaRepository;

pub type HistoryHandle = Arc<StdMutex<HistoryCollector>>;

pub fn new_handle() -> HistoryHandle {
    Arc::new(StdMutex::new(HistoryCollector::default()))
}

/// The items write gate. Every path that writes a meeting's saved items (the
/// Stop save, a live delete, a past-meeting delete) holds it for its whole
/// database-plus-file section, so two of them never interleave: a delete runs
/// fully before a save's snapshot (the snapshot omits the item) or fully after
/// the save recorded the meeting (the delete reaches the rows). Take it before
/// the core lock, never while holding the collector's std mutex.
pub async fn lock_items_gate(history: &HistoryHandle) -> tokio::sync::OwnedMutexGuard<()> {
    let gate = history.lock().unwrap().gate.clone();
    gate.lock_owned().await
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// An item as collected, before call times are known.
#[derive(Debug, Clone)]
struct Entry {
    /// The id the saved row gets, made when the entry is created, so saving
    /// twice gives the same row ids and a later delete can find the row.
    saved_id: String,
    /// Ids this item has been seen under (an Ask next question can change id).
    ids: Vec<String>,
    is_card: bool,
    kind: String,
    shown_ms: i64,
    question: String,
    lead: String,
    bullets: Vec<String>,
    why: String,
    source: String,
    phase: String,
    changed_lines: Vec<String>,
    answer: String,
    answered_how: String,
    answered_ms: Option<i64>,
    /// To-do entries only: the call times arrive already on the recording's
    /// audio scale, so they are kept as given and never derived from `shown_ms`.
    todo_call_time: Option<f64>,
    todo_answered_call_time: Option<f64>,
    owner: String,
    owner_name: String,
    due: String,
}

impl Entry {
    fn blank(kind: &str, is_card: bool, id: &str, shown_ms: i64) -> Self {
        Entry {
            saved_id: Uuid::new_v4().to_string(),
            ids: vec![id.to_string()],
            is_card,
            kind: kind.to_string(),
            shown_ms,
            question: String::new(),
            lead: String::new(),
            bullets: Vec::new(),
            why: String::new(),
            source: String::new(),
            phase: String::new(),
            changed_lines: Vec::new(),
            answer: String::new(),
            answered_how: String::new(),
            answered_ms: None,
            todo_call_time: None,
            todo_answered_call_time: None,
            owner: String::new(),
            owner_name: String::new(),
            due: String::new(),
        }
    }
}

#[derive(Debug, Default)]
pub struct HistoryCollector {
    /// When the session opened, epoch ms: the fallback recording start.
    opened_ms: i64,
    /// First-seen order, which breaks call-time ties.
    entries: Vec<Entry>,
    /// Live ids Joseph deleted this session. No observe path brings one back.
    deleted: Vec<String>,
    /// The meeting these entries were last saved for, so a delete after the
    /// save can reach the saved rows.
    saved_meeting_id: Option<String>,
    /// The Brief as it last stood this session (from the asks snapshots and
    /// from `set_brief`); saved with the meeting.
    brief: String,
    /// Bumped by every delete, never reset: a note draft that started before a
    /// delete knows its text may still name the deleted item.
    delete_gen: u64,
    /// The items write gate (see `lock_items_gate`). Lives here so the one
    /// managed collector handle carries it; never reset.
    gate: Arc<tokio::sync::Mutex<()>>,
}

fn card_kind(kind: CardKind) -> &'static str {
    match kind {
        CardKind::Answer => "answer",
        CardKind::Ask => "ask",
        CardKind::Explain => "explain",
        CardKind::Catchup => "catchup",
    }
}

fn how_label(how: AnswerHow) -> &'static str {
    match how {
        AnswerHow::Call => "call",
        AnswerHow::Chat => "chat",
        AnswerHow::You => "you",
    }
}

/// Lowercase, whitespace collapsed, trailing `?.!` trimmed.
pub fn normalize_question(text: &str) -> String {
    let lower = text.to_lowercase();
    let collapsed = lower.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.trim_end_matches(|c| matches!(c, '?' | '.' | '!')).trim_end().to_string()
}

impl HistoryCollector {
    /// A new session opened: forget the last one.
    pub fn reset(&mut self, opened_ms: i64) {
        self.opened_ms = opened_ms;
        self.entries.clear();
        self.deleted.clear();
        self.saved_meeting_id = None;
        self.brief.clear();
    }

    /// The Brief changed (or was found at session start): the latest wins.
    pub fn set_brief(&mut self, brief: &str) {
        self.brief = brief.to_string();
    }

    pub fn brief(&self) -> &str {
        &self.brief
    }

    /// Deletes every entry that was seen under one of `ids` and remembers all
    /// the ids it was seen under (and `ids` themselves), so a card still
    /// drafting, or a question or to-do re-sent under the same id, does not
    /// come back. Returns the removed entries' `saved_id`s.
    pub fn delete(&mut self, ids: &[String]) -> Vec<String> {
        let mut saved = Vec::new();
        let mut gone: Vec<String> = Vec::new();
        self.entries.retain(|e| {
            if e.ids.iter().any(|x| ids.contains(x)) {
                saved.push(e.saved_id.clone());
                gone.extend(e.ids.iter().cloned());
                false
            } else {
                true
            }
        });
        let mut changed = !saved.is_empty();
        for id in gone.into_iter().chain(ids.iter().cloned()) {
            if !self.deleted.contains(&id) {
                self.deleted.push(id);
                changed = true;
            }
        }
        if changed {
            self.delete_gen += 1;
        }
        saved
    }

    /// How many deletes this collector has seen; a draft compares it at start
    /// and when it lands.
    pub fn delete_generation(&self) -> u64 {
        self.delete_gen
    }

    /// The `saved_id`s of the entries seen under any of `ids`, without
    /// removing them: a delete finds the rows first and removes the entries
    /// only once the rows are gone.
    pub fn saved_ids_of(&self, ids: &[String]) -> Vec<String> {
        self.entries
            .iter()
            .filter(|e| e.ids.iter().any(|x| ids.contains(x)))
            .map(|e| e.saved_id.clone())
            .collect()
    }

    /// Every live id the entries saved under these row ids were seen under.
    pub fn live_ids_of_saved(&self, saved_ids: &[String]) -> Vec<String> {
        self.entries
            .iter()
            .filter(|e| saved_ids.contains(&e.saved_id))
            .flat_map(|e| e.ids.iter().cloned())
            .collect()
    }

    pub fn is_deleted(&self, id: &str) -> bool {
        self.deleted.iter().any(|d| d == id)
    }

    /// Every live id deleted this session.
    pub fn deleted_ids(&self) -> Vec<String> {
        self.deleted.clone()
    }

    /// The meeting the collected items were saved for, if they were.
    pub fn saved_meeting_id(&self) -> Option<String> {
        self.saved_meeting_id.clone()
    }

    /// Deletes the entries that were saved under these row ids, with every
    /// live id they were seen under. For a row deleted from a past meeting's
    /// Assistant tab while its collector is still live. Returns those live ids.
    pub fn delete_saved(&mut self, saved_ids: &[String]) -> Vec<String> {
        let ids = self.live_ids_of_saved(saved_ids);
        self.delete(&ids);
        ids
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// One card emit. The first emit for an id sets when it was shown; every
    /// emit replaces the content, so the last state wins.
    pub fn observe_card(&mut self, card: &CardOut) {
        if self.is_deleted(&card.id) {
            return;
        }
        let idx = match self.entries.iter().position(|e| e.is_card && e.ids[0] == card.id) {
            Some(i) => i,
            None => {
                self.entries.push(Entry::blank(card_kind(card.kind), true, &card.id, card.ts));
                self.entries.len() - 1
            }
        };
        let e = &mut self.entries[idx];
        e.kind = card_kind(card.kind).to_string();
        e.question = card.question.clone();
        e.lead = card.lead.clone();
        e.bullets = card.bullets.clone();
        e.source = card.source.clone();
        e.phase = card.phase.clone();
        e.changed_lines = card.changed_lines.clone();
    }

    /// One Ask next snapshot: every open item, then everything answered.
    pub fn observe_asks(&mut self, out: &AsksOut, now_ms: i64) {
        self.brief = out.brief.clone();
        for item in &out.asks {
            self.observe_open(item, "question", now_ms);
        }
        for item in &out.for_you {
            self.observe_open(item, "for_you", now_ms);
        }
        for done in &out.answered {
            self.observe_answered(done);
        }
        self.observe_todos(&out.todos, &out.dismissed_todos);
    }

    /// The to-dos of one emit: a dismissed id is dropped for good (it was a
    /// wrong pick-up), every other id is upserted with the latest state. An
    /// id missing from `todos` is left alone, so an empty emit removes nothing.
    /// An id not seen before still joins the entry with the same owner and
    /// normalized text: a to-do re-said after the assistant was switched off
    /// and on comes from a new lane with a new id, and updates the earlier
    /// entry (keeping when it was first said) instead of adding a second.
    fn observe_todos(&mut self, todos: &[TodoItem], dismissed: &[String]) {
        self.entries.retain(|e| !(e.kind == "todo" && e.ids.iter().any(|x| dismissed.contains(x))));
        let deleted = self.deleted.clone();
        for t in todos.iter().filter(|t| !dismissed.contains(&t.id) && !deleted.contains(&t.id)) {
            let owner = match t.owner {
                TodoOwner::You => "you",
                TodoOwner::Them => "them",
            };
            let by_id = self.entries.iter().position(|e| e.kind == "todo" && e.ids.contains(&t.id));
            let norm = normalize_question(&t.text);
            let by_text = || {
                self.entries
                    .iter()
                    .position(|e| e.kind == "todo" && e.owner == owner && !norm.is_empty() && normalize_question(&e.lead) == norm)
            };
            let (idx, fresh) = match by_id {
                Some(i) => (i, false),
                None => match by_text() {
                    Some(i) => {
                        self.entries[i].ids.push(t.id.clone());
                        (i, false)
                    }
                    None => {
                        self.entries.push(Entry::blank("todo", false, &t.id, t.at));
                        (self.entries.len() - 1, true)
                    }
                },
            };
            let merged = !fresh && !self.entries[idx].ids.is_empty() && self.entries[idx].ids[0] != t.id;
            let e = &mut self.entries[idx];
            if !merged {
                e.shown_ms = t.at;
                e.todo_call_time = Some(t.call_time);
            }
            e.lead = t.text.clone();
            e.source = match t.origin {
                TodoOrigin::Call => "call",
                TodoOrigin::Typed => "typed",
            }
            .to_string();
            e.owner = owner.to_string();
            e.owner_name = t.who.clone();
            e.due = t.due.clone();
            match &t.done {
                Some(d) => {
                    e.answer = d.how.clone();
                    e.answered_how = "call".to_string();
                    e.todo_answered_call_time = Some(d.call_time);
                }
                // A merged later lane never un-does an earlier done state.
                None if !merged => {
                    e.answer.clear();
                    e.answered_how.clear();
                    e.todo_answered_call_time = None;
                }
                None => {}
            }
        }
    }

    /// The entry for an id seen before, else one in the same `kind` with the
    /// same wording: a gap question and a For-you question never merge.
    fn find_question(&self, id: &str, question: &str, kind: &str) -> Option<usize> {
        if !id.is_empty() {
            if let Some(i) = self
                .entries
                .iter()
                .position(|e| !e.is_card && e.kind != "todo" && e.ids.iter().any(|x| x == id))
            {
                return Some(i);
            }
        }
        let norm = normalize_question(question);
        if norm.is_empty() {
            return None;
        }
        self.entries
            .iter()
            .position(|e| !e.is_card && e.kind == kind && normalize_question(&e.question) == norm)
    }

    fn observe_open(&mut self, item: &AskItem, kind: &str, now_ms: i64) {
        if self.is_deleted(&item.id) {
            return;
        }
        let idx = match self.find_question(&item.id, &item.question, kind) {
            Some(i) => i,
            None => {
                self.entries.push(Entry::blank(kind, false, &item.id, now_ms));
                self.entries.len() - 1
            }
        };
        let e = &mut self.entries[idx];
        if !e.ids.contains(&item.id) {
            e.ids.push(item.id.clone());
        }
        e.kind = kind.to_string();
        e.question = item.question.clone();
        e.why = item.why.clone();
    }

    fn observe_answered(&mut self, done: &AnsweredItem) {
        if self.is_deleted(&done.id) {
            return;
        }
        let kind = if matches!(done.how, AnswerHow::You) { "for_you" } else { "question" };
        let idx = match self.find_question(&done.id, &done.question, kind) {
            Some(i) => i,
            None => {
                let mut e = Entry::blank(kind, false, &done.id, done.at);
                e.question = done.question.clone();
                self.entries.push(e);
                self.entries.len() - 1
            }
        };
        let e = &mut self.entries[idx];
        if !e.ids.contains(&done.id) {
            e.ids.push(done.id.clone());
        }
        e.answer = done.answer.clone();
        e.answered_how = how_label(done.how).to_string();
        e.answered_ms = Some(done.at);
    }

    /// The items to save: call times against `start_ms`, in call-time order
    /// (ties keep first-seen order), cards with an empty lead dropped. Each
    /// item's id is its entry's `saved_id`, a uuid made when the entry was
    /// created: stable across saves and unique across meetings.
    pub fn finalize(&self, start_ms: i64) -> Vec<AssistantItem> {
        let secs = |ms: i64| ((ms - start_ms).max(0) as f64) / 1000.0;
        let mut kept: Vec<&Entry> = self
            .entries
            .iter()
            .filter(|e| !(e.is_card && e.lead.trim().is_empty()))
            .collect();
        let call_time = |e: &Entry| e.todo_call_time.unwrap_or_else(|| secs(e.shown_ms));
        // Ties (for example items shown before the recording start, which
        // clamp to 0) fall back to when they were shown; stable after that,
        // so equal ones keep first-seen order.
        kept.sort_by(|a, b| call_time(a).total_cmp(&call_time(b)).then(a.shown_ms.cmp(&b.shown_ms)));
        kept.into_iter()
            .map(|e| AssistantItem {
                id: e.saved_id.clone(),
                kind: e.kind.clone(),
                call_time: call_time(e),
                shown_at: Utc
                    .timestamp_millis_opt(e.shown_ms)
                    .single()
                    .unwrap_or_else(Utc::now)
                    .to_rfc3339_opts(SecondsFormat::Millis, true),
                question: e.question.clone(),
                lead: e.lead.clone(),
                bullets: e.bullets.clone(),
                why: e.why.clone(),
                source: e.source.clone(),
                phase: e.phase.clone(),
                changed_lines: e.changed_lines.clone(),
                answer: e.answer.clone(),
                answered_how: e.answered_how.clone(),
                answered_call_time: e.todo_answered_call_time.or(e.answered_ms.map(secs)),
                owner: e.owner.clone(),
                owner_name: e.owner_name.clone(),
                due: e.due.clone(),
            })
            .collect()
    }

    pub fn opened_ms(&self) -> i64 {
        self.opened_ms
    }
}

// ---------------------------------------------------------------------
// Saving
// ---------------------------------------------------------------------

/// The recording start from `<folder>/metadata.json` (`created_at`), if
/// the file is there and readable.
pub fn recording_start_from_folder(folder: &Path) -> Option<DateTime<Utc>> {
    let raw = std::fs::read_to_string(folder.join("metadata.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let created = value.get("created_at")?.as_str()?;
    DateTime::parse_from_rfc3339(created).ok().map(|d| d.with_timezone(&Utc))
}

fn folder_file(folder: &Path) -> std::path::PathBuf {
    folder.join("assistant.json")
}

/// Writes `<folder>/assistant.json` atomically (temp file, then rename).
pub fn write_folder_file(
    folder: &Path,
    meeting_id: &str,
    recording_started_ms: i64,
    items: &[AssistantItem],
    brief: &str,
) -> std::io::Result<()> {
    let started = Utc
        .timestamp_millis_opt(recording_started_ms)
        .single()
        .unwrap_or_else(Utc::now)
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    let doc = serde_json::json!({
        "version": 1,
        "meetingId": meeting_id,
        "recordingStartedAt": started,
        "brief": brief,
        "items": items,
    });
    let text = serde_json::to_string_pretty(&doc).map_err(std::io::Error::other)?;
    let tmp = folder.join("assistant.json.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, folder_file(folder))
}

/// A saved meeting's transcript text, one line per transcripts row, ordered
/// by where each line sits in the recording (audio_start_time, rows without
/// one last, then timestamp). Text only: no times, no speakers. Empty when
/// the meeting has no rows.
pub async fn saved_transcript(pool: &SqlitePool, meeting_id: &str) -> Result<String, String> {
    let lines = sqlx::query_scalar::<_, String>(
        "SELECT transcript FROM transcripts WHERE meeting_id = ? ORDER BY audio_start_time IS NULL, audio_start_time, timestamp",
    )
    .bind(meeting_id)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(lines.join("\n"))
}

pub async fn folder_path_of(pool: &SqlitePool, meeting_id: &str) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>("SELECT folder_path FROM meetings WHERE id = ?")
        .bind(meeting_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .flatten()
        .filter(|p| !p.trim().is_empty())
}

/// The collector as the save saw it, taken under the lock in one step.
pub struct SaveSnapshot {
    opened_ms: i64,
    entries: HistoryCollector,
}

/// What the first half of a save wrote: the rows, and where and against what
/// start `assistant.json` goes.
pub struct WrittenRows {
    items: Vec<AssistantItem>,
    folder: Option<std::path::PathBuf>,
    start_ms: i64,
    brief: String,
}

/// Step 1 of a save: copy the collector.
pub fn snapshot_for_save(history: &HistoryHandle) -> SaveSnapshot {
    let c = history.lock().unwrap();
    SaveSnapshot { opened_ms: c.opened_ms(), entries: c.clone_entries() }
}

/// Step 2 of a save: write the brief and replace the meeting's rows from the
/// snapshot. Nothing in the collector changes. No items writes no rows.
pub async fn write_rows(pool: &SqlitePool, meeting_id: &str, snapshot: &SaveSnapshot) -> Result<WrittenRows, String> {
    // The brief goes in first: it is kept even when no item was shown.
    let brief = snapshot.entries.brief().to_string();
    let none = |brief: String| WrittenRows { items: Vec::new(), folder: None, start_ms: 0, brief };
    let has_row = AssistantMetaRepository::get(pool, meeting_id)
        .await
        .map_err(|e| e.to_string())?
        .is_some();
    if has_row || !brief.is_empty() {
        AssistantMetaRepository::set_brief(pool, meeting_id, &brief)
            .await
            .map_err(|e| e.to_string())?;
    }
    if snapshot.entries.is_empty() {
        return Ok(none(brief));
    }
    let folder = folder_path_of(pool, meeting_id).await.map(std::path::PathBuf::from);
    let start_ms = folder
        .as_deref()
        .and_then(recording_start_from_folder)
        .map(|d| d.timestamp_millis())
        .unwrap_or(snapshot.opened_ms);
    let items = snapshot.entries.finalize(start_ms);
    if items.is_empty() {
        return Ok(none(brief));
    }
    AssistantItemsRepository::replace_for_meeting(pool, meeting_id, &items)
        .await
        .map_err(|e| e.to_string())?;
    Ok(WrittenRows { items, folder, start_ms, brief })
}

/// Step 3 of a save, run with the items gate held. With the gate held no
/// delete runs between the snapshot and here, so the rows written are the
/// collector's current items; an entry that left the collector anyway (a
/// caller that drove the halves without the gate) has its row deleted again.
/// The collector records the meeting first (so a delete from here on reaches
/// the rows itself), also when a later step fails; a collector reset meanwhile
/// (a new session opened) is left alone: the new session never gets the old
/// meeting's id. Then `assistant.json` is written from the rows that stayed.
/// Returns how many rows stayed.
pub async fn finish_save(
    pool: &SqlitePool,
    history: &HistoryHandle,
    meeting_id: &str,
    snapshot: &SaveSnapshot,
    written: WrittenRows,
) -> Result<u32, String> {
    let WrittenRows { mut items, folder, start_ms, brief } = written;
    let had_rows = !items.is_empty();
    let stale: Vec<String> = {
        let mut c = history.lock().unwrap();
        if c.opened_ms() != snapshot.opened_ms {
            Vec::new()
        } else {
            c.saved_meeting_id = Some(meeting_id.to_string());
            items
                .iter()
                .filter(|i| !c.entries.iter().any(|e| e.saved_id == i.id))
                .map(|i| i.id.clone())
                .collect()
        }
    };
    if !stale.is_empty() {
        AssistantItemsRepository::delete_items(pool, meeting_id, &stale)
            .await
            .map_err(|e| e.to_string())?;
        items.retain(|i| !stale.contains(&i.id));
    }
    if had_rows {
        if let Some(folder) = folder.filter(|f| f.is_dir()) {
            if items.is_empty() {
                remove_folder_file(&folder);
            } else if let Err(e) = write_folder_file(&folder, meeting_id, start_ms, &items, &brief) {
                log::warn!("assistant: could not write assistant.json for {}: {}", meeting_id, e);
            }
        }
    }
    Ok(items.len() as u32)
}

/// Saves the collector's items for `meeting_id`: replaces the meeting's rows
/// and writes `assistant.json` into its folder. No items saves no rows, but
/// the meeting is still recorded on the collector. A folder write failure is
/// logged and the rows stay. Holds the items gate from the snapshot through
/// the `assistant.json` write.
pub async fn save_for_meeting(
    pool: &SqlitePool,
    history: &HistoryHandle,
    meeting_id: &str,
) -> Result<u32, String> {
    let _gate = lock_items_gate(history).await;
    let snapshot = snapshot_for_save(history);
    let written = write_rows(pool, meeting_id, &snapshot).await?;
    finish_save(pool, history, meeting_id, &snapshot, written).await
}

/// Deletes the meeting's rows and its `assistant.json`; returns the rows
/// deleted. Holds the items gate.
pub async fn delete_for_meeting(pool: &SqlitePool, history: &HistoryHandle, meeting_id: &str) -> Result<u32, String> {
    let _gate = lock_items_gate(history).await;
    let folder = folder_path_of(pool, meeting_id).await;
    let n = AssistantItemsRepository::delete_for_meeting(pool, meeting_id)
        .await
        .map_err(|e| e.to_string())?;
    if let Some(folder) = folder {
        remove_folder_file(Path::new(&folder));
    }
    Ok(n)
}

/// The one step every delete goes through once its rows are gone from the
/// database, and the step a retry runs again: it rebuilds the files from the
/// meeting's CURRENT remaining rows every time it is called, even when nothing
/// was deleted this call (a first call whose rows went but whose read failed
/// is repaired by calling it again). `deleted` are the rows removed this call
/// and are used only to take their questions off the note's Open questions.
/// `assistant.json` is rewritten from the remaining rows with its old
/// `recordingStartedAt`, and removed when none remain. A meeting with no
/// folder on disk has no file. A meeting already filed in the vault also has
/// its note rewritten and committed; a vault failure is only logged. Call it
/// with the items gate held.
pub async fn after_items_deleted(
    pool: &SqlitePool,
    meeting_id: &str,
    deleted: &[AssistantItem],
) -> Result<(), String> {
    let remaining = AssistantItemsRepository::list_for_meeting(pool, meeting_id)
        .await
        .map_err(|e| e.to_string())?;
    refile_vault_note(pool, meeting_id, &remaining, deleted).await;
    let Some(folder) = folder_path_of(pool, meeting_id).await.map(std::path::PathBuf::from) else {
        return Ok(());
    };
    if !folder.is_dir() {
        return Ok(());
    }
    if remaining.is_empty() {
        remove_folder_file(&folder);
        return Ok(());
    }
    let start_ms = recording_start_ms_from_file(&folder)
        .or_else(|| recording_start_from_folder(&folder).map(|d| d.timestamp_millis()))
        .or_else(|| {
            // No file, no metadata: the first remaining item's show time less
            // its call time is the start it was saved against.
            let first = &remaining[0];
            DateTime::parse_from_rfc3339(&first.shown_at)
                .ok()
                .map(|d| d.timestamp_millis() - (first.call_time * 1000.0).round() as i64)
        })
        .unwrap_or_else(now_ms);
    let brief = AssistantMetaRepository::get(pool, meeting_id)
        .await
        .map_err(|e| e.to_string())?
        .map(|m| m.brief)
        .unwrap_or_default();
    if let Err(e) = write_folder_file(&folder, meeting_id, start_ms, &remaining, &brief) {
        log::warn!("assistant: could not rewrite assistant.json for {}: {}", meeting_id, e);
    }
    Ok(())
}

/// Rewrites the meeting's filed vault note from its remaining rows, when it was
/// filed and the file is still there. Never fails the delete: a problem is logged.
async fn refile_vault_note(pool: &SqlitePool, meeting_id: &str, remaining: &[AssistantItem], deleted: &[AssistantItem]) {
    let meta = match AssistantMetaRepository::get(pool, meeting_id).await {
        Ok(m) => m,
        Err(e) => {
            log::warn!("assistant: could not read the vault record of {}: {}", meeting_id, e);
            return;
        }
    };
    let Some(note_path) = meta.and_then(|m| m.vault_note_path) else {
        return;
    };
    let dry_run = std::env::var("ASSISTANT_DRY_RUN").ok().as_deref() == Some("1");
    if let Err(e) = super::note::refile(Path::new(&note_path), remaining, deleted, dry_run) {
        log::warn!("assistant: vault note {} not updated after the delete: {}", note_path, e);
    }
}

/// `recordingStartedAt` of an existing `<folder>/assistant.json`, in epoch ms.
fn recording_start_ms_from_file(folder: &Path) -> Option<i64> {
    let raw = std::fs::read_to_string(folder_file(folder)).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let started = value.get("recordingStartedAt")?.as_str()?;
    DateTime::parse_from_rfc3339(started).ok().map(|d| d.timestamp_millis())
}

/// The first half of a saved-row delete: removes the rows of `meeting_id` with
/// these ids and returns how many went and the rows themselves. Ids of other
/// meetings or unknown ids are ignored. An Err means no row was removed. The
/// caller then runs `after_items_deleted` (also when it fails, to finish its
/// own bookkeeping first). Call it with the items gate held.
pub async fn delete_saved_rows(
    pool: &SqlitePool,
    meeting_id: &str,
    ids: &[String],
) -> Result<(u32, Vec<AssistantItem>), String> {
    if ids.is_empty() {
        return Ok((0, Vec::new()));
    }
    let gone: Vec<AssistantItem> = AssistantItemsRepository::list_for_meeting(pool, meeting_id)
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|i| ids.contains(&i.id))
        .collect();
    let n = AssistantItemsRepository::delete_items(pool, meeting_id, ids)
        .await
        .map_err(|e| e.to_string())?;
    Ok((n, gone))
}

/// Deletes the saved rows of `meeting_id` with these ids, then runs the shared
/// after-delete step. Returns how many rows went. The caller holds the items
/// gate.
pub async fn delete_saved_items(
    pool: &SqlitePool,
    meeting_id: &str,
    ids: &[String],
) -> Result<u32, String> {
    let (n, gone) = delete_saved_rows(pool, meeting_id, ids).await?;
    after_items_deleted(pool, meeting_id, &gone).await?;
    Ok(n)
}

/// Removes `<folder>/assistant.json` and nothing else in the folder. A
/// missing file is fine; a failure is logged.
pub fn remove_folder_file(folder: &Path) {
    let file = folder_file(folder);
    match std::fs::remove_file(&file) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => log::warn!("assistant: could not remove {}: {}", file.display(), e),
    }
}

impl HistoryCollector {
    fn clone_entries(&self) -> HistoryCollector {
        HistoryCollector {
            opened_ms: self.opened_ms,
            entries: self.entries.clone(),
            deleted: self.deleted.clone(),
            saved_meeting_id: self.saved_meeting_id.clone(),
            brief: self.brief.clone(),
            delete_gen: self.delete_gen,
            gate: self.gate.clone(),
        }
    }
}

/// Used by the card emitter and the ask hooks.
pub fn record_card(history: &HistoryHandle, card: &CardOut) {
    history.lock().unwrap().observe_card(card);
}

pub fn record_asks(history: &HistoryHandle, out: &AsksOut) {
    history.lock().unwrap().observe_asks(out, now_ms());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::repositories::assistant_items::tests::{add_meeting, test_pool};

    fn card(id: &str, phase: &str, lead: &str, ts: i64) -> CardOut {
        CardOut {
            id: id.into(),
            kind: CardKind::Answer,
            question: "Q?".into(),
            lead: lead.into(),
            bullets: vec!["b".into()],
            source: "s".into(),
            phase: phase.into(),
            changed_lines: vec![],
            ts,
        }
    }

    fn ask(id: &str, q: &str) -> AskItem {
        AskItem { id: id.into(), question: q.into(), why: "w".into() }
    }

    fn asks_out(asks: Vec<AskItem>, for_you: Vec<AskItem>, answered: Vec<AnsweredItem>) -> AsksOut {
        AsksOut {
            state: "idle".into(),
            asks,
            for_you,
            answered,
            updated_at: None,
            brief: String::new(),
            checked: true,
            checking: false,
            changed: vec![],
            todos: vec![],
            dismissed_todos: vec![],
        }
    }

    fn asks_with_brief(brief: &str, asks: Vec<AskItem>) -> AsksOut {
        let mut out = asks_out(asks, vec![], vec![]);
        out.brief = brief.into();
        out
    }

    #[tokio::test]
    async fn latest_brief_is_saved_to_the_row_and_the_file() {
        let pool = test_pool().await;
        let dir = tempfile::tempdir().unwrap();
        add_meeting(&pool, "m1", Some(dir.path().to_str().unwrap())).await;
        let h = new_handle();
        h.lock().unwrap().reset(0);
        record_asks(&h, &asks_with_brief("PNC sync", vec![ask("a1", "One?")]));
        record_asks(&h, &asks_with_brief("PNC sync with Jim", vec![ask("a1", "One?")]));
        assert_eq!(save_for_meeting(&pool, &h, "m1").await.unwrap(), 1);
        let meta = AssistantMetaRepository::get(&pool, "m1").await.unwrap().unwrap();
        assert_eq!(meta.brief, "PNC sync with Jim");
        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("assistant.json")).unwrap()).unwrap();
        assert_eq!(doc["brief"], "PNC sync with Jim");
        assert_eq!(doc["version"], 1);
    }

    #[tokio::test]
    async fn a_brief_with_no_items_is_still_saved() {
        let pool = test_pool().await;
        add_meeting(&pool, "m1", None).await;
        let h = new_handle();
        h.lock().unwrap().reset(0);
        h.lock().unwrap().set_brief("PNC sync");
        assert_eq!(save_for_meeting(&pool, &h, "m1").await.unwrap(), 0);
        assert_eq!(AssistantMetaRepository::get(&pool, "m1").await.unwrap().unwrap().brief, "PNC sync");
    }

    #[tokio::test]
    async fn empty_brief_and_no_items_makes_no_row() {
        let pool = test_pool().await;
        add_meeting(&pool, "m1", None).await;
        let h = new_handle();
        h.lock().unwrap().reset(0);
        assert_eq!(save_for_meeting(&pool, &h, "m1").await.unwrap(), 0);
        assert_eq!(AssistantMetaRepository::get(&pool, "m1").await.unwrap(), None);
    }

    #[tokio::test]
    async fn resaving_updates_the_brief_and_keeps_the_vault_columns() {
        let pool = test_pool().await;
        add_meeting(&pool, "m1", None).await;
        let h = new_handle();
        h.lock().unwrap().reset(0);
        h.lock().unwrap().set_brief("first");
        save_for_meeting(&pool, &h, "m1").await.unwrap();
        AssistantMetaRepository::set_filed(&pool, "m1", Some("broadcom-pnc-bank"), "/v/n.md", "/v/t.md", "2026-10-21T15:00:00Z")
            .await
            .unwrap();
        h.lock().unwrap().set_brief("second");
        save_for_meeting(&pool, &h, "m1").await.unwrap();
        let m = AssistantMetaRepository::get(&pool, "m1").await.unwrap().unwrap();
        assert_eq!(m.brief, "second");
        assert_eq!(m.vault_project.as_deref(), Some("broadcom-pnc-bank"));
        assert_eq!(m.vault_note_path.as_deref(), Some("/v/n.md"));
        assert_eq!(m.vault_transcript_path.as_deref(), Some("/v/t.md"));
        assert_eq!(m.filed_at.as_deref(), Some("2026-10-21T15:00:00Z"));
    }

    #[tokio::test]
    async fn a_delete_rewrite_keeps_the_brief_in_the_file() {
        let pool = test_pool().await;
        let dir = tempfile::tempdir().unwrap();
        add_meeting(&pool, "m1", Some(dir.path().to_str().unwrap())).await;
        let h = new_handle();
        h.lock().unwrap().reset(0);
        record_asks(&h, &asks_with_brief("PNC sync", vec![ask("a1", "One?"), ask("a2", "Two?")]));
        save_for_meeting(&pool, &h, "m1").await.unwrap();
        let rows = AssistantItemsRepository::list_for_meeting(&pool, "m1").await.unwrap();
        delete_saved_items(&pool, "m1", &[rows[0].id.clone()]).await.unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("assistant.json")).unwrap()).unwrap();
        assert_eq!(doc["brief"], "PNC sync");
        assert_eq!(doc["items"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn reset_clears_the_brief() {
        let mut c = HistoryCollector::default();
        c.set_brief("x");
        c.reset(0);
        assert_eq!(c.brief(), "");
    }

    const START: &str = "2026-10-20T17:32:32.557Z";
    const SHOWN: &str = "2026-10-20T17:34:21.030Z";

    fn ms(s: &str) -> i64 {
        DateTime::parse_from_rfc3339(s).unwrap().timestamp_millis()
    }

    #[test]
    fn call_time_matches_the_worked_example() {
        let mut c = HistoryCollector::default();
        c.reset(0);
        c.observe_card(&card("c1", "checked", "lead", ms(SHOWN)));
        let items = c.finalize(ms(START));
        assert_eq!(items[0].call_time, 108.473);
        assert_eq!(items[0].shown_at, SHOWN);
    }

    #[test]
    fn call_time_never_goes_below_zero() {
        let mut c = HistoryCollector::default();
        c.observe_card(&card("c1", "checked", "lead", 1_000));
        assert_eq!(c.finalize(5_000)[0].call_time, 0.0);
    }

    #[test]
    fn a_card_drafted_then_checked_saves_once_with_checked_content_and_first_time() {
        let mut c = HistoryCollector::default();
        c.observe_card(&card("c1", "drafting", "rough", 10_000));
        c.observe_card(&card("c1", "checked", "final", 30_000));
        let items = c.finalize(0);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].lead, "final");
        assert_eq!(items[0].phase, "checked");
        assert_eq!(items[0].call_time, 10.0);
    }

    #[test]
    fn a_card_with_an_empty_lead_is_not_saved() {
        let mut c = HistoryCollector::default();
        c.observe_card(&card("c1", "drafting", "  ", 10_000));
        assert!(c.finalize(0).is_empty());
    }

    #[test]
    fn the_same_question_under_two_ids_saves_once_with_latest_wording() {
        let mut c = HistoryCollector::default();
        c.observe_asks(&asks_out(vec![ask("a1", "What is the budget?")], vec![], vec![]), 10_000);
        c.observe_asks(&asks_out(vec![ask("a2", "  what is the   BUDGET ")], vec![], vec![]), 20_000);
        let items = c.finalize(0);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].call_time, 10.0);
        assert_eq!(items[0].question, "  what is the   BUDGET ");
        // And a snapshot under the older id still maps to it.
        c.observe_asks(&asks_out(vec![ask("a1", "Something else entirely?")], vec![], vec![]), 30_000);
        assert_eq!(c.finalize(0).len(), 1);
    }

    #[test]
    fn dismissed_questions_stay_and_kinds_map() {
        let mut c = HistoryCollector::default();
        c.observe_asks(&asks_out(vec![ask("a1", "One?")], vec![ask("f1", "Two?")], vec![]), 1_000);
        c.observe_asks(&asks_out(vec![], vec![], vec![]), 2_000);
        let items = c.finalize(0);
        assert_eq!(items.len(), 2);
        assert_eq!((items[0].kind.as_str(), items[0].why.as_str()), ("question", "w"));
        assert_eq!(items[1].kind, "for_you");
    }

    #[test]
    fn an_answered_question_carries_its_answer() {
        let mut c = HistoryCollector::default();
        c.observe_asks(&asks_out(vec![ask("a1", "One?")], vec![], vec![]), 1_000);
        let done = AnsweredItem {
            id: "a1".into(),
            question: "One?".into(),
            answer: "Yes".into(),
            how: AnswerHow::Call,
            at: 61_500,
        };
        c.observe_asks(&asks_out(vec![], vec![], vec![done]), 62_000);
        let items = c.finalize(0);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].answer, "Yes");
        assert_eq!(items[0].answered_how, "call");
        assert_eq!(items[0].answered_call_time, Some(61.5));
        assert_eq!(items[0].call_time, 1.0);
    }

    #[test]
    fn an_answer_with_no_match_becomes_its_own_item_shown_at_the_answer_time() {
        let mut c = HistoryCollector::default();
        let done = AnsweredItem {
            id: "gone".into(),
            question: "Typed?".into(),
            answer: "Mine".into(),
            how: AnswerHow::You,
            at: 40_000,
        };
        c.observe_asks(&asks_out(vec![], vec![], vec![done.clone()]), 99_000);
        c.observe_asks(&asks_out(vec![], vec![], vec![done]), 99_500);
        let items = c.finalize(0);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kind, "for_you");
        assert_eq!(items[0].call_time, 40.0);
        assert_eq!(items[0].answered_how, "you");
    }

    #[test]
    fn items_come_out_in_call_time_order_with_ties_in_first_seen_order() {
        let mut c = HistoryCollector::default();
        c.observe_card(&card("late", "checked", "L", 9_000));
        c.observe_card(&card("tie1", "checked", "T1", 5_000));
        c.observe_card(&card("tie2", "checked", "T2", 5_000));
        let leads: Vec<_> = c.finalize(0).into_iter().map(|i| i.lead).collect();
        assert_eq!(leads, vec!["T1", "T2", "L"]);
    }

    #[test]
    fn a_session_reopen_empties_the_collector() {
        let mut c = HistoryCollector::default();
        c.observe_card(&card("c1", "checked", "lead", 1_000));
        c.reset(7);
        assert!(c.is_empty());
        assert_eq!(c.opened_ms(), 7);
    }

    #[test]
    fn same_wording_in_a_different_kind_stays_two_items() {
        let mut c = HistoryCollector::default();
        c.reset(0);
        c.observe_asks(&asks_out(vec![ask("a1", "Is pricing in scope?")], vec![], vec![]), 1_000);
        // A For-you question with the same wording but a new id.
        c.observe_asks(
            &asks_out(vec![ask("a1", "Is pricing in scope?")], vec![ask("y1", "is pricing in scope")], vec![]),
            2_000,
        );
        let items = c.finalize(0);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].kind, "question");
        assert_eq!(items[1].kind, "for_you");
        // Same kind, same wording, new id still merges.
        c.observe_asks(&asks_out(vec![ask("a2", "Is pricing in scope")], vec![], vec![]), 3_000);
        let items = c.finalize(0);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].kind, "question");
        assert_eq!(items[1].kind, "for_you");
    }

    #[test]
    fn removing_the_folder_file_leaves_everything_else() {
        let dir = tempfile::tempdir().unwrap();
        remove_folder_file(dir.path()); // missing file: fine
        std::fs::write(dir.path().join("assistant.json"), "{}").unwrap();
        std::fs::write(dir.path().join("metadata.json"), "{}").unwrap();
        std::fs::write(dir.path().join("audio.mp4"), "x").unwrap();
        remove_folder_file(dir.path());
        assert!(!dir.path().join("assistant.json").exists());
        assert!(dir.path().join("metadata.json").exists());
        assert!(dir.path().join("audio.mp4").exists());
    }

    fn seeded() -> HistoryHandle {
        let h = new_handle();
        h.lock().unwrap().reset(ms(START));
        record_card(&h, &card("c1", "checked", "lead", ms(SHOWN)));
        h
    }

    #[tokio::test]
    async fn save_writes_rows_and_the_folder_file_using_metadata_created_at() {
        let pool = test_pool().await;
        let dir = tempfile::tempdir().unwrap();
        // The collector opened a minute late; metadata.json has the true start.
        std::fs::write(
            dir.path().join("metadata.json"),
            format!("{{\"created_at\":\"{}\"}}", START),
        )
        .unwrap();
        add_meeting(&pool, "m1", Some(dir.path().to_str().unwrap())).await;
        let h = new_handle();
        h.lock().unwrap().reset(ms(START) + 60_000);
        record_card(&h, &card("c1", "checked", "lead", ms(SHOWN)));

        assert_eq!(save_for_meeting(&pool, &h, "m1").await.unwrap(), 1);
        let rows = AssistantItemsRepository::list_for_meeting(&pool, "m1").await.unwrap();
        assert_eq!(rows[0].call_time, 108.473);
        let file: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("assistant.json")).unwrap()).unwrap();
        assert_eq!(file["version"], 1);
        assert_eq!(file["meetingId"], "m1");
        assert_eq!(file["recordingStartedAt"], START);
        assert_eq!(file["items"][0]["callTime"], 108.473);
        assert_eq!(file["items"][0]["lead"], "lead");
        assert!(!dir.path().join("assistant.json.tmp").exists());

        // Saving again replaces, never duplicates.
        assert_eq!(save_for_meeting(&pool, &h, "m1").await.unwrap(), 1);
        assert_eq!(AssistantItemsRepository::list_for_meeting(&pool, "m1").await.unwrap().len(), 1);

        // Delete removes rows and the file.
        assert_eq!(delete_for_meeting(&pool, &h, "m1").await.unwrap(), 1);
        assert!(AssistantItemsRepository::list_for_meeting(&pool, "m1").await.unwrap().is_empty());
        assert!(!dir.path().join("assistant.json").exists());
    }

    #[tokio::test]
    async fn without_metadata_the_session_open_time_is_the_start() {
        let pool = test_pool().await;
        let dir = tempfile::tempdir().unwrap();
        add_meeting(&pool, "m1", Some(dir.path().to_str().unwrap())).await;
        let h = seeded();
        save_for_meeting(&pool, &h, "m1").await.unwrap();
        let rows = AssistantItemsRepository::list_for_meeting(&pool, "m1").await.unwrap();
        assert_eq!(rows[0].call_time, 108.473);
    }

    #[tokio::test]
    async fn no_items_saves_nothing_and_writes_no_file() {
        let pool = test_pool().await;
        let dir = tempfile::tempdir().unwrap();
        add_meeting(&pool, "m1", Some(dir.path().to_str().unwrap())).await;
        let h = new_handle();
        assert_eq!(save_for_meeting(&pool, &h, "m1").await.unwrap(), 0);
        assert!(!dir.path().join("assistant.json").exists());
    }

    #[tokio::test]
    async fn a_missing_folder_still_keeps_the_rows() {
        let pool = test_pool().await;
        add_meeting(&pool, "m1", Some("/nonexistent/meetily-test-folder")).await;
        let h = seeded();
        assert_eq!(save_for_meeting(&pool, &h, "m1").await.unwrap(), 1);
        assert_eq!(AssistantItemsRepository::list_for_meeting(&pool, "m1").await.unwrap().len(), 1);
        // And no folder at all.
        add_meeting(&pool, "m2", None).await;
        // Row ids are unique across meetings, so a second meeting is a second collector.
        assert_eq!(save_for_meeting(&pool, &seeded(), "m2").await.unwrap(), 1);
    }

    #[tokio::test]
    async fn a_failing_folder_write_logs_and_keeps_the_rows() {
        let pool = test_pool().await;
        let dir = tempfile::tempdir().unwrap();
        // A directory where the temp file goes makes the write fail.
        std::fs::create_dir(dir.path().join("assistant.json.tmp")).unwrap();
        add_meeting(&pool, "m1", Some(dir.path().to_str().unwrap())).await;
        let h = seeded();
        assert_eq!(save_for_meeting(&pool, &h, "m1").await.unwrap(), 1);
        assert_eq!(AssistantItemsRepository::list_for_meeting(&pool, "m1").await.unwrap().len(), 1);
    }

    fn todo(id: &str, owner: TodoOwner, text: &str, who: &str, due: &str, call_time: f64, at: i64) -> TodoItem {
        TodoItem {
            id: id.into(),
            text: text.into(),
            owner,
            who: who.into(),
            due: due.into(),
            origin: TodoOrigin::Call,
            call_time,
            at,
            done: None,
        }
    }

    fn with_todos(todos: Vec<TodoItem>, dismissed: Vec<&str>) -> AsksOut {
        let mut out = asks_out(vec![], vec![], vec![]);
        out.todos = todos;
        out.dismissed_todos = dismissed.into_iter().map(String::from).collect();
        out
    }

    fn collected_todos() -> HistoryCollector {
        let mut c = HistoryCollector::default();
        c.reset(0);
        let t1 = todo("t1", TodoOwner::You, "Send the design doc", "", "By Friday", 2405.0, 2_405_000);
        let t2 = todo("t2", TodoOwner::Them, "Send the export", "Marcus", "Monday", 2430.5, 2_430_500);
        c.observe_asks(&with_todos(vec![t2.clone(), t1.clone()], vec![]), 2_431_000);
        let mut t1_done = t1;
        t1_done.done = Some(super::super::todo_list::TodoDone {
            how: "said he sent it".into(),
            call_time: 2530.0,
            at: 2_530_000,
        });
        c.observe_asks(&with_todos(vec![t1_done], vec!["t2"]), 2_531_000);
        c
    }

    #[test]
    fn a_done_todo_saves_once_and_a_dismissed_one_never_does() {
        let items = collected_todos().finalize(1_000_000);
        assert_eq!(items.len(), 1);
        let t = &items[0];
        assert_eq!(t.kind, "todo");
        assert_eq!(t.lead, "Send the design doc");
        assert_eq!(t.call_time, 2405.0); // kept as given, not recomputed from `at`
        assert_eq!((t.owner.as_str(), t.owner_name.as_str(), t.due.as_str()), ("you", "", "By Friday"));
        assert_eq!(t.source, "call");
        assert_eq!(t.answer, "said he sent it");
        assert_eq!(t.answered_how, "call");
        assert_eq!(t.answered_call_time, Some(2530.0));
        assert!(t.question.is_empty() && t.why.is_empty() && t.phase.is_empty());
        assert!(t.bullets.is_empty() && t.changed_lines.is_empty());
    }

    #[test]
    fn an_empty_todos_emit_removes_nothing() {
        let mut c = collected_todos();
        c.observe_asks(&with_todos(vec![], vec![]), 3_000_000);
        assert_eq!(c.finalize(0).len(), 1);
    }

    #[test]
    fn an_open_todo_saves_with_no_answer_and_typed_origin() {
        let mut c = HistoryCollector::default();
        let mut t = todo("t1", TodoOwner::Them, "Send the export", "Marcus", "Monday", 2430.5, 2_430_500);
        t.origin = TodoOrigin::Typed;
        c.observe_asks(&with_todos(vec![t], vec![]), 0);
        let items = c.finalize(0);
        assert_eq!((items[0].source.as_str(), items[0].owner.as_str(), items[0].owner_name.as_str()), ("typed", "them", "Marcus"));
        assert_eq!((items[0].answer.as_str(), items[0].answered_how.as_str(), items[0].answered_call_time), ("", "", None));
    }

    #[test]
    fn a_todo_re_said_after_the_assistant_is_switched_off_and_on_saves_once() {
        let mut c = HistoryCollector::default();
        c.reset(0);
        let first = todo("t1", TodoOwner::You, "Send the design doc", "", "", 2405.0, 2_405_000);
        c.observe_asks(&with_todos(vec![first], vec![]), 2_406_000);
        // New lane, new id, same owner and words (case and spacing differ),
        // now done and with a due time.
        let mut again = todo("t9", TodoOwner::You, "  send the  Design doc. ", "", "By Friday", 3000.0, 3_000_000);
        again.done = Some(super::super::todo_list::TodoDone { how: "sent".into(), call_time: 3100.0, at: 3_100_000 });
        c.observe_asks(&with_todos(vec![again.clone()], vec![]), 3_101_000);
        let items = c.finalize(0);
        assert_eq!(items.len(), 1, "one entry, not two");
        assert_eq!((items[0].due.as_str(), items[0].answer.as_str()), ("By Friday", "sent"));
        assert_eq!(items[0].call_time, 2405.0, "keeps when it was first said");
        // The other owner with the same words is a different to-do.
        let them = todo("t10", TodoOwner::Them, "Send the design doc", "Dana", "", 3200.0, 3_200_000);
        c.observe_asks(&with_todos(vec![again, them], vec![]), 3_201_000);
        assert_eq!(c.finalize(0).len(), 2);
        // The new id is now an alias: dismissing it drops the entry it maps to.
        c.observe_asks(&with_todos(vec![], vec!["t9"]), 3_300_000);
        let left = c.finalize(0);
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].owner, "them");
    }

    #[test]
    fn todos_do_not_leak_into_the_next_session() {
        let mut c = collected_todos();
        c.reset(5);
        assert!(c.is_empty());
    }

    #[tokio::test]
    async fn todo_fields_reach_the_rows_and_assistant_json() {
        let pool = test_pool().await;
        let dir = tempfile::tempdir().unwrap();
        add_meeting(&pool, "m1", Some(dir.path().to_str().unwrap())).await;
        let h = new_handle();
        h.lock().unwrap().reset(1_000_000);
        let t = todo("t2", TodoOwner::Them, "Send the export", "Marcus", "Monday", 2430.5, 2_430_500);
        record_asks(&h, &with_todos(vec![t], vec![]));
        assert_eq!(save_for_meeting(&pool, &h, "m1").await.unwrap(), 1);
        let rows = AssistantItemsRepository::list_for_meeting(&pool, "m1").await.unwrap();
        assert_eq!((rows[0].owner.as_str(), rows[0].owner_name.as_str(), rows[0].due.as_str()), ("them", "Marcus", "Monday"));
        let file: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("assistant.json")).unwrap()).unwrap();
        assert_eq!(file["items"][0]["owner"], "them");
        assert_eq!(file["items"][0]["ownerName"], "Marcus");
        assert_eq!(file["items"][0]["due"], "Monday");
    }

    fn open_two() -> HistoryCollector {
        let mut c = HistoryCollector::default();
        c.observe_asks(&asks_out(vec![ask("a1", "One?")], vec![ask("f1", "Two?")], vec![]), 1_000);
        c
    }

    #[test]
    fn a_deleted_question_is_gone_and_stays_gone_when_sent_again() {
        let mut c = open_two();
        let removed = c.delete(&["a1".to_string()]);
        assert_eq!(removed.len(), 1);
        let questions: Vec<_> = c.finalize(0).into_iter().map(|i| i.question).collect();
        assert_eq!(questions, vec!["Two?"]);
        c.observe_asks(&asks_out(vec![ask("a1", "One?")], vec![ask("f1", "Two?")], vec![]), 2_000);
        let questions: Vec<_> = c.finalize(0).into_iter().map(|i| i.question).collect();
        assert_eq!(questions, vec!["Two?"]);
    }

    #[test]
    fn a_deleted_answered_question_does_not_come_back_answered() {
        let mut c = open_two();
        c.delete(&["a1".to_string()]);
        let done = AnsweredItem {
            id: "a1".into(),
            question: "One?".into(),
            answer: "Yes".into(),
            how: AnswerHow::Call,
            at: 5_000,
        };
        c.observe_asks(&asks_out(vec![], vec![], vec![done]), 6_000);
        assert_eq!(c.finalize(0).len(), 1);
    }

    #[test]
    fn a_card_deleted_while_drafting_does_not_return_when_checked() {
        let mut c = HistoryCollector::default();
        c.observe_card(&card("c1", "drafting", "rough", 10_000));
        assert_eq!(c.delete(&["c1".to_string()]).len(), 1);
        c.observe_card(&card("c1", "checked", "final", 30_000));
        assert!(c.finalize(0).is_empty());
    }

    #[test]
    fn a_deleted_todo_does_not_return_when_emitted_again() {
        let mut c = HistoryCollector::default();
        let t = todo("t1", TodoOwner::You, "Send the design doc", "", "", 10.0, 10_000);
        c.observe_asks(&with_todos(vec![t.clone()], vec![]), 11_000);
        assert_eq!(c.finalize(0).len(), 1);
        c.delete(&["t1".to_string()]);
        assert!(c.finalize(0).is_empty());
        c.observe_asks(&with_todos(vec![t], vec![]), 12_000);
        assert!(c.finalize(0).is_empty());
    }

    #[test]
    fn delete_remembers_every_id_an_item_was_seen_under() {
        let mut c = HistoryCollector::default();
        c.observe_asks(&asks_out(vec![ask("a1", "What is the budget?")], vec![], vec![]), 1_000);
        c.observe_asks(&asks_out(vec![ask("a2", "what is the budget")], vec![], vec![]), 2_000);
        c.delete(&["a2".to_string()]);
        c.observe_asks(&asks_out(vec![ask("a1", "What is the budget?")], vec![], vec![]), 3_000);
        assert!(c.finalize(0).is_empty());
    }

    #[test]
    fn finalizing_twice_gives_the_same_ids_which_are_the_saved_ids() {
        let mut c = open_two();
        let first: Vec<_> = c.finalize(0).into_iter().map(|i| i.id).collect();
        let second: Vec<_> = c.finalize(0).into_iter().map(|i| i.id).collect();
        assert_eq!(first, second);
        let removed = c.delete(&["f1".to_string()]);
        assert_eq!(removed.len(), 1);
        assert!(first.contains(&removed[0]), "delete returns the saved id the row has");
        let other = open_two();
        assert_ne!(other.finalize(0)[0].id, first[0], "ids differ across collectors");
    }

    #[test]
    fn a_reset_forgets_deleted_ids_and_the_saved_meeting() {
        let mut c = open_two();
        c.delete(&["a1".to_string()]);
        c.saved_meeting_id = Some("m1".into());
        c.reset(5);
        assert!(c.deleted_ids().is_empty());
        assert_eq!(c.saved_meeting_id(), None);
        c.observe_asks(&asks_out(vec![ask("a1", "One?")], vec![], vec![]), 6_000);
        assert_eq!(c.finalize(0).len(), 1);
    }

    #[tokio::test]
    async fn saving_records_the_meeting_and_a_saved_row_delete_reaches_the_collector() {
        let pool = test_pool().await;
        let dir = tempfile::tempdir().unwrap();
        add_meeting(&pool, "m1", Some(dir.path().to_str().unwrap())).await;
        let h = new_handle();
        h.lock().unwrap().reset(0);
        record_asks(&h, &asks_out(vec![ask("a1", "One?")], vec![ask("f1", "Two?")], vec![]));
        assert_eq!(h.lock().unwrap().saved_meeting_id(), None);
        save_for_meeting(&pool, &h, "m1").await.unwrap();
        assert_eq!(h.lock().unwrap().saved_meeting_id(), Some("m1".to_string()));
        let rows = AssistantItemsRepository::list_for_meeting(&pool, "m1").await.unwrap();
        let one = rows.iter().find(|r| r.question == "One?").unwrap().id.clone();

        // Delete the saved row, and the live collector forgets it too.
        assert_eq!(delete_saved_items(&pool, "m1", &[one]).await.unwrap(), 1);
        h.lock().unwrap().delete_saved(&[rows.iter().find(|r| r.question == "One?").unwrap().id.clone()]);
        record_asks(&h, &asks_out(vec![ask("a1", "One?")], vec![ask("f1", "Two?")], vec![]));
        save_for_meeting(&pool, &h, "m1").await.unwrap();
        let after: Vec<_> =
            AssistantItemsRepository::list_for_meeting(&pool, "m1").await.unwrap().into_iter().map(|i| i.question).collect();
        assert_eq!(after, vec!["Two?"]);
    }

    async fn row_questions(pool: &SqlitePool, meeting: &str) -> Vec<String> {
        AssistantItemsRepository::list_for_meeting(pool, meeting)
            .await
            .unwrap()
            .into_iter()
            .map(|i| i.question)
            .collect()
    }

    #[tokio::test]
    async fn an_item_deleted_while_the_save_runs_is_not_resurrected() {
        let pool = test_pool().await;
        let dir = tempfile::tempdir().unwrap();
        add_meeting(&pool, "m1", Some(dir.path().to_str().unwrap())).await;
        let h = new_handle();
        h.lock().unwrap().reset(0);
        record_asks(&h, &asks_out(vec![ask("a1", "One?")], vec![ask("f1", "Two?")], vec![]));

        let snapshot = snapshot_for_save(&h);
        // Joseph deletes One? while the save is between its two halves.
        h.lock().unwrap().delete(&["a1".to_string()]);
        let written = write_rows(&pool, "m1", &snapshot).await.unwrap();
        assert_eq!(row_questions(&pool, "m1").await.len(), 2, "the stale snapshot was written");
        assert_eq!(finish_save(&pool, &h, "m1", &snapshot, written).await.unwrap(), 1);

        assert_eq!(row_questions(&pool, "m1").await, vec!["Two?"]);
        let file: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("assistant.json")).unwrap()).unwrap();
        assert_eq!(file["items"].as_array().unwrap().len(), 1);
        assert_eq!(file["items"][0]["question"], "Two?");
        assert_eq!(h.lock().unwrap().saved_meeting_id(), Some("m1".to_string()));
    }

    #[tokio::test]
    async fn every_item_deleted_while_the_save_runs_leaves_no_rows_and_no_file() {
        let pool = test_pool().await;
        let dir = tempfile::tempdir().unwrap();
        add_meeting(&pool, "m1", Some(dir.path().to_str().unwrap())).await;
        let h = new_handle();
        h.lock().unwrap().reset(0);
        record_asks(&h, &asks_out(vec![ask("a1", "One?")], vec![], vec![]));
        let snapshot = snapshot_for_save(&h);
        h.lock().unwrap().delete(&["a1".to_string()]);
        let written = write_rows(&pool, "m1", &snapshot).await.unwrap();
        assert_eq!(finish_save(&pool, &h, "m1", &snapshot, written).await.unwrap(), 0);
        assert!(row_questions(&pool, "m1").await.is_empty());
        assert!(!dir.path().join("assistant.json").exists());
    }

    #[tokio::test]
    async fn a_session_opened_during_the_save_never_gets_the_old_meeting() {
        let pool = test_pool().await;
        add_meeting(&pool, "m1", None).await;
        let h = new_handle();
        h.lock().unwrap().reset(1_000);
        record_asks(&h, &asks_out(vec![ask("a1", "One?")], vec![], vec![]));
        let snapshot = snapshot_for_save(&h);
        let written = write_rows(&pool, "m1", &snapshot).await.unwrap();
        // recording-started: the next meeting's collector opens mid-save.
        h.lock().unwrap().reset(9_000);
        assert_eq!(finish_save(&pool, &h, "m1", &snapshot, written).await.unwrap(), 1);
        assert_eq!(h.lock().unwrap().saved_meeting_id(), None);
        assert!(h.lock().unwrap().is_empty());
        assert_eq!(row_questions(&pool, "m1").await, vec!["One?"], "the old meeting keeps its rows");
    }

    #[tokio::test]
    async fn a_meeting_with_no_items_still_records_its_id() {
        let pool = test_pool().await;
        add_meeting(&pool, "m1", None).await;
        let h = new_handle();
        h.lock().unwrap().reset(1_000);
        h.lock().unwrap().set_brief("Plan the move");
        assert_eq!(save_for_meeting(&pool, &h, "m1").await.unwrap(), 0);
        assert_eq!(h.lock().unwrap().saved_meeting_id(), Some("m1".to_string()));
        assert_eq!(AssistantMetaRepository::get(&pool, "m1").await.unwrap().unwrap().brief, "Plan the move");
    }

    #[test]
    fn finding_saved_ids_removes_nothing() {
        let c = open_two();
        let found = c.saved_ids_of(&["a1".to_string()]);
        assert_eq!(found.len(), 1);
        assert_eq!(c.finalize(0).len(), 2);
        assert!(!c.is_deleted("a1"));
    }

    fn row(id: &str, call_time: f64) -> AssistantItem {
        AssistantItem {
            id: id.into(),
            kind: "answer".into(),
            call_time,
            shown_at: "2026-10-20T17:34:21.030Z".into(),
            question: "Q?".into(),
            lead: format!("lead {id}"),
            bullets: vec![],
            why: String::new(),
            source: String::new(),
            phase: "checked".into(),
            changed_lines: vec![],
            answer: String::new(),
            answered_how: String::new(),
            answered_call_time: None,
            owner: String::new(),
            owner_name: String::new(),
            due: String::new(),
        }
    }

    #[tokio::test]
    async fn after_deleting_rows_assistant_json_lists_the_rest_and_goes_when_none_remain() {
        let pool = test_pool().await;
        let dir = tempfile::tempdir().unwrap();
        add_meeting(&pool, "m1", Some(dir.path().to_str().unwrap())).await;
        let items = vec![row("x", 1.0), row("y", 2.0)];
        AssistantItemsRepository::replace_for_meeting(&pool, "m1", &items).await.unwrap();
        // The file's start differs from metadata.json: the file's wins.
        std::fs::write(dir.path().join("metadata.json"), "{\"created_at\":\"2020-01-01T00:00:00.000Z\"}").unwrap();
        write_folder_file(dir.path(), "m1", ms(START), &items, "").unwrap();

        assert_eq!(delete_saved_items(&pool, "m1", &["x".to_string()]).await.unwrap(), 1);
        let file: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("assistant.json")).unwrap()).unwrap();
        assert_eq!(file["recordingStartedAt"], START);
        assert_eq!(file["items"].as_array().unwrap().len(), 1);
        assert_eq!(file["items"][0]["id"], "y");
        assert!(!dir.path().join("assistant.json.tmp").exists());

        assert_eq!(delete_saved_items(&pool, "m1", &["y".to_string()]).await.unwrap(), 1);
        assert!(!dir.path().join("assistant.json").exists());
        assert!(dir.path().join("metadata.json").exists());
    }

    #[tokio::test]
    async fn after_deleting_with_no_file_the_start_comes_from_metadata() {
        let pool = test_pool().await;
        let dir = tempfile::tempdir().unwrap();
        add_meeting(&pool, "m1", Some(dir.path().to_str().unwrap())).await;
        std::fs::write(dir.path().join("metadata.json"), format!("{{\"created_at\":\"{}\"}}", START)).unwrap();
        AssistantItemsRepository::replace_for_meeting(&pool, "m1", &[row("x", 1.0), row("y", 2.0)]).await.unwrap();
        delete_saved_items(&pool, "m1", &["x".to_string()]).await.unwrap();
        let file: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("assistant.json")).unwrap()).unwrap();
        assert_eq!(file["recordingStartedAt"], START);
        assert_eq!(file["items"][0]["id"], "y");
    }

    #[tokio::test]
    async fn deleting_rows_of_a_filed_meeting_rewrites_and_commits_its_vault_note() {
        let pool = test_pool().await;
        add_meeting(&pool, "m1", None).await;
        let vault = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let st = std::process::Command::new("git").arg("-C").arg(vault.path()).args(args).status().unwrap();
            assert!(st.success());
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "T"]);
        let note = vault.path().join("2026-10-21-sync.md");
        let mut answered = row("x", 1.0);
        answered.kind = "question".into();
        answered.question = "What storage?".into();
        answered.answer = "NetApp.".into();
        answered.answered_how = "call".into();
        let keep = row("y", 2.0);
        std::fs::write(&note, "# T\n\n## Summary\n\nx\n\n## Answered questions\n\n- **What storage?** NetApp. (On the call)\n\n## Q&A log\n\nQ: Q?\nA: lead y\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "seed"]);
        AssistantItemsRepository::replace_for_meeting(&pool, "m1", &[answered.clone(), keep]).await.unwrap();
        AssistantMetaRepository::set_filed(&pool, "m1", None, &note.to_string_lossy(), "t", "now").await.unwrap();

        assert_eq!(delete_saved_items(&pool, "m1", &["x".to_string()]).await.unwrap(), 1);
        let text = std::fs::read_to_string(&note).unwrap();
        assert!(!text.contains("What storage?") && text.contains("A: lead y"), "{text}");
        let log = std::process::Command::new("git").arg("-C").arg(vault.path()).args(["log", "-1", "--format=%s"]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&log.stdout).trim(), "Meeting note: 2026-10-21-sync, items deleted");
    }

    #[tokio::test]
    async fn a_vault_failure_never_undoes_the_row_delete() {
        let pool = test_pool().await;
        add_meeting(&pool, "m1", None).await;
        let not_a_repo = tempfile::tempdir().unwrap();
        let note = not_a_repo.path().join("n.md");
        std::fs::write(&note, "# T\n\n## Q&A log\n\nQ: Q?\nA: lead x\n").unwrap();
        AssistantItemsRepository::replace_for_meeting(&pool, "m1", &[row("x", 1.0), row("y", 2.0)]).await.unwrap();
        AssistantMetaRepository::set_filed(&pool, "m1", None, &note.to_string_lossy(), "t", "now").await.unwrap();
        assert_eq!(delete_saved_items(&pool, "m1", &["x".to_string()]).await.unwrap(), 1);
        let left = AssistantItemsRepository::list_for_meeting(&pool, "m1").await.unwrap();
        assert_eq!(left.len(), 1);
    }

    #[tokio::test]
    async fn a_save_whose_stale_row_delete_fails_still_records_the_meeting() {
        let pool = test_pool().await;
        let dir = tempfile::tempdir().unwrap();
        add_meeting(&pool, "m1", Some(dir.path().to_str().unwrap())).await;
        let h = new_handle();
        h.lock().unwrap().reset(0);
        record_asks(&h, &asks_out(vec![ask("a1", "One?")], vec![ask("f1", "Two?")], vec![]));

        let snapshot = snapshot_for_save(&h);
        h.lock().unwrap().delete(&["a1".to_string()]);
        let written = write_rows(&pool, "m1", &snapshot).await.unwrap();
        sqlx::query("ALTER TABLE meeting_assistant_items RENAME TO parked_items").execute(&pool).await.unwrap();
        assert!(finish_save(&pool, &h, "m1", &snapshot, written).await.is_err());
        // Rows were written, so a later delete must know the meeting to reach them.
        assert_eq!(h.lock().unwrap().saved_meeting_id(), Some("m1".to_string()));

        sqlx::query("ALTER TABLE parked_items RENAME TO meeting_assistant_items").execute(&pool).await.unwrap();
        let two = AssistantItemsRepository::list_for_meeting(&pool, "m1").await.unwrap();
        assert_eq!(two.len(), 2, "the stale row is still there to be deleted");
        let stale = two.iter().find(|r| r.question == "One?").unwrap().id.clone();
        assert_eq!(delete_saved_items(&pool, "m1", &[stale]).await.unwrap(), 1);
        assert_eq!(row_questions(&pool, "m1").await, vec!["Two?"]);
    }

    #[tokio::test]
    async fn calling_the_after_step_again_rebuilds_the_files_from_the_rows_left() {
        let pool = test_pool().await;
        let dir = tempfile::tempdir().unwrap();
        add_meeting(&pool, "m1", Some(dir.path().to_str().unwrap())).await;
        let not_a_repo = tempfile::tempdir().unwrap();
        let note = not_a_repo.path().join("n.md");
        let mut answered = row("x", 1.0);
        answered.kind = "question".into();
        answered.question = "What storage?".into();
        answered.answer = "NetApp.".into();
        answered.answered_how = "call".into();
        std::fs::write(&note, "# T\n\n## Answered questions\n\n- **What storage?** NetApp. (On the call)\n\n## Q&A log\n\nQ: Q?\nA: lead y\n").unwrap();
        let items = vec![answered, row("y", 2.0)];
        AssistantItemsRepository::replace_for_meeting(&pool, "m1", &items).await.unwrap();
        AssistantMetaRepository::set_filed(&pool, "m1", None, &note.to_string_lossy(), "t", "now").await.unwrap();
        write_folder_file(dir.path(), "m1", ms(START), &items, "").unwrap();

        // A first call deleted the row, then failed before rebuilding the files.
        AssistantItemsRepository::delete_items(&pool, "m1", &["x".to_string()]).await.unwrap();
        assert_eq!(std::fs::read_to_string(dir.path().join("assistant.json")).unwrap().matches("\"id\"").count(), 2);

        // The retry finds no row to delete and still brings both files in line.
        assert_eq!(delete_saved_items(&pool, "m1", &["x".to_string()]).await.unwrap(), 0);
        let file: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("assistant.json")).unwrap()).unwrap();
        assert_eq!(file["items"].as_array().unwrap().len(), 1);
        assert_eq!(file["items"][0]["id"], "y");
        let text = std::fs::read_to_string(&note).unwrap();
        assert!(!text.contains("What storage?") && text.contains("A: lead y"), "{text}");
    }
}

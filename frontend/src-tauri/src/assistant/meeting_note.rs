// assistant/meeting_note.rs
//
// Draft note on a saved meeting's page: one fresh Claude call per draft, built
// from the meeting's saved transcript, rows and brief, then Save or Discard
// with the same rules as the end-of-call note bar. Its own state per meeting:
// it never takes the live assistant's core lock and never emits the live
// "assistant-note" event.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};

use serde::Serialize;
use sqlx::SqlitePool;

use super::core::{SavedNote, TitleChoice};
use super::history::HistoryHandle;
use super::lanes::Runner;
use super::meeting_title::TitleSuggestions;

/// Sent on every change of a meeting's page note; the payload is `MeetingNoteOut`.
pub const EVENT: &str = "assistant-meeting-note";

/// Refusal and error texts the page shows as they are.
pub const NOT_FOUND: &str = "This meeting was not found.";
pub const ALREADY_FILED: &str = "This meeting's note is already filed.";
pub const NO_TRANSCRIPT: &str = "This meeting has no transcript to draft from.";
pub const NO_CLAUDE: &str = "The claude program was not found.";
pub const NOTHING_TO_SAVE: &str = "There is no drafted note to save.";

/// One meeting's page note, in memory only (a quit forgets it).
pub struct MeetingNote {
    _private: (),
}

/// Every meeting's page note, keyed by meeting id. Managed by the app.
pub type MeetingNotesHandle = Arc<StdMutex<HashMap<String, MeetingNote>>>;

pub fn new_handle() -> MeetingNotesHandle {
    Arc::new(StdMutex::new(HashMap::new()))
}

/// Where a filed note sits, from the meeting's meta row.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FiledOut {
    pub project: Option<String>,
    pub note_path: String,
    pub filed_at: String,
}

/// What the page shows; sent with `EVENT` and returned by `get`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MeetingNoteOut {
    pub meeting_id: String,
    /// "idle" | "drafting" | "ready" | "failed" | "saved" | "filed"
    pub state: String,
    /// The preview (ready only; empty otherwise).
    pub markdown: String,
    /// Failed: the reason. Ready after a refused Save: the refusal.
    pub error: Option<String>,
    /// The Title box suggestions (ready only).
    pub titles: Option<TitleSuggestions>,
    /// The vault's project slugs for the Project dropdown.
    pub projects: Vec<String>,
    /// The writer's project pick, only when it is on `projects`.
    pub suggested_project: Option<String>,
    /// Saved only: the project it was filed under (None: no project).
    pub saved_project: Option<String>,
    /// Filed (here or earlier): where the note sits.
    pub filed: Option<FiledOut>,
    /// True while this meeting is the call that just ended in the live assistant.
    pub live_meeting: bool,
    /// The meeting's name in the database now.
    pub meeting_title: String,
}

/// Everything the page note runs with. Production builds it from the app
/// (`from_app`); tests build it by hand.
#[derive(Clone)]
pub struct NoteEnv {
    pub pool: SqlitePool,
    pub notes: MeetingNotesHandle,
    /// The live assistant's history, read only for `saved_meeting_id`.
    pub history: HistoryHandle,
    /// None when the claude program was not found.
    pub runner: Option<Runner>,
    pub vault_root: PathBuf,
    pub read_dirs: Vec<PathBuf>,
    pub model: String,
    pub effort: String,
    /// Each draft runs in a fresh folder made under this one.
    pub work_root: PathBuf,
    pub codes_file: PathBuf,
    /// ASSISTANT_DRY_RUN=1: Save files nothing and records nothing.
    pub dry_run: bool,
    pub emit: Arc<dyn Fn(MeetingNoteOut) + Send + Sync>,
}

impl NoteEnv {
    /// The env the commands use: the app's pool and handles, the assistant
    /// settings (vault root, deep read dirs, deep model and effort, the claude
    /// program), the startup context, and an emitter for `EVENT`.
    pub async fn from_app(app: &tauri::AppHandle<tauri::Wry>) -> Result<NoteEnv, String> {
        let _ = app;
        todo!("NoteEnv::from_app")
    }
}

/// The page note for meeting `id` as it stands. Never errors for a meeting
/// with no entry: that is idle, or filed when its meta row says so.
pub async fn get(env: &NoteEnv, id: &str) -> Result<MeetingNoteOut, String> {
    let _ = (env, id);
    todo!("get")
}

/// Draft note. From idle or failed: refuses (in this order) a missing meeting,
/// a filed one, one with no transcript, and a missing claude program, with the
/// texts above; otherwise marks it drafting, emits, starts the run and returns
/// the drafting state without waiting for it. While drafting, ready or saved
/// it changes nothing and returns the state as it stands.
pub async fn draft(env: &NoteEnv, id: &str) -> Result<MeetingNoteOut, String> {
    let _ = (env, id);
    todo!("draft")
}

/// Save the ready draft under `project` (None: no project) with the Title
/// box's choice. A project that is not a vault page is refused and the draft
/// stays ready; a meeting filed meanwhile is refused and shows as filed; any
/// other failure makes it failed. On success the meeting is renamed when the
/// title says so, the filing is recorded unless dry run, and it is saved.
pub async fn save(env: &NoteEnv, id: &str, project: Option<String>, title: Option<TitleChoice>) -> Result<SavedNote, String> {
    let _ = (env, id, project, title);
    todo!("save")
}

/// Discard: renames the meeting when the Title box choice says so (ready
/// only), forgets the draft and emits idle. A draft still running is dropped
/// when it lands. Never touches the meta row.
pub async fn discard(env: &NoteEnv, id: &str, title: Option<TitleChoice>) -> Result<(), String> {
    let _ = (env, id, title);
    todo!("discard")
}

/// Called after items of meeting `id` were deleted on its page: a draft still
/// running drafts again when it lands; a ready draft drafts again now. Any
/// other state is left alone.
pub async fn items_deleted(env: &NoteEnv, id: &str) {
    let _ = (env, id);
    todo!("items_deleted")
}

#[cfg(test)]
#[path = "tests/meeting_note.rs"]
mod meeting_note_tests;

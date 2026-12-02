// assistant/meeting_note.rs
//
// Draft note on a saved meeting's page: one fresh Claude call per draft, built
// from the meeting's saved transcript, rows and brief, then Save or Discard
// with the same rules as the end-of-call note bar. Its own state per meeting:
// it never takes the live assistant's core lock and never emits the live
// "assistant-note" event.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use serde::Serialize;
use sqlx::SqlitePool;
use tauri::{Emitter, Manager};

use super::core::{self, FileNoteInput, SavedNote, TitleChoice};
use super::history::{self, HistoryHandle};
use super::lanes::{claude_runner, fresh_note_turn, FreshNote, Runner};
use super::meeting_title::{self, TitleSuggestions};
use super::note::{self, NoteDraft};
use super::settings::{self, AssistantSettings};
use super::startup_context;
use crate::database::repositories::assistant_meta::AssistantMetaRepository;

/// Sent on every change of a meeting's page note; the payload is `MeetingNoteOut`.
pub const EVENT: &str = "assistant-meeting-note";

/// Refusal and error texts the page shows as they are.
pub const NOT_FOUND: &str = "This meeting was not found.";
pub const ALREADY_FILED: &str = "This meeting's note is already filed.";
pub const NO_TRANSCRIPT: &str = "This meeting has no transcript to draft from.";
pub const NO_CLAUDE: &str = "The claude program was not found.";
pub const NOTHING_TO_SAVE: &str = "There is no drafted note to save.";

const IDLE: &str = "idle";
const DRAFTING: &str = "drafting";
const READY: &str = "ready";
const FAILED: &str = "failed";
const SAVED: &str = "saved";
const FILED: &str = "filed";

/// How many earlier filings the project picker sees as hints.
const PICKER_HINTS: i64 = 8;

static NEXT_RUN: AtomicU64 = AtomicU64::new(1);

/// One meeting's page note, in memory only (a quit forgets it).
pub struct MeetingNote {
    /// Which run owns this entry; a landing from any other run is dropped.
    run: u64,
    state: &'static str,
    markdown: String,
    error: Option<String>,
    draft: Option<NoteDraft>,
    titles: Option<TitleSuggestions>,
    projects: Vec<String>,
    suggested_project: Option<String>,
    saved_project: Option<String>,
    /// Items were deleted while the run was going: it runs again when it lands.
    redraft: bool,
}

impl MeetingNote {
    /// A fresh entry in `state` with a new run number and nothing else set.
    fn new(state: &'static str) -> Self {
        MeetingNote {
            run: NEXT_RUN.fetch_add(1, Ordering::Relaxed),
            state,
            markdown: String::new(),
            error: None,
            draft: None,
            titles: None,
            projects: Vec::new(),
            suggested_project: None,
            saved_project: None,
            redraft: false,
        }
    }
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
    /// Failed: the reason; None in every other state.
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
        let state = app.try_state::<crate::state::AppState>().ok_or("The app is not ready.")?;
        let pool = state.db_manager.pool().clone();
        let notes = app.try_state::<MeetingNotesHandle>().ok_or("The page note is not ready.")?.inner().clone();
        let history = app.try_state::<HistoryHandle>().ok_or("The assistant history is not ready.")?.inner().clone();
        let settings = AssistantSettings::load(&pool).await.unwrap_or_else(|e| {
            log::warn!("assistant: could not load settings, using defaults: {}", e);
            AssistantSettings::default()
        });
        // The page note works with the live assistant off: only the program matters.
        let runner = match settings::resolve_claude_binary(&settings) {
            Some(bin) => {
                let (ctx, rules) = (startup_context::new_handle(), startup_context::new_handle());
                let rendered = tokio::task::spawn_blocking(|| startup_context::Startup::load_from_home().map(|s| s.render("")))
                    .await
                    .unwrap_or(None);
                if let Some((text, slug)) = &rendered {
                    startup_context::log_built(text, slug.as_deref(), "built for a page note");
                    startup_context::set_context(&ctx, text);
                }
                startup_context::set_context(&rules, &startup_context::render_rules(&settings.standing_rules));
                Some(startup_context::with_context(claude_runner(bin), ctx, rules))
            }
            None => None,
        };
        let events = app.clone();
        Ok(NoteEnv {
            pool,
            notes,
            history,
            runner,
            vault_root: core::resolve_vault_root(&settings.vault_root),
            read_dirs: core::resolve_deep_read_dirs(&settings.deep_read_dirs),
            model: settings.deep_model.clone(),
            effort: settings.deep_effort.clone(),
            work_root: std::env::temp_dir().join("meetily-assistant"),
            codes_file: meeting_title::default_codes_file(),
            dry_run: std::env::var("ASSISTANT_DRY_RUN").ok().as_deref() == Some("1"),
            emit: Arc::new(move |out| {
                if let Err(e) = events.emit(EVENT, out) {
                    log::warn!("assistant: failed to emit {}: {}", EVENT, e);
                }
            }),
        })
    }
}

/// What the page shows for `id` now: its entry, else filed (meta row) or idle.
async fn out(env: &NoteEnv, id: &str) -> Result<MeetingNoteOut, String> {
    let (meeting_title, _, _) = core::meeting_row(&env.pool, id).await.ok_or(NOT_FOUND)?;
    let live_meeting = env.history.lock().unwrap().saved_meeting_id().as_deref() == Some(id);
    let mut out = MeetingNoteOut {
        meeting_id: id.to_string(),
        state: IDLE.to_string(),
        markdown: String::new(),
        error: None,
        titles: None,
        projects: Vec::new(),
        suggested_project: None,
        saved_project: None,
        filed: None,
        live_meeting,
        meeting_title,
    };
    if let Some(e) = env.notes.lock().unwrap().get(id) {
        out.state = e.state.to_string();
        out.markdown = e.markdown.clone();
        out.error = e.error.clone();
        out.titles = e.titles.clone();
        out.projects = e.projects.clone();
        out.suggested_project = e.suggested_project.clone();
        out.saved_project = e.saved_project.clone();
        return Ok(out);
    }
    if let Some(meta) = AssistantMetaRepository::get(&env.pool, id).await.map_err(|e| e.to_string())? {
        if let Some(filed_at) = meta.filed_at {
            out.state = FILED.to_string();
            out.filed = Some(FiledOut {
                project: meta.vault_project,
                note_path: meta.vault_note_path.unwrap_or_default(),
                filed_at,
            });
        }
    }
    Ok(out)
}

/// `out`, sent as the event too.
async fn emit(env: &NoteEnv, id: &str) -> Result<MeetingNoteOut, String> {
    let o = out(env, id).await?;
    (env.emit)(o.clone());
    Ok(o)
}

async fn is_filed(env: &NoteEnv, id: &str) -> Result<bool, String> {
    let meta = AssistantMetaRepository::get(&env.pool, id).await.map_err(|e| e.to_string())?;
    Ok(meta.is_some_and(|m| m.filed_at.is_some()))
}

fn state_of(env: &NoteEnv, id: &str) -> Option<&'static str> {
    env.notes.lock().unwrap().get(id).map(|e| e.state)
}

/// The page note for meeting `id` as it stands. Never errors for a meeting
/// with no entry: that is idle, or filed when its meta row says so.
pub async fn get(env: &NoteEnv, id: &str) -> Result<MeetingNoteOut, String> {
    out(env, id).await
}

/// Draft note. From idle or failed: refuses (in this order) a missing meeting,
/// a filed one, one with no transcript, and a missing claude program, with the
/// texts above; otherwise marks it drafting, emits, starts the run and returns
/// the drafting state without waiting for it. While drafting, ready or saved
/// it changes nothing and returns the state as it stands.
pub async fn draft(env: &NoteEnv, id: &str) -> Result<MeetingNoteOut, String> {
    if matches!(state_of(env, id), Some(DRAFTING | READY | SAVED)) {
        return out(env, id).await;
    }
    core::meeting_row(&env.pool, id).await.ok_or(NOT_FOUND)?;
    if is_filed(env, id).await? {
        return Err(ALREADY_FILED.to_string());
    }
    if history::saved_transcript(&env.pool, id).await?.trim().is_empty() {
        return Err(NO_TRANSCRIPT.to_string());
    }
    if env.runner.is_none() {
        return Err(NO_CLAUDE.to_string());
    }
    // Two Draft presses at once: only the first makes the entry.
    let run = {
        let mut notes = env.notes.lock().unwrap();
        if matches!(notes.get(id).map(|e| e.state), Some(DRAFTING | READY | SAVED)) {
            None
        } else {
            let entry = MeetingNote::new(DRAFTING);
            let run = entry.run;
            notes.insert(id.to_string(), entry);
            Some(run)
        }
    };
    let Some(run) = run else {
        return out(env, id).await;
    };
    let started = emit(env, id).await?;
    spawn_run(env, id, run);
    Ok(started)
}

/// Save the ready draft under `project` (None: no project) with the Title
/// box's choice. A project that is not a vault page is refused and the draft
/// stays ready; a meeting filed meanwhile is refused and shows as filed; any
/// other failure makes it failed. On success the meeting is renamed when the
/// title says so, the filing is recorded unless dry run, and it is saved.
pub async fn save(env: &NoteEnv, id: &str, project: Option<String>, title: Option<TitleChoice>) -> Result<SavedNote, String> {
    // The items gate orders this against item deletes, Discard and another Save.
    let _gate = history::lock_items_gate(&env.history).await;
    let (draft, titles) = {
        let notes = env.notes.lock().unwrap();
        match notes.get(id) {
            Some(e) if e.state == READY => (e.draft.clone().ok_or(NOTHING_TO_SAVE)?, e.titles.clone()),
            _ => return Err(NOTHING_TO_SAVE.to_string()),
        }
    };
    note::check_project(&env.vault_root, project.as_deref())?;
    if is_filed(env, id).await? {
        env.notes.lock().unwrap().remove(id);
        let _ = emit(env, id).await;
        return Err(ALREADY_FILED.to_string());
    }
    // Filing runs git and waits on it: keep that off the async workers, or it stalls the app's timers.
    let (env_c, id_c) = (env.clone(), id.to_string());
    let result = tokio::task::spawn_blocking(move || {
        tokio::runtime::Handle::current()
            .block_on(file(&env_c, &id_c, &draft, titles.as_ref(), project.as_deref(), title.as_ref()))
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|r| r);
    let entry = match &result {
        Ok(saved) => {
            let mut e = MeetingNote::new(SAVED);
            e.saved_project = saved.project.clone();
            e
        }
        Err(msg) => {
            let mut e = MeetingNote::new(FAILED);
            e.error = Some(msg.clone());
            e
        }
    };
    env.notes.lock().unwrap().insert(id.to_string(), entry);
    let _ = emit(env, id).await;
    result
}

/// Files the draft: dated with the meeting's own date, with its saved transcript.
async fn file(
    env: &NoteEnv,
    id: &str,
    draft: &NoteDraft,
    titles: Option<&TitleSuggestions>,
    project: Option<&str>,
    title: Option<&TitleChoice>,
) -> Result<SavedNote, String> {
    let (_, created_at, _) = core::meeting_row(&env.pool, id).await.ok_or(NOT_FOUND)?;
    let date = created_at.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string();
    let facts = core::meeting_facts_by_id(&env.pool, id).await?;
    let transcript = history::saved_transcript(&env.pool, id).await?;
    core::file_note(
        &env.pool,
        FileNoteInput {
            vault_root: &env.vault_root,
            date: &date,
            draft,
            facts: &facts,
            transcript: &transcript,
            project,
            suggestions: titles,
            title,
            dry_run: env.dry_run,
        },
    )
    .await
}

/// Discard: renames the meeting when the Title box choice says so (ready
/// only), forgets the draft and emits idle. A draft still running is dropped
/// when it lands. Never touches the meta row.
pub async fn discard(env: &NoteEnv, id: &str, title: Option<TitleChoice>) -> Result<(), String> {
    let _gate = history::lock_items_gate(&env.history).await;
    let removed = {
        let mut notes = env.notes.lock().unwrap();
        match notes.get(id).map(|e| e.state) {
            None | Some(SAVED) => return Ok(()),
            Some(_) => notes.remove(id),
        }
    };
    if let Some(e) = removed.filter(|e| e.state == READY) {
        core::apply_title_choice(&env.pool, id, e.titles.as_ref(), title.as_ref()).await;
    }
    let _ = emit(env, id).await;
    Ok(())
}

/// Called after items of meeting `id` were deleted on its page: a draft still
/// running drafts again when it lands; a ready draft drafts again now. Any
/// other state is left alone.
pub async fn items_deleted(env: &NoteEnv, id: &str) {
    let _gate = history::lock_items_gate(&env.history).await;
    let run = {
        let mut notes = env.notes.lock().unwrap();
        match notes.get_mut(id) {
            Some(e) if e.state == DRAFTING => {
                e.redraft = true;
                None
            }
            Some(e) if e.state == READY => {
                let entry = MeetingNote::new(DRAFTING);
                let run = entry.run;
                *e = entry;
                Some(run)
            }
            _ => None,
        }
    };
    if let Some(run) = run {
        let _ = emit(env, id).await;
        spawn_run(env, id, run);
    }
}

fn spawn_run(env: &NoteEnv, id: &str, run: u64) {
    tokio::spawn(run_draft(env.clone(), id.to_string(), run));
}

/// What a finished run produced for its entry.
struct Landed {
    draft: NoteDraft,
    markdown: String,
    titles: Option<TitleSuggestions>,
    projects: Vec<String>,
    suggested_project: Option<String>,
}

/// One run: builds the call, waits for the reply, and lands it on the entry
/// that still belongs to `run`. A landing for a discarded draft, a newer run
/// or a deleted meeting is dropped.
async fn run_draft(env: NoteEnv, id: String, run: u64) {
    let landed = produce(&env, &id).await;
    let again = {
        let mut notes = env.notes.lock().unwrap();
        let Some(entry) = notes.get_mut(&id).filter(|e| e.run == run) else {
            return;
        };
        match landed {
            // The meeting row is gone: forget the entry, say nothing.
            None => {
                notes.remove(&id);
                return;
            }
            Some(_) if entry.redraft => {
                entry.redraft = false;
                let next = MeetingNote::new(DRAFTING);
                let next_run = next.run;
                *entry = next;
                Some(next_run)
            }
            Some(Ok(l)) => {
                let mut e = MeetingNote::new(READY);
                e.run = run;
                e.markdown = l.markdown;
                e.draft = Some(l.draft);
                e.titles = l.titles;
                e.projects = l.projects;
                e.suggested_project = l.suggested_project;
                *entry = e;
                None
            }
            Some(Err(msg)) => {
                let mut e = MeetingNote::new(FAILED);
                e.run = run;
                e.error = Some(msg);
                *entry = e;
                None
            }
        }
    };
    match again {
        Some(next_run) => spawn_run(&env, &id, next_run),
        None => {
            let _ = emit(&env, &id).await;
        }
    }
}

/// Builds the prompt from the database as it is now, makes the one fresh
/// Claude call and parses the reply. None: the meeting row is gone.
async fn produce(env: &NoteEnv, id: &str) -> Option<Result<Landed, String>> {
    let (title, created_at, _) = core::meeting_row(&env.pool, id).await?;
    let Some(runner) = env.runner.clone() else {
        return Some(Err(NO_CLAUDE.to_string()));
    };
    let call = match build_call(env, id, &title, created_at).await {
        Ok(c) => c,
        Err(e) => return Some(Err(e)),
    };
    let cwd = call.cwd.clone();
    let reply = fresh_note_turn(&runner, call).await;
    let _ = std::fs::remove_dir_all(&cwd);
    core::meeting_row(&env.pool, id).await?;
    Some(land(env, id, reply).await)
}

async fn build_call(
    env: &NoteEnv,
    id: &str,
    title: &str,
    created_at: chrono::DateTime<chrono::Utc>,
) -> Result<FreshNote, String> {
    let facts = core::meeting_facts_by_id(&env.pool, id).await?;
    let transcript = history::saved_transcript(&env.pool, id).await?;
    let brief = facts.brief.trim();
    let mut header = format!("Meeting: {}\nDate: {}", title, created_at.with_timezone(&chrono::Local).format("%Y-%m-%d"));
    if !brief.is_empty() {
        header.push_str("\n\nBrief:\n");
        header.push_str(brief);
    }
    let filed = AssistantMetaRepository::recent_filed(&env.pool, PICKER_HINTS).await.unwrap_or_else(|e| {
        log::warn!("assistant: could not read past filings for the page note: {}", e);
        Vec::new()
    });
    let picker = note::picker_input(&env.vault_root, Some((title, brief)), &filed);
    let draft_input = note::compose_draft_input(
        &note::qa_log_from_rows(&facts.rows),
        &note::answered_from_rows(&facts.rows),
        &note::open_from_rows(&facts.rows),
        &picker,
    );
    let cwd = env.work_root.join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&cwd).map_err(|e| format!("could not create the note working folder: {}", e))?;
    Ok(FreshNote {
        cwd,
        model: env.model.clone(),
        effort: env.effort.clone(),
        read_dirs: env.read_dirs.clone(),
        system_prompt: note::NOTE_PROMPT.to_string(),
        prompt: format!("{}\n\nTRANSCRIPT:\n{}\n\nQ&A LOG:\n{}", header, transcript, draft_input),
    })
}

/// Turns the reply into what the entry shows.
async fn land(env: &NoteEnv, id: &str, reply: Result<String, String>) -> Result<Landed, String> {
    let raw = reply?;
    let draft = note::parse_note(&raw)?;
    let rows = core::meeting_facts_by_id(&env.pool, id).await?.rows;
    let projects = note::list_projects(&env.vault_root);
    let suggested_project = draft.project.clone().filter(|p| projects.contains(p));
    let titles =
        core::build_titles(&env.pool, id, meeting_title::topic_from_reply(&raw).as_deref(), &projects, &env.codes_file).await;
    let markdown = note::with_answered(&draft.markdown, &note::answered_from_rows(&rows));
    Ok(Landed { draft, markdown, titles, projects, suggested_project })
}

#[cfg(test)]
#[path = "tests/meeting_note.rs"]
mod meeting_note_tests;

#[cfg(test)]
#[path = "tests/meeting_note_save_race.rs"]
mod meeting_note_save_race_tests;

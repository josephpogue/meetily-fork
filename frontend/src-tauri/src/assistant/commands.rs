// assistant/commands.rs
//
// Tauri commands the assistant panel calls. Each one is a thin adapter over
// a plain async function in core.rs; the real logic (and its tests) live
// there, not here.

use tauri::{AppHandle, State};

use crate::state::AppState;

use super::core::{self, StatusOut};
use super::meeting_note::{self, MeetingNoteOut, NoteEnv};
use super::lanes::CardKind;
use super::AssistantHandle;

#[tauri::command]
pub async fn assistant_get_state(handle: State<'_, AssistantHandle>) -> Result<StatusOut, String> {
    Ok(core::get_state(handle.inner()).await)
}

#[tauri::command]
pub async fn assistant_set_enabled(handle: State<'_, AssistantHandle>, enabled: bool) -> Result<(), String> {
    core::set_enabled(handle.inner(), enabled).await;
    Ok(())
}

#[tauri::command]
pub async fn assistant_ask(handle: State<'_, AssistantHandle>, text: String) -> Result<(), String> {
    core::ask(
        handle.inner(),
        text,
        CardKind::Ask,
        Some("This question was asked by Joseph directly. Do not reply SKIP."),
    )
    .await;
    Ok(())
}

#[tauri::command]
pub async fn assistant_explain(handle: State<'_, AssistantHandle>) -> Result<(), String> {
    core::explain(handle.inner()).await;
    Ok(())
}

#[tauri::command]
pub async fn assistant_catchup(handle: State<'_, AssistantHandle>) -> Result<(), String> {
    core::catchup(handle.inner()).await;
    Ok(())
}

#[tauri::command]
pub async fn assistant_set_mode(handle: State<'_, AssistantHandle>, mode: String) -> Result<(), String> {
    core::set_mode(handle.inner(), &mode).await
}

#[tauri::command]
pub async fn assistant_set_listening(
    handle: State<'_, AssistantHandle>,
    listening: bool,
) -> Result<(), String> {
    core::set_listening(handle.inner(), listening).await;
    Ok(())
}

#[tauri::command]
pub async fn assistant_voice_start(handle: State<'_, AssistantHandle>) -> Result<(), String> {
    core::voice_start(handle.inner()).await;
    Ok(())
}

#[tauri::command]
pub async fn assistant_voice_finish(handle: State<'_, AssistantHandle>) -> Result<(), String> {
    core::voice_finish(handle.inner()).await;
    Ok(())
}

#[tauri::command]
pub async fn assistant_voice_cancel(handle: State<'_, AssistantHandle>) -> Result<(), String> {
    core::voice_cancel(handle.inner()).await;
    Ok(())
}

#[tauri::command]
pub async fn assistant_draft_note(handle: State<'_, AssistantHandle>) -> Result<(), String> {
    core::draft_note(handle.inner()).await
}

/// Files the drafted note under `project` (a slug from
/// `assistant_list_vault_projects`, or None) and returns where it went.
#[tauri::command]
pub async fn assistant_save_note(
    handle: State<'_, AssistantHandle>,
    state: State<'_, AppState>,
    project: Option<String>,
    title: Option<String>,
    title_edited: bool,
) -> Result<core::SavedNote, String> {
    let title = title.map(|text| core::TitleChoice { text, edited: title_edited });
    core::save_note(handle.inner(), state.db_manager.pool(), project, title).await
}

/// Slugs of the vault's project pages, sorted.
#[tauri::command]
pub async fn assistant_list_vault_projects(handle: State<'_, AssistantHandle>) -> Result<Vec<String>, String> {
    Ok(core::list_vault_projects(handle.inner()).await)
}

/// The project the note writer picked for the drafted note, if any.
#[tauri::command]
pub async fn assistant_suggest_vault_project(handle: State<'_, AssistantHandle>) -> Result<Option<String>, String> {
    Ok(core::suggest_vault_project(handle.inner()).await)
}

#[tauri::command]
pub async fn assistant_discard_note(
    handle: State<'_, AssistantHandle>,
    state: State<'_, AppState>,
    title: Option<String>,
    title_edited: bool,
) -> Result<(), String> {
    let title = title.map(|text| core::TitleChoice { text, edited: title_edited });
    core::discard_note(handle.inner(), state.db_manager.pool(), title).await;
    Ok(())
}

#[tauri::command]
pub async fn assistant_set_brief(handle: State<'_, AssistantHandle>, text: String) -> Result<(), String> {
    core::set_brief(handle.inner(), text).await;
    Ok(())
}

#[tauri::command]
pub async fn assistant_refresh_asks(handle: State<'_, AssistantHandle>) -> Result<(), String> {
    core::refresh_asks(handle.inner()).await;
    Ok(())
}

#[tauri::command]
pub async fn assistant_dismiss_ask(handle: State<'_, AssistantHandle>, id: String) -> Result<(), String> {
    core::dismiss_ask(handle.inner(), id).await;
    Ok(())
}

/// Joseph typed the answer to a For-you question: the item moves to the
/// answered list. The panel appends the answer to the brief itself.
#[tauri::command]
pub async fn assistant_answer_ask(
    handle: State<'_, AssistantHandle>,
    id: String,
    answer: String,
) -> Result<(), String> {
    core::answer_ask(handle.inner(), id, answer).await;
    Ok(())
}

/// Joseph typed `todo: <text>` in the Ask box: adds a to-do for him.
#[tauri::command]
pub async fn assistant_add_todo(handle: State<'_, AssistantHandle>, text: String) -> Result<(), String> {
    core::add_todo(handle.inner(), text).await
}

/// Joseph dismissed a to-do that is not one.
#[tauri::command]
pub async fn assistant_dismiss_todo(handle: State<'_, AssistantHandle>, id: String) -> Result<(), String> {
    core::dismiss_todo(handle.inner(), id).await;
    Ok(())
}

/// Deletes assistant items by live id (a card's, a question's or a to-do's),
/// during the call or after Stop. Returns how many items were removed.
#[tauri::command]
pub async fn assistant_delete_items(
    handle: State<'_, AssistantHandle>,
    state: State<'_, AppState>,
    ids: Vec<String>,
) -> Result<u32, String> {
    core::delete_items(handle.inner(), state.db_manager.pool(), ids).await
}

#[tauri::command]
pub async fn assistant_screen_recording_allowed() -> Result<bool, String> {
    Ok(super::vision::permission::screen_recording_allowed().await)
}

#[tauri::command]
pub async fn assistant_open_screen_recording_settings() -> Result<(), String> {
    super::vision::permission::open_screen_recording_settings()
}

/// The page note of a saved meeting as it stands.
#[tauri::command]
pub async fn assistant_meeting_note_get(app: AppHandle, meeting_id: String) -> Result<MeetingNoteOut, String> {
    meeting_note::get(&NoteEnv::from_app(&app).await?, &meeting_id).await
}

/// Starts a draft of the meeting's note; returns the drafting state, or rejects with a refusal text.
#[tauri::command]
pub async fn assistant_meeting_note_draft(app: AppHandle, meeting_id: String) -> Result<MeetingNoteOut, String> {
    meeting_note::draft(&NoteEnv::from_app(&app).await?, &meeting_id).await
}

/// Files the ready page note under `project` (a vault project slug, or None).
#[tauri::command]
pub async fn assistant_meeting_note_save(
    app: AppHandle,
    meeting_id: String,
    project: Option<String>,
    title: Option<String>,
    title_edited: bool,
) -> Result<core::SavedNote, String> {
    let title = title.map(|text| core::TitleChoice { text, edited: title_edited });
    meeting_note::save(&NoteEnv::from_app(&app).await?, &meeting_id, project, title).await
}

#[tauri::command]
pub async fn assistant_meeting_note_discard(
    app: AppHandle,
    meeting_id: String,
    title: Option<String>,
    title_edited: bool,
) -> Result<(), String> {
    let title = title.map(|text| core::TitleChoice { text, edited: title_edited });
    meeting_note::discard(&NoteEnv::from_app(&app).await?, &meeting_id, title).await
}
